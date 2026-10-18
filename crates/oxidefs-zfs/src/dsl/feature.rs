//! # Layer 7 — DSL per-dataset features (C `zfeature_common.h` / `spa_feature.c`)
//!
//! The feature registry the K6 receive path reads and writes (C
//! `dsl_dataset_feature_is_active` / `dsl_dataset_activate_feature` /
//! `dsl_dataset_deactivate_feature` / `dsl_dataset_get_uint64_array_feature`,
//! called from `dmu_recv.c`'s `recv_begin_sync` / `redact_check`): the
//! `spa_feature_t` identifiers (the `enum spa_feature` indices of
//! `include/zfeature_common.h`), the per-feature descriptors (C
//! `zfeature_info_t`, MVP subset), and the lookup.
//!
//! The MVP table is the receive-path subset (large blocks / large dnode /
//! redacted datasets / longname / large microzap, plus the pool-level
//! `bookmarks` feature to exercise the C `ZFEATURE_FLAG_PER_DATASET` guard).
//! Feature activation beyond this table and the pool-level bookkeeping (C
//! `spa_feature_incr` / `spa_feature_decr` over the `features_for_read` /
//! `_write` ZAPs) stay deferred — the MVP stores each dataset's feature
//! state in its block-0 section (a documented MVP persistence deviation),
//! not a MOS feature ZAP.
//!
//! ## no_std
//!
//! `no_std`-clean.

/// A feature identifier (C `spa_feature_t`, `include/zfeature_common.h`).
///
/// The values match the C enum indices; the wire identifier is the
/// [`SpaFeatureDesc::guid`] (the C on-disk `fi_guid`).
pub type SpaFeature = u32;

// C `include/zfeature_common.h` `enum spa_feature` (MVP-subset indices).
/// `SPA_FEATURE_BOOKMARKS` (9) — pool-level, **not** per-dataset.
pub const SPA_FEATURE_BOOKMARKS: SpaFeature = 9;
/// `SPA_FEATURE_LARGE_BLOCKS` (11).
pub const SPA_FEATURE_LARGE_BLOCKS: SpaFeature = 11;
/// `SPA_FEATURE_LARGE_DNODE` (12).
pub const SPA_FEATURE_LARGE_DNODE: SpaFeature = 12;
/// `SPA_FEATURE_REDACTED_DATASETS` (27) — the uint64-array feature whose
/// value is the redacted-snapshot list (C `redact_check` reads it).
pub const SPA_FEATURE_REDACTED_DATASETS: SpaFeature = 27;
/// `SPA_FEATURE_LONGNAME` (42).
pub const SPA_FEATURE_LONGNAME: SpaFeature = 42;
/// `SPA_FEATURE_LARGE_MICROZAP` (43).
pub const SPA_FEATURE_LARGE_MICROZAP: SpaFeature = 43;

/// A feature's on-disk value type (C `zfeature_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaFeatureType {
    /// A boolean feature (C `ZFEATURE_TYPE_BOOLEAN`).
    Boolean,
    /// A uint64-array feature (C `ZFEATURE_TYPE_UINT64_ARRAY`).
    Uint64Array,
}

/// A feature descriptor (C `zfeature_info_t`, MVP subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaFeatureDesc {
    /// The feature id (C `fi_feature`).
    pub id: SpaFeature,
    /// The on-disk feature identifier (C `fi_guid`).
    pub guid: &'static str,
    /// The user-facing name (C `fi_uname`).
    pub uname: &'static str,
    /// Whether the feature is per-dataset (C `ZFEATURE_FLAG_PER_DATASET`).
    pub per_dataset: bool,
    /// The value type (C `fi_type`).
    pub tpe: SpaFeatureType,
}

/// The feature table (C `zfeature_table` / `spa_feature_table`; MVP: the
/// receive-path subset, in the C enum index order).
pub const SPFEATURES: &[SpaFeatureDesc] = &[
    SpaFeatureDesc {
        id: SPA_FEATURE_BOOKMARKS,
        guid: "com.delphix:bookmarks",
        uname: "bookmarks",
        per_dataset: false,
        tpe: SpaFeatureType::Boolean,
    },
    SpaFeatureDesc {
        id: SPA_FEATURE_LARGE_BLOCKS,
        guid: "org.open-zfs:large_blocks",
        uname: "large_blocks",
        per_dataset: true,
        tpe: SpaFeatureType::Boolean,
    },
    SpaFeatureDesc {
        id: SPA_FEATURE_LARGE_DNODE,
        guid: "org.zfsonlinux:large_dnode",
        uname: "large_dnode",
        per_dataset: true,
        tpe: SpaFeatureType::Boolean,
    },
    SpaFeatureDesc {
        id: SPA_FEATURE_REDACTED_DATASETS,
        guid: "com.delphix:redacted_datasets",
        uname: "redacted_datasets",
        per_dataset: true,
        tpe: SpaFeatureType::Uint64Array,
    },
    SpaFeatureDesc {
        id: SPA_FEATURE_LONGNAME,
        guid: "org.zfsonlinux:longname",
        uname: "longname",
        per_dataset: true,
        tpe: SpaFeatureType::Boolean,
    },
    SpaFeatureDesc {
        id: SPA_FEATURE_LARGE_MICROZAP,
        guid: "com.klarasystems:large_microzap",
        uname: "large_microzap",
        per_dataset: true,
        tpe: SpaFeatureType::Boolean,
    },
];

/// Look up a feature descriptor (C `spa_feature_table[f]`), or `None` for a
/// feature outside the MVP table.
#[must_use]
pub fn feature_desc(id: SpaFeature) -> Option<&'static SpaFeatureDesc> {
    SPFEATURES.iter().find(|d| d.id == id)
}

// ─────────────────────────────────────────────────────────────────────
// Pool-level (MOS) feature table — C 2.4.4 `zpool_feature_init`
// ─────────────────────────────────────────────────────────────────────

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
}

/// The 47-feature table (C `zpool_feature_init`, `zfeature_common.c`), in
/// C registration order — the exact set a Klaras 2.4.4 `zpool create`
/// stamps into the four MOS feature ZAPs (the `refc` capture is the ground
/// truth for the refcounts and the enabled-txg membership).
pub const POOL_FEATURES: &[PoolFeature] = &[
    PoolFeature { guid: "com.delphix:async_destroy", desc: "Destroy filesystems asynchronously.", for_write: true, refcount: 0, enabled_txg: false },
    PoolFeature { guid: "com.delphix:empty_bpobj", desc: "Snapshots use less space.", for_write: true, refcount: 0, enabled_txg: false },
    PoolFeature { guid: "org.illumos:lz4_compress", desc: "LZ4 compression algorithm support.", for_write: false, refcount: 1, enabled_txg: false },
    PoolFeature { guid: "com.joyent:multi_vdev_crash_dump", desc: "Crash dumps to multiple vdev pools.", for_write: false, refcount: 0, enabled_txg: false },
    PoolFeature { guid: "com.delphix:spacemap_histogram", desc: "Spacemaps maintain space histograms.", for_write: true, refcount: 6, enabled_txg: false },
    PoolFeature { guid: "com.delphix:enabled_txg", desc: "Record txg at which a feature is enabled", for_write: true, refcount: 42, enabled_txg: true },
    PoolFeature { guid: "com.delphix:hole_birth", desc: "Retain hole birth txg for more precise zfs send", for_write: false, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.delphix:zpool_checkpoint", desc: "Pool state can be checkpointed, allowing rewind later.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:spacemap_v2", desc: "Space maps representing large segments are more efficient.", for_write: true, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.delphix:extensible_dataset", desc: "Enhanced dataset functionality, used by other features.", for_write: false, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.delphix:bookmarks", desc: "\"zfs bookmark\" command", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.joyent:filesystem_limits", desc: "Filesystem and snapshot limits.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:embedded_data", desc: "Blocks which compress very well use even less space.", for_write: false, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.delphix:livelist", desc: "Improved clone deletion performance.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:log_spacemap", desc: "Log metaslab changes on a single spacemap and flush them periodically.", for_write: true, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "org.open-zfs:large_blocks", desc: "Support for blocks larger than 128KB.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.zfsonlinux:large_dnode", desc: "Variable on-disk size of dnodes.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.illumos:sha512", desc: "SHA-512/256 hash algorithm.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.illumos:skein", desc: "Skein hash algorithm.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.illumos:edonr", desc: "Edon-R hash algorithm.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:redaction_bookmarks", desc: "Support for bookmarks which store redaction lists for zfs redacted send/recv.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:redacted_datasets", desc: "Support for redacted datasets, produced by receiving a redacted zfs send stream.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:bookmark_written", desc: "Additional accounting, enabling the written#<bookmark> property (space written since a bookmark), and estimates of send stream sizes for incrementals from bookmarks.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:device_removal", desc: "Top-level vdevs can be removed, reducing logical pool size.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:obsolete_counts", desc: "Reduce memory used by removed devices when their blocks are freed or remapped.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.zfsonlinux:userobj_accounting", desc: "User/Group object accounting.", for_write: true, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.datto:bookmark_v2", desc: "Support for larger bookmarks", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.datto:encryption", desc: "Support for dataset level encryption", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.zfsonlinux:project_quota", desc: "space/object accounting based on project ID.", for_write: true, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "org.zfsonlinux:allocation_classes", desc: "Support for separate allocation classes.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.datto:resilver_defer", desc: "Support for deferring new resilvers when one is already running.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.openzfs:device_rebuild", desc: "Support for sequential mirror/dRAID device rebuilds", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.freebsd:zstd_compress", desc: "zstd compression algorithm support.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.openzfs:draid", desc: "Support for distributed spare RAID", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.openzfs:zilsaxattr", desc: "Support for xattr=sa extended attribute logging in ZIL.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.delphix:head_errlog", desc: "Support for per-dataset on-disk error logs.", for_write: false, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "org.openzfs:blake3", desc: "BLAKE3 hash algorithm.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.fudosecurity:block_cloning", desc: "Support for block cloning via Block Reference Table.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.truenas:block_cloning_endian", desc: "Fixes BRT ZAP endianness on new pools.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.klarasystems:vdev_zaps_v2", desc: "Support for root vdev ZAP.", for_write: false, refcount: 1, enabled_txg: true },
    PoolFeature { guid: "com.delphix:redaction_list_spill", desc: "Support for increased number of redaction_snapshot arguments in zfs redact.", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.openzfs:raidz_expansion", desc: "Support for raidz expansion", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.klarasystems:fast_dedup", desc: "Support for advanced deduplication", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "org.zfsonlinux:longname", desc: "support filename up to 1024 bytes", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.klarasystems:large_microzap", desc: "Support for microzaps larger than 128KB.", for_write: true, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.klarasystems:dynamic_gang_header", desc: "Support for dynamically sized gang headers", for_write: false, refcount: 0, enabled_txg: true },
    PoolFeature { guid: "com.truenas:physical_rewrite", desc: "Support for preserving logical birth time during rewrite.", for_write: true, refcount: 0, enabled_txg: true },
];

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn table_is_the_mvp_subset() {
        assert_eq!(SPFEATURES.len(), 6);
        for (i, a) in SPFEATURES.iter().enumerate() {
            for b in &SPFEATURES[i + 1..] {
                assert_ne!(a.id, b.id, "duplicate feature id");
            }
        }
        assert!(
            feature_desc(SPA_FEATURE_REDACTED_DATASETS)
                .unwrap()
                .per_dataset
        );
        assert_eq!(
            feature_desc(SPA_FEATURE_REDACTED_DATASETS).unwrap().tpe,
            SpaFeatureType::Uint64Array
        );
        assert!(!feature_desc(SPA_FEATURE_BOOKMARKS).unwrap().per_dataset);
        assert!(feature_desc(SPA_FEATURE_LARGE_BLOCKS)
            .unwrap()
            .guid
            .contains(':'));
        assert!(feature_desc(999).is_none());
    }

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
    }
}
