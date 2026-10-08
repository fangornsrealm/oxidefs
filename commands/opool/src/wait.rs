//! `opool wait` (C `zpool wait`): block until the pool's in-progress activity
//! (scrub, resilver, trim, …) completes.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_WAIT};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool wait` (C `zpool wait`): wait for the pool's in-progress activity to
/// complete. `-t` selects which activities to wait for; `-p` matches the
/// activity exactly; `-H`/`-n` control the (scripted) output.
pub(crate) fn cmd_wait(
    pool: &str,
    activities: Option<&str>,
    exact: bool,
    scripted: bool,
    headers_once: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolWait.to_string(),
        cmd_num: ZFS_IOC_WAIT,
        payload: serde_json::json!({
            "pool": pool,
            "activities": activities,
            "exact": exact,
            "scripted": scripted,
            "headers_once": headers_once,
        }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolWait, &desc, json);
    }
    // The pool must exist (C `zpool wait <pool>`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(IocCmd::PoolWait, desc, mount, json)
}
