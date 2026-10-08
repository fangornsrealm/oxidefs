//! `opool initialize` (C `zpool initialize`): initialize a pool's vdev, writing
//! the label metadata across its address space.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_INITIALIZE};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool initialize` (C `zpool initialize`): initialize a pool's vdev.
pub(crate) fn cmd_initialize(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolInitialize.to_string(),
        cmd_num: ZFS_IOC_POOL_INITIALIZE,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolInitialize, &desc, json);
    }
    // The pool must exist (C `zpool initialize`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolInitialize, desc, mount, json)
}
