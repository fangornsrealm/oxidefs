//! `opool` – OxideFS pool-management CLI.
//!
//! Commands (mirroring the MVP subset of `zpool`):
//!
//! - `opool create`    – create a pool (single / mirror / raidz vdevs)
//! - `opool destroy`   – destroy a pool
//! - `opool import`    – import a pool
//! - `opool export`    – export a pool (or list importable pools)
//! - `opool status`    – show pool status (human or JSON)
//! - `opool scrub`     – start a scrub / resilver
//!
//! Each command validates its inputs against the `oxidefs-core` data model
//! and emits a structured command descriptor (the `IocCmd` + a JSON payload)
//! that the Phase-3 FUSE / kernel backend can dispatch verbatim.

use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use oxidefs_core::pool::{PoolConfig, PoolCreateParams, PoolStats, VdevCreateSpec, VdevKind};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_ioctl::{
    IocCmd, ZFS_IOC_POOL_CREATE, ZFS_IOC_POOL_DESTROY, ZFS_IOC_POOL_EXPORT, ZFS_IOC_POOL_IMPORT,
    ZFS_IOC_POOL_SCRUB, ZFS_IOC_POOL_STATS,
};
use oxidefs_user::pool::{render_pool_status, VDEV_STATE_HEALTHY, VS_STATE};
use oxidefs_user::{pool_names, Nvlist, PoolStatus};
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

        /// Force import (e.g. across hostid mismatch).
        #[arg(short, long)]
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
    },

    /// Show pool status.
    Status {
        /// Pool name (default: all active pools).
        name: Option<String>,

        /// Verbose output.
        #[arg(short, long)]
        verbose: bool,
    },

    /// Start a scrub / resilver.
    Scrub {
        /// Pool name.
        name: String,

        /// Offline scrub.
        #[arg(short = 'o', long)]
        offline: bool,

        /// Resilver instead of scrub.
        #[arg(short = 'T', long)]
        resilver: bool,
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
        Command::Export { names, list, force } => {
            cmd_export(names, *list, *force, cli.json, cli.mount.as_deref())
        }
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
        } => cmd_scrub(name, *offline, *resilver, cli.json, cli.mount.as_deref()),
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
    // root.  Create the pool on a file-backed vdev (C `zpool create` —
    // silent on success).
    if engine_mode() {
        let size_bytes = parse_pool_size(size)?;
        let root = oxidefs_fuse::engine::default_root();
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
    // `OFS_ROOT` names the engine root.
    if engine_mode() {
        let root = oxidefs_fuse::engine::default_root();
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
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if list {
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
        let pools: Vec<String> = match name {
            Some(n) => {
                PoolConfig::validate_name(n)
                    .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
                vec![n.to_string()]
            }
            None => oxidefs_fuse::engine::registered_pools(&root),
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
            let status = match engine_pool_status(&root, pool) {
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

fn cmd_scrub(
    name: &str,
    offline: bool,
    resilver: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if offline && resilver {
        bail!("-o (offline) and -T (resilver) are mutually exclusive");
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolScrub.to_string(),
        cmd_num: ZFS_IOC_POOL_SCRUB,
        payload: serde_json::json!({ "name": name, "offline": offline, "resilver": resilver }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolScrub, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    let verb = if resilver {
        "resilver"
    } else if offline {
        "offline scrub"
    } else {
        "scrub"
    };
    println!("start {verb} of pool '{name}'");
    println!(
        "  command:  {} (0x{:06x})",
        IocCmd::PoolScrub,
        ZFS_IOC_POOL_SCRUB
    );
    Ok(())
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
}
