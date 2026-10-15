//! `opool labelclear` (C `zpool labelclear`): zero a leaf device's four ZFS
//! labels so it can host a fresh pool.

use std::path::Path;

use anyhow::Result;

/// `opool labelclear <device>` (C `zpool labelclear <device>`): open the
/// device and clear its four label sectors.
///
/// The pool is never opened — C does the same (a wiped *device*, not a live
/// pool) — so the command works without a pool and without an engine root.
pub(crate) fn cmd_labelclear(device: &str) -> Result<()> {
    oxidefs_server::spa_engine::spa_label_clear(Path::new(device))
        .map_err(|e| anyhow::anyhow!("cannot clear labels of '{device}': {e}"))?;
    Ok(())
}
