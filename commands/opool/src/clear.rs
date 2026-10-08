//! `opool clear` (C `zpool clear`): clear device error counts.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_CLEAR};

use crate::common::{CommandDescriptor, dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists};

/// `opool clear` (C `zpool clear`): clear device error counts.
pub(crate) fn cmd_clear(
    pool: &str,
    device: Option<&str>,
    force: bool,
    dryrun: bool,
    extreme: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::Clear.to_string(),
        cmd_num: ZFS_IOC_CLEAR,
        payload: serde_json::json!({
            "pool": pool,
            "device": device,
            "force": force,
            "dryrun": dryrun,
            "extreme": extreme,
        }),
    };
    // Mount mode: the FUSE backend clears the errors + enforces the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::Clear, &desc, json);
    }
    // The pool must exist (C `zpool clear`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::Clear, desc, mount, json)
}
