//! `opool upgrade` (C `zpool upgrade`): upgrade a pool to the latest supported
//! version (activating every supported feature flag).

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_UPGRADE};

use crate::common::{
    dispatch_via_fuse, emit_cmd, engine_err_text, engine_mode, open_no_pool, pool_exists,
    CommandDescriptor,
};

/// `opool upgrade` (C `zpool upgrade`): upgrade the pool to the latest version.
pub(crate) fn cmd_upgrade(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;

    // Engine path (C `zpool upgrade`): enable every supported feature not yet
    // enabled on the SPA pool (C `upgrade_enable_all`) — the two outcomes
    // both print to stderr, rc 0.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        if !oxidefs_server::spa_engine::spa_pool_registered(&root, pool) {
            open_no_pool(pool);
        }
        let mut spa = oxidefs_server::spa_engine::SpaPool::open(&root, pool)
            .map_err(|e| anyhow::anyhow!(engine_err_text(pool, "upgrade", &e)))?;
        let enabled = spa
            .upgrade()
            .map_err(|e| anyhow::anyhow!(engine_err_text(pool, "upgrade", &e)))?;
        if enabled.is_empty() {
            eprintln!("Pool '{pool}' already has all supported and requested features enabled.");
        } else {
            eprintln!("Enabled the following features on '{pool}':");
            for name in enabled {
                eprintln!("\t{name}");
            }
        }
        return Ok(());
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolUpgrade.to_string(),
        cmd_num: ZFS_IOC_POOL_UPGRADE,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolUpgrade, &desc, json);
    }
    // The pool must exist (C `zpool upgrade`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolUpgrade, desc, mount, json)
}
