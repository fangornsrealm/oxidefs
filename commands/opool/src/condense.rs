//! `opool condense` (C `zpool condense`): reclaim space in a pool that uses a
//! space-efficient layout.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_CONDENSE};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool condense` (C `zpool condense`): condense (reclaim) a pool.
pub(crate) fn cmd_condense(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolCondense.to_string(),
        cmd_num: ZFS_IOC_POOL_CONDENSE,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolCondense, &desc, json);
    }
    // The pool must exist (C `zpool condense`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolCondense, desc, mount, json)
}
