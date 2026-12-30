//! `opool create` (C `zpool create`): single / mirror / raidz vdevs.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use oxidefs_core::pool::{PoolConfig, PoolCreateParams, VdevCreateSpec, VdevKind};
use oxidefs_core::{Error, Txg};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_CREATE};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, kernel_unsupported,
    CommandDescriptor,
};

/// Arguments for the `opool create` command handler.
#[derive(Debug)]
pub(crate) struct CreateArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) paths: &'a [String],
    pub(crate) size: &'a str,
    pub(crate) mirror: bool,
    pub(crate) raidz: bool,
    pub(crate) draid: bool,
    pub(crate) parity: u8,
    pub(crate) draid_data: Option<u8>,
    pub(crate) draid_spares: u8,
    pub(crate) draid_groups: u8,
    pub(crate) log: Option<&'a str>,
    pub(crate) cache: Option<&'a str>,
    /// Registered hot spares (C `zpool create … spare <dev>`): devices kept
    /// in the pool's spare list (C `spa->spa_spares`), **not** members of
    /// the vdev tree. Persisted in the `DMU_POOL_SPARES` MOS object; shown
    /// as `AVAIL` in the `spares:` section of `zpool status` until
    /// activated (C `spa_spare_activate`).
    pub(crate) spare: &'a [String],
    /// A special vdev (C `zpool create <name> <vdev>… special <dev>`): a
    /// second, real allocating top dedicated to metadata / small-block
    /// allocations (`alloc_bias = special`). One device, single / mirror
    /// pool only (raidz + special is C-supported but not yet exposed by the
    /// engine).
    pub(crate) special: Option<String>,
    pub(crate) force: bool,
    pub(crate) properties: &'a [String],
    pub(crate) altroot: Option<&'a str>,
    pub(crate) mntopts: Option<&'a str>,
    pub(crate) json: bool,
    pub(crate) mount: Option<&'a str>,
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

pub(crate) fn cmd_create(args: CreateArgs<'_>) -> Result<()> {
    let CreateArgs {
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
        json,
        mount,
    } = args;
    if mirror && raidz {
        bail!("--mirror and --raidz are mutually exclusive");
    }
    if mirror && draid {
        bail!("--mirror and --draid are mutually exclusive");
    }
    if raidz && draid {
        bail!("--raidz and --draid are mutually exclusive");
    }
    // C `zpool create … special <dev>`: the special top is a single
    // disk/file leaf (C `make_special_vdev`), added to a single / mirror
    // pool. The MVP engine surface does not yet thread a special top onto a
    // raidz / draid pool (C supports `zpool create raidz … special …`), so
    // refuse the combination up front with a clean "not supported" rather
    // than a half-opened device set.
    if let Some(sp) = &special {
        if sp.is_empty() {
            bail!("invalid vdev specification: the special vdev path is empty");
        }
        if raidz || draid {
            bail!("invalid vdev specification: a special vdev cannot be combined with raidz / draid (not yet supported)");
        }
    }
    // C `zpool create draid` derives the data-column count from the device
    // count (children − nparity − nspares) when not given explicitly.
    if draid {
        if !(1..=3).contains(&parity) {
            bail!("invalid vdev specification: draid parity must be 1, 2, or 3");
        }
        if let Some(nd) = draid_data {
            if nd == 0 {
                bail!("invalid vdev specification: draid data must be at least 1");
            }
        }
        if draid_groups < 1 {
            bail!("invalid vdev specification: draid groups must be at least 1");
        }
    }

    // C `zpool create … log <dev>`: the log (SLOG) top is a single disk/file
    // leaf (C `make_log_vdev`), added to a single / mirror pool. The MVP
    // engine surface does not yet thread a log top onto a raidz / draid pool
    // (C supports `zpool create raidz … log …`), so refuse the combination
    // up front with a clean "not supported".
    if let Some(lg) = &log {
        if lg.is_empty() {
            bail!("invalid vdev specification: the log vdev path is empty");
        }
        if raidz || draid {
            bail!("invalid vdev specification: a log vdev cannot be combined with raidz / draid (not yet supported)");
        }
    }
    // C `zpool create` has **no** `cache` option — L2ARC is added after the
    // pool exists, via `zpool add <name> cache <dev>` (C `zpool_add`,
    // zpool_main.c:1413 + `make_l2cache_vdev`, zpool_vdev.c:1558). `opool
    // create --cache` is a surface mismatch: refuse it rather than accepting
    // a flag C's create would not recognize.
    if cache.is_some() {
        bail!(
            "invalid option: --cache is not a valid create option (L2ARC is added after pool creation, via `opool add NAME cache <dev>`)");
    }

    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    // M3 kernel driver (18_PLAN §4.1): route through `/dev/oxidefs`.
    // The kernel backend opens one or more vdev files (legs) truncated to
    // `size`, so the pre-created leg size is stat'd from the filesystem (C
    // reads the vdev size from the file itself, `fstat`).
    if driver_is_kernel() {
        let mut src = oxidefs_user::Nvlist::new();
        // The vdev kind: single / mirror / raidz / draid.
        let kind = if draid {
            "draid"
        } else if raidz {
            "raidz"
        } else if mirror || paths.len() > 1 {
            "mirror"
        } else {
            "single"
        };
        src.set_string("kind", kind);
        // Leg count + per-leg paths (`path0`, `path1`, …).
        src.set_u64("legcount", paths.len() as u64);
        for (i, p) in paths.iter().enumerate() {
            src.set_string(&format!("path{i}"), p);
        }
        // The leg size (applied to each leg): stat the first leg's file,
        // else default (128 MiB — the kernel backend's own default).
        if let Some(path) = paths.first() {
            if let Some(len) = std::fs::metadata(path).ok().map(|m| m.len()) {
                src.set_u64("size", len);
            }
        }
        // RAID-Z parity.
        if raidz {
            src.set_u64("parity", parity as u64);
        }
        // DRAID geometry.
        if draid {
            let ndata = draid_data.unwrap_or(0);
            src.set_u64("draid_ndata", ndata as u64);
            src.set_u64("draid_nparity", parity as u64);
            src.set_u64("draid_nspares", draid_spares as u64);
            src.set_u64("draid_ngroups", draid_groups as u64);
        }
        // G-7 (add-on vdev surface): thread the special / log tops through to
        // the kernel backend (it dispatches to the engine's `Spa::create_special`
        // / `create_log` / `create_special_log`). `cache` is a post-create
        // `opool add` (refused above); `spare` has no create surface yet.
        if let Some(sp) = special {
            src.set_string("special", sp.as_str());
        }
        if let Some(lg) = log {
            src.set_string("log", lg);
        }
        src.set_bool("force", force);
        return dispatch_via_kernel(IocCmd::PoolCreate, name, Some(&src), json);
    }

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
            "altroot": altroot,
            "mntopts": mntopts,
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
        let root = oxidefs_server::engine::default_root();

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
            // C `zpool create draid`: validate the data-column count and
            // leg count before opening any device file (C "invalid vdev
            // specification"). The data count defaults to
            // `children − nparity − nspares` when not given explicitly.
            let draid_ndata = if draid {
                let ndata = draid_data.unwrap_or_else(|| {
                    let c = paths.len() as u64;
                    let n = parity as u64 + draid_spares as u64;
                    let d = c.saturating_sub(n);
                    d.min(u8::MAX as u64) as u8
                });
                if ndata < 1 {
                    bail!("invalid vdev specification: draid requires at least 1 data device");
                }
                if paths.len() < (ndata as usize) + parity as usize + draid_spares as usize {
                    bail!("invalid vdev specification: draid requires at least {} devices ({} data + {} parity + {} spares)",
                        (ndata as usize) + parity as usize + draid_spares as usize,
                        ndata, parity, draid_spares);
                }
                ndata
            } else {
                0
            };
            // C `zpool create -R <rel>` (zpool_main.c `zpool_create`): the
            // altroot must be an absolute path — checked after the vdev-spec
            // validation and before pool creation (live-C message, rc 1).
            if let Some(a) = altroot {
                if !a.starts_with('/') {
                    eprintln!("invalid alternate root '{a}': must be an absolute path");
                    std::process::exit(1);
                }
            }
            let pool = if let Some(lg) = log {
                // C `zpool create <name> <vdev>… log <dev>` (optionally with
                // a special top: C `zpool create … special … log …` — special
                // is root child 1, log root child 2): the data legs + a log
                // (SLOG) top.
                oxidefs_server::spa_engine::SpaPool::create_log(
                    &root,
                    name,
                    &devices,
                    special.as_deref().map(Path::new),
                    Path::new(lg),
                    altroot,
                )
            } else if let Some(sp) = special {
                // C `zpool create <name> <vdev>… special <dev>`: the data
                // legs + a special top (C `spa_create` builds the special as
                // a new root child, `alloc_bias = special`).
                oxidefs_server::spa_engine::SpaPool::create_special(
                    &root, name, &devices, Path::new(&sp), altroot,
                )
            } else if raidz {
                oxidefs_server::spa_engine::SpaPool::create_raidz_altroot(
                    &root, name, &devices, parity, altroot,
                )
            } else if draid {
                oxidefs_server::spa_engine::SpaPool::create_draid_altroot(
                    &root, name, &devices,
                    draid_ndata, parity, draid_spares, draid_groups,
                    altroot,
                )
            } else {
                oxidefs_server::spa_engine::SpaPool::create_altroot(&root, name, &devices, altroot)
            };
            match pool {
                Ok(mut pool) => {
                    // C `zpool create … spare <dev>`: register each spare
                    // after the pool is created (C `spa_spare_add` runs after
                    // the pool's data legs are written).
                    for spare_path in spare {
                        pool.register_spare(Path::new(spare_path))
                            .map_err(|e| anyhow::anyhow!("cannot create '{name}': {e}"))?;
                    }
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
                        Error::InvalidArgument if raidz || draid => {
                            format!("cannot create '{name}': invalid vdev specification")
                        }
                        other => {
                            format!("cannot create '{name}': {other}")
                        }
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
            }
        }

        // Phase-2 file-backed vdev (only `--size`).
        let size_bytes = parse_pool_size(size)?;
        // C `zpool create -R <rel>`: the altroot must be an absolute path
        // (after the size parse, before pool creation; live-C message, rc 1).
        if let Some(a) = altroot {
            if !a.starts_with('/') {
                eprintln!("invalid alternate root '{a}': must be an absolute path");
                std::process::exit(1);
            }
        }
        match oxidefs_server::engine::Pool::create_altroot(
            &root,
            name,
            size_bytes,
            Txg::MINIMUM,
            altroot,
        ) {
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
                    other => oxidefs_server::engine::error_message("create", name, other),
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
        is_log: log.is_some(),
        is_cache: cache.is_some(),
    };
    spec.validate()
        .map_err(|e| anyhow::anyhow!("invalid vdev specification: {e}"))?;

    // C `zpool create -R <rel>`: the altroot must be an absolute path
    // (after the vdev-spec validation, before pool creation; live-C
    // message, rc 1).
    if let Some(a) = altroot {
        if !a.starts_with('/') {
            eprintln!("invalid alternate root '{a}': must be an absolute path");
            std::process::exit(1);
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Build a single-disk `CreateArgs` with the given log/cache/special
    /// aux-dev flags (the 15.30+ surface: log/cache are device paths, and
    /// draid/spare/special are first-class create options).
    fn create_args<'a>(
        path: &'a String,
        props: &'a [String],
        log: Option<&'a str>,
        cache: Option<&'a str>,
    ) -> CreateArgs<'a> {
        CreateArgs {
            name: "tank",
            paths: std::slice::from_ref(path),
            size: "10M",
            mirror: false,
            raidz: false,
            draid: false,
            parity: 0,
            draid_data: None,
            draid_spares: 0,
            draid_groups: 1,
            log,
            cache,
            special: None,
            spare: &[],
            force: false,
            properties: props,
            altroot: None,
            mntopts: None,
            json: false,
            mount: None,
        }
    }

    fn one_path_props() -> (String, Vec<String>) {
        (String::from("/dev/sda"), Vec::new())
    }

    #[test]
    fn create_rejects_log_on_raidz() {
        // 15.38: `create --log <dev>` is a REAL aux top on single/mirror
        // pools (SpaPool::create_log) — but C's log top is refused on raidz
        // by the engine surface (create.rs: "a log vdev cannot be combined
        // with raidz / draid (not yet supported)").
        let (path, props) = one_path_props();
        let mut args = create_args(&path, &props, Some("/dev/logdev"), None);
        args.raidz = true;
        args.parity = 1;
        let result = cmd_create(args);
        assert!(result.is_err(), "create --log on raidz must be rejected");
        let msg = format!("{:?}", result.unwrap_err());
        assert!(
            msg.contains("log vdev cannot be combined with raidz"),
            "rejection must name the log+raidz combination: {msg}"
        );
    }

    #[test]
    fn create_rejects_cache_flag() {
        // C `zpool create` has no cache option — L2ARC is added after pool
        // creation (`zpool add <name> cache <dev>` → `opool add NAME cache
        // <dev>`). `opool create --cache` is a surface mismatch and must be
        // refused (VDEV-6 CLI parity, 2026-10-06).
        let (path, props) = one_path_props();
        let result = cmd_create(create_args(&path, &props, None, Some("/dev/cachedev")));
        assert!(result.is_err(), "create --cache must be rejected");
        let msg = format!("{:?}", result.unwrap_err());
        assert!(
            msg.contains("--cache is not a valid create option"),
            "rejection must name --cache: {msg}"
        );
        assert!(
            msg.contains("opool add NAME cache"),
            "rejection must point at the add-cache path: {msg}"
        );
    }

    #[test]
    fn pool_name_rules() {
        assert!(PoolConfig::validate_name("tank").is_ok());
        assert!(PoolConfig::validate_name("-tank").is_err());
        assert!(PoolConfig::validate_name("a/b").is_err());
        assert!(PoolConfig::validate_name("").is_err());
    }
}
