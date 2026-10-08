//! `opool history` (C `zpool history`): display the pool command history
//! (`histlog`).

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_GET_HISTORY};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool history` (C `zpool history`): display the pool command history.
///
/// `pool` is optional: `zpool history` (no pool) lists every active pool, while
/// `zpool history <pool>` is scoped to a single pool (which must exist).
pub(crate) fn cmd_history(pool: Option<&str>, json: bool, mount: Option<&str>) -> Result<()> {
    if let Some(p) = pool {
        PoolConfig::validate_name(p)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{p}': {e}"))?;
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolGetHistory.to_string(),
        cmd_num: ZFS_IOC_POOL_GET_HISTORY,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolGetHistory, &desc, json);
    }
    // A named pool must exist (C `zpool history <pool>`); `zpool history` with
    // no pool is always permitted (it lists every active pool).
    if let Some(p) = pool {
        if !pool_exists(p) {
            open_no_pool(p);
        }
    }
    emit_cmd(IocCmd::PoolGetHistory, desc, mount, json)
}
