//! `opool` – OxideFS pool-management CLI.
//!
//! Commands (mirroring the MVP subset of `zpool`):
//!
//! - `opool create`     – create a pool (single / mirror / raidz vdevs)
//! - `opool destroy`    – destroy a pool
//! - `opool unregister` – unregister a C-origin pool (registry-only; C
//!                          `zpool destroy` reclaims its datasets)
//! - `opool import`     – import a pool
//! - `opool export`    – export a pool (or list importable pools)
//! - `opool tryimport` – list importable pools without importing (read-only)
//! - `opool status`    – show pool status (human or JSON)
//! - `opool scrub`     – start a scrub / resilver
//!
//! Each command validates its inputs against the `oxidefs-core` data model
//! and emits a structured command descriptor (the `IocCmd` + a JSON payload)
//! that the Phase-3 FUSE / kernel backend can dispatch verbatim.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::pool::{PoolConfig, PoolCreateParams, PoolStats, VdevCreateSpec, VdevKind};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_ioctl::{
    IocCmd, ZFS_IOC_CLEAR, ZFS_IOC_POOL_CONFIGS, ZFS_IOC_POOL_CREATE, ZFS_IOC_POOL_DESTROY,
    ZFS_IOC_POOL_EXPORT, ZFS_IOC_POOL_GET_PROPS, ZFS_IOC_POOL_IMPORT, ZFS_IOC_POOL_REGUID,
    ZFS_IOC_POOL_REOPEN, ZFS_IOC_POOL_SCRUB, ZFS_IOC_POOL_SET_PROPS, ZFS_IOC_POOL_STATS,
    ZFS_IOC_POOL_SYNC, ZFS_IOC_VDEV_SET_STATE,
};
use oxidefs_user::pool::{render_pool_status, vdev_state_to_name, VDEV_STATE_HEALTHY, VS_STATE};
use oxidefs_user::{pool_get_props, pool_names, Nvlist, PoolStatus};
use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────
// CLI definition
// ─────────────────────────────────────────────────────────────────────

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

        /// raidz parity level (1–3; default 1).
        #[arg(long, value_name = "N", default_value_t = 1)]
        parity: u8,

        /// Mark as log device (SLOG); only valid with a single path.
        #[arg(long)]
        log: bool,

        /// Mark as cache device (L2ARC); only valid with a single path.
        #[arg(long)]
        cache: bool,

        /// Force creation even if disks have existing data.
        #[arg(short, long)]
        force: bool,

        /// Pool property to set at creation (`KEY=VALUE`, repeatable).
        #[arg(long = "prop", value_name = "KEY=VALUE")]
        properties: Vec<String>,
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
}

// ─────────────────────────────────────────────────────────────────────
// Wire-command descriptor (what the backend will ioctl)
// ─────────────────────────────────────────────────────────────────────

/// A serialisable command descriptor: the `IocCmd` number + a JSON payload.
#[derive(Serialize, Deserialize, Debug)]
struct CommandDescriptor {
    /// The control-plane command (e.g. `PoolCreate`).
    command: String,
    /// Raw numeric command code (e.g. `0x5a01`).
    #[serde(rename = "cmd_num")]
    cmd_num: u32,
    /// Arbitrary JSON payload the backend consumes.
    payload: serde_json::Value,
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
// Entry point
// ─────────────────────────────────────────────────────────────────────

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.debug {
        env_logger::Builder::from_env(env_logger::Env::new().default_filter_or("info")).init();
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
            parity,
            log,
            cache,
            force,
            properties,
        } => cmd_create(CreateArgs {
            name,
            paths,
            size,
            mirror: *mirror,
            raidz: *raidz,
            parity: *parity,
            log: *log,
            cache: *cache,
            force: *force,
            properties,
            json: cli.json,
            mount: cli.mount.as_deref(),
        }),
        Command::Destroy { name, force } => {
            cmd_destroy(name, *force, cli.json, cli.mount.as_deref())
        }
        Command::Unregister { name } => cmd_unregister(name, cli.json, cli.mount.as_deref()),
        Command::Import {
            name,
            dir,
            readonly,
            force,
            hostid,
        } => cmd_import(
            name.as_deref(),
            dir.as_deref(),
            *readonly,
            *force,
            *hostid,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Export {
            names,
            list,
            force,
            dir,
        } => cmd_export(
            names,
            *list,
            *force,
            dir.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::TryImport { name, dir } => cmd_tryimport(
            name.as_deref(),
            dir.as_deref(),
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Status { name, verbose } => cmd_status(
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
        } => cmd_scrub(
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
        Command::Add { name, vdevs } => cmd_add(name, vdevs),
        Command::Attach {
            name,
            target,
            new_device,
        } => cmd_attach(name, target, new_device),
        Command::List { names } => cmd_list(names, cli.json, cli.mount.as_deref()),
        // ── Phase B: nine thin `zpool` parity commands ──────────────────────
        Command::Version => cmd_version(cli.json, cli.mount.as_deref()),
        Command::Get {
            properties,
            pool,
            output,
            headerless,
        } => cmd_get(
            properties,
            pool,
            output.as_deref(),
            *headerless,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Set {
            prop_value,
            pool,
            vdev,
        } => cmd_set(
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
        } => cmd_online(pool, devices, *expand, cli.json, cli.mount.as_deref()),
        Command::Offline {
            pool,
            devices,
            force,
            temporary,
        } => cmd_offline(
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
        } => cmd_clear(
            pool,
            device.as_deref(),
            *force,
            *dryrun,
            *extreme,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Reopen { pools, no_restart } => {
            cmd_reopen(pools, *no_restart, cli.json, cli.mount.as_deref())
        }
        Command::Reguid { pool, guid } => {
            cmd_reguid(pool, guid.as_deref(), cli.json, cli.mount.as_deref())
        }
        Command::Sync { pools, force } => cmd_sync(pools, *force, cli.json, cli.mount.as_deref()),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Command handlers
// ─────────────────────────────────────────────────────────────────────

/// Arguments for the `opool create` command handler.
#[derive(Debug)]
struct CreateArgs<'a> {
    name: &'a str,
    paths: &'a [String],
    size: &'a str,
    mirror: bool,
    raidz: bool,
    parity: u8,
    log: bool,
    cache: bool,
    force: bool,
    properties: &'a [String],
    json: bool,
    mount: Option<&'a str>,
}

/// Engine mode is active when the caller points `OFS_ROOT` at the engine
/// root (the Layer-8/9 bridge).  When unset the CLI stays in the wire-parity
/// (live `zpool`) backend — the path the byte-parity contract tests exercise.
fn engine_mode() -> bool {
    std::env::var_os("OFS_ROOT").is_some()
}

/// Parse a pool size string (`512`, `10M`, `8G`) into bytes.
fn parse_pool_size(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let last = *trimmed
        .as_bytes()
        .last()
        .ok_or_else(|| anyhow::anyhow!("empty size"))?;
    let (digits, mult) = match last {
        c if c.is_ascii_digit() => (trimmed, 1u64),
        b'b' | b'B' => (&trimmed[..trimmed.len() - 1], 1u64),
        b'k' | b'K' => (&trimmed[..trimmed.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&trimmed[..trimmed.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&trimmed[..trimmed.len() - 1], 1u64 << 30),
        b't' | b'T' => (&trimmed[..trimmed.len() - 1], 1u64 << 40),
        b'p' | b'P' => (&trimmed[..trimmed.len() - 1], 1u64 << 50),
        _ => bail!("invalid size '{raw}': unknown suffix"),
    };
    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid size '{raw}'"))?;
    if value == 0 {
        bail!("size must be greater than zero");
    }
    Ok(value * mult)
}

fn cmd_create(args: CreateArgs<'_>) -> Result<()> {
    let CreateArgs {
        name,
        paths,
        size,
        mirror,
        raidz,
        parity,
        log,
        cache,
        force,
        properties,
        json,
        mount,
    } = args;
    if mirror && raidz {
        bail!("--mirror and --raidz are mutually exclusive");
    }

    // VDEV-6 (a): C `zpool create` has **no** `--log`/`--cache` options
    // (optstring `:fndR:m:o:O:t:`, zpool_main.c:1989); SLOG/L2ARC are not
    // implemented. Hard-reject them rather than accepting-and-ignoring — the
    // old behavior silently dropped the flags on the engine path.
    if log || cache {
        let flag = if log { "--log" } else { "--cache" };
        bail!("invalid option: {flag} is not supported (zpool create has no log/cache vdevs; SLOG/L2ARC are not implemented)");
    }

    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    let desc = CommandDescriptor {
        command: IocCmd::PoolCreate.to_string(),
        cmd_num: ZFS_IOC_POOL_CREATE,
        payload: serde_json::json!({
            "name": name,
            "size": size,
            "paths": paths,
            "mirror": mirror,
            "raidz": raidz,
            "parity": parity,
            "log": log,
            "cache": cache,
            "force": force,
            "properties": properties,
        }),
    };

    // `--mount` mode: wire the command through the FUSE backend (the
    // Phase-2 descriptor exercise, kept for the K1/K4 wire tests).
    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolCreate, &desc, json);
    }

    // Engine path (Layers 8/9): active when `OFS_ROOT` names the engine
    // root.  Device paths → the K2 SPA engine (real device / file vdevs, the
    // parity target); `--size` only → the Phase-2 file-backed engine. Both
    // mirror C `zpool create` — silent on success.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();

        // K2 SPA engine: `zpool create <name> <vdev>…` (or `raidz -n P`).
        if !paths.is_empty() {
            let devices: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            // C `zpool create raidz`: validate the parity level and leg
            // count before opening any device file (C "invalid vdev
            // specification") so a bad spec fails cleanly rather than
            // leaving half-opened vdev files.
            if raidz {
                if !(1..=3).contains(&parity) {
                    bail!("invalid vdev specification: raidz parity must be 1, 2, or 3");
                }
                if paths.len() < parity as usize + 1 {
                    bail!("invalid vdev specification: raidz requires at least {} devices ({} parity + 1 data)",
                        parity + 1,
                        parity);
                }
            }
            let pool = if raidz {
                oxidefs_fuse::spa_engine::SpaPool::create_raidz(&root, name, &devices, parity)
            } else {
                oxidefs_fuse::spa_engine::SpaPool::create(&root, name, &devices)
            };
            match pool {
                Ok(_pool) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&desc)?);
                    }
                    return Ok(());
                }
                Err(e) => {
                    let msg = match &e {
                        Error::AlreadyExists => {
                            format!("cannot create '{name}': pool name already exists")
                        }
                        Error::NoSpaceLeft => {
                            format!("cannot create '{name}': device is too small")
                        }
                        Error::InvalidArgument if raidz => {
                            format!("cannot create '{name}': invalid vdev specification")
                        }
                        other => format!("cannot create '{name}': {other}"),
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
            }
        }

        // Phase-2 file-backed vdev (only `--size`).
        let size_bytes = parse_pool_size(size)?;
        match oxidefs_fuse::engine::Pool::create(&root, name, size_bytes, Txg::MINIMUM) {
            Ok(_pool) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                return Ok(());
            }
            Err(e) => {
                let msg = match &e {
                    Error::AlreadyExists => {
                        format!("cannot create '{name}': pool name already exists")
                    }
                    other => oxidefs_fuse::engine::error_message("create", name, other),
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }

    // Wire-parity / descriptor path (default): validate the vdev spec and
    // emit the command descriptor (Phase-2 wire exercise).
    if paths.is_empty() {
        bail!("at least one device path is required");
    }

    let kind = if raidz {
        VdevKind::Raidz
    } else if mirror {
        VdevKind::Mirror
    } else {
        VdevKind::Single
    };
    let spec = VdevCreateSpec {
        kind,
        paths: paths.to_vec(),
        parity: if kind == VdevKind::Raidz { parity } else { 0 },
        is_log: log,
        is_cache: cache,
    };
    spec.validate()
        .map_err(|e| anyhow::anyhow!("invalid vdev specification: {e}"))?;

    let props: Vec<(String, String)> = properties
        .iter()
        .map(|kv| {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("invalid --prop '{kv}' (expected KEY=VALUE)"))?;
            Ok((k.to_string(), v.to_string()))
        })
        .collect::<Result<_>>()?;

    let params = PoolCreateParams {
        name: name.to_string(),
        vdevs: vec![spec],
        force,
        properties: props,
        alt_paths: Vec::new(),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("pool '{}' will be created (state: CREATING)", params.name);
        for (i, v) in params.vdevs.iter().enumerate() {
            println!("  vdev[{i}]:  {} {}", v.kind, v.paths.join(" "));
        }
        for (k, v) in &params.properties {
            println!("  property: {k}={v}");
        }
        if params.force {
            println!("  force:    yes");
        }
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolCreate,
            ZFS_IOC_POOL_CREATE
        );
    }
    Ok(())
}

fn cmd_destroy(name: &str, force: bool, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    let desc = CommandDescriptor {
        command: IocCmd::PoolDestroy.to_string(),
        cmd_num: ZFS_IOC_POOL_DESTROY,
        payload: serde_json::json!({ "name": name, "force": force }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolDestroy, &desc, json);
    }

    // Engine path (C `zpool destroy` — silent on success): active when
    // `OFS_ROOT` names the engine root.  K2 SPA pools first, then the
    // Phase-2 file-backed engine.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();

        // K2 SPA pool.
        if oxidefs_fuse::spa_engine::spa_pool_registered(&root, name) {
            match oxidefs_fuse::spa_engine::spa_destroy_pool(&root, name, force) {
                Ok(()) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&desc)?);
                    }
                    return Ok(());
                }
                Err(e) => {
                    let msg = match &e {
                        Error::PoolNotFound => format!("cannot destroy '{name}': no such pool"),
                        Error::TemporarilyUnavailable => format!(
                            "cannot destroy '{name}': use -f because dataset exists on the pool"
                        ),
                        other => format!("cannot destroy '{name}': {other}"),
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
            }
        }

        // Phase-2 file-backed engine pool.
        match oxidefs_fuse::engine::Pool::destroy(&root, name) {
            Ok(()) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                return Ok(());
            }
            Err(e) => {
                let msg = match &e {
                    Error::PoolNotFound => format!("cannot destroy '{name}': no such pool"),
                    other => format!("cannot destroy '{name}': {other}"),
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!(
            "destroy pool '{}'{}",
            name,
            if force { " (force)" } else { "" }
        );
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolDestroy,
            ZFS_IOC_POOL_DESTROY
        );
    }
    Ok(())
}

/// Unregister a C-origin (A→B) pool: drop its registry entry without any
/// on-disk change — the engine-mode bookkeeping half of "C destroys, oxide
/// unregisters" (OxideFS reads a C MOS but cannot write it, so `destroy`
/// cannot complete on these pools).
fn cmd_unregister(name: &str, json: bool, mount: Option<&str>) -> Result<()> {
    let _ = mount; // registry bookkeeping has no wire path (44-MVP `IocCmd` set)
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    if !engine_mode() {
        bail!("unregister requires the engine mode (set OFS_ROOT)");
    }

    let root = oxidefs_fuse::engine::default_root();
    match oxidefs_fuse::spa_engine::spa_unregister_pool(&root, name) {
        Ok(()) => {
            if json {
                println!("{{\"command\": \"PoolUnregister\", \"name\": \"{name}\"}}");
            }
            Ok(())
        }
        Err(e) => {
            let msg = match &e {
                Error::PoolNotFound => format!("cannot unregister '{name}': no such pool"),
                other => format!("cannot unregister '{name}': {other}"),
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
    }
}

fn cmd_import(
    name: Option<&str>,
    dir: Option<&str>,
    readonly: bool,
    force: bool,
    hostid: u32,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(n) = name {
        PoolConfig::validate_name(n)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolImport.to_string(),
        cmd_num: ZFS_IOC_POOL_IMPORT,
        payload: serde_json::json!({
            "name": name,
            "dir": dir,
            "readonly": readonly,
            "force": force,
            "hostid": hostid,
        }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolImport, &desc, json);
    }

    // Engine path (C `zpool import [name] -d dir` — silent on success):
    // probe the device directory for importable pools, select by name (or
    // the unique candidate — a rename import), and register the result
    // under its final name.
    if engine_mode() {
        let dir = dir.ok_or_else(|| anyhow::anyhow!("opool import: -d <dir> is required"))?;
        let devices = list_pool_devices(dir)?;
        if devices.is_empty() {
            bail!("opool import: no devices found in '{dir}'");
        }
        let root = oxidefs_fuse::engine::default_root();
        match oxidefs_fuse::spa_engine::SpaPool::import(&root, name, &devices, force) {
            Ok(_pool) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                return Ok(());
            }
            Err(e) => {
                let subject = name.map_or(String::new(), |n| format!("'{n}'"));
                let msg = match &e {
                    // C `zpool import` (list mode, no pool found):
                    // "no pools available to import".
                    Error::PoolNotFound if name.is_none() => {
                        "no pools available to import".to_string()
                    }
                    Error::PoolNotFound => {
                        format!("cannot import {subject}: no such pool available")
                    }
                    Error::AlreadyExists => {
                        format!("cannot import {subject}: a pool with that name already exists")
                    }
                    Error::TemporarilyUnavailable => {
                        format!("cannot import {subject}: pool is active, use -F")
                    }
                    Error::InvalidArgument => format!("cannot import {subject}: {e}"),
                    other => format!("cannot import {subject}: {other}"),
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        match name {
            Some(n) => println!(
                "import pool '{}'{}{}",
                n,
                if readonly { " (readonly)" } else { "" },
                if force { " (force)" } else { "" }
            ),
            None => println!(
                "import first importable pool{}",
                if readonly { " (readonly)" } else { "" }
            ),
        }
        if let Some(d) = dir {
            println!("  alt_root: {d}");
        }
        println!("  hostid:   {hostid}");
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolImport,
            ZFS_IOC_POOL_IMPORT
        );
    }
    Ok(())
}

fn cmd_export(
    names: &[String],
    list: bool,
    force: bool,
    dir: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if list {
        // Engine mode: with `-d`, list the importable candidates on that
        // device directory (`spa_tryimport` probe); without it, list the
        // registered (exportable) pools.
        if engine_mode() {
            let root = oxidefs_fuse::engine::default_root();
            match dir {
                Some(d) => {
                    let devices = list_pool_devices(d)?;
                    if devices.is_empty() {
                        bail!("opool export: no devices found in '{d}'");
                    }
                    let candidates = oxidefs_fuse::spa_engine::SpaPool::tryimport(&devices)
                        .map_err(|e| anyhow::anyhow!("cannot probe '{d}': {e}"))?;
                    return render_importable(&candidates, json);
                }
                None => {
                    let pools = oxidefs_fuse::spa_engine::spa_registered_pools(&root);
                    if json {
                        println!("{}", serde_json::json!({ "pools": pools }));
                    } else if pools.is_empty() {
                        println!("exportable pools (none)");
                    } else {
                        println!("exportable pools:");
                        for p in &pools {
                            println!("  {p}");
                        }
                    }
                    return Ok(());
                }
            }
        }
        if json {
            let desc = CommandDescriptor {
                command: IocCmd::PoolExport.to_string(),
                cmd_num: ZFS_IOC_POOL_EXPORT,
                payload: serde_json::json!({ "list": true }),
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
        } else {
            println!("importable pools (MVP: no backend registered yet):");
            println!("  (none)");
        }
        return Ok(());
    }

    if names.is_empty() {
        bail!("opool export: no pool name supplied (use `opool export -a` to list)");
    }
    for n in names {
        PoolConfig::validate_name(n)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolExport.to_string(),
        cmd_num: ZFS_IOC_POOL_EXPORT,
        payload: serde_json::json!({ "names": names, "force": force }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolExport, &desc, json);
    }

    // Engine path (C `zpool export name…` — silent on success): flush the
    // pool, mark its labels `POOL_STATE_EXPORTED`, and unregister it.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        for n in names {
            match oxidefs_fuse::spa_engine::spa_export_pool(&root, n, force) {
                Ok(()) => {}
                Err(e) => {
                    let msg = match &e {
                        Error::PoolNotFound => format!("cannot export '{n}': no such pool"),
                        other => format!("cannot export '{n}': {other}"),
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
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
        for n in names {
            println!("export pool '{}'{}", n, if force { " (force)" } else { "" });
        }
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolExport,
            ZFS_IOC_POOL_EXPORT
        );
    }
    Ok(())
}

/// `zpool import` list mode / K3 `spa_tryimport` handler: a read-only
/// probe of the device directory — the candidates live in the labels,
/// deduped by pool guid and sorted by name. Nothing is opened, written,
/// or registered. C parity: an empty device directory is *not* an error —
/// `no pools available to import` (stderr, rc=0).
fn cmd_tryimport(
    name: Option<&str>,
    dir: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if mount.is_some() {
        bail!("opool tryimport: --mount is not supported (read-only probe)");
    }
    let dir = dir.ok_or_else(|| anyhow::anyhow!("opool tryimport: -d <dir> is required"))?;
    let devices = list_pool_devices(dir)?;
    let candidates = if devices.is_empty() {
        Vec::new()
    } else {
        oxidefs_fuse::spa_engine::SpaPool::tryimport(&devices)
            .map_err(|e| anyhow::anyhow!("cannot probe '{dir}': {e}"))?
    };
    let filtered: Vec<_> = match name {
        Some(n) => candidates
            .into_iter()
            .filter(|c| c.get_string("name") == Some(n))
            .collect(),
        None => candidates,
    };
    render_importable(&filtered, json)
}

/// Enumerate the pool device candidates in `dir` (the C
/// `zpool import -d` directory scan): regular files only, sorted for
/// deterministic candidate ordering.
fn list_pool_devices(dir: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let rd = std::fs::read_dir(dir).map_err(|e| anyhow::anyhow!("cannot read '{dir}': {e}"))?;
    for entry in rd {
        let entry = entry.map_err(|e| anyhow::anyhow!("cannot read '{dir}': {e}"))?;
        if entry.file_type()?.is_file() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// Render importable-pool candidates in the C `zpool import` list-mode
/// format (C `show_import` + `print_import_config`,
/// `cmd/zpool/zpool_main.c`): one detail block per candidate, separated
/// by a blank line when there are several:
///
/// ```text
///   pool: tank
///     id: 1234567890123456789
///  state: ONLINE
/// action: The pool can be imported using its name or numeric identifier.
/// config:
///
/// \ttank            ONLINE
/// \t  /path/to/img  ONLINE
/// ```
///
/// The engine MVP reports healthy pools, so the pool and vdev states are
/// `ONLINE` (C `zpool_state_to_name` on a tryimport probe). Zero
/// candidates is C parity: `no pools available to import` on stderr with
/// rc=0 (a nameless list is not an error in C).
fn render_importable(candidates: &[oxidefs_fuse::Nvlist], json: bool) -> Result<()> {
    if json {
        let arr: Vec<serde_json::Value> = candidates
            .iter()
            .map(|c| {
                serde_json::json!({
                    "name": c.get_string("name"),
                    "state": c.get_u64("state").map(pool_state_name),
                    "pool_guid": c.get_u64("pool_guid"),
                    "txg": c.get_u64("txg"),
                    "location": first_leaf_path(c),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }
    if candidates.is_empty() {
        eprintln!("no pools available to import");
        return Ok(());
    }
    for (i, c) in candidates.iter().enumerate() {
        if i > 0 {
            // C `import_pools`: a blank line separates consecutive blocks.
            println!();
        }
        render_import_block(c);
    }
    Ok(())
}

/// One C `show_import` detail block (the engine MVP shape: a healthy pool,
/// no comment/status lines).
fn render_import_block(candidate: &oxidefs_fuse::Nvlist) {
    let name = candidate.get_string("name").unwrap_or("");
    let guid = candidate.get_u64("pool_guid").unwrap_or(0);

    // (depth, display name) rows — C prints the pool name at depth 0 and
    // each vdev at depth 2·level. The C tryimport config's `vdev_tree`
    // starts at the root vdev (the engine label tree starts at the top
    // vdev), so a literal `root` node is unwrapped and its children are
    // walked from depth 2.
    let mut rows: Vec<(usize, String)> = vec![(0, name.to_string())];
    if let Some(tree) = candidate.get_nvlist("vdev_tree") {
        let tops: Vec<&oxidefs_fuse::Nvlist> = if tree.get_string("type") == Some("root") {
            tree.get_nvlist_array("children")
                .map(|a| a.iter().collect())
                .unwrap_or_default()
        } else {
            vec![tree]
        };
        for top in tops {
            walk_import_rows(top, 2, &mut rows);
        }
    }

    // C `max_width`: the max of `strlen(name) + depth` over the vdev
    // names and the pool name, minimum 10.
    let width = rows
        .iter()
        .map(|(d, n)| n.len() + d)
        .max()
        .unwrap_or(0)
        .max(10);

    println!("  pool: {name}");
    println!("    id: {guid}");
    println!(" state: ONLINE");
    println!("action: The pool can be imported using its name or numeric identifier.");
    println!("config:");
    println!();
    for (depth, display) in &rows {
        println!(
            "\t{:pad$}{:<w$}  ONLINE",
            "",
            display,
            pad = depth,
            w = width - depth
        );
    }
}

/// Append the `(depth, display name)` rows for `node` and its children
/// (C `print_import_config` recurses at `depth + 2`; the display name is
/// the leaf `path`, or `<type>-<id>` for an internal vdev — C
/// `zpool_vdev_name` with `VDEV_NAME_TYPE_ID`, where the id is the pool
/// table's id, i.e. the label id + 1 since the label table omits the
/// root vdev).
fn walk_import_rows(node: &oxidefs_fuse::Nvlist, depth: usize, rows: &mut Vec<(usize, String)>) {
    let display = match node.get_string("path") {
        Some(p) => p.to_string(),
        None => {
            let ty = node.get_string("type").unwrap_or("vdev");
            let id = node.get_u64("id").unwrap_or(0) + 1;
            format!("{ty}-{id}")
        }
    };
    rows.push((depth, display));
    for child in node.get_nvlist_array("children").unwrap_or_default() {
        walk_import_rows(child, depth + 2, rows);
    }
}

/// `pool_state_t` name for the label `state` field (0 = ACTIVE,
/// 1 = EXPORTED).
fn pool_state_name(state: u64) -> &'static str {
    match state {
        0 => "active",
        1 => "exported",
        _ => "unknown",
    }
}

/// The first leaf's `path` in the candidate's `vdev_tree` (the C list-mode
/// LOCATION column), or `None` when the config carries no leaf paths.
fn first_leaf_path(candidate: &oxidefs_fuse::Nvlist) -> Option<String> {
    fn walk(nv: &oxidefs_fuse::Nvlist) -> Option<String> {
        if let Some(p) = nv.get_string("path") {
            return Some(p.to_string());
        }
        for child in nv.get_nvlist_array("children").unwrap_or_default() {
            if let Some(p) = walk(child) {
                return Some(p);
            }
        }
        None
    }
    candidate.get_nvlist("vdev_tree").and_then(walk)
}

/// `zpool status` parity handler: byte-identical output to `zpool status`
/// for the named pool (or all active pools when no name is given).
fn cmd_status(
    name: Option<&str>,
    verbose: bool,
    json: bool,
    mount: Option<&str>,
    dev: Option<&str>,
) -> Result<()> {
    // `-v` only changes the `errors:` section when data errors exist.
    let _ = verbose;

    // K1 gate (PLAN_K1 §2.3): `--dev` runs the dispatch-table probe — issue
    // all 44 MVP `IocCmd` variants against the device and assert each
    // returns `ENOSYS`, proving the `ZFS_IOC_*` → handler map is complete.
    if let Some(dev) = dev {
        return probe_dispatch(dev, json);
    }

    if mount.is_some() || json {
        // FUSE / JSON-descriptor path (Phase-2 wire exercise).
        let pool = name.unwrap_or("unknown");
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;

        // MVP: synthesise plausible stats to exercise the wire format.
        let mut stats = PoolStats::default();
        stats.capacity = 200 * 1024 * 1024 * 1024;
        stats.allocated = 32 * 1024 * 1024 * 1024 + 512 * 1024 * 1024;
        stats.free = 167 * 1024 * 1024 * 1024 + 512 * 1024 * 1024;
        stats.txg = Txg::from_u64(1);

        let desc = CommandDescriptor {
            command: IocCmd::PoolStats.to_string(),
            cmd_num: ZFS_IOC_POOL_STATS,
            payload: serde_json::json!({ "name": pool, "stats": stats }),
        };

        if let Some(_mp) = mount {
            return dispatch_via_fuse(IocCmd::PoolStats, &desc, json);
        }
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    // Engine path (C `zpool status`): active when `OFS_ROOT` names the
    // engine root.  Render every registered pool (the named one, or all of
    // them) exactly like `zpool status`.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
        // The union of the K2 SPA registry and the Phase-2 file registry.
        let pools: Vec<String> = match name {
            Some(n) => {
                PoolConfig::validate_name(n)
                    .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
                vec![n.to_string()]
            }
            None => {
                let mut all: Vec<String> = oxidefs_fuse::spa_engine::spa_registered_pools(&root);
                for p in oxidefs_fuse::engine::registered_pools(&root) {
                    if !all.contains(&p) {
                        all.push(p);
                    }
                }
                all
            }
        };

        if pools.is_empty() {
            // C `zpool status` with no pools: message to stderr, rc 0.
            eprintln!("no pools available");
            return Ok(());
        }

        let mut first = true;
        for pool in &pools {
            // `zpool status` separates consecutive pool sections with a blank
            // line.
            if !first {
                println!();
            }
            first = false;
            let status = match engine_status_for(&root, pool) {
                Ok(s) => s,
                Err(_) => {
                    eprintln!("cannot open '{pool}': no such pool");
                    std::process::exit(1);
                }
            };
            print!("{}", render_pool_status(&status));
        }
        return Ok(());
    }

    // Wire-parity path (default): render exactly like `zpool status`,
    // reading the live pool via the ioctl backend.
    let pools: Vec<String> = match name {
        Some(n) => {
            PoolConfig::validate_name(n)
                .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
            vec![n.to_string()]
        }
        None => pool_names()?,
    };
    if pools.is_empty() {
        // C `zpool status` with no pools: message to stderr, rc 0.
        eprintln!("no pools available");
        return Ok(());
    }
    let mut first = true;
    for pool in &pools {
        // `zpool status` separates consecutive pool sections with a blank line.
        if !first {
            println!();
        }
        first = false;
        let status = match PoolStatus::get(pool) {
            Ok(s) => s,
            Err(_) => {
                eprintln!("cannot open '{pool}': no such pool");
                std::process::exit(1);
            }
        };
        print!("{}", render_pool_status(&status));
    }
    Ok(())
}

/// Synthesise the `zpool status` nvlist for a registered engine pool: a
/// single `file` vdev (the backing vdev file) in the `ONLINE` state, no data
/// errors — the shape `render_pool_status` (and C `zpool status`) expect.
fn engine_pool_status(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    let pool = oxidefs_fuse::engine::Pool::open(root, name, Txg::MINIMUM)?;
    let info = pool.info();

    let vdev_stats = {
        let mut s = [0u64; 35];
        s[VS_STATE] = VDEV_STATE_HEALTHY; // vs_aux stays 0 (no aux text)
        s
    };

    let mut file = Nvlist::new();
    file.set_string("type", "file");
    file.set_string("path", &info.vdev);
    file.set_u64_array("vdev_stats", &vdev_stats);

    let mut tree = Nvlist::new();
    tree.set_string("type", "root");
    tree.set_u64_array("vdev_stats", &vdev_stats);
    tree.set_nvlist_array("children", vec![file]);

    let mut config = Nvlist::new();
    config.set_string("name", name);
    config.set_u64("state", 0); // POOL_STATE_ACTIVE
    config.set_nvlist("vdev_tree", tree);
    config.set_u64("error_count", 0);

    Ok(PoolStatus {
        name: name.to_string(),
        config,
        props: Nvlist::new(),
        cookie: 0,
    })
}

/// Resolve the `zpool status` nvlist for an engine-registered pool, preferring
/// the K2 SPA engine and falling back to the Phase-2 file engine (the K4
/// path).
fn engine_status_for(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    if oxidefs_fuse::spa_engine::spa_pool_registered(root, name) {
        return spa_pool_status(root, name);
    }
    engine_pool_status(root, name)
}

/// Synthesise the `zpool status` nvlist for a K2 SPA-registered pool: the
/// label config with the runtime surface layered on ([`SpaPool::status`]).
fn spa_pool_status(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    let pool = oxidefs_fuse::spa_engine::SpaPool::open(root, name)?;
    let config = pool.status();
    Ok(PoolStatus {
        name: name.to_string(),
        config,
        props: Nvlist::new(),
        cookie: 0,
    })
}

fn cmd_scrub(
    name: &str,
    offline: bool,
    resilver: bool,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    validate_scrub_flags(offline, resilver, wait, status, cancel, pause, resume)?;

    // Engine path (C `zpool scrub`): a real start / wait / cancel / status on
    // the SPA pool. Prints nothing on success (matching C `zpool scrub`).
    if engine_mode() {
        return scrub_engine(name, wait, status, cancel, pause, resume);
    }

    // Stub / wire path (no `OFS_ROOT`): describe the command.
    let desc = CommandDescriptor {
        command: IocCmd::PoolScrub.to_string(),
        cmd_num: ZFS_IOC_POOL_SCRUB,
        payload: serde_json::json!({
            "name": name,
            "offline": offline,
            "resilver": resilver,
            "wait": wait,
            "status": status,
            "cancel": cancel,
            "pause": pause,
            "resume": resume,
        }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolScrub, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    let (verb, is_status) = if status {
        ("status", true)
    } else if cancel {
        ("cancel scrub", false)
    } else if wait {
        ("scrub (wait)", false)
    } else if pause {
        ("pause scrub", false)
    } else if resume {
        ("resume scrub", false)
    } else if resilver {
        ("resilver", false)
    } else if offline {
        ("offline scrub", false)
    } else {
        ("scrub", false)
    };
    if is_status {
        println!("show {verb} of pool '{name}'");
    } else {
        println!("start {verb} of pool '{name}'");
    }
    println!(
        "  command:  {} (0x{:06x})",
        IocCmd::PoolScrub,
        ZFS_IOC_POOL_SCRUB
    );
    Ok(())
}

/// Engine-mode `opool scrub` (C `zpool scrub`): start / wait / cancel a real
/// scan, or print the scan status, on the SPA pool. `-p` (pause) and `-r`
/// (resume) are accepted for C-parity but the MVP engine implements only the
/// SCRUB scan verb (K7-6 scope), so they report "not supported".
fn scrub_engine(
    name: &str,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
) -> Result<()> {
    let root = oxidefs_fuse::engine::default_root();
    if !oxidefs_fuse::spa_engine::spa_pool_registered(&root, name) {
        eprintln!("cannot open '{name}': no such pool");
        std::process::exit(1);
    }

    // The MVP engine implements only the SCRUB scan verb; pause/resume map to
    // a `SUSPENDED` state it does not track yet (K7-6 scope).
    if pause || resume {
        let flag = if pause { "-p (pause)" } else { "-r (resume)" };
        eprintln!("cannot scrub '{name}': {flag} is not supported by the engine");
        std::process::exit(1);
    }

    if status {
        // C `zpool scrub -s`: print the `scan:` block (nothing when idle).
        let ps = spa_pool_status(&root, name)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
        print!("{}", oxidefs_user::pool::render_scan_status(&ps));
        return Ok(());
    }

    let mut pool = oxidefs_fuse::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;

    if cancel {
        pool.cancel_scrub()
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "cancel scrub", &e)))?;
        return Ok(());
    }

    if wait {
        // C `zpool scrub -w`: start (if not already scanning), then wait.
        if pool.scan_status().is_none() {
            pool.scrub()
                .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
        }
        pool.wait_op()
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "wait for scrub", &e)))?;
        return Ok(());
    }

    // Default: start a scrub (C `zpool scrub`).
    pool.scrub()
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
    Ok(())
}

/// `opool add` (C `zpool add`): add the specified vdev(s) to an existing pool
/// via `SpaPool::add` in engine mode.
fn cmd_add(name: &str, vdevs: &[String]) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool add requires the engine mode (set OFS_ROOT)");
    }
    let devices = parse_add_vdevs(vdevs);
    if devices.is_empty() {
        bail!("missing vdev specification");
    }
    let root = oxidefs_fuse::engine::default_root();
    let paths: Vec<PathBuf> = devices.iter().map(PathBuf::from).collect();
    let mut pool = oxidefs_fuse::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    pool.add(&paths)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    // Record the new device(s) in the registry so a *subsequent* `opool status`
    // re-opens them (cross-invocation persistence for C `zpool add`).
    for p in &paths {
        oxidefs_fuse::spa_engine::spa_register_device(&root, name, p)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    }
    Ok(())
}

/// `opool attach` (C `zpool attach`): attach `new_device` to `target` via
/// `SpaPool::attach` in engine mode.
fn cmd_attach(name: &str, target: &str, new_device: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool attach requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_fuse::engine::default_root();
    let mut pool = oxidefs_fuse::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    pool.attach(Path::new(target), Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    // Record the new leg in the registry so a *subsequent* `opool status`
    // re-opens it (cross-invocation persistence for C `zpool attach`).
    oxidefs_fuse::spa_engine::spa_register_device(&root, name, Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    Ok(())
}

/// Validate the `opool scrub` flag combination: `-o`/`-T` are mutually
/// exclusive, the control verbs (`-s`/`-c`/`-p`/`-r`) are mutually exclusive,
/// and `-w` cannot be combined with a control verb.
fn validate_scrub_flags(
    offline: bool,
    resilver: bool,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
) -> Result<()> {
    if offline && resilver {
        bail!("-o (offline) and -T (resilver) are mutually exclusive");
    }
    let controls = [status, cancel, pause, resume];
    if controls.iter().filter(|b| **b).count() > 1 {
        bail!("invalid option combination: -s, -c, -p, and -r are mutually exclusive");
    }
    if wait && (status || cancel || pause || resume) {
        bail!("invalid option combination: -w cannot be used with -s, -c, -p, or -r");
    }
    Ok(())
}

/// Extract the device paths from an `opool add` vdev specification, stripping
/// a leading vdev-type keyword (`mirror`, `raidz`, `log`, `cache`, …). The MVP
/// engine adds each device as a top-level vdev, so only the device paths are
/// forwarded (the grouping keyword is a documented no-op).
fn parse_add_vdevs(specs: &[String]) -> Vec<String> {
    const TYPES: &[&str] = &[
        "mirror", "raidz", "raidze", "raidz1", "raidz2", "raidz3", "raidz4", "log", "cache",
    ];
    let mut out = Vec::new();
    for (i, s) in specs.iter().enumerate() {
        if i == 0 && TYPES.contains(&s.as_str()) {
            continue;
        }
        out.push(s.clone());
    }
    out
}

/// Map an engine [`oxidefs_core::Error`] from a scrub/add/attach verb to a
/// C-`zpool`-style error text (C `zpool_do_scrub` / `zpool_do_add` /
/// `zpool_do_attach` stderr).
fn engine_err_text(name: &str, verb: &str, err: &Error) -> String {
    match err {
        Error::PoolNotFound => format!("cannot open '{name}': no such pool"),
        Error::NotPermitted => format!("cannot {verb} '{name}': no scan in progress"),
        Error::PoolStateError => {
            format!("cannot {verb} '{name}': scrub or resilver in progress")
        }
        Error::AlreadyExists => format!("cannot {verb} '{name}': device already exists in pool"),
        Error::NotSupported => format!("cannot {verb} '{name}': unsupported vdev configuration"),
        Error::VdevNotFound => format!("cannot {verb} '{name}': invalid target vdev"),
        Error::NoSpaceLeft => format!("cannot {verb} '{name}': insufficient capacity in pool"),
        Error::InvalidArgument => format!("cannot {verb} '{name}': invalid vdev"),
        other => format!("cannot {verb} '{name}': {other}"),
    }
}

// ─────────────────────────────────────────────────────────────────
// Phase B: the nine thin `zpool` parity commands — DUMMY implementations.
//
// These make the binary build and the existing test suite run, but they are
// intentionally inert: the wire-parity default backend only emits the
// [`CommandDescriptor`] the backend would `ioctl`. The engine path and the
// C-`zpool`-byte-parity output land in a later phase (see
// `80_PLAN_opool_missing_commands.md`, Phase B).
// ─────────────────────────────────────────────────────────────────

/// Shared body for the thin Phase-B dummies: emit the [`CommandDescriptor`]
/// through FUSE (when `--mount` is set) or as JSON / a short human line.
fn emit_cmd(cmd: IocCmd, desc: CommandDescriptor, mount: Option<&str>, json: bool) -> Result<()> {
    if let Some(_mp) = mount {
        return dispatch_via_fuse(cmd, &desc, json);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("  command:  {cmd} (0x{:06x})", desc.cmd_num);
    }
    Ok(())
}

/// `opool version` (C `zpool version`): CLI-only, no ioctl.
fn cmd_version(json: bool, mount: Option<&str>) -> Result<()> {
    let _ = mount; // no wire path (CLI-only)
    let version = env!("CARGO_PKG_VERSION");
    if json {
        println!(
            "{}",
            serde_json::json!({ "opool": version, "zfs_module": "2.4.4" })
        );
    } else {
        println!("opool-{version} (OxideFS)");
        println!("  zfs module: 2.4.4");
    }
    Ok(())
}

/// `opool get` (C `zpool get`): show pool properties.
fn cmd_get(
    properties: &str,
    pool: &str,
    output: Option<&str>,
    headerless: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolGetProps.to_string(),
        cmd_num: ZFS_IOC_POOL_GET_PROPS,
        payload: serde_json::json!({
            "pool": pool,
            "properties": properties,
            "output": output,
            "headerless": headerless,
        }),
    };
    emit_cmd(IocCmd::PoolGetProps, desc, mount, json)
}

/// `opool set` (C `zpool set`): set a pool (or vdev) property.
fn cmd_set(
    prop_value: &str,
    pool: &str,
    vdev: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolSetProps.to_string(),
        cmd_num: ZFS_IOC_POOL_SET_PROPS,
        payload: serde_json::json!({ "pool": pool, "prop": prop_value, "vdev": vdev }),
    };
    emit_cmd(IocCmd::PoolSetProps, desc, mount, json)
}

/// `opool online` (C `zpool online`): bring device(s) back online.
fn cmd_online(
    pool: &str,
    devices: &[String],
    expand: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::VdevSetState.to_string(),
        cmd_num: ZFS_IOC_VDEV_SET_STATE,
        payload: serde_json::json!({ "pool": pool, "devices": devices, "expand": expand }),
    };
    emit_cmd(IocCmd::VdevSetState, desc, mount, json)
}

/// `opool offline` (C `zpool offline`): take device(s) off-line.
fn cmd_offline(
    pool: &str,
    devices: &[String],
    force: bool,
    temporary: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::VdevSetState.to_string(),
        cmd_num: ZFS_IOC_VDEV_SET_STATE,
        payload: serde_json::json!({
            "pool": pool,
            "devices": devices,
            "force": force,
            "temporary": temporary,
        }),
    };
    emit_cmd(IocCmd::VdevSetState, desc, mount, json)
}

/// `opool clear` (C `zpool clear`): clear device error counts.
fn cmd_clear(
    pool: &str,
    device: Option<&str>,
    force: bool,
    dryrun: bool,
    extreme: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::Clear.to_string(),
        cmd_num: ZFS_IOC_CLEAR,
        payload: serde_json::json!({
            "pool": pool,
            "device": device,
            "force": force,
            "dryrun": dryrun,
            "extreme": extreme,
        }),
    };
    emit_cmd(IocCmd::Clear, desc, mount, json)
}

/// `opool reopen` (C `zpool reopen`): reopen the pool(s) to refresh vdev sizes.
fn cmd_reopen(pools: &[String], no_restart: bool, json: bool, mount: Option<&str>) -> Result<()> {
    for pool in pools {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolReopen.to_string(),
        cmd_num: ZFS_IOC_POOL_REOPEN,
        payload: serde_json::json!({ "pools": pools, "no_restart": no_restart }),
    };
    emit_cmd(IocCmd::PoolReopen, desc, mount, json)
}

/// `opool reguid` (C `zpool reguid`): regenerate the pool GUID.
fn cmd_reguid(pool: &str, guid: Option<&str>, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolReguid.to_string(),
        cmd_num: ZFS_IOC_POOL_REGUID,
        payload: serde_json::json!({ "pool": pool, "guid": guid }),
    };
    emit_cmd(IocCmd::PoolReguid, desc, mount, json)
}

/// `opool sync` (C `zpool sync`): sync the pool transaction-group.
fn cmd_sync(pools: &[String], force: bool, json: bool, mount: Option<&str>) -> Result<()> {
    for pool in pools {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolSync.to_string(),
        cmd_num: ZFS_IOC_POOL_SYNC,
        payload: serde_json::json!({ "pools": pools, "force": force }),
    };
    emit_cmd(IocCmd::PoolSync, desc, mount, json)
}

// ─────────────────────────────────────────────────────────────────
// `opool list` (C `zpool list`)
// ─────────────────────────────────────────────────────────────────────

/// A single `zpool list` row: the raw property values (formatted at render
/// time so the formatting is unit-testable in isolation).
#[derive(Debug, Clone)]
struct ListRow {
    name: String,
    size: u64,
    allocated: u64,
    free: u64,
    /// 0 renders as `"-"` (C `zpool_get_prop` checkpoint/expandsize).
    checkpoint: u64,
    /// 0 renders as `"-"`.
    expandsize: u64,
    /// `u64::MAX` (`ZFS_FRAG_INVALID`) renders as `"-"`; else `{n}%`.
    fragmentation: u64,
    /// Integer percent (`{n}%`).
    capacity: u64,
    /// `dedupratio` × 100 (`"1.00x"` for 100).
    dedupratio: u64,
    /// The root vdev state (7 == `VDEV_STATE_HEALTHY` → `"ONLINE"`).
    health: u64,
    /// `None` renders as `"-"` (a pool with no `altroot` set).
    altroot: Option<String>,
}

/// Render the `zpool list` table (header + one row per pool), byte-for-byte
/// identical to C `zpool list` (non-verbose, non-scripted).
///
/// Column widths: `NAME` is left-justified to `max(4, longest name)`; the
/// numeric columns are **fixed** (`SIZE`/`ALLOC`/`FREE`/`FRAG`/`CAP`/`DEDUP`
/// = 5, `CKPOINT` = 7, `EXPANDSZ` = 8, `HEALTH` = 8) and right-justified —
/// they are *not* value-expanded in C (numeric props are `pl_fixed`); `ALTROOT`
/// (the last, left-justified column) prints raw. Values longer than their
/// width overflow (no truncation), matching C `printf("%*s", w, v)`.
fn render_list(rows: &[ListRow]) -> String {
    // Every column after NAME is fixed-width, right-justified (numeric props are
    // `pl_fixed` in C and are *not* value-expanded); only the last column
    // (ALTROOT, left-justified) prints raw with no width specifier.
    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4);

    let mut out = String::new();
    // Header: the column names, aligned exactly as the data rows.
    out.push_str(&format!("{:<1$}", "NAME", name_w));
    out.push_str(&format!(
        "  {:>5}  {:>5}  {:>5}  {:>7}  {:>8}  {:>5}  {:>5}  {:>5}  {:>8}  {}",
        "SIZE", "ALLOC", "FREE", "CKPOINT", "EXPANDSZ", "FRAG", "CAP", "DEDUP", "HEALTH", "ALTROOT"
    ));
    out.push('\n');

    for r in rows {
        let size = fmt_size(r.size);
        let alloc = fmt_size(r.allocated);
        let free = fmt_size(r.free);
        let ckpt = fmt_ckpt(r.checkpoint);
        let expand = fmt_ckpt(r.expandsize);
        let frag = fmt_frag(r.fragmentation);
        let cap = fmt_cap(r.capacity);
        let dedup = fmt_dedup(r.dedupratio);
        let health = fmt_health(r.health);
        let altroot = r.altroot.clone().unwrap_or_else(|| "-".to_string());
        out.push_str(&format!("{:<1$}", r.name, name_w));
        out.push_str(&format!(
            "  {:>5}  {:>5}  {:>5}  {:>7}  {:>8}  {:>5}  {:>5}  {:>5}  {:>8}  {}",
            size, alloc, free, ckpt, expand, frag, cap, dedup, health, altroot
        ));
        out.push('\n');
    }

    out
}

// `zpool list` value formatters (C `zpool_get_prop`, non-literal).

/// `size` / `allocated` / `free` → `zfs_nicenum` (0 → `"0"`, never `-`).
fn fmt_size(v: u64) -> String {
    zfs_nicenum(v)
}

/// `checkpoint` / `expandsize` → `-` when 0, else `zfs_nicenum`.
fn fmt_ckpt(v: u64) -> String {
    if v == 0 {
        "-".to_string()
    } else {
        zfs_nicenum(v)
    }
}

/// `fragmentation` → `-` when `ZFS_FRAG_INVALID` (`u64::MAX`), else `{n}%`.
fn fmt_frag(v: u64) -> String {
    if v == u64::MAX {
        "-".to_string()
    } else {
        format!("{v}%")
    }
}

/// `capacity` → `{n}%`.
fn fmt_cap(v: u64) -> String {
    format!("{v}%")
}

/// `dedupratio` (×100) → `{v/100}.{v%100:02}x` (100 → `"1.00x"`).
fn fmt_dedup(v: u64) -> String {
    format!("{}.{:02}x", v / 100, v % 100)
}

/// `health` (root vdev state) → `ONLINE` / `DEGRADED` / `FAULTED` / ...
fn fmt_health(v: u64) -> &'static str {
    vdev_state_to_name(v, 0)
}

/// `opool list` — render the active pools exactly like C `zpool list`.
///
/// Contracts (verified byte-for-byte against a live `zpool list`):
/// - No names → every active pool, in **system order**; with no pools at all,
///   `no pools available` goes to **stdout** and the exit code is 0.
/// - Named pools → the subset of active pools, in **system order** (not arg
///   order); each unknown name emits `cannot open '<name>': no such pool` to
///   stderr (in arg order). If at least one named pool is listed the exit
///   code is 0; if none are, it is 1 (the errors are already printed).
fn cmd_list(names: &[String], json: bool, mount: Option<&str>) -> Result<()> {
    // FUSE / JSON-descriptor path (Phase-2 wire exercise).
    if mount.is_some() || json {
        let desc = CommandDescriptor {
            command: IocCmd::PoolConfigs.to_string(),
            cmd_num: ZFS_IOC_POOL_CONFIGS,
            payload: serde_json::json!({ "names": names }),
        };
        if let Some(_mp) = mount {
            return dispatch_via_fuse(IocCmd::PoolConfigs, &desc, json);
        }
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    // Engine path (active when `OFS_ROOT` names the engine root): the union
    // of the K2 SPA registry and the Phase-2 file registry.
    if engine_mode() {
        return engine_list(names);
    }

    // Wire-parity path (default): read the live pools via the ioctl backend.
    let all = pool_names()?;

    if names.is_empty() {
        if all.is_empty() {
            println!("no pools available");
            return Ok(());
        }
        let rows = all
            .iter()
            .map(|n| wire_row(n))
            .collect::<Result<Vec<_>>>()?;
        print!("{}", render_list(&rows));
        return Ok(());
    }

    // Named subset: errors in arg order, rows in system order, rc per the
    // contract above.
    let wanted: std::collections::HashSet<&String> = names.iter().collect();
    for n in names {
        if !all.contains(n) {
            eprintln!("cannot open '{n}': no such pool");
        }
    }
    let rows: Vec<ListRow> = all
        .iter()
        .filter(|n| wanted.contains(n))
        .map(|n| wire_row(n))
        .collect::<Result<Vec<_>>>()?;
    if rows.is_empty() {
        std::process::exit(1);
    }
    print!("{}", render_list(&rows));
    Ok(())
}

/// Build a `zpool list` row from the kernel's `ZFS_IOC_POOL_GET_PROPS`
/// nvlist (each property is an nvlist `{ source, value }`).
///
/// Defaults mirror C `zpool_get_prop`: missing numeric props read as their
/// value-less default (0 → `-` for checkpoint/expandsize), `fragmentation`
/// defaults to `ZFS_FRAG_INVALID` (`-`), `dedupratio` to 100 (`1.00x`), and
/// a missing `altroot` renders as `-`.
fn wire_row(name: &str) -> Result<ListRow> {
    let props = pool_get_props(name)?;
    let prop_u64 = |key: &str| props.get_nvlist(key).and_then(|n| n.get_u64("value"));
    Ok(ListRow {
        name: name.to_string(),
        size: prop_u64("size").unwrap_or(0),
        allocated: prop_u64("allocated").unwrap_or(0),
        free: prop_u64("free").unwrap_or(0),
        checkpoint: prop_u64("checkpoint").unwrap_or(0),
        expandsize: prop_u64("expandsize").unwrap_or(0),
        fragmentation: prop_u64("fragmentation").unwrap_or(u64::MAX),
        capacity: prop_u64("capacity").unwrap_or(0),
        dedupratio: prop_u64("dedupratio").unwrap_or(100),
        health: prop_u64("health").unwrap_or(VDEV_STATE_HEALTHY),
        altroot: props
            .get_nvlist("altroot")
            .and_then(|n| n.get_string("value"))
            .map(|s| s.to_string()),
    })
}

/// `zpool list` over the engine pools: the union of the K2 SPA registry and
/// the Phase-2 file registry, with the same name-filter / rc semantics as the
/// wire path.
fn engine_list(names: &[String]) -> Result<()> {
    let root = oxidefs_fuse::engine::default_root();
    let mut all: Vec<String> = oxidefs_fuse::spa_engine::spa_registered_pools(&root);
    for p in oxidefs_fuse::engine::registered_pools(&root) {
        if !all.contains(&p) {
            all.push(p);
        }
    }

    if names.is_empty() {
        if all.is_empty() {
            println!("no pools available");
            return Ok(());
        }
        let rows = all
            .iter()
            .map(|n| engine_row(&root, n))
            .collect::<Result<Vec<_>>>()?;
        print!("{}", render_list(&rows));
        return Ok(());
    }

    let wanted: std::collections::HashSet<&String> = names.iter().collect();
    for n in names {
        if !all.contains(n) {
            eprintln!("cannot open '{n}': no such pool");
        }
    }
    let rows: Vec<ListRow> = all
        .iter()
        .filter(|n| wanted.contains(n))
        .map(|n| engine_row(&root, n))
        .collect::<Result<Vec<_>>>()?;
    if rows.is_empty() {
        std::process::exit(1);
    }
    print!("{}", render_list(&rows));
    Ok(())
}

/// Build a `zpool list` row for an engine-registered pool (K2 SPA first,
/// then the Phase-2 file engine).
///
/// The engine does not track checkpoint / expandsize / fragmentation, so those
/// render as `-` (C's invalid representation); capacity is derived as
/// `alloc * 100 / size`; dedup is the default `1.00x`; the pool is `ONLINE`
/// with no `altroot`.
fn engine_row(root: &Path, name: &str) -> Result<ListRow> {
    let (size, allocated, free) = if oxidefs_fuse::spa_engine::spa_pool_registered(root, name) {
        let pool = oxidefs_fuse::spa_engine::SpaPool::open(root, name)?;
        let status = pool.status();
        let size = pool.list_size();
        let allocated = status.get_u64("allocated").unwrap_or(0);
        let free = status.get_u64("free").unwrap_or(0);
        (size, allocated, free)
    } else {
        let info = oxidefs_fuse::engine::Pool::open(root, name, Txg::MINIMUM)?.info();
        (info.size, info.used, info.free)
    };
    let capacity = if size == 0 { 0 } else { allocated * 100 / size };
    Ok(ListRow {
        name: name.to_string(),
        size,
        allocated,
        free,
        checkpoint: 0,
        expandsize: 0,
        fragmentation: u64::MAX,
        capacity,
        dedupratio: 100,
        health: VDEV_STATE_HEALTHY,
        altroot: None,
    })
}

// ─────────────────────────────────────────────────────────────────────
// K1 dispatch-table probe
// ─────────────────────────────────────────────────────────────────────

/// K1 gate probe: issue **all 44** `IocCmd` variants against `dev` and
/// assert each returns `ENOSYS` (errno 38).
///
/// Must be run as root (or with `CAP_SYS_ADMIN`); otherwise the K1
/// secpolicy check returns `EPERM` before the `ENOSYS` handler stub.
fn probe_dispatch(dev: &str, json: bool) -> Result<()> {
    const EXPECTED: i32 = libc::ENOSYS; // 38

    // Fail fast with a clear message if the device cannot be opened.
    if let Err(oxidefs_user::IoctlError::OpenFailed { path, .. }) =
        oxidefs_user::ioctl_call_on(dev, "probe", IocCmd::PoolStats, 0)
    {
        bail!("cannot open '{path}': device missing (is the oxidefs module loaded?)");
    }

    let mut rows: Vec<(IocCmd, i32)> = Vec::new();
    for cmd in IocCmd::ALL {
        // `zc_name` = "probe": a valid NUL-terminated name (kernel namecheck).
        let errno = match oxidefs_user::ioctl_call_on(dev, "probe", cmd, 0) {
            Ok(_) => -1, // success is not expected in K1
            Err(e) => e.errno().unwrap_or(-1),
        };
        rows.push((cmd, errno));
    }
    let all_enosys = rows.iter().all(|(_, errno)| *errno == EXPECTED);

    if json {
        let out = serde_json::json!({
            "device": dev,
            "expected_errno": EXPECTED,
            "result": if all_enosys { "PASS" } else { "FAIL" },
            "commands": rows.iter().map(|(cmd, errno)| serde_json::json!({
                "command": cmd.to_string(),
                "code": format!("0x{:06x}", cmd.to_u32()),
                "errno": *errno,
                "ok": *errno == EXPECTED,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "K1 dispatch probe against {dev} ({} commands, expecting errno {} = ENOSYS):",
            rows.len(),
            EXPECTED
        );
        for (cmd, errno) in &rows {
            println!(
                "  {:<16} 0x{:06x}  errno={:<4} {}",
                cmd,
                cmd.to_u32(),
                errno,
                if *errno == EXPECTED { "ok" } else { "MISMATCH" },
            );
        }
    }

    if !all_enosys {
        bail!("K1 gate failed: not all commands returned ENOSYS against {dev}");
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::pool::{VdevCreateSpec, VdevKind};

    #[test]
    fn zzz_probe_get_props() {
        let props = oxidefs_user::pool_get_props("pb").unwrap();
        for (name, _val) in props.iter() {
            let sub = props.get_nvlist(name);
            let value = sub
                .and_then(|n| n.get_string("value").map(|s| s.to_string()))
                .or_else(|| sub.and_then(|n| n.get_u64("value").map(|v| v.to_string())))
                .or_else(|| sub.and_then(|n| n.get_bool("value").map(|b| (b).to_string())))
                .unwrap_or_else(|| "?NOTYPE".into());
            let source = sub
                .and_then(|n| n.get_string("source").map(|s| s.to_string()))
                .or_else(|| sub.and_then(|n| n.get_u64("source").map(|v| v.to_string())))
                .unwrap_or_else(|| "?NOSRC".into());
            eprintln!("{name} | value={value} | source={source}");
        }
    }

    #[test]
    fn vdev_single_valid() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Single,
            paths: vec!["/dev/sda".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn vdev_mirror_rejects_single_disk() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Mirror,
            paths: vec!["/dev/sda".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_err());
    }

    #[test]
    fn vdev_raidz_requires_parity() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into(), "/dev/sdc".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_err());
    }

    #[test]
    fn vdev_raidz_with_parity_valid() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into(), "/dev/sdc".into()],
            parity: 1,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn vdev_log_rejected_for_mirror() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Mirror,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into()],
            parity: 0,
            is_log: true,
            is_cache: false,
        };
        assert!(spec.validate().is_err());
    }

    // ── VDEV-6 (a): `--log`/`--cache` are hard rejections ──────────────

    /// Build a single-disk `CreateArgs` with the given log/cache flags.
    fn create_args<'a>(
        path: &'a String,
        props: &'a [String],
        log: bool,
        cache: bool,
    ) -> CreateArgs<'a> {
        CreateArgs {
            name: "tank",
            paths: std::slice::from_ref(path),
            size: "10M",
            mirror: false,
            raidz: false,
            parity: 0,
            log,
            cache,
            force: false,
            properties: props,
            json: false,
            mount: None,
        }
    }

    fn one_path_props() -> (String, Vec<String>) {
        (String::from("/dev/sda"), Vec::new())
    }

    #[test]
    fn create_rejects_log_flag() {
        let (path, props) = one_path_props();
        let result = cmd_create(create_args(&path, &props, true, false));
        assert!(result.is_err(), "create --log must be rejected");
        let msg = format!("{:?}", result.unwrap_err());
        assert!(msg.contains("--log"), "rejection must name --log: {msg}");
        assert!(
            msg.contains("not supported"),
            "rejection must say it is not supported: {msg}"
        );
    }

    #[test]
    fn create_rejects_cache_flag() {
        let (path, props) = one_path_props();
        let result = cmd_create(create_args(&path, &props, false, true));
        assert!(result.is_err(), "create --cache must be rejected");
        let msg = format!("{:?}", result.unwrap_err());
        assert!(
            msg.contains("--cache"),
            "rejection must name --cache: {msg}"
        );
    }

    #[test]
    fn pool_name_rules() {
        assert!(PoolConfig::validate_name("tank").is_ok());
        assert!(PoolConfig::validate_name("-tank").is_err());
        assert!(PoolConfig::validate_name("a/b").is_err());
        assert!(PoolConfig::validate_name("").is_err());
    }

    #[test]
    fn ioc_pool_cmd_numbers() {
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_CREATE).unwrap(),
            IocCmd::PoolCreate
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_DESTROY).unwrap(),
            IocCmd::PoolDestroy
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_IMPORT).unwrap(),
            IocCmd::PoolImport
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_EXPORT).unwrap(),
            IocCmd::PoolExport
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_STATS).unwrap(),
            IocCmd::PoolStats
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_SCRUB).unwrap(),
            IocCmd::PoolScrub
        );
    }

    #[test]
    fn status_stats_utilization() {
        let mut stats = PoolStats::default();
        stats.capacity = 100;
        stats.allocated = 25;
        stats.free = 75;
        let pct = stats.utilization_percent();
        assert_eq!(pct, 25);
    }

    #[test]
    fn command_descriptor_serializes() {
        let desc = CommandDescriptor {
            command: "PoolCreate".to_string(),
            cmd_num: ZFS_IOC_POOL_CREATE,
            payload: serde_json::json!({ "name": "tank" }),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("PoolCreate"));
        assert!(json.contains("tank"));
        let back: CommandDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back.command, "PoolCreate");
        assert_eq!(back.cmd_num, ZFS_IOC_POOL_CREATE);
    }

    // ── `zpool list` rendering ──────────────────────────────────────────────

    /// A `zpool list` row pinned to the live `tank` pool's exact values
    /// (`ZFS_IOC_POOL_GET_PROPS`), used to byte-compare the table.
    fn tank_row() -> ListRow {
        ListRow {
            name: "tank".to_string(),
            size: 2_013_265_920,
            allocated: 247_296,
            free: 2_013_018_624,
            checkpoint: 0,
            expandsize: 0,
            fragmentation: 7,
            capacity: 0,
            dedupratio: 100,
            health: VDEV_STATE_HEALTHY,
            altroot: Some("/zfs".to_string()),
        }
    }

    /// Byte-for-byte match of `render_list` against a live `zpool list tank`
    /// (nameW = 4, the single pool's name length).
    #[test]
    fn render_list_tank_matches_zpool() {
        let got = render_list(&[tank_row()]);
        let want = concat!(
            "NAME   SIZE  ALLOC   FREE  CKPOINT  EXPANDSZ   FRAG    CAP  DEDUP    HEALTH  ALTROOT\n",
            "tank  1.88G   242K  1.87G        -         -     7%     0%  1.00x    ONLINE  /zfs\n"
        );
        assert_eq!(got, want);
    }

    /// The `NAME` column widens to the longest pool name (`max(4, maxlen)`);
    /// the numeric columns stay fixed.
    #[test]
    fn render_list_name_width_follows_longest_name() {
        let mut long = tank_row();
        long.name = "p03abcdefghij".to_string(); // 13 chars
        let got = render_list(&[long.clone(), tank_row()]);
        let lines: Vec<&str> = got.lines().collect();
        assert_eq!(lines.len(), 3);

        let name_w = 13usize; // max(4, 13)
        for line in &lines[1..] {
            // Byte `name_w` is the start of the "  " separator for every row.
            let ch: Vec<char> = line.chars().collect();
            assert_eq!(ch[name_w], ' ');
        }
        // Long name fills the column exactly; the short one is left-padded.
        assert_eq!(&lines[1][..name_w], "p03abcdefghij");
        assert_eq!(&lines[2][..4], "tank");
        for c in lines[2].chars().skip(4).take(name_w - 4) {
            assert_eq!(c, ' ');
        }
        // The header's `NAME` is padded to the same width.
        assert_eq!(&lines[0][..4], "NAME");
        for c in lines[0].chars().skip(4).take(name_w - 4) {
            assert_eq!(c, ' ');
        }
    }

    /// Value formatting (C `zpool_get_prop`): `-` sentinels, percentages,
    /// the `dedupratio` ×100 → `x` form, and the vdev-state health names.
    #[test]
    fn list_value_formats() {
        assert_eq!(fmt_size(0), "0");
        assert_eq!(fmt_size(247_296), "242K");
        assert_eq!(fmt_ckpt(0), "-");
        assert_eq!(fmt_ckpt(247_296), "242K");
        assert_eq!(fmt_frag(u64::MAX), "-");
        assert_eq!(fmt_frag(7), "7%");
        assert_eq!(fmt_cap(0), "0%");
        assert_eq!(fmt_cap(42), "42%");
        assert_eq!(fmt_dedup(100), "1.00x");
        assert_eq!(fmt_dedup(150), "1.50x");
        assert_eq!(fmt_dedup(1_234), "12.34x");
        assert_eq!(fmt_health(7), "ONLINE");
        assert_eq!(fmt_health(6), "DEGRADED");
        assert_eq!(fmt_health(5), "FAULTED");
    }

    /// A pool with no `altroot` renders `-` in the (raw) last column, and a
    /// `fragmentation` of `u64::MAX` renders `-` in its fixed column.
    #[test]
    fn render_list_no_altroot_and_invalid_frag() {
        let row = ListRow {
            name: "x".to_string(),
            size: 2_013_265_920,
            allocated: 247_296,
            free: 2_013_018_624,
            checkpoint: 0,
            expandsize: 0,
            fragmentation: u64::MAX,
            capacity: 0,
            dedupratio: 100,
            health: VDEV_STATE_HEALTHY,
            altroot: None,
        };
        let got = render_list(&[row]);
        // Byte-exact: `FRAG` = `-` (invalid), `ALTROOT` = `-` (raw, last col).
        let want = concat!(
            "NAME   SIZE  ALLOC   FREE  CKPOINT  EXPANDSZ   FRAG    CAP  DEDUP    HEALTH  ALTROOT\n",
            "x     1.88G   242K  1.87G        -         -      -     0%  1.00x    ONLINE  -\n"
        );
        assert_eq!(got, want);
    }

    // ── `zpool scrub` flag validation (C `zpool_do_scrub`) ──────────────────

    /// Acceptable `opool scrub` flag combinations (C `zpool scrub`): no flags,
    /// and each of `-w` / `-s` / `-c` / `-p` / `-r` / `-o` / `-T` alone.
    #[test]
    fn scrub_flags_valid_combos() {
        assert!(validate_scrub_flags(false, false, false, false, false, false, false).is_ok());
        assert!(validate_scrub_flags(false, false, true, false, false, false, false).is_ok()); // -w
        assert!(validate_scrub_flags(false, false, false, true, false, false, false).is_ok()); // -s
        assert!(validate_scrub_flags(false, false, false, false, true, false, false).is_ok()); // -c
        assert!(validate_scrub_flags(false, false, false, false, false, true, false).is_ok()); // -p
        assert!(validate_scrub_flags(false, false, false, false, false, false, true).is_ok()); // -r
        assert!(validate_scrub_flags(true, false, false, false, false, false, false).is_ok()); // -o
        assert!(validate_scrub_flags(false, true, false, false, false, false, false).is_ok());
        // -T
    }

    /// The mutually-exclusive `opool scrub` combinations: `-o`+`-T`; any two of
    /// the control verbs (`-s`/`-c`/`-p`/`-r`); and `-w` with a control verb.
    #[test]
    fn scrub_flags_mutual_exclusions() {
        let e = validate_scrub_flags(true, true, false, false, false, false, false).unwrap_err();
        assert!(e.to_string().contains("-o (offline) and -T (resilver)"));

        let e = validate_scrub_flags(false, false, false, true, true, false, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-s, -c, -p, and -r are mutually exclusive"));

        let e = validate_scrub_flags(false, false, true, true, false, false, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-w cannot be used with -s, -c, -p, or -r"));

        let e = validate_scrub_flags(false, false, true, false, false, true, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-w cannot be used with -s, -c, -p, or -r"));
    }

    // ── `zpool add` vdev parsing ─────────────────────────────────────────────

    /// A bare device path is passed through unchanged.
    #[test]
    fn add_vdevs_passthrough_single() {
        assert_eq!(
            parse_add_vdevs(&["/dev/c".to_string()]),
            vec!["/dev/c".to_string()]
        );
    }

    /// A leading `mirror` grouping keyword is stripped; the devices remain.
    #[test]
    fn add_vdevs_strips_leading_mirror() {
        let got = parse_add_vdevs(&[
            "mirror".to_string(),
            "/dev/a".to_string(),
            "/dev/b".to_string(),
        ]);
        assert_eq!(got, vec!["/dev/a".to_string(), "/dev/b".to_string()]);
    }

    /// A leading `raidz` grouping keyword is stripped; all three devices remain.
    #[test]
    fn add_vdevs_strips_leading_raidz() {
        let got = parse_add_vdevs(&[
            "raidz".to_string(),
            "/dev/a".to_string(),
            "/dev/b".to_string(),
            "/dev/c".to_string(),
        ]);
        assert_eq!(
            got,
            vec![
                "/dev/a".to_string(),
                "/dev/b".to_string(),
                "/dev/c".to_string()
            ]
        );
    }

    /// A type keyword with no devices yields an empty device list (the caller
    /// reports `missing vdev specification`).
    #[test]
    fn add_vdevs_type_only_is_empty() {
        assert!(parse_add_vdevs(&["mirror".to_string()]).is_empty());
    }

    /// Only the *first* token may be a grouping keyword; a later `mirror` is a
    /// device name and is preserved.
    #[test]
    fn add_vdevs_only_first_index_stripped() {
        let got = parse_add_vdevs(&["mirror".to_string(), "mirror".to_string()]);
        assert_eq!(got, vec!["mirror".to_string()]);
    }

    // ── engine error text (C `zpool` stderr) ─────────────────────────────────

    /// Dedicated [`oxidefs_core::Error`] arms map to C-`zpool`-style messages
    /// (C `zpool_do_scrub` / `zpool_do_add` / `zpool_do_attach`).
    #[test]
    fn engine_err_text_maps_variants() {
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::PoolNotFound),
            "cannot open 'tank': no such pool"
        );
        assert_eq!(
            engine_err_text("tank", "add", &Error::AlreadyExists),
            "cannot add 'tank': device already exists in pool"
        );
        assert_eq!(
            engine_err_text("tank", "attach", &Error::VdevNotFound),
            "cannot attach 'tank': invalid target vdev"
        );
        assert_eq!(
            engine_err_text("tank", "add", &Error::NotSupported),
            "cannot add 'tank': unsupported vdev configuration"
        );
        assert_eq!(
            engine_err_text("tank", "attach", &Error::InvalidArgument),
            "cannot attach 'tank': invalid vdev"
        );
        assert_eq!(
            engine_err_text("tank", "cancel scrub", &Error::NotPermitted),
            "cannot cancel scrub 'tank': no scan in progress"
        );
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::PoolStateError),
            "cannot scrub 'tank': scrub or resilver in progress"
        );
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::NoSpaceLeft),
            "cannot scrub 'tank': insufficient capacity in pool"
        );
    }

    /// A variant without a dedicated arm (e.g. `Io`) falls through to the
    /// `Error::Display` text.
    #[test]
    fn engine_err_text_fallback_uses_display() {
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::Io),
            "cannot scrub 'tank': I/O error"
        );
    }
}
