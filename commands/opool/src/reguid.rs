//! `opool reguid` (C `zpool reguid`): regenerate the pool GUID.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_REGUID};

use crate::common::{CommandDescriptor, dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists};

/// `opool reguid` (C `zpool reguid`): regenerate the pool GUID.
pub(crate) fn cmd_reguid(pool: &str, guid: Option<&str>, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolReguid.to_string(),
        cmd_num: ZFS_IOC_POOL_REGUID,
        payload: serde_json::json!({ "pool": pool, "guid": guid }),
    };
    // Mount mode: the FUSE backend regenerates the GUID + enforces the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolReguid, &desc, json);
    }
    // The pool must exist (C `zpool reguid`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolReguid, desc, mount, json)
}
