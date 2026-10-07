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

use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{ArgAction, Parser, Subcommand};
use oxidefs_core::dataset::{CloneInfo, DatasetType, ReceiveParams, SendParams, SnapshotInfo};
use oxidefs_core::format::{zfs_nicenum, zfs_nicenum_bytes};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::{DatasetId, Error, OxideResult, Txg};
use oxidefs_ioctl::{
    IocCmd, ZFS_IOC_CLONE, ZFS_IOC_CREATE, ZFS_IOC_DESTROY, ZFS_IOC_RECEIVE, ZFS_IOC_SEND,
    ZFS_IOC_SNAPSHOT,
};
use serde::{Deserialize, Serialize};

/// `ofs allow` / `ofs unallow` (D08) — hand-rolled in `allow.rs` (the C
/// rc-0 / usage-on-stdout and exact-wording quirks cannot ride on clap).
mod allow;
/// `ofs share` / `ofs unshare` (K4 §5.20 CLI parity) — hand-rolled in
/// `share.rs` (the C rc + stream + exact-wording quirks cannot ride on clap).
mod share;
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
        /// The dataset to send.
        dataset: String,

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

    /// Set a dataset property (engine mode, `OFS_ROOT`).
    Set {
        /// The property to set, `KEY=VALUE` (e.g. `compression=lz4`).
        #[arg(value_name = "KEY=VALUE")]
        prop_value: String,

        /// The dataset to set the property on (e.g. `tank/data`).
        dataset: String,
    },

    /// Get dataset properties (engine mode, `OFS_ROOT`).
    Get {
        /// The property to get (or `all` for every property), repeatable.
        #[arg(value_name = "PROPERTY", required = true)]
        props: Vec<String>,

        /// The dataset (e.g. `tank/data`).
        dataset: String,

        /// Elide the header row (C `zfs get -H`); shown by default.
        #[arg(short = 'H', action = ArgAction::SetFalse)]
        header: bool,

        /// Comma-separated output columns (C `zfs get -o`); MVP: `value`.
        #[arg(short = 'o', long = "output", value_name = "COLUMN")]
        output: Option<String>,
    },

    /// Rename a dataset (engine mode, `OFS_ROOT`).
    Rename {
        /// The dataset to rename (e.g. `tank/data`).
        source: String,

        /// The new name within the same pool (e.g. `tank/data2`).
        target: String,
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
// Wire descriptor
// ─────────────────────────────────────────────────────────────────────

/// A single control-plane command: the [`IocCmd`] name, its numeric
/// `ZFS_IOC_*` code, and an arbitrary JSON payload the backend consumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CommandDescriptor {
    /// The control-plane command (e.g. `Create`, `Snapshot`).
    command: String,
    /// Raw numeric command code (e.g. `0x5a17`).
    #[serde(rename = "cmd_num")]
    cmd_num: u32,
    /// Arbitrary JSON payload the backend consumes.
    payload: serde_json::Value,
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
            _ => {}
        }
    }
    let cli = Cli::parse();
    if cli.debug {
        env_logger::Builder::from_env(env_logger::Env::new().default_filter_or("info")).init();
    }
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ofs: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Create {
            name,
            volume,
            size,
            no_mount,
            force,
            properties,
        } => cmd_create(CreateArgs {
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
        } => cmd_list(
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
        } => cmd_destroy(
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
        } => cmd_snapshot(
            names,
            *recursive,
            name.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Clone { snapshot, clone } => {
            cmd_clone(snapshot, clone, cli.json, cli.mount.as_deref())
        }
        Command::Promote { clone } => cmd_promote(clone),
        Command::Send {
            dataset,
            from,
            raw,
            replicate,
            token,
            resumable,
            output,
        } => cmd_send(
            dataset,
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
        } => cmd_receive(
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
        } => cmd_hold(tag, dataset, *recursive),
        Command::Release {
            tag,
            dataset,
            recursive,
        } => cmd_release(tag, dataset, *recursive),
        Command::Holds {
            snap,
            recursive,
            scripted,
            parsable,
        } => cmd_holds(snap, *recursive, *scripted, *parsable),
        Command::Fs { op } => cmd_fs(op),
        Command::Set {
            prop_value,
            dataset,
        } => cmd_set(prop_value, dataset),
        Command::Get {
            props,
            dataset,
            header,
            output,
        } => cmd_get(props, dataset, *header, output.as_deref()),
        Command::Rename { source, target } => cmd_rename(source, target),
    }
}

/// Dispatch a command through the FUSE backend when `--mount` is active.
///
/// Creates a fresh [`FuseContext`], normalises the CLI payload via
/// [`oxidefs_fuse::control::normalize_payload`], dispatches the command
/// through [`oxidefs_fuse::control::dispatch_control`], and prints the
/// result (JSON or human-readable).
fn dispatch_via_fuse(cmd: IocCmd, desc: &CommandDescriptor, json: bool) -> Result<()> {
    let ctx = oxidefs_fuse::context::FuseContext::new();
    let payload_str = desc.payload.to_string();
    let normalized =
        oxidefs_fuse::control::normalize_payload(cmd, &payload_str).unwrap_or(payload_str);
    let result = oxidefs_fuse::control::dispatch_control(&ctx, cmd, &normalized)
        .map_err(|e| anyhow::anyhow!("FUSE dispatch failed: {e}"))?;
    if json {
        let payload_val: serde_json::Value = serde_json::from_str(&result.payload)
            .unwrap_or(serde_json::Value::String(result.payload.clone()));
        let out = serde_json::json!({
            "command": result.command,
            "cmd_num": format!("0x{:06x}", result.cmd_num),
            "result": payload_val,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", result.payload);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Validation / helpers
// ─────────────────────────────────────────────────────────────────────

/// Engine mode is active when the caller points `OFS_ROOT` at the engine
/// root (the Layer-8/9 bridge).  When unset the CLI stays in the wire-parity
/// (live `zfs`) backend — the path the byte-parity contract tests exercise.
fn engine_mode() -> bool {
    std::env::var_os("OFS_ROOT").is_some()
}

/// Validate a full dataset name (`pool/...`, optionally `@tag` for
/// snapshots).  The pool component must be a valid pool name and the name
/// must be well-formed (non-empty, no leading `-`, no NUL, ≤ 255 chars).
fn validate_dataset_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("dataset name must not be empty");
    }
    if name.starts_with('-') {
        bail!("dataset name must not start with '-'");
    }
    if name.bytes().any(|b| b == 0) {
        bail!("dataset name must not contain NUL bytes");
    }
    if name.len() > 255 {
        bail!("dataset name must be ≤ 255 characters");
    }
    // The pool component is everything before the first `/`.
    let pool = name.split('/').next().unwrap_or(name);
    if pool != name {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    Ok(())
}

/// Parse a volume size string (`4G`, `10M`, `512`) into bytes.
fn parse_volume_size(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("volume size must not be empty");
    }
    let last = *trimmed.as_bytes().last().unwrap();
    let (digits, mult) = match last {
        c if c.is_ascii_digit() => (trimmed, 1u64),
        b'b' | b'B' => (&trimmed[..trimmed.len() - 1], 1u64),
        b'k' | b'K' => (&trimmed[..trimmed.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&trimmed[..trimmed.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&trimmed[..trimmed.len() - 1], 1u64 << 30),
        b't' | b'T' => (&trimmed[..trimmed.len() - 1], 1u64 << 40),
        b'p' | b'P' => (&trimmed[..trimmed.len() - 1], 1u64 << 50),
        _ => bail!("invalid volume size '{raw}': unknown suffix"),
    };
    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid volume size '{raw}'"))?;
    if value == 0 {
        bail!("volume size must be greater than zero");
    }
    Ok(value * mult)
}

/// Parse `KEY=VALUE` property pairs.
fn parse_properties(pairs: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(pairs.len());
    for kv in pairs {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("invalid --prop '{kv}' (expected KEY=VALUE)"))?;
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────
// Command handlers
// ─────────────────────────────────────────────────────────────────────

/// Arguments for the `ofs create` command handler.
#[derive(Debug)]
struct CreateArgs<'a> {
    name: &'a str,
    volume: bool,
    size: Option<&'a str>,
    no_mount: bool,
    force: bool,
    properties: &'a [String],
    json: bool,
    mount: Option<&'a str>,
}

fn cmd_create(args: CreateArgs<'_>) -> Result<()> {
    let CreateArgs {
        name,
        volume,
        size,
        no_mount,
        force,
        properties,
        json,
        mount,
    } = args;
    if name.is_empty() {
        bail!("dataset name must not be empty");
    }
    validate_dataset_name(name)?;

    let typ = if volume {
        if size.is_none() {
            bail!("--size is required when creating a volume with --volume");
        }
        DatasetType::Volume
    } else {
        DatasetType::Filesystem
    };

    let size_bytes = size.map(parse_volume_size).transpose()?;
    let props = parse_properties(properties)?;

    let payload = serde_json::json!({
        "name": name,
        "type": typ,
        "size_bytes": size_bytes,
        "no_mount": no_mount,
        "force": force,
        "properties": props,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Create.to_string(),
        cmd_num: ZFS_IOC_CREATE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Create, &desc, json);
    }

    // Engine path (C `zfs create` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The dataset is created inside the
    // named pool (C `zfs create tank/data` / `zfs create -V -s <size>`).
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        let pool_name = name.split('/').next().unwrap_or(name);
        // C-compatible SPA pools (spa_pools.json) route through the
        // Spa/DslPool path (the K8a importable layout) rather than the
        // separate-vdev engine — `opool create <name> <vdev>` registers
        // here, so `ofs create <pool>/<name>` must see it.
        if oxidefs_fuse::spa_engine::spa_pool_registered(&root, pool_name) {
            let rel = name.strip_prefix(&format!("{pool_name}/")).unwrap_or(name);
            let mut pool = match oxidefs_fuse::spa_engine::SpaPool::open(&root, pool_name) {
                Ok(pool) => pool,
                Err(e) => {
                    eprintln!(
                        "{}",
                        oxidefs_fuse::engine::error_message("create", name, &e)
                    );
                    std::process::exit(1);
                }
            };
            if let Err(e) = pool.spa.create_dataset(rel) {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
            // Commit the mutation (K4): the txg sync wires the child's
            // `ds_bp`, re-packs the C-visible MOS, and rewrites the labels —
            // without it the dataset only exists in the custom layout and
            // a C `zpool import` reads stale (or clobbered) MOS state.
            if let Err(e) = pool.sync() {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }
        let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
        };
        // `create_dataset` / `create_volume` take the name relative to the
        // pool (they prepend the pool name themselves); the caller's name
        // is kept for the error wording.
        let rel = name.strip_prefix(&format!("{pool_name}/")).unwrap_or(name);
        let res = if volume {
            let size = size_bytes.expect("--volume requires --size (validated above)");
            // C ZFS: `volblocksize` is a power of two ≤ `volsize` (default 4 KiB).
            let mut volblocksize = oxidefs_fuse::engine::Pool::default_volblocksize();
            while volblocksize > size {
                volblocksize >>= 1;
            }
            pool.create_volume(rel, size, volblocksize, Txg::MINIMUM)
                .map(|_| ())
        } else {
            pool.create_dataset(rel, Txg::MINIMUM)
        };
        match res {
            Ok(()) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                // C `zfs create`: silent on success.
                return Ok(());
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let kind = if volume { "volume" } else { "filesystem" };
        println!("{name} will be created as a {kind}");
        if let Some(sz) = size_bytes {
            println!("  size:     {}", zfs_nicenum(sz));
        }
        println!("  no_mount: {}", if no_mount { "yes" } else { "no" });
        println!("  force:    {}", if force { "yes" } else { "no" });
        for (k, v) in &props {
            println!("  property: {k}={v}");
        }
        println!("  command:  {} (0x{:06x})", IocCmd::Create, ZFS_IOC_CREATE);
    }
    Ok(())
}

/// `zfs list` parity handler: enumerates datasets from the kernel and
/// renders a table byte-identical to `zfs list` (default or `-o` columns).
fn cmd_list(
    dataset: &[String],
    pool: Option<&str>,
    snaps: bool,
    output: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(_mp) = mount {
        // Mount mode: enumerate datasets from every registered pool via
        // the FUSE backend.  We dispatch `DatasetListNext` for each pool
        // we can find; if no pools are registered yet (fresh context) the
        // list is empty.
        let ctx = oxidefs_fuse::context::FuseContext::new();
        // In a real daemon the pools would persist across invocations.
        // Here we surface whatever the backend knows (typically nothing
        // on a fresh `--mount` invocation without a prior create).
        let pools: Vec<String> = ctx.pool_names();
        let mut all: Vec<serde_json::Value> = Vec::new();
        for p in &pools {
            let payload = serde_json::json!({ "name": p }).to_string();
            if let Ok(result) =
                oxidefs_fuse::control::dispatch_control(&ctx, IocCmd::DatasetListNext, &payload)
            {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&result.payload) {
                    if let Some(arr) = v.get("datasets").and_then(|d| d.as_array()) {
                        all.extend(arr.iter().cloned());
                    }
                }
            }
        }
        // Filter by pool prefix and snapshot flag (client-side, same as
        // the non-mount path).
        let selected: Vec<serde_json::Value> = all
            .into_iter()
            .filter(|d| match pool {
                Some(p) => d
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.starts_with(p))
                    .unwrap_or(false),
                None => true,
            })
            .filter(|d| {
                snaps
                    || d.get("type")
                        .and_then(|t| t.as_str())
                        .map(|t| t != "snapshot")
                        .unwrap_or(true)
            })
            .collect();
        if json {
            println!("{}", serde_json::to_string_pretty(&selected)?);
        } else {
            println!(
                "{:<24} {:<11} {:<9} {:>12} {:>12} {:>12}",
                "NAME", "TYPE", "STATE", "USED", "REF", "AVAIL"
            );
            for d in &selected {
                let name = d.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let typ = d.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let state = d.get("state").and_then(|s| s.as_str()).unwrap_or("");
                let used = d.get("used").and_then(|u| u.as_u64()).unwrap_or(0);
                let ref_ = d.get("referenced").and_then(|u| u.as_u64()).unwrap_or(0);
                let avail = d.get("available").and_then(|u| u.as_u64()).unwrap_or(0);
                println!(
                    "{:<24} {:<11} {:<9} {:>12} {:>12} {:>12}",
                    name,
                    typ,
                    state,
                    zfs_nicenum_bytes(used),
                    zfs_nicenum_bytes(ref_),
                    zfs_nicenum_bytes(avail),
                );
            }
        }
        return Ok(());
    }

    // `-o` is validated before any output is produced (like the C
    // `zfs_parser_get_output`), so it fails with exit code 2 even when
    // `--json` is also requested.
    let columns = match output {
        Some(spec) => match oxidefs_user::dataset::parse_list_columns(spec) {
            Ok(cols) => cols,
            Err(bad_prop) => {
                eprintln!("bad property list: invalid property '{bad_prop}'");
                std::process::exit(2);
            }
        },
        None => oxidefs_user::dataset::default_list_columns(),
    };

    // Positional dataset names take precedence over `--pool` (a shorthand
    // this CLI adds). Like C `zfs list`, each name lists exactly that
    // dataset (no recursion without `-r`, which this parity scope does not
    // cover) — pool names included.
    let names: Vec<String> = if dataset.is_empty() {
        match pool {
            Some(p) => vec![p.to_string()],
            None => Vec::new(),
        }
    } else {
        dataset.iter().cloned().collect()
    };

    // Engine path (C `zfs list`): active when `OFS_ROOT` names the engine
    // root.  Every registered pool's datasets (or the named ones) render
    // through the same `zfs list` table renderer as the wire-parity path.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        let pools: Vec<String> = if names.is_empty() {
            let mut pools = oxidefs_fuse::engine::registered_pools(&root);
            pools.extend(oxidefs_fuse::spa_engine::spa_registered_pools(&root));
            pools.sort();
            pools.dedup();
            pools
        } else {
            let mut pools: Vec<String> = names
                .iter()
                .map(|n| n.split('/').next().unwrap_or(n).to_string())
                .collect();
            pools.sort();
            pools.dedup();
            pools
        };

        if pools.is_empty() {
            // C `zfs list` with no datasets: no table, message to stderr, rc 0.
            eprintln!("no datasets available");
            return Ok(());
        }

        // Selection: positional dataset names match exactly; `--pool`
        // selects that pool's whole subtree; neither selects every row.
        let by_name = !names.is_empty() && !dataset.is_empty();
        let by_pool = !names.is_empty() && dataset.is_empty() && pool.is_some();

        let mut rows: Vec<oxidefs_fuse::engine::DatasetRow> = Vec::new();
        for p in &pools {
            let pool_rows = if oxidefs_fuse::spa_engine::spa_pool_registered(&root, p) {
                // C-compatible SPA pool (spa_pools.json).
                match oxidefs_fuse::spa_engine::SpaPool::open(&root, p) {
                    Ok(pool) => oxidefs_fuse::spa_engine::dataset_rows(&pool, snaps),
                    Err(_) => {
                        if by_pool {
                            eprintln!("cannot open '{p}': dataset does not exist");
                            std::process::exit(1);
                        }
                        continue;
                    }
                }
            } else {
                // Separate-vdev engine pool (pools.json).
                match oxidefs_fuse::engine::Pool::open(&root, p, Txg::MINIMUM) {
                    Ok(pool) => oxidefs_fuse::engine::dataset_rows(&pool),
                    Err(_) => {
                        if by_pool {
                            eprintln!("cannot open '{p}': dataset does not exist");
                            std::process::exit(1);
                        }
                        continue;
                    }
                }
            };
            rows.extend(pool_rows.into_iter().filter(|r| {
                if by_name {
                    // Explicit names always list (C `zfs list
                    // head@tag`) — snapshots included.
                    names.iter().any(|n| n == &r.name)
                } else {
                    // Pool-tree enumeration: snapshots only with
                    // `--snaps` (C `zfs list` shows them only via
                    // `-r -t snapshot`).
                    snaps || !r.name.contains('@')
                }
            }));
        }

        // Named datasets that matched no row are an error (C `zfs list`);
        // the found rows still go to stdout first.
        let missing: Vec<String> = if by_name {
            names
                .iter()
                .filter(|n| !rows.iter().any(|r| &r.name == *n))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        if rows.is_empty() && missing.is_empty() {
            eprintln!("no datasets available");
            return Ok(());
        }
        if !rows.is_empty() {
            // C `zfs list` lists in name order.
            let mut rows = rows;
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            if json {
                let list: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "name": r.name,
                            "type": r.r#type,
                            "used": r.used,
                            "available": r.available,
                            "referenced": r.referenced,
                            "usedsnap": r.usedsnap,
                            "usedrefreserv": r.usedrefreserv,
                            "mountpoint": r.mountpoint,
                            "origin": r.origin,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                let cells: Vec<Vec<String>> =
                    rows.iter().map(|r| engine_row_cells(r, &columns)).collect();
                print!(
                    "{}",
                    oxidefs_user::dataset::render_dataset_list(&cells, &columns)
                );
            }
        }
        if !missing.is_empty() {
            for n in &missing {
                eprintln!("cannot open '{n}': dataset does not exist");
            }
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut datasets: Vec<oxidefs_user::DatasetInfo> = Vec::new();
    let mut had_error = false;
    if names.is_empty() {
        match oxidefs_user::dataset_list(None) {
            Ok(ds) => datasets.extend(ds),
            Err(_) => {}
        }
        if datasets.is_empty() {
            // C `zfs list` with no datasets: no table, message to stderr, rc 0.
            eprintln!("no datasets available");
            return Ok(());
        }
    } else {
        for name in &names {
            match oxidefs_user::dataset_info(name) {
                Ok(ds) => datasets.push(ds),
                Err(_) => {
                    eprintln!("cannot open '{name}': dataset does not exist");
                    had_error = true;
                }
            }
        }
    }

    // Per-pool `altroot` cache: the kernel does not return a `mountpoint`
    // property in the dataset nvlist, so mountpoints are derived from the
    // pool's `altroot` property.
    let mut altroot_cache: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut entries: Vec<(oxidefs_user::DatasetInfo, Option<String>)> = Vec::new();
    for ds in datasets {
        if !snaps && ds.is_snapshot() {
            continue;
        }
        let pool_name = ds.name.split('/').next().unwrap_or("").to_string();
        let altroot = altroot_of(&pool_name, &mut altroot_cache);
        entries.push((ds, altroot));
    }

    if entries.is_empty() {
        if had_error {
            // C `zfs list <names>` with every name failing: nothing on
            // stdout (the header is printed lazily with the first row).
            std::process::exit(1);
        }
        eprintln!("no datasets available");
        return Ok(());
    }

    if json {
        let list: Vec<serde_json::Value> = entries
            .iter()
            .map(|(ds, altroot)| {
                serde_json::json!({
                    "name": ds.name,
                    "type": ds.type_str(),
                    "used": ds.used(),
                    "available": ds.available(),
                    "referenced": ds.referenced(),
                    "mountpoint": ds.mountpoint(altroot.as_deref()),
                    "origin": ds.origin(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        if had_error {
            std::process::exit(1);
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|(ds, altroot)| {
            oxidefs_user::dataset::dataset_list_row(ds, &columns, altroot.as_deref())
        })
        .collect();
    print!(
        "{}",
        oxidefs_user::dataset::render_dataset_list(&rows, &columns)
    );
    if had_error {
        std::process::exit(1);
    }
    Ok(())
}

/// Reads the pool `altroot` property (nested `{value, source}` nvlist),
/// caching the result per pool name.
fn altroot_of(
    pool_name: &str,
    cache: &mut std::collections::HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(v) = cache.get(pool_name) {
        return v.clone();
    }
    let value = oxidefs_user::pool_get_props(pool_name)
        .ok()
        .and_then(|props| {
            props
                .get_nvlist("altroot")
                .and_then(|n| n.get_string("value"))
                .or_else(|| props.get_string("altroot"))
                .map(|s| s.to_string())
        });
    cache.insert(pool_name.to_string(), value.clone());
    value
}

/// Resolve a C `zfs destroy` snapshot spec (`tag`, `A%B`, `%A`, `A%`,
/// `%`, comma lists) against the head's snapshot names — the C
/// `zfs_iter_snapspec_v2` semantics: each comma part resolves
/// independently; a part whose endpoint the head does not have contributes
/// nothing (C swallows the per-part ENOENT in `gather_snapshots`), and only
/// a spec that matches nothing reads `could not find any snapshots to
/// destroy`.  `*` is a literal tag in C (never a wildcard).
fn resolve_snap_tags(
    snapnames: &std::collections::BTreeMap<String, u64>,
    spec: &str,
) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in spec.split(',') {
        if part.is_empty() {
            // C: an empty part fails to open (ENOENT) and contributes
            // nothing; the other parts still resolve.
            continue;
        }
        if let Some(p) = part.find('%') {
            let first = &part[..p];
            let last = &part[p + 1..];
            // C: a named last endpoint the head lacks makes the part
            // ENOENT (it contributes nothing; the others still do).
            if !last.is_empty() && !snapnames.contains_key(last) {
                continue;
            }
            let mut part_tags: Vec<String> = Vec::new();
            let mut seen_first = first.is_empty(); // `%…` starts at the earliest
            for tag in snapnames.keys() {
                if !seen_first && !first.is_empty() && tag.as_str() == first {
                    seen_first = true;
                }
                if seen_first {
                    part_tags.push(tag.clone());
                }
                if !last.is_empty() && tag.as_str() == last {
                    break; // `…%` ends at the last (inclusive)
                }
            }
            // A first endpoint the head lacks matches nothing.
            if seen_first {
                tags.extend(part_tags);
            }
        } else if snapnames.contains_key(part) {
            // C: a single name the head lacks contributes nothing (the
            // per-part ENOENT is swallowed; the others still resolve).
            tags.push(part.to_string());
        }
    }
    tags
}

/// Map one engine [`oxidefs_fuse::engine::DatasetRow`] to the requested
/// `zfs list` cells (in column order).  Size cells use the `ZFS_NICENUM_BYTES`
/// variant (e.g. `0` → `"0B"`), matching `zfs list`.  A snapshot row renders
/// `AVAIL` / `USEDSNAP` / `USEDREFRESERV` as `-` (C `zfs list`).
fn engine_row_cells(
    row: &oxidefs_fuse::engine::DatasetRow,
    columns: &[oxidefs_user::dataset::ListColumn],
) -> Vec<String> {
    let is_snap = row.r#type == "snapshot";
    columns
        .iter()
        .map(|col| match col.header {
            "NAME" => row.name.clone(),
            "TYPE" => row.r#type.clone(),
            "USED" => zfs_nicenum_bytes(row.used),
            "AVAIL" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.available)
                }
            }
            "REFER" => zfs_nicenum_bytes(row.referenced),
            "USEDSNAP" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.usedsnap)
                }
            }
            "USEDREFRESERV" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.usedrefreserv)
                }
            }
            "MOUNTPOINT" => row.mountpoint.clone(),
            "ORIGIN" => row.origin.clone(),
            _ => "-".to_string(),
        })
        .collect()
}

fn cmd_destroy(
    name: &str,
    recursive: bool,
    force: bool,
    defer: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(name)?;

    let payload = serde_json::json!({
        "name": name,
        "recursive": recursive,
        "force": force || recursive,
        // D16: the fuse/dispatch path keeps its pre-`-d` behavior; the flag
        // is recorded for the payload consumer.
        "defer": defer,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Destroy.to_string(),
        cmd_num: ZFS_IOC_DESTROY,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Destroy, &desc, json);
    }

    // Engine path (C `zfs destroy` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The pool root, a held dataset,
    // and (without `-R`) a non-empty dataset are all refused with the
    // OpenZFS wording (EPEM / EBUSY).
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        let pool_name = name.split('/').next().unwrap_or(name);
        // D16 (C `destroy -d` sets `type = ZFS_TYPE_SNAPSHOT`): a name
        // without `@` is refused BEFORE any pool open (probed: the message
        // fires even for an existing filesystem).
        if defer && !name.contains('@') {
            eprintln!("cannot open '{name}': missing '@' delimiter in snapshot name");
            std::process::exit(1);
        }
        // C-compatible SPA pools (spa_pools.json) route through the
        // Spa/DslPool path, matching `ofs create`.
        if oxidefs_fuse::spa_engine::spa_pool_registered(&root, pool_name) {
            let res =
                oxidefs_fuse::spa_engine::SpaPool::open(&root, pool_name).and_then(|mut pool| {
                    pool.spa
                        .destroy_dataset(name, recursive || force, defer)
                        .and_then(|_| {
                            // Commit the reclamation (K4): the txg sync
                            // re-packs the C-visible MOS (dropping the
                            // dataset's dnode-array slots) and rewrites the
                            // labels — see `ofs create` above.
                            pool.sync()
                        })
                });
            if let Err(e) = res {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("destroy", name, &e)
                );
                std::process::exit(1);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }

        // K5 (C `zfs destroy head@spec`): the snapshot path.  The tag
        // spec follows C `zfs_iter_snapspec_v2` (`tag`, `A%B`, `%A`,
        // `A%`, `%`, comma lists; `*` is a LITERAL tag, never a
        // wildcard).  The clone gate wins over the hold gate (probed).
        if name.contains('@') {
            let (head, spec) = name.rsplit_once('@').expect("checked above");
            let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
                Ok(p) => p,
                Err(_) => {
                    eprintln!("cannot open '{head}': dataset does not exist");
                    std::process::exit(1);
                }
            };
            let doomed: Vec<String> = match pool.dataset(head) {
                Some(head_ds) => resolve_snap_tags(&head_ds.snapnames, spec),
                None => {
                    eprintln!("cannot open '{head}': dataset does not exist");
                    std::process::exit(1);
                }
            };
            if doomed.is_empty() {
                eprintln!("could not find any snapshots to destroy; check snapshot names.");
                std::process::exit(1);
            }
            // Pass 1: the clone gate (C checks dependent clones before
            // holds — a snapshot with both reads the clone message).
            // Skipped by `-d` (C `lzc_destroy_snaps(nv, defer, &err)`
            // bypasses the gates in the kernel — probed: both a held
            // snapshot and a cloned one defer silently).
            if !defer {
                for tag in &doomed {
                    let snap = format!("{head}@{tag}");
                    let mut clones: Vec<String> = pool
                        .pool
                        .datasets()
                        .values()
                        .filter(|d| d.prop_origin() == snap)
                        .map(|d| d.name.clone())
                        .collect();
                    if clones.is_empty() {
                        continue;
                    }
                    if recursive || force {
                        clones.sort();
                        for c in &clones {
                            if let Err(e) = pool.destroy_dataset(c, Txg::MINIMUM, true, false) {
                                eprintln!(
                                    "{}",
                                    oxidefs_fuse::engine::error_message("destroy", c, &e)
                                );
                                std::process::exit(1);
                            }
                        }
                    } else {
                        clones.sort();
                        let list = clones.join("\n");
                        eprintln!(
                            "cannot destroy '{snap}': snapshot has dependent clones\n\
                             use '-R' to destroy the following datasets:\n{list}"
                        );
                        std::process::exit(1);
                    }
                }
                // Pass 2: the hold gate (C wording: no quotes, `destroy
                // snapshot <name>`).
                for tag in &doomed {
                    let snap = format!("{head}@{tag}");
                    if pool.holds(&snap).map(|h| !h.is_empty()).unwrap_or(false) {
                        eprintln!(
                            "cannot destroy snapshot {snap}: it's being held. Run 'zfs holds -r {snap}' to see holders."
                        );
                        std::process::exit(1);
                    }
                }
            }
            // The destroys (C `zfs destroy head@tag`: silent on success;
            // `-d` rides C's deferred path — the gates above are skipped).
            for tag in &doomed {
                let snap = format!("{head}@{tag}");
                if let Err(e) = pool.destroy_dataset(&snap, Txg::MINIMUM, false, defer) {
                    eprintln!(
                        "{}",
                        oxidefs_fuse::engine::error_message("destroy", &snap, &e)
                    );
                    std::process::exit(1);
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }

        let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("destroy", name, &e)
                );
                std::process::exit(1);
            }
        };
        if let Err(e) = pool.destroy_dataset(name, Txg::MINIMUM, recursive || force, false) {
            // Distinguish the refusal causes with the OpenZFS wording (C
            // `zfs destroy`): the pool root reads "operation does not apply
            // to pools" (EPERM); a live hold reads "dataset is busy" (EBUSY);
            // surviving children read "filesystem has children" plus the
            // child list (EBUSY).
            let full = pool
                .pool
                .resolve_name(name)
                .unwrap_or_else(|_| name.to_string());
            let prefix = format!("{full}/");
            let mut children: Vec<String> = pool
                .pool
                .datasets()
                .values()
                .filter(|d| d.name.starts_with(&prefix))
                .map(|d| d.name.clone())
                .collect();
            children.sort();
            // C lists the head's own snapshots (tag order) after the
            // children — a head with only snapshots still reads
            // "filesystem has children".
            if let Some(head_ds) = pool.pool.datasets().values().find(|d| d.name == full) {
                for tag in head_ds.snapnames.keys() {
                    children.push(format!("{full}@{tag}"));
                }
            }
            let has_hold = pool.holds(name).map(|h| !h.is_empty()).unwrap_or(false);
            let msg = if matches!(e, Error::NotPermitted) && name == pool_name {
                format!(
                    "cannot destroy '{name}': operation does not apply to pools\n\
                     use 'zfs destroy -r {name}' to destroy all datasets in the pool\n\
                     use 'zpool destroy {name}' to destroy the pool itself"
                )
            } else if matches!(e, Error::TemporarilyUnavailable)
                && !has_hold
                && !children.is_empty()
            {
                let list = children.join("\n");
                format!(
                    "cannot destroy '{name}': filesystem has children\n\
                     use '-r' to destroy the following datasets:\n{list}"
                )
            } else {
                oxidefs_fuse::engine::error_message("destroy", name, &e)
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("{name} will be destroyed");
        println!(
            "  recursive: {}",
            if recursive || force { "yes" } else { "no" }
        );
        println!("  force:     {}", if force { "yes" } else { "no" });
        println!(
            "  command:   {} (0x{:06x})",
            IocCmd::Destroy,
            ZFS_IOC_DESTROY
        );
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Engine-mode handlers (active when `OFS_ROOT` names the engine root)
// ─────────────────────────────────────────────────────────────────────

/// The C `zfs hold` usage text (stderr after `tag may not start with '.'`,
/// rc 2) — probed byte-exact from live OpenZFS 2.4.4 (the `hold` line is
/// tab-indented; `zfs_main.c` line 412 + the `usage()` footer).
const HOLD_USAGE: &str = "usage:\n\thold [-r] <tag> <snapshot> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]";

/// Hold a snapshot tag on a dataset (C `zfs hold <tag> <ds>`) — engine
/// mode only: holds gate `destroy` (C `dsl_destroy_head_check` → EBUSY).
///
/// With `-r` (C `zfs hold -r`, K5 §8 D12) the tag is held on `<head>@<snap>`
/// and on every descendant `child@snap` that exists.
fn cmd_hold(tag: &str, dataset: &str, recursive: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: hold is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // D17 (C `zfs_do_hold_rele_impl`, hold-only): the `.`-reserved tag
    // prefix is a command-level error — real zfs prints this, the usage,
    // and exits 2 (C `usage(B_FALSE)`; the release side has no such check).
    if tag.starts_with('.') {
        eprintln!("tag may not start with '.'");
        eprintln!("{HOLD_USAGE}");
        std::process::exit(2);
    }
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("hold", dataset, &e)
            );
            std::process::exit(1);
        }
    };
    let result = if recursive {
        pool.hold_recursive(dataset, tag, Txg::MINIMUM)
    } else {
        pool.hold(dataset, tag, Txg::MINIMUM)
    };
    if let Err(e) = result {
        let msg = if matches!(e, Error::TagTooLong) {
            // C `zfs_hold_nvl` E2BIG → `EZFS_TAGTOOLONG` (byte-pinned in S08;
            // holds-only, so it is *not* the shared `error_message`).
            format!("cannot hold snapshot '{dataset}': tag too long")
        } else if recursive {
            hold_recursive_error(&pool, dataset, tag, &e)
        } else {
            oxidefs_fuse::engine::error_message("hold", dataset, &e)
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs hold`: silent on success.
    Ok(())
}

/// Release a held tag from a dataset (C `zfs release <tag> <ds>`) — engine
/// mode only.
///
/// With `-r` (C `zfs release -r`, K5 §8 D13) the tag is released from
/// `<head>@<snap>` and every descendant `child@snap` that exists.
///
/// Note: unlike `hold`, C `zfs release` has **no** `.`-reserved tag check
/// (C `zfs_do_hold_rele_impl`: the check is `holding`-only) — a dot-tag
/// release is a plain not-held tag, `no such tag on this dataset`.
fn cmd_release(tag: &str, dataset: &str, recursive: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: release is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("release", dataset, &e)
            );
            std::process::exit(1);
        }
    };
    let result = if recursive {
        pool.release_recursive(dataset, tag, Txg::MINIMUM)
    } else {
        pool.release(dataset, tag, Txg::MINIMUM)
    };
    if let Err(e) = result {
        let msg = if recursive {
            release_recursive_error(&pool, dataset, &e)
        } else if matches!(e, Error::NotFound) {
            // The dataset exists but the tag is not held (C `zfs release`).
            format!("cannot release '{dataset}@{tag}': hold does not exist")
        } else {
            oxidefs_fuse::engine::error_message("release", dataset, &e)
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs release`: silent on success.
    Ok(())
}

/// List the user holds on a snapshot (C `zfs holds [-rHp] <snap>`) — engine
/// mode only.
///
/// C `zfs_do_holds` order: (1) the `@`-delimited check — a non-snapshot
/// argument is `'<x>' is not a snapshot` (rc 1); (2) `zfs_for_each` collects
/// the holds — a missing head reads `cannot open '<name>': dataset does not
/// exist` (rc 1); (3) the rows are printed (C `print_holds`); (4) an empty
/// collection prints `no datasets available` (stderr). Every error case is rc
/// 1, except the recursive "head exists but no node carries the snapshot" case
/// (C `zfs_for_each` over a present head succeeds → rc 0).
fn cmd_holds(snap: &str, recursive: bool, scripted: bool, parsable: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: holds is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // C `zfs_do_holds`: the `@` check precedes any open (C `strchr`).
    if snap.split_once('@').is_none() {
        eprintln!("'{snap}' is not a snapshot");
        print!(
            "{}",
            oxidefs_fuse::engine::holds_stdout(&[], scripted, parsable)
        );
        eprintln!("no datasets available");
        std::process::exit(1);
    }
    let head = snap.split_once('@').map(|(h, _)| h).unwrap();
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = head.split('/').next().unwrap_or(head);
    let pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(p) => p,
        Err(_) => {
            // The pool (hence the head) is missing — C `zfs_for_each` →
            // `cannot open '<name>': dataset does not exist`.
            let name = if recursive { head } else { snap };
            eprintln!("cannot open '{name}': dataset does not exist");
            print!(
                "{}",
                oxidefs_fuse::engine::holds_stdout(&[], scripted, parsable)
            );
            eprintln!("no datasets available");
            std::process::exit(1);
        }
    };
    match pool.holds_on(snap, recursive) {
        Ok(rows) => {
            print!(
                "{}",
                oxidefs_fuse::engine::holds_stdout(&rows, scripted, parsable)
            );
            if rows.is_empty() {
                // Recursive: the head exists but no node has `@snap` — C
                // `zfs_for_each` succeeded (rc 0) with an empty collection.
                // (Non-recursive can't reach here: it either returns one row
                // or errored above.)
                eprintln!("no datasets available");
                return Ok(());
            }
            Ok(())
        }
        Err(e) => {
            if matches!(e, Error::DatasetNotFound) {
                // Head missing (recursive) or `head@snap` missing
                // (non-recursive) — C names the truncated head for `-r`.
                let name = if recursive { head } else { snap };
                eprintln!("cannot open '{name}': dataset does not exist");
            } else {
                eprintln!("{}", oxidefs_fuse::engine::error_message("holds", snap, &e));
            }
            print!(
                "{}",
                oxidefs_fuse::engine::holds_stdout(&[], scripted, parsable)
            );
            eprintln!("no datasets available");
            std::process::exit(1);
        }
    }
}

/// K5 §8 D12 — the recursive-hold error text (C `zfs hold -r` /
/// `zfs_hold_nvl`), distinct from the shared `error_message` (which maps
/// `AlreadyExists` → "dataset already exists" — correct for create/clone, but
/// a hold reports the already-held tag, `tag already exists on this dataset`).
///
/// The error names the *specific* snapshot (C `zfs_hold_nvl` reports the
/// kernel's per-snapshot EEXIST with that snapshot's name — probed: a
/// child-only hold reads `cannot hold snapshot '<child>@<snap>'`), and the
/// two missing-dataset cases keep the C wording (probed, zfs 2.4.4):
/// the head itself is missing → `cannot open '<head>': dataset does not
/// exist` (the `@snap` suffix is *not* in the reported name); the head exists
/// but no node carries the snapshot → `cannot hold snapshot '<head>@<snap>':
/// dataset does not exist` (C `zfs_hold`'s empty collection, ENOENT).
fn hold_recursive_error(
    pool: &oxidefs_fuse::engine::Pool,
    dataset: &str,
    tag: &str,
    e: &Error,
) -> String {
    match e {
        Error::TagTooLong => {
            // C `zfs_hold_nvl` E2BIG → `EZFS_TAGTOOLONG` (the recursive
            // check phase rejects it in the first node).
            format!("cannot hold snapshot '{dataset}': tag too long")
        }
        Error::AlreadyExists => {
            let name = pool
                .first_held_recursive(dataset, tag)
                .unwrap_or_else(|| dataset.to_string());
            format!("cannot hold snapshot '{name}': tag already exists on this dataset")
        }
        Error::DatasetNotFound => {
            let head = dataset.rsplit_once('@').map(|(h, _)| h).unwrap_or(dataset);
            if pool.dataset(head).is_none() {
                format!("cannot open '{head}': dataset does not exist")
            } else {
                format!("cannot hold snapshot '{dataset}': dataset does not exist")
            }
        }
        Error::InvalidArgument if !dataset.contains('@') => {
            format!("'{dataset}' is not a snapshot")
        }
        other => oxidefs_fuse::engine::error_message("hold", dataset, other),
    }
}

/// K5 §8 D13 — the recursive-release error text (C `zfs release -r`).
///
/// The message always names the **head** snapshot (C `zfs_release` builds
/// the error from `zhp->zfs_name`); the *wording* is the **last** node's
/// error (C `ha.error`, overwritten per node, head first) — probed, zfs
/// 2.4.4: not-held (C ESRCH) → `no such tag on this dataset`, snapshot
/// missing (C ENOENT) → `dataset does not exist`; a missing head reads
/// `cannot open '<head>': dataset does not exist` (the `@snap` suffix is not
/// in the reported name).
fn release_recursive_error(pool: &oxidefs_fuse::engine::Pool, dataset: &str, e: &Error) -> String {
    match e {
        Error::NotFound => {
            format!("cannot release hold from snapshot '{dataset}': no such tag on this dataset")
        }
        Error::DatasetNotFound => {
            let head = dataset.rsplit_once('@').map(|(h, _)| h).unwrap_or(dataset);
            if pool.dataset(head).is_none() {
                format!("cannot open '{head}': dataset does not exist")
            } else {
                format!("cannot release hold from snapshot '{dataset}': dataset does not exist")
            }
        }
        Error::InvalidArgument if !dataset.contains('@') => {
            format!("'{dataset}' is not a snapshot")
        }
        other => oxidefs_fuse::engine::error_message("release", dataset, other),
    }
}

/// Split a dataset-root-relative `path` into (parent, leaf): the parent is
/// root-relative (possibly empty, meaning the dataset root) and the leaf is
/// the final component.
fn split_path(path: &str) -> (&str, &str) {
    let p = path.trim_start_matches('/').trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, leaf)) => (parent, leaf),
        None => ("", p),
    }
}

/// The POSIX-style error detail for a ZPL I/O failure (the wording the C
/// tooling expects after `cannot <op> '<path>':`).
fn fs_error_detail(e: &Error) -> String {
    match e {
        Error::NotFound | Error::DatasetNotFound => "no such file or directory".to_string(),
        Error::AlreadyExists => "file exists".to_string(),
        Error::NotEmpty => "directory not empty".to_string(),
        Error::NotADirectory => "not a directory".to_string(),
        Error::IsADirectory => "is a directory".to_string(),
        Error::NotPermitted => "operation not permitted".to_string(),
        Error::NotSupported => "operation not supported".to_string(),
        Error::NoSpaceLeft => "no space left on device".to_string(),
        other => other.to_string(),
    }
}

/// Open a ZPL dataset by name under the engine root (C `zfs_mount`),
/// failing with the OpenZFS wording (rc 1) when it is missing.
fn fs_mount(dataset: &str) -> oxidefs_fuse::engine::Zfs {
    let root = oxidefs_fuse::engine::default_root();
    match oxidefs_fuse::engine::zpl_mount(&root, dataset, Txg::MINIMUM) {
        Ok(zfs) => zfs,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("open", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// Open the dataset and run `f` over it, mapping an engine error to the
/// `cannot <op> '<path>': <detail>` line (rc 1) — silent on success.
fn fs_run(
    op: &str,
    dataset: &str,
    path: &str,
    f: impl FnOnce(&mut oxidefs_fuse::engine::Zfs) -> OxideResult<()>,
) {
    let mut zfs = fs_mount(dataset);
    if let Err(e) = f(&mut zfs) {
        eprintln!("cannot {op} '{path}': {}", fs_error_detail(&e));
        std::process::exit(1);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Property set / get (C `zfs set` / `zfs get`; engine mode)
// ─────────────────────────────────────────────────────────────────────

/// Parse an integer property value (C `zfs_nicestrtonum`): a plain number or
/// a nicenum size (`8K`, `10G`, ...). `bail!` on garbage (C `EZFS_BADPROP`).
fn parse_int_prop(prop: &str, raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let last = *trimmed
        .as_bytes()
        .last()
        .ok_or_else(|| anyhow::anyhow!("invalid value for '{prop}'"))?;
    let (digits, mult) = match last {
        c if c.is_ascii_digit() => (trimmed, 1u64),
        b'b' | b'B' => (&trimmed[..trimmed.len() - 1], 1u64),
        b'k' | b'K' => (&trimmed[..trimmed.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&trimmed[..trimmed.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&trimmed[..trimmed.len() - 1], 1u64 << 30),
        b't' | b'T' => (&trimmed[..trimmed.len() - 1], 1u64 << 40),
        b'p' | b'P' => (&trimmed[..trimmed.len() - 1], 1u64 << 50),
        _ => bail!("invalid value for '{prop}'"),
    };
    let value = digits
        .trim()
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("invalid value for '{prop}'"))?;
    Ok(value * mult)
}

/// `zfs set <prop>=<value> <ds>` (engine mode). Silent on success; a missing
/// dataset is `cannot open …` (exit 1), and read-only / unknown / bad-value
/// rejections use the C `zfs set` wording (exit 255).
fn cmd_set(prop_value: &str, dataset: &str) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: set is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    let (prop, raw) = prop_value
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("missing property=value argument (expected KEY=VALUE)"))?;
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    // Open the pool first (C `zfs set` resolves the dataset via `zfs_for_each`
    // before `zfs_prop_set` runs the readonly / unknown / value gates) — a
    // missing pool/dataset is a `cannot open` path (exit 1), so it precedes
    // the value and property gates.
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            let (code, msg) = set_error(dataset, prop, raw, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    // Build the typed value from the registry kind (C `zfs set` parses the
    // value against the property's type before the DSL gate). A bad numeric
    // value is the C `bad numeric value '<raw>'` wording (exit 255).
    let value = match oxidefs_fuse::engine::prop_desc(prop) {
        Some(desc) if desc.kind == oxidefs_fuse::engine::DslPropKind::Int => {
            match parse_int_prop(prop, raw) {
                Ok(v) => oxidefs_fuse::engine::DslPropValue::Int(v),
                Err(_) => {
                    let (code, msg) = set_error(dataset, prop, raw, &Error::InvalidArgument);
                    eprintln!("{msg}");
                    std::process::exit(code);
                }
            }
        }
        Some(desc) if desc.kind == oxidefs_fuse::engine::DslPropKind::Str => {
            oxidefs_fuse::engine::DslPropValue::Str(raw.to_string())
        }
        // Derived and unknown carry a placeholder value; the DSL rejects them
        // (read-only / `invalid property`) with the C wording below.
        _ => oxidefs_fuse::engine::DslPropValue::Str(raw.to_string()),
    };
    if let Err(e) = pool.set_property(dataset, prop, value, Txg::MINIMUM) {
        let (code, msg) = set_error(dataset, prop, raw, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    // C `zfs set`: silent on success.
    Ok(())
}

/// C `zfs set` error (C `zfs_prop_set`'s `cannot set property for '<name>'`
/// + the aux): read-only → `'<prop>' is readonly`, unknown →
/// `invalid property '<prop>'`, a bad value → `bad numeric value '<raw>'`
/// (all exit 255); a missing dataset is a separate `cannot open` path (exit 1).
/// Returns the exit code and the message to print.
fn set_error(dataset: &str, prop: &str, raw: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (
            1,
            format!("cannot open '{dataset}': dataset does not exist"),
        ),
        Error::NotFound => (
            255,
            format!("cannot set property for '{dataset}': invalid property '{prop}'"),
        ),
        Error::InvalidArgument if oxidefs_fuse::engine::prop_is_derived(prop) => (
            255,
            format!("cannot set property for '{dataset}': '{prop}' is readonly"),
        ),
        Error::InvalidArgument => (
            255,
            format!("cannot set property for '{dataset}': bad numeric value '{raw}'"),
        ),
        other => (
            1,
            oxidefs_fuse::engine::error_message("set property for", dataset, &other),
        ),
    }
}

/// `zfs get <prop>... <ds>` (engine mode). With `-o value`, print the
/// value(s) (C `zfs get -o value`); otherwise a `NAME PROPERTY VALUE SOURCE`
/// table (C `zfs get` default, header elided with `-H`). An unknown property
/// is a `bad property list` (exit 2); a missing dataset is `cannot open`
/// (exit 1).
fn cmd_get(props: &[String], dataset: &str, header: bool, output: Option<&str>) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: get is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(dataset)?;
    // Validate the property list up-front (C `zfs get`'s `zprop_get_list`
    // runs before the dataset is opened, so `get bogus <missing-ds>` is a
    // `bad property list` — exit 2 — not a missing-dataset error). `all`
    // expands to the registry and is accepted.
    if let Some(bad) = props
        .iter()
        .find(|p| p.as_str() != "all" && !oxidefs_fuse::engine::prop_known(p.as_str()))
    {
        eprintln!("bad property list: invalid property '{bad}'");
        std::process::exit(2);
    }
    let value_only = output.is_some_and(|o| o == "value");
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            let (code, msg) = get_error(dataset, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    let rows = match pool.get_properties(dataset, props) {
        Ok(rows) => rows,
        Err(e) => {
            let (code, msg) = get_error(dataset, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    if value_only {
        for row in &rows {
            println!("{}", row.value);
        }
        return Ok(());
    }
    print!("{}", render_get_table(dataset, &rows, header));
    Ok(())
}

/// C `zfs get` error wording: a missing dataset → `cannot open '<ds>':
/// dataset does not exist` (exit 1). An unknown property is rejected up-front
/// in `cmd_get` (C's `bad property list`, exit 2) before the dataset is
/// opened, so it does not reach this path.
fn get_error(dataset: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (
            1,
            format!("cannot open '{dataset}': dataset does not exist"),
        ),
        other => (
            1,
            oxidefs_fuse::engine::error_message("get", dataset, &other),
        ),
    }
}

/// Render the `zfs get` table (C default: `NAME PROPERTY VALUE SOURCE`,
/// two-space separated, columns sized to the widest cell).
fn render_get_table(
    dataset: &str,
    rows: &[oxidefs_fuse::engine::PropertyRow],
    header: bool,
) -> String {
    let name_w = "NAME".len().max(dataset.len());
    let prop_w = "PROPERTY"
        .len()
        .max(rows.iter().map(|r| r.prop.len()).max().unwrap_or(0));
    let value_w = "VALUE"
        .len()
        .max(rows.iter().map(|r| r.value.len()).max().unwrap_or(0));
    let source_w = "SOURCE"
        .len()
        .max(rows.iter().map(|r| r.source.len()).max().unwrap_or(0));
    let line = |a: &str, b: &str, c: &str, d: &str| {
        format!(
            "{:<nw$}  {:<pw$}  {:<vw$}  {:<sw$}\n",
            a,
            b,
            c,
            d,
            nw = name_w,
            pw = prop_w,
            vw = value_w,
            sw = source_w
        )
    };
    let mut out = String::new();
    if header {
        out.push_str(&line("NAME", "PROPERTY", "VALUE", "SOURCE"));
    }
    for row in rows {
        out.push_str(&line(dataset, &row.prop, &row.value, &row.source));
    }
    out
}

/// `zfs rename <source> <target>` (engine mode). The gates run in C's order
/// (`zfs_do_rename` → `zfs_rename` → `check_parents` → `dsl_dir_rename_check`),
/// with the live-OpenZFS (2.4.4) wording pinned:
///
/// - no-op (identical names) → rc 0, silent;
/// - snapshot source → MVP gap (C renames the tag; the engine refuses);
/// - target with `@` → `cannot rename to '<t>': snapshot delimiter '@' is not expected here`;
/// - target without `/` → `cannot create '<t>': missing dataset name`;
/// - missing source → `cannot open '<s>': dataset does not exist`;
/// - cross-pool / target parent missing (C's `check_parents` bucket, before
///   the same-pool gate) → `cannot create '<t>': no such pool '<pool>'` /
///   `cannot create '<t>': parent does not exist`;
/// - cross-pool (parent present) → `cannot rename to '<t>': datasets must be within same pool`;
/// - descendant target → `cannot rename to '<t>': New dataset name cannot be a descendant of current dataset name`;
/// - target exists → `cannot rename '<s>': dataset already exists`.
///
/// All failures are rc 1 (C `zfs_do_rename`'s `ret = (zfs_rename(...) != 0)`);
/// success is silent.
fn cmd_rename(source: &str, target: &str) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: rename is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // C `zfs_rename`: "if we have the same exact name, just return success".
    if source == target {
        return Ok(());
    }
    validate_dataset_name(source)?;
    validate_dataset_name(target)?;
    // MVP scope: C also renames a snapshot's tag (`head@s1` → `head@s2`);
    // the engine head-rename only (documented gap).
    if source.contains('@') {
        eprintln!("cannot rename '{source}': snapshot rename is not supported (engine gap)");
        std::process::exit(1);
    }
    // C `zfs_validate_name` on a non-snapshot source: a `@` in the target is
    // rejected before `check_parents` (C `snapshot delimiter '@' is not
    // expected here`).
    if target.contains('@') {
        eprintln!("cannot rename to '{target}': snapshot delimiter '@' is not expected here");
        std::process::exit(1);
    }
    // C `check_parents`'s first gate: the target must be pool-qualified
    // (C `missing dataset name`).
    let (dst_pool, parent) = match target.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => (
            target.split('/').next().unwrap_or(target).to_string(),
            parent.to_string(),
        ),
        _ => {
            eprintln!("cannot create '{target}': missing dataset name");
            std::process::exit(1);
        }
    };
    let root = oxidefs_fuse::engine::default_root();
    let src_pool = source.split('/').next().unwrap_or(source).to_string();
    // C `zfs_open` on the source: the pool, then the dataset.
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, &src_pool, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(Error::PoolNotFound) => {
            eprintln!("cannot open '{source}': no such pool");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("rename", source, &e)
            );
            std::process::exit(1);
        }
    };
    if pool.dataset_dsobj(source).is_err() {
        eprintln!("cannot open '{source}': dataset does not exist");
        std::process::exit(1);
    }
    // C `check_parents` on the target (before the same-pool gate): the target
    // pool and, when deeper than the pool root, the target's parent dataset
    // must exist.
    let parent_exists = if dst_pool == src_pool {
        parent == dst_pool || pool.dataset_dsobj(&parent).is_ok()
    } else {
        match oxidefs_fuse::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM) {
            Ok(dst) => parent == dst_pool || dst.dataset_dsobj(&parent).is_ok(),
            Err(_) => false,
        }
    };
    if !parent_exists {
        if dst_pool != src_pool
            && oxidefs_fuse::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM).is_err()
        {
            eprintln!("cannot create '{target}': no such pool '{dst_pool}'");
        } else {
            eprintln!("cannot create '{target}': parent does not exist");
        }
        std::process::exit(1);
    }
    // C `zfs_rename`'s CROSSTARGET gate (the pool prefixes differ).
    if dst_pool != src_pool {
        eprintln!("cannot rename to '{target}': datasets must be within same pool");
        std::process::exit(1);
    }
    // C `is_descendant` (`old` + `/` prefix, so the sibling `data2` does not
    // match).
    if target.len() > source.len()
        && target.starts_with(source)
        && target.as_bytes()[source.len()] == b'/'
    {
        eprintln!("cannot rename to '{target}': New dataset name cannot be a descendant of current dataset name");
        std::process::exit(1);
    }
    // C `dsl_dir_rename_check`'s EEXIST (`mynewname == NULL`).
    if pool.dataset_dsobj(target).is_ok() {
        eprintln!("cannot rename '{source}': dataset already exists");
        std::process::exit(1);
    }
    // The verb (silent on success, C `zfs rename`).
    if let Err(e) = pool.rename(source, target, Txg::MINIMUM) {
        let (code, msg) = rename_error(source, target, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    Ok(())
}

/// C `zfs rename` error wording for the DSL-level failures that pass the CLI
/// pre-gates (all rc 1 — C `zfs_do_rename`'s boolean return).
fn rename_error(source: &str, target: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (1, format!("cannot open '{source}': dataset does not exist")),
        Error::AlreadyExists => (
            1,
            format!("cannot rename '{source}': dataset already exists"),
        ),
        Error::InvalidArgument => (1, format!("cannot rename to '{target}': invalid name")),
        other => (
            1,
            oxidefs_fuse::engine::error_message("rename", source, &other),
        ),
    }
}

/// The ZPL file-system I/O surface (the D04 data plane): one sub-command
/// per VFS op, driven through the engine's ZPL dataset vdev.
fn cmd_fs(op: &FsOp) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: fs I/O is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    let txg = Txg::MINIMUM;
    let now = oxidefs_fuse::engine::FIXED_NOW;
    match op {
        FsOp::Format { dataset, size } => {
            validate_dataset_name(dataset)?;
            let size = parse_volume_size(size)?;
            let root = oxidefs_fuse::engine::default_root();
            if let Err(e) = oxidefs_fuse::engine::zpl_create(&root, dataset, size, txg) {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("create", dataset, &e)
                );
                std::process::exit(1);
            }
            // C `zfs create`: silent on success.
            Ok(())
        }
        FsOp::Create { dataset, path } => {
            fs_run("create", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_fuse::engine::resolve_path(zfs, parent, txg)?;
                zfs.create(parent_zoid, leaf.as_bytes(), txg, now, 0, 0, 0o644)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Mkdir { dataset, path } => {
            fs_run("mkdir", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_fuse::engine::resolve_path(zfs, parent, txg)?;
                zfs.mkdir(parent_zoid, leaf.as_bytes(), txg, now, 0, 0, 0o755)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Write {
            dataset,
            path,
            data,
            file,
            offset,
        } => {
            let payload: Vec<u8> = match (data, file) {
                (Some(d), None) => d.as_bytes().to_vec(),
                (None, Some(f)) => {
                    std::fs::read(f).map_err(|e| anyhow::anyhow!("cannot read '{f}': {e}"))?
                }
                _ => bail!("write requires exactly one of --data or --file"),
            };
            fs_run("write", dataset, path, |zfs| {
                let zoid = oxidefs_fuse::engine::resolve_path(zfs, path, txg)?;
                zfs.write(zoid, *offset, &payload, txg, now)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Read {
            dataset,
            path,
            offset,
            len,
        } => {
            let zfs = fs_mount(dataset);
            let data = (|| -> OxideResult<Vec<u8>> {
                let zoid = oxidefs_fuse::engine::resolve_path(&zfs, path, txg)?;
                let size = zfs.getattr(zoid, txg)?.st_size;
                let len = len.unwrap_or_else(|| size.saturating_sub(*offset));
                zfs.read(zoid, *offset, len, txg)
            })()
            .unwrap_or_else(|e| {
                eprintln!("cannot read '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            use std::io::Write as _;
            std::io::stdout()
                .lock()
                .write_all(&data)
                .map_err(|e| anyhow::anyhow!("cannot write stdout: {e}"))?;
            Ok(())
        }
        FsOp::Rm { dataset, path } => {
            fs_run("remove", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_fuse::engine::resolve_path(zfs, parent, txg)?;
                zfs.unlink(parent_zoid, leaf.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Rmdir { dataset, path } => {
            fs_run("rmdir", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_fuse::engine::resolve_path(zfs, parent, txg)?;
                zfs.rmdir(parent_zoid, leaf.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Mv { dataset, src, dst } => {
            fs_run("rename", dataset, src, |zfs| {
                let (sp, sl) = split_path(src);
                let (dp, dl) = split_path(dst);
                let src_zoid = oxidefs_fuse::engine::resolve_path(zfs, sp, txg)?;
                let dst_zoid = oxidefs_fuse::engine::resolve_path(zfs, dp, txg)?;
                zfs.rename(src_zoid, sl.as_bytes(), dst_zoid, dl.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Ls { dataset, path } => {
            let zfs = fs_mount(dataset);
            let zoid = oxidefs_fuse::engine::resolve_path(&zfs, path, txg).unwrap_or_else(|e| {
                eprintln!("cannot ls '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            let mut entries = zfs.readdir(zoid, txg).unwrap_or_else(|e| {
                eprintln!("cannot ls '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, _) in entries {
                println!("{name}");
            }
            Ok(())
        }
        FsOp::Stat { dataset, path } => {
            let zfs = fs_mount(dataset);
            let st = oxidefs_fuse::engine::resolve_path(&zfs, path, txg)
                .and_then(|zoid| zfs.getattr(zoid, txg))
                .unwrap_or_else(|e| {
                    eprintln!("cannot stat '{path}': {}", fs_error_detail(&e));
                    std::process::exit(1);
                });
            const S_IFMT: u64 = 0o170000;
            const S_IFDIR: u64 = 0o040000;
            const S_IFREG: u64 = 0o100000;
            let kind = match st.st_mode & S_IFMT {
                S_IFDIR => "directory",
                S_IFREG => "regular file",
                _ => "other",
            };
            println!("path: {path}");
            println!("size: {}", st.st_size);
            println!("mode: {:04o} ({kind})", st.st_mode & 0o7777);
            println!("uid: {}", st.st_uid);
            println!("gid: {}", st.st_gid);
            Ok(())
        }
    }
}

/// C `zfs snapshot` usage text (stderr on a malformed name, rc 2) —
/// probed from live OpenZFS (the `snapshot` line is tab-indented).
const SNAPSHOT_USAGE: &str = "usage:\n\tsnapshot [-r] [-o property=value] ... <filesystem|volume>@<snap> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]";

fn cmd_snapshot(
    names: &[String],
    recursive: bool,
    tag: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if names.is_empty() {
        bail!("at least one dataset name is required");
    }
    for n in names {
        validate_dataset_name(n)?;
    }

    let snaps: Vec<String> = names
        .iter()
        .map(|n| match tag {
            Some(t) => format!("{n}@{t}"),
            None => format!("{n}@local"),
        })
        .collect();

    let payload = serde_json::json!({
        "datasets": names,
        "tag": tag,
        "snapshots": snaps,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Snapshot.to_string(),
        cmd_num: ZFS_IOC_SNAPSHOT,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Snapshot, &desc, json);
    }

    // Engine path (C `zfs snapshot` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The tag comes from the `head@tag`
    // name (C syntax); `--name` is the CLI fallback.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        if recursive {
            // C `zfs snapshot -r <head>@<tag>`: the head and every
            // descendant filesystem gets `@<tag>` (C `zfs_snapshot_cb` +
            // `zfs_iter_filesystems_v2` → one `zfs_snapshot_nvl` batch).
            // All-or-nothing, **all** per-node EEXIST errors reported
            // (tree order, head first), then `no snapshots were created`
            // (C `zfs_do_snapshot`, stderr, rc 1; `-r` sets
            // `multiple_snaps`). MVP: a single head (C accepts several
            // names, each a head).
            let n = &names[0];
            let (head, tag_part) = match n.split_once('@') {
                Some((h, t)) if !t.is_empty() => (h, t),
                _ => match tag {
                    Some(t) if !t.is_empty() => (n.as_str(), t),
                    _ => {
                        // C: no `head@tag` name → usage, rc 2.
                        eprintln!("{SNAPSHOT_USAGE}");
                        std::process::exit(2);
                    }
                },
            };
            let pool_name = head.split('/').next().unwrap_or(head);
            let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
                Ok(p) => p,
                Err(_) => {
                    // C: the head (or its pool) is missing →
                    // cannot-open + usage, rc 2.
                    eprintln!("cannot open '{head}': dataset does not exist");
                    eprintln!("{SNAPSHOT_USAGE}");
                    std::process::exit(2);
                }
            };
            if pool.dataset(head).is_none() {
                // C `zfs_open` in the argv loop: a missing head is
                // cannot-open + usage, rc 2 — checked BEFORE the name
                // validation (probed: `pp/ghost@a@b` reports the open
                // error, not the invalid-name one).
                eprintln!("cannot open '{head}': dataset does not exist");
                eprintln!("{SNAPSHOT_USAGE}");
                std::process::exit(2);
            }
            if n.matches('@').count() >= 2 {
                // C `zfs_validate_name` (EZFS_INVALIDNAME) — and, because
                // `-r` set `multiple_snaps`, the trailing `no snapshots
                // were created` (probed byte-exact).
                eprintln!(
                    "cannot create snapshot '{n}': multiple '@' and/or '#' delimiters in name"
                );
                eprintln!("no snapshots were created");
                std::process::exit(1);
            }
            match pool.snapshot_recursive(head, tag_part, Txg::MINIMUM) {
                Ok(oxidefs_fuse::engine::RecursiveSnapshot::Created) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&desc)?);
                    }
                    return Ok(());
                }
                Ok(oxidefs_fuse::engine::RecursiveSnapshot::AlreadyExists(snapshots)) => {
                    for s in &snapshots {
                        eprintln!("cannot create snapshot '{s}': dataset already exists");
                    }
                    eprintln!("no snapshots were created");
                    std::process::exit(1);
                }
                Err(e) => {
                    let (msg, rc) = match e {
                        Error::DatasetNotFound | Error::NotFound => {
                            (format!("cannot open '{head}': dataset does not exist"), 2)
                        }
                        _ => (oxidefs_fuse::engine::error_message("snapshot", n, &e), 1),
                    };
                    eprintln!("{msg}");
                    if rc == 2 {
                        eprintln!("{SNAPSHOT_USAGE}");
                    }
                    std::process::exit(rc);
                }
            }
        }
        for n in names {
            if n.matches('@').count() >= 2 {
                eprintln!(
                    "cannot create snapshot '{n}': multiple '@' and/or '#' delimiters in name"
                );
                std::process::exit(1);
            }
            let (head, tag_part) = match n.split_once('@') {
                Some((h, t)) if !t.is_empty() => (h, t.to_string()),
                _ => match tag {
                    Some(t) if !t.is_empty() => (n.as_str(), t.to_string()),
                    _ => {
                        // C `zfs snapshot` without a `head@tag` name:
                        // usage on stderr, rc 2.
                        eprintln!("{SNAPSHOT_USAGE}");
                        std::process::exit(2);
                    }
                },
            };
            let pool_name = head.split('/').next().unwrap_or(head);
            let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
                Ok(p) => p,
                Err(_) => {
                    // C: the head (or its pool) is missing —
                    // cannot-open + usage, rc 2.
                    eprintln!("cannot open '{head}': dataset does not exist");
                    eprintln!("{SNAPSHOT_USAGE}");
                    std::process::exit(2);
                }
            };
            if let Err(e) = pool.snapshot(head, &tag_part, Txg::MINIMUM) {
                let (msg, rc) = match e {
                    Error::AlreadyExists => (
                        format!("cannot create snapshot '{n}': dataset already exists"),
                        1,
                    ),
                    Error::DatasetNotFound | Error::NotFound => {
                        (format!("cannot open '{head}': dataset does not exist"), 2)
                    }
                    _ => (oxidefs_fuse::engine::error_message("snapshot", n, &e), 1),
                };
                eprintln!("{msg}");
                if rc == 2 {
                    eprintln!("{SNAPSHOT_USAGE}");
                }
                std::process::exit(rc);
            }
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("will create {} snapshot(s):", snaps.len());
        for s in &snaps {
            println!("  {s}");
        }
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::Snapshot,
            ZFS_IOC_SNAPSHOT
        );
    }
    Ok(())
}

fn cmd_clone(snapshot: &str, clone: &str, json: bool, mount: Option<&str>) -> Result<()> {
    validate_dataset_name(clone)?;

    // Engine path (C `zfs clone` — silent on success): active when
    // `OFS_ROOT` names the engine root.  C opens the origin first (the
    // `@` delimiter, then its existence), then checks the target (pool
    // → exists → parent).
    if engine_mode() {
        let origin = snapshot;
        if !origin.contains('@') {
            eprintln!("cannot open '{origin}': missing '@' delimiter in snapshot name");
            std::process::exit(1);
        }
        let origin_pool = origin.split('/').next().unwrap_or(origin);
        let root = oxidefs_fuse::engine::default_root();
        let mut pool = match oxidefs_fuse::engine::Pool::open(&root, origin_pool, Txg::MINIMUM) {
            Ok(p) => p,
            Err(_) => {
                eprintln!("cannot open '{origin}': dataset does not exist");
                std::process::exit(1);
            }
        };
        if pool.dataset(origin).is_none() {
            eprintln!("cannot open '{origin}': dataset does not exist");
            std::process::exit(1);
        }
        let target_pool = clone.split('/').next().unwrap_or(clone);
        if target_pool != origin_pool {
            // MVP: same-pool clones only (C allows cross-pool; a
            // different target pool reads "no such pool").
            eprintln!("cannot create '{clone}': no such pool '{target_pool}'");
            std::process::exit(1);
        }
        if pool.dataset(clone).is_some() {
            eprintln!("cannot create '{clone}': dataset already exists");
            std::process::exit(1);
        }
        if let Some((parent, _)) = clone.rsplit_once('/') {
            if pool.dataset(parent).is_none() {
                eprintln!("cannot create '{clone}': parent does not exist");
                std::process::exit(1);
            }
        }
        if let Err(e) = pool.clone(origin, clone, Txg::MINIMUM) {
            let msg = match e {
                Error::AlreadyExists => format!("cannot create '{clone}': dataset already exists"),
                Error::DatasetNotFound | Error::NotFound => {
                    format!("cannot create '{clone}': parent does not exist")
                }
                _ => oxidefs_fuse::engine::error_message("clone", clone, &e),
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
        if json {
            let payload = serde_json::json!({
                "snapshot": snapshot,
                "clone": clone,
            });
            let desc = CommandDescriptor {
                command: IocCmd::Clone.to_string(),
                cmd_num: ZFS_IOC_CLONE,
                payload,
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    // The source must be a valid snapshot name: `pool/...@tag`.
    SnapshotInfo::parse_name(snapshot)
        .map_err(|e| anyhow::anyhow!("invalid snapshot '{snapshot}': {e}"))?;

    let info = CloneInfo {
        name: clone.to_string(),
        dataset_id: DatasetId::NONE,
        origin_snapshot: snapshot.to_string(),
        origin_dataset_id: DatasetId::NONE,
        is_filesystem: true,
    };

    let payload = serde_json::to_value(&info)?;

    let desc = CommandDescriptor {
        command: IocCmd::Clone.to_string(),
        cmd_num: ZFS_IOC_CLONE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Clone, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("{clone} will be cloned from snapshot {snapshot}");
        println!("  command:  {} (0x{:06x})", IocCmd::Clone, ZFS_IOC_CLONE);
    }
    Ok(())
}

/// Promote a clone (C `zfs promote` — silent on success): the clone
/// becomes the head; the origin head becomes a clone of the (renamed)
/// snapshot.  Engine mode only (like `hold` / `release` — there is no
/// wire `IocCmd::Promote`).
fn cmd_promote(clone: &str) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: promote is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(clone)?;
    if clone.contains('@') {
        eprintln!("cannot open '{clone}': snapshot delimiter '@' is not expected here");
        std::process::exit(1);
    }
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = clone.split('/').next().unwrap_or(clone);
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(p) => p,
        Err(_) => {
            eprintln!("cannot open '{clone}': dataset does not exist");
            std::process::exit(1);
        }
    };
    if let Err(e) = pool.promote(clone, Txg::MINIMUM) {
        let msg = match e {
            Error::NotSupported => format!("cannot promote '{clone}': not a cloned filesystem"),
            Error::DatasetNotFound | Error::NotFound => {
                format!("cannot open '{clone}': dataset does not exist")
            }
            _ => oxidefs_fuse::engine::error_message("promote", clone, &e),
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs promote`: silent on success.
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Engine-mode send / receive (K6-11, C `zfs send` / `zfs receive`)
//
// The stream bytes go to stdout (fd 1) / from stdin (fd 0) — or to /
// from the files named with `-o` / `-i`.  stdout carries **only** stream
// bytes (the harness pipes it straight into `receive`); every diagnostic,
// including the resume token, goes to stderr.
// ─────────────────────────────────────────────────────────────────────

/// Engine mode: drive the real `zfs send` (C `libzfs_sendrecv`'s full
/// path) over the engine's [`oxidefs_fuse::engine::Pool`].
///
/// rc 0 on success (C `zfs send` is silent), rc 1 + C-parity text on
/// failure.
fn send_engine(
    dataset: &str,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
) {
    use std::os::fd::AsRawFd;

    use oxidefs_fuse::engine::{Pool, RawFdIo, ResumeToken};

    // C `zfs send -t`: the token is decoded and validated first — a corrupt
    // token is the C `zfs_error_aux` failure class (golden-pinned in
    // `oxidefs_zfs::resume`).
    if let Some(t) = token {
        match ResumeToken::decode(t) {
            Err(e) => {
                eprintln!("cannot resume send: {}", e.to_c_aux());
                std::process::exit(1);
            }
            Ok(_) => {
                // A valid token resumes from its object/offset — the engine
                // resume-from-position path lands in K6-12; today only the
                // full stream is driven.
                eprintln!("cannot resume send: resuming from a token is not supported yet");
                std::process::exit(1);
            }
        }
    }

    // The engine's replicate send is not implemented yet (K6-13, the C
    // compound stream) — refuse honestly rather than emit a stream that
    // silently lacks it.  (Raw (`--raw`) and the incremental anchor (`--from`)
    // are real: `Pool::send` drives them.)
    if replicate {
        eprintln!("cannot send '{dataset}': replicate send is not supported yet");
        std::process::exit(1);
    }

    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("send", dataset, &e)
            );
            std::process::exit(1);
        }
    };

    // The stream goes to stdout (fd 1) unless `-o FILE` names a file.  Keep
    // the file open for the whole send (the descriptor is passed per call).
    let file = match output {
        Some(path) => match std::fs::File::create(path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("cannot create '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let fd = file.as_ref().map_or(1, |f| f.as_raw_fd() as u64);

    // A full stream (C `zfs send <ds>`), a raw stream (C `zfs send --raw`,
    // unencrypted — the raw feature set), or a birth-gated delta (`--from`,
    // C `zfs send -i`); resumable when `--resumable` (`DMU_BACKUP_FEATURE_RESUMING`
    // — what a `receive -s` needs to track its resume state); `Pool::send`
    // mounts the dataset first (ZIL-clean — the send precondition).
    match pool.send(
        dataset,
        from,
        Txg::MINIMUM,
        RawFdIo::new(),
        fd,
        raw,
        resumable,
    ) {
        Ok(_) => {
            // C `zfs send`: silent on success.
        }
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("send", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// Engine mode: drive the real `zfs receive` (C `libzfs_sendrecv`'s
/// receive path) over the engine's [`oxidefs_fuse::engine::Pool`].
///
/// rc 0 on success (with the resume token on stderr when the receive
/// tracked one), rc 1 + C-parity text on failure.
fn receive_engine(
    target: Option<&str>,
    force: bool,
    overwrite: bool,
    resumable: bool,
    input: Option<&str>,
) {
    use std::os::fd::AsRawFd;

    use oxidefs_fuse::engine::{Pool, RawFdIo};

    // C `zfs receive` requires the target argument.
    let target = match target {
        Some(t) => t,
        None => {
            eprintln!("missing snapshot argument");
            std::process::exit(1);
        }
    };

    let root = oxidefs_fuse::engine::default_root();
    let pool_name = target.split('/').next().unwrap_or(target);
    let mut pool = match Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("receive", target, &e)
            );
            std::process::exit(1);
        }
    };

    // The stream comes from stdin (fd 0) unless `-i FILE` names a file.
    // Keep the file open for the whole receive.
    let file = match input {
        Some(path) => match std::fs::File::open(path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("cannot open '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let fd = file.as_ref().map_or(0, |f| f.as_raw_fd() as u64);

    // The target dataset's capacity is bounded by the pool (C `zfs
    // receive`: the stream must fit the pool's free space).  In this
    // engine each dataset gets its own vdev file, so the target is
    // sized to the pool's vdev — the same convention as `ofs fs format
    // --size <pool-size>`.
    let size = pool.info().size;

    match pool.receive(
        target,
        size,
        Txg::MINIMUM,
        RawFdIo::new(),
        fd,
        force || overwrite,
        resumable,
    ) {
        Ok(state) => {
            // The resume token (a resumable stream received with `-s`) goes
            // to stderr — the harness captures it from there, and stdout
            // stays stream-only.  C surfaces the same state as the
            // `receive_resume_token` property.
            if let Some(token) = state {
                eprintln!("resume token: {}", token.encode());
            }
        }
        Err(e) => {
            // The engine's incremental gate returns the complete C-parity
            // line as `Error::Other` (e.g. `cannot receive incremental
            // stream: destination ... does not exist`) — print it verbatim
            // rather than letting `error_message` wrap it.
            if let Error::Other(msg) = &e {
                eprintln!("{msg}");
            } else {
                eprintln!(
                    "{}",
                    oxidefs_fuse::engine::error_message("receive", target, &e)
                );
            }
            std::process::exit(1);
        }
    }
}

fn cmd_send(
    dataset: &str,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(dataset)?;

    if engine_mode() {
        send_engine(dataset, from, raw, replicate, token, resumable, output);
        return Ok(());
    }

    let params = if let Some(from) = from {
        if !from.contains('@') {
            bail!("--from must be a snapshot name (pool/dataset@tag)");
        }
        SendParams::incremental(dataset, from)
    } else {
        SendParams::full(dataset)
    };
    let mut params = params;
    params.use_new_format = raw;
    params.replicate = replicate;

    let payload = serde_json::to_value(&params)?;

    let desc = CommandDescriptor {
        command: IocCmd::Send.to_string(),
        cmd_num: ZFS_IOC_SEND,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Send, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let mode = if from.is_some() {
            "incremental"
        } else {
            "full"
        };
        println!("will send a {mode} stream of {dataset}");
        if let Some(f) = from {
            println!("  from:      {f}");
        }
        println!("  raw:       {}", if raw { "yes" } else { "no" });
        println!("  replicate: {}", if replicate { "yes" } else { "no" });
        println!("  command:   {} (0x{:06x})", IocCmd::Send, ZFS_IOC_SEND);
    }
    Ok(())
}

fn cmd_receive(
    target: Option<&str>,
    force: bool,
    overwrite: bool,
    resumable: bool,
    input: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(t) = target {
        validate_dataset_name(t)?;
    }

    if engine_mode() {
        receive_engine(target, force, overwrite, resumable, input);
        return Ok(());
    }

    let params = ReceiveParams {
        target_name: target.map(String::from),
        force,
        overwrite,
        new_format: false,
        replicate: false,
    };

    let payload = serde_json::to_value(&params)?;

    let desc = CommandDescriptor {
        command: IocCmd::Receive.to_string(),
        cmd_num: ZFS_IOC_RECEIVE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Receive, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let dest = target.unwrap_or_else(|| "<name from stream>");
        println!("will receive stream into {dest}");
        println!("  force:     {}", if force { "yes" } else { "no" });
        println!("  overwrite: {}", if overwrite { "yes" } else { "no" });
        println!(
            "  command:   {} (0x{:06x})",
            IocCmd::Receive,
            ZFS_IOC_RECEIVE
        );
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_name_rules() {
        assert!(validate_dataset_name("tank").is_ok());
        assert!(validate_dataset_name("tank/data").is_ok());
        assert!(validate_dataset_name("tank/data@snap1").is_ok());
        // Empty and leading-dash names are rejected.
        assert!(validate_dataset_name("").is_err());
        assert!(validate_dataset_name("-tank/data").is_err());
    }

    #[test]
    fn volume_size_parsing() {
        assert_eq!(parse_volume_size("512").unwrap(), 512);
        assert_eq!(parse_volume_size("1024b").unwrap(), 1024);
        assert_eq!(parse_volume_size("4G").unwrap(), 4u64 << 30);
        assert_eq!(parse_volume_size("10M").unwrap(), 10u64 << 20);
        assert!(parse_volume_size("").is_err());
        assert!(parse_volume_size("abc").is_err());
        assert!(parse_volume_size("0").is_err());
    }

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
    fn create_descriptor_serializes() {
        let desc = CommandDescriptor {
            command: IocCmd::Create.to_string(),
            cmd_num: ZFS_IOC_CREATE,
            payload: serde_json::json!({ "name": "tank/data" }),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("Create"));
        assert!(json.contains("tank/data"));
        let back: CommandDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back.command, "Create");
        assert_eq!(back.cmd_num, ZFS_IOC_CREATE);
    }

    #[test]
    fn send_params_full_and_incremental() {
        let full = SendParams::full("tank/data");
        assert!(full.from_snapshot.is_none());

        let inc = SendParams::incremental("tank/data", "tank/data@snap1");
        assert_eq!(inc.from_snapshot.as_deref(), Some("tank/data@snap1"));
    }

    #[test]
    fn split_path_splits_parent_and_leaf() {
        assert_eq!(split_path("/a/b/c"), ("a/b", "c"));
        assert_eq!(split_path("top"), ("", "top"));
        assert_eq!(split_path("/top"), ("", "top"));
        assert_eq!(split_path("a/b/"), ("a", "b"));
    }

    #[test]
    fn fs_error_detail_maps_to_posix_wording() {
        assert_eq!(
            fs_error_detail(&Error::NotFound),
            "no such file or directory"
        );
        assert_eq!(fs_error_detail(&Error::NotEmpty), "directory not empty");
        assert_eq!(fs_error_detail(&Error::AlreadyExists), "file exists");
    }

    #[test]
    fn snap_tags_resolve_per_part() {
        let snaps = || {
            let mut m = std::collections::BTreeMap::new();
            m.insert("a1".to_string(), 1u64);
            m.insert("a2".to_string(), 2u64);
            m.insert("a3".to_string(), 3u64);
            m
        };
        // Single name.
        assert_eq!(resolve_snap_tags(&snaps(), "a2"), vec!["a2".to_string()]);
        // `*` is a literal tag (never a wildcard).
        assert!(resolve_snap_tags(&snaps(), "*").is_empty());
        // Ranges (inclusive endpoints; `first%` / `%last` open-ended).
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1%a3"),
            vec!["a1".to_string(), "a2".to_string(), "a3".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "%a2"),
            vec!["a1".to_string(), "a2".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "a2%"),
            vec!["a2".to_string(), "a3".to_string()]
        );
        // `%` is all.
        assert_eq!(
            resolve_snap_tags(&snaps(), "%"),
            vec!["a1".to_string(), "a2".to_string(), "a3".to_string()]
        );
        // C parity: a missing endpoint fails only its own comma part
        // (C swallows the per-part ENOENT); the rest still resolves.
        assert_eq!(
            resolve_snap_tags(&snaps(), "a2,ghost"),
            vec!["a2".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1,ghost%a3"),
            vec!["a1".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "ghost%a2,a3"),
            vec!["a3".to_string()]
        );
        // Nothing matched → empty (the caller reads "could not find any
        // snapshots to destroy").
        assert!(resolve_snap_tags(&snaps(), "ghost").is_empty());
        assert!(resolve_snap_tags(&snaps(), "*").is_empty());
        assert!(resolve_snap_tags(&snaps(), "*,ghost").is_empty());
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1,a2,a3,ghost,a1"),
            vec![
                "a1".to_string(),
                "a2".to_string(),
                "a3".to_string(),
                "a1".to_string()
            ]
        );
    }

    #[test]
    fn send_stream_flags_parse() {
        use clap::Parser;

        use oxidefs_fuse::engine::ResumeToken;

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
        use clap::Parser;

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
