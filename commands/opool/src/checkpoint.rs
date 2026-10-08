//! `opool checkpoint` (C `zpool checkpoint`): create a checkpoint of a pool's
//! current state so that later changes can be rolled back, or discard an
//! existing one (`-d`).

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_CHECKPOINT, ZFS_IOC_POOL_DISCARD_CHECKPOINT};

use crate::common::{dispatch_via_fuse, emit_cmd, open_no_pool, pool_exists, CommandDescriptor};

/// `opool checkpoint` (C `zpool checkpoint`): by default create a checkpoint
/// of the pool, or discard the existing one with `-d`. `-w` waits for the
/// operation to complete before returning.
pub(crate) fn cmd_checkpoint(
    pool: &str,
    discard: bool,
    wait: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;

    // `-d` selects the discard ioctl; the default (no flag) creates one.
    let (ioc, cmd_num) = if discard {
        (
            IocCmd::PoolDiscardCheckpoint,
            ZFS_IOC_POOL_DISCARD_CHECKPOINT,
        )
    } else {
        (IocCmd::PoolCheckpoint, ZFS_IOC_POOL_CHECKPOINT)
    };

    let desc = CommandDescriptor {
        command: ioc.to_string(),
        cmd_num,
        payload: serde_json::json!({ "pool": pool, "discard": discard, "wait": wait }),
    };
    // Mount mode: the FUSE backend performs the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(ioc, &desc, json);
    }
    // The pool must exist (C `zpool checkpoint`).
    if !pool_exists(pool) {
        open_no_pool(pool);
    }
    emit_cmd(ioc, desc, mount, json)
}
