//! # Layer 7 — DSL: the dataset layer (C `module/zfs/dsl_*`)
//!
//! The dataset layer sits on DMU (see `PLAN_LAYER_07_dsl.md`): the pool's
//! dataset registry and lifecycle, the dataset object, the property table,
//! the named user holds, the deadlist, and the type-erased sync-task engine
//! that the K5/K6 layers (snaps / send-receive) and the filesystem layer
//! (K7, ZPL) queue their operations through.
//!
//! ## Public surface
//!
//! - **[`DslPool`]** — the pool's dataset layer ([`pool`]): the dataset map,
//!   the MOS (objset 1), the name ZAP (full name → dsobj), the sync engine
//!   ([`DslPool::sync_task`] / [`DslPool::early_sync_task`] /
//!   [`DslPool::sync`]), the space accounting (free / used / available,
//!   quota → `QuotaExceeded`, pool → `NoSpaceLeft`), and dataset create /
//!   destroy (EBUSY on hold, EBUSY on children without `-r`, EPERM on the
//!   root, the inconsistent-dataset sweep on open).
//! - **[`DslDataset`]** — one in-memory dataset ([`dataset`]): the
//!   [`DslDatasetPhys`] (320-byte `dsl_dataset_phys_t`) + [`DslDirPhys`]
//!   (256-byte `dsl_dir_phys_t`) + ZIL header 768-byte block-0 record, the
//!   property / userhold / snapname / deadlist extras, the ZIL
//!   ([`crate::zil::Zilog`]), the hold / rele / own refcount model, and the
//!   shared-block hooks (K5/K6 seams).
//! - **[`DslProps`]** — the dataset property table ([`prop`]): the registry
//!   of known properties (derived + stored), the per-dataset records, and
//!   the block-0 serialization.
//! - **the user holds** ([`userhold`]) — `dsl_dataset_user_hold` /
//!   `_release` / `_get_holds` / the destroy-side `user_hold_check` (EBUSY)
//!   / the process-exit cleanup.
//! - **[`Deadlist`]** — the pending-free block list ([`deadlist`]): insert /
//!   space / merge / regenerate, and `process_sub_livelist` (the P04
//!   space-reclaim step).
//! - **[`null_checkfunc`]** — the sync-task null check (C
//!   `dsl_null_checkfunc`).
//! - **[`DslScan`]** — the scan engine core (K7-2, [`scan`]): the
//!   `dsl_scan_phys_t` on-disk record (24 u64 = 192 bytes), the
//!   `dsl_scan_state_t` state machine, the visit accounting, the repair
//!   seams (K7-3), and the `ZpoolScrubStat` status sink (K7-8).
//!
//! The ABI records are byte-for-byte against the C reference (the
//! golden-offset oracles in [`abi`]).

pub mod abi;
pub mod dataset;
pub mod deadlist;
pub mod deleg;
pub mod feature;
pub mod pool;
pub mod prop;
pub mod rename;
pub mod scan;
pub mod scrub;
pub mod synctask;
pub mod userhold;
pub mod zpl_fixture;

pub use abi::{
    DslDatasetHeader, DslDatasetPhys, DslDirPhys, DSL_DATASET_HEADER_SIZE, DSL_DATASET_PHYS_SIZE,
    DSL_DIR_PHYS_SIZE, DS_FLAG_INCONSISTENT, DS_FLAG_UNIQUE_ACCURATE,
};
pub use dataset::{DslDataset, DSL_DATASET_BLOCKSIZE, DSL_DATASET_SPACE};
pub use deadlist::{Deadlist, DeadlistEntry};
pub use deleg::{
    dsl_deleg_get, dsl_deleg_set, dsl_deleg_unset, valid_deleg_perm, whokey, DelegEntry,
    DELEG_PERMS,
};
pub use feature::{
    feature_desc, SpaFeature, SpaFeatureDesc, SpaFeatureType, SPA_FEATURE_BOOKMARKS,
    SPA_FEATURE_LARGE_BLOCKS, SPA_FEATURE_LARGE_DNODE, SPA_FEATURE_LARGE_MICROZAP,
    SPA_FEATURE_LONGNAME, SPA_FEATURE_REDACTED_DATASETS, SPFEATURES,
};
pub use pool::{DslExecutor, DslPool, TopSpaceImport, MOS_OBJSET_ID};
pub use prop::{
    prop_desc, prop_get, prop_get_all, prop_inherit, prop_inherit_received, prop_is_derived,
    prop_known, prop_resolve_chain, prop_set, prop_set_refreservation, prop_set_reservation,
    prop_valid_for_type, user_prop_resolve, user_prop_too_long, user_prop_valid, DslPropDefault,
    DslPropDesc, DslPropKind, DslPropRecord, DslPropSource, DslPropValue, DslProps, KNOWN_PROPS,
    PROP_TYPE_FS, PROP_TYPE_SNAP, PROP_TYPE_VOL, USERPROP_MAXLEN,
};
pub use rename::{dsl_rename, dsl_rename_snapshot, ZFS_MAX_DATASET_NAME_LEN};
pub use scan::{
    DdtBookmark, DslScan, DslScanPhys, DslScanState, ZbookmarkPhys, DSF_SCRUB_PAUSED,
    DSF_VISIT_DS_AGAIN, DSL_SCAN_FLAGS_MASK, POOL_SCAN_ERRORSCRUB, POOL_SCAN_FUNCS, POOL_SCAN_NONE,
    POOL_SCAN_RESILVER, POOL_SCAN_SCRUB, SCAN_PHYS_NUMINTS,
};
pub use scrub::{
    resilver_blocks, resilver_copy_slice, resilver_full_region, scrub_block, scrub_block_raidz,
    scrub_blocks, ScrubBlockOutcome,
};
pub use synctask::null_checkfunc;
pub use userhold::{
    busy_message, user_get_holds, user_hold, user_hold_check, user_hold_many,
    user_hold_onexit_cleanup, user_release, user_release_many, DslUserHold,
};
