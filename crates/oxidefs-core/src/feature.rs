//! # Pool-level feature table (C `zfeature_common.c`)
//!
//! The pool-level (MOS) feature registry — the Rust twin of the C
//! `zfeature_common.c` table, which in OpenZFS is a **single** table shared
//! by the kernel module *and* the userspace tools (`libzfs` validates
//! `zpool set feature@<name>` names against it in userspace).  Keeping it
//! in `oxidefs-core` (rather than the engine crate `oxidefs-zfs`) mirrors
//! that split: it is pure protocol metadata (GUIDs, descriptions, the
//! create-time refcounts, the `fi_depends` edges, the flag classification),
//! with no I/O, so both the kernel-side engine and the userspace `opool`
//! CLI / control plane resolve names against the same table.
//!
//! The per-dataset receive-path table (C `spa_feature_table`, the
//! `ZFEATURE_FLAG_PER_DATASET` half) stays in `oxidefs-zfs` — it is
//! engine-specific.
//!
//! ## no_std
//!
//! `no_std`-clean (static data and `str`/slice methods only).

/// The txg recorded in the `feature_enabled_txg` ZAP for every feature
/// enabled at pool create (the Klaras 2.4.4 fresh-pool ground truth from
/// the `refc` capture — all 42 entries read back as `4`).
pub const POOL_FEATURE_ENABLED_TXG: u64 = 4;

/// A pool-level feature's on-disk create-time state (C 2.4.4 fresh pool).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolFeature {
    /// The on-disk GUID (C `fi_guid`) — the ZAP key in all four feature ZAPs.
    pub guid: &'static str,
    /// The description (C `fi_desc`) — the `feature_descriptions` value
    /// (the C NUL-terminated byte string, NUL included when written).
    pub desc: &'static str,
    /// `true` iff `ZFEATURE_FLAG_READONLY_COMPAT` (C: the
    /// `features_for_write` ZAP); otherwise the `features_for_read` ZAP.
    pub for_write: bool,
    /// The fresh-pool refcount (C: `feature_enable_sync`'s
    /// `ACTIVATE_ON_ENABLE`-derived initial count plus the create path's
    /// increments — e.g. `enabled_txg` = 42, `spacemap_histogram` = 6).
    /// `0` = present but not activated; the entry must still exist, or the
    /// C import flags the pool with `ZPOOL_STATUS_FEAT_DISABLED` ("Some
    /// supported and requested features are not enabled on the pool").
    pub refcount: u64,
    /// Present in the `feature_enabled_txg` ZAP (C `feature_enable_sync`:
    /// every feature enabled *after* `enabled_txg` gains an entry; the five
    /// registered before it do not).
    pub enabled_txg: bool,
    /// `true` iff `ZFEATURE_FLAG_ACTIVATE_ON_ENABLE` (C `zfeature_common.h`):
    /// `feature_enable_sync`'s initial refcount is `1`, else `0`.
    pub activate_on_enable: bool,
    /// The C `fi_depends` list, in C listed order — each is enabled
    /// (recursively) before the feature itself on the enablement path
    /// (C `feature_enable_sync`'s `fi_depends` loop, zfeature.c:357).
    pub depends: &'static [&'static str],
    /// `true` iff `ZFEATURE_FLAG_NO_UPGRADE` (C `zfeature_common.h`):
    /// `zpool upgrade` skips this feature (it is never auto-enabled).
    pub no_upgrade: bool,
}

/// The dependency GUIDs, inlined in the table's `depends` lists (C
/// `fi_depends`): the well-known ones, spelled out once for readability.
const EXTENSIBLE_DATASET: &str = "com.delphix:extensible_dataset";
const BOOKMARKS: &str = "com.delphix:bookmarks";
const BOOKMARK_V2: &str = "com.datto:bookmark_v2";
const ENABLED_TXG: &str = "com.delphix:enabled_txg";
const SPACEMAP_V2: &str = "com.delphix:spacemap_v2";
const DEVICE_REMOVAL: &str = "com.delphix:device_removal";
const REDACTION_BOOKMARKS: &str = "com.delphix:redaction_bookmarks";
const LARGE_BLOCKS: &str = "org.open-zfs:large_blocks";

// C `include/zfeature_common.h` `zfeature_uname()`.

/// A pool feature's user-facing name (C `zfeature_uname`: the GUID suffix
/// after its `:` — e.g. `com.delphix:bookmarks` → `bookmarks`).
#[must_use]
pub fn feature_uname(guid: &str) -> &str {
    guid.rsplit(':').next().unwrap_or(guid)
}

/// Look up a pool feature by its user-facing name (C `zpool set
/// feature@<name>=…` / `zpool get feature@<name>`'s name → feature
/// resolution, `zpool_set_feature`), or `None` when the name is not in the
/// table. Accepts the GUID itself, too.
#[must_use]
pub fn feature_by_name(name: &str) -> Option<&'static PoolFeature> {
    POOL_FEATURES
        .iter()
        .find(|f| f.guid == name || feature_uname(f.guid) == name)
}

/// The 47-feature table (C `zpool_feature_init`, `zfeature_common.c`), in
/// C registration order — the exact set a Klaras 2.4.4 `zpool create`
/// stamps into the four MOS feature ZAPs (the `refc` capture is the ground
/// truth for the refcounts and the enabled-txg membership).
pub const POOL_FEATURES: &[PoolFeature] = &[
    PoolFeature { guid: "com.delphix:async_destroy", desc: "Destroy filesystems asynchronously.", for_write: true, refcount: 0, enabled_txg: false, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:empty_bpobj", desc: "Snapshots use less space.", for_write: true, refcount: 0, enabled_txg: false, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.illumos:lz4_compress", desc: "LZ4 compression algorithm support.", for_write: false, refcount: 1, enabled_txg: false, activate_on_enable: true, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.joyent:multi_vdev_crash_dump", desc: "Crash dumps to multiple vdev pools.", for_write: false, refcount: 0, enabled_txg: false, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:spacemap_histogram", desc: "Spacemaps maintain space histograms.", for_write: true, refcount: 6, enabled_txg: false, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:enabled_txg", desc: "Record txg at which a feature is enabled", for_write: true, refcount: 42, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:hole_birth", desc: "Retain hole birth txg for more precise zfs send", for_write: false, refcount: 1, enabled_txg: true, activate_on_enable: true, depends: &[ENABLED_TXG], no_upgrade: false },
    PoolFeature { guid: "com.delphix:zpool_checkpoint", desc: "Pool state can be checkpointed, allowing rewind later.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:spacemap_v2", desc: "Space maps representing large segments are more efficient.", for_write: true, refcount: 1, enabled_txg: true, activate_on_enable: true, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:extensible_dataset", desc: "Enhanced dataset functionality, used by other features.", for_write: false, refcount: 1, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:bookmarks", desc: "\"zfs bookmark\" command", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.joyent:filesystem_limits", desc: "Filesystem and snapshot limits.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.delphix:embedded_data", desc: "Blocks which compress very well use even less space.", for_write: false, refcount: 1, enabled_txg: true, activate_on_enable: true, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:livelist", desc: "Improved clone deletion performance.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.delphix:log_spacemap", desc: "Log metaslab changes on a single spacemap and flush them periodically.", for_write: true, refcount: 1, enabled_txg: true, activate_on_enable: false, depends: &[SPACEMAP_V2], no_upgrade: false },
    PoolFeature { guid: "org.open-zfs:large_blocks", desc: "Support for blocks larger than 128KB.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.zfsonlinux:large_dnode", desc: "Variable on-disk size of dnodes.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.illumos:sha512", desc: "SHA-512/256 hash algorithm.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.illumos:skein", desc: "Skein hash algorithm.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.illumos:edonr", desc: "Edon-R hash algorithm.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.delphix:redaction_bookmarks", desc: "Support for bookmarks which store redaction lists for zfs redacted send/recv.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[BOOKMARK_V2, EXTENSIBLE_DATASET, BOOKMARKS], no_upgrade: false },
    PoolFeature { guid: "com.delphix:redacted_datasets", desc: "Support for redacted datasets, produced by receiving a redacted zfs send stream.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.delphix:bookmark_written", desc: "Additional accounting, enabling the written#<bookmark> property (space written since a bookmark), and estimates of send stream sizes for incrementals from bookmarks.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[BOOKMARK_V2, EXTENSIBLE_DATASET, BOOKMARKS], no_upgrade: false },
    PoolFeature { guid: "com.delphix:device_removal", desc: "Top-level vdevs can be removed, reducing logical pool size.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:obsolete_counts", desc: "Reduce memory used by removed devices when their blocks are freed or remapped.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET, DEVICE_REMOVAL], no_upgrade: false },
    PoolFeature { guid: "org.zfsonlinux:userobj_accounting", desc: "User/Group object accounting.", for_write: true, refcount: 1, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.datto:bookmark_v2", desc: "Support for larger bookmarks", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET, BOOKMARKS], no_upgrade: false },
    PoolFeature { guid: "com.datto:encryption", desc: "Support for dataset level encryption", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET, BOOKMARK_V2], no_upgrade: false },
    PoolFeature { guid: "org.zfsonlinux:project_quota", desc: "space/object accounting based on project ID.", for_write: true, refcount: 1, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.zfsonlinux:allocation_classes", desc: "Support for separate allocation classes.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.datto:resilver_defer", desc: "Support for deferring new resilvers when one is already running.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.openzfs:device_rebuild", desc: "Support for sequential mirror/dRAID device rebuilds", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.freebsd:zstd_compress", desc: "zstd compression algorithm support.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "org.openzfs:draid", desc: "Support for distributed spare RAID", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.openzfs:zilsaxattr", desc: "Support for xattr=sa extended attribute logging in ZIL.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.delphix:head_errlog", desc: "Support for per-dataset on-disk error logs.", for_write: false, refcount: 1, enabled_txg: true, activate_on_enable: true, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.openzfs:blake3", desc: "BLAKE3 hash algorithm.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.fudosecurity:block_cloning", desc: "Support for block cloning via Block Reference Table.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.truenas:block_cloning_endian", desc: "Fixes BRT ZAP endianness on new pools.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.klarasystems:vdev_zaps_v2", desc: "Support for root vdev ZAP.", for_write: false, refcount: 1, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.delphix:redaction_list_spill", desc: "Support for increased number of redaction_snapshot arguments in zfs redact.", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[REDACTION_BOOKMARKS], no_upgrade: false },
    PoolFeature { guid: "org.openzfs:raidz_expansion", desc: "Support for raidz expansion", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "com.klarasystems:fast_dedup", desc: "Support for advanced deduplication", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: false },
    PoolFeature { guid: "org.zfsonlinux:longname", desc: "support filename up to 1024 bytes", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
    PoolFeature { guid: "com.klarasystems:large_microzap", desc: "Support for microzaps larger than 128KB.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET, LARGE_BLOCKS], no_upgrade: false },
    PoolFeature { guid: "com.klarasystems:dynamic_gang_header", desc: "Support for dynamically sized gang headers", for_write: false, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[], no_upgrade: true },
    PoolFeature { guid: "com.truenas:physical_rewrite", desc: "Support for preserving logical birth time during rewrite.", for_write: true, refcount: 0, enabled_txg: true, activate_on_enable: false, depends: &[EXTENSIBLE_DATASET], no_upgrade: false },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_table_matches_the_c_2_4_4_fresh_pool() {
        // 47 features: 25 for_read + 22 for_write (C
        // `ZFEATURE_FLAG_READONLY_COMPAT` classification).
        assert_eq!(POOL_FEATURES.len(), 47);
        let for_read = POOL_FEATURES.iter().filter(|f| !f.for_write).count();
        let for_write = POOL_FEATURES.iter().filter(|f| f.for_write).count();
        assert_eq!(for_read, 25, "features_for_read must carry 25 entries");
        assert_eq!(for_write, 22, "features_for_write must carry 22 entries");

        // 42 entries in `feature_enabled_txg` (the five registered before
        // `enabled_txg` are absent) — all with the capture's txg value.
        let et = POOL_FEATURES.iter().filter(|f| f.enabled_txg).count();
        assert_eq!(et, 42, "feature_enabled_txg must carry 42 entries");
        assert!(POOL_FEATURES
            .iter()
            .filter(|f| f.enabled_txg)
            .all(|f| f.guid != "com.delphix:enabled_txg" || f.refcount == 42));

        // Every GUID is unique and well-formed (`com.example:name`).
        for (i, a) in POOL_FEATURES.iter().enumerate() {
            assert!(a.guid.contains(':'), "guid {i} has no domain part");
            for b in &POOL_FEATURES[i + 1..] {
                assert_ne!(a.guid, b.guid, "duplicate guid");
            }
        }

        // Every dependency GUID names a registered feature (no dangling
        // `fi_depends`) and the `no_upgrade` / `activate_on_enable` sets
        // match the C 2.4.4 flag classification (`zfeature_common.c`).
        for f in POOL_FEATURES {
            for dep in f.depends {
                assert!(
                    POOL_FEATURES.iter().any(|d| d.guid == *dep),
                    "{} depends on unregistered feature {}",
                    f.guid,
                    dep
                );
            }
        }
        let aoe: Vec<&str> = POOL_FEATURES
            .iter()
            .filter(|f| f.activate_on_enable)
            .map(|f| f.guid)
            .collect();
        assert_eq!(
            aoe,
            vec![
                "org.illumos:lz4_compress",
                "com.delphix:hole_birth",
                "com.delphix:spacemap_v2",
                "com.delphix:embedded_data",
                "com.delphix:head_errlog",
            ]
        );
        let nu: Vec<&str> = POOL_FEATURES
            .iter()
            .filter(|f| f.no_upgrade)
            .map(|f| f.guid)
            .collect();
        assert_eq!(nu, vec!["com.klarasystems:dynamic_gang_header"]);

        // The non-zero refcounts are the capture's ground truth (a fresh
        // pool activates exactly: the three ACTIVATE_ON_ENABLE non-MOS
        // for_read features, lz4/spacemap_v2/spacemap_histogram/log_spacemap
        // /enabled_txg on the MOS, and the two per-dataset
        // accounting features).
        let nz: Vec<(&str, u64)> = POOL_FEATURES
            .iter()
            .filter(|f| f.refcount != 0)
            .map(|f| (f.guid, f.refcount))
            .collect();
        assert_eq!(
            nz,
            vec![
                ("org.illumos:lz4_compress", 1),
                ("com.delphix:spacemap_histogram", 6),
                ("com.delphix:enabled_txg", 42),
                ("com.delphix:hole_birth", 1),
                ("com.delphix:spacemap_v2", 1),
                ("com.delphix:extensible_dataset", 1),
                ("com.delphix:embedded_data", 1),
                ("com.delphix:log_spacemap", 1),
                ("org.zfsonlinux:userobj_accounting", 1),
                ("org.zfsonlinux:project_quota", 1),
                ("com.delphix:head_errlog", 1),
                ("com.klarasystems:vdev_zaps_v2", 1),
            ]
        );

        // Name resolution: both GUID and user-facing name resolve, and an
        // unknown name does not (C `zfeature_check` / `zfeature_uname`).
        assert_eq!(
            feature_by_name("bookmarks").unwrap().guid,
            "com.delphix:bookmarks"
        );
        assert_eq!(
            feature_by_name("com.delphix:bookmarks").unwrap().guid,
            "com.delphix:bookmarks"
        );
        assert_eq!(feature_uname("com.delphix:bookmarks"), "bookmarks");
        assert!(feature_by_name("not_a_feature").is_none());
        assert!(feature_by_name("com.delphix:not_a_feature").is_none());
    }
}
