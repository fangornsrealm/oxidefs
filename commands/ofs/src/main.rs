//! `ofs` – OxideFS dataset / filesystem management CLI.
//!
//! Commands (mirroring the MVP subset of `zfs`):
//!
//! - `ofs create`    – create a filesystem (or a zvol with `--volume --size`)
//! - `ofs list`      – list datasets (human table or JSON)
//! - `ofs destroy`   – destroy a dataset
//! - `ofs snapshot`  – create one or more snapshots
//! - `ofs clone`     – clone a snapshot into a new writable dataset
//! - `ofs send`      – build a send-stream descriptor (full / incremental)
//! - `ofs receive`   – build a receive-stream descriptor
//!
//! Each command validates its inputs against the `oxidefs-core` dataset
//! model and emits a structured `CommandDescriptor` (the `IocCmd` name, its
//! numeric `ZFS_IOC_*` code, and a JSON payload) that the Phase-3 FUSE /
//! kernel backend can dispatch verbatim.  This mirrors the design of the
//! `opool` pool-management CLI.

use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use oxidefs_core::dataset::{CloneInfo, DatasetType, ReceiveParams, SendParams, SnapshotInfo};
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::DatasetId;
use oxidefs_ioctl::{
    IocCmd, ZFS_IOC_CLONE, ZFS_IOC_CREATE, ZFS_IOC_DESTROY, ZFS_IOC_SEND, ZFS_IOC_SNAPSHOT,
};
use serde::{Deserialize, Serialize};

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

        /// Force destruction even if children exist (implies recursive).
        #[arg(short, long)]
        force: bool,
    },

    /// Create one or more snapshots.
    Snapshot {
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
            force,
        } => cmd_destroy(name, *recursive, *force, cli.json, cli.mount.as_deref()),
        Command::Snapshot { names, name } => {
            cmd_snapshot(names, name.as_deref(), cli.json, cli.mount.as_deref())
        }
        Command::Clone { snapshot, clone } => {
            cmd_clone(snapshot, clone, cli.json, cli.mount.as_deref())
        }
        Command::Send {
            dataset,
            from,
            raw,
            replicate,
        } => cmd_send(
            dataset,
            from.as_deref(),
            *raw,
            *replicate,
            cli.json,
            cli.mount.as_deref(),
        ),
        Command::Receive {
            target,
            force,
            overwrite,
        } => cmd_receive(
            target.as_deref(),
            *force,
            *overwrite,
            cli.json,
            cli.mount.as_deref(),
        ),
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
                    zfs_nicenum(used),
                    zfs_nicenum(ref_),
                    zfs_nicenum(avail),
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

fn cmd_destroy(
    name: &str,
    recursive: bool,
    force: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(name)?;

    let payload = serde_json::json!({
        "name": name,
        "recursive": recursive,
        "force": force || recursive,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Destroy.to_string(),
        cmd_num: ZFS_IOC_DESTROY,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Destroy, &desc, json);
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

fn cmd_snapshot(
    names: &[String],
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
    // The source must be a valid snapshot name: `pool/...@tag`.
    SnapshotInfo::parse_name(snapshot)
        .map_err(|e| anyhow::anyhow!("invalid snapshot '{snapshot}': {e}"))?;
    validate_dataset_name(clone)?;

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

fn cmd_send(
    dataset: &str,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(dataset)?;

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
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(t) = target {
        validate_dataset_name(t)?;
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
        cmd_num: ZFS_IOC_SEND,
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
        println!("  command:   {} (0x{:06x})", IocCmd::Receive, ZFS_IOC_SEND);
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
}
