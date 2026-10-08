//! `opool sync` (C `zpool sync`): sync the pool transaction-group.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_SYNC};

use crate::common::{CommandDescriptor, check_named_pools_exist, dispatch_via_fuse, emit_cmd};

/// `opool sync` (C `zpool sync`): sync the pool transaction-group.
pub(crate) fn cmd_sync(pools: &[String], force: bool, json: bool, mount: Option<&str>) -> Result<()> {
    for pool in pools {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolSync.to_string(),
        cmd_num: ZFS_IOC_POOL_SYNC,
        payload: serde_json::json!({ "pools": pools, "force": force }),
    };
    // Mount mode: the FUSE backend syncs the pool(s) + enforces the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolSync, &desc, json);
    }
    // The pool(s) must exist (C `zpool sync`: one line per missing pool, rc 1).
    if !check_named_pools_exist(pools) {
        std::process::exit(1);
    }
    emit_cmd(IocCmd::PoolSync, desc, mount, json)
}
