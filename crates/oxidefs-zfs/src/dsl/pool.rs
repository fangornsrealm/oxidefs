//! # Layer 7 — DSL pool (C `dsl_pool_t`, `module/zfs/dsl_pool.c`)
//!
//! The pool's dataset layer (per `PLAN_LAYER_07_dsl.md` §4): the dataset
//! registry (C `dp_map`), the name map (C `dp_names` — a name ZAP in MOS),
//! the MOS (C `dp_mos` — objset [`MOS_OBJSET_ID`] of the [`DmuSuperblock`]),
//! the sync engine (C `dsl_sync_task` / `dsl_early_sync_task` /
//! `dsl_pool_sync`, over the type-erased [`SyncJob`] queues), the space
//! accounting (C `dsl_pool_space_*` / `dsl_dataset_willuse_space`), dataset
//! create / destroy (C `dsl_dataset_create` / `dsl_dataset_destroy`), the
//! inconsistent-dataset sweep (C `dsl_destroy_inconsistent`), and the GUID
//! counter (C `dp_guid`).
//!
//! ## The layout (MVP)
//!
//! One pool = one objset (the MOS, objset id [`MOS_OBJSET_ID`], 4096-byte
//! blocks) inside a [`DmuSuperblock`]:
//!
//! - **object 1** — the name ZAP (C `dp_names`): full dataset name → dsobj,
//!   plus the `free_bpobj` parity entry (C `free_bpobj_t` placeholder);
//! - **object 2 and up** — one dataset each, whose block 0 is the 768-byte
//!   combined header ([`super::abi::DslDatasetHeader`]) + the length-prefixed
//!   extras ([`DslDataset::header_bytes`] / [`DslDataset::from_block`]).
//!
//! The dataset name is **not** in block 0 (C keeps it in the pool's name
//! map) — it comes back from the name ZAP on reopen.
//!
//! Because [`Zap`] and [`Objset`] own their objset by value, every MOS
//! operation is a small open→use→close dance around [`Self::sb`] (the single
//! source of truth): open from a clone, act, and hand back the refreshed
//! superblock through [`Zap::close`] / [`Objset::close`].
//!
//! ## C → Rust
//!
//! | C | Rust |
//! |---|------|
//! | `dsl_pool_t` (dsl_pool.h) | [`DslPool`] |
//! | `dp_map` | `datasets` |
//! | `dp_names` (ZAP) | the name ZAP, MOS object 1 |
//! | `dp_mos` | objset [`MOS_OBJSET_ID`] |
//! | `dsl_pool_create` / `dsl_pool_open` / `dsl_pool_close` | [`DslPool::create`] / [`DslPool::open`] / [`DslPool::close`] |
//! | `dsl_dataset_create` (dsl_dataset.c:279) | [`DslPool::create_dataset`] |
//! | `dsl_dataset_destroy` (dsl_dataset.c:647) | [`DslPool::destroy_dataset`] |
//! | `dsl_destroy_inconsistent` (dsl_pool.c) | [`DslPool::destroy_inconsistent`] |
//! | `dsl_sync_task` / `dsl_early_sync_task` (+ `_nowait`) | [`DslPool::sync_task`] / [`DslPool::early_sync_task`] (`wait` picks the path) |
//! | `dsl_pool_sync` (dsl_pool.c) | [`DslPool::sync`] |
//! | `dsl_pool_free_space` / `dsl_pool_space_available` | [`DslPool::free_space`] / [`DslPool::space_available`] |
//! | `dsl_dataset_willuse_space` / `_diduse_space` / `dsl_pool_undirty_space` | [`DslPool::willuse_space`] / [`DslPool::diduse_space`] / [`DslPool::undirty_space`] |
//! | `dsl_pool_next_guid` | [`DslPool::next_guid`] |
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the maps and the names, `core` otherwise.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::EntropySource;
use oxidefs_nvpair::Nvlist;

use crate::arc::ArcCache;
use crate::compress::{lz4_stored_size, ZioCompress};
use crate::dmu::dnode::{arc_write_replicas, ot, zio_err, SPA_MAXBLOCKSIZE};
use crate::dmu::objset::Objset;
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, ObjsetPhys, DNODE_MIN_SIZE,
    DN_MAX_NBLKPTR, OBJSET_PHYS_SIZE_V3,
};
use crate::dmu::space::{
    DmuSuperblock, DATA_START, DNODE_BYTES, MAX_NLEVELS, MIN_BLKSIZE, SUPERBLOCK_OFFSET,
};
use crate::dmu::spacemap::{decode_entries, DecodedEntry, MapType, SpaceMapEntry, SpaceMapPhys};
use crate::io::api::{zio_read_phys, zio_write_phys};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::{Zio, ZioExecutor};
use crate::metaslab::{array_from_bytes, array_to_bytes, MetaslabGroup};
use crate::resume::ResumeToken;
use crate::vdev::label::{system_hostname, VdevZapLayout};
use crate::vdev::{metaslab_shift_for, ASHIFT_MAX, ASHIFT_MIN};
use crate::zap::abi::MzapHeader;
use crate::zap::core::{Zap, ZapIo};
use crate::zfsfs::Zfs;

use super::abi::{
    DslDatasetPhys, DslDirPhys, DD_FLAG_USED_BREAKDOWN, DD_USED_CHILD, DD_USED_CHILD_RSRV,
    DD_USED_HEAD, DD_USED_NUM, DD_USED_REFRSRV, DD_USED_SNAP, DSL_DATASET_PHYS_SIZE,
    DSL_DIR_PHYS_SIZE, DS_FLAG_DEFER_DESTROY, DS_FLAG_INCONSISTENT, DS_FLAG_UNIQUE_ACCURATE,
};
use super::dataset::{DslDataset, DSL_DATASET_SPACE};
use super::feature::{POOL_FEATURES, POOL_FEATURE_ENABLED_TXG};
use super::prop::{
    prop_desc, DslPropKind, DslPropSource, DslPropValue, DslProps, PropZapSource, HAS_RECVD,
    INHERIT_SUFFIX, IUV_SUFFIX, RECVD_SUFFIX,
};
use super::synctask::SyncJob;
use super::userhold::{busy_message, user_hold_check};

/// The MOS objset id (C `dp_mos` — the pool's metadata objset, id 1);
/// the canonical definition lives in the DMU layer (the objset's record
/// sync needs it without a DSL import).
pub const MOS_OBJSET_ID: u64 = crate::dmu::space::DMU_MOS_OBJSET_ID;

/// A type-erased [`ZioExecutor`] (the [`crate::io::zio::BlockIoExecutor`]
/// pattern): wraps any executor so the pool's public surface and the queued
/// sync-task closures are non-generic.
pub struct DslExecutor {
    inner: Arc<dyn ZioExecutor + Send + Sync>,
}

impl core::fmt::Debug for DslExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `Arc<dyn ZioExecutor>` is not `Debug`; describe the wrapper by name.
        f.debug_struct("DslExecutor").finish_non_exhaustive()
    }
}

impl Clone for DslExecutor {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl DslExecutor {
    /// Wrap any executor.
    ///
    /// The kernel [`Arc`] has no `CoerceUnsized` (that would need nightly
    /// `coerce_unsized` + `unsize`), so the concrete executor is coerced to
    /// the `dyn ZioExecutor` object via the layout-safe raw-pointer hand-off
    /// — the same pattern as `space_sink_from_concrete` and
    /// `blockio::Arc<dyn BlockIo>::from_concrete`. The fixed-size prefix
    /// fields (`count`, `weak`, `layout`) sit at identical offsets in
    /// `ArcInner<T>` and `ArcInner<dyn ZioExecutor + Send + Sync>`, so
    /// `Arc::drop` — which only touches those prefix fields and deallocates
    /// with the stored `layout` — is well-formed for the trait-object type.
    #[must_use]
    pub fn new(executor: impl ZioExecutor + Send + Sync + 'static) -> Self {
        let raw = Arc::new(executor).into_raw();
        let coerced = raw as *const oxidefs_kernel::sync::ArcInner<dyn ZioExecutor + Send + Sync>;
        Self {
            inner: unsafe { Arc::from_raw(coerced) },
        }
    }
}

impl ZioExecutor for DslExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        self.inner.read(zio)
    }
    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        self.inner.write(zio)
    }
    fn flush(&self) -> Result<(), ZioError> {
        self.inner.flush()
    }
    fn recover_read(
        &self,
        zio: &Zio,
        verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        #[cfg(not(feature = "no_std"))]
        if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
            eprintln!("recover_read: DslExecutor delegating");
        }
        self.inner.recover_read(zio, verify)
    }
}

// ─────────────────────────────────────────────────────────────────────
// DslPool
// ─────────────────────────────────────────────────────────────────────

/// P3.1 (99.08): the **refuse-never-corrupt gate** (the meta-rule's
/// "never corrupt" invariant, evaluated once at open — `evaluate_mutate_
/// gate`, [`Self::check_mutate_gate`]):
///
/// - [`Self::Modeled`] — the pool's active feature set and every dataset's
///   `dedup` / `compression` are inside OX's modeled set (the fresh-pool
///   active twelve + the `empty_bpobj` protocol + the `embedded_data`
///   guards; `dedup` off; `encryption` any implemented cipher (G-2: no
///   longer gated); `compression` any implemented codec — `off`, `lz4`,
///   `zle`, `lzjb`, `zstd`, `gzip-1..9` — per
///   `ZioCompress::is_implemented`) — the mutating verbs may proceed;
/// - [`Self::Refused`] — the pool carries state OX's free path cannot model
///   (an unmodeled feature active, `dedup` on, an unimplemented compression
///   spelling): the mutating verbs must refuse
///   [`Error::NotSupported`] (C's "not supported" class) rather than risk a
///   silent corruption (99.08 §0, meta-rule 3). The `reason` names the
///   first violation — the diagnostic the `ofs` / `opool` surface reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutateGate {
    /// Inside the modeled set — mutating verbs proceed.
    Modeled,
    /// Outside the modeled set — mutating verbs refuse; the first violation.
    Refused(String),
}

impl Default for MutateGate {
    fn default() -> Self {
        Self::Modeled
    }
}

/// One top-level vdev's import surface, as the A→B C-root open path
/// consumes it (the per-top data model of the multi-top import, K7-4):
/// the top's label config fields, exactly as C stamps them per top.
///
/// C writes a **per-top** label to each top's legs (C
/// `vdev_config_generate` with `vd != rvd`), and `zpool add` stamps the
/// added top's **own** metaslab surface there too (`zdb` on a C
/// `zpool add` mirror pool: top A owns `metaslab_array` object 133,
/// top B its own 899 — the "pool-wide array" assumption is wrong):
/// each top decodes its metaslab group from its own `metaslab_array`
/// object. A single-top pool is the one-entry list (top `id` 0 —
/// byte-identical to the pre-K7-4 single-array import).
#[derive(Debug, Clone, Copy)]
pub struct TopSpaceImport {
    /// The top's 0-based pool index (the label's `id`) — the vdev id a
    /// DVA names this top by (C stamps the top's label `id` into its
    /// allocated blocks, `metaslab.c:5530`).
    pub vdev_id: u64,
    /// The top's allocatable size (the label's `asize`, C
    /// `vd->vdev_asize`) — the bound of its metaslab group's geometry.
    pub vdev_size: u64,
    /// The label's `ashift` (`None` = absent — re-derived from the top's
    /// space maps' `smp_alloc`, [`crate::dsl::pool::import::resolve_ashift`]).
    pub ashift_hint: Option<u64>,
    /// The label's `metaslab_shift` (`None` = absent — a deterministic
    /// function of `vdev_size`, [`crate::vdev::metaslab_shift_for`]).
    pub ms_shift_hint: Option<u64>,
    /// The top's `metaslab_array` object id (`None` = a fresh / all-free
    /// top — the group is lazy, C `vdev_metaslab_create`). Its entries
    /// name that top's space-map objects.
    pub metaslab_array: Option<u64>,
    /// The label's `nonallocating` flag (C `vd->vdev_nonallocating`):
    /// the top carries **no** metaslab (C `vdev_metaslab_init` early
    /// returns, `vdev.c:1632`) — it must not enter the space allocator
    /// (no group, no rotor walk, no space-map sync). A config-only added
    /// top (OX Option B) is the case: it is present in the config and
    /// identity, but allocatable space belongs to the data top only.
    pub noalloc: bool,
    /// The dRAID group-width row in bytes (`(ndata + nparity) << ashift`,
    /// C `vdev_draid_get_astart` / `vdev_draid_metaslab_init`): 0 for a
    /// non-dRAID top. Drives the metaslab-boundary rounding the import
    /// must apply so the space-map relative offsets decode to the same
    /// absolute addresses C computes from its own geometry (F-7).
    pub draid_row: u64,
}

/// One top's import-time space state (K9 item 4, B→A write-back; the
/// multi-top import): its `metaslab_array` object, the space-map object
/// per metaslab (C's lazy-open contract: `0` = still all-free), and the
/// last-written bytes of both (the `sync_space_maps` skip / fixed-point
/// comparison — C `space_map_sync` never re-writes an unchanged map).
///
/// `DslPool` carries one entry per top, in vdev-id order: C's
/// `metaslab_sync` iterates **every** top's metaslabs, and a top whose
/// space map is not synced leaves stale free space a later C import
/// could double-allocate over OX's data (a top B replica freed onto a
/// top A-only space map is the `lc_mirror_zfs` `Error::Corrupt`).
#[derive(Debug)]
pub(super) struct TopSpaceMaps {
    /// The top's 0-based pool index (the label's `id`) — the vdev id its
    /// metaslab group owns in the C space allocator.
    pub vdev_id: u64,
    /// The space-map object per metaslab (`space_map_objs[m]` = the
    /// space-map object id for metaslab `m`, `None` = still all-free —
    /// C's lazy-open contract: entry `0`).
    pub space_map_objs: Vec<Option<u64>>,
    /// The `metaslab_array` object itself (C `vd->vdev_ms_array` — the
    /// `DMU_OT_OBJECT_ARRAY` whose body is the entries).
    pub metaslab_array_obj: Option<u64>,
    /// The last-written space-map state per metaslab (`(header bytes,
    /// entry body)`) — the `sync_space_maps` skip / fixed-point
    /// comparison (C `space_map_sync` re-syncs the txg until no new
    /// space is allocated — an unchanged map is never re-written).
    pub space_map_state: Vec<Option<(Vec<u8>, Vec<u8>)>>,
    /// The last-written `metaslab_array` body bytes (the padded entry
    /// words). A stable `sync_space_maps` pass re-writes this body
    /// through `write_full_blocks` → `sync_dnode_record` → `sync_c_view_in_`
    /// `place`, which rewrites the packed MOS dnode-array block **in
    /// place** and changes its checksum; if that is the pass where the
    /// loop converges (`added`/`wrote` both false) the root's blkptr
    /// still carries the pre-rewrite checksum and the import fails
    /// `BadChecksum`. Skipping the write when the body is unchanged
    /// (C `space_map_sync`'s "an unchanged map is never re-written"
    /// contract) keeps the last `assemble_mos_root`'s parent checksum
    /// authoritative.
    pub metaslab_array_body: Option<Vec<u8>>,
}

/// One pool's dataset layer (C `dsl_pool_t`).
///
/// The superblock is the single source of durable truth; the `datasets` map
/// is its in-memory mirror (C `dp_map`). Every mutation that touches MOS is
/// durable on return (write-through, in the crash-consistent order the
/// DMU layer defines).
pub struct DslPool {
    /// The pool superblock (C: `dp_spa`'s durable state). Heap-boxed (M3
    /// kernel-stack budget): `DmuSuperblock` is 208 B by value; a `DslPool`
    /// held by value on the open / dispatch frames otherwise carries the
    /// whole superblock inline in the struct.
    sb: Box<DmuSuperblock>,
    /// The pool name (C `dp_name` — the root dataset's name).
    name: String,
    /// The root dataset's dsobj (C: the pool's root `dsl_dataset_t`).
    root_dsobj: u64,
    /// The pool's D5-protocol datasets: the `$ORIGIN` origin pair (the head +
    /// the origin snap) plus — at import — every record carrying a live
    /// `ds_next_clones_obj` ZAP (a C-parity clone origin, `open_impl`). Two
    /// consumers:
    ///
    /// - **the O1 hole-filling exemption**: C's own pools carry the `$ORIGIN`
    ///   pair's `ds_bp` **HOLE** (empty datasets: a C `zfs create` copies the
    ///   HOLE into the new dataset and allocates a fresh data objset of its
    ///   own, C `dmu_objset.c:1074`), so the sync's hole-filling sweep must
    ///   never wire them (O1: wiring them made a C `zfs create` COW the
    ///   origin's OX-written chain and oops in `dbuf_write`,
    ///   `module/zfs/dbuf.c:5411`);
    /// - **the D5/O13 clone-bookkeeping dispatch** (via
    ///   [`Self::clone_bookkeeping_is_d5`] — this set **plus** any C
    ///   snapshot, one with `ds_num_children != 0`): a D5 origin's clone
    ///   set is its `ds_num_children` counter + `ds_next_clones_obj` /
    ///   `dd_clones` ZAPs (the C protocol), not the O13 `dd_clones` count —
    ///   see [`Self::destroy_clone_bookkeeping`] / [`Self::snap_clone_count`].
    ///
    /// The G6 `dd_clones` free in [`Self::free_dataset_new`] stays
    /// set-gated (not the dispatch predicate): its candidate is the
    /// destroyed dataset's own dir, whose `dd_clones` is a ZAP id only for a
    /// D5 origin — an OX head's `dd_clones` is the O13 count and its
    /// `ds_num_children` is the snapshot count, so the record-based half of
    /// the predicate must not reach it (freeing a count as an object id is
    /// a corruption).
    origin_datasets: BTreeSet<u64>,
    /// The datasets: `dsobj → dataset` (C `dp_map`).
    datasets: BTreeMap<u64, Box<DslDataset>>,
    /// The on-disk layout (OLD name-ZAP vs NEW C-importable dir-tree);
    /// drives the dataset create / free dispatch and the open reconstruction.
    layout: DslLayout,
    /// The ARC (admission / read cache).
    arc: ArcCache,
    /// The (erased) I/O backend.
    exec: DslExecutor,
    /// Queued (nowait) sync tasks, FIFO (C `dp_sync_taskq`).
    sync_jobs: Vec<SyncJob>,
    /// Queued early sync tasks (C `dp_early_sync_taskq`) — run before the
    /// regular queue at sync.
    early_jobs: Vec<SyncJob>,
    /// Space dirtied since the last sync (C `dp_dirty_sync`).
    dirty_space: u64,
    /// The last txg that completed a sync (C `dsl_pool_sync` bookkeeping).
    last_sync_txg: Txg,
    /// The pool's entropy source (Component 4 — salt/GUID RNG): the
    /// `ds_guid` / `ds_fsid_guid` / ZAP `mz_salt` / `checksum_salt` draws are
    /// taken from it (see the draw helpers in the `layout` submodule). Real OS entropy
    /// (`StdEntropy`) in the userspace build; a deterministic
    /// `SplitMixEntropy` stub in the `no_std`/in-kernel build and in tests
    /// (a reproducible fixture). C's `random_get_pseudo_bytes` here.
    entropy: Arc<dyn EntropySource>,
    /// The wall-clock seconds a dataset created on this pool stamps as its
    /// `ds_creation_time` (C `dsl_dataset_create`'s `gethrestime_sec()`,
    /// dsl_dataset.c:1208). The kernel-free no_std rule: the pool never
    /// touches a clock itself — the composition root seeds it via
    /// [`Self::set_now`] (or the pool's own `now` at create); `0` until
    /// first set (the `DslPool::create` / `open_impl` paths).
    creation_clock: u64,
    /// C-MOS refresh state (K4, C `spa_sync`'s rootbp update): the offsets
    /// of the last-assembled C-visible blocks, so a re-assembly at sync
    /// rewrites them **in place** — a stale label's `ub_rootbp` stays valid
    /// across a crash, and the allocator cursor does not advance.
    data_root_offs: BTreeMap<u64, u64>,
    /// The last-assembled MOS dnode-array block offsets (level 0), per ditto
    /// replica (C `zp_copies` copies; unused replicas are 0).
    mos_array_offs: Vec<MosBlock>,
    /// The last-assembled MOS interior block (the `nlevels == 2`
    /// case) — ditto offsets + stored asize (unused replicas are 0).
    mos_ind_off: Option<MosBlock>,
    /// The last-assembled `objset_phys_t` (the MOS root) — ditto offsets +
    /// stored asize (unused replicas are 0).
    mos_root_off: Option<MosBlock>,
    /// The C-visible MOS is stale (the dataset graph changed, or a record /
    /// body was rewritten in place since the last assembly) — repack it at
    /// the next [`Self::sync`].
    mos_dirty: bool,
    /// The root [`BlkPtr`] of the last-assembled C-visible MOS (`None`
    /// until the first assembly) — the `ub_rootbp` refresh the `Spa` sync
    /// path reads after [`Self::sync`].
    last_mos_root: Option<BlkPtr>,
    /// The (root dir, $MOS dir) MOS obj ids for the used-space seed (C
    /// `dp_mos_used_delta`, applied at [`Self::sync`]): `Some` only for a
    /// B→A pool created by [`Self::create_with_config`] (whose dir obj ids are
    /// fixed), `None` for OLD-layout and imported (A→B) pools (whose ids
    /// differ and whose bonuses C already seeded) — so the seed never rewrites
    /// the wrong records.
    dir_used_seed: Option<(u64, u64)>,
    /// Finding #3 (the C `dsl_dataset_block_born` charge ledger): per
    /// dataset dsobj, the `(used, comp, uncomp)` of its data-objset blocks,
    /// accumulated as the ZPL tree blocks are written ([`Self::charge_data_block`])
    /// — the C `bp_get_dsize_sync` / `BP_GET_PSIZE` / `BP_GET_UCSIZE` (the
    /// **honest** OX charge, versus C's LZ4-compressed target). The root
    /// dataset's `ds_referenced` / `ds_compressed` / `ds_uncompressed` /
    /// `ds_unique` and its dir's `DD_USED_HEAD` breakdown class are seeded
    /// from this at [`Self::seed_dir_used_space`]; the `$MOS` share is the
    /// pool's `used_space()` minus this total (the C `$MOS` dir = the MOS).
    data_charge: BTreeMap<u64, (u64, u64, u64)>,
    /// K9 item 4 (B→A sync write-back) + K7-4 (multi-top A→B import): one
    /// [`TopSpaceMaps`] per top-level vdev, in vdev-id order — C's
    /// `metaslab_sync` iterates every top's metaslabs (see the struct),
    /// and a single-top pool is the one-entry case (vdev 0, byte-identical
    /// to the pre-K7-4 flat fields).
    top_space_maps: Vec<TopSpaceMaps>,
    /// K9 G3.3 (A→B import): the C **log** space-map objects (the
    /// `com.delphix:log_spacemap` ZAP's non-empty entries) that were replayed
    /// onto this pool's metaslabs at import — pending **neutralization** at
    /// the first [`Self::sync`]: their bodies are emptied (`smp_length → 0`)
    /// so a later C import replays nothing, while the ZAP entries and the
    /// `ms_unflushed` array are left in place (C's import invariant demands
    /// both).
    log_sm_objs: Vec<u64>,
    /// K9 G3.1 (A→B write path): the per-dataset data-objset block offsets
    /// recorded at [`Self::open_dataset_objset`] (from the C root), so
    /// [`Self::assemble_data_root`] re-writes them **in place** where C
    /// reserved full blocks — the same K4 in-place intent as `mos_*_off*`
    /// (a re-pack at sync keeps the `ds_bp` C's label carries valid).
    data_offs: BTreeMap<u64, DataObjsetOffs>,
    /// K9 G3.1: the datasets whose data-objset records / bodies changed
    /// since the last pack ([`Self::close_dataset_objset`] marks them) —
    /// [`Self::assemble_data_root`] re-packs them at [`Self::sync`].
    data_dirty: BTreeSet<u64>,
    /// B1 (99.08 P1.1): the pool's shared `empty_bpobj` (C `dp_empty_bpobj`) —
    /// the object id of the one pool-shared bpobj every deadlist seed names
    /// (C `bpobj_alloc_empty`), loaded from the pool dir (MOS obj 1) key
    /// `empty_bpobj` at open. `None` for a B→A pool that created private
    /// per-dataset seeds (no key) or once the last user drops it — the
    /// no-decrement path (the deadlist seed is then freed like any bpobj).
    empty_bpobj: Option<u64>,
    /// B1 (99.08 P1.1): the `features_for_write` ZAP's object id (C
    /// `spa_feat_for_write_obj`, pool dir key `features_for_write`) — it holds
    /// the `EMPTY_BPOBJ` feature refcount (keyed by the `com.delphix:empty_bpobj`
    /// GUID) that [`Self::bpobj_decr_empty`] decrements. `None` if absent.
    features_write_obj: Option<u64>,
    /// B5 (99.08 P1.5): the pool's `head_errlog` top ZAPs (C
    /// `spa_errlog_scrub` / `spa_errlog_last`, pool dir keys
    /// `errlog_scrub` / `errlog_last`) — each maps a head dsobj (the C
    /// `zap_update_int_key` hex form) to that head's per-dataset errlog ZAP.
    /// [`Self::delete_dataset_errlog`] removes the destroyed head's entry +
    /// frees its per-ds ZAP (C `spa_delete_dataset_errlog`, spa_errlog.c
    /// 1367-1371, the LAST object of C's destroy). `None` on a B→A pool (OX
    /// create lays down no errlogs) — C creates its own lazily on import.
    errlog_scrub: Option<u64>,
    errlog_last: Option<u64>,
    /// P3.1 (99.08): the refuse-never-corrupt gate (evaluated at open —
    /// `evaluate_mutate_gate`; the mutating verbs' entry check is
    /// [`Self::check_mutate_gate`]). `Modeled` for a pool whose active
    /// features and dataset properties are inside OX's modeled set; `Refused`
    /// (with the first violation named) otherwise.
    mutate_gate: MutateGate,
    /// The dataset record state (the `INCONSISTENT` flag + the resume state)
    /// **as last persisted to disk**, per dsobj — the baseline
    /// [`Self::sync`] diffs against, so a receive's `INCONSISTENT` flag /
    /// resume state (C `dmu_recv_begin_sync` / `save_resume_state`) and their
    /// clearing (C `dmu_recv_end_sync`) survive a pool close→open: `sync`
    /// rewrites any dataset whose current state differs from the baseline
    /// (the OLD layout carries both in the block-0 extras, the NEW layout
    /// the flag in the dataset bonus + the state in the pool dir's
    /// `resume_token_<dsobj>` key). A missing entry is a dataset created
    /// this session: its baseline is `(false, None)` (a fresh dataset is
    /// consistent with no resume state), so creation never forces a write.
    persisted: BTreeMap<u64, (bool, Option<ResumeToken>)>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Submodules (split out of this file; the facade re-exports everything so
// the public surface of `dsl::pool` is unchanged)
// ─────────────────────────────────────────────────────────────────────────────
mod access;
mod clones;
mod create;
mod create_ds;
mod croot;
mod destroy;
mod import;
mod layout;
mod objsets;
mod open;
mod records;
mod snaps;
mod space;
mod sync;
mod upgrade;

use croot::*;
use import::*;
use layout::*;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests;

#[cfg(test)]
mod dslpool_size_probe {
    use core::mem::size_of;
    #[test]
    fn print_fields() {
        eprintln!("DslPool total: {} B", size_of::<super::DslPool>());
        eprintln!("  Box<DmuSuperblock>: {} B", size_of::<Box<crate::dmu::space::DmuSuperblock>>());
        eprintln!("  String:              {} B", size_of::<String>());
        eprintln!("  BTreeSet<u64>:       {} B", size_of::<std::collections::BTreeSet<u64>>());
        eprintln!("  BTreeMap<u64,Box<DslDataset>>: {} B", size_of::<std::collections::BTreeMap<u64,Box<crate::dsl::dataset::DslDataset>>>());
        eprintln!("  DslExecutor:         {} B", size_of::<super::DslExecutor>());
        eprintln!("  ArcCache:            {} B", size_of::<crate::arc::ArcCache>());
        eprintln!("  Vec<SyncJob>:        {} B", size_of::<Vec<super::SyncJob>>());
        eprintln!("  BTreeMap<u64,u64>:   {} B", size_of::<std::collections::BTreeMap<u64,u64>>());
        eprintln!("  Vec<MosBlock>:       {} B", size_of::<Vec<super::layout::MosBlock>>());
        eprintln!("  DslLayout:           {} B", size_of::<super::DslLayout>());
    }
}
