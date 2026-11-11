//! `opool add` / `opool attach` / `opool replace` / `opool detach` /
//! `opool split` / `opool remove` (C `zpool add` / `zpool attach` /
//! `zpool replace` / `zpool detach` / `zpool split` / `zpool remove`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;

use crate::common::{engine_err_text, engine_mode};

/// `opool add` (C `zpool add`): add the specified vdev(s) to an existing pool
/// via `SpaPool::add` in engine mode.
pub(crate) fn cmd_add(name: &str, vdevs: &[String]) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool add requires the engine mode (set OFS_ROOT)");
    }
    let (nparity, devices) = parse_add_vdevs(vdevs)?;
    if devices.is_empty() {
        bail!("missing vdev specification");
    }
    // C `zpool add pool raidz[N]…`: a RAID-Z top needs at least `nparity + 1`
    // legs — validate before opening any device (C "invalid vdev
    // specification"), matching `opool create`.
    if nparity > 0 && devices.len() < nparity as usize + 1 {
        bail!(
            "invalid vdev specification: raidz requires at least {} devices ({} parity + 1 data)",
            nparity + 1,
            nparity
        );
    }
    let root = oxidefs_server::engine::default_root();
    let paths: Vec<PathBuf> = devices.iter().map(PathBuf::from).collect();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    pool.add(&paths, nparity)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    // Record the new device(s) in the registry so a *subsequent* `opool status`
    // re-opens them (cross-invocation persistence for C `zpool add`).
    for p in &paths {
        oxidefs_server::spa_engine::spa_register_device(&root, name, p)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "add", &e)))?;
    }
    Ok(())
}

/// `opool attach` (C `zpool attach`): attach `new_device` to `target` via
/// `SpaPool::attach` in engine mode.
pub(crate) fn cmd_attach(name: &str, target: &str, new_device: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool attach requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    pool.attach(Path::new(target), Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
    // Record the new leg in the registry so a *subsequent* `opool status`
    // re-opens it (cross-invocation persistence for C `zpool attach`).
    oxidefs_server::spa_engine::spa_register_device(&root, name, Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "attach", &e)))?;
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
    // Record the new leg in the registry and drop the freed old leg, so a
    // *subsequent* `opool status` re-imports the pool with exactly the
    // surviving devices (cross-invocation persistence for C `zpool
    // replace`).
    oxidefs_server::spa_engine::spa_register_device(&root, name, Path::new(new_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "replace", &e)))?;
    oxidefs_server::spa_engine::spa_unregister_device(&root, name, Path::new(old_device))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "replace", &e)))?;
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
    // Drop the freed leg from the registry so a *subsequent* `opool status`
    // re-imports the pool without it (cross-invocation persistence for C
    // `zpool detach`).
    oxidefs_server::spa_engine::spa_unregister_device(&root, name, Path::new(leg))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "detach", &e)))?;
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
    let leg = pool
        .split(new_pool)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "split", &e)))?;
    // Move the split leg from `name` to `new_pool` in the registry, so a
    // *subsequent* `opool status` of either pool re-imports it over exactly
    // its own device (cross-invocation persistence for C `zpool split`).
    oxidefs_server::spa_engine::spa_split_registry(&root, name, new_pool, Path::new(&leg))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "split", &e)))?;
    Ok(())
}

/// `opool remove` (C `zpool remove`): remove a top-level vdev (and its
/// legs) from the pool via `SpaPool::remove` in engine mode — the freed
/// leaves' labels are cleared (the devices are freed).
pub(crate) fn cmd_remove(name: &str, vdev: &str) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    if !engine_mode() {
        bail!("opool remove requires the engine mode (set OFS_ROOT)");
    }
    let root = oxidefs_server::engine::default_root();
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "remove", &e)))?;
    let removed = pool
        .remove(Path::new(vdev))
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "remove", &e)))?;
    // Drop the freed leaves from the registry so a *subsequent* `opool
    // status` re-imports the pool without them (cross-invocation persistence
    // for C `zpool remove`).
    for leaf in &removed {
        oxidefs_server::spa_engine::spa_unregister_device(&root, name, Path::new(leaf))
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "remove", &e)))?;
    }
    Ok(())
}

/// Extract the device paths from an `opool add` vdev specification and resolve
/// a leading vdev-type keyword into the top layout.
///
/// Returns `(nparity, devices)`:
///
/// - `nparity == 0` — the single/mirror surface (one device → a single-disk
///   top; two or more → one mirror top, the MVP's keyword-less grouping).
/// - `nparity == 1..=3` — a RAID-Z top with that many parity columns (C
///   `zpool add pool raidz` / `raidz2` / `raidz3`).
///
/// The grouping keywords `mirror` / `log` / `cache` carry no grouping intent in
/// the engine (`log`/`cache` tops are unmodelled) and are a documented no-op —
/// the devices pass through ungrouped. `raidze` and `raidz4` (parity ≥ 4)
/// exceed the engine's `VDEV_RAIDZ_MAXPARITY` (3) and are rejected, matching
/// `opool create`.
fn parse_add_vdevs(specs: &[String]) -> Result<(u8, Vec<String>)> {
    const RAIDZ: &[(&str, u8)] = &[("raidz", 1), ("raidz1", 1), ("raidz2", 2), ("raidz3", 3)];
    const NO_GROUP: &[&str] = &["mirror", "log", "cache"];
    const REJECTED: &[&str] = &["raidze", "raidz4"];

    let mut devices = Vec::new();
    let mut nparity: u8 = 0;
    for (i, s) in specs.iter().enumerate() {
        if i == 0 {
            if let Some((_, p)) = RAIDZ.iter().find(|(k, _)| *k == s.as_str()) {
                nparity = *p;
                continue;
            }
            if NO_GROUP.contains(&s.as_str()) {
                continue;
            }
            if REJECTED.contains(&s.as_str()) {
                bail!(
                    "invalid vdev specification: '{s}' is not supported (raidz parity 4+ and raidze exceed the engine's max parity 3)"
                );
            }
        }
        devices.push(s.clone());
    }
    Ok((nparity, devices))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare device path yields no parity and passes through unchanged.
    #[test]
    fn add_vdevs_passthrough_single() {
        assert_eq!(
            parse_add_vdevs(&["/dev/c".to_string()]).unwrap(),
            (0, vec!["/dev/c".to_string()])
        );
    }

    /// A leading `mirror` grouping keyword sets no parity; the devices remain.
    #[test]
    fn add_vdevs_strips_leading_mirror() {
        assert_eq!(
            parse_add_vdevs(&[
                "mirror".to_string(),
                "/dev/a".to_string(),
                "/dev/b".to_string(),
            ])
            .unwrap(),
            (0, vec!["/dev/a".to_string(), "/dev/b".to_string()])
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
                1,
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
                (want, vec!["/dev/a".to_string()])
            );
        }
    }

    /// `raidze` and `raidz4` exceed the engine's max parity (3) and are
    /// rejected (matching `opool create`).
    #[test]
    fn add_vdevs_rejects_raidze_and_raidz4() {
        assert!(parse_add_vdevs(&["raidze".to_string(), "/dev/a".to_string()]).is_err());
        assert!(parse_add_vdevs(&["raidz4".to_string(), "/dev/a".to_string()]).is_err());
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
            (0, vec!["mirror".to_string()])
        );
    }
}
