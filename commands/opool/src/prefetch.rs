//! `opool prefetch` (C `zpool prefetch`): prefetch pool data into the ARC.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_PREFETCH};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool prefetch` (C `zpool prefetch`): prefetch pool data into the ARC.
pub(crate) fn cmd_prefetch(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolPrefetch.to_string(),
        cmd_num: ZFS_IOC_POOL_PREFETCH,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolPrefetch, &desc, json);
    }
    // The pool must exist (C `zpool prefetch`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolPrefetch, desc, mount, json)
}
