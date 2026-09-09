//! Pool status retrieval via `ZFS_IOC_POOL_STATS` and `ZFS_IOC_POOL_GET_PROPS`.

use alloc::string::String;
use oxidefs_nvpair::Nvlist;

use crate::ioctl::{pool_get_props, pool_stats, IoctlResult};

/// Parsed pool status data, combining the config nvlist and properties.
pub struct PoolStatus {
    /// Pool name.
    pub name: String,
    /// Config nvlist (contains `vdev_tree`, `vdev_stats`, `scan_stats`, etc.).
    pub config: Nvlist,
    /// Property nvlist (contains `used`, `free`, `size`, `capacity`, etc.).
    pub props: Nvlist,
    /// Real errno from `zc_cookie` (0 on success).
    pub cookie: u64,
}

impl PoolStatus {
    /// Retrieves the full pool status for the named pool.
    ///
    /// Calls `ZFS_IOC_POOL_STATS` to get the config nvlist (vdev tree,
    /// stats, scan stats) and `ZFS_IOC_POOL_GET_PROPS` to get the
    /// property nvlist (size, used, free, capacity).
    pub fn get(name: &str) -> IoctlResult<Self> {
        let (config, cookie) = pool_stats(name)?;
        let props = pool_get_props(name)?;
        Ok(PoolStatus {
            name: name.to_string(),
            config,
            props,
            cookie,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// Config nvlist key constants (matching `include/sys/fs/zfs.h`)
// ─────────────────────────────────────────────────────────────────────

/// `ZPOOL_CONFIG_VERSION`
pub const CFG_VERSION: &str = "version";
/// `ZPOOL_CONFIG_POOL_NAME`
pub const CFG_POOL_NAME: &str = "name";
/// `ZPOOL_CONFIG_POOL_STATE`
pub const CFG_POOL_STATE: &str = "state";
/// `ZPOOL_CONFIG_POOL_TXG`
pub const CFG_POOL_TXG: &str = "txg";
/// `ZPOOL_CONFIG_POOL_GUID`
pub const CFG_POOL_GUID: &str = "pool_guid";
/// `ZPOOL_CONFIG_VDEV_TREE`
pub const CFG_VDEV_TREE: &str = "vdev_tree";
/// `ZPOOL_CONFIG_ERRCOUNT`
pub const CFG_ERRCOUNT: &str = "error_count";
/// `ZPOOL_CONFIG_HOSTID`
pub const CFG_HOSTID: &str = "hostid";
/// `ZPOOL_CONFIG_SUSPENDED`
pub const CFG_SUSPENDED: &str = "suspended";
/// `ZPOOL_CONFIG_SUSPENDED_REASON`
pub const CFG_SUSPENDED_REASON: &str = "suspended_reason";
/// `ZPOOL_CONFIG_ERRATA`
pub const CFG_ERRATA: &str = "errata";
/// `ZPOOL_CONFIG_TYPE`
pub const CFG_TYPE: &str = "type";
/// `ZPOOL_CONFIG_CHILDREN`
pub const CFG_CHILDREN: &str = "children";
/// `ZPOOL_CONFIG_PATH`
pub const CFG_PATH: &str = "path";
/// `ZPOOL_CONFIG_GUID`
pub const CFG_GUID: &str = "guid";
/// `ZPOOL_CONFIG_ID`
pub const CFG_ID: &str = "id";
/// `ZPOOL_CONFIG_VDEV_STATS`
pub const CFG_VDEV_STATS: &str = "vdev_stats";
/// `ZPOOL_CONFIG_SCAN_STATS`
pub const CFG_SCAN_STATS: &str = "scan_stats";
/// `ZPOOL_CONFIG_SPARES`
pub const CFG_SPARES: &str = "spares";
/// `ZPOOL_CONFIG_NPARITY`
pub const CFG_NPARITY: &str = "nparity";
/// `ZPOOL_CONFIG_WHOLE_DISK`
pub const CFG_WHOLE_DISK: &str = "whole_disk";
/// `ZPOOL_CONFIG_NOT_PRESENT`
pub const CFG_NOT_PRESENT: &str = "not_present";

// ─────────────────────────────────────────────────────────────────────
// Vdev state constants (matching `include/sys/fs/zfs.h`)
// ─────────────────────────────────────────────────────────────────────

/// `VDEV_STATE_UNKNOWN`
pub const VDEV_STATE_UNKNOWN: u64 = 0;
/// `VDEV_STATE_CLOSED`
pub const VDEV_STATE_CLOSED: u64 = 1;
/// `VDEV_STATE_OFFLINE`
pub const VDEV_STATE_OFFLINE: u64 = 2;
/// `VDEV_STATE_REMOVED`
pub const VDEV_STATE_REMOVED: u64 = 3;
/// `VDEV_STATE_CANT_OPEN`
pub const VDEV_STATE_CANT_OPEN: u64 = 4;
/// `VDEV_STATE_FAULTED`
pub const VDEV_STATE_FAULTED: u64 = 5;
/// `VDEV_STATE_DEGRADED`
pub const VDEV_STATE_DEGRADED: u64 = 6;
/// `VDEV_STATE_HEALTHY` (alias: `VDEV_STATE_ONLINE`)
pub const VDEV_STATE_HEALTHY: u64 = 7;

// ─────────────────────────────────────────────────────────────────────
// Vdev aux state constants
// ─────────────────────────────────────────────────────────────────────

pub const VDEV_AUX_NONE: u64 = 0;
pub const VDEV_AUX_OPEN_FAILED: u64 = 1;
pub const VDEV_AUX_CORRUPT_DATA: u64 = 2;
pub const VDEV_AUX_NO_REPLICAS: u64 = 3;
pub const VDEV_AUX_BAD_GUID_SUM: u64 = 4;
pub const VDEV_AUX_TOO_SMALL: u64 = 5;
pub const VDEV_AUX_BAD_LABEL: u64 = 6;
pub const VDEV_AUX_VERSION_NEWER: u64 = 7;
pub const VDEV_AUX_VERSION_OLDER: u64 = 8;
pub const VDEV_AUX_UNSUP_FEAT: u64 = 9;
pub const VDEV_AUX_SPARED: u64 = 10;
pub const VDEV_AUX_ERR_EXCEEDED: u64 = 11;
pub const VDEV_AUX_IO_FAILURE: u64 = 12;
pub const VDEV_AUX_BAD_LOG: u64 = 13;
pub const VDEV_AUX_EXTERNAL: u64 = 14;
pub const VDEV_AUX_SPLIT_POOL: u64 = 15;
pub const VDEV_AUX_BAD_ASHIFT: u64 = 16;
pub const VDEV_AUX_EXTERNAL_PERSIST: u64 = 17;
pub const VDEV_AUX_ACTIVE: u64 = 18;
pub const VDEV_AUX_CHILDREN_OFFLINE: u64 = 19;
pub const VDEV_AUX_ASHIFT_TOO_BIG: u64 = 20;

// ─────────────────────────────────────────────────────────────────────
// Pool scan constants
// ─────────────────────────────────────────────────────────────────────

/// `POOL_SCAN_NONE`
pub const POOL_SCAN_NONE: u64 = 0;
/// `POOL_SCAN_SCRUB`
pub const POOL_SCAN_SCRUB: u64 = 1;
/// `POOL_SCAN_RESILVER`
pub const POOL_SCAN_RESILVER: u64 = 2;
/// `POOL_SCAN_ERRORSCRUB`
pub const POOL_SCAN_ERRORSCRUB: u64 = 3;
/// `POOL_SCAN_FUNCS`
pub const POOL_SCAN_FUNCS: u64 = 4;

/// `DSS_NONE`
pub const DSS_NONE: u64 = 0;
/// `DSS_SCANNING`
pub const DSS_SCANNING: u64 = 1;
/// `DSS_FINISHED`
pub const DSS_FINISHED: u64 = 2;
/// `DSS_CANCELED`
pub const DSS_CANCELED: u64 = 3;
/// `DSS_ERRORSCRUBBING`
pub const DSS_ERRORSCRUBBING: u64 = 4;

// ─────────────────────────────────────────────────────────────────────
// Vdev stat field indices (within the `vdev_stats` uint64 array)
// ─────────────────────────────────────────────────────────────────────

/// `vs_state`
pub const VS_STATE: usize = 0;
/// `vs_aux`
pub const VS_AUX: usize = 1;
/// `vs_alloc`
pub const VS_ALLOC: usize = 2;
/// `vs_space`
pub const VS_SPACE: usize = 3;
/// `vs_dspace`
pub const VS_DSPACE: usize = 4;
/// `vs_rsize`
pub const VS_RSIZE: usize = 5;
/// `vs_esize`
pub const VS_ESIZE: usize = 6;
/// `vs_ops[0..6]` (6 entries)
pub const VS_OPS_START: usize = 7;
/// `vs_bytes[0..6]` (6 entries, starts at 13)
pub const VS_BYTES_START: usize = 13;
/// `vs_read_errors`
pub const VS_READ_ERRORS: usize = 19;
/// `vs_write_errors`
pub const VS_WRITE_ERRORS: usize = 20;
/// `vs_checksum_errors`
pub const VS_CHECKSUM_ERRORS: usize = 21;
/// `vs_initialize_errors`
pub const VS_INITIALIZE_ERRORS: usize = 22;
/// `vs_self_healed`
pub const VS_SELF_HEALED: usize = 23;
/// `vs_scan_removing`
pub const VS_SCAN_REMOVING: usize = 24;
/// `vs_scan_processed`
pub const VS_SCAN_PROCESSED: usize = 25;
/// `vs_fragmentation`
pub const VS_FRAGMENTATION: usize = 26;
/// `vs_initialize_bytes_done`
pub const VS_INIT_BYTES_DONE: usize = 27;
/// `vs_initialize_bytes_est`
pub const VS_INIT_BYTES_EST: usize = 28;
/// `vs_initialize_state`
pub const VS_INIT_STATE: usize = 29;
/// `vs_initialize_action_time`
pub const VS_INIT_ACTION_TIME: usize = 30;
/// `vs_checkpoint_space`
pub const VS_CHECKPOINT_SPACE: usize = 31;
/// `vs_resilver_deferred`
pub const VS_RESILVER_DEFERRED: usize = 32;
/// `vs_slow_ios`
pub const VS_SLOW_IOS: usize = 33;

// ─────────────────────────────────────────────────────────────────────
// Pool scan stat field indices (within the `scan_stats` uint64 array)
// ─────────────────────────────────────────────────────────────────────

/// `pss_func`
pub const PSS_FUNC: usize = 0;
/// `pss_state`
pub const PSS_STATE: usize = 1;
/// `pss_start_time`
pub const PSS_START_TIME: usize = 2;
/// `pss_end_time`
pub const PSS_END_TIME: usize = 3;
/// `pss_to_examine`
pub const PSS_TO_EXAMINE: usize = 4;
/// `pss_examined`
pub const PSS_EXAMINED: usize = 5;
/// `pss_skipped`
pub const PSS_SKIPPED: usize = 6;
/// `pss_processed`
pub const PSS_PROCESSED: usize = 7;
/// `pss_errors`
pub const PSS_ERRORS: usize = 8;
/// `pss_pass_exam`
pub const PSS_PASS_EXAM: usize = 9;
/// `pss_pass_start`
pub const PSS_PASS_START: usize = 10;
/// `pss_pass_scrub_pause`
pub const PSS_PASS_SCRUB_PAUSE: usize = 11;
/// `pss_pass_scrub_spent_paused`
pub const PSS_PASS_SCRUB_SPENT_PAUSED: usize = 12;
/// `pss_pass_issued`
pub const PSS_PASS_ISSUED: usize = 13;
/// `pss_issued`
pub const PSS_ISSUED: usize = 14;

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vdev_state_constants() {
        assert_eq!(VDEV_STATE_UNKNOWN, 0);
        assert_eq!(VDEV_STATE_HEALTHY, 7);
        assert_eq!(VDEV_STATE_CANT_OPEN, 4);
    }

    #[test]
    fn test_scan_constants() {
        assert_eq!(POOL_SCAN_NONE, 0);
        assert_eq!(POOL_SCAN_SCRUB, 1);
        assert_eq!(DSS_NONE, 0);
        assert_eq!(DSS_SCANNING, 1);
    }

    #[test]
    fn test_vdev_stat_indices() {
        assert_eq!(VS_STATE, 0);
        assert_eq!(VS_AUX, 1);
        assert_eq!(VS_READ_ERRORS, 19);
        assert_eq!(VS_WRITE_ERRORS, 20);
        assert_eq!(VS_CHECKSUM_ERRORS, 21);
    }

    #[test]
    fn test_pool_scan_stat_indices() {
        assert_eq!(PSS_FUNC, 0);
        assert_eq!(PSS_STATE, 1);
        assert_eq!(PSS_ERRORS, 8);
        assert_eq!(PSS_PROCESSED, 7);
    }
}
