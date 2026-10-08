//! `opool trim` (C `zpool trim`): discard blocks not in use by the pool.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_TRIM};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool trim` (C `zpool trim`): trim (discard) unused pool blocks.
pub(crate) fn cmd_trim(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolTrim.to_string(),
        cmd_num: ZFS_IOC_POOL_TRIM,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolTrim, &desc, json);
    }
    // The pool must exist (C `zpool trim`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolTrim, desc, mount, json)
}
