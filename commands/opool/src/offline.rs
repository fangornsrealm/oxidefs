//! `opool offline` (C `zpool offline`): take device(s) off-line.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_VDEV_SET_STATE};

use crate::common::{
    CommandDescriptor, dispatch_via_fuse, emit_cmd, pool_exists, usage_error,
    vdev_state_no_pool,
};

/// Usage body (C `zpool offline` `usage(B_FALSE)`), byte-exact.
pub(crate) const OFFLINE_USAGE_LINES: &[&str] = &["\toffline [--power]|[[-f][-t]] <pool> <device> ..."];

/// `opool offline` (C `zpool offline`): take device(s) off-line.
pub(crate) fn cmd_offline(
    pool: &str,
    devices: &[String],
    force: bool,
    temporary: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // C `zpool offline`: at least one device is required.
    if devices.is_empty() {
        usage_error("missing device name", OFFLINE_USAGE_LINES);
    }
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::VdevSetState.to_string(),
        cmd_num: ZFS_IOC_VDEV_SET_STATE,
        payload: serde_json::json!({
            "pool": pool,
            "devices": devices,
            "force": force,
            "temporary": temporary,
        }),
    };
    // Mount mode: the FUSE backend performs the vdev-state change + pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::VdevSetState, &desc, json);
    }
    // The pool must exist (C `zpool offline`'s two-line no-pool failure).
    if !pool_exists(pool) {
        vdev_state_no_pool(pool);
    }
    emit_cmd(IocCmd::VdevSetState, desc, mount, json)
}
