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
    let base = if type_ == "raidz" || type_ == "draid" {
        // C `zpool status` labels a parity top by its kind + parity level
        // (a RAID-Z's `raidz<nparity>`, a DRAID's `draid<nparity>` — the
        // label carries the parity count, not the data/par split).
        if let Some(nparity) = nv.get_u64("nparity") {
            format!("{type_}{nparity}")
        } else {
            type_.clone()
        }
    } else {
        type_.clone()
    };
    // Each top-level vdev is identified by a `<type>-<id>` convention (C
    // `zpool_vdev_name` with `VDEV_NAME_TYPE_ID`, `libzfs_pool.c:4531`),
    // appending the vdev's own `id` — its sibling position in the parent's
    // children array. A vdev carrying no `id` key (e.g. a synthetic in-test
    // config) shows the bare type.
    if let Some(id) = nv.get_u64("id") {
        return format!("{base}-{id}");
    }
    base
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
fn push_vdev_row(
    out: &mut String,
    pool_name: &str,
    nv: &Nvlist,
    depth: usize,
    namewidth: usize,
    scan: Option<&[u64]>,
) {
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

    // C `zpool status` per-leaf overlay (`zpool_main.c:3124-3139`): a healthy
    // leaf vdev while the root is `DSS_SCANNING` shows `(resilvering)`
    // (resilver), `(repairing)` (scrub), or `(awaiting resilver)` — driven by
    // the leaf's `vs_scan_processed` / `vs_resilver_deferred`. These are
    // display-only suffixes, not `vdev_state_t` values (the `STATE` column
    // stays `ONLINE`); they ride on the leaf counters, which the MVP engine
    // leaves at 0 (so a real / C-read scanning pool is what triggers them).
    if let Some(scan) = scan {
        let is_leaf = nv
            .get_nvlist_array("children")
            .map_or(true, |c| c.is_empty());
        if is_leaf
            && scan_stat(Some(scan), PSS_STATE) == DSS_SCANNING
            && vdev_stat(nv, VS_STATE) == VDEV_STATE_HEALTHY
        {
            if vdev_stat(nv, VS_SCAN_PROCESSED) != 0 {
                out.push_str(if scan_stat(Some(scan), PSS_FUNC) == POOL_SCAN_RESILVER {
                    "  (resilvering)"
                } else {
                    "  (repairing)"
                });
            } else if vdev_stat(nv, VS_RESILVER_DEFERRED) != 0 {
                out.push_str("  (awaiting resilver)");
            }
        }
    }

    // The vdev's DTL (the ranges written while it was out of its mirror,
    // C `vdev_dtl`): the engine folds the live unreplicated byte count in
    // per guid (`vdev_dtl_bytes`), and the row shows it (C `zpool status`
    // "unreplicated").
    if let Some(bytes) = nv.get_u64("vdev_dtl_bytes") {
        if bytes != 0 {
            out.push_str(&format!("  {} unreplicated", zfs_nicenum(bytes)));
        }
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
            // C `print_status_config` (zpool_main.c:1533-1568): top-level
            // children carrying an allocation-class `alloc_bias`
            // (`ZPOOL_CONFIG_ALLOCATION_BIAS = "alloc_bias"`, zfs.h:880) are
            // **not** printed in the main vdev tree — they are rendered in
            // the class sections below (`dedup` / `special` / `logs`),
            // `print_class_vdevs`. `is_log` children are the `log` class
            // (VDEV-6: parity-refused — the engine does not create SLOG).
            if child.get_string("alloc_bias").is_some() {
                continue;
            }
            push_vdev_row(out, pool_name, child, depth + 2, namewidth, scan);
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

/// Reads the `idx`-th element of a `scan_stats` uint64 array (0 if absent or
/// out of range) — the C `pool_scan_stat_t` surface indexed by the `PSS_*`
/// constants.
fn scan_stat(pss: Option<&[u64]>, idx: usize) -> u64 {
    pss.and_then(|a| a.get(idx)).copied().unwrap_or(0)
}

/// C `secs_to_dhms` (`zpool_main.c`): format a duration in seconds as
/// `hh:mm:ss`, or `N days hh:mm:ss` when it exceeds a day.
fn secs_to_dhms(total: u64) -> String {
    let days = total / 60 / 60 / 24;
    let hours = (total / 60 / 60) % 24;
    let mins = (total / 60) % 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days} days {hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{hours:02}:{mins:02}:{secs:02}")
    }
}

/// C `ctime(&t)` (`zpool_main.c` uses it for the `scan:` block timestamps):
/// `Www Mmm dd hh:mm:ss yyyy\n`, using the system-local epoch (UTC here, as
/// the `zpool`/`opool` parity fixtures are captured in a fixed timezone).
///
/// Pure `no_std` (Howard Hinnant's `civil_from_days` over the unix epoch).
fn fmt_ctime(unix: u64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days = unix / 86400;
    let secs_of_day = unix % 86400;
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;

    // 1970-01-01 was a Thursday (tm_wday 4); the index is `(days + 4) % 7`.
    let weekday = WEEKDAYS[((days + 4) % 7) as usize];

    // civil_from_days (days since 1970-01-01 → y/m/d).
    let z = (days as i64).wrapping_add(719468);
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = yoe + era * 400 + (if month <= 2 { 1 } else { 0 });

    format!(
        "{weekday} {mon} {day:2} {hh:02}:{mm:02}:{ss:02} {year}\n",
        weekday = weekday,
        mon = MONTHS[month as usize - 1],
        day = day,
        hh = hh,
        mm = mm,
        ss = ss,
        year = year,
    )
}

/// Render the C `zpool status` `scan:` block (C `print_scan_scrub_resilver_status`) for
/// the `scan_stats` array, or nothing when there is no scan (C prints no block
/// when `ZPOOL_CONFIG_SCAN_STATS` is absent).
///
/// The terminal cases (`DSS_FINISHED` / `DSS_CANCELED`) are byte-for-byte
/// faithful to C. The in-progress case mirrors C's structure using the fields
/// the engine tracks; the per-pass rate/estimate lines are omitted (the MVP is
/// single-pass and the `no_std` renderer has no pass clock to derive a rate).
fn render_scan_block(out: &mut String, pss: Option<&[u64]>) {
    let Some(pss) = pss else {
        return;
    };
    let func = scan_stat(Some(pss), PSS_FUNC);
    let state = scan_stat(Some(pss), PSS_STATE);
    let start = scan_stat(Some(pss), PSS_START_TIME);
    let end = scan_stat(Some(pss), PSS_END_TIME);
    let to_examine = scan_stat(Some(pss), PSS_TO_EXAMINE);
    let examined = scan_stat(Some(pss), PSS_EXAMINED);
    let skipped = scan_stat(Some(pss), PSS_SKIPPED);
    let processed = scan_stat(Some(pss), PSS_PROCESSED);
    let errors = scan_stat(Some(pss), PSS_ERRORS);
    let issued = scan_stat(Some(pss), PSS_ISSUED);

    // C: no scan function recorded → "none requested" (a defensive fallback;
    // the engine only emits `scan_stats` after `start_scan`).
    if func == POOL_SCAN_NONE || func >= POOL_SCAN_FUNCS {
        out.push_str("  scan: none requested\n");
        return;
    }
    let is_resilver = func == POOL_SCAN_RESILVER;

    out.push_str("  scan: ");
    match state {
        DSS_FINISHED => {
            let dur = end.saturating_sub(start);
            out.push_str(if is_resilver {
                "resilvered "
            } else {
                "scrub repaired "
            });
            out.push_str(&format!(
                "{} in {} with {} errors on {}",
                zfs_nicenum(processed),
                secs_to_dhms(dur),
                errors,
                fmt_ctime(end),
            ));
        }
        DSS_CANCELED => {
            out.push_str(if is_resilver {
                "resilver canceled on "
            } else {
                "scrub canceled on "
            });
            out.push_str(&fmt_ctime(end));
        }
        _ => {
            // DSS_SCANNING / DSS_ERRORSCRUBBING — in progress.
            out.push_str(if is_resilver {
                "resilver in progress since "
            } else {
                "scrub in progress since "
            });
            out.push_str(&fmt_ctime(start));

            let total_i = to_examine.saturating_sub(skipped);
            let pct = if total_i > 0 {
                (issued as f64 / total_i as f64) * 100.0
            } else {
                0.0
            };
            out.push('\t');
            out.push_str(&format!(
                "{} / {} scanned, {} / {} issued",
                zfs_nicenum(examined),
                zfs_nicenum(to_examine),
                zfs_nicenum(issued),
                zfs_nicenum(total_i),
            ));
            out.push('\n');
            out.push('\t');
            out.push_str(&format!(
                "{} {done}, {:.2}% done, no estimated completion time",
                zfs_nicenum(processed),
                pct,
                done = if is_resilver {
                    "resilvered"
                } else {
                    "repaired"
                },
            ));
            // In-progress has no trailing `\n` of its own (unlike the
            // terminal cases, whose `ctime()` already ends in one).
            out.push('\n');
        }
    }
}

/// Render just the C `zpool status` `scan:` block for a pool — empty when the
/// config carries no `scan_stats` (C prints no block when the scan key is
/// absent). The standalone surface for the CLI's `scrub -s` (C `zpool scrub -s`).
#[must_use]
pub fn render_scan_status(status: &PoolStatus) -> String {
    let mut out = String::new();
    render_scan_block(&mut out, status.config.get_u64_array("scan_stats"));
    out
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
    // C prints the `scan:` block here (after `state:` / status reason, before
    // `config:`) when the config carries `scan_stats` (K7-8). The same array
    // drives the per-leaf `(resilvering)/(repairing)` overlay below.
    let scan = config.get_u64_array("scan_stats");
    render_scan_block(&mut out, scan);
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
    push_vdev_row(&mut out, &pool_name, nvroot, 0, namewidth, scan);

    // C `zpool status` `special` section (zpool_main.c:1562-1568:
    // `zfs_special_devs(nvroot, VDEV_ALLOC_BIAS_SPECIAL)` →
    // `print_class_vdevs(zhp, "special", nvroot, 0, ...)`): the top-level
    // children whose `alloc_bias` is `"special"` are excluded from the main
    // vdev tree (above) and printed under a `special` heading at the same
    // indent, with their children recursed (a single leaf in the MVP shape).
    // C order: main tree → `special` → `spares`.
    if let Some(children) = nvroot.get_nvlist_array("children") {
        let special: Vec<&Nvlist> = children
            .iter()
            .filter(|c| {
                c.get_string("alloc_bias").map_or(false, |b| b == "special")
                    && c.get_u64("is_log").unwrap_or(0) == 0
            })
            .collect();
        if !special.is_empty() {
            out.push('\n');
            out.push_str("\tspecial\n");
            for sp in special {
                push_vdev_row(&mut out, &pool_name, sp, 2, namewidth, scan);
            }
        }
        // C `zpool status` `logs` section (zpool_main.c:1571-1580:
        // `zfs_logs(nvroot, VDEV_ALLOC_BIAS_LOG)` →
        // `print_class_vdevs(zhp, "logs", nvroot, 0, ...)`): the top-level
        // children whose `is_log` is 1 (C `zfs_logs` filters on
        // `ZPOOL_CONFIG_IS_LOG`) are excluded from the main vdev tree and
        // printed under a `logs` heading at the same indent, with their
        // children recursed (a single leaf in the MVP shape). C order: main
        // tree → `special` → `logs` → `spares`.
        let logs: Vec<&Nvlist> = children
            .iter()
            .filter(|c| c.get_u64("is_log").unwrap_or(0) != 0)
            .collect();
        if !logs.is_empty() {
            out.push('\n');
            out.push_str("\tlogs\n");
            for lg in logs {
                push_vdev_row(&mut out, &pool_name, lg, 2, namewidth, scan);
            }
        }
    }

    // C `zpool status` `spares:` section (zpool_main.c:1615-1630): the
    // `spares` nvlist array on the `vdev_tree` root. Each entry renders at
    // depth 2 with the C spare-state rule (zpool_main.c:2904-2910: `INUSE`
    // for `vs_aux == VDEV_AUX_SPARED`, `AVAIL` for a healthy spare). The
    // error columns are **suppressed** for spares (zpool_main.c:2928).
    if let Some(arr) = nvroot.get_nvlist_array("spares") {
        if !arr.is_empty() {
            out.push('\n');
            out.push_str("\tspares\n");
            for spare in arr {
                let name = vdev_name(&pool_name, spare);
                let state = if vdev_stat(spare, VS_AUX) == VDEV_AUX_SPARED {
                    "INUSE"
                } else if vdev_stat(spare, VS_STATE) == VDEV_STATE_HEALTHY {
                    "AVAIL"
                } else {
                    vdev_state_to_name(vdev_stat(spare, VS_STATE), vdev_stat(spare, VS_AUX))
                };
                out.push_str(&format!(
                    "\t  {name:<width$}  {state:<8}\n",
                    width = namewidth.saturating_sub(2)
                ));
            }
        }
    }

    // C `zpool status` `cache:` section (zpool_main.c:7262-7278,
    // `print_l2cache` zpool_main.c:10433): the `l2cache` nvlist array on
    // the `vdev_tree` root (C `spa_add_l2cache`, spa.c:6746). Each entry
    // renders at depth 2 with the C cache-state rule (a healthy, registered
    // cache device is `ONLINE`); the error columns are suppressed (C
    // suppresses the per-vdev error columns for cache devices,
    // zpool_main.c:10447).
    if let Some(arr) = nvroot.get_nvlist_array("l2cache") {
        if !arr.is_empty() {
            out.push('\n');
            out.push_str("\tcache\n");
            for c in arr {
                let name = vdev_name(&pool_name, c);
                let state =
                    vdev_state_to_name(vdev_stat(c, VS_STATE), vdev_stat(c, VS_AUX));
                out.push_str(&format!(
                    "\t  {name:<width$}  {state:<8}\n",
                    width = namewidth.saturating_sub(2)
                ));
            }
        }
    }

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
    fn vdev_name_type_id_suffix() {
        use oxidefs_nvpair::Nvlist;
        // A path-less internal vdev with an `id` key -> `<type>-<id>`
        // (C `zpool_vdev_name` `VDEV_NAME_TYPE_ID`, `libzfs_pool.c:4531`).
        let mut mirror = Nvlist::new();
        mirror.set_string("type", "mirror");
        mirror.set_u64("id", 0);
        assert_eq!(vdev_name("tank", &mirror), "mirror-0");

        let mut mirror1 = Nvlist::new();
        mirror1.set_string("type", "mirror");
        mirror1.set_u64("id", 1);
        assert_eq!(vdev_name("tank", &mirror1), "mirror-1");

        // raidz carries the parity level **then** the id.
        let mut raidz = Nvlist::new();
        raidz.set_string("type", "raidz");
        raidz.set_u64("nparity", 2);
        raidz.set_u64("id", 0);
        assert_eq!(vdev_name("tank", &raidz), "raidz2-0");

        // A vdev with no `id` key keeps the bare type (back-compat with the
        // synthetic in-test configs above).
        let mut bare = Nvlist::new();
        bare.set_string("type", "mirror");
        assert_eq!(vdev_name("tank", &bare), "mirror");
    }

    /// K7-6: the `replacing` composite (mirror alias, C `vdev_mirror.c:997`
    /// `vdev_replacing_ops`) renders like any other path-less internal vdev:
    /// `<type>-<id>` (C `zpool_vdev_name` `VDEV_NAME_TYPE_ID`) — the
    /// renderer is generic on the `type` key, so the `replacing` node the
    /// K7-6 import path now accepts names itself `replacing-<id>` in
    /// `zpool status`.
    #[test]
    fn vdev_name_replacing_node_is_type_id() {
        let mut replacing = Nvlist::new();
        replacing.set_string("type", "replacing");
        replacing.set_u64("id", 0);
        assert_eq!(vdev_name("tank", &replacing), "replacing-0");

        let mut replacing1 = Nvlist::new();
        replacing1.set_string("type", "replacing");
        replacing1.set_u64("id", 1);
        assert_eq!(vdev_name("tank", &replacing1), "replacing-1");
    }

    /// A pool whose top is a `replacing` node (the K7-6 import shape:
    /// `replacing { disk, mirror { disk } }`) renders the top as
    /// `replacing-0` with both legs beneath it — no kind-specific renderer
    /// branch is needed (the rows are generic on `type`).
    #[test]
    fn render_pool_status_replacing_top() {
        let mut d0 = Nvlist::new();
        d0.set_string("type", "disk");
        d0.set_string("path", "/dev/da0");
        d0.set_u64_array("vdev_stats", &healthy_stats());

        let mut d1 = Nvlist::new();
        d1.set_string("type", "disk");
        d1.set_string("path", "/dev/da1");
        d1.set_u64_array("vdev_stats", &healthy_stats());

        let mut inner = Nvlist::new();
        inner.set_string("type", "mirror");
        inner.set_u64("id", 1);
        inner.set_u64_array("vdev_stats", &healthy_stats());
        inner.set_nvlist_array("children", vec![d1]);

        let mut top = Nvlist::new();
        top.set_string("type", "replacing");
        top.set_u64("id", 0);
        top.set_u64_array("vdev_stats", &healthy_stats());
        top.set_nvlist_array("children", vec![d0, inner]);

        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_u64_array("vdev_stats", &healthy_stats());
        root.set_nvlist_array("children", vec![top]);

        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_nvlist("vdev_tree", root);
        config.set_u64("error_count", 0);
        let status = PoolStatus {
            name: "tank".to_string(),
            config,
            props: Nvlist::new(),
            cookie: 0,
        };

        let out = render_pool_status(&status);
        assert!(
            out.contains("replacing-0"),
            "the `replacing` top must render as `replacing-0`; got:\n{out}"
        );
        assert!(
            out.contains("mirror-1"),
            "the inner mirror must render as `mirror-1`; got:\n{out}"
        );
        assert!(
            out.contains("da0"),
            "the outer leg must render; got:\n{out}"
        );
        assert!(
            out.contains("da1"),
            "the inner leg must render; got:\n{out}"
        );
    }

    /// A pool with a `special` top (C `zpool status` `special` section,
    /// zpool_main.c:1562-1568): the special top is a root child whose
    /// `alloc_bias` is `"special"`, excluded from the main vdev tree and
    /// rendered under the `special` heading, before the `spares` section.
    #[test]
    fn render_pool_status_special_section() {
        let mut datatop = Nvlist::new();
        datatop.set_string("type", "disk");
        datatop.set_string("path", "/dev/da1");
        datatop.set_u64("id", 0);
        datatop.set_u64_array("vdev_stats", &healthy_stats());
        // The data top is a single-disk pool (its own top) — no children.

        let mut spec = Nvlist::new();
        spec.set_string("type", "disk");
        spec.set_string("path", "/dev/da2");
        spec.set_string("alloc_bias", "special");
        spec.set_u64("id", 1);
        spec.set_u64_array("vdev_stats", &healthy_stats());
        // The special top is a single leaf (its own top, the MVP shape).

        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_u64_array("vdev_stats", &healthy_stats());
        root.set_nvlist_array("children", vec![datatop, spec]);

        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_nvlist("vdev_tree", root);
        config.set_u64("error_count", 0);
        let status = PoolStatus {
            name: "tank".to_string(),
            config,
            props: Nvlist::new(),
            cookie: 0,
        };

        let out = render_pool_status(&status);
        assert!(
            out.contains("special"),
            "the `special` heading must render; got:\n{out}"
        );
        assert!(
            out.contains("da2"),
            "the special leg must render; got:\n{out}"
        );
        assert!(
            out.contains("da1"),
            "the data leg must render in the main tree; got:\n{out}"
        );
        // C order: the `special` section precedes the `errors:` line.
        let special_at = out.find("special").unwrap();
        let errors_at = out.find("errors:").unwrap();
        assert!(
            special_at < errors_at,
            "the `special` section must precede the `errors:` line; got:\n{out}"
        );
        // The special top must NOT also appear in the main tree (the skip in
        // `push_vdev_row`): the leg path `da2` appears exactly once.
        assert_eq!(
            out.matches("da2").count(),
            1,
            "the special leg must appear exactly once (the `special` section); got:\n{out}"
        );
    }

    // ── O2: `zpool status` `FEAT_DISABLED` gate ─────────────────────────

    /// A feature-capable (`version == 5000`) `tank` pool with a given
    /// `feature_stats` (or none) — the C `ZPOOL_CONFIG_FEATURE_STATS` surface
    /// consumed by `has_disabled_feature`.
    fn features_pool(feature_stats: Option<Nvlist>) -> PoolStatus {
        let mut leaf = Nvlist::new();
        leaf.set_string("type", "disk");
        leaf.set_string("path", "/dev/da0");
        let mut top = Nvlist::new();
        top.set_string("type", "mirror");
        top.set_u64("id", 0);
        top.set_nvlist_array("children", vec![leaf]);
        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_nvlist_array("children", vec![top]);
        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_u64("version", 5000);
        config.set_nvlist("vdev_tree", root);
        if let Some(fs) = feature_stats {
            config.set_nvlist("feature_stats", fs);
        }
        PoolStatus {
            name: "tank".to_string(),
            config,
            props: Nvlist::new(),
            cookie: 0,
        }
    }

    /// A 47-entry `feature_stats` (a healthy, fully-enabled pool).
    fn full_feature_stats() -> Nvlist {
        let mut fs = Nvlist::new();
        for i in 0..47 {
            fs.set_u64(&format!("org.zfsonlinux:feature-{i}"), 0);
        }
        fs
    }

    #[test]
    fn o2_full_feature_stats_hides_feat_disabled_block() {
        let out = render_pool_status(&features_pool(Some(full_feature_stats())));
        assert!(
            !out.contains("status: Some supported and requested features"),
            "a healthy 47-feature pool must not print the FEAT_DISABLED block;\ngot:\n{out}"
        );
    }

    #[test]
    fn o2_absent_feature_stats_shows_feat_disabled_block() {
        let out = render_pool_status(&features_pool(None));
        assert!(
            out.contains("status: Some supported and requested features"),
            "a feature-capable pool with no `feature_stats` must print the block;\ngot:\n{out}"
        );
    }

    #[test]
    fn o2_partial_feature_stats_shows_feat_disabled_block() {
        let mut fs = Nvlist::new();
        fs.set_u64("org.zfsonlinux:one", 0);
        let out = render_pool_status(&features_pool(Some(fs)));
        assert!(
            out.contains("status: Some supported and requested features"),
            "a feature-capable pool with <47 features must print the block;\ngot:\n{out}"
        );
    }

    #[test]
    fn test_pool_scan_stat_indices() {
        assert_eq!(PSS_FUNC, 0);
        assert_eq!(PSS_STATE, 1);
        assert_eq!(PSS_ERRORS, 8);
        assert_eq!(PSS_PROCESSED, 7);
    }

    // ── K7-8: `zpool status` scan-block rendering ──────────────────────

    fn healthy_stats() -> Vec<u64> {
        let mut vs = vec![0u64; 35];
        vs[VS_STATE] = VDEV_STATE_HEALTHY;
        vs[VS_AUX] = VDEV_AUX_NONE;
        vs
    }

    /// A minimal healthy `tank` pool, optionally carrying a `scan_stats`
    /// array (the C `ZPOOL_CONFIG_SCAN_STATS` surface).
    fn pool_status_with_scan(scan: Option<Vec<u64>>) -> PoolStatus {
        let mut leaf = Nvlist::new();
        leaf.set_string("type", "disk");
        leaf.set_string("path", "/dev/da0");
        leaf.set_u64_array("vdev_stats", &healthy_stats());

        let mut top = Nvlist::new();
        top.set_string("type", "mirror");
        top.set_u64_array("vdev_stats", &healthy_stats());
        top.set_nvlist_array("children", vec![leaf]);

        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_u64_array("vdev_stats", &healthy_stats());
        root.set_nvlist_array("children", vec![top]);

        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_nvlist("vdev_tree", root);
        config.set_u64("error_count", 0);
        if let Some(scan) = scan {
            config.set_u64_array("scan_stats", &scan);
        }
        PoolStatus {
            name: "tank".to_string(),
            config,
            props: Nvlist::new(),
            cookie: 0,
        }
    }

    #[test]
    fn k78_secs_to_dhms_matches_c() {
        assert_eq!(secs_to_dhms(0), "00:00:00");
        assert_eq!(secs_to_dhms(60), "00:01:00");
        assert_eq!(secs_to_dhms(3661), "01:01:01");
        assert_eq!(secs_to_dhms(86_400), "1 days 00:00:00");
        assert_eq!(secs_to_dhms(90_061), "1 days 01:01:01");
    }

    #[test]
    fn k78_fmt_ctime_matches_c() {
        // 0 and 1e9 are the canonical `ctime` examples; 1.6e9 cross-checks
        // the civil_from_days path across a month and year boundary.
        assert_eq!(fmt_ctime(0), "Thu Jan  1 00:00:00 1970\n");
        assert_eq!(fmt_ctime(1_000_000_000), "Sun Sep  9 01:46:40 2001\n");
        assert_eq!(fmt_ctime(1_600_000_000), "Sun Sep 13 12:26:40 2020\n");
    }

    #[test]
    fn k78_no_scan_stats_prints_no_scan_block() {
        let out = render_pool_status(&pool_status_with_scan(None));
        assert!(
            !out.contains("scan:"),
            "C prints no `scan:` line when there is no `scan_stats`; got:\n{out}"
        );
    }

    // ── K7-9: `scrub -s` standalone scan-block render ──────────────────

    #[test]
    fn k79_render_scan_status_empty_when_idle() {
        // No `scan_stats` → the standalone surface renders nothing (C prints no
        // block when the scan key is absent).
        assert_eq!(render_scan_status(&pool_status_with_scan(None)), "");
    }

    #[test]
    fn k79_render_scan_status_is_just_the_scan_block() {
        let mut pss = [0u64; 15];
        pss[PSS_FUNC] = POOL_SCAN_SCRUB;
        pss[PSS_STATE] = DSS_FINISHED;
        pss[PSS_START_TIME] = 1_000_000_000;
        pss[PSS_END_TIME] = 1_000_000_060;
        pss[PSS_TO_EXAMINE] = 1_048_576;
        pss[PSS_EXAMINED] = 1_048_576;
        pss[PSS_PROCESSED] = 1024;
        pss[PSS_ERRORS] = 1;
        pss[PSS_ISSUED] = 1_048_576;
        let out = render_scan_status(&pool_status_with_scan(Some(pss.to_vec())));
        // The standalone surface is *exactly* the `scan:` line (no `pool:`/`
        // state:`/`config:` scaffolding), matching C `zpool scrub -s`.
        assert_eq!(
            out,
            "  scan: scrub repaired 1K in 00:01:00 with 1 errors on Sun Sep  9 01:47:40 2001\n"
        );
    }

    #[test]
    fn k78_render_scan_block_scanning_halfway() {
        let mut pss = [0u64; 15];
        pss[PSS_FUNC] = POOL_SCAN_SCRUB;
        pss[PSS_STATE] = DSS_SCANNING;
        pss[PSS_START_TIME] = 1_000_000_000;
        pss[PSS_TO_EXAMINE] = 1_048_576; // 1M
        pss[PSS_EXAMINED] = 524_288; // 512K
        pss[PSS_PROCESSED] = 0;
        pss[PSS_ISSUED] = 524_288;
        let out = render_pool_status(&pool_status_with_scan(Some(pss.to_vec())));
        let expected = "  scan: scrub in progress since Sun Sep  9 01:46:40 2001\n\t512K / 1M scanned, 512K / 1M issued\n\t0 repaired, 50.00% done, no estimated completion time\n";
        assert!(out.contains(expected), "missing block in:\n{out}");
    }

    #[test]
    fn k78_render_scan_block_finished_with_one_error() {
        let mut pss = [0u64; 15];
        pss[PSS_FUNC] = POOL_SCAN_SCRUB;
        pss[PSS_STATE] = DSS_FINISHED;
        pss[PSS_START_TIME] = 1_000_000_000;
        pss[PSS_END_TIME] = 1_000_000_060;
        pss[PSS_TO_EXAMINE] = 1_048_576;
        pss[PSS_EXAMINED] = 1_048_576;
        pss[PSS_PROCESSED] = 1024; // 1K
        pss[PSS_ERRORS] = 1;
        pss[PSS_ISSUED] = 1_048_576;
        let out = render_pool_status(&pool_status_with_scan(Some(pss.to_vec())));
        let expected =
            "  scan: scrub repaired 1K in 00:01:00 with 1 errors on Sun Sep  9 01:47:40 2001\n";
        assert!(out.contains(expected), "missing line in:\n{out}");
    }

    #[test]
    fn k78_render_scan_block_resilver_finished() {
        let mut pss = [0u64; 15];
        pss[PSS_FUNC] = POOL_SCAN_RESILVER;
        pss[PSS_STATE] = DSS_FINISHED;
        pss[PSS_START_TIME] = 1_000_000_000;
        pss[PSS_END_TIME] = 1_000_000_005;
        pss[PSS_TO_EXAMINE] = 2_097_152; // 2M
        pss[PSS_EXAMINED] = 2_097_152;
        pss[PSS_PROCESSED] = 2_097_152;
        pss[PSS_ERRORS] = 0;
        pss[PSS_ISSUED] = 2_097_152;
        let out = render_pool_status(&pool_status_with_scan(Some(pss.to_vec())));
        let expected =
            "  scan: resilvered 2M in 00:00:05 with 0 errors on Sun Sep  9 01:46:45 2001\n";
        assert!(out.contains(expected), "missing line in:\n{out}");
    }

    /// A pool whose root `scan_stats` is in `state` with function `func`, and
    /// whose single leaf carries `leaf_stats` — for the per-leaf
    /// `(resilvering)/(repairing)/(awaiting resilver)` overlay
    /// (C `zpool_main.c:3124-3139`). The leaf is a healthy disk under a mirror
    /// under the root, the shape a scanning single-disk pool has.
    fn scan_pool(func: u64, state: u64, leaf_stats: Vec<u64>) -> PoolStatus {
        let mut leaf = Nvlist::new();
        leaf.set_string("type", "disk");
        leaf.set_string("path", "/dev/da1");
        leaf.set_u64_array("vdev_stats", &leaf_stats);

        let mut top = Nvlist::new();
        top.set_string("type", "mirror");
        top.set_u64_array("vdev_stats", &healthy_stats());
        top.set_nvlist_array("children", vec![leaf]);

        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_u64_array("vdev_stats", &healthy_stats());
        root.set_nvlist_array("children", vec![top]);

        let mut pss = [0u64; 15];
        pss[PSS_FUNC] = func;
        pss[PSS_STATE] = state;

        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_nvlist("vdev_tree", root);
        config.set_u64("error_count", 0);
        config.set_u64_array("scan_stats", &pss);
        PoolStatus {
            name: "tank".to_string(),
            config,
            props: Nvlist::new(),
            cookie: 0,
        }
    }

    // ── K7-8: per-leaf `(resilvering)/(repairing)/(awaiting resilver)` ──

    #[test]
    fn k78_leaf_overlay_resilvering() {
        let mut vs = healthy_stats();
        vs[VS_SCAN_PROCESSED] = 4_096;
        let out = render_pool_status(&scan_pool(POOL_SCAN_RESILVER, DSS_SCANNING, vs));
        assert!(
            out.contains("  (resilvering)"),
            "missing overlay in:\n{out}"
        );
    }

    #[test]
    fn k78_leaf_overlay_repairing() {
        let mut vs = healthy_stats();
        vs[VS_SCAN_PROCESSED] = 4_096;
        let out = render_pool_status(&scan_pool(POOL_SCAN_SCRUB, DSS_SCANNING, vs));
        assert!(out.contains("  (repairing)"), "missing overlay in:\n{out}");
    }

    #[test]
    fn k78_leaf_overlay_awaiting_resilver() {
        let mut vs = healthy_stats();
        vs[VS_RESILVER_DEFERRED] = 1_024; // scan_processed still 0
        let out = render_pool_status(&scan_pool(POOL_SCAN_RESILVER, DSS_SCANNING, vs));
        assert!(
            out.contains("  (awaiting resilver)"),
            "missing overlay in:\n{out}"
        );
        assert!(
            !out.contains("(resilvering)"),
            "must not also be resilvering:\n{out}"
        );
    }

    #[test]
    fn k78_leaf_overlay_absent_when_scan_finished() {
        // A finished scan never shows the overlay (the guard requires
        // `DSS_SCANNING`), even on a healthy leaf carrying scan counters.
        let mut vs = healthy_stats();
        vs[VS_SCAN_PROCESSED] = 4_096;
        let out = render_pool_status(&scan_pool(POOL_SCAN_RESILVER, DSS_FINISHED, vs));
        assert!(
            !out.contains("(resilvering)"),
            "no overlay after finished:\n{out}"
        );
        assert!(
            !out.contains("(repairing)"),
            "no overlay after finished:\n{out}"
        );
    }

    // ── VDEV-7: per-leaf `<nicenum> unreplicated` (the DTL) ──

    /// Stamp `vdev_dtl_bytes` on `scan_pool`'s leaf (what the engine does
    /// per guid, folding the vdev's live DTL — C `vdev_dtl` — into the
    /// status nvlist).
    fn set_leaf_dtl(pool: &mut PoolStatus, bytes: u64) {
        let root = pool
            .config
            .get_nvlist("vdev_tree")
            .expect("vdev_tree")
            .clone();
        let mut top = root.get_nvlist_array("children").expect("top")[0].clone();
        let mut leaf = top.get_nvlist_array("children").expect("leaf")[0].clone();
        leaf.set_u64("vdev_dtl_bytes", bytes);
        top.set_nvlist_array("children", vec![leaf]);
        let mut root = root;
        root.set_nvlist_array("children", vec![top]);
        pool.config.set_nvlist("vdev_tree", root);
    }

    #[test]
    fn dtl_leaf_shows_unreplicated() {
        // The row shows the vdev's unreplicated (DTL) byte count
        // (C `zpool status`'s "unreplicated" — the K7 surface).
        let mut pool = scan_pool(POOL_SCAN_RESILVER, DSS_FINISHED, healthy_stats());
        set_leaf_dtl(&mut pool, 512 << 20);
        let out = render_pool_status(&pool);
        assert!(
            out.contains("  512M unreplicated"),
            "missing DTL suffix in:\n{out}"
        );
    }

    #[test]
    fn dtl_leaf_absent_when_empty_or_zero() {
        // No key at all (a healthy vdev's DTL is empty — the engine omits
        // zero DTLs): nothing is shown.
        let out = render_pool_status(&scan_pool(
            POOL_SCAN_RESILVER,
            DSS_FINISHED,
            healthy_stats(),
        ));
        assert!(
            !out.contains("unreplicated"),
            "no DTL suffix without a key:\n{out}"
        );
        // A zero DTL is likewise omitted (the renderer guards `bytes != 0`).
        let mut pool = scan_pool(POOL_SCAN_RESILVER, DSS_FINISHED, healthy_stats());
        set_leaf_dtl(&mut pool, 0);
        let out = render_pool_status(&pool);
        assert!(
            !out.contains("unreplicated"),
            "no DTL suffix for a zero DTL:\n{out}"
        );
    }
}
