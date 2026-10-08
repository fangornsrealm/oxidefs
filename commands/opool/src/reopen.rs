//! `opool reopen` (C `zpool reopen`): refresh vdev sizes.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_REOPEN};

use crate::common::{CommandDescriptor, check_named_pools_exist, dispatch_via_fuse, emit_cmd};

/// `opool reopen` (C `zpool reopen`): reopen the pool(s) to refresh vdev sizes.
pub(crate) fn cmd_reopen(pools: &[String], no_restart: bool, json: bool, mount: Option<&str>) -> Result<()> {
    for pool in pools {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolReopen.to_string(),
        cmd_num: ZFS_IOC_POOL_REOPEN,
        payload: serde_json::json!({ "pools": pools, "no_restart": no_restart }),
    };
    // Mount mode: the FUSE backend reopens the pool(s) + enforces the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolReopen, &desc, json);
    }
    // The pool(s) must exist (C `zpool reopen`: one line per missing pool, rc 1).
    if !check_named_pools_exist(pools) {
        std::process::exit(1);
    }
    emit_cmd(IocCmd::PoolReopen, desc, mount, json)
}
