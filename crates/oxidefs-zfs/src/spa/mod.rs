//! Storage Pool Abstraction (SPA) — Layer 2: the pool lifecycle.
//!
//! The SPA layer manages the lifecycle of storage pools: creation, import,
//! sync, export, destruction, and status reporting. It composes the fixed
//! lower layers into the pool (PLAN §8, the composer): the vdev tree,
//! the labels (on-disk identity, [`crate::vdev::label`]), the txg engine —
//! and the data layers the pool owns: the ARC ([`crate::arc`]), the DMU
//! address space ([`crate::dmu`]), the ZAP name maps ([`crate::zap`]), and
//! the dataset layer ([`DslPool`] — the MOS, objset 1).
//!
//! # Model
//!
//! The vdev tree is a **flat pre-order table** ([`Spa::vdevs`]) where the
//! root is index 0 and each entry's `children` / `parent` / `top` are
//! `NonZeroU64` internal ids (`flat index + 1`). This mirrors OpenZFS's
//! `vdev_id` (0-based, pre-order) without requiring `Vdev: Clone`.
//!
//! Devices are **owned** (`Arc<dyn BlockIo>`): the pool keeps the leaf
//! devices alive for its lifetime, exactly as OpenZFS keeps each vdev's
//! `vd` reference (C `spa->spa_vdev->vd`, refcounted via the vdev
//! reference API). Callers may keep their own `Arc` to the same device —
//! see `Arc<dyn BlockIo>::from_concrete` (`oxidefs_kernel::blockio`).
//!
//! # The address space (the label translation)
//!
//! The data layers address the pool as `[0, data_region_size)` — the DMU
//! superblock at pool offset 0, data from 1 MiB — where
//! `data_region_size = psize − VDEV_LABEL_START_SIZE − VDEV_LABEL_END_SIZE`
//! (a mirror's is bounded by its smallest leg). The leaf devices carry the
//! on-disk identity (labels + uberblock ring) in their first and last
//! `VDEV_LABEL_START_SIZE` / `VDEV_LABEL_END_SIZE` bytes, so the data
//! region sits between the label regions, never touching them.
//! [`PoolExecutor`] performs the translation (pool offset `o` → device
//! `o + VDEV_LABEL_START_SIZE`) and the mirror fan-out (PLAN §4.6):
//! writes to every leg, reads from the first good leg.
//!
//! # Parity notes (pinned to the C reference)
//!
//! - [`Spa::create`] mirrors `spa_create` → `vdev_state_update(OPEN)` →
//!   duplicate-leg check (a device passed as two legs in one create is
//!   refused) + the per-leaf in-use check → `dsl_pool_create` (the MOS + name map
//!   + root dataset, written to the data region) → `vdev_label_init` (the
//!   label writes) → the first `spa_sync` → `vdev_config_sync`. The data
//!   lands before the identity — the crash-consistent order: the labels
//!   carry an importable (real) uberblock only once the data is in place.
//! - [`Spa::import`] mirrors `spa_load`: read the best label config, rebuild
//!   the vdev table, load the best uberblock, verify `ub_guid_sum`, then
//!   `dsl_pool_init` (rebuild the datasets from the name map + block 0).
//!   [`Spa::import_opts`] adds the `zpool import` surface: the guid check
//!   (C `zfs_ioc_pool_import`), the ACTIVE-state gate (C `-F`), and the
//!   rename (C `newname`, on-disk identity keeps the original name).
//! - [`Spa::tryimport`] mirrors `spa_tryimport`: read-only label probe,
//!   deduped by `pool_guid`, no state change.
//! - [`Spa::sync`] mirrors `spa_sync`: the data layers first (C
//!   `dsl_pool_sync`), then update the uberblock for the current txg and
//!   run the even/odd label sync protocol.
//! - [`Spa::export`] mirrors `spa_export`: commit the data layers, write
//!   the labels with `POOL_STATE_EXPORTED` (C `spa_unload`), close the
//!   vdevs; a second export is refused (C `spa_lookup` ENOENT).
//! - [`Spa::destroy`] mirrors `spa_destroy`: refuse with EBUSY while
//!   non-root datasets remain (C `zpool destroy` without `-f`), reclaim
//!   them on force, clear the leaf labels (C
//!   `vdev_label_init(..., VDEV_LABEL_REMOVE)` ends with unlabelled
//!   devices), and export.

mod executor;

use core::cmp::Ordering;
use core::num::NonZeroU64;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::cabi::ZpoolScrubStat;
use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::{Arc, Mutex};
use oxidefs_kernel::time::TimeSource;
use oxidefs_kernel::EntropySource;
use oxidefs_nvpair::Nvlist;

use crate::arc::ArcCache;
use crate::dmu::phys::{blkptr_raw_from_bytes, blkptr_raw_to_bytes};
use crate::dmu::space::DATA_START;
use crate::dsl::DslExecutor;
use crate::dsl::{
    resilver_copy_slice, resilver_full_region, scrub_block, scrub_block_raidz, DslScan,
    DslScanState, ScrubBlockOutcome, MOS_OBJSET_ID, POOL_SCAN_RESILVER, POOL_SCAN_SCRUB,
};
use crate::dsl::{DslDataset, DslPool, TopSpaceImport};
use crate::io::blkptr::BlkPtr;
use crate::io::error::ZioError;
use crate::io::zio::ZioExecutor;
use crate::txg::TxgManager;
use crate::vdev::label::{
    vdev_config_generate, vdev_config_sync, vdev_label_clear, vdev_label_init,
    vdev_label_read_best_config, vdev_mos_config_generate, vdev_uberblock_load, Uberblock,
    VdevZapLayout, POOL_STATE_ACTIVE, POOL_STATE_DESTROYED, POOL_STATE_EXPORTED,
};
use crate::vdev::{
    ashift_candidates, vdev_close, vdev_open, AllocBias, Vdev, VdevKind, VDEV_LABEL_END_SIZE,
    VDEV_LABEL_START_SIZE,
};

pub use executor::{
    DraidExecutor, LegExecutor, PoolExecutor, RaidzExecutor, TopRouter,
};

/// Wall-clock seconds from nanoseconds (the `ub_timestamp` unit).
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// The per-`Spa::sync` RESILVER slice quantum (K7-2 / K7-5): the number of
/// bytes of the fresh leg's data region copied per `Spa::sync` (C
/// `dsl_scan_setup_check`'s per-txg hook — the `replacing` window is
/// observable across syncs, and a crash mid-resilver resumes from the stored
/// offset). Sized so the tests' 12 MiB data region (`PSIZE` 16 MiB minus the
/// 4 MiB start-label region) spans a small but >1 number of syncs (3 with this
/// 4 MiB quantum), keeping the test loop short while still exercising the
/// multi-sync `replacing` window.
const RESILVER_QUANTUM: u64 = 4 * 1024 * 1024; // 4 MiB per sync

/// Pool state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaState {
    /// The pool is imported and accepting I/O.
    Open,
    /// The pool has been exported (or destroyed).
    Closed,
}

/// Pool feature surface (`spa_feature_*`) — populated by later layers.
#[derive(Debug, Clone)]
pub struct SpaFeatures;

/// Storage Pool Abstraction: an open (or closed) pool.
pub struct Spa {
    /// Pool name.
    pub name: String,

    /// Pool state.
    pub state: SpaState,

    /// Pool GUID (`spa->spa_guid`; the root vdev's guid).
    pub guid: u64,

    /// Flat pre-order vdev table; index == the C `vdev_id` (root is 0).
    pub vdevs: Vec<Vdev>,

    /// Per-vdev leaf device (shared ownership; the pool keeps the device
    /// alive); `None` for non-leaf entries. Each leaf device is wrapped in
    /// a [`crate::spa::executor::FaultedBlockIo`] (see
    /// [`Self::fault_flags`]) so the executor's leg list and this table
    /// share the same underlying device + fault flag.
    pub devices: Vec<Option<Arc<dyn BlockIo>>>,

    /// Per-leaf fault flag (C `vdev_state`'s `OFFLINE`/`FAULTED` set for a
    /// leg via `zpool offline -f` / `zpool fault`, `spa_vdev_fault`).
    /// `Some(flag)` for leaf entries (mirrors [`Self::devices`]); `None`
    /// for non-leaves (tops, the root, `replacing` nodes). The flag is
    /// shared with the executor's leg list (both hold a `FaultedBlockIo`
    /// over the same underlying device + `Arc<AtomicBool>`), so flipping
    /// it takes effect on the next I/O without rebuilding the pool — the
    /// executor's read path then sees `BlockIoError::Io` from that leg and
    /// reconstructs from parity (C `vdev_raidz_reconstruct` /
    /// `vdev_draid`'s per-group reconstruction).
    pub fault_flags: Vec<Option<Arc<core::sync::atomic::AtomicBool>>>,

    /// Per-vdev leaf size in bytes (`psize`); 0 for non-leaf entries.
    pub psizes: Vec<u64>,

    /// Transaction group manager.
    pub txg: Arc<Mutex<TxgManager>>,

    /// The loaded / last-written uberblock.
    pub uberblock: Option<Uberblock>,

    /// Pool features.
    pub features: SpaFeatures,

    /// Pool creation txg (`ZPOOL_CONFIG_CREATE_TXG`).
    pub create_txg: u64,

    /// The per-vdev ZAP object layout (D1/D2): the fixed ids the pool
    /// allocated at create time for its `has_per_vdev_zaps` set (the root
    /// + first top + their leaves). Stamped into the MOS config object on
    /// every rewrite (create + the K7-4 `vdev_add` refresh); a top added
    /// after create owns **no** ZAPs, so the layout (created from the
    /// original leaf count) is kept as-is — [`vdev_mos_config_generate`
    /// bounds the `vdev_zap_*` keys to the vdevs this layout names.
    pub vdev_zaps: VdevZapLayout,

    // ── The pool's data layers (PLAN §8: the composer) ─────────────────
    /// The pool's address space as seen by the DMU/DSL layers: the smallest
    /// leaf's `psize` minus the two label regions (a mirror's is bounded by
    /// its smallest leg — C `vdev_mirror`).
    pub data_region_size: u64,

    /// The ARC admission target for the pool's buffers (bytes; C
    /// `arc_target` — the MVP fixed target, a quarter of the data region).
    pub arc_target: u64,

    /// The pool's dataset layer (C `spa->spa_dsl`): the MOS (objset 1), the
    /// name map, the datasets, the sync-task engine — and the pool's I/O
    /// backend (the [`PoolExecutor`] over the leaf devices, which keeps the
    /// leaves alive alongside [`Self::devices`]).
    ///
    /// Heap-boxed (kernel stack budget, 2026-12-13): `DslPool` is 856 B;
    /// inlined in `Spa` it inflates the `Spa` sret slot that every frame
    /// of the create/import chain carries. `Box` puts it on the heap —
    /// `.dsl.<method>` call sites keep working through `Box` auto-deref.
    pub dsl: Box<DslPool>,

    /// The leaf devices the DSL executor was built to write to — frozen at
    /// create / import time (the executor's leg list does **not** grow with a
    /// later [`Self::vdev_attach`], whose fresh leg "is not yet wired into
    /// the pool's write fan-out"). A topology op whose final `sync` re-packs
    /// the C-MOS after the executor was built (a `vdev_detach` / replace whose
    /// survivor is an attach-added leg) therefore leaves the non-fan-out legs
    /// with the pre-rewrite data while their labels already point at the new
    /// `ub_rootbp`; [`Self::catch_up_unreached_legs`] copies the data region
    /// from a fan-out leg to close that gap.
    fanout_legs: Vec<Arc<dyn BlockIo>>,

    /// Active scan state (K7-6): `None` when no scan is in progress or
    /// the scan has reached a terminal state (the caller may query
    /// [`Self::scan_status`] until the next [`Self::start_scan`]).
    scan: Option<ActiveScan>,

    /// Registered hot spares (C `spa->spa_spares.sav_vdevs[]`,
    /// spa.c:2433-2554). These are **not** in the main vdev table
    /// (`self.vdevs`): C keeps them in the separate `spa_aux` list, with
    /// `vd->vdev_parent == NULL` and `vd->vdev_top == vd` (self). They do
    /// **not** participate in the pool's `guid_sum` (C's `guid_sum` is
    /// computed over `spa->spa_vdev`'s children only, `spa.c:6714-6735`).
    /// The pool's config (C `spa_add_spares`, spa.c:6699-6736) attaches a
    /// `spares` nvlist array to the `vdev_tree` root naming them; C
    /// `zpool import` (`spa_import`, spa.c:7297-7311) reads the array and
    /// calls `spa_load_spares`. When a spare is activated
    /// ([`Self::activate_spare`], C `spa_spare_activate`, spa.c:8597), it
    /// is dropped from this list and its device becomes a regular leg of
    /// the pool's topology.
    spares: Vec<SpareInfo>,

    /// Registered L2ARC (cache) devices (C `spa->spa_l2cache.sav_vdevs[]`,
    /// spa.c:2555-2700). Like spares these are **not** in the main vdev
    /// table (`self.vdevs`) and do **not** fold into the pool's
    /// `guid_sum`: C keeps them in the separate `spa_aux` list with
    /// `vd->vdev_top == vd` (self) and `vd->vdev_aux = &spa_l2cache`,
    /// opens them separately (`vdev_open` + `l2arc_add_vdev`), and persists
    /// the list to the MOS `l2cache` object (C `DMU_POOL_L2CACHE`,
    /// `spa_sync_aux_dev` spa.c:10225-10266). The pool's config
    /// (C `spa_add_l2cache`, spa.c:6746-6800) attaches an `l2cache` nvlist
    /// array to the `vdev_tree` root; C `zpool import`
    /// (`spa_ld_open_aux_vdevs`, spa.c:5583-5598) reads the dir entry and
    /// calls `spa_load_l2cache`. `zpool status` (C `print_l2cache`,
    /// zpool_main.c:10433-10450) renders the `cache:` section from it.
    l2cache: Vec<L2CacheInfo>,
}

/// One top's scrub/repair semantics (C `dsl_scan_scrub_cb` dispatches the
/// repair hook on the top's vdev kind): a mirror top's legs carry identical
/// whole-block copies (repair = copy from a good leg); a RAID-Z top's legs
/// carry the striped row's columns (repair = combrec + the reconstructed
/// column's write-back).
enum ScanTop {
    /// A mirror / single-disk top (K7-3's per-leg read + copy repair).
    Mirror {
        /// The top's legs (leaf devices, in config order).
        legs: Vec<Arc<dyn BlockIo>>,
    },
    /// A RAID-Z top (C `vdev_raidz_io_done_verified` self-heal).
    Raidz {
        /// The RAID-Z executor over the top's legs (layout + the parity
        /// math + the repair writes).
        exec: RaidzExecutor,
    },
    /// A DRAID top (VDEV-3 / P2.29): the executor's per-group read +
    /// reconstruction + write-back is the repair path (C
    /// `vdev_draid_io_done` → `vdev_raidz_reconstruct` applied per
    /// group).
    Draid {
        /// The DRAID executor over the top's legs.
        exec: DraidExecutor,
    },
}

/// The in-progress scan state (K7-6): the [`DslScan`] state machine +
/// the block list being scanned + the I/O context (tops, base offset, txg).
struct ActiveScan {
    /// The scan state machine (C `dsl_scan_t`).
    scan: DslScan,
    /// The (bookmark, block pointer) pairs to scan (C `dsl_scan_recurse`
    /// traversal result; the MVP target is the MOS).
    blocks: Vec<(Zbookmark, BlkPtr)>,
    /// Index into [`Self::blocks`] of the next block to process (0 =
    /// start; `blocks.len()` = all done).
    cursor: usize,
    /// The pool's tops in the root's child order (each with its legs /
    /// RAID-Z executor — the per-block repair dispatch target).
    tops: Vec<ScanTop>,
    /// Per top, the leaf vdev table indices (0-based, into
    /// [`Spa::vdevs`]) in leg order — the checksum-stat targets a repaired
    /// block's bad legs fold into (C `vdev_handle_error`'s per-leaf
    /// `vs_checksum` increment).
    leaf_vdevs: Vec<Vec<u64>>,
    /// The label offset (C `VDEV_LABEL_START_SIZE`).
    base: u64,
    /// The transaction group the scan runs at.
    txg: Txg,
    /// The RESILVER (rebuild) context (K7-2 / K7-5): `Some` when the scan
    /// func is [`POOL_SCAN_RESILVER`] (a `replacing` node's fresh leg is
    /// being copied from the good leg, one bounded slice per
    /// [`Spa::sync`]), `None` for a block-based scrub.
    resilver: Option<ResilverCtx>,
}

/// The RESILVER (rebuild) context carried by an active scan (K7-2 / K7-5):
/// the source (good) leg, the destination (fresh) leg, the **allocated
/// runs** to copy (the DTL the fresh leg must be rebuilt — C
/// `vdev_resilver`'s dirty-txg-list over the allocated blocks, *not* the
/// whole device), the resumable cursor (advanced one bounded quantum per
/// [`Spa::sync`]), the per-sync slice quantum, and the tree-settlement
/// action to run when the copy completes.
///
/// The scan copies up to `quantum` bytes per sync, walking the runs in
/// offset order (C `dsl_scan_setup_check`'s per-txg hook — the `replacing`
/// window is observable across syncs, and a crash mid-resilver resumes from
/// the cursor rather than re-copying). When the cursor passes the last run
/// the scan [`DslScan::finish`]es and [`ResilverCompletion`] settles the
/// `replacing` node (C `vdev_replacement_remove` / the `mirror` settle).
struct ResilverCtx {
    /// The good (source) leg — the bytes are read from it.
    source: Arc<dyn BlockIo>,
    /// The fresh (destination) leg — the bytes are written to it.
    dest: Arc<dyn BlockIo>,
    /// The allocated runs to copy, `(start, size)` in data-region-relative
    /// bytes, in offset order (the DTL). `start` is relative to the data
    /// region; the device offset is `VDEV_LABEL_START_SIZE + start`. An
    /// empty list = a pool with no allocated space (nothing to rebuild —
    /// C a fresh leg of an empty pool is already complete).
    runs: Vec<(u64, u64)>,
    /// The cursor's current run index (`runs.len()` = past the last run).
    cursor_run: usize,
    /// Bytes already copied of the current run (the resume point within it).
    cursor_off: u64,
    /// The per-sync slice quantum (bytes per [`Spa::sync`]).
    quantum: u64,
    /// The settlement action to run when the copy completes (taken out on
    /// the completing sync). `None` once consumed.
    completion: Option<ResilverCompletion>,
}

impl ResilverCtx {
    /// Whether the cursor has passed the last run (the resilver is done).
    #[must_use]
    fn done(&self) -> bool {
        self.cursor_run >= self.runs.len()
    }

    /// The next contiguous sub-slice to copy (up to `quantum` bytes from the
    /// cursor, clamped to the current run's end), *without* advancing the
    /// cursor. `None` when the cursor has passed the last run (the resilver
    /// is done).
    ///
    /// The caller copies it and then [`Self::advance`]s past it — only after
    /// a *successful* copy — so a copy that fails leaves the cursor at the
    /// slice start (a retry re-copies that slice from its start: safe, never
    /// skips a region). Each sub-slice is contiguous within one run, so it is
    /// a single raw physical copy (the 256 KiB-chunked
    /// [`resilver_copy_slice`]).
    #[must_use]
    fn next_slice(&self) -> Option<(u64, u64)> {
        if self.done() {
            return None;
        }
        let (run_start, run_size) = self.runs[self.cursor_run];
        let take = core::cmp::min(self.quantum, run_size - self.cursor_off);
        if take == 0 {
            return None;
        }
        Some((run_start + self.cursor_off, take))
    }

    /// Advance the cursor past the `len` bytes just copied (from
    /// `self.cursor_off` in the current run), crossing into the next run when
    /// the current one is exhausted.
    fn advance(&mut self, len: u64) {
        if len == 0 || self.done() {
            return;
        }
        let mut run = self.cursor_run;
        let mut off = self.cursor_off + len;
        while run < self.runs.len() && off >= self.runs[run].1 {
            off -= self.runs[run].1;
            run += 1;
        }
        if run >= self.runs.len() {
            // Past the last run: the cursor is done.
            run = self.runs.len();
            off = 0;
        }
        self.cursor_run = run;
        self.cursor_off = off;
    }
}

/// The tree-settlement action a finished RESILVER runs (C: the `replacing`
/// node settles — the old leg is removed for a replace, both legs remain for
/// an attach — and, for a top-replace, the new leg takes over the old leg's
/// guid, C `vdev.c:1482-1490`). The indices are positions in the flat
/// pre-order vdev table at scan-start time (stable — no other topology op
/// mutates the table while the scan is in progress).
enum ResilverCompletion {
    /// `vdev_attach` (single → mirror): settle the `replacing` node into a
    /// `mirror` (both legs remain its children).
    Attach {
        /// The `replacing` node's index in the vdev table.
        replacing_idx: usize,
    },
    /// `vdev_replace`: remove the old leg (labels cleared) and the
    /// `replacing` node, and promote the new leg to the `replacing` node's
    /// position (its parent's child). `old_guid` is `Some` for a single-disk
    /// top-replace (the new leg takes over the old leg's guid — C
    /// `vdev.c:1482-1490`), `None` for a mirror-leg replace (fresh guid).
    Replace {
        /// The `replacing` node's index in the vdev table.
        replacing_idx: usize,
        /// The old leg's index in the vdev table.
        old_idx: usize,
        /// The new leg's index in the vdev table.
        new_idx: usize,
        /// The old leg's guid to hand over (top-replace only).
        old_guid: Option<u64>,
        /// The old leg's `psize` (for the label clear).
        old_psize: u64,
    },
}

/// Deterministic non-zero 64-bit GUID derived from `seed` and `index`
/// (FNV-1a mixed with the index).
///
/// OpenZFS uses `getrandom()` here; the parity oracle masks GUID values, so
/// a stable derivation is sufficient and keeps create/recreate reproducible.
fn guid_from_seed(seed: &str, index: u64) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in seed.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h = h.wrapping_add(index).wrapping_mul(FNV_PRIME);
    if h == 0 {
        1
    } else {
        h
    }
}

/// Create-failure rollback (audit finding: a create that dies between the
/// first data write and the final label sync leaves each leaf with a MOS
/// blob but no labels — not importable, but no longer fresh, i.e. an
/// invisible pool the device claims to carry). Clearing all four labels of
/// every leaf restores the fresh, unlabelled state — the same end state C
/// `zpool create`'s error path reaches — so a re-create (or any other user)
/// sees clean devices again.
///
/// Owned by [`Spa::create`] for the whole failure window; disowned on
/// success so [`Drop`] is a no-op. Cleanup is best-effort (it runs on the
/// way out, and its own I/O may fail) — the failures are counted into the
/// conclusive log line instead of panicking (a panic here would be a kernel
/// oops).
struct CreateRollback<'a> {
    /// Leaf devices and their `psize` (only entries with a device).
    leaves: &'a [(Arc<dyn BlockIo>, u64)],
    /// Pool name (for the log line).
    name: &'a str,
    /// `true` once create succeeded and the rollback is no longer owed.
    disowned: bool,
}

impl<'a> CreateRollback<'a> {
    fn new(leaves: &'a [(Arc<dyn BlockIo>, u64)], name: &'a str) -> Self {
        Self {
            leaves,
            name,
            disowned: false,
        }
    }

    /// Release the rollback obligation (create succeeded).
    fn disown(&mut self) {
        self.disowned = true;
    }
}

impl Drop for CreateRollback<'_> {
    fn drop(&mut self) {
        if self.disowned {
            return;
        }
        let mut cleared = 0usize;
        let mut failed = 0usize;
        for (dev, psize) in self.leaves {
            if vdev_label_clear(dev.as_ref(), *psize).is_ok() {
                cleared += 1;
            } else {
                failed += 1;
            }
        }
        log::error!(
            "pool `{}`: create failed before the identity was committed; \
             cleared {cleared} of {} leaf labels ({failed} failures) — the \
             leaves are back to their fresh, unlabelled state",
            self.name,
            self.leaves.len(),
        );
    }
}

// ─────────────────────────────────────────────────────────────────────
// Allocation classes (C `metaslab_class_t` — the `spa_normal_class` /
// `spa_special_class` / `spa_dedup_class` of `spa_misc.c`)
// ─────────────────────────────────────────────────────────────────────

/// A block's destination class for a pool that may carry a special top — the
/// C `metaslab_class_t` a zio's allocation lands in (C `zio.c:4439` calls
/// [`Self::preferred`], which returns one of the pool's class handles). The
/// engine models the three C classes; `Dedup` is present for C-faithful
/// routing even though the engine has no DDT (a DDT block on a dedup-less
/// pool with a special falls to `Special`, C `spa_preferred_class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AllocClass {
    /// The normal data class (C `spa_normal_class`) — the pool's data top(s).
    Normal,
    /// The special-vdev class (C `spa_special_class`) — the top whose label
    /// carries `alloc_bias = "special"` (VDEV_BIAS_SPECIAL). Holds the pool's
    /// **metadata** (and, when opted in, small data blocks) — the `special`
    /// section of `zpool status`.
    Special,
    /// The DDT (dedup) class (C `spa_dedup_class`). Inert here (no DDT); a
    /// DDT block on a dedup-less special pool routes to `Special` (C
    /// `spa_special_has_ddt` — a special top holds the DDT when dedup is off).
    Dedup,
}

/// The block-allocation routing predicate — a port of the fork's
/// `spa_preferred_class` (`zfs-2.4.5/module/zfs/spa_misc.c:2138`), the C
/// function that decides — for a zio allocating a block — which of the pool's
/// allocation classes serves it:
/// **metadata** goes to the special top, **data** to the normal top, and
/// small data blocks to the special top only when the dataset opts in
/// (`special_small_blocks` > 0). This is *the* "special function that routes
/// data depending on the presence of a special and the feature flags".
///
/// C-faithful semantics (mirroring C's ordering exactly):
/// 1. **DDT** (dedup) blocks: `Dedup` when dedup is on; else `Special` when
///    the special top exists (C `spa_special_has_ddt`); else `Normal`. (The
///    engine has no DDT — `dedup_on` is always false today — so a DDT block
///    on a special pool lands on `Special`, as C does.)
/// 2. **No special top** → `Normal` (C `!spa_has_special` — the
///    all-single-top / all-mirrors / all-RAID-Z case).
/// 3. **Metadata** object types (`DMU_OT_IS_METADATA(ot)`, `ot::is_metadata`)
///    — dnodes, ZAPs, the objset, DSL dir / props / dataset, space maps,
///    ZIL, … → `Special`. Plus the user-indirect levels
///    (`zfs_user_indirect_is_special && level > 0`) → `Special`.
/// 4. **Small data blocks**: `Special` only when the dataset's
///    `special_small_blocks` threshold covers the block (`size <= threshold`,
///    the C `zpl_smallblk`) **and** the special class is below its metadata
///    reserve (`special_alloc < special_space * (100 - reserve_pct) / 100`,
///    C `zfs_special_class_metadata_reserve_pct`, default **25**). This keeps
///    the special class's headroom for metadata (C: "leave a reserve
///    exclusively for metadata").
/// 5. Otherwise → `Normal`.
///
/// The defaults are C's: `zfs_user_indirect_is_special = TRUE` (spa_misc.c:441),
/// `zfs_special_class_metadata_reserve_pct = 25` (spa_misc.c:448), and
/// `special_small_blocks = 0` (the ZPL property default, `zfs_prop.c` — small
/// blocks do *not* go to the special top unless the dataset opts in).
#[must_use]
pub fn preferred_class(
    has_special: bool,
    dedup_on: bool,
    already_special: bool,
    ot: u8,
    level: u32,
    size: u64,
    special_small_blocks: u64,
    special_space: u64,
    special_alloc: u64,
) -> AllocClass {
    use crate::dmu::dnode::ot as dm_ot;

    // C `DMU_OT_IS_DDT(ot)` — the only DDT type (C `dmu.h:144`).
    let is_ddt = ot == dm_ot::DDT_ZAP;
    if is_ddt {
        if dedup_on && !already_special {
            return AllocClass::Dedup;
        }
        if has_special && !already_special {
            return AllocClass::Special;
        }
        return AllocClass::Normal;
    }

    // C `if (!spa_has_special(spa) || tried_special) return (normal);`
    if !has_special || already_special {
        return AllocClass::Normal;
    }

    // C `if (DMU_OT_IS_METADATA(objtype) ||
    //      (zfs_user_indirect_is_special && zp->zp_level > 0)) return (special);`
    // `zfs_user_indirect_is_special` is `B_TRUE` by default (spa_misc.c:441).
    if dm_ot::is_metadata(ot) || level > 0 {
        return AllocClass::Special;
    }

    // C small-block leg with the metadata reserve (spa_misc.c:2184-2191):
    //   if (zio->io_size <= zp->zp_zpl_smallblk) {
    //       metaslab_class_t *special = spa_special_class(spa);
    //       uint64_t limit = metaslab_class_get_space(special) *
    //           (100 - zfs_special_class_metadata_reserve_pct) / 100;
    //       if (metaslab_class_get_alloc(special) < limit) return (special);
    //   }
    // `zp->zp_zpl_smallblk` is the dataset's `special_small_blocks` property
    // (0 = off by default). The reserve default is 25 (spa_misc.c:448).
    if size <= special_small_blocks {
        let reserve_pct: u64 = 25; // C `zfs_special_class_metadata_reserve_pct`
        let limit = special_space.saturating_mul(100 - reserve_pct) / 100;
        if special_alloc < limit {
            return AllocClass::Special;
        }
    }

    AllocClass::Normal
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod preferred_class_tests {
    use super::*;
    use crate::dmu::dnode::ot;

    /// A dataset data block (plain-file contents) at level 0, no opt-in.
    fn data(size: u64, small: u64, sp_space: u64, sp_alloc: u64) -> AllocClass {
        preferred_class(
            true,
            false,
            false,
            ot::PLAIN_FILE_CONTENTS,
            0,
            size,
            small,
            sp_space,
            sp_alloc,
        )
    }

    /// A metadata block (any of the `ot_metadata == TRUE` types) at level 0.
    fn meta(o: u8) -> AllocClass {
        preferred_class(true, false, false, o, 0, 512, 0, 1 << 20, 0)
    }

    /// A large plain data block with no `special_small_blocks` opt-in goes to
    /// the normal top (C: the default routing — data → data leg).
    #[test]
    fn plain_data_default_is_normal() {
        assert_eq!(data(1 << 20, 0, 1 << 20, 0), AllocClass::Normal);
        assert_eq!(data(512, 0, 1 << 20, 0), AllocClass::Normal);
    }

    /// Every metadata object type routes to the special top, regardless of
    /// block size (C `DMU_OT_IS_METADATA(ot)` → special).
    #[test]
    fn metadata_types_go_to_special() {
        for o in [
            ot::OBJSET, // 11 — the MOS / dataset objset root
            ot::DNODE, // 10 — the dnode body
            ot::OBJECT_DIRECTORY, // 1 — a ZAP
            ot::DIRECTORY_CONTENTS, // 20 — a directory ZAP
            ot::DSL_DIR, // 12 — a DSL dir
            ot::DSL_PROPS, // 15
            ot::DSL_DATASET, // 16
            ot::ZNODE, // 17
            ot::SPACE_MAP, // 8 — a space-map body
            ot::BPOBJ, // 5 — the deferred-frees bpobj
            ot::PACKED_NVLIST, // 3
            ot::INTENT_LOG, // 9 — the ZIL
            ot::OBJECT_ARRAY, // 2 — the metaslab array
            ot::ZAP_METADATA, // 196 — a newtype metadata ZAP
            ot::UINT64_METADATA, // 195 — a newtype metadata UINT64
        ] {
            assert_eq!(
                meta(o),
                AllocClass::Special,
                "ot {o} must be a metadata type"
            );
        }
    }

    /// The data-block object types (C `ot_metadata == FALSE`) do **not** go to
    /// the special top by type — even small — without the `special_small_blocks`
    /// opt-in (the default is off).
    #[test]
    fn data_types_never_special_by_type() {
        for o in [
            ot::PLAIN_FILE_CONTENTS, // 19
            ot::ZVOL, // 23
            ot::PLAIN_OTHER, // 25
            ot::UINT64_OTHER, // 26
            ot::DEDUP, // 49
        ] {
            assert_eq!(
                preferred_class(true, false, false, o, 0, 512, 0, 1 << 20, 0),
                AllocClass::Normal
            );
        }
    }

    /// User-indirect levels (`zp->zp_level > 0`) route to the special top even
    /// for data-block types (C `zfs_user_indirect_is_special && level > 0`).
    #[test]
    fn user_indirect_levels_go_to_special() {
        let lvl = preferred_class(
            true,
            false,
            false,
            ot::PLAIN_FILE_CONTENTS,
            1,
            1 << 20,
            0,
            1 << 20,
            0,
        );
        assert_eq!(lvl, AllocClass::Special);
    }

    /// A **pool with no special top** routes every block (metadata or data) to
    /// the normal class — the single-top / mirror / RAID-Z case (C
    /// `!spa_has_special`). This is the case the 1482 byte-parity net covers:
    /// `preferred_class` must be a no-op (Normal) when there is no special.
    #[test]
    fn no_special_top_is_all_normal() {
        assert_eq!(
            preferred_class(false, false, false, ot::OBJSET, 0, 512, 0, 0, 0),
            AllocClass::Normal
        );
        assert_eq!(
            preferred_class(false, false, false, ot::PLAIN_FILE_CONTENTS, 0, 1 << 20, 1 << 20, 1 << 20, 0),
            AllocClass::Normal
        );
    }

    /// A DDT block: dedup on → Dedup; dedup off + special present → Special
    /// (C `spa_special_has_ddt`); dedup off + no special → Normal.
    #[test]
    fn ddt_routing() {
        assert_eq!(
            preferred_class(true, true, false, ot::DDT_ZAP, 0, 512, 0, 1 << 20, 0),
            AllocClass::Dedup
        );
        assert_eq!(
            preferred_class(true, false, false, ot::DDT_ZAP, 0, 512, 0, 1 << 20, 0),
            AllocClass::Special
        );
        assert_eq!(
            preferred_class(false, false, false, ot::DDT_ZAP, 0, 512, 0, 0, 0),
            AllocClass::Normal
        );
    }

    /// A **small data block** goes to the special top only when the dataset's
    /// `special_small_blocks` threshold covers it (C `size <= zpl_smallblk`).
    #[test]
    fn small_blocks_respect_the_property() {
        // 512 B data, dataset opts in at 8 KiB, special has room → Special.
        assert_eq!(data(512, 8 * 1024, 1 << 20, 0), AllocClass::Special);
        // 1 MiB data exceeds the 8 KiB threshold → Normal even with the opt-in.
        assert_eq!(data(1 << 20, 8 * 1024, 1 << 20, 0), AllocClass::Normal);
    }

    /// The **metadata reserve** (C `zfs_special_class_metadata_reserve_pct` =
    /// 25): a small data block still goes to the special top only while the
    /// special class is below `space * 75%`; once the special class is at or
    /// past that reserve, the small block falls to the normal top (C: "leave a
    /// reserve exclusively for metadata").
    #[test]
    fn metadata_reserve_gates_small_blocks() {
        let space = 1 << 20; // 1 MiB special top
        let limit = space * 75 / 100; // the C reserve boundary
        // Below the reserve boundary → the small block may use the special.
        assert_eq!(data(512, 8 * 1024, space, limit - 1), AllocClass::Special);
        // At / past the reserve boundary → the small block falls to normal.
        assert_eq!(data(512, 8 * 1024, space, limit), AllocClass::Normal);
        assert_eq!(data(512, 8 * 1024, space, space), AllocClass::Normal);
    }

    /// Once a zio has already tried the special class (a demotion / retry),
    /// C routes to the normal class (`tried_special`).
    #[test]
    fn tried_special_falls_to_normal() {
        assert_eq!(
            preferred_class(true, false, true, ot::OBJSET, 0, 512, 0, 1 << 20, 0),
            AllocClass::Normal
        );
    }
}

// ─────────────────────────────────────────────────────────────────────
// Submodules (split out of this file; the facade re-exports the shared
// helpers so the public surface of `spa` is unchanged)
// ─────────────────────────────────────────────────────────────────────
mod access;
mod build;
pub(crate) mod create;
mod export;
mod import;
mod l2cache;
mod scan;
mod spare;
mod sync;
mod vdev;

use l2cache::*;
use spare::*;

use build::*;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests;
