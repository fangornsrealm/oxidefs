//! `opool` – OxideFS pool-management CLI.
//!
//! One module per command (`create`, `destroy`, `status`, `scrub`, `add` /
//! `attach`, `list`, the nine thin Phase-B `zpool` parity commands, …); the
//! shared plumbing — the [`CommandDescriptor`], FUSE dispatch, engine-mode
//! detection, the C-`zpool` parity error helpers, and the `zpool list`
//! renderer — lives in [`common`] (the `zpool get` renderer lives in
//! [`getprops`]).
//!
//! - `opool create`     – create a pool (single / mirror / raidz vdevs)
//! - `opool destroy`    – destroy a pool
//! - `opool unregister` – unregister a C-origin pool (registry-only; C
//!                          `zpool destroy` reclaims its datasets)
//! - `opool import`     – import a pool
//! - `opool export`     – export a pool (or list importable pools)
//! - `opool tryimport`  – list importable pools without importing (read-only)
//! - `opool findimport` – list importable pools (C `zpool findimport` alias)
//! - `opool labels`     – dump a pool's vdev label contents (C `zpool labels`)
//! - `opool status`     – show pool status (human or JSON)
//! - `opool scrub`      – start a scrub / resilver
//! - `opool add`        – add vdev(s) to an existing pool
//! - `opool attach`     – attach a new device to an existing vdev
//! - `opool detach`     – detach (unlabel) a leg from a mirror top (C `zpool detach`)
//! - `opool split`      – split a mirror pool into two pools (C `zpool split`)
//! - `opool remove`     – remove a top-level vdev and its legs (C `zpool remove`)
//! - `opool labelclear` – zero a leaf device's four ZFS labels (C `zpool labelclear`)
//! - `opool list`       – list active pools (C `zpool list` parity)
//! - `opool version` / `opool get` / `opool set` – pool properties
//! - `opool online` / `opool offline` / `opool clear` – vdev state
//! - `opool reopen` / `opool reguid` / `opool sync` – pool control
//!
//! Each command validates its inputs against the `oxidefs-core` data model
//! and either dispatches through the FUSE backend (with `--mount`), talks to
//! the SPA engine (engine mode), or emits a structured command descriptor
//! (the `IocCmd` + a JSON payload) that the Phase-3 backend can issue verbatim.

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod checkpoint;
mod clear;
mod common;
mod condense;
mod create;
mod ddtprune;
mod destroy;
mod export;
mod get;
pub(crate) mod getprops;
mod history;
mod import;
mod initialize;
mod labelclear;
mod labels;
mod list;
mod offline;
mod online;
mod prefetch;
mod probe;
mod reguid;
mod reopen;
mod scrub;
mod set;
mod status;
mod sync;
mod trim;
mod unregister;
mod upgrade;
mod vdev;
mod version;
mod wait;
/// OxideFS pool management (create / destroy / import / export / status / scrub).
#[derive(Parser, Debug)]
#[command(name = "opool", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Emit machine-readable JSON output.
    #[arg(short, long, global = true)]
    json: bool,

    /// Enable debug logging to stderr.
    #[arg(short = 'D', long, global = true)]
    debug: bool,

    /// Mount the pool at the given path and route commands through the FUSE
    /// backend (requires `/dev/fuse` and `fusermount`).  When omitted the
    /// CLI emits `CommandDescriptor` JSON (backward-compatible mode).
    #[arg(long, global = true, value_name = "MOUNTPOINT")]
    mount: Option<String>,

    /// Route control-plane ioctls to an explicit character device (e.g.
    /// `/dev/oxidefs` instead of the default `/dev/zfs`). With `status`
    /// this runs the K1 dispatch probe: all 44 MVP codes are issued and
    /// must each return `ENOSYS` (requires `CAP_SYS_ADMIN`).
    #[arg(long, global = true, value_name = "DEVICE")]
    dev: Option<String>,

    /// Select the control-plane driver: `fuse` (the in-process engine path —
    /// the FUSE *backend*, the default), `fuse_full` (the full FUSE loadable
    /// filesystem driver — `oxidefsd` over `/dev/fuse`, the data plane
    /// through a real FUSE mount), `kernel` (route the command through
    /// `/dev/oxidefs`), `freebsd` (the FreeBSD in-kernel OxideFS module —
    /// prepared, not yet implemented), or `auto` (FUSE if `/dev/fuse` is
    /// present, else the loaded kernel module). See
    /// `18_Integrate_..._Lifecycle_Tests.md` §4.1.
    #[arg(long, global = true, value_name = "fuse|fuse_full|kernel|freebsd|auto")]
    driver: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create a new pool from the given device paths.
    Create {
        /// Pool name (no `/`, no leading `-`, ≤ 255 chars).
        name: String,

        /// Device paths composing the vdev(s) (the engine creates its own
        /// file-backed vdev under `$OFS_ROOT`; paths are accepted for
        /// `zpool`-style invocations and recorded for the descriptor).
        paths: Vec<String>,

        /// Pool size for the engine vdev (e.g. `128M`, `8G`; default 128M).
        #[arg(long = "size", value_name = "SIZE", default_value = "128M")]
        size: String,

        /// Treat all paths as a single mirror.
        #[arg(long)]
        mirror: bool,

        /// Treat all paths as a single raidz vdev.
        #[arg(long)]
        raidz: bool,

        /// Treat all paths as a single draid vdev.
        #[arg(long)]
        draid: bool,

        /// raidz/draid parity level (1–3; default 1).
        #[arg(long, value_name = "N", default_value_t = 1)]
        parity: u8,

        /// draid data-column count (default = devices − parity).
        #[arg(long, value_name = "N")]
        draid_data: Option<u8>,

        /// draid distributed-spare count (default 0).
        #[arg(long, value_name = "N", default_value_t = 0)]
        draid_spares: u8,

        /// draid group count per slice (default 1; the MVP is ngroups = 1).
        #[arg(long, value_name = "N", default_value_t = 1)]
        draid_groups: u8,

        /// Attach a log (SLOG) vdev (C `zpool create <name> <vdev>… log
        /// <dev>`): the device becomes a second, real allocating top
        /// dedicated to the ZIL / intent log (`alloc_bias = log`,
        /// `vdev_islog = true`). Single device, single / mirror pool only
        /// (raidz + log is C-supported but not yet exposed by the engine).
        #[arg(long = "log", value_name = "DEV")]
        log: Option<String>,

        /// Attach a cache (L2ARC) vdev (C `zpool add <name> cache <dev>`):
        /// the device becomes a second, real allocating top dedicated to
        /// read cache (`alloc_bias = l2cache`). Single device.
        #[arg(long = "cache", value_name = "DEV")]
        cache: Option<String>,

        /// Register a hot spare (C `zpool create … spare <dev>`): the device
        /// is kept in the pool's spare list (C `spa->spa_spares`), **not** a
        /// member of the vdev tree. Repeatable for multiple spares.
        #[arg(long, value_name = "DEV", action = clap::ArgAction::Append)]
        spare: Vec<String>,

        /// Attach a special vdev (C `zpool create <name> <vdev>… special
        /// <dev>`): the device becomes a second, real allocating top
        /// dedicated to metadata / small-block allocations
        /// (`alloc_bias = special`). Single device, single / mirror pool
        /// only (raidz + special is C-supported but not yet exposed by the
        /// engine).
        #[arg(long = "special", value_name = "DEV")]
        special: Option<String>,

        /// Force creation even if disks have existing data.
        #[arg(short, long)]
        force: bool,

        /// Pool property to set at creation (`KEY=VALUE`, repeatable).
        #[arg(long = "prop", value_name = "KEY=VALUE")]
        properties: Vec<String>,

        /// Alternate root for mount points (C `-R` / `--altroot`).
        #[arg(short = 'R', long = "altroot", value_name = "ALTROOT")]
        altroot: Option<String>,

        /// Mount options for the pool (C `-m` / `--mntopts`).
        #[arg(short = 'm', long = "mntopts", value_name = "MNTOPTS")]
        mntopts: Option<String>,
    },

    /// Destroy a pool (and all of its datasets).
    Destroy {
        /// Pool name.
        name: String,

        /// Force destroy.
        #[arg(short, long)]
        force: bool,
    },

    /// Unregister a pool (drop its registry entry, no on-disk changes).
    ///
    /// For C-origin (A→B) pools whose datasets C `zpool destroy` already
    /// reclaimed: OxideFS reads their MOS but cannot write it, so a full
    /// `destroy` cannot run to completion — C destroys, this unregisters.
    Unregister {
        /// Pool name.
        name: String,
    },

    /// Import an existing pool.
    Import {
        /// Pool name to import (omit to import the only pool).
        name: Option<String>,

        /// Alternate root directory to search for pool labels.
        #[arg(short = 'd', long)]
        dir: Option<String>,

        /// Import read-only.
        #[arg(short, long)]
        readonly: bool,

        /// Force import (e.g. across hostid mismatch).  `-F` mirrors C
        /// `zpool import -F`; `-f` is kept for the wire-path invocations.
        #[arg(short = 'f', long, visible_short_alias = 'F')]
        force: bool,

        /// Hostid to stamp (default 0).
        #[arg(long, value_name = "HOSTID", default_value_t = 0)]
        hostid: u32,

        /// Alternate root for mount points (C `-R` / `--altroot`).
        #[arg(short = 'R', long = "altroot", value_name = "ALTROOT")]
        altroot: Option<String>,

        /// Exclude a pool from the import candidates (C `-x`, repeatable).
        #[arg(short = 'x', long = "exclude", value_name = "POOL")]
        exclude: Vec<String>,

        /// Load encryption keys (C `-l`).
        #[arg(short = 'l', long = "load-keys")]
        load_keys: bool,

        /// Pool property to set on import (`KEY=VALUE`, repeatable, C `-o`).
        #[arg(short = 'o', long = "prop", value_name = "KEY=VALUE")]
        props: Vec<String>,
    },

    /// Export a pool.
    Export {
        /// Pool name(s) to export. Omit + `-a` to list importable pools.
        names: Vec<String>,

        /// List importable pools instead of exporting.
        #[arg(short = 'a', long)]
        list: bool,

        /// Force export.
        #[arg(short, long)]
        force: bool,

        /// Device directory to probe with `-a` (engine mode).
        #[arg(short = 'd', long)]
        dir: Option<String>,

        /// Alternate root for mount points (C `-R` / `--altroot`).
        #[arg(short = 'R', long = "altroot", value_name = "ALTROOT")]
        altroot: Option<String>,

        /// Exclude a pool (C `-x`, repeatable).
        #[arg(short = 'x', long = "exclude", value_name = "POOL")]
        exclude: Vec<String>,

        /// Load encryption keys (C `-l`).
        #[arg(short = 'l', long = "load-keys")]
        load_keys: bool,
    },

    /// List importable pools without importing them (read-only probe, C
    /// `spa_tryimport` / `zpool import` list mode).
    #[command(name = "tryimport")]
    TryImport {
        /// Pool name to filter the candidates by (optional).
        name: Option<String>,

        /// Directory to search for pool labels (required in engine mode).
        #[arg(short = 'd', long)]
        dir: Option<String>,
    },

    /// List importable pools (C `zpool findimport`, a deprecated alias of
    /// `zpool import` list mode — a read-only probe, nothing imported).
    #[command(name = "findimport")]
    FindImport {
        /// Pool name to filter the candidates by (optional).
        name: Option<String>,

        /// Directory to search for pool labels (required in engine mode).
        #[arg(short = 'd', long)]
        dir: Option<String>,
    },

    /// Show the labels of a pool's device(s) (C `zpool labels`): each label's
    /// config + the valid uberblocks in its ring, for debugging.
    Labels {
        /// Pool name (for the C `zpool labels pool device…` invocation).
        name: String,

        /// Device path(s) whose labels to dump (at least one).
        devices: Vec<String>,
    },

    /// Show pool status.
    Status {
        /// Pool name (default: all active pools).
        name: Option<String>,

        /// Verbose output.
        #[arg(short, long)]
        verbose: bool,
    },

    /// Start / control a scrub (C `zpool scrub`; plan K7-9 flag set: `-w`
    /// wait, `-s` status, `-c` cancel, `-p` pause, `-r` resume). The status is
    /// also surfaced by `opool status` (K7-8 renders the scan block).
    Scrub {
        /// Pool name.
        name: String,

        /// Offline scrub (accepted; the MVP engine routes to the plain scrub).
        #[arg(short = 'o', long)]
        offline: bool,

        /// Resilver instead of scrub (accepted; the MVP engine routes to the
        /// plain scrub).
        #[arg(short = 'T', long)]
        resilver: bool,

        /// Wait for the scan to finish before returning (C `-w`).
        #[arg(short = 'w', long)]
        wait: bool,

        /// Show the scan status (C `-s`): print the `scan:` block.
        #[arg(short = 's', long)]
        status: bool,

        /// Cancel the active scan (C `-c`).
        #[arg(short = 'c', long)]
        cancel: bool,

        /// Pause the active scan (C `-p`).
        #[arg(short = 'p', long)]
        pause: bool,

        /// Resume a paused scan (C `-r`).
        #[arg(short = 'r', long)]
        resume: bool,
    },

    /// Add vdev(s) to an existing pool (C `zpool add`).
    Add {
        /// Pool name.
        name: String,

        /// Vdev specification: one or more device paths, optionally led by a
        /// vdev type (`mirror`, `raidz`). e.g. `opool add tank /dev/c` or
        /// `opool add tank mirror /dev/a /dev/b`.
        #[arg(num_args = 0..)]
        vdevs: Vec<String>,
    },

    /// Attach a new device to an existing vdev (C `zpool attach`).
    Attach {
        /// Pool name.
        name: String,

        /// The existing vdev to attach to (device path).
        target: String,

        /// The new device to attach.
        new_device: String,
    },

    /// Replace an existing vdev with a new one (C `zpool replace`): the
    /// pool's single disk is swapped, or a mirror leg is replaced — the new
    /// leg is resilvered from the old one, which is then unlabelled and
    /// freed (the pool's data survives the swap).
    Replace {
        /// Pool name.
        name: String,

        /// The existing vdev to replace (device path).
        old_device: String,

        /// The new device to replace it with.
        new_device: String,
    },

    /// Split a pool's two-leg mirror into two independent single-disk pools
    /// (C `zpool split`): the pool keeps its first leg and its identity;
    /// the second leg becomes a fresh pool (`new_pool`) over the same data.
    Split {
        /// Pool name.
        name: String,

        /// The new pool's name (must be a fresh name).
        new_pool: String,
    },

    /// Detach a leg from the pool's mirror top (C `zpool detach`): the leg
    /// is unlabelled and freed, and a two-leg mirror collapses back to a
    /// single disk.
    Detach {
        /// Pool name.
        name: String,

        /// The leg to detach (device path).
        leg: String,
    },

    /// Remove a top-level vdev (and its legs) from the pool (C
    /// `zpool remove`): the freed leaves are unlabelled and left.
    Remove {
        /// Pool name.
        name: String,

        /// The vdev to remove (device path; a leg resolves to its top).
        vdev: String,
    },

    /// Zero the four ZFS labels of a leaf device so it can host a fresh pool
    /// (C `zpool labelclear`): the device is opened directly and its label
    /// sectors are wiped — no pool is opened or modified.
    #[command(name = "labelclear")]
    LabelClear {
        /// The device (file image or block device) whose labels to clear.
        device: String,
    },

    /// List all active pools with their properties (mirrors `zpool list`).
    List {
        /// Pool name(s) to list (default: all active pools).
        names: Vec<String>,
    },

    // ── Phase B: the nine thin `zpool` parity commands ────────────────────
    /// Print the userland + kernel ZFS versions (C `zpool version`).
    Version,

    /// Show pool properties (C `zpool get`).
    Get {
        /// Property to show: `all` or a comma-separated list.
        #[arg(value_name = "PROPERTY")]
        properties: String,

        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Comma-separated column list (`name,property,value,source`).
        #[arg(short = 'o', value_name = "COLUMNS")]
        output: Option<String>,

        /// Suppress the header row (C `get -H`).
        #[arg(short = 'H')]
        headerless: bool,

        /// Display values in parsable (exact) format (C `get -p`).
        #[arg(short = 'p')]
        literal: bool,
    },

    /// Set a pool (or vdev) property (C `zpool set`).
    Set {
        /// `property=value` to set.
        #[arg(value_name = "PROPERTY=VALUE")]
        prop_value: String,

        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Optional vdev for a vdev property.
        #[arg(value_name = "VDEV")]
        vdev: Option<String>,
    },

    /// Bring off-line device(s) back online (C `zpool online`).
    Online {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Device path(s) to online.
        #[arg(value_name = "DEVICE")]
        devices: Vec<String>,

        /// Allow a faulted device to be onlined in the expanded state (C `-e`).
        #[arg(short = 'e')]
        expand: bool,
    },

    /// Take device(s) off-line (C `zpool offline`).
    Offline {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Device path(s) to offline.
        #[arg(value_name = "DEVICE")]
        devices: Vec<String>,

        /// Force the device into a faulted state (C `-f`).
        #[arg(short = 'f')]
        force: bool,

        /// Take off-line temporarily (C `-t`).
        #[arg(short = 't')]
        temporary: bool,
    },

    /// Clear device error counts (C `zpool clear`).
    Clear {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Optional single device to clear (default: whole pool).
        #[arg(value_name = "DEVICE")]
        device: Option<String>,

        /// Force (C `-F`).
        #[arg(short = 'F')]
        force: bool,

        /// Dry run (C `-n`).
        #[arg(short = 'n')]
        dryrun: bool,

        /// Xtreme rewind (C `-X`).
        #[arg(short = 'X')]
        extreme: bool,
    },

    /// Reopen the pool so the kernel refreshes vdev sizes (C `zpool reopen`).
    Reopen {
        /// Pool name(s) (default: all pools).
        #[arg(value_name = "POOL")]
        pools: Vec<String>,

        /// Do not restart an in-progress scrub (C `-n`).
        #[arg(short = 'n')]
        no_restart: bool,
    },

    /// Regenerate the pool GUID (C `zpool reguid`).
    Reguid {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Explicit new GUID (C `-g`).
        #[arg(short = 'g', value_name = "GUID")]
        guid: Option<String>,
    },

    /// Sync the pool transaction-group (C `zpool sync`).
    Sync {
        /// Pool name(s) (default: all pools).
        #[arg(value_name = "POOL")]
        pools: Vec<String>,

        /// Force (C `-f`).
        #[arg(short = 'f')]
        force: bool,
    },

    // ── Phase F: checkpoint / upgrade / history ──────────────────────────
    /// Create a checkpoint of the pool (C `zpool checkpoint`), or discard the
    /// existing one (`-d`).
    Checkpoint {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Discard the existing checkpoint instead of creating one (C `zpool
        /// checkpoint -d`).
        #[arg(short = 'd', long)]
        discard: bool,

        /// Wait for the operation to complete before returning (C `-w`).
        #[arg(short = 'w', long)]
        wait: bool,
    },

    /// Upgrade the pool to the latest supported version (C `zpool upgrade`).
    Upgrade {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    /// Display the pool command history (C `zpool history`).
    History {
        /// Pool name (default: all active pools).
        #[arg(value_name = "POOL")]
        pool: Option<String>,
    },

    // ── Phase D: trim / initialize / condense / prefetch / ddtprune ──────
    /// Trim (discard) unused blocks in the pool (C `zpool trim`).
    Trim {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    /// Initialize the pool's vdev (C `zpool initialize`).
    Initialize {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    /// Condense (reclaim space) in the pool (C `zpool condense`).
    Condense {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    /// Prefetch pool data into the ARC (C `zpool prefetch`).
    Prefetch {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    /// Prune the pool's deduplication table (C `zpool ddtprune`).
    Ddtprune {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,
    },

    // ── Phase E: wait ────────────────────────────────────────────────────
    /// Wait for the pool's in-progress activity to complete (C `zpool wait`).
    Wait {
        /// Pool name.
        #[arg(value_name = "POOL")]
        pool: String,

        /// Comma-separated activities to wait for (C `-t`): e.g.
        /// `scrub,resilver,trim`.
        #[arg(short = 't', long = "activities")]
        activities: Option<String>,

        /// Match the activity exactly (C `-p`).
        #[arg(short = 'p', long = "exact")]
        exact: bool,

        /// Scripted (machine-readable) output (C `-H`).
        #[arg(short = 'H', long = "scripted")]
        scripted: bool,

        /// Print headers once (C `-n`).
        #[arg(short = 'n', long = "headers-once")]
        headers_once: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.debug {
        env_logger::Builder::from_env(env_logger::Env::new().default_filter_or("info")).init();
    }
    // M3 driver option: resolve + cache the control-plane driver once, before
    // any verb dispatches (`--driver` flag > `OFS_DRIVER` env > `auto`).
    if let Err(e) = common::init(cli.driver.as_deref(), cli.dev.as_deref()) {
        eprintln!("opool: {e:#}");
        return ExitCode::FAILURE;
    }
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("opool: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Create {
            name,
            paths,
            size,
            mirror,
            raidz,
            draid,
            parity,
            draid_data,
            draid_spares,
            draid_groups,
            log,
            cache,
            spare,
            special,
            force,
            properties,
            altroot,
            mntopts,
        } => create::cmd_create(create::CreateArgs {
            name,
            paths,
            size,
            mirror: *mirror,
            raidz: *raidz,
            draid: *draid,
            parity: *parity,
            draid_data: *draid_data,
            draid_spares: *draid_spares,
            draid_groups: *draid_groups,
            log: log.as_ref().map(|s| s.as_str()),
            cache: cache.as_ref().map(|s| s.as_str()),
            spare,
            special: special.clone(),
            force: *force,
            properties,
            altroot: altroot.as_deref(),
            mntopts: mntopts.as_deref(),
            json: cli.json,
            mount: cli.mount.as_deref(),
        }),
        Command::Destroy { name, force } => {
            destroy::cmd_destroy(name, *force, cli.json, cli.mount.as_deref())
        }
        Command::Unregister { name } => {
            unregister::cmd_unregister(name, cli.json, cli.mount.as_deref())
        }
        Command::Import {
            name,
            dir,
            readonly,
            force,
            hostid,
            altroot,
            exclude,
            load_keys,
            props,
        } => import::cmd_import(
            name.as_deref(),
            dir.as_deref(),
            *readonly,
            *force,
            *hostid,
            altroot.as_deref(),
            exclude,
            *load_keys,
            props,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Export {
            names,
            list,
            force,
            dir,
            altroot,
            exclude,
            load_keys,
        } => export::cmd_export(
            names,
            *list,
            *force,
            dir.as_deref(),
            altroot.as_deref(),
            exclude,
            *load_keys,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::TryImport { name, dir } => import::cmd_tryimport(
            name.as_deref(),
            dir.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::FindImport { name, dir } => import::cmd_tryimport(
            name.as_deref(),
            dir.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Labels { name, devices } => labels::cmd_labels(name, devices, cli.json),
        Command::Status { name, verbose } => status::cmd_status(
            name.as_deref(),
            *verbose,
            cli.json,
            cli.mount.as_deref(),
            cli.dev.as_deref(),
        ),
        Command::Scrub {
            name,
            offline,
            resilver,
            wait,
            status,
            cancel,
            pause,
            resume,
        } => scrub::cmd_scrub(
            name,
            *offline,
            *resilver,
            *wait,
            *status,
            *cancel,
            *pause,
            *resume,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Add { name, vdevs } => vdev::cmd_add(name, vdevs),
        Command::Attach {
            name,
            target,
            new_device,
        } => vdev::cmd_attach(name, target, new_device),
        Command::Replace {
            name,
            old_device,
            new_device,
        } => vdev::cmd_replace(name, &old_device, &new_device),
        Command::Split { name, new_pool } => vdev::cmd_split(name, &new_pool),
        Command::Detach { name, leg } => vdev::cmd_detach(name, &leg),
        Command::Remove { name, vdev } => vdev::cmd_remove(name, &vdev),
        Command::LabelClear { device } => labelclear::cmd_labelclear(device),
        Command::List { names } => list::cmd_list(names, cli.json, cli.mount.as_deref()),
        // ── Phase B: nine thin `zpool` parity commands ──────────────────────
        Command::Version => version::cmd_version(cli.json, cli.mount.as_deref()),
        Command::Get {
            properties,
            pool,
            output,
            headerless,
            literal,
        } => get::cmd_get(
            properties,
            pool,
            output.as_deref(),
            *headerless,
            *literal,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Set {
            prop_value,
            pool,
            vdev,
        } => set::cmd_set(
            prop_value,
            pool,
            vdev.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Online {
            pool,
            devices,
            expand,
        } => online::cmd_online(pool, devices, *expand, cli.json, cli.mount.as_deref()),
        Command::Offline {
            pool,
            devices,
            force,
            temporary,
        } => offline::cmd_offline(
            pool,
            devices,
            *force,
            *temporary,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Clear {
            pool,
            device,
            force,
            dryrun,
            extreme,
        } => clear::cmd_clear(
            pool,
            device.as_deref(),
            *force,
            *dryrun,
            *extreme,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Reopen { pools, no_restart } => {
            reopen::cmd_reopen(pools, *no_restart, cli.json, cli.mount.as_deref())
        }
        Command::Reguid { pool, guid } => {
            reguid::cmd_reguid(pool, guid.as_deref(), cli.json, cli.mount.as_deref())
        }
        Command::Sync { pools, force } => {
            sync::cmd_sync(pools, *force, cli.json, cli.mount.as_deref())
        }
        // ── Phase F: checkpoint / upgrade / history ──────────────────────────
        Command::Checkpoint {
            pool,
            discard,
            wait,
        } => checkpoint::cmd_checkpoint(pool, *discard, *wait, cli.json, cli.mount.as_deref()),
        Command::Upgrade { pool } => upgrade::cmd_upgrade(pool, cli.json, cli.mount.as_deref()),
        Command::History { pool } => {
            history::cmd_history(pool.as_deref(), cli.json, cli.mount.as_deref())
        }
        // ── Phase D: trim / initialize / condense / prefetch / ddtprune ──────
        Command::Trim { pool } => trim::cmd_trim(pool, cli.json, cli.mount.as_deref()),
        Command::Initialize { pool } => {
            initialize::cmd_initialize(pool, cli.json, cli.mount.as_deref())
        }
        Command::Condense { pool } => condense::cmd_condense(pool, cli.json, cli.mount.as_deref()),
        Command::Prefetch { pool } => prefetch::cmd_prefetch(pool, cli.json, cli.mount.as_deref()),
        Command::Ddtprune { pool } => ddtprune::cmd_ddtprune(pool, cli.json, cli.mount.as_deref()),
        // ── Phase E: wait ──────────────────────────────────────────────────
        Command::Wait {
            pool,
            activities,
            exact,
            scripted,
            headers_once,
        } => wait::cmd_wait(
            pool,
            activities.as_deref(),
            *exact,
            *scripted,
            *headers_once,
            cli.json,
            cli.mount.as_deref(),
        ),
    }
}
