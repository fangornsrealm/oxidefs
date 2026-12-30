//! `opool add` / `opool attach` / `opool replace` / `opool detach` /
//! `opool split` / `opool remove` (C `zpool add` / `zpool attach` /
//! `zpool replace` / `zpool detach` / `zpool split` / `zpool remove`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::IocCmd;

use crate::common::{
    dispatch_via_kernel, driver_is_kernel, engine_err_text, engine_mode, kernel_unsupported,
};

/// `opool add` (C `zpool add`): add the specified vdev(s) to an existing pool
/// via `SpaPool::add` in engine mode.
pub(crate) fn cmd_add(name: &str, vdevs: &[String]) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    // M3 kernel driver: the kernel adds a top-level vdev top (single /
    // mirror / raidz / draid) over the given legs. Each leg's file must
    // already exist (C never creates a vdev on add — `opool create` is the
    // only verb that makes one); the kernel opens each leg read-only and
    // sizes it from the file (C `fstat`). The engine's
    // `Spa::vdev_add` / `vdev_add_raidz` / `vdev_add_draid` enforce the C
    // `zpool add` gates (in-use / duplicate legs, parity/geometry).
    //
    // 15.18 §2.1-C (the 7th seam, 2026-12-30): this routes through the same
    // `oxidefs_engine_dispatch_async` kworker (15.12) that `opool create`
    // does, and the engine's `vdev_add_impl` / `vdev_attach` route their
    // deep sync through `Spa::sync` → `run_sync_raw` (the sync worker) —
    // so the create-path stack-overflow fix applies here too. No new
    // dispatch is needed for add to be as safe as create.
    if driver_is_kernel() {
        let (layout, devices) = parse_add_vdevs(vdevs)?;
        if devices.is_empty() {
            bail!("missing vdev specification");
        }
        // The engine's `Spa::vdev_add` builds a single top for one leg and a
        // mirror top for ≥2 (the same rule `Spa::create` uses), so the
        // `SingleOrMirror` layout maps to "single" (the handler dispatches
        // on leg count, like the create path's `Spa::create`).
        let kind = match layout {
            AddLayout::SingleOrMirror => "single",
            AddLayout::Raidz(_) => "raidz",
            AddLayout::Draid { .. } => "draid",
        };
        let mut src = oxidefs_user::Nvlist::new();
        src.set_string("kind", kind);
        src.set_u64("legcount", devices.len() as u64);
        for (i, p) in devices.iter().enumerate() {
            src.set_string(&format!("path{i}"), p);
        }
        if let AddLayout::Raidz(nparity) = layout {
            src.set_u64("parity", nparity as u64);
        }
        if let AddLayout::Draid {
            ndata,
            nparity,
            nspares,
            ngroups,
        } = layout
        {
            src.set_u64("draid_ndata", ndata as u64);
            src.set_u64("draid_nparity", nparity as u64);
            src.set_u64("draid_nspares", nspares as u64);
            src.set_u64("draid_ngroups", ngroups as u64);
        }
        return dispatch_via_kernel(IocCmd::VdevAdd, name, Some(&src), false);
    }
    if !engine_mode() {
        bail!("opool add requires the engine mode (set OFS_ROOT)");
    }
    let (layout, devices) = parse_add_vdevs(vdevs)?;
    if devices.is_empty() {
        bail!("missing vdev specification");
    }
    // C `zpool add pool raidz[N]…`: a RAID-Z top needs at least `nparity + 1`
    // legs; a DRAID top needs at least `ndata + nparity + nspares` (with
    // `ndata ≥ 1`) — validate before opening any device (C "invalid vdev
    // specification"), matching `opool create`.
    match layout {
        AddLayout::Raidz(nparity) => {
            if devices.len() < nparity as usize + 1 {
                bail!(
                    "invalid vdev specification: raidz requires at least {} devices ({} parity + 1 data)",
                    nparity + 1,
                    nparity
                );
            }
        }
        AddLayout::Draid {
            ndata,
            nparity,
            nspares,
            ..
        } => {
            if ndata < 1 {
                bail!("invalid vdev specification: draid requires at least 1 data device");
            }
            if devices.len() < (ndata + nparity + nspares) as usize {
                bail!(
                    "invalid vdev specification: draid requires at least {} devices ({} data + {} parity + {} spares)",
                    (ndata + nparity + nspares) as usize,
                    ndata,
                    nparity,
                    nspares
                );
            }
        }
        AddLayout::SingleOrMirror => {}
    }
    // C `zpool add <pool> cache <dev>` (zpool_vdev.c:1313, `make_leaf_vdev`):
    // the `cache` keyword names a single-leaf L2ARC vdev, added to the
    // pool's `spa_l2cache` list (not the vdev tree) — a different path from
    // `SpaPool::add` (which builds a new top in the vdev table). The cache
    // device is **not** a data leg, so it gets its own engine verb.
    if vdevs.first().is_some_and(|v| v == "cache") {
        if devices.len() != 1 {
            bail!("invalid vdev specification: 'cache' requires exactly one device");
        }
        let root = oxidefs_server::engine::default_root();
        let path = PathBuf::from(&devices[0]);
        let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
        pool.add_l2cache(&path)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
        // `SpaPool::add_l2cache` records the cache device in the registry
        // (the bridge's bookkeeping), so a *subsequent* `opool status`
        // re-opens it and renders the `cache:` section.
        return Ok(());
    }
    let root = oxidefs_server::engine::default_root();
    let paths: Vec<PathBuf> = devices.iter().map(PathBuf::from).collect();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    match layout {
        AddLayout::Draid {
            ndata,
            nparity,
            nspares,
            ngroups,
        } => pool.add_draid(&paths, ndata, nparity, nspares, ngroups),
        AddLayout::Raidz(nparity) => pool.add(&paths, nparity),
        AddLayout::SingleOrMirror => pool.add(&paths, 0),
    }
    .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    // `SpaPool::add` / `add_draid` record the new device(s) in the registry
    // itself (the bridge's bookkeeping), so a *subsequent* `opool status`
    // re-opens them.
    Ok(())
}

/// `opool attach` (C `zpool attach`): attach `new_device` to `target` via
/// `SpaPool::attach` in engine mode.
pub(crate) fn cmd_attach(name: &str, target: &str, new_device: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    // M3 kernel driver: `path` = the target leg, `replace` = the new leg's
    // path; the kernel resilters synchronously (so a following `wait` is a
    // no-op SKIP).
    if driver_is_kernel() {
        let mut src = oxidefs_user::Nvlist::new();
        src.set_string("path", target);
        src.set_string("replace", new_device);
        return dispatch_via_kernel(IocCmd::VdevAttach, name, Some(&src), false);
    }
    if !engine_mode() {
        bail!("opool attach requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    pool.attach(Path::new(target), Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    // `SpaPool::attach` records the new leg in the registry itself (the
    // bridge's bookkeeping), so a *subsequent* `opool status` re-opens it.
    Ok(())
}

/// `opool replace` (C `zpool replace`): replace `old_device` with
/// `new_device` via `SpaPool::replace` in engine mode — the pool's single
/// disk is swapped, or a mirror leg is replaced; the new leg is resilvered
/// from the old one, which is then unlabelled and freed.
pub(crate) fn cmd_replace(name: &str, old_device: &str, new_device: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool replace requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "replace", &e)))?;
    pool.replace(Path::new(old_device), Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "replace", &e)))?;
    // `SpaPool::replace` records the swap in the registry itself (new leg
    // added, freed old leg dropped — the bridge's bookkeeping), so a
    // *subsequent* `opool status` re-imports the pool with exactly the
    // surviving devices.
    Ok(())
}

/// `opool detach` (C `zpool detach`): detach `leg` from the pool's mirror
/// top via `SpaPool::detach` in engine mode — a two-leg mirror collapses
/// back to a single disk, and the freed leg's labels are cleared.
pub(crate) fn cmd_detach(name: &str, leg: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool detach requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "detach", &e)))?;
    pool.detach(Path::new(leg))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "detach", &e)))?;
    // `SpaPool::detach` drops the freed leg from the registry itself (the
    // bridge's bookkeeping), so a *subsequent* `opool status` re-imports the
    // pool without it.
    Ok(())
}

/// `opool split` (C `zpool split`): split a pool's two-leg mirror into two
/// independent single-disk pools — the pool keeps its first leg and its
/// identity (name, guid); the second leg becomes a fresh pool `new_pool`
/// over the same data.
pub(crate) fn cmd_split(name: &str, new_pool: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    PoolConfig::validate_name(new_pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{new_pool}': {e}"))?;
    if !engine_mode() {
        bail!("opool split requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    // The new pool name must be fresh (C `zpool split` EEXIST) — checked
    // before any engine mutation.
    if oxidefs_server::spa_engine::spa_pool_exists(&root, new_pool) {
        bail!("opool split: pool '{new_pool}' already exists");
    }
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "split", &e)))?;
    // `SpaPool::split` moves the leg into the fresh pool's registry entry
    // itself (the bridge's bookkeeping, with C's EEXIST gate); the pre-check
    // above keeps that gate before any mutation, so a name clash never leaves
    // a half-split pool.
    pool.split(new_pool)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "split", &e)))?;
    Ok(())
}

/// `opool remove` (C `zpool remove`): remove a top-level vdev (and its
/// legs) from the pool via `SpaPool::remove` in engine mode — the freed
/// leaves' labels are cleared (the devices are freed).
pub(crate) fn cmd_remove(name: &str, vdev: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    // M3 kernel driver: the kernel removes the named top and clears the
    // freed leaves' labels.
    if driver_is_kernel() {
        let mut src = oxidefs_user::Nvlist::new();
        src.set_string("path", vdev);
        return dispatch_via_kernel(IocCmd::VdevRemove, name, Some(&src), false);
    }
    if !engine_mode() {
        bail!("opool remove requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "remove", &e)))?;
    // `SpaPool::remove` drops the freed leaves from the registry itself (the
    // bridge's bookkeeping), so a *subsequent* `opool status` re-imports the
    // pool without them.
    pool.remove(Path::new(vdev))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "remove", &e)))?;
    Ok(())
}

/// Extract the device paths from an `opool add` vdev specification and resolve
/// a leading vdev-type keyword into the top layout.
///
/// The top layout a leading `opool add` keyword selects (C `zpool add`'s
/// grouping keywords):
///
/// - [`AddLayout::SingleOrMirror`] — no grouping keyword (one device → a
///   single-disk top; two or more → one mirror top) or a `mirror` keyword
///   (the MVP's keyword-less grouping surface).
/// - [`AddLayout::Raidz`] — a RAID-Z top with `nparity` parity columns
///   (`raidz` / `raidz1..3`).
/// - [`AddLayout::Draid`] — a DRAID top with the given
///   `(ndata, nparity, nspares, ngroups)` geometry (`draid1..3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddLayout {
    SingleOrMirror,
    Raidz(u8),
    Draid {
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
    },
}

/// The default DRAID geometry for an `opool add draidN` keyword (C
/// `zpool add pool draidN …`): `nspares = 0`, `ngroups = 1`, and the data
/// column count derived from the device count (`children − nparity`, the
/// same `opool create`'s `draid` derivation). The `nparity` is `1..=3`
/// (C `VDEV_DRAID_MAXPARITY`).
fn draid_geom(nparity: u8, children: usize) -> AddLayout {
    let ndata = children.saturating_sub(nparity as usize).min(u8::MAX as usize) as u8;
    AddLayout::Draid {
        ndata,
        nparity,
        nspares: 0,
        ngroups: 1,
    }
}

/// Returns `(layout, devices)`:
///
/// - [`AddLayout::SingleOrMirror`] — the single/mirror surface (one device
///   → a single-disk top; two or more → one mirror top, the MVP's
///   keyword-less grouping).
/// - [`AddLayout::Raidz`] — a RAID-Z top with that many parity columns (C
///   `zpool add pool raidz` / `raidz2` / `raidz3`).
/// - [`AddLayout::Draid`] — a DRAID top (C `zpool add pool draid1..3`).
///
/// The grouping keywords `mirror` / `log` / `cache` carry no grouping intent in
/// the engine (`log`/`cache` tops are unmodelled) and are a documented no-op —
/// the devices pass through ungrouped. `raidze` and `raidz4` (parity ≥ 4)
/// exceed the engine's `VDEV_RAIDZ_MAXPARITY` (3) and are rejected, matching
/// `opool create`. `draid` (bare) and `draidN` (parity ≥ 4) are rejected the
/// same way (`VDEV_DRAID_MAXPARITY` = 3).
fn parse_add_vdevs(specs: &[String]) -> Result<(AddLayout, Vec<String>)> {
    const RAIDZ: &[(&str, u8)] = &[("raidz", 1), ("raidz1", 1), ("raidz2", 2), ("raidz3", 3)];
    const DRAID: &[(&str, u8)] = &[("draid1", 1), ("draid2", 2), ("draid3", 3)];
    const NO_GROUP: &[&str] = &["mirror", "log", "cache"];
    const REJECTED: &[&str] = &["raidze", "raidz4", "draid", "draid4"];

    let mut devices = Vec::new();
    let mut layout = AddLayout::SingleOrMirror;
    for (i, s) in specs.iter().enumerate() {
        if i == 0 {
            if let Some((_, p)) = RAIDZ.iter().find(|(k, _)| *k == s.as_str()) {
                layout = AddLayout::Raidz(*p);
                continue;
            }
            if let Some((_, p)) = DRAID.iter().find(|(k, _)| *k == s.as_str()) {
                // The draid geometry is derived from the *device* count
                // (`ndata = children − nparity`), so it is finalized below
                // (the device count is only known after the loop).
                layout = AddLayout::Draid {
                    ndata: 0,
                    nparity: *p,
                    nspares: 0,
                    ngroups: 1,
                };
                continue;
            }
            if NO_GROUP.contains(&s.as_str()) {
                continue;
            }
            if REJECTED.contains(&s.as_str()) {
                bail!(
                    "invalid vdev specification: '{s}' is not supported (raidz parity 4+ / raidze exceed the engine's max parity 3; draid4 and a bare draid exceed the engine's max draid parity 3)"
                );
            }
        }
        devices.push(s.clone());
    }
    // Finalize a draid geometry's data count (children − nparity), the same
    // `opool create` derives it (`ndata = children − nparity`).
    if let AddLayout::Draid { nparity, .. } = layout {
        layout = draid_geom(nparity, devices.len());
    }
    Ok((layout, devices))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare device path yields the single/mirror surface and passes
    /// through unchanged.
    #[test]
    fn add_vdevs_passthrough_single() {
        assert_eq!(
            parse_add_vdevs(&["/dev/c".to_string()]).unwrap(),
            (AddLayout::SingleOrMirror, vec!["/dev/c".to_string()])
        );
    }

    /// A leading `mirror` grouping keyword keeps the single/mirror surface;
    /// the devices remain.
    #[test]
    fn add_vdevs_strips_leading_mirror() {
        assert_eq!(
            parse_add_vdevs(&[
                "mirror".to_string(),
                "/dev/a".to_string(),
                "/dev/b".to_string(),
            ])
            .unwrap(),
            (
                AddLayout::SingleOrMirror,
                vec!["/dev/a".to_string(), "/dev/b".to_string()]
            )
        );
    }

    /// A leading `raidz` grouping keyword selects a 1-parity RAID-Z top;
    /// all three devices remain.
    #[test]
    fn add_vdevs_leading_raidz_is_parity_1() {
        assert_eq!(
            parse_add_vdevs(&[
                "raidz".to_string(),
                "/dev/a".to_string(),
                "/dev/b".to_string(),
                "/dev/c".to_string(),
            ])
            .unwrap(),
            (
                AddLayout::Raidz(1),
                vec![
                    "/dev/a".to_string(),
                    "/dev/b".to_string(),
                    "/dev/c".to_string()
                ]
            )
        );
    }

    /// `raidz1` / `raidz2` / `raidz3` select parity 1 / 2 / 3.
    #[test]
    fn add_vdevs_raidzN_selects_parity() {
        for (kw, want) in [("raidz1", 1u8), ("raidz2", 2), ("raidz3", 3)] {
            assert_eq!(
                parse_add_vdevs(&[kw.to_string(), "/dev/a".to_string()]).unwrap(),
                (AddLayout::Raidz(want), vec!["/dev/a".to_string()])
            );
        }
    }

    /// `draid1` / `draid2` / `draid3` select a DRAID top with that parity
    /// (`nspares = 0`, `ngroups = 1`, `ndata = children − nparity`).
    #[test]
    fn add_vdevs_draidN_selects_geometry() {
        // Five legs, parity 1: ndata = 4 (the create test's `ndata=4,
        // nparity=1, nspares=0, ngroups=1` valid shape).
        let mut spec = vec!["draid1".to_string()];
        spec.extend((0..5).map(|i| format!("/dev/{i}")));
        let legs: Vec<String> = (0..5).map(|i| format!("/dev/{i}")).collect();
        assert_eq!(
            parse_add_vdevs(&spec).unwrap(),
            (
                AddLayout::Draid {
                    ndata: 4,
                    nparity: 1,
                    nspares: 0,
                    ngroups: 1,
                },
                legs
            )
        );
        // Four legs, parity 2: ndata = 2.
        let mut spec = vec!["draid2".to_string()];
        spec.extend((0..4).map(|i| format!("/dev/{i}")));
        let legs: Vec<String> = (0..4).map(|i| format!("/dev/{i}")).collect();
        assert_eq!(
            parse_add_vdevs(&spec).unwrap(),
            (
                AddLayout::Draid {
                    ndata: 2,
                    nparity: 2,
                    nspares: 0,
                    ngroups: 1,
                },
                legs
            )
        );
    }

    /// `raidze` and `raidz4` exceed the engine's max parity (3) and are
    /// rejected (matching `opool create`); a bare `draid` and `draid4` exceed
    /// the engine's max draid parity (3) the same way.
    #[test]
    fn add_vdevs_rejects_raidze_raidz4_draid_draid4() {
        for kw in ["raidze", "raidz4", "draid", "draid4"] {
            assert!(
                parse_add_vdevs(&[kw.to_string(), "/dev/a".to_string()]).is_err(),
                "{kw} is rejected"
            );
        }
    }

    /// A grouping keyword with no devices yields an empty device list (the
    /// caller reports `missing vdev specification`).
    #[test]
    fn add_vdevs_type_only_is_empty() {
        assert!(parse_add_vdevs(&["mirror".to_string()])
            .unwrap()
            .1
            .is_empty());
    }

    /// Only the *first* token may be a grouping keyword; a later `mirror` is a
    /// device name and is preserved.
    #[test]
    fn add_vdevs_only_first_index_stripped() {
        assert_eq!(
            parse_add_vdevs(&["mirror".to_string(), "mirror".to_string()]).unwrap(),
            (AddLayout::SingleOrMirror, vec!["mirror".to_string()])
        );
    }
}
