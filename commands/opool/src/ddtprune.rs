//! `opool ddtprune` (C `zpool ddtprune`): prune the deduplication table,
//! dropping entries for data no longer on the pool.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_DDT_PRUNE};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool ddtprune` (C `zpool ddtprune`): prune the pool's DDT.
pub(crate) fn cmd_ddtprune(pool: &str, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolDdtPrune.to_string(),
        cmd_num: ZFS_IOC_DDT_PRUNE,
        payload: serde_json::json!({ "pool": pool }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolDdtPrune, &desc, json);
    }
    // The pool must exist (C `zpool ddtprune`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolDdtPrune, desc, mount, json)
}
