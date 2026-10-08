//! `opool add` / `opool attach` (C `zpool add` / `zpool attach`).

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
pub(crate) fn cmd_attach(name: &str, target: &str, new_device: &str) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

}
