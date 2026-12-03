//! `ofs` – OxideFS dataset / filesystem management CLI.
//!
//! Commands (mirroring the MVP subset of `zfs`):
//!
//! - `ofs create`    – create a filesystem (or a zvol with `--volume --size`)
//! - `ofs list`      – list datasets (human table or JSON)
//! - `ofs destroy`   – destroy a dataset
//! - `ofs snapshot`  – create one or more snapshots
//! - `ofs clone`     – clone a snapshot into a new writable dataset
//! - `ofs send`      – stream a `zfs send` stream to stdout (engine mode),
//!                     or build a send-stream descriptor
//! - `ofs receive`   – stream a `zfs receive` from stdin (engine mode), or
//!                     build a receive-stream descriptor
//! - `ofs hold`      – hold a snapshot tag on a dataset (engine mode)
//! - `ofs release`   – release a held tag on a dataset (engine mode)
//! - `ofs allow`     – delegated permissions: list / grant (engine mode)
//! - `ofs unallow`   – delegated permissions: remove (engine mode)
//! - `ofs upgrade`   – filesystem (ZPL) version upgrade (engine mode)
//! - `ofs share`     – NFS / SMB export management (engine mode)
//! - `ofs unshare`   – NFS / SMB export management (engine mode)
//! - `ofs promote`   – promote a clone to the head (engine mode)
//! - `ofs fs`        – ZPL file I/O: format / create / write / read / rm /
//!                     rmdir / mv / ls / stat (engine mode)
//!
//! With `OFS_ROOT` set, the dataset commands (`create` / `list` /
//! `destroy` / `hold` / `release` / `promote` / `fs`) drive the real ZFS engine
//! (`oxidefs-fuse::engine`); otherwise they keep the wire-parity (live
//! `zfs`) / descriptor behavior — the path the byte-parity contract tests
//! exercise.  This mirrors the design of the `opool` pool-management CLI.
//!
//! ## Module layout
//!
//! This file only holds the CLI surface (the `Cli` / `Command` / `FsOp`
//! definitions), the pre-clap intercepts (`allow` / `unallow` / `upgrade` /
//! `share` / `unshare`), and the `dispatch` that routes each parsed command
//! to its operation module:
//!
//! - one module per user-callable operation: [`create`], [`list`],
//!   [`destroy`], [`snapshot`], [`clone`], [`promote`], [`send`],
//!   [`receive`], [`hold`], [`release`], [`holds`], [`get_set`],
//!   [`rename`], [`fs`], [`allow`], [`share`], [`upgrade`];
//! - [`common`] — the code shared by more than one of them (the wire
//!   descriptor, the `OFS_ROOT` probe, dataset-name validation, size parsing,
//!   and the `--mount` FUSE dispatch).

use std::process::ExitCode;

use anyhow::Result;
use clap::{ArgAction, Parser, Subcommand};

/// `ofs allow` / `ofs unallow` (D08) — hand-rolled in `allow.rs` (the C
/// rc-0 / usage-on-stdout and exact-wording quirks cannot ride on clap).
mod allow;
/// `ofs clone` — clone a snapshot into a new writable dataset.
mod clone;
/// Code shared by more than one operation module.
mod common;
mod create;
mod destroy;
/// `ofs fs` — the ZPL file-system I/O surface (one sub-command per VFS op).
mod fs;
/// `ofs get` / `ofs set` — the `zfs` dataset-property surface (engine
/// mode), shared vocabulary in `get_set/mod.rs`.
mod get_set;
/// `ofs project -s/-g` (D10) — set/get a file's project id (C `zfs project`).
mod project;
/// `ofs userspace` / `ofs groupspace` (D10) — per-uid/gid quota introspection
/// (C `zfs userspace` / `groupspace`).
mod userspace;
use crate::get_set::{get, set, GetOptions, SetArgs};
mod hold;
mod holds;
mod inherit;
mod list;
mod promote;
mod receive;
mod release;
mod rename;
mod send;
/// `ofs share` / `ofs unshare` (K4 §5.20 CLI parity) — hand-rolled in
/// `share.rs` (the C rc + stream + exact-wording quirks cannot ride on clap).
mod share;
mod snapshot;
/// `ofs upgrade` (D09) — hand-rolled in `upgrade.rs` (the C rc + stream +
/// exact-wording quirks cannot ride on clap).
mod upgrade;

// ─────────────────────────────────────────────────────────────────────
// CLI definition
// ─────────────────────────────────────────────────────────────────────

/// OxideFS dataset and filesystem management (create / list / destroy /
/// snapshot / clone / send / receive).
#[derive(Parser, Debug)]
#[command(name = "ofs", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Emit machine-readable JSON output.
    #[arg(short, long, global = true)]
    json: bool,

    /// Enable debug logging to stderr.
    #[arg(short = 'D', long, global = true)]
    debug: bool,

    /// Mount the dataset at the given path and route commands through the FUSE
    /// backend (requires `/dev/fuse` and `fusermount`).  When omitted the
    /// CLI emits `CommandDescriptor` JSON (backward-compatible mode).
    #[arg(long, global = true, value_name = "MOUNTPOINT")]
    mount: Option<String>,

    /// The control-plane driver (M3): `fuse` (the in-process engine — the
    /// FUSE *backend*, the default), `fuse_full` (the full FUSE loadable
    /// filesystem driver — `oxidefsd` over `/dev/fuse`), `kernel` (route
    /// through the in-kernel module), `freebsd` (the FreeBSD in-kernel
    /// OxideFS module — prepared, not yet implemented). `auto` probes
    /// `/dev/fuse` first, then the module (18_PLAN §4.1).
    #[arg(long, global = true, value_name = "fuse|fuse_full|kernel|freebsd|auto")]
    driver: Option<String>,

    /// The kernel device (M3; default `/dev/oxidefs`).
    #[arg(long, global = true, value_name = "DEV")]
    dev: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create a new filesystem (or zvol volume).
    Create {
        /// Dataset name (e.g. `tank/data` or `tank/disk`).
        name: String,

        /// Create a volume (zvol) instead of a filesystem.
        #[arg(long)]
        volume: bool,

        /// Volume size (e.g. `10G`, `4M`, `512`) — required with `--volume`.
        #[arg(long = "size", value_name = "SIZE")]
        size: Option<String>,

        /// Do not mount the new filesystem.
        #[arg(long)]
        no_mount: bool,

        /// Force creation (e.g. allow an already-used device for a zvol).
        #[arg(short, long)]
        force: bool,

        /// Property to set at creation (`KEY=VALUE`, repeatable).
        #[arg(long = "prop", value_name = "KEY=VALUE")]
        properties: Vec<String>,
    },

    /// List datasets (or, with `--snaps`, include snapshots).
    List {
        /// Dataset(s) to list (default: all).
        #[arg(value_name = "DATASET")]
        dataset: Vec<String>,

        /// Only datasets under this pool (default: all).
        #[arg(long)]
        pool: Option<String>,

        /// Include snapshots in the listing.
        #[arg(long)]
        snaps: bool,

        /// Comma-separated property list to display (e.g. `name,used,avail`).
        #[arg(short = 'o', long = "output", value_name = "PROPLIST")]
        output: Option<String>,
    },

    /// Destroy a dataset (and its children / snapshots).
    Destroy {
        /// Dataset name to destroy.
        name: String,

        /// Recursively destroy children and snapshots.
        #[arg(short, long)]
        recursive: bool,

        /// C `zfs destroy -R`: recursive including dependent clones
        /// (accepted like `-r` / `--recursive`).
        #[arg(short = 'R', hide = true)]
        recursive_upper: bool,

        /// Force destruction even if children exist (implies recursive).
        #[arg(short, long)]
        force: bool,

        /// C `zfs destroy -d`: defer destruction of a snapshot — the hold
        /// and dependent-clone gates are bypassed (C `lzc_destroy_snaps`
        /// `defer`). Snapshot-only; a name without `@` is refused.
        #[arg(short, long)]
        defer: bool,
    },

    /// Create one or more snapshots.
    Snapshot {
        /// Recursive: the head and every descendant filesystem get the
        /// snapshot (C `zfs snapshot -r`).
        #[arg(short, long)]
        recursive: bool,

        /// Datasets to snapshot (may be a single name or several).
        names: Vec<String>,

        /// Snapshot tag; if omitted a name is derived locally.
        #[arg(long)]
        name: Option<String>,
    },

    /// Clone a snapshot into a new writable dataset.
    Clone {
        /// The source snapshot (e.g. `tank/data@snap1`).
        snapshot: String,

        /// The name of the clone to create.
        clone: String,
    },

    /// Promote a clone: it becomes the head (engine mode, `OFS_ROOT`).
    Promote {
        /// The clone dataset to promote (e.g. `tank/cl1`).
        clone: String,
    },

    /// Build a `zfs send` stream descriptor.
    Send {
        /// The dataset to send (omitted for `-t`, which resumes the
        /// token's source — C `zfs send -t <token>` takes no positional).
        #[arg(value_name = "DATASET")]
        dataset: Option<String>,

        /// Send an incremental stream since this snapshot.
        #[arg(long)]
        from: Option<String>,

        /// Use the "new" send-stream format (`ZFS_IOC_SEND_NEW`).
        #[arg(long = "raw")]
        raw: bool,

        /// Include properties and snapshots (replicate).
        #[arg(long = "replicate")]
        replicate: bool,

        /// Resume an interrupted receive with this token (C `zfs send -t`).
        #[arg(short = 't', long = "token", value_name = "TOKEN")]
        token: Option<String>,

        /// Mark the stream resumable so a `receive -s` can track its resume
        /// state (C carries `DMU_BACKUP_FEATURE_RESUMING` only on `zfs send
        /// -t` streams; engine mode only).
        #[arg(long = "resumable")]
        resumable: bool,

        /// Write the stream to FILE instead of stdout (engine mode).
        #[arg(short = 'o', long = "output", value_name = "FILE")]
        output: Option<String>,
    },

    /// Build a `zfs receive` stream descriptor.
    Receive {
        /// Target dataset name (if omitted, use the name from the stream).
        #[arg(long)]
        target: Option<String>,

        /// Create the parent filesystem if it does not exist.
        #[arg(short, long)]
        force: bool,

        /// Overwrite an existing target dataset.
        #[arg(long)]
        overwrite: bool,

        /// Save the partially received state on interruption (C
        /// `zfs receive -s`; engine mode).
        #[arg(short = 's', long = "resumable")]
        resumable: bool,

        /// Read the stream from FILE instead of stdin (engine mode).
        #[arg(short = 'i', long = "input", value_name = "FILE")]
        input: Option<String>,
    },

    /// Hold a snapshot tag on a dataset (engine mode, `OFS_ROOT`).
    Hold {
        /// The hold tag.
        tag: String,

        /// The dataset (or `head@snap`) to hold.
        dataset: String,

        /// Recurse: also hold the tag on every descendant `child@snap` that
        /// exists (C `zfs hold -r`).
        #[arg(short = 'r', long = "recursive")]
        recursive: bool,
    },

    /// Release a held tag from a dataset (engine mode, `OFS_ROOT`).
    Release {
        /// The tag to release.
        tag: String,

        /// The dataset (or `head@snap`) holding the tag.
        dataset: String,

        /// Recurse: also release the tag from every descendant `child@snap`
        /// (C `zfs release -r`).
        #[arg(short = 'r', long = "recursive")]
        recursive: bool,
    },

    /// List the user holds on a snapshot (C `zfs holds [-rHp] <snap>`).
    Holds {
        /// The snapshot whose holds are listed (e.g. `tank/data@s1`).
        #[arg(value_name = "SNAPSHOT")]
        snap: String,

        /// Recurse: also list the holds on every descendant `child@<snapname>`
        /// that exists (C `zfs holds -r`).
        #[arg(short = 'r', long = "recursive")]
        recursive: bool,

        /// Scripted mode: elide the header and separate columns by tabs
        /// (C `zfs holds -H`).
        #[arg(short = 'H')]
        scripted: bool,

        /// Show the timestamp in parsable (epoch) form (C `zfs holds -p`).
        #[arg(short = 'p')]
        parsable: bool,
    },

    /// Drive the ZPL file-system I/O surface (engine mode, `OFS_ROOT`).
    Fs {
        /// The I/O operation.
        #[command(subcommand)]
        op: FsOp,
    },

    /// Set or get a file's project id (D10, C `zfs project`).
    Project {
        /// Set the project id (C `zfs project -s <path> <id>`).
        #[arg(short, long)]
        set: bool,

        /// Get (print) the project id (C `zfs project -g <path>`).
        #[arg(short = 'g', long)]
        get: bool,

        /// The `<dataset>/<file>` path (e.g. `tank/data/file`).
        #[arg(value_name = "PATH")]
        path: String,

        /// The project id to set (required with `-s`; `0` clears it).
        #[arg(value_name = "ID")]
        id: Option<u64>,
    },

    /// Per-uid quota introspection (D10, C `zfs userspace`): a `SIZE` present
    /// sets `userquota@<UID>`, absent prints `type name used quota objused objquota`.
    Userspace {
        /// The dataset (e.g. `tank/data`).
        #[arg(value_name = "DATASET")]
        dataset: String,

        /// The user id.
        #[arg(value_name = "UID")]
        uid: u64,

        /// The quota limit (e.g. `1G`; present → set, absent → get).
        #[arg(value_name = "SIZE")]
        size: Option<String>,
    },

    /// Per-gid quota introspection (D10, C `zfs groupspace`): a `SIZE` present
    /// sets `groupquota@<GID>`, absent prints `type name used quota objused objquota`.
    Groupspace {
        /// The dataset (e.g. `tank/data`).
        #[arg(value_name = "DATASET")]
        dataset: String,

        /// The group id.
        #[arg(value_name = "GID")]
        gid: u64,

        /// The quota limit (e.g. `1G`; present → set, absent → get).
        #[arg(value_name = "SIZE")]
        size: Option<String>,
    },

    /// Set a dataset property (engine mode, `OFS_ROOT`).
    Set {
        /// The property to set, `KEY=VALUE` (e.g. `compression=lz4`).
        #[arg(value_name = "KEY=VALUE")]
        prop_value: String,

        /// The dataset to set the property on (e.g. `tank/data`).
        dataset: String,
    },

    /// Get dataset properties (engine mode, `OFS_ROOT`), with the full C
    /// `zfs get` option surface.
    Get {
        /// The property list (a comma list, or `all` for every property).
        #[arg(value_name = "PROPERTY", required = true)]
        props: String,

        /// The datasets (e.g. `tank/data`), one or more.
        #[arg(value_name = "DATASET", required = true)]
        datasets: Vec<String>,

        /// Include descendant datasets recursively (C `zfs get -r`).
        #[arg(short = 'r', long = "recursive")]
        recursive: bool,

        /// Elide the header row (C `zfs get -H`; rows render tab-separated).
        #[arg(short = 'H', action = ArgAction::SetFalse)]
        header: bool,

        /// Literal (parsable) values (C `zfs get -p`); a no-op in the MVP —
        /// the engine already renders the literal form.
        #[arg(short = 'p', long = "literal")]
        literal: bool,

        /// JSON numbers for integer values (C `zfs get --json-int`; requires
        /// the global `-j`).
        #[arg(long = "json-int")]
        json_int: bool,

        /// Maximum depth below each named dataset (C `zfs get -d`; implies `-r`).
        #[arg(short = 'd', long, value_name = "MAX")]
        depth: Option<u32>,

        /// Comma-separated output columns (C `zfs get -o`):
        /// `name,property,value,source,all`.
        #[arg(short = 'o', long = "output", value_name = "FIELDS")]
        output: Option<String>,

        /// Comma-separated dataset-type filter (C `zfs get -t`):
        /// `filesystem,fs,volume,vol,snapshot,snap,bookmark,all`.
        #[arg(short = 't', long = "type", value_name = "TYPES")]
        types: Option<String>,

        /// Comma-separated property-source filter (C `zfs get -s`):
        /// `local,default,inherited,received,temporary,none`.
        #[arg(short = 's', long = "source", value_name = "SOURCES")]
        sources: Option<String>,
    },

    /// Rename a dataset (engine mode, `OFS_ROOT`).
    Rename {
        /// The dataset to rename (e.g. `tank/data`) or snapshot tag source
        /// (e.g. `tank/data@s1`).
        source: String,

        /// The new name within the same pool (e.g. `tank/data2`) or the new
        /// snapshot tag (e.g. `tank/data@s2`, `s2`, or `@s2`).
        target: String,

        /// Recursive: rename the tag on the source head and every descendant
        /// carrying it (C `zfs rename -r`; the source must be a snapshot).
        #[arg(short = 'r', long = "recursive")]
        recursive: bool,
    },
}

/// ZPL I/O operations — the D04 data plane over a ZPL dataset vdev under
/// the engine root (`<root>/fs/<name>.vdev`, one vdev per dataset).
#[derive(Subcommand, Debug)]
enum FsOp {
    /// Create a fresh ZPL dataset vdev (C `zfs create` + first mount).
    Format {
        /// The dataset name (e.g. `tank/data`).
        dataset: String,

        /// The vdev size (e.g. `8M`, `10M`).
        #[arg(long = "size", value_name = "SIZE", default_value = "8M")]
        size: String,
    },

    /// Create an empty regular file at `path`.
    Create {
        /// The dataset name.
        dataset: String,

        /// The file path (dataset-root-relative).
        path: String,
    },

    /// Create an empty directory at `path`.
    Mkdir {
        /// The dataset name.
        dataset: String,

        /// The directory path (dataset-root-relative).
        path: String,
    },

    /// Write data to the file at `path`.
    Write {
        /// The dataset name.
        dataset: String,

        /// The file path (dataset-root-relative).
        path: String,

        /// Literal data to write.
        #[arg(short = 'd', long)]
        data: Option<String>,

        /// Read the data to write from this file.
        #[arg(short = 'f', long)]
        file: Option<String>,

        /// Byte offset of the write (default 0).
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },

    /// Read the file at `path` (bytes to stdout).
    Read {
        /// The dataset name.
        dataset: String,

        /// The file path (dataset-root-relative).
        path: String,

        /// Byte offset to start reading (default 0).
        #[arg(long, default_value_t = 0)]
        offset: u64,

        /// Number of bytes to read (default: to end of file).
        #[arg(long)]
        len: Option<u64>,
    },

    /// Remove the file at `path`.
    Rm {
        /// The dataset name.
        dataset: String,

        /// The file path (dataset-root-relative).
        path: String,
    },

    /// Remove the empty directory at `path`.
    Rmdir {
        /// The dataset name.
        dataset: String,

        /// The directory path (dataset-root-relative).
        path: String,
    },

    /// Rename `src` to `dst` (both dataset-root-relative).
    Mv {
        /// The dataset name.
        dataset: String,

        /// The source path (dataset-root-relative).
        src: String,

        /// The destination path (dataset-root-relative).
        dst: String,
    },

    /// Change the permission bits of the entry at `path` (C `chmod`; the
    /// change time is set to now).
    Chmod {
        /// The dataset name.
        dataset: String,

        /// The path (dataset-root-relative).
        path: String,

        /// The new mode, octal (e.g. `640`).
        mode: String,
    },

    /// Set the access and modification times of the entry at `path` (C
    /// `utime` / `touch -d`; the change time is set to now).
    Utime {
        /// The dataset name.
        dataset: String,

        /// The path (dataset-root-relative).
        path: String,

        /// The new atime + mtime, epoch seconds (e.g. `1577836800`).
        time: String,
    },

    /// List the entries of the directory at `path` (sorted by name).
    Ls {
        /// The dataset name.
        dataset: String,

        /// The directory (default: the dataset root).
        #[arg(default_value = "/")]
        path: String,
    },

    /// Show the attributes of the entry at `path`.
    Stat {
        /// The dataset name.
        dataset: String,

        /// The path (dataset-root-relative).
        path: String,
    },
}

// ─────────────────────────────────────────────────────────────────────
// Entry point
// ─────────────────────────────────────────────────────────────────────

fn main() -> ExitCode {
    // D08: `allow` / `unallow` are intercepted **before** `Cli::parse` —
    // the C `zfs` rc-0 / usage-on-stdout and exact-wording quirks are
    // hand-rolled in the `allow` module.
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() > 1 {
        match argv[1].as_str() {
            "allow" => std::process::exit(allow::handle(allow::Op::Allow, &argv[2..])),
            "unallow" => std::process::exit(allow::handle(allow::Op::Unallow, &argv[2..])),
            "upgrade" => std::process::exit(upgrade::handle(&argv[2..])),
            "share" => std::process::exit(share::handle(share::Op::Share, &argv[2..])),
            "unshare" => std::process::exit(share::handle(share::Op::Unshare, &argv[2..])),
            "inherit" => std::process::exit(inherit::handle(&argv[2..])),
            _ => {}
        }
    }
    let cli = Cli::parse();
    if cli.debug {
        env_logger::Builder::from_env(env_logger::Env::new().default_filter_or("info")).init();
    }
    // M3 driver option: resolve + cache the control-plane driver once, before
    // any verb dispatches (`--driver` flag > `OFS_DRIVER` env > `auto`).
    if let Err(e) = common::init(cli.driver.as_deref(), cli.dev.as_deref()) {
        eprintln!("ofs: {e:#}");
        return ExitCode::FAILURE;
    }
    match dispatch(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ofs: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Route a parsed command to its operation module.
fn dispatch(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Create {
            name,
            volume,
            size,
            no_mount,
            force,
            properties,
        } => create::run(create::CreateArgs {
            name,
            volume: *volume,
            size: size.as_deref(),
            no_mount: *no_mount,
            force: *force,
            properties,
            json: cli.json,
            mount: cli.mount.as_deref(),
        }),
        Command::List {
            dataset,
            pool,
            snaps,
            output,
        } => list::run(
            &dataset,
            pool.as_deref(),
            *snaps,
            output.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Destroy {
            name,
            recursive,
            recursive_upper,
            force,
            defer,
        } => destroy::run(
            name,
            *recursive || *recursive_upper,
            *force,
            *defer,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Snapshot {
            names,
            name,
            recursive,
        } => snapshot::run(
            names,
            *recursive,
            name.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Clone { snapshot, clone } => {
            clone::run(snapshot, clone, cli.json, cli.mount.as_deref())
        }
        Command::Promote { clone } => promote::run(clone),
        Command::Send {
            dataset,
            from,
            raw,
            replicate,
            token,
            resumable,
            output,
        } => send::run(
            dataset.as_deref(),
            from.as_deref(),
            *raw,
            *replicate,
            token.as_deref(),
            *resumable,
            output.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Receive {
            target,
            force,
            overwrite,
            resumable,
            input,
        } => receive::run(
            target.as_deref(),
            *force,
            *overwrite,
            *resumable,
            input.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Hold {
            tag,
            dataset,
            recursive,
        } => hold::run(tag, dataset, *recursive),
        Command::Release {
            tag,
            dataset,
            recursive,
        } => release::run(tag, dataset, *recursive),
        Command::Holds {
            snap,
            recursive,
            scripted,
            parsable,
        } => holds::run(snap, *recursive, *scripted, *parsable),
        Command::Fs { op } => fs::run(op),
        Command::Project { set, get, path, id } => project::run(*set, *get, path, *id),
        Command::Userspace { dataset, uid, size } => {
            userspace::run_user(dataset, *uid, size.clone())
        }
        Command::Groupspace { dataset, gid, size } => {
            userspace::run_group(dataset, *gid, size.clone())
        }
        Command::Set {
            prop_value,
            dataset,
        } => {
            let (prop, raw) = prop_value.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("missing property=value argument (expected KEY=VALUE)")
            })?;
            set::run(&SetArgs {
                prop: prop.to_string(),
                raw: raw.to_string(),
                dataset: dataset.clone(),
            })
        }
        Command::Get {
            props,
            datasets,
            recursive,
            header,
            literal,
            json_int,
            depth,
            output,
            types,
            sources,
        } => get::run(
            props,
            datasets,
            &GetOptions {
                recursive: *recursive,
                header: *header,
                literal: *literal,
                json: cli.json,
                json_int: *json_int,
                depth: *depth,
                output: output.clone(),
                types: types.clone(),
                sources: sources.clone(),
            },
        ),
        Command::Rename {
            source,
            target,
            recursive,
        } => rename::run(source, target, *recursive),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (CLI surface + wire-descriptor contract)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use clap::Parser;

    use oxidefs_core::dataset::{SendParams, SnapshotInfo};
    use oxidefs_ioctl::{
        ZFS_IOC_CLONE, ZFS_IOC_CREATE, ZFS_IOC_DESTROY, ZFS_IOC_RECEIVE, ZFS_IOC_SEND,
        ZFS_IOC_SNAPSHOT,
    };
    use oxidefs_server::engine::ResumeToken;

    use super::*;

    #[test]
    fn snapshot_name_parse() {
        let (ds, tag) = SnapshotInfo::parse_name("tank/data@snap1").unwrap();
        assert_eq!(ds, "tank/data");
        assert_eq!(tag, "snap1");
        // A non-snapshot name (no `@`) is rejected.
        assert!(SnapshotInfo::parse_name("tank/data").is_err());
    }

    #[test]
    fn ioc_dataset_cmd_numbers() {
        assert_eq!(ZFS_IOC_CREATE, 0x5a17);
        assert_eq!(ZFS_IOC_DESTROY, 0x5a18);
        assert_eq!(ZFS_IOC_CLONE, 0x5a42);
        assert_eq!(ZFS_IOC_SNAPSHOT, 0x5a23);
        assert_eq!(ZFS_IOC_SEND, 0x5a1c);
        assert_eq!(ZFS_IOC_RECEIVE, 0x5a1b);
    }

    #[test]
    fn send_params_full_and_incremental() {
        let full = SendParams::full("tank/data");
        assert!(full.from_snapshot.is_none());

        let inc = SendParams::incremental("tank/data", "tank/data@snap1");
        assert_eq!(inc.from_snapshot.as_deref(), Some("tank/data@snap1"));
    }

    #[test]
    fn send_stream_flags_parse() {
        let cli = Cli::parse_from([
            "ofs",
            "send",
            "tank/data",
            "--resumable",
            "-t",
            "1-aa-2-bb",
            "-o",
            "out.bin",
        ]);
        let Command::Send {
            from,
            raw,
            replicate,
            token,
            resumable,
            output,
            ..
        } = cli.command
        else {
            panic!("expected the Send subcommand");
        };
        assert!(from.is_none());
        assert!(!raw);
        assert!(!replicate);
        assert_eq!(token.as_deref(), Some("1-aa-2-bb"));
        assert!(resumable);
        assert_eq!(output.as_deref(), Some("out.bin"));

        // The `ofs send -t` stderr text is the C `zfs_error_aux` class
        // (golden-pinned against the installed libzfs in tests/abi/):
        // `cannot resume send: <aux>`.
        let cases = [
            ("1-2-x", "resume token is corrupt (invalid format)"),
            ("2-1-2-aa", "resume token is corrupt (invalid version 2)"),
            (
                "1-1-1-zz",
                "resume token is corrupt (payload is not hex-encoded)",
            ),
            ("1-2-3", "resume token is corrupt (incorrect checksum)"),
        ];
        for (token, aux) in cases {
            let err = ResumeToken::decode(token).expect_err("hostile token rejected");
            assert_eq!(err.to_c_aux(), aux, "aux text for {token:?}");
        }
    }

    #[test]
    fn receive_stream_flags_parse() {
        let cli = Cli::parse_from([
            "ofs",
            "receive",
            "--target",
            "tank/copy",
            "-f",
            "-s",
            "-i",
            "in.bin",
        ]);
        let Command::Receive {
            target,
            force,
            overwrite,
            resumable,
            input,
        } = cli.command
        else {
            panic!("expected the Receive subcommand");
        };
        assert_eq!(target.as_deref(), Some("tank/copy"));
        assert!(force);
        assert!(resumable);
        assert!(!overwrite);
        assert_eq!(input.as_deref(), Some("in.bin"));
    }
}
