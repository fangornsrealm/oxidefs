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
//
// The 47-feature table, the `PoolFeature` descriptor, the create-time
// `POOL_FEATURE_ENABLED_TXG` ground truth, and the name-resolution
// helpers (`feature_uname` / `feature_by_name`) live in `oxidefs-core`
// (`oxidefs_core::feature`) — the Rust twin of C `zfeature_common.c`, a
// single table shared by the kernel side *and* the userspace tools in
// C.  Keeping it in the shared data-model crate lets the `opool` CLI and
// the control plane validate `feature@<name>` names without naming the
// engine crate.  Re-exported here so the engine's existing
// `crate::dsl::feature::…` paths keep working.
pub use oxidefs_core::feature::{
    feature_by_name, feature_uname, PoolFeature, POOL_FEATURES, POOL_FEATURE_ENABLED_TXG,
};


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
}
