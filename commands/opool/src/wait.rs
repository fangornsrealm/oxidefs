//! `opool wait` (C `zpool wait`): block until the pool's in-progress activity
//! (scrub, resilver, trim, …) completes.

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_WAIT};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, emit_cmd, engine_err_text,
    engine_mode, open_no_pool, pool_exists, CommandDescriptor,
};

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

    // M3 kernel driver (18_PLAN §4.1): the kernel runs attach / scrub
    // synchronously, so there is nothing to wait for — the command is
    // dispatched for fidelity (a kernel-side "not implemented" is the
    // expected outcome; the harness records SKIP).
    if driver_is_kernel() {
        return dispatch_via_kernel(IocCmd::PoolWait, pool, None, json);
    }

    // Engine path (C `zpool wait`): settle the pool's active scan — a
    // RESILVER left open by `opool attach` / `opool replace`, or a running
    // scrub. `SpaPool::open` re-drives a pending RESILVER first (K7-2,
    // `Spa::resume_resilver`), then `wait_op` drives `sync()` until the scan
    // quiesces (the C `zpool scrub -w` wait half). An idle pool waits for
    // nothing — C `zpool wait` returns immediately (silent success).
    if engine_mode() {
        return wait_engine(pool);
    }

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

/// Engine-mode `opool wait` (C `zpool wait`): open the pool (resuming a
/// pending RESILVER, K7-2) and drive its active scan to completion via
/// `SpaPool::wait_op` (a `sync()` loop until `zs_state` quiesces).
fn wait_engine(pool: &str) -> Result<()> {
    let root = oxidefs_server::engine::default_root();
    if !oxidefs_server::spa_engine::spa_pool_registered(&root, pool) {
        eprintln!("cannot open '{pool}': no such pool");
        std::process::exit(1);
    }
    let mut spa = oxidefs_server::spa_engine::SpaPool::open(&root, pool)
        .map_err(|e| anyhow::anyhow!(engine_err_text(pool, "wait", &e)))?;
    match spa.wait_op() {
        Ok(_) => Ok(()),
        // C `zpool wait` on an idle pool: nothing to wait for — silent success.
        Err(Error::NotPermitted) => Ok(()),
        Err(e) => bail!("{}", engine_err_text(pool, "wait", &e)),
    }
}
