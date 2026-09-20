//! Pool status retrieval via `ZFS_IOC_POOL_STATS` and `ZFS_IOC_POOL_GET_PROPS`.

use alloc::string::String;
use oxidefs_core::format::zfs_nicenum;
use oxidefs_nvpair::Nvlist;

use crate::ioctl::{pool_get_props, pool_stats, IoctlError, IoctlResult};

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
        // The kernel reports a missing pool via the real errno in `zc_cookie`
        // even though the `ioctl(2)` call itself succeeded.
        if cookie != 0 {
            return Err(IoctlError::NotFound {
                name: name.to_string(),
            });
        }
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

/// `vs_timestamp`
pub const VS_TIMESTAMP: usize = 0;
/// `vs_state`
pub const VS_STATE: usize = 1;
/// `vs_aux`
pub const VS_AUX: usize = 2;
/// `vs_alloc`
pub const VS_ALLOC: usize = 3;
/// `vs_space`
pub const VS_SPACE: usize = 4;
/// `vs_dspace`
pub const VS_DSPACE: usize = 5;
/// `vs_rsize`
pub const VS_RSIZE: usize = 6;
/// `vs_esize`
pub const VS_ESIZE: usize = 7;
/// `vs_ops[0..6]` (6 entries)
pub const VS_OPS_START: usize = 8;
/// `vs_bytes[0..6]` (6 entries, starts at 14)
pub const VS_BYTES_START: usize = 14;
/// `vs_read_errors`
pub const VS_READ_ERRORS: usize = 20;
/// `vs_write_errors`
pub const VS_WRITE_ERRORS: usize = 21;
/// `vs_checksum_errors`
pub const VS_CHECKSUM_ERRORS: usize = 22;
/// `vs_initialize_errors`
pub const VS_INITIALIZE_ERRORS: usize = 23;
/// `vs_self_healed`
pub const VS_SELF_HEALED: usize = 24;
/// `vs_scan_removing`
pub const VS_SCAN_REMOVING: usize = 25;
/// `vs_scan_processed`
pub const VS_SCAN_PROCESSED: usize = 26;
/// `vs_fragmentation`
pub const VS_FRAGMENTATION: usize = 27;
/// `vs_initialize_bytes_done`
pub const VS_INIT_BYTES_DONE: usize = 28;
/// `vs_initialize_bytes_est`
pub const VS_INIT_BYTES_EST: usize = 29;
/// `vs_initialize_state`
pub const VS_INIT_STATE: usize = 30;
/// `vs_initialize_action_time`
pub const VS_INIT_ACTION_TIME: usize = 31;
/// `vs_checkpoint_space`
pub const VS_CHECKPOINT_SPACE: usize = 32;
/// `vs_resilver_deferred`
pub const VS_RESILVER_DEFERRED: usize = 33;
/// `vs_slow_ios`
pub const VS_SLOW_IOS: usize = 34;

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
// Display helpers (mirrors of the `zpool`/`zfs` C helpers)
// ─────────────────────────────────────────────────────────────────────

/// Reads the `idx`-th element of a vdev's `vdev_stats` uint64 array (0 if
/// absent or out of range).
pub fn vdev_stat(nv: &Nvlist, idx: usize) -> u64 {
    nv.get_u64_array("vdev_stats")
        .and_then(|a| a.get(idx))
        .copied()
        .unwrap_or(0)
}

/// Maps a `(vdev state, aux)` pair to the state string shown by
/// `zpool status`. Mirrors C `zpool_state_to_name()`.
pub fn vdev_state_to_name(state: u64, aux: u64) -> &'static str {
    match state {
        VDEV_STATE_CLOSED | VDEV_STATE_OFFLINE => "OFFLINE",
        VDEV_STATE_REMOVED => "REMOVED",
        VDEV_STATE_CANT_OPEN => match aux {
            VDEV_AUX_CORRUPT_DATA | VDEV_AUX_BAD_LOG => "FAULTED",
            VDEV_AUX_SPLIT_POOL => "SPLIT",
            _ => "UNAVAIL",
        },
        VDEV_STATE_FAULTED => "FAULTED",
        VDEV_STATE_DEGRADED => "DEGRADED",
        VDEV_STATE_HEALTHY => "ONLINE",
        _ => "UNKNOWN",
    }
}

/// The `state:` line value for a pool. Mirrors C `zpool_get_state_str()`.
///
/// `pool_state` is the pool's `state` config value (0 == `POOL_STATE_ACTIVE`);
/// `root_state`/`root_aux` are the root vdev's `vdev_stats` state/aux.
pub fn pool_status_str(pool_state: u64, root_state: u64, root_aux: u64) -> &'static str {
    // POOL_STATE_UNAVAIL == 1 in `sys/fs/zfs.h`.
    const POOL_STATE_UNAVAIL: u64 = 1;
    if pool_state == POOL_STATE_UNAVAIL {
        return "FAULTED";
    }
    vdev_state_to_name(root_state, root_aux)
}

/// The auxiliary reason text appended after the error columns when a vdev has
/// a non-zero `vs_aux`. Mirrors the `vs_aux` switch in C
/// `print_status_config()`. Returns `None` when there is no aux text.
pub fn vdev_aux_text(aux: u64) -> Option<&'static str> {
    if aux == VDEV_AUX_NONE {
        return None;
    }
    Some(match aux {
        VDEV_AUX_OPEN_FAILED => "cannot open",
        VDEV_AUX_BAD_GUID_SUM => "missing device",
        VDEV_AUX_NO_REPLICAS => "insufficient replicas",
        VDEV_AUX_VERSION_NEWER => "newer version",
        VDEV_AUX_UNSUP_FEAT => "unsupported feature(s)",
        VDEV_AUX_ASHIFT_TOO_BIG => "unsupported minimum blocksize",
        VDEV_AUX_SPARED => "currently in use",
        VDEV_AUX_ACTIVE => "currently in use",
        VDEV_AUX_ERR_EXCEEDED => "too many errors",
        VDEV_AUX_IO_FAILURE => "experienced I/O failures",
        VDEV_AUX_BAD_LOG => "bad intent log",
        VDEV_AUX_EXTERNAL => "external device fault",
        VDEV_AUX_SPLIT_POOL => "split into new pool",
        VDEV_AUX_CHILDREN_OFFLINE => "all children offline",
        VDEV_AUX_BAD_LABEL => "invalid label",
        _ => "corrupted data",
    })
}

/// The display name for a vdev, mirroring C `zpool_vdev_name()`. The root
/// vdev shows the pool name; a `not_present` vdev shows its GUID; a vdev with
/// a `path` shows that path (basename for `disk`); otherwise the vdev type
/// (with the raidz parity level appended).
pub fn vdev_name(pool_name: &str, nv: &Nvlist) -> String {
    let type_ = nv.get_string("type").unwrap_or("").to_string();
    if type_ == "root" {
        return pool_name.to_string();
    }
    if nv.get_u64("not_present").is_some() {
        if let Some(guid) = nv.get_u64("guid") {
            return guid.to_string();
        }
        return type_.clone();
    }
    if let Some(path) = nv.get_string("path") {
        if type_ == "disk" {
            // Block device: show only the name.
            let base = path.rsplit('/').next().unwrap_or(path);
            return base.to_string();
        }
        return path.to_string();
    }
    if type_ == "raidz" {
        if let Some(nparity) = nv.get_u64("nparity") {
            return format!("raidz{nparity}");
        }
    }
    type_
}

/// Maximum `strlen(vdev_name) + depth` over the vdev tree, mirroring C
/// `max_width()`. Includes `spares`/`l2cache`/`children` sub-arrays.
fn max_width(pool_name: &str, nv: &Nvlist, depth: usize) -> usize {
    let name = vdev_name(pool_name, nv);
    let mut max = name.len() + depth;
    for key in ["spares", "l2cache", "children"] {
        if let Some(arr) = nv.get_nvlist_array(key) {
            for child in arr {
                let w = max_width(pool_name, child, depth + 2);
                if w > max {
                    max = w;
                }
            }
        }
    }
    max
}

/// Render one vdev row (and its non-log/child rows) for `zpool status`.
fn push_vdev_row(out: &mut String, pool_name: &str, nv: &Nvlist, depth: usize, namewidth: usize) {
    let type_ = nv.get_string("type").unwrap_or("").to_string();
    if type_ == "indirect" {
        return;
    }
    let state = vdev_state_to_name(vdev_stat(nv, VS_STATE), vdev_stat(nv, VS_AUX));
    let name = vdev_name(pool_name, nv);
    let read = zfs_nicenum(vdev_stat(nv, VS_READ_ERRORS));
    let write = zfs_nicenum(vdev_stat(nv, VS_WRITE_ERRORS));
    let cksum = zfs_nicenum(vdev_stat(nv, VS_CHECKSUM_ERRORS));

    let rest = namewidth.saturating_sub(depth);
    out.push_str(&format!(
        "\t{}{:<rest$}  {state:<8} {read:>5} {write:>5} {cksum:>5}",
        " ".repeat(depth),
        name,
    ));

    if let Some(np) = nv.get_u64("not_present") {
        if np != 0 {
            if let Some(path) = nv.get_string("path") {
                out.push_str(&format!("  was {path}"));
            }
        }
    } else if let Some(aux) = vdev_aux_text(vdev_stat(nv, VS_AUX)) {
        out.push_str(&format!("  {aux}"));
    }
    out.push('\n');

    if let Some(children) = nv.get_nvlist_array("children") {
        for child in children {
            // C `print_status_config` skips children with *non-zero*
            // `is_log`/`is_hole` values; the keys exist with value 0 on
            // ordinary vdevs, so test the value, not the presence.
            if child.get_u64("is_log").unwrap_or(0) != 0
                || child.get_u64("is_hole").unwrap_or(0) != 0
            {
                continue;
            }
            if child.contains("allocation_bias") {
                continue;
            }
            push_vdev_row(out, pool_name, child, depth + 2, namewidth);
        }
    }
}

/// `SPA_VERSION_FEATURES` (`include/sys/fs/zfs.h`): the first pool version
/// that supports the pool-features mechanism.
const SPA_VERSION_FEATURES: u64 = 5000;

/// Number of pool features this ZFS build registers and can enable via
/// `zpool upgrade` (all registered features except the one flagged
/// `ZFEATURE_FLAG_NO_UPGRADE`). See the `zfeature_register()` calls in
/// `module/zcommon/zfeature_common.c`. A feature-capable pool whose
/// `ZPOOL_CONFIG_FEATURE_STATS` holds fewer than this is missing at least one
/// requested feature — the C `ZPOOL_STATUS_FEAT_DISABLED` reason.
const ZPOOL_FEATURE_STATS_REQUIRED: usize = 47;

/// True when the pool triggers the C `ZPOOL_STATUS_FEAT_DISABLED` reason, i.e.
/// it is feature-capable (`version >= SPA_VERSION_FEATURES`) yet has at least
/// one requested feature not enabled. `zpool status` prints a `status:` /
/// `action:` block in that case; a fully upgraded pool (every registered
/// feature enabled) or a pre-features pool does not.
///
/// Mirrors `check_status()` in `lib/libzfs/libzfs_status.c`: with the default
/// `compatibility` (`off` → all features requested), the reason fires when a
/// module-supported, upgradable feature is absent from
/// `ZPOOL_CONFIG_FEATURE_STATS`.
fn has_disabled_feature(config: &Nvlist) -> bool {
    let version = config.get_u64("version").unwrap_or(0);
    if version < SPA_VERSION_FEATURES {
        return false;
    }
    match config.get_nvlist("feature_stats") {
        // Fewer enabled features than the build requires means at least one
        // requested feature is not enabled.
        Some(fs) => fs.len() < ZPOOL_FEATURE_STATS_REQUIRED,
        // Feature-capable but no `feature_stats` at all: nothing is enabled.
        None => true,
    }
}

/// Renders the full `zpool status <name>` text block for one pool (without a
/// leading blank line). Byte-for-byte compatible with `zpool status` for the
/// plain, non-verbose, non-tty case.
pub fn render_pool_status(status: &PoolStatus) -> String {
    let config = &status.config;
    let pool_name = config
        .get_string("name")
        .unwrap_or(&status.name)
        .to_string();
    let nvroot = match config.get_nvlist("vdev_tree") {
        Some(r) => r,
        None => return String::new(),
    };

    let root_state = vdev_stat(nvroot, VS_STATE);
    let root_aux = vdev_stat(nvroot, VS_AUX);
    let pool_state = config.get_u64("state").unwrap_or(0);
    let health = pool_status_str(pool_state, root_state, root_aux);

    let namewidth = core::cmp::max(10, max_width(&pool_name, nvroot, 0));

    let mut out = String::new();
    out.push_str(&format!("  pool: {pool_name}\n"));
    out.push_str(&format!(" state: {health}\n"));
    if has_disabled_feature(&status.config) {
        // C `zpool status` `ZPOOL_STATUS_FEAT_DISABLED` reason + action.
        out.push_str(
            "status: Some supported and requested features are not enabled on the pool.\n",
        );
        out.push_str("\tThe pool can still be used, but some features are unavailable.\n");
        out.push_str("action: Enable all features using 'zpool upgrade'. Once this is done,\n");
        out.push_str("\tthe pool may no longer be accessible by software that does not support\n");
        out.push_str("\tthe features. See zpool-features(7) for details.\n");
    }
    out.push_str("config:\n\n");
    out.push('\t');
    out.push_str(&format!(
        "{nm:<width$}  {state:<8} {read:>5} {write:>5} {cksum:>5}",
        nm = "NAME",
        state = "STATE",
        read = "READ",
        write = "WRITE",
        cksum = "CKSUM",
        width = namewidth,
    ));
    out.push('\n');
    push_vdev_row(&mut out, &pool_name, nvroot, 0, namewidth);

    if let Some(nerr) = config.get_u64("error_count") {
        out.push('\n');
        if nerr == 0 {
            out.push_str("errors: No known data errors\n");
        } else {
            out.push_str(&format!(
                "errors: {nerr} data errors, use \"-v\" for a list\n"
            ));
        }
    }
    out
}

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
        assert_eq!(VS_TIMESTAMP, 0);
        assert_eq!(VS_STATE, 1);
        assert_eq!(VS_AUX, 2);
        assert_eq!(VS_READ_ERRORS, 20);
        assert_eq!(VS_WRITE_ERRORS, 21);
        assert_eq!(VS_CHECKSUM_ERRORS, 22);
        assert_eq!(VS_SLOW_IOS, 34);
    }

    #[test]
    fn test_vdev_state_to_name() {
        assert_eq!(
            vdev_state_to_name(VDEV_STATE_HEALTHY, VDEV_AUX_NONE),
            "ONLINE"
        );
        assert_eq!(
            vdev_state_to_name(VDEV_STATE_OFFLINE, VDEV_AUX_NONE),
            "OFFLINE"
        );
        assert_eq!(
            vdev_state_to_name(VDEV_STATE_CANT_OPEN, VDEV_AUX_CORRUPT_DATA),
            "FAULTED"
        );
        assert_eq!(
            vdev_state_to_name(VDEV_STATE_CANT_OPEN, VDEV_AUX_SPLIT_POOL),
            "SPLIT"
        );
        assert_eq!(
            vdev_state_to_name(VDEV_STATE_CANT_OPEN, VDEV_AUX_OPEN_FAILED),
            "UNAVAIL"
        );
        assert_eq!(vdev_state_to_name(VDEV_STATE_UNKNOWN, 0), "UNKNOWN");
    }

    #[test]
    fn test_pool_status_str() {
        // Healthy root vdev, active pool -> ONLINE.
        assert_eq!(
            pool_status_str(0, VDEV_STATE_HEALTHY, VDEV_AUX_NONE),
            "ONLINE"
        );
        // UNAVAIL pool (state 1) -> FAULTED regardless of vdev.
        assert_eq!(
            pool_status_str(1, VDEV_STATE_HEALTHY, VDEV_AUX_NONE),
            "FAULTED"
        );
    }

    #[test]
    fn test_vdev_aux_text() {
        assert_eq!(vdev_aux_text(VDEV_AUX_NONE), None);
        assert_eq!(vdev_aux_text(VDEV_AUX_OPEN_FAILED), Some("cannot open"));
        assert_eq!(
            vdev_aux_text(VDEV_AUX_IO_FAILURE),
            Some("experienced I/O failures")
        );
        // Unknown aux falls back to the default.
        assert_eq!(vdev_aux_text(99), Some("corrupted data"));
    }

    #[test]
    fn test_vdev_name() {
        use oxidefs_nvpair::Nvlist;
        // Root vdev -> pool name.
        let mut root = Nvlist::new();
        root.set_string("type", "root");
        assert_eq!(vdev_name("tank", &root), "tank");

        // File vdev with a path -> full path.
        let mut file = Nvlist::new();
        file.set_string("type", "file");
        file.set_string("path", "/tmp/tank.img");
        assert_eq!(vdev_name("tank", &file), "/tmp/tank.img");

        // Disk vdev -> basename only.
        let mut disk = Nvlist::new();
        disk.set_string("type", "disk");
        disk.set_string("path", "/dev/disk/by-id/scsi-0X");
        assert_eq!(vdev_name("tank", &disk), "scsi-0X");
    }

    #[test]
    fn test_pool_scan_stat_indices() {
        assert_eq!(PSS_FUNC, 0);
        assert_eq!(PSS_STATE, 1);
        assert_eq!(PSS_ERRORS, 8);
        assert_eq!(PSS_PROCESSED, 7);
    }
}
