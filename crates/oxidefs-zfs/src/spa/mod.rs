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
use oxidefs_nvpair::Nvlist;

use crate::arc::ArcCache;
use crate::dmu::phys::{blkptr_raw_from_bytes, blkptr_raw_to_bytes};
use crate::dmu::space::DATA_START;
use crate::dsl::DslExecutor;
use crate::dsl::{
    resilver_full_region, scrub_blocks, DslScan, DslScanState, MOS_OBJSET_ID, POOL_SCAN_SCRUB,
};
use crate::dsl::{DslDataset, DslPool};
use crate::io::blkptr::BlkPtr;
use crate::io::error::ZioError;
use crate::txg::TxgManager;
use crate::vdev::label::{
    vdev_config_generate, vdev_config_sync, vdev_label_clear, vdev_label_init,
    vdev_label_read_best_config, vdev_mos_config_generate, vdev_uberblock_load, Uberblock,
    VdevZapLayout, POOL_STATE_ACTIVE, POOL_STATE_DESTROYED, POOL_STATE_EXPORTED,
};
use crate::vdev::{
    ashift_candidates, vdev_close, vdev_open, Vdev, VdevKind, VDEV_LABEL_END_SIZE,
    VDEV_LABEL_START_SIZE,
};

pub use executor::{LegExecutor, PoolExecutor, RaidzExecutor};

/// Map a ZIO error class to the workspace-wide error.
fn zio_err(e: ZioError) -> Error {
    e.to_oxidefs_error()
}

/// Wall-clock seconds from nanoseconds (the `ub_timestamp` unit).
const NANOS_PER_SEC: u64 = 1_000_000_000;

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
    /// alive); `None` for non-leaf entries.
    pub devices: Vec<Option<Arc<dyn BlockIo>>>,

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
    pub dsl: DslPool,

    /// Active scan state (K7-6): `None` when no scan is in progress or
    /// the scan has reached a terminal state (the caller may query
    /// [`Self::scan_status`] until the next [`Self::start_scan`]).
    scan: Option<ActiveScan>,
}

/// The in-progress scan state (K7-6): the [`DslScan`] state machine +
/// the block list being scanned + the I/O context (legs, base offset, txg).
struct ActiveScan {
    /// The scan state machine (C `dsl_scan_t`).
    scan: DslScan,
    /// The (bookmark, block pointer) pairs to scan (C `dsl_scan_recurse`
    /// traversal result; the MVP target is the MOS).
    blocks: Vec<(Zbookmark, BlkPtr)>,
    /// Index into [`Self::blocks`] of the next block to process (0 =
    /// start; `blocks.len()` = all done).
    cursor: usize,
    /// The mirror legs (leaf devices, in config order).
    legs: Vec<Arc<dyn BlockIo>>,
    /// The label offset (C `VDEV_LABEL_START_SIZE`).
    base: u64,
    /// The transaction group the scan runs at.
    txg: Txg,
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

impl Spa {
    /// Create a new RAID-Z pool over `leaves` with `nparity` parity columns
    /// (C `zpool create raidz <parity>… <data>…`).
    ///
    /// `nparity` is `1..=3` (C `VDEV_RAIDZ_MAXPARITY`); the first `nparity`
    /// legs are the parity columns and the rest are data. The pool needs at
    /// least `nparity + 1` legs (one data column plus the parity) — C
    /// `vdev_raidz_open`'s `EINVAL` on `vdev_children < nparity + 1`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] — a parity outside `1..=3`, or fewer than
    /// `nparity + 1` legs (C "invalid vdev specification");
    /// plus [`Self::create`]'s errors.
    pub fn create_raidz(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        nparity: u8,
        time: &dyn TimeSource,
    ) -> OxideResult<Spa> {
        let max = crate::vdev::raidz_math::VDEV_RAIDZ_MAXPARITY as u8;
        if nparity < 1 || nparity > max || leaves.len() < nparity as usize + 1 {
            return Err(Error::InvalidArgument);
        }
        Self::create_impl(name, leaves, nparity, time)
    }

    /// Create a new pool over `leaves` (each `(path, kind, device, psize)`).
    ///
    /// Each leaf kind must be [`VdevKind::Disk`] or [`VdevKind::File`]; one
    /// leaf produces `root → leaf`; more than one produces `root → mirror →
    /// leaves` (the MVP surface). Use [`Self::create_raidz`] for a RAID-Z
    /// pool (`root → raidz → leaves`).
    ///
    /// Mirrors the C create path: build the vdev table, open the vdevs, open
    /// txg 1, generate the config, then the duplicate-leg check and the
    /// per-leaf in-use check; then
    /// `dsl_pool_create` (the MOS + name map + root dataset, written to the
    /// data region); then — per leaf — `vdev_label_init` and
    /// `vdev_config_sync` (even labels → uberblock → odd labels). The data
    /// lands before the identity: the pool is importable only after the
    /// final config sync has written the real uberblock.
    pub fn create(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
    ) -> OxideResult<Spa> {
        Self::create_impl(name, leaves, 0, time)
    }

    /// The shared create body. `parity == 0` is the mirror/single surface;
    /// `parity > 0` builds a RAID-Z pool (see [`Self::create_raidz`]).
    fn create_impl(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        parity: u8,
        time: &dyn TimeSource,
    ) -> OxideResult<Spa> {
        if name.is_empty() || leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // Only disk and file leaves can be created (OpenZFS `S_ISBLK` vs
        // `S_ISREG`); the rest of the kind set is import-only / refused.
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        let pool_guid = guid_from_seed(name, 0);
        // The constants 1 and 2 always fit; the `let-else` form keeps the
        // conversion panic-free (a panic here would be a kernel oops).
        let Ok(top_id) = NonZeroU64::try_from(2) else {
            return Err(Error::InvalidArgument);
        };
        let Ok(root_id) = NonZeroU64::try_from(1) else {
            return Err(Error::InvalidArgument);
        };

        // ── Flat pre-order vdev table (root at index 0) ──────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        let mut root = Vdev::new_root()?;
        root.guid = pool_guid;
        vdevs.push(root);
        devices.push(None);
        psizes.push(0);

        if parity == 0 && leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, guid_from_seed(path, vdevs.len() as u64))?;
            // Single-leaf pool: the leaf is its own vdev top.
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            vdevs.push(leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        } else if parity > 0 {
            // A RAID-Z top (C `zpool create raidz`): `root → raidz → legs`.
            // The first `parity` legs are the parity columns, the rest data
            // (the legs keep the user's config order; the executor maps window
            // `0..parity` → parity, `parity..` → data).
            let mut raidz = crate::vdev::raidz::raidz_new(None, guid_from_seed(name, 1))?;
            raidz.nparity = parity;
            raidz.top = Some(top_id); // the raidz is its own top
            raidz.parent = Some(root_id);
            vdevs.push(raidz);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, vdevs.len() as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let raidz_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - raidz_idx - 1);
            for i in raidz_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[raidz_idx].children = children;
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = guid_from_seed(name, 1);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            vdevs.push(mirror);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, vdevs.len() as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let mirror_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - mirror_idx - 1);
            for i in mirror_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[mirror_idx].children = children;
        }
        vdevs[0].children = vec![top_id];

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────────────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i])?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // ── txg 1 ────────────────────────────────
        let txg = Arc::new(Mutex::new(TxgManager::new(name)));
        let txg_number = txg.lock().open().lock().number;

        // ── uberblock (the first `spa_sync`'s payload) ──────────────────
        let mut ub = Uberblock::new();
        // C `spa_create` seeds the template with `spa_uberblock.ub_version =
        // version` (SPA_VERSION); `uberblock_update` deliberately leaves
        // `ub_version` alone, so the stamped value survives into every sync.
        ub.ub_version = crate::vdev::label::SPA_VERSION;
        ub.update(
            txg_number,
            vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        // ── In-call duplicate leaves (C: `zpool create` rejects the same
        //    device twice) ────────────────────────────────────
        // The per-leaf `vdev_inuse` check below only sees *existing*
        // labels; a device passed as two legs of one create is still
        // fresh at check time, so detect the shared allocation before
        // anything is written (the old label-first ordering caught this
        // as a side effect of leg 1's label write).
        let legs_arcs: Vec<&Arc<dyn BlockIo>> = devices.iter().flatten().collect();
        for i in 0..legs_arcs.len() {
            for j in (i + 1)..legs_arcs.len() {
                if Arc::ptr_eq(legs_arcs[i], legs_arcs[j]) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── Per leaf: in-use check (C `vdev_inuse` ordering) ────────
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                if vdev_label_read_best_config(dev.as_ref(), psizes[i])
                    .map_err(zio_err)?
                    .is_some()
                {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── The pool's data layers (C `spa_create` → `dsl_pool_create`) ─
        // The MOS (objset 1), the name map, and the root dataset are
        // written to the data region *before* the pool's identity is
        // committed to the labels — the crash-consistent order: the data
        // first, the identity last (PLAN §7.4).
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let data_region_size = if is_raidz {
            // A RAID-Z's pool address space is its **data capacity** (C
            // `vdev_raidz_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — the DMU must not hand out
            // more data than the data legs hold.
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        if data_region_size < DATA_START {
            return Err(Error::NoSpaceLeft); // the leaf is too small for the pool
        }
        // The space-map / allocator offset space is the top's **full asize**
        // (C `vdev_raidz_map_alloc` indexes legs by asize rows across all
        // columns — parity included; the metaslab covers `vd->vdev_asize`),
        // decoupled from the reported pool size (the data capacity above).
        // `data_region_size` is passed through unchanged for non-RAID-Z tops
        // (C `vdev_default_asize`: asize == psize).
        let space_asize = if is_raidz {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        // The per-block reservation scale (C `vdev_psize_to_asize` at the
        // metaslab layer): a block reserves its data sectors plus its rows'
        // parity sectors — what keeps two adjacent asize blocks from aliasing
        // the same leg region. Non-RAID-Z tops reserve psize 1:1.
        let raidz_scale = is_raidz.then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: vdevs[top_idx].children.len() as u64,
        });
        let arc_target = default_arc_target(data_region_size);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        // The per-vdev ZAP layout: a single source of truth for the D1/D2
        // objects this create allocates (the `history` object, the
        // `vdev_zap_map` / `log_spacemap_zap` / root / top / one-per-leaf ZAPs,
        // and the `ms_unflushed` object). The MOS config keys it stamps and the
        // dnodes `create_with_config` allocates must reference the **same** ids,
        // so both derive from this layout (computed once here, threaded into the
        // two `vdev_mos_config_generate` calls and the `create_with_config` below
        // — the `has_per_vdev_zaps` sentinel and the `vdev_zap_map` object land
        // together, as the C import gate requires). `now` is the wall-clock
        // seconds used for the history record and the crrd `txg_log_time` tables
        // (C `gethrestime_sec()`).
        let vdev_zaps = VdevZapLayout::for_vdevs(&vdevs);
        let now = time.wallclock_ns() / NANOS_PER_SEC;
        // The C-importable MOS object graph (K2a Step 2): the pool dir, the
        // special dirs ($MOS/$ORIGIN/$FREE), the root + $ORIGIN datasets, the
        // free bpobj, the D1/D2 objects, and the packed config nvlist — the full
        // layout a C `zpool import` reads.
        //
        // The MOS config object (`DMU_POOL_CONFIG`) carries the **MOS** flavor
        // (`vd == rvd`): the `vdev_tree` starts at the *root* vdev, there is no
        // pool-level `guid`/`top_guid`, and it stamps the `has_per_vdev_zaps`
        // sentinel plus the per-vdev `vdev_zap_*` keys (the `[`VdevZapLayout`]`
        // objects above). A C `zpool import` reads this as its trusted config
        // and sets `spa_root_vdev` to the tree's top node, so that node's guid
        // (the root's, == `pool_guid`) must equal the label's `pool_guid`. The
        // vdev-label config (`config`, the `vd != rvd` flavor) is written to the
        // labels below and stays separate.
        let mos_config = vdev_mos_config_generate(
            &vdevs,
            name,
            pool_guid,
            txg_number,
            POOL_STATE_ACTIVE,
            txg_number,
            None, // the metaslab_array object does not exist until the first sync
            &vdev_zaps,
        );
        let config_packed = mos_config.pack_xdr();
        // The `DslPool::create_with_config` below is the first write to the
        // leaves; anything from here to the final label sync that fails must
        // not leave half-labelled devices (the pool would be neither
        // importable nor fresh). The guard owns that rollback for every
        // remaining `?` in this function, and is disowned on success.
        let label_leaves: Vec<(Arc<dyn BlockIo>, u64)> = devices
            .iter()
            .zip(psizes.iter())
            .filter_map(|(dev, psize)| dev.as_ref().map(|d| (Arc::clone(d), *psize)))
            .collect();
        let mut rollback = CreateRollback::new(&label_leaves, name);
        let mut dsl = DslPool::create_with_config(
            name,
            &config_packed,
            space_asize,
            vdevs[0].ashift() as u64,
            raidz_scale,
            &vdev_zaps,
            now,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs),
            Txg::from_u64(txg_number),
        )?;

        // ── The C-compatible MOS root (K8a, PLAN_K8 §2 Step 1) ───────
        // Assemble + write the `objset_phys_t` (the MOS meta-dnode + the
        // dnode-array block(s) holding the MOS object dnodes) to the data
        // region, then point the uberblock's `ub_rootbp` at it. This keeps
        // the crash-consistent order: the data first, then the identity that
        // references it (PLAN §7.4 — the labels are written after, below).
        // Without this, `ub_rootbp` is a HOLE and a C `zpool import` panics
        // in `zio_buf_alloc(0)` (the K8a first-hop wedge).
        //
        // The per-dataset data objset (K8b): a fresh pool has a second
        // objset (`os_type == DMU_OST_ZFS`) for the root dataset, wired
        // through its `ds_bp` — otherwise a C `zfs list` / `zfs get type`
        // reads a zero objset and `abort()`s. Assembled + wired **before**
        // `assemble_mos_root` so the patched bonus is the one packed into the
        // MOS dnode array C reads.
        let dsl_txg = Txg::from_u64(txg_number);
        let data_root_bp = dsl.assemble_data_objset_root(dsl_txg)?;
        dsl.wire_root_dataset_bp(dsl_txg, data_root_bp)?;
        dsl.assemble_mos_root(dsl_txg)?;
        dsl.sync(dsl_txg)?;
        // K9 item 5 (config stamp): the `metaslab_array` object created by
        // the sync above must be named in both configs the C reader sees —
        // the vdev-label config (written below) and the MOS config object
        // (the trusted config a C `zpool import` prefers over the labels).
        // A stale `0` makes C re-seed all-free space maps and
        // double-allocate the C-MOS blocks.
        let ms_array = dsl.metaslab_array_obj();
        if let Some(ms_array) = ms_array {
            let updated_mos_config = vdev_mos_config_generate(
                &vdevs,
                name,
                pool_guid,
                txg_number,
                POOL_STATE_ACTIVE,
                txg_number,
                Some(ms_array),
                &vdev_zaps,
            );
            dsl.rewrite_mos_config(&updated_mos_config.pack_xdr(), dsl_txg)?;
            // The rewrite changed packed bytes (the config record + body
            // block) after the sync's last pack — re-pack in place to
            // refresh the array's checksums over the new bytes (a C reader
            // verifies the record's block checksum when it reads the
            // config object; the stale one would fail verify).
            dsl.assemble_mos_root(dsl_txg)?;
        }
        // The sync above (and the config stamp, when it ran) repacked the
        // C-MOS in place — the last pack is now the pool's final durable
        // root. The label's `ub_rootbp` must be *that* root: the
        // pre-sync root carried here before would hold stale block
        // checksums (the sync's pack re-wrote the array with the
        // space-map objects' records), and the import's root read would
        // fail verify (`BadChecksum`). The offset is stable (in-place);
        // only the checksums refresh.
        // A C-model pool has a packed root after the sync above; the
        // `let-else` form keeps this failure panic-free (a panic here would
        // be a kernel oops).
        let Some(mos_root) = dsl.last_mos_root() else {
            return Err(Error::Io);
        };
        // The durable allocator state must account for the C-MOS blocks
        // just allocated: without this commit, a reopen resumes the bump
        // cursor at the C-MOS zone's start and hands those blocks to new
        // objects (the K4 B→A clobber — the child dataset's objects
        // overwrote the C-visible dnode array). Crash order: the data is
        // all durable now, so the superblock (the data's commit point)
        // precedes the labels that reference it.
        dsl.persist_superblock(dsl_txg)?;
        ub.ub_rootbp
            .copy_from_slice(&blkptr_raw_to_bytes(&mos_root.to_raw()));

        // ── Per leaf: label init, then the config sync protocol ────────
        // `vdev_label_init` writes the spa uberblock template with its
        // txg forced to 0; a fresh pool has a zeroed uberblock.
        // The head `guid` of each leg's label is **that leg's own guid**
        // (C `spa_config_generate`: `guid = vd->vdev_guid` for the vdev
        // being labelled), so the config is generated per leaf.
        let template = Uberblock::new();
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                );
                vdev_label_init(dev.as_ref(), psizes[i], &config, &template).map_err(zio_err)?;
            }
        }
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                );
                vdev_config_sync(dev.as_ref(), psizes[i], vdevs[i].ashift(), &config, &ub)
                    .map_err(zio_err)?;
            }
        }

        // The identity is committed to every leaf; the pool is importable and
        // the rollback obligation is over.
        rollback.disown();

        Ok(Spa {
            name: name.to_string(),
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg: txg_number,
            data_region_size,
            arc_target,
            dsl,
            scan: None,
        })
    }

    /// Import (open) an existing pool over `leaves` — the engine bridge's
    /// fast path ([`crate::SpaPool::open`]'s re-import).
    ///
    /// Reads the best label config from the first device, rebuilds the vdev
    /// table from `vdev_tree`, matches leaves by path, loads the best
    /// uberblock, and verifies the guid sum (C `BAD_GUID_SUM`).
    ///
    /// Check-free by design: no guid verification, no rename, and the
    /// ACTIVE-state gate is bypassed — this is the re-import fast path
    /// (the bridge has already committed to this pool; C's registered-pool
    /// open never requires `-F`). A `POOL_STATE_DESTROYED` pool is
    /// refused on **every** path (C never re-imports a destroyed pool
    /// except via `zpool import -Df`, which is unsupported). Use
    /// [`Self::import_opts`] for the `zpool import` option surface.
    pub fn import(leaves: Vec<(String, Arc<dyn BlockIo>, u64)>) -> OxideResult<Spa> {
        Self::import_opts(leaves, None, None, true)
    }

    /// Probe for importable pools (C `spa_tryimport`): read each leaf's
    /// best label config (read-only — nothing is opened, written, or
    /// mutated), keep the configs that carry a pool name + guid (C's
    /// tryimport nvlist: `POOL_NAME` + `pool_guid`), and dedupe by
    /// `pool_guid` (a mirror's legs all report the same pool).
    ///
    /// The result is sorted by pool name (deterministic CLI rendering).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no devices;
    /// - the mapped ZIO error on a label read.
    pub fn tryimport(leaves: Vec<(String, Arc<dyn BlockIo>, u64)>) -> OxideResult<Vec<Nvlist>> {
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut candidates: BTreeMap<u64, Nvlist> = BTreeMap::new();
        for (_, dev, psize) in &leaves {
            let config = match vdev_label_read_best_config(dev.as_ref(), *psize).map_err(zio_err)? {
                Some(config) => config,
                None => continue,
            };
            // C `zpool import` never lists a destroyed pool as a
            // candidate (only `zpool import -Df` sees it, which this
            // probe has no surface for) — skip it, so a pool C
            // `zpool destroy`ed stays out of the scan (C: "no pools
            // available to import").
            if config.get_u64("state") == Some(POOL_STATE_DESTROYED) {
                continue;
            }
            // A parsable pool config carries both (C `spa_tryimport`
            // nvlist: `POOL_NAME` + `pool_guid`); a partial one is not a
            // candidate.
            match config.get_string("name") {
                Some(n) if !n.is_empty() => {}
                _ => continue,
            }
            let guid = match config.get_u64("pool_guid") {
                Some(guid) => guid,
                None => continue,
            };
            candidates.entry(guid).or_insert_with(|| config.clone());
        }
        let mut out: Vec<Nvlist> = candidates.into_values().collect();
        out.sort_by(|a, b| {
            a.get_string("name")
                .unwrap_or("")
                .cmp(b.get_string("name").unwrap_or(""))
        });
        Ok(out)
    }

    /// Import (open) an existing pool over `leaves` with the
    /// `zpool import` option surface (C `zfs_ioc_pool_import` →
    /// `spa_import`):
    ///
    /// - `expect_guid` — when `Some`, the label's `pool_guid` must match
    ///   (C `zfs_ioctl.c`: `zc_guid` must equal the config's guid →
    ///   EINVAL);
    /// - `rename` — import under a different name (C's `newname` pool
    ///   property). The on-disk dataset identity (the MOS name map / dir
    ///   tree) keeps the **original** name — only the namespace name
    ///   changes;
    /// - `force` — import a pool whose labels still say ACTIVE (C
    ///   `zpool import -F`: "force import of an active or exported pool");
    ///   without it, an ACTIVE-state pool is refused (EBUSY).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no parsable pool on the first device
    ///   (the caller probes with [`Self::tryimport`]), or the label says
    ///   `POOL_STATE_DESTROYED` (C never imports a destroyed pool on the
    ///   non-`-D` path, regardless of `force`);
    /// - [`Error::InvalidArgument`] — a guid mismatch or a bad rename;
    /// - [`Error::TemporarilyUnavailable`] — the labels say ACTIVE and
    ///   `force` is false (EBUSY, C's "use -F");
    /// - [`Error::Corrupt`] — a bad label / guid sum;
    /// - the mapped ZIO error on a label read.
    pub fn import_opts(
        leaves: Vec<(String, Arc<dyn BlockIo>, u64)>,
        expect_guid: Option<u64>,
        rename: Option<&str>,
        force: bool,
    ) -> OxideResult<Spa> {
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // ── Best config from the first device (`vdev_label_read_config`)
        let config = vdev_label_read_best_config(leaves[0].1.as_ref(), leaves[0].2)
            .map_err(zio_err)?
            .ok_or(Error::PoolNotFound)?;

        let label_name = config
            .get_string("name")
            .ok_or_else(|| {
                crate::p07ab!("P07AB_IMP no name");
                Error::Corrupt
            })?
            .to_string();
        let pool_guid = config.get_u64("pool_guid").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no pool_guid");
            Error::Corrupt
        })?;
        let cfg_txg = config.get_u64("txg").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no txg");
            Error::Corrupt
        })?;
        let tree = config.get_nvlist("vdev_tree").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no vdev_tree");
            Error::Corrupt
        })?;

        // C `zfs_ioc_pool_import`: the userland-passed guid (from the
        // tryimport result) must match the label's pool guid.
        if let Some(expected) = expect_guid {
            if expected != pool_guid {
                return Err(Error::InvalidArgument);
            }
        }

        // C `zpool import -F`: refuse a pool whose labels still say ACTIVE
        // unless forced (it is live on this host — exporting it first is
        // the sanctioned path).
        if !force && config.get_u64("state") == Some(POOL_STATE_ACTIVE) {
            return Err(Error::TemporarilyUnavailable);
        }

        // C `zpool destroy` stamps `POOL_STATE_DESTROYED` in the surviving
        // labels and frees the MOS objects; C's `zpool import` refuses
        // such a pool on every non-`-D` path (the userland state filter,
        // and `vdev_validate`'s `state != POOL_STATE_ACTIVE` gate —
        // EBADF). `-Df` (verbatim import) is unsupported here, so a
        // destroyed pool never imports — even with `force`.
        if config.get_u64("state") == Some(POOL_STATE_DESTROYED) {
            return Err(Error::PoolNotFound);
        }

        // The namespace name (C's `newname`): the rename, or the label's.
        let name = match rename {
            Some(new) if !new.is_empty() => new.to_string(),
            _ => label_name.clone(),
        };

        // `create_txg` is stamped on the top vdev node (oracle label); older
        // labels carry it at the top level — prefer the node's copy.
        let create_txg = tree
            .get_u64("create_txg")
            .or_else(|| config.get_u64("create_txg"))
            .unwrap_or(cfg_txg);

        // ── Rebuild the flat pre-order table ──────────────────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        if tree.get_string("type") == Some("root") {
            // `spa_sync` form: the tree starts at the root vdev.
            build_node(tree, None, &leaves, &mut vdevs, &mut devices, &mut psizes).map_err(
                |e| {
                    crate::p07ab!("P07AB_IMP build_node(root) {e:?}");
                    e
                },
            )?;
        } else {
            // `vdev_label_init` form: the tree starts at the top vdev;
            // synthesize the root.
            let mut root = Vdev::new_root()?;
            root.guid = pool_guid;
            vdevs.push(root);
            devices.push(None);
            psizes.push(0);
            let top = build_node(
                tree,
                // `1` always fits; the `Option` form keeps this panic-free.
                NonZeroU64::try_from(1).ok(),
                &leaves,
                &mut vdevs,
                &mut devices,
                &mut psizes,
            )
            .map_err(|e| {
                crate::p07ab!(
                    "P07AB_IMP build_node(top type={:?}) {e:?}",
                    tree.get_string("type")
                );
                e
            })?;
            vdevs[0].children = vec![top];
        }

        // guid sums, bottom-up (must match the label's ub_guid_sum).
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i]).map_err(|e| {
                crate::p07ab!("P07AB_IMP vdev_open[{i}] kind={:?} {e:?}", vdevs[i].kind);
                e
            })?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // The top vdev's label-config hints (Klaras stamps `ashift`,
        // `metaslab_shift`, `asize`, `metaslab_array` on the top node): the
        // pool's own settings — install-time tunables that differ per C
        // installation (`vdev_file_logical_ashift`, the auto-ashift bounds,
        // `zfs_vdev_default_ms_shift`, …). They are the first source of truth
        // but are never *assumed*: the uberblock ring (below) and the space
        // maps (`c_root_superblock`'s `resolve_ms_shift` / `resolve_ashift`)
        // are on-disk evidence that confirms or overrides them.
        let top_node = if tree.get_string("type") == Some("root") {
            tree.get_nvlist_array("children")
                .ok_or_else(|| {
                    crate::p07ab!("P07AB_IMP root tree has no children array");
                    Error::Corrupt
                })?
                .first()
                .ok_or_else(|| {
                    crate::p07ab!("P07AB_IMP root tree children empty");
                    Error::Corrupt
                })?
        } else {
            &tree
        };
        let c_ashift_hint = top_node.get_u64("ashift");
        let c_ms_shift_hint = top_node.get_u64("metaslab_shift");
        let c_ms_array = top_node.get_u64("metaslab_array").filter(|&a| a != 0);
        let c_asize_hint = top_node.get_u64("asize").filter(|&a| a > 0);
        // The label top-node's `com.delphix:vdev_zap_top` (the vdev ZAP map's
        // parent — the ZAP holding `ms_unflushed_phys_txgs` / the log ZAP
        // pointer): addresses the C log-spacemap import state (K9 G3.3).
        let c_top_zap = top_node
            .get_u64("com.delphix:vdev_zap_top")
            .filter(|&z| z != 0);

        // ── Best uberblock across all leaves (`vdev_uberblock_load`) ─
        // The uberblock ring's slot size is `1 << (ashift + 1)` — a function
        // of the pool's `vdev_ashift`, an install-time tunable. C loads each
        // slot with its own ashift (a pool written with
        // `vdev_file_logical_ashift = 12` has 8 KiB slots that a hardcoded-9
        // read rejects at the embedded checksum → `PoolNotFound`), so probe
        // the valid range (label hint first, `ashift_candidates`) and keep the
        // best valid uberblock across every (leaf, candidate) pair. The
        // candidate that wins is the pool's actual ashift — apply it to the
        // leaves so the sync path writes matching slot sizes.
        let mut ub = None;
        let mut ub_ashift: Option<u64> = None;
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                for candidate in ashift_candidates(c_ashift_hint) {
                    let loaded = match vdev_uberblock_load(
                        dev.as_ref(),
                        psizes[i],
                        candidate as u32,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            crate::p07ab!(
                                    "P07AB_IMP vdev_uberblock_load leaf[{i}] psize={:#x} ashift={candidate} ERR {e:?} -> {:?}",
                                    psizes[i],
                                    zio_err(e)
                                );
                            return Err(zio_err(e));
                        }
                    };
                    if let Some(loaded) = loaded {
                        let better = ub
                            .as_ref()
                            .map_or(true, |b| Uberblock::compare(&loaded, b) > Ordering::Equal);
                        if better {
                            ub = Some(loaded);
                            ub_ashift = Some(candidate);
                        }
                    }
                }
            }
        }
        let ub = ub.ok_or(Error::PoolNotFound)?;
        // Apply the winning ashift to every leaf (all legs of a pool share one
        // ashift — C propagates the max up to the mirror/root): the sync path
        // keys the uberblock slot size and the metaslab / space-map units off
        // it, so it must match what the pool was written with.
        if let Some(a) = ub_ashift {
            for i in 0..vdevs.len() {
                if vdevs[i].children.is_empty() {
                    vdevs[i].set_ashift(a as u32);
                    vdevs[i].set_min_asize(1u64 << a);
                }
            }
            propagate_ashift(&vdevs);
        }

        // C `BAD_GUID_SUM`: the on-disk guid sum must match the rebuilt tree.
        if ub.ub_guid_sum != vdevs[0].guid_sum {
            #[cfg(not(feature = "no_std"))]
            {
                crate::p07ab!(
                    "P07AB_GS ub.guid_sum={:#x} tree.guid_sum={:#x}",
                    ub.ub_guid_sum,
                    vdevs[0].guid_sum
                );
                for (i, v) in vdevs.iter().enumerate() {
                    crate::p07ab!(
                        "P07AB_GS vdev[{i}] guid={:#x} sum={:#x} children={:?}",
                        v.guid,
                        v.guid_sum,
                        v.children
                    );
                }
            }
            return Err(Error::Corrupt);
        }

        // A fresh open txg (C `spa_sync` on the next change).
        //
        // C `spa_ld_select_uberblock_done`: the open txg continues from the
        // loaded uberblock's txg + 1 — stamping a lower txg makes the
        // best-uberblock selection (max `ub_txg`) ignore this sync's `ub_rootbp`
        // on every later import (the A→B dataset-create-loss defect).
        let txg = Arc::new(Mutex::new(TxgManager::new_with_txg(&label_name, ub.ub_txg)));
        let txg_number = txg.lock().open().lock().number;

        // ── The pool's data layers (C `spa_load` → `dsl_pool_init`) ──
        // Rebuild the MOS + name map + datasets from the data region.
        // The data layers keep the **original** label name: the MOS name
        // map / dir tree on disk is rooted at it (a rename import changes
        // only the namespace name — C `spa_import`'s `newname`), and the
        // OLD layout's root match is by that name.
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let data_region_size = if is_raidz {
            // A RAID-Z's pool address space is its **data capacity** (C
            // `vdev_raidz_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — mirroring [`Self::create`]
            // so an imported pool's allocator matches the one at create time.
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        // The allocator's offset space is the top's **full asize** (C's
        // space maps cover `vd->vdev_asize` — parity included for a RAID-Z
        // top), capped by the label's `asize` (the pool's own accounting);
        // the reported data capacity above stays decoupled from it. For a
        // non-RAID-Z top the two are the same value (C
        // `vdev_default_asize`: asize == psize).
        let mut space_asize = if is_raidz {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        if let Some(a) = c_asize_hint {
            space_asize = a.min(space_asize);
        }
        if space_asize < DATA_START {
            return Err(Error::PoolNotFound); // no allocatable data region on these leaves
        }
        // The per-block reservation scale (C `vdev_psize_to_asize` at the
        // metaslab layer), mirrored from create time so the imported
        // allocator's free / alloc accounting matches the one that made the
        // on-disk space maps. Non-RAID-Z tops reserve psize 1:1.
        let raidz_scale = is_raidz.then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: vdevs[top_idx].children.len() as u64,
        });
        let arc_target = default_arc_target(data_region_size);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        // The C MOS root (the label's `ub_rootbp`): both the A→B import
        // fallback (K9 Work Item C) and K4's `restore_mos_offsets` key off it.
        let c_root = crate::io::blkptr::BlkPtr::from_raw(blkptr_raw_from_bytes(&ub.ub_rootbp));
        let mut dsl = match DslPool::open(
            &label_name,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs.clone()),
            Txg::from_u64(txg_number),
        ) {
            Ok(dsl) => dsl,
            Err(e) => {
                // A→B import (K9 Work Item C): there is no OxideFS superblock
                // at `SUPERBLOCK_OFFSET`, so the durable state is the C MOS —
                // rebuild the pool from the label's `ub_rootbp`. A hole rootbp
                // means there is no C-MOS either (nothing to import).
                crate::p07ab!("P07AB_IMP DslPool::open failed: {e:?}");
                if c_root.is_hole() {
                    return Err(Error::PoolNotFound);
                }
                match DslPool::open_from_c_root(
                    &label_name,
                    ArcCache::new(arc_target),
                    dsl_executor(top_idx, &vdevs, legs),
                    Txg::from_u64(txg_number),
                    c_root,
                    space_asize,
                    c_ashift_hint,
                    c_ms_shift_hint,
                    c_ms_array,
                    c_top_zap,
                ) {
                    Ok(d) => d,
                    Err(e) => {
                        crate::p07ab!("P07AB_IMP open_from_c_root failed: {e:?}");
                        return Err(e);
                    }
                }
            }
        };
        // The RAID-Z reservation scale must be installed before any DMU
        // mutation (alloc *or* free) the import performs from here on — the
        // space maps were made with it at create time, so every accounting
        // entry point must use the same scale (C `vdev_psize_to_asize`).
        dsl.set_raidz_scale(raidz_scale);
        // K4: recover the last-assembled C-visible MOS block offsets from
        // the label's `ub_rootbp` (C `spa_load`'s rootbp): without this the
        // first re-assembly at sync would allocate fresh blocks and orphan
        // the previous ones (the in-place rewrite intent — a stale label's
        // rootbp stays valid across a crash, and the cursor does not
        // advance). A HOLE rootbp (a pool without a C-MOS) is a no-op.
        dsl.restore_mos_offsets(c_root, Txg::from_u64(txg_number))
            .map_err(|e| {
                crate::p07ab!("P07AB_IMP restore_mos_offsets failed: {e:?}");
                e
            })?;

        Ok(Spa {
            name,
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg,
            data_region_size,
            arc_target,
            dsl,
            scan: None,
        })
    }

    /// Sync the pool: commit the data layers, then write config +
    /// uberblock for the current txg (C `spa_sync`: `dsl_pool_sync` →
    /// `vdev_config_sync` — the data first, the identity last; PLAN §7.4).
    pub fn sync(&mut self, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // C parity: a synced txg is retired, so a fresh one is opened here
        // (a second `sync` under one import must take a new txg → a new
        // uberblock ring slot, not clobber the previous sync's fallback).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.txg.lock().begin_sync();

        // 1. The data layers (C `spa_sync` → `dsl_pool_sync`): run the
        //    queued sync tasks over the MOS.
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));

        // 1.5 The txg sync callbacks registered for this txg run during
        //     sync, before the identity (config/uberblock) is committed.
        self.txg.lock().run_sync_callbacks();

        // K7-6: drive the active scan (C `spa_sync` order: scan check →
        // data sync → scan sync → config sync). No-op when no scan is in
        // progress (the hook must be transparent to existing callers).
        if let Some(active) = self.scan.as_mut() {
            if active.scan.state() == DslScanState::Scanning {
                let remaining = &active.blocks[active.cursor..];
                if !remaining.is_empty() {
                    let _ = scrub_blocks(
                        &active.legs,
                        active.base,
                        active.txg,
                        remaining,
                        &mut active.scan,
                    );
                    active.cursor = active.blocks.len();
                }
                active.scan.finish();
                active
                    .scan
                    .set_end_time(time.wallclock_ns() / NANOS_PER_SEC);
            }
        }

        // 2. The label config sync (C `vdev_config_sync`). The head
        // `guid` of each leg's label is **that leg's own guid** (C
        // `spa_config_generate`: `guid = vd->vdev_guid` for the vdev being
        // labelled), so the config is generated per leaf.
        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );
        // K4: the DSL sync may have re-assembled the C-visible MOS (a new
        // dataset's `ds_bp` wiring + the re-packed dnode array) — refresh
        // `ub_rootbp` so the labels C reads point at the new root (C
        // `spa_sync`'s rootbp update). Only on a clean DSL commit: a failed
        // sync keeps the (still valid) prior rootbp.
        if dsl_result.is_ok() {
            if let Some(root) = self.dsl.last_mos_root() {
                ub.ub_rootbp
                    .copy_from_slice(&blkptr_raw_to_bytes(&root.to_raw()));
            }
        }

        let labels_result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = &self.devices[i] {
                    let config = vdev_config_generate(
                        &self.vdevs,
                        &self.name,
                        self.guid,
                        txg_number,
                        POOL_STATE_ACTIVE,
                        self.create_txg,
                        self.dsl.metaslab_array_obj(),
                        self.vdevs[i].guid,
                    );
                    vdev_config_sync(
                        dev.as_ref(),
                        self.psizes[i],
                        self.vdevs[i].ashift(),
                        &config,
                        &ub,
                    )
                    .map_err(zio_err)?;
                }
            }
            Ok(())
        })();

        self.txg.lock().complete_sync();
        self.uberblock = Some(ub);
        dsl_result.and(labels_result)
    }

    /// Freeze the pool after an unrecoverable error (the **freeze-and-stop**
    /// requirement):
    ///
    /// 1. **Flush** — while the pool is still open, [`Self::sync`] the
    ///    current txg so the pool's last correct state is durable (the C
    ///    freeze path also syncs before stopping: data first, state last).
    ///    A flush failure is logged conclusively but does **not** abort the
    ///    freeze — the freeze must always complete.
    /// 2. **Stop** — transition to [`SpaState::Closed`]. Every subsequent
    ///    operation on this pool (`sync`, `vdev_add`, `vdev_attach`,
    ///    `export`, `destroy`, and all I/O routed through this `Spa`) is
    ///    refused by its `state != Open` guard with [`Error::NotPermitted`].
    /// 3. **Log** — emit a conclusive `log::error!` naming the pool, the
    ///    last committed txg, and the reason, so the system log
    ///    distinguishes "catastrophic failure" from "clean unmount".
    ///
    /// A frozen pool holds its last correct state: in memory (this `Spa`
    /// refuses further mutation) and on disk (the labels and uberblock from
    /// the final sync remain valid; after a reboot the operator can inspect
    /// and decide how to proceed). This mirrors C ZFS's frozen pool, which
    /// likewise stops I/O rather than destroying anything.
    ///
    /// # Idempotence
    ///
    /// Freezing a pool that is already closed is a logged no-op.
    ///
    /// # Errors
    ///
    /// This method always returns `Ok(())`: it is a safety action and must
    /// never fail. Only the flush may fail, and that is reported through
    /// the conclusive log (the state transition itself is in-memory).
    pub fn freeze(&mut self, time: &dyn TimeSource, reason: &str) -> OxideResult<()> {
        let last_txg = self.txg.lock().current_txg();

        if self.state != SpaState::Open {
            // Already stopped (exported, destroyed, or frozen earlier):
            // the state is final either way — record it and be done.
            log::error!(
                "spa: FATAL — pool '{}' already closed; freeze (txg {last_txg}) recorded: {reason}",
                self.name
            );
            return Ok(());
        }

        // 1. Flush the last correct state. A failure here means the on-disk
        //    state may lag the in-memory one — conclusive, but the stop
        //    (step 2) is what protects the pool; proceed with it.
        if let Err(e) = self.sync(time) {
            log::error!(
                "spa: FATAL — pool '{}': final flush failed at txg {last_txg}: {e}; freezing anyway",
                self.name
            );
        }

        // 2. Stop: refuse all further mutation / I/O (the `state` guards).
        self.state = SpaState::Closed;

        // 3. The conclusive message (requirement: "a conclusive message in
        //    the system log").
        log::error!(
            "spa: FATAL — freezing pool '{}' at txg {last_txg}: {reason}; \
             all further I/O on this pool will be refused",
            self.name
        );
        Ok(())
    }

    /// Add a new top-level vdev to the pool (C `spa_vdev_add` →
    /// `vdev_create`): a single disk/file leaf, or a mirror of several, becomes
    /// a **new child of the root** (a new vdev top). The pool's config is
    /// regenerated to carry the new top, the new leaves' labels are
    /// initialized, and the identity (the config + the uberblock with the
    /// **recomputed** `ub_guid_sum`) is committed to every leaf by the
    /// following sync.
    ///
    /// # MVP scope (config / identity)
    ///
    /// This single-address-space architecture (the DMU/DSL layers address the
    /// pool as one contiguous `[0, data_region_size)`, the DVA's `vdev` field
    /// is always 0, and the space allocator is one global `MetaslabGroup`)
    /// cannot yet give an added top its **own** allocatable space — that
    /// requires the DVA vdev-id routing + per-top metaslabs C uses, which is
    /// out of scope here. K7-4 therefore commits the new top to the pool's
    /// **config / identity**: it appears in the config (`vdev_tree`), in
    /// [`Self::status`], in the uberblock's `ub_guid_sum`, and survives export
    /// → re-import. It is **not** yet wired into the pool's allocatable space,
    /// and its leaves start unpopulated (a scrub, K7-5, would replicate them).
    /// The existing data is untouched (the I/O path is unchanged).
    ///
    /// Mirrors the C crash-consistent order: the new leaves' labels are
    /// initialized, then the config + uberblock (the new identity) are synced
    /// to **every** leaf (C `vdev_config_sync`), so a crash never leaves a pool
    /// whose identity references a vdev its labels do not carry.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no devices;
    /// - [`Error::NotSupported`] — a leaf kind other than disk / file;
    /// - [`Error::AlreadyExists`] — a device is passed twice, is already in the
    ///   pool, or already carries a pool label (C `vdev_add`'s EBUSY duplicate
    ///   / in-use checks);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_add(
        &mut self,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        // In-call duplicate legs (C: the same device twice in one add is
        // refused) — against each other and against the pool's existing legs.
        let new_arcs: Vec<&Arc<dyn BlockIo>> = leaves.iter().map(|l| &l.2).collect();
        for i in 0..new_arcs.len() {
            for j in (i + 1)..new_arcs.len() {
                if Arc::ptr_eq(new_arcs[i], new_arcs[j]) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
            for existing in self.devices.iter().flatten() {
                if Arc::ptr_eq(new_arcs[i], existing) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // Per-leaf in-use check (C `vdev_inuse`): the device already carries a
        // pool label (it belongs to a pool).
        for (_, _, dev, psize) in &leaves {
            if vdev_label_read_best_config(dev.as_ref(), *psize)
                .map_err(zio_err)?
                .is_some()
            {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }

        // ── Build the new top vdev + its leaves (a new child of the root) ──
        // The new top's index in the *final* table (root(0) + existing(1..len)
        // + new entries), and its internal id (index + 1).
        let top_index = self.vdevs.len();
        let root_id = NonZeroU64::try_from(1).expect("constant fits");
        let top_id = NonZeroU64::try_from(top_index as u64 + 1).expect("vdev id fits");

        let mut new_vdevs: Vec<Vdev> = Vec::new();
        let mut new_devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut new_psizes: Vec<u64> = Vec::new();

        if leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, guid_from_seed(path, top_index as u64))?;
            // Single-disk add: the leaf is its own vdev top (C `vd == vdev_top`).
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            new_vdevs.push(leaf);
            new_devices.push(Some(Arc::clone(dev)));
            new_psizes.push(*psize);
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = guid_from_seed(&self.name, top_index as u64);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            new_vdevs.push(mirror);
            new_devices.push(None);
            new_psizes.push(0);
            for (path, kind, dev, psize) in &leaves {
                let index = top_index + new_vdevs.len();
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, index as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                new_vdevs.push(leaf);
                new_devices.push(Some(Arc::clone(dev)));
                new_psizes.push(*psize);
            }
            let children = (top_index + 1..top_index + new_vdevs.len())
                .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
                .collect();
            new_vdevs[0].children = children;
        }

        // ── Append to the pool's table (the new top is a new child of the root)
        self.vdevs.extend(new_vdevs);
        self.devices.extend(new_devices);
        self.psizes.extend(new_psizes);
        self.vdevs[0].children.push(top_id);

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum` — the parity trap:
        //    the root's sum grows with the new top, and the uberblock's
        //    `ub_guid_sum` must match the rebuilt tree on every re-import).
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // ── Open the new vdevs (children before parents) ─────────────
        for i in (top_index..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // ── The new leaves' labels (C `vdev_label_init`), then the identity
        //    (config + uberblock with the new guid sum) is synced to every
        //    leaf by the following sync (C `vdev_config_sync`).
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        // The head `guid` of each new leg's label is the leg's own guid
        // (C `spa_config_generate`), so generate per leaf.
        for i in top_index..self.vdevs.len() {
            if let Some(dev) = &self.devices[i] {
                let config = vdev_config_generate(
                    &self.vdevs,
                    &self.name,
                    self.guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    self.create_txg,
                    self.dsl.metaslab_array_obj(),
                    self.vdevs[i].guid,
                );
                vdev_label_init(dev.as_ref(), self.psizes[i], &config, &template)
                    .map_err(zio_err)?;
            }
        }

        // Commit the identity to every leaf (config + uberblock, new guid sum).
        self.sync(time)
    }

    /// Remove a top-level vdev and its entire subtree from the pool — the
    /// inverse of [`Self::vdev_add`] (C `zpool remove` →
    /// `vdev_remove` → `vdev_free`):
    ///
    /// - the target must be a **top** (a direct child of the root) — a leg
    ///   of the pool's data-holding top has no removal surface here (C
    ///   `zpool remove` also only takes top-level vdevs; a leg's inverse
    ///   is [`Self::vdev_detach`]);
    /// - the pool must keep **at least one** top (C's "pool must contain
    ///   at least one vdev"), and the target must **not** be the pool's
    ///   first top — the one the data region is rooted at (in this
    ///   single-address-space model only tops added after it carry no
    ///   data, K7-4);
    /// - the removed top's leaves have their labels **cleared** (the
    ///   devices are freed — C `vdev_free` unlabels them).
    ///
    /// In this single-address-space model an added top carries **no**
    /// allocatable space of its own (K7-4), so the removal is a pure
    /// config / identity change: the subtree leaves the vdev table, the
    /// guid sums are recomputed, and the identity (the new config + the
    /// uberblock with the new `ub_guid_sum`) is committed to the surviving
    /// legs by the final sync — the existing data is untouched.
    ///
    /// Returns the removed leaves' paths (for the caller's registry
    /// bookkeeping — the pool's own state is complete after this call).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no removable top (removing
    ///   the last top would leave the pool deviceless, or the target is the
    ///   pool's first / data-holding top);
    /// - [`Error::InvalidArgument`] — no top (or leg of a top) has the
    ///   given path (C's `zpool remove` target miss);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_remove(&mut self, path: &str, time: &dyn TimeSource) -> OxideResult<Vec<String>> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The pool must keep at least one top (C: a pool without any vdev
        // is a destroyed pool, not a removed one).
        if self.vdevs[0].children.len() < 2 {
            return Err(Error::NotSupported);
        }

        // The target is a top (a direct child of the root); a leg of a top
        // resolves to its top (C's vdev lookup is by id — a leg's id
        // removes the leg's top).
        let top_idx = self.vdevs[0]
            .children
            .iter()
            .map(|id| id.get() as usize - 1)
            .find(|i| {
                let span = self.subtree_span(*i);
                (*i..*i + span).any(|j| self.vdevs[j].path.as_deref() == Some(path))
            })
            .ok_or(Error::InvalidArgument)?;
        // The pool's first top roots the single global address space (the
        // data region) — only tops added after it (no data of their own,
        // K7-4) may be removed.
        if top_idx == self.vdevs[0].children[0].get() as usize - 1 {
            return Err(Error::NotSupported);
        }
        let top_id = NonZeroU64::try_from(top_idx as u64 + 1).expect("vdev id fits");
        let span = self.subtree_span(top_idx);

        // Free the removed top's devices first (C `vdev_free` unlabels
        // every leaf of the freed subtree): the surviving legs' labels are
        // re-synced at the end, so clearing now never shadows the pool's
        // identity.
        let mut removed_paths = Vec::new();
        for j in top_idx..top_idx + span {
            if let (Some(dev), Some(p)) = (&self.devices[j], &self.vdevs[j].path) {
                removed_paths.push(p.clone());
                vdev_label_clear(dev.as_ref(), self.psizes[j]).map_err(zio_err)?;
            }
        }

        // Drop the whole subtree (pre-order: a contiguous block).
        self.vdevs.drain(top_idx..top_idx + span);
        self.devices.drain(top_idx..top_idx + span);
        self.psizes.drain(top_idx..top_idx + span);

        // The removed top itself is out of the root's child list — first,
        // so the renumbering below cannot collide with its old id.
        self.vdevs[0].children.retain(|c| *c != top_id);

        // Renumber the surviving ids after the removed block (pre-order
        // shift: every surviving vdev after it moves up exactly `span`
        // slots, and its stored id references — `children`, and the
        // `top` / `parent` of its own subtree — move with it. Survivors'
        // ancestor references always point before the removed block (the
        // root) or inside their own subtree (after it), so `>= after`
        // picks exactly the shifted ids).
        let removed = top_id.get();
        let after = removed + span as u64;
        for vd in &mut self.vdevs {
            for c in vd.children.iter_mut() {
                if c.get() >= after {
                    *c = NonZeroU64::new(c.get() - span as u64).expect("ids are nonzero");
                }
            }
            if let Some(t) = vd.top {
                if t.get() >= after {
                    vd.top = Some(NonZeroU64::new(t.get() - span as u64).expect("ids are nonzero"));
                }
            }
            if let Some(p) = vd.parent {
                if p.get() >= after {
                    vd.parent =
                        Some(NonZeroU64::new(p.get() - span as u64).expect("ids are nonzero"));
                }
            }
        }

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // Re-open the surviving vdevs — idempotent (C re-runs `vdev_open`
        // on a topology change).
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // Commit the identity (the new config + the uberblock with the new
        // guid sum) to every surviving leg (C `vdev_config_sync`).
        self.sync(time)?;

        Ok(removed_paths)
    }

    /// The number of vdev table slots a node occupies (itself + all
    /// descendants): in the flat pre-order table a node's descendants form
    /// a contiguous block right after it.
    fn subtree_span(&self, idx: usize) -> usize {
        let mut span = 1usize;
        for &c in &self.vdevs[idx].children {
            span += self.subtree_span(c.get() as usize - 1);
        }
        span
    }

    /// Attach a new disk/file to a single-disk top, converting it into a
    /// two-leg mirror and resilvering the new leg from the source leg (C
    /// `spa_vdev_attach` → `vdev_create` on a `replacing` parent). In this
    /// single-contiguous-address-space model the source leg and the fresh leg
    /// occupy the **same** offsets, so "resilver" is exactly K7-3's physical
    /// copy (read the source leg's good bytes, write them to the fresh leg),
    /// and the pool's space allocator (one global `MetaslabGroup`) stays
    /// valid — no re-layout, unlike a new top's own address space
    /// ([`Self::vdev_add`]).
    ///
    /// # MVP scope (synchronous single→mirror)
    ///
    /// The resilver runs to completion in this call (no per-txg slicing, no
    /// crash-consistent DTL resumption — that is K7-6). The fresh leg is not
    /// yet wired into the pool's write fan-out (the [`PoolExecutor`] leg list
    /// is fixed at create): it is a cold replica, kept current by scrubs
    /// (K7-3). Attaching to a pool whose top is already a mirror is refused
    /// (C `spa_vdev_attach`'s `!vdev_op_leaf` → `ENOTSUP`). The mirror config
    /// + identity are committed to every leg by the sync before the data is
    /// replicated (C `vdev_config_sync`), so a crash never leaves a pool whose
    /// identity references a leg its labels do not carry.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the top is not a single disk/file leaf, or
    ///   the new device's kind is not disk/file (C `ENOTSUP` / `EINVAL`);
    /// - [`Error::NoSpaceLeft`] — the new leg is smaller than the source leg
    ///   (it could not hold the pool's data);
    /// - [`Error::AlreadyExists`] — the new device is already in the pool or
    ///   already carries a pool label (C `vdev_add`'s EBUSY duplicate / in-use
    ///   checks);
    /// - the mapped ZIO error on a label write, block read, or repair write.
    pub fn vdev_attach(
        &mut self,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // Only a disk / file leg can be attached (C `vdev_op_leaf` kind gate).
        if !matches!(kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }

        // The attach target must be a **single disk/file leaf** (C
        // `spa_vdev_attach`'s `!vdev_op_leaf(vd) → ENOTSUP`): exactly one top,
        // and that top is itself a leaf. A mirror top (or a multi-top pool) is
        // refused.
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if !matches!(self.vdevs[top_idx].kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }

        // The new leg must be at least as large as the source leg (C
        // `vdev_attach`: the new device must hold the pool's data) — a smaller
        // leg would shrink the mirror's allocatable space and invalidate
        // already-allocated space.
        if psize < self.psizes[top_idx] {
            return Err(Error::NoSpaceLeft);
        }

        // The new device must not already be in the pool (C `vdev_add` EBUSY
        // duplicate) or carry a pool label (C `vdev_inuse`).
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }
        if vdev_label_read_best_config(dev.as_ref(), psize)
            .map_err(zio_err)?
            .is_some()
        {
            return Err(Error::AlreadyExists); // C: EBUSY
        }

        // ── Topology transform: single-leaf top → mirror of two legs ──────
        // Current table: `[root(0), source-leaf(1)]`. New table:
        // `[root(0), mirror(1), source-leaf(2), fresh-leg(3)]`. The root's
        // single child (id 2) now points at the mirror; the source keeps its
        // guid (the same vdev, re-parented under the mirror); the fresh leg is
        // a new leaf under the mirror. The address space is unchanged (the
        // same offsets) — only the identity (top = mirror) moves.
        let top_id = NonZeroU64::try_from(2).expect("constant fits");
        let root_id = NonZeroU64::try_from(1).expect("constant fits");

        // Pull the source leaf out (index 1 = the single top) — it becomes
        // the mirror's first child (index 2).
        let mut source = self.vdevs.remove(top_idx);
        let source_dev = self
            .devices
            .remove(top_idx)
            .expect("a single-leaf top has a device");
        let source_psize = self.psizes.remove(top_idx);

        // The new mirror at index 1 (id 2): its own top, child of the root.
        let mut mirror = Vdev::new_mirror()?;
        mirror.guid = guid_from_seed(&self.name, 1);
        mirror.top = Some(top_id);
        mirror.parent = Some(root_id);
        self.vdevs.push(mirror);
        self.devices.push(None);
        self.psizes.push(0);

        // The source leaf re-parented under the mirror (index 2, id 3).
        source.top = Some(top_id);
        source.parent = Some(top_id);
        source.children.clear();
        self.vdevs.push(source);
        self.devices.push(Some(Arc::clone(&source_dev)));
        self.psizes.push(source_psize);

        // The fresh leg (index 3, id 4), a new leaf under the mirror.
        let new_child_idx = self.vdevs.len();
        let mut new_child = new_leaf(kind, &path, guid_from_seed(&path, new_child_idx as u64))?;
        new_child.top = Some(top_id);
        new_child.parent = Some(top_id);
        self.vdevs.push(new_child);
        self.devices.push(Some(Arc::clone(&dev)));
        self.psizes.push(psize);

        // Wire the topology: the mirror owns both legs; the root's single
        // child is the mirror (id 2).
        self.vdevs[1].children = vec![
            NonZeroU64::try_from(3).expect("vdev id fits"),
            NonZeroU64::try_from(4).expect("vdev id fits"),
        ];
        self.vdevs[0].children = vec![top_id];

        // The fresh leg starts as "fully un-resilvered" (its DTL is one
        // `[0, data_region_size)` range — C a `replacing` child's initial DTL).
        self.vdevs[new_child_idx]
            .dtl
            .lock()
            .full_range(self.data_region_size);

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // ── Open the new vdevs (the mirror is trivial; the fresh leaf opens
        //    like a disk; the source is re-opened idempotently). ──────────
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // ── The fresh leg's label (C `vdev_label_init`) ───────────────────
        // Head `guid` = the fresh leg's own guid (C `spa_config_generate`).
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        let config = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[new_child_idx].guid,
        );
        vdev_label_init(dev.as_ref(), psize, &config, &template).map_err(zio_err)?;

        // Commit the identity (mirror config + uberblock with the new guid
        // sum) to every leg (C `vdev_config_sync`) — the crash-consistent
        // step before the data is replicated.
        self.sync(time)?;

        // ── Resilver the fresh leg from the source leg (K7-5) ──────
        // The fresh leg becomes a **complete** replica of the source leg's
        // data region (C `zpool attach`'s rebuild): a full physical copy
        // from the source (the good leg) to the fresh leg. This covers the
        // whole data region — the MOS objects' data blocks **and** the C MOS
        // root (`objset_phys_t`) + the meta-dnode's dnode-array blocks, which
        // a MOS bptree walk would miss (a re-import that re-seats the fresh
        // leg as the sole survivor reads its durable state from them).
        let data_size = source_psize - VDEV_LABEL_START_SIZE;
        resilver_full_region(&source_dev, &dev, VDEV_LABEL_START_SIZE, data_size)
            .map_err(zio_err)?;
        // The resilver completed: the fresh leg is a full replica — empty its
        // DTL (nothing left to resilver; C the leg's DTL is empty once the
        // scan finishes).
        self.vdevs[new_child_idx].dtl.lock().full_range(0);

        Ok(())
    }

    /// Detach a leg from the pool's single mirror top — the inverse of
    /// [`Self::vdev_attach`] (C `zpool detach`):
    ///
    /// - a **two-leg** mirror collapses back to a single-leaf top (the
    ///   surviving leg is re-parented under the root and keeps its
    ///   identity — the same vdev, as C's `vdev_detach` re-parents the
    ///   original leg);
    /// - a **wider** mirror (≥ 3 legs, a `zpool create` mirror pool) simply
    ///   loses the named leg and stays a mirror.
    ///
    /// The detached leg's labels are **cleared** (the device is freed — C
    /// `zpool detach` unlabels the leg), and the identity (the new config
    /// + the uberblock with the **recomputed** `ub_guid_sum`) is committed
    /// to every surviving leg by the final sync, so a crash never leaves a
    /// pool whose identity still references the freed leg.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no single mirror top
    ///   (a single-leaf top, a multi-top pool, or a non-mirror top has no
    ///   detachable leg — C's ENOTSUP);
    /// - [`Error::InvalidArgument`] — no leg under the top has the given
    ///   path (C's `zpool detach` target miss);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_detach(&mut self, path: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The detach target is a leg of the pool's single mirror top
        // (C `zpool detach`: the target must be a vdev whose parent is a
        // mirror with another leg to hold the data).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if self.vdevs[top_idx].kind != VdevKind::Mirror {
            return Err(Error::NotSupported);
        }
        let nlegs = self.vdevs[top_idx].children.len();
        if nlegs < 2 {
            return Err(Error::NotSupported);
        }

        // Find the leg to free by path (C `zpool detach`'s vdev lookup).
        let leg_id = *self.vdevs[top_idx]
            .children
            .iter()
            .find(|id| self.vdevs[id.get() as usize - 1].path.as_deref() == Some(path))
            .ok_or(Error::InvalidArgument)?;
        let mut leg_idx = leg_id.get() as usize - 1;

        // Free the detached leg's device first (C `zpool detach` clears the
        // leg's labels so it can host a fresh pool): the surviving legs'
        // labels are re-synced at the end, so clearing now never shadows
        // the pool's identity.
        let leg_dev = self.devices[leg_idx].clone().expect("a leaf has a device");
        let leg_psize = self.psizes[leg_idx];
        vdev_label_clear(leg_dev.as_ref(), leg_psize).map_err(zio_err)?;

        if nlegs == 2 {
            // ── Two-leg mirror → single-leaf top ──────────────────────
            // Current table: `[root(0), mirror(1), legA(2), legB(3)]`.
            // New table: `[root(0), survivor(1)]` — the surviving leg is
            // its own top again (the pre-attach shape, so the config / id
            // re-imports as a single disk).
            let survivor_id = *self.vdevs[top_idx]
                .children
                .iter()
                .find(|id| **id != leg_id)
                .expect("a two-leg mirror has the other leg");
            let survivor_idx = survivor_id.get() as usize - 1;

            let mut survivor = self.vdevs.remove(survivor_idx);
            let survivor_dev = self
                .devices
                .remove(survivor_idx)
                .expect("a leaf has a device");
            let survivor_psize = self.psizes.remove(survivor_idx);

            // The detached leg sits one slot off when it followed the
            // survivor in pre-order — drop it from the table.
            if survivor_idx < leg_idx {
                leg_idx -= 1;
            }
            self.vdevs.remove(leg_idx);
            self.devices.remove(leg_idx);
            self.psizes.remove(leg_idx);

            // The mirror node is gone — the table is `[root]` again.
            self.vdevs.remove(top_idx);
            self.devices.remove(top_idx);
            self.psizes.remove(top_idx);

            // The survivor re-parents under the root (C `vdev_detach`'s
            // collapse): index 1, id 2, its own top.
            survivor.top = Some(NonZeroU64::try_from(2).expect("constant fits"));
            survivor.parent = Some(NonZeroU64::try_from(1).expect("constant fits"));
            survivor.children.clear();
            self.vdevs.push(survivor);
            self.devices.push(Some(Arc::clone(&survivor_dev)));
            self.psizes.push(survivor_psize);
            self.vdevs[0].children = vec![NonZeroU64::try_from(2).expect("constant fits")];
        } else {
            // ── Wider mirror: remove the leg, the top stays a mirror ───
            self.vdevs.remove(leg_idx);
            self.devices.remove(leg_idx);
            self.psizes.remove(leg_idx);
            self.vdevs[top_idx].children.retain(|c| *c != leg_id);

            // Pre-order renumber: every vdev after the removed leg moved up
            // one slot (its id is its index + 1), so any child id above the
            // removed leg's shifts down by one. Ancestors' ids are always
            // below the leg's (pre-order), so `top` / `parent` never move.
            let removed = leg_id.get();
            for vd in &mut self.vdevs {
                for c in vd.children.iter_mut() {
                    let n = c.get();
                    if n > removed {
                        *c = NonZeroU64::new(n - 1).expect("ids are nonzero");
                    }
                }
            }
        }

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // Re-open the (possibly re-parented) vdevs — idempotent for the
        // untouched legs (C re-runs `vdev_open` on a topology change).
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // Commit the identity (the new config + the uberblock with the new
        // guid sum) to every surviving leg (C `vdev_config_sync`).
        self.sync(time)?;

        Ok(())
    }

    /// Replace an existing vdev with a new one (C `zpool replace` →
    /// `spa_vdev_replace`), composing the already-verified attach/detach
    /// transforms:
    ///
    /// - a **single-disk** top (`old` is that disk): attach the new leg
    ///   (single → mirror, resilvering it from the old leg) and then detach
    ///   the old leg (mirror → single, freeing the old disk) — the pool's
    ///   single disk is swapped for the new one, its data preserved;
    /// - a **mirror** top (`old` is one of its legs): add the new leg to the
    ///   mirror, resilver it from the old leg, free the old leg's labels, and
    ///   drop the old leg — the mirror keeps the same leg count, and the new
    ///   leg is a full replica.
    ///
    /// In both cases the new leg must hold the pool's data (be at least as
    /// large as the old leg), must not already be in the pool, and must not
    /// carry a pool label (C `vdev_add`'s EBUSY / in-use gates).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no single top, the top is not
    ///   a disk/file leaf or a ≥ 2-leg mirror, or the new device's kind is
    ///   not disk/file;
    /// - [`Error::NoSpaceLeft`] — the new leg is smaller than the old leg (it
    ///   could not hold the pool's data);
    /// - [`Error::AlreadyExists`] — the new device is already in the pool or
    ///   carries a pool label;
    /// - [`Error::InvalidArgument`] — no vdev (single top or mirror leg) has
    ///   the given `old` path (C's `zpool replace` target miss);
    /// - the mapped ZIO error on a label write, block read, or repair write.
    pub fn vdev_replace(
        &mut self,
        old_path: &str,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if !matches!(kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }
        // Exactly one top (C `spa_vdev_replace`'s single-vdev MVP scope).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;

        match self.vdevs[top_idx].kind {
            VdevKind::Disk | VdevKind::File => {
                // A single-disk top: `old` must be that disk. Replace is the
                // verified `attach` (single → mirror, resilver) + `detach`
                // (mirror → single, freeing the old disk) — C `zpool replace`
                // on a single-disk pool, netting a single-disk swap.
                if self.vdevs[top_idx].path.as_deref() != Some(old_path) {
                    return Err(Error::InvalidArgument);
                }
                self.vdev_attach((path, kind, dev, psize), time)?;
                self.vdev_detach(old_path, time)
            }
            VdevKind::Mirror => {
                self.replace_mirror_leg(top_idx, old_path, (path, kind, dev, psize), time)
            }
            _ => Err(Error::NotSupported),
        }
    }

    /// The mirror-leg form of [`Self::vdev_replace`]: add the new leg to the
    /// mirror, resilver it from the old leg, free the old leg's labels, and
    /// drop the old leg — the mirror keeps the same leg count.
    fn replace_mirror_leg(
        &mut self,
        top_idx: usize,
        old_path: &str,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        // A detachable mirror: ≥ 2 legs (C `zpool replace` on a mirror leg).
        if self.vdevs[top_idx].children.len() < 2 {
            return Err(Error::NotSupported);
        }

        // Find the old leg by path (C `zpool replace`'s vdev lookup).
        let old_id = *self.vdevs[top_idx]
            .children
            .iter()
            .find(|id| self.vdevs[id.get() as usize - 1].path.as_deref() == Some(old_path))
            .ok_or(Error::InvalidArgument)?;
        let old_idx = old_id.get() as usize - 1;

        // The new leg must hold the pool's data (≥ the old leg it replaces).
        if psize < self.psizes[old_idx] {
            return Err(Error::NoSpaceLeft);
        }
        // The new device must not already be in the pool (C `vdev_add` EBUSY)
        // or carry a pool label (C `vdev_inuse`).
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }
        if vdev_label_read_best_config(dev.as_ref(), psize)
            .map_err(zio_err)?
            .is_some()
        {
            return Err(Error::AlreadyExists); // C: EBUSY
        }

        // Capture the old leg's device (the resilver source) before any
        // mutation touches the table.
        let old_dev = self.devices[old_idx].clone().expect("a leaf has a device");
        let old_psize = self.psizes[old_idx];

        // ── Add the new leg to the mirror (a new child, end of the table) ──
        // The mirror is its own top (id = top_idx + 1); the new leg is a fresh
        // leaf under it, initially "fully un-resilvered" (C a `replacing`
        // child's initial DTL).
        let mirror_id = NonZeroU64::try_from(top_idx as u64 + 1).expect("vdev id fits");
        let new_idx = self.vdevs.len();
        let new_id = NonZeroU64::try_from(new_idx as u64 + 1).expect("vdev id fits");
        let mut new_leaf = new_leaf(kind, &path, guid_from_seed(&path, new_idx as u64))?;
        new_leaf.top = Some(mirror_id);
        new_leaf.parent = Some(mirror_id);
        new_leaf.dtl.lock().full_range(self.data_region_size);
        self.vdevs.push(new_leaf);
        self.devices.push(Some(Arc::clone(&dev)));
        self.psizes.push(psize);
        self.vdevs[top_idx].children.push(new_id);

        // guid sums, re-open, propagate geometry.
        self.recompute_guids_and_reopen()?;

        // The new leg's label (C `vdev_label_init`), then the identity
        // (config + uberblock with the new guid sum) is committed to every
        // leg by the sync (C `vdev_config_sync`) — before the data is
        // replicated, so a crash never references a leg its labels omit.
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        // Head `guid` = the new leg's own guid (C `spa_config_generate`).
        let config = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[new_idx].guid,
        );
        vdev_label_init(dev.as_ref(), psize, &config, &template).map_err(zio_err)?;
        self.sync(time)?;

        // ── Resilver the new leg from the old leg (K7-5) ──────────────────
        // A full physical copy of the old leg's data region (C `zpool
        // replace`'s rebuild): the MOS objects' data blocks **and** the C
        // MOS root (`objset_phys_t`) + the meta-dnode's dnode-array blocks,
        // which a MOS bptree walk would miss (a re-import that re-seats the
        // new leg as a survivor reads its durable state from them).
        let data_size = old_psize - VDEV_LABEL_START_SIZE;
        resilver_full_region(&old_dev, &dev, VDEV_LABEL_START_SIZE, data_size).map_err(zio_err)?;
        // The resilver completed: the new leg is a full replica — empty its
        // DTL (nothing left to resilver).
        self.vdevs[new_idx].dtl.lock().full_range(0);

        // ── Free the old leg and drop it (C `vdev_free` unlabels the leg) ──
        vdev_label_clear(old_dev.as_ref(), old_psize).map_err(zio_err)?;
        self.vdevs.remove(old_idx);
        self.devices.remove(old_idx);
        self.psizes.remove(old_idx);
        self.vdevs[top_idx].children.retain(|c| *c != old_id);

        // Pre-order renumber: every vdev after the removed old leg moved up
        // one slot (the new leg, added at the end, included) — its stored id
        // references (`children`, and the `top` / `parent` of its subtree)
        // with id > old_id shift down by one. The mirror's own id (the
        // removed leg's ancestor) is always below old_id, so it never moves.
        let removed = old_id.get();
        for vd in &mut self.vdevs {
            for c in vd.children.iter_mut() {
                let n = c.get();
                if n > removed {
                    *c = NonZeroU64::new(n - 1).expect("ids are nonzero");
                }
            }
            if let Some(t) = vd.top {
                if t.get() > removed {
                    vd.top = Some(NonZeroU64::new(t.get() - 1).expect("ids are nonzero"));
                }
            }
            if let Some(p) = vd.parent {
                if p.get() > removed {
                    vd.parent = Some(NonZeroU64::new(p.get() - 1).expect("ids are nonzero"));
                }
            }
        }

        self.recompute_guids_and_reopen()?;

        // Commit the identity (the new config + the uberblock with the new
        // guid sum, minus the freed leg) to every surviving leg (C
        // `vdev_config_sync`).
        self.sync(time)
    }

    /// Split the pool's two-leg mirror into two independent single-disk
    /// pools (C `zpool split` → `zpool_do_split`): the original pool keeps
    /// its name, its guid, and the mirror's first leg; the new pool (a
    /// fresh name + guid, the same `guid_from_seed(name, 0)` derivation as
    /// [`Self::create`]) takes the mirror's second leg. The split leg's
    /// labels are rewritten to the new pool's identity (a single-disk
    /// config + an uberblock with the new tree's guid sum); its data region
    /// is untouched (the mirror leg was a full replica, so the new pool's
    /// data is byte-identical). Both pools then import independently.
    ///
    /// MVP scope (C `zpool_do_split`'s gate): exactly one top, a two-leg
    /// mirror (no multi-top pools, no wider mirrors).
    ///
    /// Returns the split leg's path (for the caller's registry
    /// bookkeeping — it now belongs to the new pool).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — `new_name` is empty or is the pool's
    ///   own name;
    /// - [`Error::NotSupported`] — the top is not a two-leg mirror;
    /// - the mapped ZIO error on a label write.
    pub fn vdev_split(&mut self, new_name: &str, time: &dyn TimeSource) -> OxideResult<String> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if new_name.is_empty() || new_name == self.name {
            return Err(Error::InvalidArgument);
        }

        // C `zpool_do_split`'s gate: a single mirror top with exactly two
        // legs (each leg a full replica of the pool's data).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if self.vdevs[top_idx].kind != VdevKind::Mirror || self.vdevs[top_idx].children.len() != 2 {
            return Err(Error::NotSupported);
        }

        // The mirror's second leg (config order) goes to the new pool; the
        // first leg stays with the original (C `zpool split` hands `pool2`
        // the mirror's second device).
        let leg_id = *self.vdevs[top_idx]
            .children
            .iter()
            .nth(1)
            .expect("two legs");
        let leg_idx = leg_id.get() as usize - 1;
        let leg_path = self.vdevs[leg_idx].path.clone().expect("a leaf has a path");

        // The new pool's identity: its own guid (derived from its name, as
        // `create` does) over the same data. The uberblock is captured
        // **after** the detach (below): the detach's sync re-packs the MOS
        // root at its stable offset (K4) and re-commits it on every leg the
        // write path still reaches — including the split leg's snapshot — so
        // only the post-detach `ub_rootbp` matches the block the split leg
        // now holds. A pre-detach rootblkptr (a stale checksum) would fail
        // the split leg's import.
        let new_guid = guid_from_seed(new_name, 0);
        let new_leaf_guid = self.vdevs[leg_idx].guid;

        // Capture the leg's identity + geometry before the detach rewrites
        // the table (the device handle survives the drop).
        let leg_kind = self.vdevs[leg_idx].kind;
        let leg_dev = self.devices[leg_idx].clone().expect("a leaf has a device");
        let leg_psize = self.psizes[leg_idx];

        // ── The original pool keeps its first leg (C `zpool detach`) ───
        // The detach collapse: the mirror drops the split leg (its labels
        // are freed), the first leg re-parents as a single-disk top, and
        // the original pool's identity (name, guid, config, uberblock) is
        // committed to the surviving leg.
        self.vdev_detach(&leg_path, time)?;

        // The new pool's uberblock: the post-detach one (its `ub_rootbp`
        // names the re-committed MOS root the split leg's snapshot now holds,
        // byte-for-byte), with the new tree's guid sum in place of the
        // survivor's.
        let mut new_ub = self.uberblock.clone().unwrap_or_else(Uberblock::new);
        new_ub.ub_guid_sum = new_guid.wrapping_add(new_leaf_guid);

        // ── The split leg becomes the new pool's sole disk ─────────────
        // Rebuild the single-leaf table (the new pool's `vdevs`):
        // `[root, leg]`, the leg its own top — the shape `import` re-derives
        // from a single-disk label config (the leg keeps its stored guid,
        // so the new tree's guid sum is `new_guid + leg_guid`).
        let mut new_root = Vdev::new_root()?;
        new_root.guid = new_guid;
        let mut new_leaf = new_leaf(leg_kind, &leg_path, new_leaf_guid)?;
        new_leaf.top = Some(NonZeroU64::try_from(2).expect("constant fits"));
        new_leaf.parent = Some(NonZeroU64::try_from(1).expect("constant fits"));
        new_root.children = vec![NonZeroU64::try_from(2).expect("constant fits")];
        let new_vdevs = vec![new_root, new_leaf];
        // The leaf's geometry surface (the config's `ashift` / `asize` /
        // `metaslab_shift`), exactly as `create` establishes it.
        vdev_open(&new_vdevs[1], leg_psize)?;
        propagate_ashift(&new_vdevs);
        propagate_asize(&new_vdevs);

        // The new pool's label config (a single-disk tree under the new name
        // + guid, the shared `create_txg` + metaslab array). Single-disk
        // pool: the leg is its own top, so leg guid == top guid.
        let config = vdev_config_generate(
            &new_vdevs,
            new_name,
            new_guid,
            new_ub.ub_txg,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            new_leaf_guid,
        );

        // The label writes — the C `vdev_label_init` + `vdev_config_sync`
        // sequence (the same one `vdev_attach`'s fresh leg goes through):
        // the init stamps the config + a txg-0 template uberblock on all
        // four labels; the sync stamps the real uberblock (the new guid sum,
        // the current `ub_rootbp`) in its txg slot.
        vdev_label_init(leg_dev.as_ref(), leg_psize, &config, &Uberblock::new())
            .map_err(zio_err)?;
        vdev_config_sync(
            leg_dev.as_ref(),
            leg_psize,
            new_vdevs[1].ashift(),
            &config,
            &new_ub,
        )
        .map_err(zio_err)?;

        Ok(leg_path)
    }

    /// Recompute every vdev's `guid_sum` bottom-up (C `vdev->vdev_guid_sum`),
    /// re-open the (possibly re-parented) vdevs, and propagate ashift/asize
    /// (C re-runs `vdev_open` + `vdev_propagate` on a topology change).
    fn recompute_guids_and_reopen(&mut self) -> OxideResult<()> {
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);
        Ok(())
    }

    /// Export the pool (C `spa_export` → `spa_export_common` → the final
    /// `spa_unload` label sync): commit the data layers for the current
    /// txg (C `txg_wait_synced`), write the config labels with
    /// `state = POOL_STATE_EXPORTED` (C `spa_unload` → `vdev_config_sync`),
    /// and close every vdev (C `spa_close`).
    ///
    /// **C invariant (export/label pair consistency).** C writes the config
    /// and the uberblock as a pair at the *same* txg (`vdev_config_sync`:
    /// `spa_config_generate(spa, vd, txg)` + `uberblock_update(ub, rvd,
    /// txg)`). C's import (`vdev_validate` → `vdev_label_read_config(vd,
    /// ub_txg)`) discards every label whose `txg` exceeds the selected
    /// uberblock's `ub_txg` — "label discarded as txg is too large" →
    /// `VDEV_STATE_CANT_OPEN` → `ENXIO` ("one or more devices is currently
    /// unavailable"). So the committed txg is stamped on the uberblock
    /// here, exactly as [`Self::sync`] does — leaving `ub_txg` at the
    /// imported value while the config carries `current_txg` is what made
    /// C unable to import an OX-exported pool.
    ///
    /// `force` mirrors C's `zc_cookie`: in the reference it only overrides
    /// the active-shared-spare refusal — spares are outside the MVP surface,
    /// so it is accepted and ignored.
    ///
    /// A second export is refused ([`Error::NotPermitted`] — C
    /// `spa_lookup`'s ENOENT once the namespace entry is dropped).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open (re-export);
    /// - the mapped ZIO error on a label write.
    pub fn export(&mut self, force: bool, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let _ = force; // C: overrides the active-shared-spare check (no spares here)

        // 1. Commit the data layers for the current txg (C `spa_sync`:
        //    `dsl_pool_sync` + the sync callbacks), with no new txg.
        let txg_number = self.txg.lock().current_txg();
        self.txg.lock().begin_sync();
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));
        self.txg.lock().run_sync_callbacks();

        // 2. The label sync with the EXPORTED state (C `spa_unload` →
        //    `vdev_config_sync`): the config and the uberblock go out as a
        //    pair at the committed txg (see the C-invariant note above),
        //    mirroring [`Self::sync`]'s `ub.update`.
        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );
        // K4: same `ub_rootbp` refresh as the sync path — a dataset created
        // since the last label write must be C-visible at export.
        if dsl_result.is_ok() {
            if let Some(root) = self.dsl.last_mos_root() {
                ub.ub_rootbp
                    .copy_from_slice(&blkptr_raw_to_bytes(&root.to_raw()));
            }
        }
        // Head `guid` = the leg's own guid per label (C `spa_config_generate`).
        let labels_result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = &self.devices[i] {
                    let config = vdev_config_generate(
                        &self.vdevs,
                        &self.name,
                        self.guid,
                        txg_number,
                        POOL_STATE_EXPORTED,
                        self.create_txg,
                        self.dsl.metaslab_array_obj(),
                        self.vdevs[i].guid,
                    );
                    vdev_config_sync(
                        dev.as_ref(),
                        self.psizes[i],
                        self.vdevs[i].ashift(),
                        &config,
                        &ub,
                    )
                    .map_err(zio_err)?;
                }
            }
            Ok(())
        })();

        self.txg.lock().complete_sync();
        self.uberblock = Some(ub);

        // 3. Close children before parents (C `spa_close`).
        self.close_vdevs()?;

        self.state = SpaState::Closed;
        dsl_result.and(labels_result)
    }

    /// Close every vdev, children before parents (C `spa_close`).
    fn close_vdevs(&mut self) -> OxideResult<()> {
        for i in (0..self.vdevs.len()).rev() {
            vdev_close(&self.vdevs[i])?;
        }
        Ok(())
    }

    /// Destroy the pool (C `spa_destroy` → `spa_destroy_state` → the final
    /// sync): reclaim the non-root datasets when `force`
    /// (C `zpool destroy -f`), clear the labels of every leaf, and close.
    ///
    /// Unlike [`Self::export`], the label clear is the **final** step
    /// (C `spa_destroy` wipes the labels after its last sync — the pool
    /// is gone, so no `POOL_STATE_EXPORTED` state is written).
    ///
    /// Without `force`, a pool with non-root datasets is refused (C
    /// `zpool destroy` → EBUSY, “must use -f because dataset … exists”).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::TemporarilyUnavailable`] — non-root datasets remain and
    ///   `force` is false (EBUSY, C “use `-f`”);
    /// - the mapped ZIO error on a label clear.
    pub fn destroy(&mut self, force: bool) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // A "user" dataset is one named under the pool (`{pool}/...`): the
        // `$ORIGIN` specials (and the root itself) are not, so a fresh
        // C-importable pool (K2a Step 2) destroys cleanly without `-f`.
        // The prefix comes from the data layer's (original) name — a
        // rename import keeps the on-disk identity (K3).
        let prefix = format!("{}/", self.dsl.name());
        let has_datasets = self
            .dsl
            .datasets()
            .values()
            .any(|d| d.name.starts_with(&prefix));
        if has_datasets && !force {
            return Err(Error::TemporarilyUnavailable); // C: EBUSY, use -f
        }

        if force && has_datasets {
            // C `zpool destroy -f`: reclaim the top-level children (their
            // descendants ride along recursively), at the current txg. A
            // top-level child's `dd_parent_obj` is the root's **dir** object
            // (C convention; the OLD layout's root has no dir, so fall back
            // to the dsobj — matching the OLD-layout child link).
            let txg_number = self.txg.lock().current_txg();
            let root_dsobj = self.dsl.root_dsobj();
            let root_target = self
                .dsl
                .dataset(root_dsobj)
                .map(|d| d.ds.ds_dir_obj)
                .filter(|&t| t != 0)
                .unwrap_or(root_dsobj);
            let children: Vec<String> = self
                .dsl
                .datasets()
                .values()
                .filter(|d| d.name.starts_with(&prefix) && d.dd.dd_parent_obj == root_target)
                .map(|d| d.name.clone())
                .collect();
            for name in children {
                self.dsl
                    .destroy_dataset(&name, Txg::from_u64(txg_number), true, false)?;
            }
        }

        // The final sync (C `spa_destroy`'s `spa_sync`): commit the
        // queued reclaim tasks — no label sync (the labels are cleared
        // next, last).
        let txg_number = self.txg.lock().current_txg();
        self.txg.lock().begin_sync();
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));
        self.txg.lock().run_sync_callbacks();
        self.txg.lock().complete_sync();

        // Clear the leaf labels (C `vdev_label_init(..., VDEV_LABEL_REMOVE)`
        // ends with unlabelled devices) — the final step, after which the
        // pool no longer exists on these devices.
        for i in 0..self.vdevs.len() {
            if let Some(dev) = &self.devices[i] {
                vdev_label_clear(dev.as_ref(), self.psizes[i]).map_err(zio_err)?;
            }
        }

        self.close_vdevs()?;
        self.state = SpaState::Closed;
        dsl_result
    }

    /// Pool status: the current pool config (C `spa_get_stats` /
    /// `spa_config_generate`), plus the capacity surface (C
    /// `spa_pool_size` / `spa_free` / `spa_space_update`):
    ///
    /// - `size` — the pool's address space (one leg's data region; a
    ///   mirror's is bounded by its smallest leg);
    /// - `allocated` / `free` — from the pool's data layers (C
    ///   `dsl_pool_space_used` / `dsl_pool_free_space`).
    #[must_use]
    pub fn status(&self) -> Nvlist {
        // Display only (no leg owns this config): the head `guid` is the
        // top vdev's guid (leaf == top for the single-disk pools here).
        let top_idx = if self.vdevs[0].children.len() == 1 {
            self.vdevs[0].children[0].get() as usize - 1
        } else {
            0
        };
        let mut nv = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            self.txg.lock().current_txg(),
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[top_idx].guid,
        );
        nv.set_u64("size", self.data_region_size);
        nv.set_u64("allocated", self.dsl.used_space());
        nv.set_u64("free", self.dsl.free_space());
        // The pool's `feature_stats` (C `spa_get_stats` unconditionally calls
        // `spa_add_feature_stats`): the `zpool status` `FEAT_DISABLED` gate
        // (libzfs `zpool_status_reason`) reads this key — a healthy pool
        // carries all module features, so the block is suppressed. A read
        // failure omits the key, which is C-equivalent (a pre-features /
        // broken pool shows the block) and keeps `status()` infallible.
        let txg = self.txg.lock().current_txg();
        if let Ok(features) = self.dsl.feature_stats(Txg::from_u64(txg)) {
            nv.set_nvlist("feature_stats", features);
        }
        nv
    }

    /// The pool's full scrub traversal target (C `dsl_scan` over every
    /// objset of the pool): the MOS (objset 1) **plus every dataset's data
    /// objset** — the dataset blocks are the file data the P07
    /// corruption-repair gate exercises.
    ///
    /// A dataset whose data-objset record is not yet in the pool superblock
    /// (a B→A dataset — the record is built lazily by
    /// [`DslPool::open_dataset_objset`]) is opened read-only via
    /// [`DslPool::open_objset_for_scan`]; a dataset with no data-objset root
    /// at all (a hole `ds_bp`) contributes no blocks.
    fn gather_scan_blocks(&self, txg: Txg) -> Vec<(Zbookmark, BlkPtr)> {
        let mut blocks = Vec::new();
        let objsets = core::iter::once(MOS_OBJSET_ID).chain(self.dsl.datasets().keys().copied());
        for id in objsets {
            let Ok(os) = self.dsl.open_objset_for_scan(id, txg) else {
                continue;
            };
            for objid in os.object_ids() {
                let Some(dn) = os.dnode(objid) else {
                    continue;
                };
                for (level, blkid, bp) in dn.bptree().iter() {
                    blocks.push((dn.bookmark(level, blkid), *bp));
                }
            }
        }
        blocks
    }

    /// Scrub the pool (K7-3, C `dsl_scan_scrub_cb` +
    /// `vdev_mirror_io_start`): read + checksum-verify every block of every
    /// objset (the MOS + each dataset's data objset) on every mirror leg,
    /// repair the bad legs from a good one's **physical** bytes, and return
    /// the finished scan's C-ABI statistics (C `zpool_scrub_stat_t`).
    ///
    /// `unix_time` is the caller-supplied clock (the scan machine is
    /// `no_std`-clean and clock-free; C `scn_start_time` / `scn_end_time`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf devices (nothing to scrub);
    /// - the mapped ZIO / load error on a failed objset open / block read.
    pub fn scrub(&self, unix_time: u64) -> OxideResult<ZpoolScrubStat> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The mirror legs (the leaf devices, in config order).
        let legs: Vec<Arc<dyn BlockIo>> = self.devices.iter().flatten().cloned().collect();
        if legs.is_empty() {
            return Err(Error::InvalidArgument);
        }

        let base = VDEV_LABEL_START_SIZE;
        let txg = Txg::from_u64(self.txg.lock().current_txg());

        // The scan machine (C `dsl_scan_setup`): a scrub at the current txg.
        let mut scan = DslScan::new(POOL_SCAN_SCRUB, txg.to_u64());
        scan.set_start_time(unix_time);

        // The (bookmark, block pointer) pairs — the C `dsl_scan_recurse`
        // traversal (object → dnode → block tree) over every objset.
        let blocks = self.gather_scan_blocks(txg);

        // The per-block read/verify/repair step (K7-3) + the K7-2 folds.
        // (The per-block outcomes are the acceptance surface; the stats are
        // the returned `status()`.)
        let _ = scrub_blocks(&legs, base, txg, &blocks, &mut scan);

        // Complete the scan (C `dsl_scan_done` → `DSS_FINISHED`) and stamp
        // the end time (the caller supplies the clock).
        scan.finish();
        scan.set_end_time(unix_time);
        Ok(scan.status())
    }

    /// Start a scan (C `zpool scrub` → `dsl_scan_setup`): enumerate the
    /// pool's blocks (the MOS + every dataset's data objset — the C
    /// `dsl_scan` traversal target), create the [`DslScan`] state machine,
    /// and store it on [`Self::scan`]. The scan is driven by subsequent
    /// [`Self::sync`] calls (C `spa_sync` order: scan check → data sync →
    /// scan sync → config sync).
    ///
    /// `func` is the `pool_scan_func_t` (`POOL_SCAN_SCRUB` /
    /// `POOL_SCAN_RESILVER` / `POOL_SCAN_ERRORSCRUB`). `unix_time` is the
    /// scan start time (the caller supplies the clock; the machine is
    /// clock-free, `no_std`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf devices;
    /// - [`Error::PoolStateError`] — a scan is already in progress
    ///   (C `EBUSY`).
    pub fn start_scan(&mut self, func: u64, unix_time: u64) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        // A scan already in progress is refused (C `dsl_scan_init` EBUSY).
        if let Some(active) = &self.scan {
            if !active.scan.is_done() {
                return Err(Error::PoolStateError);
            }
        }
        let legs: Vec<Arc<dyn BlockIo>> = self.devices.iter().flatten().cloned().collect();
        if legs.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let base = VDEV_LABEL_START_SIZE;
        let txg = Txg::from_u64(self.txg.lock().current_txg());

        // The (bookmark, block pointer) pairs — the C `dsl_scan_recurse`
        // traversal (object → dnode → block tree) over every objset (the MOS
        // + each dataset's data objset).
        let blocks = self.gather_scan_blocks(txg);
        let to_examine: u64 = blocks
            .iter()
            .map(|(_, bp)| {
                if !bp.is_hole() && !bp.is_embedded() {
                    if bp.psize != 0 {
                        bp.psize
                    } else {
                        bp.lsize
                    }
                } else {
                    0
                }
            })
            .sum();

        let mut scan = DslScan::new(func, txg.to_u64());
        scan.set_start_time(unix_time);
        scan.set_to_examine(to_examine);
        self.scan = Some(ActiveScan {
            scan,
            blocks,
            cursor: 0,
            legs,
            base,
            txg,
        });
        Ok(())
    }

    /// The current scan status (C `zpool_get_scrub_state` /
    /// `zpool_scrub_stat`): `None` when no scan has been started (or the
    /// [`Self::start_scan`] result was dropped), `Some(stat)` when a scan
    /// is in progress or has reached a terminal state.
    #[must_use]
    pub fn scan_status(&self) -> Option<ZpoolScrubStat> {
        self.scan.as_ref().map(|a| a.scan.status())
    }

    /// The `zpool status` scan-stat array (C `pool_scan_stat_t` /
    /// `ZPOOL_CONFIG_SCAN_STATS`), for the active or last-reached-a-terminal
    /// scan. `None` when no scan has ever been started — the `zpool status`
    /// renderer then omits the `scan:` block (matching C's
    /// `spa_scan_get_stats` → `ENOENT` → no `scan_stats` key).
    ///
    /// Unlike [`Self::scan_status`] (the `zpool_scrub_stat_t` ioctl surface,
    /// whose `zs_state` collapses a terminal scan back to 0), this carries the
    /// full `pss_state` (`DSS_FINISHED` / `DSS_CANCELED`) the renderer needs
    /// to print the "scrub repaired … / … errors on …" line.
    #[must_use]
    pub fn pool_scan_stat(&self) -> Option<[u64; 15]> {
        self.scan.as_ref().map(|a| a.scan.pool_scan_stat())
    }

    /// Cancel the active scan (C `zpool scrub` cancel → `dsl_scan_cancel`
    /// → `DSS_CANCELED`). The partial stats remain queryable via
    /// [`Self::scan_status`]; the pool is unaffected (data intact,
    /// importable).
    ///
    /// `unix_time` is the scan end time (the caller supplies the clock).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — no scan has been started.
    pub fn cancel_scan(&mut self, unix_time: u64) -> OxideResult<()> {
        let Some(active) = self.scan.as_mut() else {
            return Err(Error::NotPermitted);
        };
        if !active.scan.is_done() {
            active.scan.cancel();
            active.scan.set_end_time(unix_time);
        }
        Ok(())
    }

    /// Pause the active scrub (C `zpool scrub -p` → `spa_scrub_pause_resume`
    /// → `dsl_scrub_set_pause_resume`, `POOL_SCRUB_PAUSE`). Raises
    /// `DSF_SCRUB_PAUSED` on the scan (in-memory only — never persisted) and
    /// stamps the pause time (C `spa->spa_scan_pass_scrub_pause`), which the
    /// `zpool status` renderer surfaces via `pss_pass_scrub_pause != 0`.
    ///
    /// `unix_time` is the caller-supplied clock (the scan machine is
    /// `no_std`-clean and clock-free).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scrub is in progress (C `ENOENT`);
    /// - [`Error::TemporarilyUnavailable`] — the scrub is already paused
    ///   (C `EBUSY`).
    pub fn scrub_pause(&mut self, unix_time: u64) -> OxideResult<()> {
        let Some(active) = self.scan.as_mut() else {
            return Err(Error::NotFound);
        };
        active.scan.pause(unix_time)
    }

    /// Resume a paused scrub (C `zpool scrub` → `POOL_SCRUB_NORMAL`). Clears
    /// `DSF_SCRUB_PAUSED` and folds the paused interval into the spent time
    /// (C `spa->spa_scan_pass_scrub_spent_paused`). A no-op when nothing is
    /// paused or no scan is active (C's resume path is a silent no-op, not an
    /// error).
    ///
    /// `unix_time` is the caller-supplied clock.
    pub fn scrub_resume(&mut self, unix_time: u64) {
        if let Some(active) = self.scan.as_mut() {
            active.scan.resume(unix_time);
        }
    }

    // ── The pool's data layers (the C `spa->spa_dsl` surface) ─────────────

    /// The pool's dataset layer (C `spa->spa_dsl`).
    #[must_use]
    pub const fn dsl(&self) -> &DslPool {
        &self.dsl
    }

    /// Mutable access to the pool's dataset layer. Pair with
    /// [`Self::sync`] to commit any queued sync tasks.
    #[must_use]
    pub fn dsl_mut(&mut self) -> &mut DslPool {
        &mut self.dsl
    }

    /// The pool's free space (C `dsl_pool_free_space`).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.dsl.free_space()
    }

    /// The pool's used space (C `dsl_pool_space_used`).
    #[must_use]
    pub fn used_space(&self) -> u64 {
        self.dsl.used_space()
    }

    /// Space a new write may still use (C `dsl_pool_space_available`).
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.dsl.space_available()
    }

    /// `dsobj`'s own available space (C `dsl_get_available`) — the
    /// `zfs list AVAIL` / `zfs get available` display value (the dir walk +
    /// the `refreservation` headroom − the `refquota` cap), distinct from the
    /// write-gate [`Self::space_available`].
    #[must_use]
    pub fn dataset_available(&self, dsobj: u64) -> u64 {
        self.dsl.dataset_available(dsobj)
    }

    /// The pool's datasets: `dsobj → dataset` (C `dp_map`).
    #[must_use]
    pub fn datasets(&self) -> &BTreeMap<u64, DslDataset> {
        self.dsl.datasets()
    }

    /// Create a dataset under the pool root at the current txg (C
    /// `zfs create` → `dsl_dataset_create`). The composition root's time
    /// source seeds the record's `ds_creation_time` (C's
    /// `gethrestime_sec()` at create, dsl_dataset.c:1208 — O4 D2).
    pub fn create_dataset(&mut self, name: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl
            .create_dataset(name, Txg::from_u64(self.txg.lock().ensure_open_txg()))
    }

    /// Create a snapshot at the current txg (C `zfs snapshot` →
    /// `dsl_dataset_create_snapshot` → `dsl_dataset_snapshot_sync`): the
    /// pool's open txg stamps the record, never a caller-supplied one (a
    /// stale txg would misorder the head's snapshot chain against the
    /// pool's last sync). The time source seeds the snapshot's
    /// `ds_creation_time` (C's `gethrestime_sec()`, dsl_dataset.c:1774).
    pub fn snapshot(&mut self, name: &str, tag: &str, time: &dyn TimeSource) -> OxideResult<u64> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl
            .snapshot(name, tag, Txg::from_u64(self.txg.lock().ensure_open_txg()))
    }

    /// Destroy a dataset of the pool at the current txg (C
    /// `zfs destroy` → `dsl_dataset_destroy`).
    pub fn destroy_dataset(&mut self, name: &str, recursive: bool, defer: bool) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.destroy_dataset(
            name,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
            recursive,
            defer,
        )
    }
}

/// Build a leaf vdev of the requested kind (disk or file; the rest of the
/// kind set is import-only / refused).
fn new_leaf(kind: VdevKind, path: &str, guid: u64) -> OxideResult<Vdev> {
    match kind {
        VdevKind::Disk => Vdev::new_disk(path, guid),
        VdevKind::File => Vdev::new_file(path, guid),
        _ => Err(Error::NotSupported),
    }
}

/// The pool's address-space size (the DMU/DSL `vdev_size`): the smallest
/// leaf's `psize` minus the two label regions (a mirror's is bounded by its
/// smallest leg — C `vdev_mirror`; `None` if there is no leaf).
fn data_region_size_of(psizes: &[u64]) -> Option<u64> {
    let min_leaf = psizes.iter().copied().filter(|p| *p > 0).min()?;
    Some(
        min_leaf
            .saturating_sub(VDEV_LABEL_START_SIZE)
            .saturating_sub(VDEV_LABEL_END_SIZE),
    )
}

/// The pool's ARC admission target (C `arc_target`, MVP fixed target): a
/// quarter of the pool's address space (the OpenZFS `arc_max` scale).
fn default_arc_target(data_region_size: u64) -> u64 {
    data_region_size / 4
}

/// The pool's I/O executor for the DSL/DMU data layers: a RAID-Z executor
/// (parity generation + reconstruction over the real legs) when the top vdev
/// is a RAID-Z, otherwise the mirror/single-leg pool executor. `legs` is the
/// leaf devices in config order; a RAID-Z's first `nparity` legs are its
/// parity columns (the executor maps window `0..nparity` → parity).
fn dsl_executor(top_idx: usize, vdevs: &[Vdev], legs: Vec<Arc<dyn BlockIo>>) -> DslExecutor {
    if vdevs[top_idx].kind == VdevKind::Raidz {
        DslExecutor::new(RaidzExecutor::new(
            legs,
            vdevs[top_idx].nparity as usize,
            vdevs[top_idx].ashift() as u32,
            VDEV_LABEL_START_SIZE,
        ))
    } else {
        DslExecutor::new(PoolExecutor::new(legs, VDEV_LABEL_START_SIZE))
    }
}

/// Recursively rebuild one vdev (and its subtree) from a label config node.
///
/// `parent_id` is the internal id of the caller's vdev (or `None` for the
/// root); `top` is resolved from the node's `top_guid`: a node is its own
/// top when `top_guid == guid` (C `vd == vd->vdev_top`), otherwise the
/// already-built ancestor carrying that guid.
/// Set internal vdevs' `ashift` from their children, mirroring C
/// `vdev_open` (`logical_ashift = MAX(children)` fed back to mirror/root
/// parents by `vdev_mirror_open` / `vdev_root_open`).
fn propagate_ashift(vdevs: &[Vdev]) {
    for i in (0..vdevs.len()).rev() {
        if vdevs[i].children.is_empty() {
            continue;
        }
        let max_child = vdevs[i]
            .children
            .iter()
            .map(|c| vdevs[c.get() as usize - 1].ashift())
            .max()
            .unwrap_or(0);
        vdevs[i].set_ashift(vdevs[i].ashift().max(max_child));
    }
}

/// Set each non-leaf vdev's `asize` from its children (C `vdev_mirror_open`:
/// the mirror's allocatable space is bounded by its smallest leg;
/// C `vdev_raidz_open`: the RAID-Z's is the smallest leg's **× ncols**,
/// parity included — the pool's addressable *data* region is then
/// `raidz_asize_to_psize` of that).
fn propagate_asize(vdevs: &[Vdev]) {
    for i in (0..vdevs.len()).rev() {
        if vdevs[i].children.is_empty() {
            continue;
        }
        let min_child = vdevs[i]
            .children
            .iter()
            .map(|c| vdevs[c.get() as usize - 1].asize())
            .min()
            .unwrap_or(0);
        match vdevs[i].kind {
            VdevKind::Raidz => {
                let ncols = vdevs[i].children.len() as u64;
                vdevs[i].set_asize(min_child.saturating_mul(ncols));
            }
            _ => vdevs[i].set_asize(min_child),
        }
    }
}

fn build_node(
    node: &Nvlist,
    parent_id: Option<NonZeroU64>,
    leaves: &[(String, Arc<dyn BlockIo>, u64)],
    vdevs: &mut Vec<Vdev>,
    devices: &mut Vec<Option<Arc<dyn BlockIo>>>,
    psizes: &mut Vec<u64>,
) -> OxideResult<NonZeroU64> {
    // C `vdev_alloc` (vdev.c:822-841) fails with `EINVAL` on a missing or
    // unknown type string. A garbage type must **not** become a working-looking
    // disk vdev (the old `_ => new_disk` fallback) — that is the data-integrity
    // line (VDEV-1, semantics §1.1).
    let kind = match node.get_string("type").and_then(VdevKind::from_name) {
        Some(k) => k,
        None => {
            #[cfg(not(feature = "no_std"))]
            crate::p07ab!(
                "P07AB_BN type={:?} missing/unknown",
                node.get_string("type")
            );
            return Err(Error::InvalidArgument);
        }
    };
    let guid = node.get_u64("guid").ok_or_else(|| {
        #[cfg(not(feature = "no_std"))]
        crate::p07ab!(
            "P07AB_BN type={kind:?} path={:?} NO GUID",
            node.get_string("path")
        );
        Error::Corrupt
    })?;
    let top_guid = node.get_u64("top_guid");
    let path = node.get_string("path").unwrap_or("");

    let is_leaf = matches!(
        kind,
        VdevKind::Disk | VdevKind::File | VdevKind::Missing | VdevKind::Hole
    );

    // Explicit per-kind constructors (VDEV-1): no unrecognized composite is
    // silently carried as a disk leaf. `top` is Rust-only (C has no `top` type,
    // `vdev_alloc` fails EINVAL on it), so it is refused at construction.
    let mut vd = match kind {
        VdevKind::Root => Vdev::new_root()?,
        VdevKind::Mirror => Vdev::new_mirror()?,
        VdevKind::Disk => Vdev::new_disk(path, guid)?,
        VdevKind::File => Vdev::new_file(path, guid)?,
        VdevKind::Missing => crate::vdev::missing::missing_new(guid)?,
        VdevKind::Hole => crate::vdev::missing::hole_new(guid)?,
        VdevKind::Raidz => crate::vdev::raidz::raidz_new(Some(path), guid)?,
        VdevKind::Draid => crate::vdev::draid::draid_new(Some(path), guid)?,
        VdevKind::Dspare => crate::vdev::draid::draid_spare_new(Some(path), guid)?,
        VdevKind::Spare => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::Log => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::L2cache => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::Indirect => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::Replacing => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::Top => return Err(Error::InvalidArgument),
    };
    vd.guid = guid;
    vd.parent = parent_id;
    if matches!(kind, VdevKind::Raidz | VdevKind::Draid) {
        // C `vdev_raidz_init` (vdev_raidz.c:5318): the label's `nparity`
        // (C's fallback when the key is absent is 1); an out-of-range value
        // is rejected by the kind's `open` (`BadLabel`).
        vd.nparity = node.get_u64("nparity").unwrap_or(1) as u8;
    }

    let own_id = NonZeroU64::try_from(vdevs.len() as u64 + 1).map_err(|_| Error::Internal)?;
    // `top` semantics (C `vdev_top_update`): the root has no top, the
    // root's children are their own tops, and deeper nodes inherit their
    // parent's top. The C labels carry **no** node `top_guid` (it appears
    // only in C's load paths), so the structural rule is the C path; a
    // `top_guid` key, when present, still resolves as before.
    vd.top = match top_guid {
        Some(tg) if tg == guid => Some(own_id),
        Some(tg) => vdevs
            .iter()
            .position(|v| v.guid == tg)
            .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits")),
        None => match parent_id {
            None => None,
            Some(p) => {
                // The parent precedes this node in the pre-order build, so
                // its (already-set) `top` is available: the root's own
                // `top` is `None`, which re-derives to "own id" for the
                // root's children (the true tops).
                let pidx = p.get() as usize - 1;
                vdevs.get(pidx).and_then(|v| v.top).or(Some(own_id))
            }
        },
    };

    vdevs.push(vd);
    if is_leaf {
        // Match the leaf device: the exact path first, then the basename —
        // a C-created pool's label records the path as it was at `zpool
        // create` time (often absolute), while an `import -d dir` supplies
        // the dir-relative name (C's userland finds the device the same
        // way: scan the directory, match the recorded leaf).
        let matched = leaves
            .iter()
            .find(|(p, _, _)| p.as_str() == path)
            .or_else(|| {
                let base = path.rsplit('/').next();
                leaves
                    .iter()
                    .find(|(p, _, _)| p.as_str().rsplit('/').next() == base)
            });
        if let Some((_, dev, psize)) = matched {
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        } else {
            devices.push(None);
            psizes.push(0);
        }
    } else {
        devices.push(None);
        psizes.push(0);
    }

    if let Some(children) = node.get_nvlist_array("children") {
        let mut child_ids = Vec::with_capacity(children.len());
        for child in children {
            child_ids.push(build_node(
                child,
                Some(own_id),
                leaves,
                vdevs,
                devices,
                psizes,
            )?);
        }
        vdevs[own_id.get() as usize - 1].children = child_ids;
    }

    Ok(own_id)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::objset::Objset;
    use oxidefs_kernel::blockio::{BlockIo, BlockIoError, FileBlockIo};
    use oxidefs_kernel::sync::Arc;

    /// Wrap a concrete device in the shared-ownership surface the pool
    /// takes (`Arc<dyn BlockIo>`).
    fn dev_arc(io: impl BlockIo + 'static) -> Arc<dyn BlockIo> {
        Arc::from_concrete(Arc::new(io))
    }

    /// An in-memory [`BlockIo`] backed by a byte vector (a full device).
    ///
    /// The buffer is shared-ownership so a `crate::io::zio::MockExecutor`
    /// can be built over the **same** memory (the close→reopen and the
    /// A→B import tests need one device visible through both surfaces).
    struct MemDevice {
        buf: Arc<Mutex<Vec<u8>>>,
        block: usize,
    }

    impl MemDevice {
        fn new(size: u64) -> Self {
            Self {
                buf: Arc::new(Mutex::new(vec![0u8; size as usize])),
                block: 4096,
            }
        }
        /// Over an existing shared buffer (`MockExecutor::with_memory`
        /// parity — several executors / devices see one device).
        #[allow(dead_code)] // kept for the shared-buffer import tests; no caller yet
        fn with_memory(mem: Arc<Mutex<Vec<u8>>>) -> Self {
            Self {
                buf: mem,
                block: 4096,
            }
        }
        fn bytes(&self, offset: u64, len: usize) -> Vec<u8> {
            let data = self.buf.lock();
            data[offset as usize..offset as usize + len].to_vec()
        }
        fn put(&self, offset: u64, bytes: &[u8]) {
            let mut data = self.buf.lock();
            data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl BlockIo for MemDevice {
        fn block_size(&self) -> usize {
            self.block
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.buf.lock();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.buf.lock();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A deterministic wall clock.
    struct FixedTime(u64);

    impl TimeSource for FixedTime {
        fn monotonic_ns(&self) -> u64 {
            self.0
        }
        fn wallclock_ns(&self) -> u64 {
            self.0
        }
    }

    /// A device big enough for all four labels (256 KiB each, 2 at the end).
    const PSIZE: u64 = 16 * 1024 * 1024;

    const T0: u64 = 1_700_000_000 * NANOS_PER_SEC;
    const T1: u64 = 1_800_000_000 * NANOS_PER_SEC;

    #[test]
    fn create_single_disk_pool() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "tank",
            vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        assert_eq!(spa.state, SpaState::Open);
        assert_eq!(spa.name, "tank");
        assert_ne!(spa.guid, 0);
        assert_eq!(spa.vdevs.len(), 2);
        assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Disk));

        // Topology: root(0) → disk(1); the disk is its own top.
        assert_eq!(
            spa.vdevs[0].children,
            vec![NonZeroU64::try_from(2).unwrap()]
        );
        assert_eq!(spa.vdevs[1].top, Some(NonZeroU64::try_from(2).unwrap()));
        assert_eq!(spa.vdevs[1].parent, Some(NonZeroU64::try_from(1).unwrap()));

        // Guid sums bottom-up.
        assert_eq!(spa.vdevs[1].guid_sum, spa.vdevs[1].guid);
        assert_eq!(spa.vdevs[0].guid_sum, spa.vdevs[0].guid + spa.vdevs[1].guid);
        assert_eq!(spa.guid, spa.vdevs[0].guid);

        // On-disk uberblock: txg 1, matching guid sum.
        let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);
        assert_eq!(ub.ub_software_version, crate::vdev::label::SPA_VERSION);

        // Config label: txg 1, top-leaf-shaped tree (the fork's oracle form);
        // `create_txg` is stamped on the top vdev, not the top level.
        let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.get_u64("txg").unwrap(), 1);
        assert!(cfg.get_u64("create_txg").is_none());
        let tree = cfg.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "disk");
        assert_eq!(tree.get_u64("create_txg").unwrap(), 1);
        assert_eq!(
            cfg.get_u64("version").unwrap(),
            crate::vdev::label::SPA_VERSION
        );
        assert_eq!(cfg.get_string("name").unwrap(), "tank");
    }

    // -- K8a: the uberblock's `ub_rootbp` (PLAN_K8 §2 Step 1) ------------

    /// Decode the uberblock's 128-byte `ub_rootbp` into a [`BlkPtr`].
    fn root_bp(ub: &Uberblock) -> crate::io::blkptr::BlkPtr {
        crate::io::blkptr::BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(&ub.ub_rootbp))
    }

    #[test]
    fn create_stamps_a_valid_mos_rootbp() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "k8a",
            vec![("k8a0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // The loaded uberblock's `ub_rootbp` is a non-HOLE `DMU_OT_OBJSET`
        // block (K8a Step 1: this was the all-zero HOLE that made a C
        // `zpool import` panic in `zio_buf_alloc(0)`).
        let ub = spa.uberblock.as_ref().unwrap();
        assert_ne!(ub.ub_rootbp, [0u8; 128], "ub_rootbp must be non-HOLE");
        let root = root_bp(ub);
        assert!(!root.is_hole(), "root blkptr non-HOLE");
        assert_eq!(root.type_, 11, "root block type == DMU_OT_OBJSET");
        assert_eq!(root.level, 0, "root is a level-0 block");
        assert_eq!(root.lsize, 4096, "root lsize == OBJSET_PHYS_SIZE_V3");

        // The on-disk (label) uberblock carries the same root — the data is
        // in place before the identity commits it.
        let disk_ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(
            disk_ub.ub_rootbp, ub.ub_rootbp,
            "label rootbp matches in-memory"
        );
    }

    #[test]
    fn sync_retains_the_mos_rootbp() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "k8a-sync",
            vec![("k8a-sync0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        let before = spa.uberblock.as_ref().unwrap().ub_rootbp;

        // Rotate to txg 2 and sync: the identity updates but the root is
        // retained (C `uberblock_update` does not touch `ub_rootbp`).
        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();

        let after = spa.uberblock.as_ref().unwrap();
        assert_eq!(after.ub_rootbp, before, "sync retains ub_rootbp");
        let disk2 = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(disk2.ub_txg, 2, "the txg advanced");
        assert_eq!(disk2.ub_rootbp, before, "the on-disk rootbp is retained");
    }

    // -- K4: the C-visible MOS refresh across the reopen ------------------

    #[test]
    fn import_then_create_keeps_the_mos_root_in_place() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "k4",
            vec![("k40".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        let root_before = root_bp(spa.uberblock.as_ref().unwrap());
        assert!(!root_before.is_hole(), "create stamped a rootbp");

        // Reopen (the CLI `ofs create pool/data` path): the import restores
        // the C-MOS offsets the label records, so the next sync's
        // re-assembly rewrites the same blocks in place instead of
        // allocating fresh ones (orphaning the previous C-MOS).
        let mut spa = Spa::import(vec![("k40".to_string(), dev.clone(), PSIZE)]).unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        // The label's rootbp *offset* is unchanged across the reopen + sync —
        // the stale rootbp stayed valid (the in-place rewrite). The checksum
        // legitimately changes with the array content.
        let root_after = root_bp(spa.uberblock.as_ref().unwrap());
        assert_eq!(
            root_after.blk_dva[0].offset, root_before.blk_dva[0].offset,
            "import's sync re-writes the C-MOS in place (no leaked re-assembly)"
        );

        // The child is C-visible: its dnode record (re-packed into the MOS
        // dnode array the label's rootbp reaches) carries a non-HOLE
        // `ds_bp` — a C `zfs list` sees the dataset.
        let child = spa.dsl.dataset_by_name("k4/data").expect("the child");
        let bp = crate::io::blkptr::BlkPtr::from_raw(child.ds.ds_bp);
        assert!(!bp.is_hole(), "the child's ds_bp is wired");
    }

    /// Import must continue the txg counter from the loaded uberblock's
    /// `ub_txg` (C `spa_ld_select_uberblock_done`: `spa_first_txg =
    /// spa_last_synced_txg + 1`), not restart at 1. Restarting at 1 stamps the
    /// first post-import sync at a *lower* txg, so the best-uberblock
    /// selection (max `ub_txg`) on every later import (oxide's and C's) ignores
    /// that sync's `ub_rootbp` — the A→B dataset-create-loss defect.
    #[test]
    fn import_continues_the_txg_counter_from_the_loaded_uberblock() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        // Create, then advance the pool to ub_txg 2 (create @ txg 1, one more
        // open + sync @ txg 2).
        let mut spa = Spa::create(
            "txgseed",
            vec![("txgseed0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();
        let loaded_ub_txg = spa.uberblock.as_ref().unwrap().ub_txg;
        assert_eq!(loaded_ub_txg, 2, "pre-import uberblock is at txg 2");
        drop(spa);

        // Reopen + create + sync (the CLI `ofs create pool/data` path).
        let mut imported = Spa::import(vec![("txgseed0".to_string(), dev.clone(), PSIZE)]).unwrap();
        imported.create_dataset("data", &FixedTime(T1)).unwrap();
        imported.sync(&FixedTime(T1)).unwrap();

        // The post-create sync must be stamped at a HIGHER txg than the
        // imported uberblock (txg 3), not a lower one (txg 1). A lower stamp is
        // what made the max-ub_txg selection drop this sync's rootbp.
        let after = imported.uberblock.as_ref().unwrap();
        assert_eq!(
            after.ub_txg,
            loaded_ub_txg + 1,
            "import's sync continues from the loaded uberblock's txg, not 1"
        );
        assert!(
            after.ub_txg > loaded_ub_txg,
            "a lower txg would be ignored by best-uberblock selection"
        );
        // The on-disk (label) uberblock carries the same higher txg, so a C
        // `zpool import` selecting the max-ub_txg slot lands on this root.
        let disk = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(disk.ub_txg, after.ub_txg, "the label's ub_txg advanced");
    }

    #[test]
    fn freeze_stops_the_pool_and_is_idempotent() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "frozen",
            vec![("frozen0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(spa.state, SpaState::Open);

        // Freeze always succeeds (it is a safety action, not an I/O).
        spa.freeze(&FixedTime(T1), "test: simulated unrecoverable error")
            .unwrap();

        // Stopped: every mutating path is refused by its `state != Open`
        // guard (in production the caller maps this to EIO for the client).
        assert_eq!(spa.state, SpaState::Closed);
        assert!(spa.sync(&FixedTime(T1)).is_err());
        assert!(spa
            .vdev_add(
                vec![("more0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
                &FixedTime(T1),
            )
            .is_err());
        assert!(spa.export(false, &FixedTime(T0)).is_err());
        assert!(spa.destroy(false).is_err());

        // Idempotent: a second freeze is a logged no-op, not an error.
        spa.freeze(&FixedTime(T1), "second freeze").unwrap();
        assert_eq!(spa.state, SpaState::Closed);

        // The last correct state is held: the on-disk identity (create txg
        // 1) is intact — freezing stops the pool, it does not destroy it.
        let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(ub.ub_txg, 1);
    }

    /// A leaf whose *non-zero* label writes fail (a mid-create I/O error)
    /// must end up with its labels zeroed again after the failed create:
    /// the device is back to the fresh, unlabelled state, so no invisible
    /// partially-labelled pool is left behind (audit finding #9).
    #[test]
    fn create_failure_rolls_back_partial_labels() {
        /// A device that rejects non-zero writes into the two label regions
        /// (the rest of the surface — reads, flush, data-region writes, and
        /// the rollback's zero label writes — behaves like a normal device).
        struct FlakyLabelDevice {
            inner: MemDevice,
            psize: u64,
        }

        impl BlockIo for FlakyLabelDevice {
            fn block_size(&self) -> usize {
                self.inner.block_size()
            }
            fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
                self.inner.read(offset, buf)
            }
            fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
                let in_labels =
                    offset < VDEV_LABEL_START_SIZE || offset >= self.psize - VDEV_LABEL_END_SIZE;
                if in_labels && buf.iter().any(|b| *b != 0) {
                    return Err(BlockIoError::Io);
                }
                self.inner.write(offset, buf)
            }
            fn flush(&self) -> Result<(), BlockIoError> {
                self.inner.flush()
            }
        }

        let dev = dev_arc(FlakyLabelDevice {
            inner: MemDevice::new(PSIZE),
            psize: PSIZE,
        });
        // The data layers write fine (they live in the data region), but the
        // first non-zero label write fails — create must return an error
        // rather than panic.
        let created = Spa::create(
            "halfmade",
            vec![("half0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        );
        assert!(created.is_err(), "create fails when a label write fails");

        // The rollback restored the fresh-device state: every label is
        // zeroed again, so the leaf is unlabelled — an in-use probe sees no
        // pool and a re-create of the device is clean.
        assert_eq!(
            vdev_label_read_best_config(dev.as_ref(), PSIZE).unwrap(),
            None,
            "the rollback cleared every label — the leaf is unlabelled again"
        );
    }

    /// C parity: a synced txg is retired, so a second `sync` under one import
    /// takes a *fresh* txg — landing its uberblock in a distinct ring slot
    /// (`txg % count`) rather than clobbering the first sync's fallback.
    ///
    /// This is the long-running (FUSE) path: one `open`, then repeated
    /// create + sync rounds. Without the retired-txg guard, both rounds stamp
    /// the import's txg and the second round overwrites the first's
    /// uberblock, so there is no fallback to fall back to.
    #[test]
    fn two_syncs_under_one_import_take_distinct_txgs() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "dualsync",
            vec![("dualsync0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        drop(spa);

        // One import, two create + sync rounds (no re-import between them).
        let mut imported =
            Spa::import(vec![("dualsync0".to_string(), dev.clone(), PSIZE)]).unwrap();
        imported.create_dataset("a", &FixedTime(T1)).unwrap();
        imported.sync(&FixedTime(T1)).unwrap();
        let first_txg = imported.uberblock.as_ref().unwrap().ub_txg;

        imported.create_dataset("b", &FixedTime(T1)).unwrap();
        imported.sync(&FixedTime(T1)).unwrap();
        let second_txg = imported.uberblock.as_ref().unwrap().ub_txg;

        assert!(
            second_txg > first_txg,
            "the second sync under one import takes a fresh txg ({} -> {}), \
             not a re-stamp of the first sync's slot",
            first_txg,
            second_txg
        );
        // The best-uberblock load (max `ub_txg`) must land on the second
        // round's root, so both fallbacks are recoverable and the newest
        // wins.
        let best = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(
            best.ub_txg, second_txg,
            "best-ub load picks the newest sync"
        );
    }

    #[test]
    fn create_mirror_pool_and_import() {
        let d1 = dev_arc(MemDevice::new(PSIZE));
        let d2 = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "mirror",
            vec![
                ("disk1".to_string(), VdevKind::Disk, d1.clone(), PSIZE),
                ("disk2".to_string(), VdevKind::Disk, d2.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        assert_eq!(spa.vdevs.len(), 4);
        assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Mirror));
        assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
        assert!(matches!(spa.vdevs[3].kind, VdevKind::Disk));

        // Mirror(1) is its own top; disks point at it.
        let two = Some(NonZeroU64::try_from(2).unwrap());
        assert_eq!(spa.vdevs[1].top, two);
        assert_eq!(spa.vdevs[2].top, two);
        assert_eq!(spa.vdevs[3].top, two);
        assert_eq!(spa.vdevs[2].parent, two);
        assert_eq!(
            spa.vdevs[1].children,
            vec![
                NonZeroU64::try_from(3).unwrap(),
                NonZeroU64::try_from(4).unwrap()
            ]
        );

        // Import from the same devices (same paths).
        let imported = Spa::import(vec![
            ("disk1".to_string(), d1, PSIZE),
            ("disk2".to_string(), d2, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.state, SpaState::Open);
        assert_eq!(imported.name, "mirror");
        assert_eq!(imported.guid, spa.guid);
        assert_eq!(imported.vdevs.len(), 4);
        assert_eq!(imported.create_txg, 1);
        let ub = imported.uberblock.unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);
    }

    // -- RAID-Z (VDEV-2) acceptance --------------------------------------

    /// `n` fresh disk legs for a RAID-Z create (each a full [`PSIZE`]).
    fn raidz_leaves(n: usize) -> Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)> {
        (0..n)
            .map(|i| {
                (
                    format!("rleg{i}"),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE,
                )
            })
            .collect()
    }

    #[test]
    fn create_raidz_pool_shape_and_config() {
        // RAID-Z1 over 3 legs: root(0) → raidz(1, the top) → 3 disks.
        let spa = Spa::create_raidz("rpool", raidz_leaves(3), 1, &FixedTime(T0)).unwrap();

        assert_eq!(spa.state, SpaState::Open);
        assert_eq!(spa.name, "rpool");
        assert_ne!(spa.guid, 0);
        assert_eq!(spa.vdevs.len(), 5);
        assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Raidz));
        assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
        assert!(matches!(spa.vdevs[3].kind, VdevKind::Disk));
        assert!(matches!(spa.vdevs[4].kind, VdevKind::Disk));

        // The raidz is its own top; the disks point at it.
        let top = Some(NonZeroU64::try_from(2).unwrap());
        assert_eq!(spa.vdevs[1].nparity, 1);
        assert_eq!(spa.vdevs[1].top, top);
        assert_eq!(spa.vdevs[1].parent, Some(NonZeroU64::try_from(1).unwrap()));
        assert_eq!(
            spa.vdevs[1].children,
            vec![
                NonZeroU64::try_from(3).unwrap(),
                NonZeroU64::try_from(4).unwrap(),
                NonZeroU64::try_from(5).unwrap()
            ]
        );
        for i in 2..5 {
            assert_eq!(spa.vdevs[i].top, top);
            assert_eq!(spa.vdevs[i].parent, top);
        }

        // The pool's address space is the **data capacity** (parity
        // excluded): for a 3-leg RAID-Z1 that is 2× one leg's data region
        // (C `vdev_raidz_asize_to_psize` over the top's `asize`) — smaller
        // than the top's full stripe space (`asize`).
        let leg_data = PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE;
        assert_eq!(
            spa.vdevs[1].asize(),
            leg_data * 3,
            "top = min_child × ncols"
        );
        assert_eq!(
            spa.data_region_size,
            leg_data * 2,
            "data capacity = min_child × (ncols − nparity)"
        );
        assert!(
            spa.data_region_size < spa.vdevs[1].asize(),
            "parity is excluded"
        );
        let status = spa.status();
        assert_eq!(spa.data_region_size, status.get_u64("size").unwrap());

        // The config (status) reports the raidz top with `nparity` and the
        // 3 data/parity legs as children.
        let tree = status.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "raidz");
        assert_eq!(tree.get_u64("nparity").unwrap(), 1);
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 3);
        assert!(children
            .iter()
            .all(|c| c.get_string("type") == Some("disk")));
    }

    #[test]
    fn create_raidz_parity_2_and_parity_3() {
        // RAID-Z2 over 4 legs (2 parity + 2 data): data capacity is 2× leg.
        let z2 = Spa::create_raidz("rpool2", raidz_leaves(4), 2, &FixedTime(T0)).unwrap();
        assert_eq!(z2.vdevs[1].nparity, 2);
        assert_eq!(z2.vdevs.len(), 6); // root + raidz + 4 disks
        let leg_data = PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE;
        assert_eq!(z2.data_region_size, leg_data * 2);
        let st2 = z2.status();
        let t2 = st2.get_nvlist("vdev_tree").unwrap();
        assert_eq!(t2.get_u64("nparity").unwrap(), 2);
        assert_eq!(t2.get_nvlist_array("children").unwrap().len(), 4);

        // RAID-Z3 over 4 legs (3 parity + 1 data): data capacity is 1× leg.
        let z3 = Spa::create_raidz("rpool3", raidz_leaves(4), 3, &FixedTime(T0)).unwrap();
        assert_eq!(z3.vdevs[1].nparity, 3);
        assert_eq!(z3.data_region_size, leg_data);
        let st3 = z3.status();
        let t3 = st3.get_nvlist("vdev_tree").unwrap();
        assert_eq!(t3.get_u64("nparity").unwrap(), 3);
        assert_eq!(t3.get_nvlist_array("children").unwrap().len(), 4);
    }

    #[test]
    fn create_raidz_import_round_trip() {
        let d0 = dev_arc(MemDevice::new(PSIZE));
        let d1 = dev_arc(MemDevice::new(PSIZE));
        let d2 = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create_raidz(
            "rpool",
            vec![
                ("rleg0".to_string(), VdevKind::Disk, d0.clone(), PSIZE),
                ("rleg1".to_string(), VdevKind::Disk, d1.clone(), PSIZE),
                ("rleg2".to_string(), VdevKind::Disk, d2.clone(), PSIZE),
            ],
            1,
            &FixedTime(T0),
        )
        .unwrap();
        let (name, guid, data_region_size) = (spa.name.clone(), spa.guid, spa.data_region_size);
        drop(spa);

        // Import from the same devices: the parity must survive the label
        // round trip (C `vdev_raidz_init` reads `nparity` back) and the
        // allocator's data capacity must match the create-time value.
        let imported = Spa::import(vec![
            ("rleg0".to_string(), d0, PSIZE),
            ("rleg1".to_string(), d1, PSIZE),
            ("rleg2".to_string(), d2, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.state, SpaState::Open);
        assert_eq!(imported.name, name);
        assert_eq!(imported.guid, guid);
        assert_eq!(imported.vdevs.len(), 5);
        assert!(matches!(imported.vdevs[1].kind, VdevKind::Raidz));
        assert_eq!(imported.vdevs[1].nparity, 1, "nparity survives import");
        assert_eq!(imported.data_region_size, data_region_size);
        assert_eq!(
            imported.uberblock.unwrap().ub_guid_sum,
            imported.vdevs[0].guid_sum
        );
    }

    #[test]
    fn create_raidz_rejects_too_few_leaves() {
        // Parity 2 needs ≥ 3 legs; 2 legs is an "invalid vdev specification".
        assert!(matches!(
            Spa::create_raidz("bad", raidz_leaves(2), 2, &FixedTime(T0)),
            Err(Error::InvalidArgument)
        ));
        // Parity 1 needs ≥ 2 legs; a single leg is rejected.
        assert!(matches!(
            Spa::create_raidz("bad1", raidz_leaves(1), 1, &FixedTime(T0)),
            Err(Error::InvalidArgument)
        ));
    }

    #[test]
    fn create_raidz_rejects_bad_parity() {
        // Parity 4 exceeds `VDEV_RAIDZ_MAXPARITY` (3).
        assert!(matches!(
            Spa::create_raidz("bad", raidz_leaves(6), 4, &FixedTime(T0)),
            Err(Error::InvalidArgument)
        ));
        // Parity 0 is not a RAID-Z (that is the mirror/single surface).
        assert!(matches!(
            Spa::create_raidz("bad0", raidz_leaves(3), 0, &FixedTime(T0)),
            Err(Error::InvalidArgument)
        ));
    }

    // -- K7-3: the scrub repair step (plan §2.3 / harness P07) -----------

    /// A fresh 2-leg mirror with concrete handles to both legs (for the
    /// byte-level corruption and verification).
    fn fresh_mirror() -> (Spa, Arc<MemDevice>, Arc<MemDevice>) {
        let l0 = Arc::new(MemDevice::new(PSIZE));
        let l1 = Arc::new(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "mirror",
            vec![
                (
                    "disk1".to_string(),
                    VdevKind::Disk,
                    Arc::from_concrete(Arc::clone(&l0)),
                    PSIZE,
                ),
                (
                    "disk2".to_string(),
                    VdevKind::Disk,
                    Arc::from_concrete(Arc::clone(&l1)),
                    PSIZE,
                ),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        (spa, l0, l1)
    }

    /// The first real (non-hole, non-embedded, level-0) MOS block as an
    /// `(objid, blkid, blkptr)` triple — a fresh pool's MOS has real
    /// fletcher4 device blocks (the MVP write path's shape).
    fn first_real_mos_block(spa: &Spa) -> (u64, u64, BlkPtr) {
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        let os = Objset::open(
            spa.dsl.sb().clone(),
            spa.dsl.arc(),
            MOS_OBJSET_ID,
            txg,
            spa.dsl.exec(),
        )
        .unwrap();
        for objid in os.object_ids() {
            if let Some(dn) = os.dnode(objid) {
                for (level, blkid, bp) in dn.bptree().iter() {
                    if level == 0 && !bp.is_hole() && !bp.is_embedded() {
                        return (objid, blkid, *bp);
                    }
                }
            }
        }
        panic!("a fresh pool's MOS has real blocks");
    }

    #[test]
    fn scrub_of_clean_mirror_issues_no_repair_io() {
        let (spa, _, _) = fresh_mirror();
        let stat = spa.scrub(T0).unwrap();
        assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
        assert_eq!(stat.zs_errors, 0);
        assert_eq!(stat.zs_bytes_processed, 0);
        assert!(
            stat.zs_bytes_examined > 0,
            "the MOS's real blocks were examined"
        );
    }

    #[test]
    fn scrub_repairs_a_corrupted_mirror_leg_and_is_clean_on_rescan() {
        let (spa, l0, l1) = fresh_mirror();
        let (objid, blkid, bp) = first_real_mos_block(&spa);
        let dev_off = bp.blk_dva[0].offset + VDEV_LABEL_START_SIZE;
        let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

        // Corrupt leg 1 with a known pattern (the first 8 bytes).
        let good = l0.bytes(dev_off, psize as usize);
        let mut bad = good.clone();
        for b in bad.iter_mut().take(8) {
            *b ^= 0xFF;
        }
        l1.put(dev_off, &bad);

        let stat = spa.scrub(T0).unwrap();
        assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
        assert_eq!(stat.zs_errors, 1); // the one bad block (the K7 fold)
        assert_eq!(stat.zs_bytes_processed, psize); // repair counted
        assert!(stat.zs_bytes_examined >= psize);

        // The bad leg is byte-identical to the good leg again.
        assert_eq!(l1.bytes(dev_off, psize as usize), good);

        // The data reads back through the ARC, checksum verified.
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        let mut os = Objset::open(
            spa.dsl.sb().clone(),
            spa.dsl.arc(),
            MOS_OBJSET_ID,
            txg,
            spa.dsl.exec(),
        )
        .unwrap();
        let data = os
            .read(objid, blkid, txg, spa.dsl.arc(), spa.dsl.exec())
            .unwrap();
        assert_eq!(data.len(), bp.lsize as usize);

        // The second scrub: zero errors, zero repair I/O.
        let stat2 = spa.scrub(T1).unwrap();
        assert_eq!(stat2.zs_state, 0);
        assert_eq!(stat2.zs_errors, 0);
        assert_eq!(stat2.zs_bytes_processed, 0);
        assert!(stat2.zs_bytes_examined >= psize);
    }

    /// The first real (non-hole, non-embedded, level-0) block of `dsobj`'s
    /// **data objset** as an `(objid, blkid, blkptr)` triple — a created ZPL
    /// dataset's data objset carries a 6-level meta-dnode tree whose level-0
    /// dnode-array blocks are real fletcher4 device blocks (the file data the
    /// P07 corruption-repair gate exercises).
    fn first_real_dataset_block(spa: &Spa, dsobj: u64) -> (u64, u64, BlkPtr) {
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        let os = spa.dsl().open_objset_for_scan(dsobj, txg).unwrap();
        for objid in os.object_ids() {
            if let Some(dn) = os.dnode(objid) {
                for (level, blkid, bp) in dn.bptree().iter() {
                    if level == 0 && !bp.is_hole() && !bp.is_embedded() {
                        return (objid, blkid, *bp);
                    }
                }
            }
        }
        panic!("a created dataset's data objset has real blocks");
    }

    #[test]
    fn scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan() {
        let (mut spa, l0, l1) = fresh_mirror();
        // A real ZPL dataset: its data objset (objset id = the dsobj) holds
        // the file data the P07 corruption-repair gate targets — the old
        // MOS-only scrub never visited it.
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        // The dataset's dsobj (the data-objset id); the name is the full
        // path the pool joins under its own name ("mirror/data").
        let dsobj = spa.dsl().dataset_by_name("mirror/data").unwrap().dsobj;
        let (objid, blkid, bp) = first_real_dataset_block(&spa, dsobj);
        let dev_off = bp.blk_dva[0].offset + VDEV_LABEL_START_SIZE;
        let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

        // Corrupt leg 1 with a known pattern (the first 8 bytes).
        let good = l0.bytes(dev_off, psize as usize);
        let mut bad = good.clone();
        for b in bad.iter_mut().take(8) {
            *b ^= 0xFF;
        }
        l1.put(dev_off, &bad);

        // The first scrub repairs the bad dataset block from leg 0.
        let stat = spa.scrub(T1).unwrap();
        assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
        assert_eq!(stat.zs_errors, 1); // the one bad block (the K7 fold)
        assert_eq!(stat.zs_bytes_processed, psize); // repair counted
        assert!(stat.zs_bytes_examined >= psize);

        // The bad leg is byte-identical to the good leg again.
        assert_eq!(l1.bytes(dev_off, psize as usize), good);

        // The data reads back through the ARC, checksum verified.
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        let mut os = spa.dsl().open_objset_for_scan(dsobj, txg).unwrap();
        let data = os
            .read(objid, blkid, txg, spa.dsl().arc(), spa.dsl().exec())
            .unwrap();
        assert_eq!(data.len(), bp.lsize as usize);

        // The second scrub: zero errors, zero repair I/O.
        let stat2 = spa.scrub(T1).unwrap();
        assert_eq!(stat2.zs_state, 0);
        assert_eq!(stat2.zs_errors, 0);
        assert_eq!(stat2.zs_bytes_processed, 0);
        assert!(stat2.zs_bytes_examined >= psize);
    }

    #[test]
    fn create_refuses_in_use_device() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let leaves = vec![("dup".to_string(), VdevKind::Disk, dev, PSIZE)];
        let spa = Spa::create("used", leaves.clone(), &FixedTime(T0)).unwrap();
        drop(spa);
        let again = Spa::create("other", leaves, &FixedTime(T0));
        assert!(matches!(again, Err(Error::AlreadyExists)));
    }

    #[test]
    fn create_catches_duplicate_leaf_in_one_call() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let dup = Spa::create(
            "dup",
            vec![
                ("dup2".to_string(), VdevKind::Disk, dev.clone(), PSIZE),
                ("dup2".to_string(), VdevKind::Disk, dev.clone(), PSIZE),
            ],
            &FixedTime(T0),
        );
        assert!(matches!(dup, Err(Error::AlreadyExists)));
    }

    #[test]
    fn sync_writes_current_txg() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "synctank",
            vec![("sync".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Rotate to txg 2, then sync at a later wall clock.
        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();

        let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
            .unwrap()
            .unwrap();
        assert_eq!(ub.ub_txg, 2);
        assert_eq!(ub.ub_timestamp, T1 / NANOS_PER_SEC);
        assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);

        let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.get_u64("txg").unwrap(), 2);
        assert_eq!(cfg.get_string("name").unwrap(), "synctank");
    }

    #[test]
    fn export_closes_and_blocks_ops() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "exp",
            vec![("exp".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        spa.export(false, &FixedTime(T0)).unwrap();
        assert_eq!(spa.state, SpaState::Closed);
        assert_eq!(spa.vdevs[1].state(), crate::vdev::VdevState::Closed);
        assert!(matches!(spa.sync(&FixedTime(T1)), Err(Error::NotPermitted)));
        assert!(matches!(spa.destroy(false), Err(Error::NotPermitted)));

        // The pool can still be imported afterwards.
        let imported = Spa::import(vec![("exp".to_string(), dev, PSIZE)]).unwrap();
        assert_eq!(imported.state, SpaState::Open);
    }

    #[test]
    fn destroy_clears_labels() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "dst",
            vec![("dst".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        spa.destroy(false).unwrap();
        assert_eq!(spa.state, SpaState::Closed);

        // All four labels of the leaf are wiped.
        assert!(vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .is_none());
        assert!(vdev_uberblock_load(dev.as_ref(), PSIZE, 12)
            .unwrap()
            .is_none());

        // ...so the pool is gone.
        let gone = Spa::import(vec![("dst".to_string(), dev, PSIZE)]);
        assert!(matches!(gone, Err(Error::PoolNotFound)));
    }

    #[test]
    fn status_shape() {
        let d1 = dev_arc(MemDevice::new(PSIZE));
        let d2 = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "shape",
            vec![
                ("diskA".to_string(), VdevKind::Disk, d1, PSIZE),
                ("diskB".to_string(), VdevKind::Disk, d2, PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        let st = spa.status();
        assert_eq!(
            st.get_u64("version").unwrap(),
            crate::vdev::label::SPA_VERSION
        );
        assert_eq!(st.get_string("name").unwrap(), "shape");
        assert_eq!(st.get_u64("state").unwrap(), POOL_STATE_ACTIVE);
        assert_eq!(st.get_u64("pool_guid").unwrap(), spa.guid);
        assert_eq!(st.get_u64("vdev_children").unwrap(), 1);
        // guid / top_guid are the top vdev's guid (oracle: == leaf guid).
        assert_eq!(st.get_u64("top_guid").unwrap(), spa.vdevs[1].guid);
        assert_eq!(st.get_u64("guid").unwrap(), spa.vdevs[1].guid);

        // Single top vdev: `vdev_tree` is the mirror itself (no root node).
        let tree = st.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "mirror");
        assert_eq!(tree.get_u64("id").unwrap(), 0);
        assert_eq!(tree.get_u64("guid").unwrap(), spa.vdevs[1].guid);
        // Top-level vdev: metaslab surface present.
        assert!(tree.get_u64("metaslab_shift").is_some());
        assert_eq!(tree.get_u64("ashift").unwrap(), 9);
        // The mirror's asize is its smallest leg's (psize − both label regions).
        assert_eq!(
            tree.get_u64("asize").unwrap(),
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE - crate::vdev::VDEV_LABEL_END_SIZE
        );

        let disks = tree.get_nvlist_array("children").unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].get_string("path").unwrap(), "diskA");
        assert_eq!(disks[0].get_u64("whole_disk").unwrap(), 0);
        assert_eq!(disks[0].get_u64("top_guid").unwrap(), spa.vdevs[1].guid);
        // Non-top vdevs carry no metaslab surface (top vdev only).
        assert!(disks[0].get_u64("metaslab_shift").is_none());
        assert!(disks[0].get_u64("rotational").is_none());
    }

    #[test]
    fn import_rejects_bad_guid_sum() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "badsum",
            vec![("badsum".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Tamper with the on-disk uberblock's guid sum (the leaf's ashift
        // drives the uberblock ring slot size: 9 → shift 10 → 1 KiB slots).
        let mut ub = spa.uberblock.take().unwrap();
        ub.ub_guid_sum = 0xDEAD_BEEF;
        for _ in 0..4 {
            crate::vdev::label::vdev_uberblock_sync(dev.as_ref(), PSIZE, 9, &ub).unwrap();
        }
        drop(spa);

        let imported = Spa::import(vec![("badsum".to_string(), dev, PSIZE)]);
        assert!(matches!(imported, Err(Error::Corrupt)));
    }

    /// A unique temp-file path per test (parallel tests don't collide).
    fn temp_img(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oxidefs_{name}_{}.img", std::process::id()))
    }

    /// Pre-size a backing file to `size` bytes.
    ///
    /// A file vdev requires an existing, suitably-sized backing file (as
    /// `zpool create tank /path/file.img` requires the file to exist); the
    /// pool never creates or grows the file itself.
    fn pre_size(path: &std::path::Path, size: u64) {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(path)
            .unwrap();
        f.set_len(size).unwrap();
    }

    #[test]
    fn create_file_pool_and_import() {
        let path = temp_img("filepool");
        let path_str = path.display().to_string();
        pre_size(&path, PSIZE);
        let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());

        let spa = Spa::create(
            "filepool",
            vec![(path_str.clone(), VdevKind::File, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // File leaf: real geometry from the real psize (unlike the disk stub).
        assert_eq!(spa.vdevs.len(), 2);
        assert!(matches!(spa.vdevs[1].kind, VdevKind::File));
        assert_eq!(spa.vdevs[1].state(), crate::vdev::VdevState::Healthy);
        assert_eq!(spa.vdevs[1].ashift(), 9); // SPA_MINBLOCKSHIFT (512B), not the disk default
        assert_eq!(
            spa.vdevs[1].meta_size(),
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
        );

        // Labels landed in all four slots.
        for l in 0..4 {
            let cfg = crate::vdev::label::vdev_label_read_config(dev.as_ref(), PSIZE, l).unwrap();
            assert!(cfg.is_some(), "label {l} must carry the config");
        }

        // Import over the *same file*: identity + kind must survive.
        let imported = Spa::import(vec![(path_str.clone(), dev.clone(), PSIZE)]).unwrap();
        assert_eq!(imported.state, SpaState::Open);
        assert_eq!(imported.name, "filepool");
        assert_eq!(imported.guid, spa.guid);
        assert!(
            matches!(imported.vdevs[1].kind, VdevKind::File),
            "a file vdev must stay a file vdev across import"
        );
        assert_eq!(imported.vdevs[1].path, Some(path_str.clone()));
        assert_eq!(imported.vdevs[1].state(), crate::vdev::VdevState::Healthy);
        assert_eq!(imported.create_txg, 1);
        let ub = imported.uberblock.as_ref().unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);

        // The config re-emits the top leaf directly (no root wrapper):
        // type "file", real `asize`, no `rotational` (byte-compat surface).
        let st = imported.status();
        let tree = st.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "file");
        assert_eq!(tree.get_string("path").unwrap(), &path_str);
        assert_eq!(tree.get_u64("ashift").unwrap(), 9); // SPA_MINBLOCKSHIFT
        assert_eq!(tree.get_u64("min_alloc").unwrap(), 512); // 1 << 9
        assert_eq!(
            tree.get_u64("asize").unwrap(),
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE - crate::vdev::VDEV_LABEL_END_SIZE
        );
        assert!(tree.get_u64("rotational").is_none());
        // Top-level min_alloc/max_alloc == the leaf min_asize (fork oracle).
        assert_eq!(st.get_u64("min_alloc").unwrap(), 512);
        assert_eq!(st.get_u64("max_alloc").unwrap(), 512);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_pool_survives_reopen() {
        let path = temp_img("filepersist");
        let path_str = path.display().to_string();

        // Process A: create, sync, export, drop everything (closes the fd).
        {
            pre_size(&path, PSIZE);
            let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());
            let mut spa = Spa::create(
                "persist",
                vec![(path_str.clone(), VdevKind::File, dev.clone(), PSIZE)],
                &FixedTime(T0),
            )
            .unwrap();
            spa.txg.lock().open(); // rotate to txg 2
            spa.sync(&FixedTime(T1)).unwrap();
            spa.export(false, &FixedTime(T0)).unwrap();
            drop(spa);
            drop(dev);
        }

        // Process B: open the same file fresh and import.
        let dev2 = dev_arc(FileBlockIo::open(&path, 4096).unwrap());
        let imported = Spa::import(vec![(path_str.clone(), dev2, PSIZE)]).unwrap();
        assert_eq!(imported.name, "persist");
        assert!(matches!(imported.vdevs[1].kind, VdevKind::File));
        assert_eq!(imported.vdevs[1].state(), crate::vdev::VdevState::Healthy);
        assert_eq!(
            imported.vdevs[1].meta_size(),
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
        );
        assert_eq!(imported.uberblock.unwrap().ub_txg, 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_file_pool_too_small() {
        let path = temp_img("filetoo_small");
        let small = 1 * 1024 * 1024;
        pre_size(&path, small);
        let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());

        // Below FILE_MIN_SIZE (label start + end regions): refuse to create.
        let result = Spa::create(
            "tiny",
            vec![(
                path.display().to_string(),
                VdevKind::File,
                dev.clone(),
                small,
            )],
            &FixedTime(T0),
        );
        assert!(result.is_err());

        // ...and it left no labels behind.
        assert!(
            crate::vdev::label::vdev_label_read_best_config(dev.as_ref(), small)
                .unwrap()
                .is_none()
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_rejects_non_leaf_kinds() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let result = Spa::create(
            "badkind",
            vec![("raidz0".to_string(), VdevKind::Raidz, dev, PSIZE)],
            &FixedTime(T0),
        );
        assert!(matches!(result, Err(Error::NotSupported)));
    }

    // ── VDEV-1: dispatch parity, error codes, import hardening ─────────

    /// Build a synthetic config node of the given type (the shape
    /// [`build_node`] consumes from a label's `vdev_tree`).
    fn config_node_of_type(type_str: &str, guid: u64) -> Nvlist {
        let mut node = Nvlist::new();
        node.set_string("type", type_str);
        node.set_u64("guid", guid);
        node.set_u64("top_guid", guid);
        node
    }

    /// (a)+(b): every refused composite imports as its *own* kind and then
    /// fails to open with `EINVAL` (C `vdev_alloc` parity, vdev.c:822-841) —
    /// never silently carried as a disk leaf (the data-integrity line).
    ///
    /// `indirect` is *not* in this set: it is a valid C type we do not
    /// implement, so it refuses with **EOPNOTSUPP** (VDEV-6, documented
    /// deviation) — see `import_indirect_refuses_with_enotsup`.
    #[test]
    fn import_refused_kinds_construct_and_refuse_with_einvalid() {
        for (kind, name) in [
            (VdevKind::Raidz, "raidz"),
            (VdevKind::Draid, "draid"),
            (VdevKind::Dspare, "dspare"),
            (VdevKind::Spare, "spare"),
            (VdevKind::Replacing, "replacing"),
            (VdevKind::Log, "log"),
            (VdevKind::L2cache, "l2cache"),
        ] {
            let node = config_node_of_type(name, 0xA0_000_0000 | (name.len() as u64));
            let mut vdevs = Vec::new();
            let mut devices = Vec::new();
            let mut psizes = Vec::new();
            let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
            let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes)
                .unwrap_or_else(|e| panic!("{name}: build_node must succeed: {e:?}"));
            let vd = &vdevs[id.get() as usize - 1];
            assert_eq!(vd.kind, kind, "{name} must construct as its own kind");
            let result = vdev_open(vd, 0);
            assert!(
                matches!(result, Err(Error::InvalidArgument)),
                "{name}: open must be EINVAL (got {result:?})"
            );
            // EINVAL, not EOPNOTSUPP/EIO — the C `vdev_alloc` parity.
            assert_eq!(Error::InvalidArgument.to_errno(), 22);
        }
    }

    /// (d): an `indirect` vdev is a *valid* C type (the `zpool remove` /
    /// indirect subsystem) that we do not implement — import refuses it with
    /// **EOPNOTSUPP** (a documented deviation from C, which imports it fine),
    /// never misparsing it into a working pool.
    #[test]
    fn import_indirect_refuses_with_enotsup() {
        let node = config_node_of_type("indirect", 0xA1_000_0000);
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
        let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes)
            .unwrap_or_else(|e| panic!("indirect: build_node must succeed: {e:?}"));
        let vd = &vdevs[id.get() as usize - 1];
        assert_eq!(
            vd.kind,
            VdevKind::Indirect,
            "indirect must construct as its own kind"
        );
        let result = vdev_open(vd, 0);
        assert!(
            matches!(result, Err(Error::NotSupported)),
            "indirect: open must be EOPNOTSUPP, not EINVAL (got {result:?})"
        );
        assert_eq!(Error::NotSupported.to_errno(), 95); // EOPNOTSUPP == ENOTSUP on Linux
                                                        // A clear aux for `zpool status` display.
        assert_eq!(vd.aux(), crate::vdev::VdevAux::UnsupportedFeature);
    }

    /// (b, continued): `top` is Rust-only (C has no `top` type, so C fails
    /// EINVAL on it) — refused with `EINVAL` at construction, before anything
    /// is opened.
    #[test]
    fn import_top_is_invalid_argument() {
        let node = config_node_of_type("top", 1);
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
        let result = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes);
        assert!(matches!(result, Err(Error::InvalidArgument)));
        assert_eq!(Error::InvalidArgument.to_errno(), 22); // EINVAL
    }

    /// (c): a garbage type string is `EINVAL` (not EIO/Corrupt) — C
    /// `vdev_alloc` fails EINVAL on a type it does not know, and the old
    /// `Corrupt` (EIO) fallback is gone.
    #[test]
    fn import_unknown_type_string_is_invalid_argument_not_corrupt() {
        let node = config_node_of_type("bogus_type_zzz", 1);
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
        let result = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes);
        assert!(
            matches!(result, Err(Error::InvalidArgument)),
            "unknown type must be EINVAL, not {result:?}"
        );
        assert_ne!(
            result.as_ref().err().map(|e| e.to_errno()),
            Some(5),
            "must not be EIO/Corrupt"
        );
    }

    /// (d): a `missing` leg imports (open *pretends success*, stays `Offline`)
    /// and I/O to it fails `ENOTSUP` — C `vdev_missing.c:47/:71-73`. A `hole`
    /// behaves identically.
    #[test]
    fn import_missing_leg_opens_offline_and_io_is_not_supported() {
        for new_vdev in [
            crate::vdev::missing::missing_new,
            crate::vdev::missing::hole_new,
        ] {
            let vdev = new_vdev(0x5EA5).unwrap();
            // Open pretends success (C vdev_missing_open) — the leg does not
            // sink the import of the rest of the tree.
            assert!(vdev_open(&vdev, 0).is_ok());
            assert_eq!(vdev.state(), crate::vdev::VdevState::Offline);
            // I/O to the missing leg fails ENOTSUP (EOPNOTSUPP == ENOTSUP ==
            // 95 on Linux — the C-parity errno).
            let mut zio = crate::io::Zio::new(
                crate::io::types::ZioType::Read,
                oxidefs_core::Txg(0),
                crate::io::types::ZioPriority::SyncRead,
            );
            let executor = crate::io::zio::MockExecutor::new(1024);
            let result = crate::vdev::vdev_io_start(&vdev, &mut zio, &executor);
            assert!(
                matches!(result, Err(Error::NotSupported)),
                "missing/hole I/O must be ENOTSUP (got {result:?})"
            );
            assert_eq!(Error::NotSupported.to_errno(), 95);
        }
    }

    /// (e): a supported kind (`disk`) is behavior-unchanged — `build_node`
    /// carries it as a disk leaf matched to the provided device.
    #[test]
    fn import_disk_kind_is_behavior_unchanged() {
        // A C-created disk node carries its `path`; the import matches the
        // supplied leaf against it (exact path first, then basename).
        let mut node = Nvlist::new();
        node.set_string("type", "disk");
        node.set_u64("guid", 0xD15C);
        node.set_u64("top_guid", 0xD15C);
        node.set_string("path", "disk0");
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let dev = dev_arc(MemDevice::new(PSIZE));
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = vec![("disk0".to_string(), dev, PSIZE)];
        let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes).unwrap();
        let vd = &vdevs[id.get() as usize - 1];
        assert_eq!(vd.kind, VdevKind::Disk);
        assert!(
            devices[id.get() as usize - 1].is_some(),
            "leaf matched the device"
        );
        assert_eq!(psizes[id.get() as usize - 1], PSIZE);
    }

    /// (c): a `log:`/`l2cache:` *section* is a **disk-typed** vdev carrying
    /// the `is_log` / `isl2cache` property (C `vdev.c:875-880`), *not* a
    /// `log`-typed node. It imports as an ordinary disk (behavior-unchanged),
    /// distinct from a `log`-typed `vdev_tree` entry (refused, EINVAL — test
    /// (b) above). The `status -v` rendering of the section is VDEV-7.
    #[test]
    fn import_disk_typed_with_is_log_is_just_a_disk() {
        let mut node = Nvlist::new();
        node.set_string("type", "disk");
        node.set_u64("guid", 0xC4C3);
        node.set_u64("top_guid", 0xC4C3);
        node.set_string("path", "slog0");
        node.set_u64("is_log", 1); // C `is_log` property (a `log:` section)
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let dev = dev_arc(MemDevice::new(PSIZE));
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = vec![("slog0".to_string(), dev, PSIZE)];
        let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes).unwrap();
        let vd = &vdevs[id.get() as usize - 1];
        // A disk-typed node with `is_log` imports as a plain disk — **not**
        // the refused `Log` kind (that would be a `log`-typed entry, refused
        // with EINVAL at open).
        assert_eq!(
            vd.kind,
            VdevKind::Disk,
            "a log: section is a disk, not a refused kind"
        );
        assert!(
            devices[id.get() as usize - 1].is_some(),
            "the log: disk matches its device"
        );
    }

    #[test]
    fn guid_is_deterministic_nonzero() {
        let a = guid_from_seed("tank", 3);
        let b = guid_from_seed("tank", 3);
        assert_eq!(a, b);
        assert_ne!(a, 0);
        assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank", 4));
        assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank2", 3));
    }

    // ── PLAN §8.7: the composer's invariants (P01–P04) ────────────────

    /// PLAN §8.1: `Spa` is `Send + Sync` (the pool is shared across threads).
    #[test]
    fn spa_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Spa>();
    }

    /// The pool's address space is the smallest leg's `psize` minus the two
    /// label regions (a mirror is bounded by its smallest leg — C
    /// `vdev_mirror`); the ARC target is a quarter of it.
    #[test]
    fn data_region_size_is_the_smallest_leg_minus_labels() {
        let d1 = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "dr1",
            vec![("dr1".to_string(), VdevKind::Disk, d1, PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.data_region_size,
            PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE
        );
        assert_eq!(spa.arc_target, spa.data_region_size / 4);

        // A mirror is bounded by its *smallest* leg.
        let big = PSIZE + 8 * 1024 * 1024;
        let d2 = dev_arc(MemDevice::new(PSIZE));
        let d3 = dev_arc(MemDevice::new(big));
        let spa = Spa::create(
            "dr2",
            vec![
                ("dr2a".to_string(), VdevKind::Disk, d2, PSIZE),
                ("dr2b".to_string(), VdevKind::Disk, d3, big),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.data_region_size,
            PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE
        );
    }

    /// Create → datasets → sync → export → import: the dataset tree (names,
    /// dsobjs, parent links) survives the round trip through the data
    /// region — the pool exposes its datasets to upper layers (PLAN §8.4).
    #[test]
    fn create_import_round_trip_preserves_datasets() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "rt",
            vec![("rt".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.create_dataset("data/nested", &FixedTime(T1)).unwrap();
        // The C-importable layout (K2a Step 2) carries the three `$ORIGIN`
        // specials + the root alongside the two user datasets.
        assert_eq!(spa.datasets().len(), 5); // root + 3 specials + data + data/nested
        spa.sync(&FixedTime(T1)).unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);

        let imported = Spa::import(vec![("rt".to_string(), dev, PSIZE)]).unwrap();
        let dsl = imported.dsl();
        assert_eq!(dsl.datasets().len(), 5);
        let root = dsl.dataset_by_name("rt").expect("the root dataset");
        assert_eq!(dsl.root_dsobj(), root.dsobj);
        let data = dsl.dataset_by_name("rt/data").expect("rt/data");
        let nested = dsl
            .dataset_by_name("rt/data/nested")
            .expect("rt/data/nested");
        // C convention: `dd_parent_obj` is the parent's **dir** object.
        assert_eq!(data.dd.dd_parent_obj, root.ds.ds_dir_obj);
        assert_eq!(nested.dd.dd_parent_obj, data.ds.ds_dir_obj);
    }

    /// C `zpool destroy`: refused with EBUSY ("must use -f") while non-root
    /// datasets remain; with `force` they are reclaimed, the labels are
    /// cleared, and the pool exported.
    #[test]
    fn destroy_refuses_without_force_and_reclaims_with_force() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "dstds",
            vec![("dstds".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        spa.create_dataset("data", &FixedTime(T1)).unwrap();

        // C `zpool destroy` (no -f): EBUSY — the dataset must go first.
        assert!(matches!(
            spa.destroy(false),
            Err(Error::TemporarilyUnavailable)
        ));

        // The refusal left the pool untouched.
        assert_eq!(spa.state, SpaState::Open);
        assert!(spa.dsl().dataset_by_name("dstds/data").is_some());

        // C `zpool destroy -f`: reclaimed, unlabelled, exported.
        spa.destroy(true).unwrap();
        assert_eq!(spa.state, SpaState::Closed);
        assert!(vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .is_none());
        let gone = Spa::import(vec![("dstds".to_string(), dev, PSIZE)]);
        assert!(matches!(gone, Err(Error::PoolNotFound)));
    }

    /// The capacity surface (C `zpool status`: size / allocated / free).
    #[test]
    fn status_reports_capacity() {
        let d1 = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "cap",
            vec![("cap".to_string(), VdevKind::Disk, d1, PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        let st = spa.status();
        let size = st.get_u64("size").unwrap();
        let allocated = st.get_u64("allocated").unwrap();
        let free = st.get_u64("free").unwrap();

        // size — the pool's address space (the data region).
        assert_eq!(size, PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE);
        // allocated — the pool's metadata (the MOS object graph; a C-model
        // pool's space map allocates from asize 0 up, so some is always used).
        assert!(allocated > 0, "the pool's metadata must allocate space");
        // allocated + free covers the whole address space: a C-model pool's
        // space map uses the full `asize` (from 0 up), so there is no
        // `DATA_START` headroom to exclude (unlike the legacy bump allocator's
        // 1 MiB superblock-blob head).
        assert_eq!(allocated + free, size);
    }

    // ── K3: import / export / tryimport ──────────────────────────────────────

    /// C `spa_tryimport`: a read-only label probe; a mirror's legs are
    /// deduped by `pool_guid`; an unlabelled device is silently skipped;
    /// the result is sorted by pool name.
    #[test]
    fn tryimport_finds_and_dedupes_candidates() {
        let a = dev_arc(MemDevice::new(PSIZE));
        let b = dev_arc(MemDevice::new(PSIZE));
        let blank = dev_arc(MemDevice::new(PSIZE));
        let m1 = dev_arc(MemDevice::new(PSIZE));
        let m2 = dev_arc(MemDevice::new(PSIZE));

        Spa::create(
            "alpha",
            vec![("a".to_string(), VdevKind::Disk, a.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        Spa::create(
            "beta",
            vec![("b".to_string(), VdevKind::Disk, b.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        // A mirror: both legs report the same pool.
        Spa::create(
            "mirror",
            vec![
                ("m1".to_string(), VdevKind::Disk, m1.clone(), PSIZE),
                ("m2".to_string(), VdevKind::Disk, m2.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        let found = Spa::tryimport(vec![
            ("a".to_string(), a, PSIZE),
            ("b".to_string(), b, PSIZE),
            ("blank".to_string(), blank, PSIZE),
            ("m1".to_string(), m1, PSIZE),
            ("m2".to_string(), m2, PSIZE),
        ])
        .unwrap();

        // alpha + beta + mirror (deduped from two legs); the blank device
        // contributes nothing.
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].get_string("name"), Some("alpha"));
        assert_eq!(found[1].get_string("name"), Some("beta"));
        assert_eq!(found[2].get_string("name"), Some("mirror"));
        for cfg in &found {
            assert!(cfg.get_u64("pool_guid").is_some());
            // Read-only probe: the label's state is untouched (ACTIVE).
            assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_ACTIVE));
        }

        // No devices: nothing to probe.
        assert!(matches!(
            Spa::tryimport(vec![]),
            Err(Error::InvalidArgument)
        ));
    }

    /// C `zpool import -F` / `zc_guid`: a pool whose labels still say ACTIVE
    /// is refused without `force` (EBUSY); a guid mismatch is refused
    /// (EINVAL); the correct guid + `force` imports.
    #[test]
    fn import_opts_gates_active_state_and_guid() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let spa = Spa::create(
            "gate",
            vec![("gate".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        let guid = spa.guid;

        let leaves = || vec![("gate".to_string(), dev.clone(), PSIZE)];

        // The create-time label says ACTIVE: refused without force.
        assert!(matches!(
            Spa::import_opts(leaves(), None, None, false),
            Err(Error::TemporarilyUnavailable)
        ));
        // Guid mismatch → the EINVAL surface (C `zfs_ioc_pool_import`).
        assert!(matches!(
            Spa::import_opts(leaves(), Some(0xdead_beef), None, true),
            Err(Error::InvalidArgument)
        ));
        // Correct guid + force → imported.
        let imported = Spa::import_opts(leaves(), Some(guid), None, true).unwrap();
        assert_eq!(imported.name, "gate");
        assert_eq!(imported.guid, guid);
        drop(imported);
    }

    /// C `zpool import <newname>`: the namespace name changes, but the
    /// on-disk dataset identity (the MOS name map) keeps the original name.
    #[test]
    fn import_opts_renames_the_namespace_name() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);

        // The label now says EXPORTED → no force needed.
        let imported = Spa::import_opts(
            vec![("tank".to_string(), dev, PSIZE)],
            None,
            Some("tank2"),
            false,
        )
        .unwrap();
        assert_eq!(imported.name, "tank2");
        // The data layer keeps the on-disk identity (the original name).
        assert_eq!(imported.dsl().name(), "tank");
        assert!(imported.dsl().dataset_by_name("tank").is_some());
        assert!(imported.dsl().dataset_by_name("tank/data").is_some());
        assert!(imported.dsl().dataset_by_name("tank2").is_none());
    }

    /// C `spa_export`: the labels end `POOL_STATE_EXPORTED` (C `spa_unload`
    /// label sync, txg not advanced), and a second export is refused (C
    /// `spa_lookup` ENOENT).
    #[test]
    fn export_marks_labels_exported_and_refuses_reexport() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "exp2",
            vec![("exp2".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Before the export: the label says ACTIVE (the create state).
        let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_ACTIVE));

        spa.export(false, &FixedTime(T0)).unwrap();
        assert_eq!(spa.state, SpaState::Closed);
        // C `spa_lookup`: the namespace entry is gone → ENOENT surface.
        assert!(matches!(spa.export(false, &FixedTime(T0)), Err(Error::NotPermitted)));

        // The label now says EXPORTED; the txg was not advanced.
        let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_EXPORTED));
        assert_eq!(cfg.get_u64("txg"), Some(1));

        // ...and the pool still imports (the plain fast path is check-free).
        let imported = Spa::import(vec![("exp2".to_string(), dev, PSIZE)]).unwrap();
        assert_eq!(imported.state, SpaState::Open);
    }

    /// C `zpool destroy` stamps `POOL_STATE_DESTROYED` in the surviving
    /// labels and frees the MOS objects; C's `zpool import` refuses such
    /// a pool on every non-`-D` path (userland state filter +
    /// `vdev_validate`'s `state != POOL_STATE_ACTIVE` gate), and the
    /// scan never lists it. So: import is refused with or without force,
    /// and the probe returns no candidate.
    #[test]
    fn destroyed_labels_are_never_importable() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        Spa::create(
            "gone",
            vec![("gone".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Simulate C `zpool destroy`: re-stamp the labels DESTROYED
        // (state 2), everything else left intact.
        let config = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        let mut config = config;
        config.set_u64("state", POOL_STATE_DESTROYED);
        for l in 0..crate::vdev::VDEV_LABELS {
            crate::vdev::label::vdev_label_write_config(dev.as_ref(), PSIZE, l, &config).unwrap();
        }

        // Import is refused — even with force (C's `-Df` verbatim import
        // is the only path that sees a destroyed pool; unsupported here).
        let leaves = || vec![("gone".to_string(), dev.clone(), PSIZE)];
        assert!(matches!(
            Spa::import_opts(leaves(), None, None, false),
            Err(Error::PoolNotFound)
        ));
        assert!(matches!(
            Spa::import_opts(leaves(), None, None, true),
            Err(Error::PoolNotFound)
        ));
        // And the scan never lists the pool (C: "no pools available
        // to import").
        assert!(Spa::tryimport(vec![("gone".to_string(), dev, PSIZE)])
            .unwrap()
            .is_empty());
    }

    /// Regression: the fuse `spa_export_pool` flow — create → re-import
    /// (the re-open `spa_export_pool` performs) → export (on the re-imported
    /// pool) → import. The intermediate reopen leaves C-view MOS records in
    /// the pool being exported, so the export's space-map sync + MOS repack
    /// must converge: the re-imported pool's space-map bodies verify cleanly.
    #[test]
    fn export_import_round_trip_after_reopen() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        Spa::create(
            "rt",
            vec![("rt".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        // `spa_export_pool` re-opens the pool before exporting it.
        let mut spa2 = Spa::import(vec![("rt".to_string(), dev.clone(), PSIZE)]).unwrap();
        spa2.export(false, &FixedTime(T0)).unwrap();
        drop(spa2);
        let imported = Spa::import_opts(
            vec![("rt".to_string(), dev, PSIZE)],
            None,
            Some("rt2"),
            false,
        )
        .unwrap();
        assert_eq!(imported.dsl().name(), "rt");
    }

    /// C `zpool export` → `txg_wait_synced`: the export's flush commits
    /// pending dataset work, so an un-synced dataset survives
    /// export → import.
    #[test]
    fn export_flushes_unsynced_datasets() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "flush",
            vec![("flush".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Create a dataset without an explicit `sync` (C `zpool export`
        // runs `txg_wait_synced` itself).
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);

        let imported = Spa::import(vec![("flush".to_string(), dev, PSIZE)]).unwrap();
        assert!(imported.dsl().dataset_by_name("flush/data").is_some());
    }

    // -- K7-4: vdev add (config / identity MVP) -----------------------------

    #[test]
    fn vdev_add_single_and_mirror_updates_config_identity() {
        // A single-disk pool with data (a dataset + a sync).
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let dev3 = dev_arc(MemDevice::new(PSIZE));

        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        let used_before = spa.used_space();
        let data_region_before = spa.data_region_size;
        assert_eq!(spa.vdevs[0].children.len(), 1, "one top after create");

        // ── Add a single-disk top ──────────────────────────────────────
        spa.vdev_add(
            vec![("add1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .unwrap();
        assert_eq!(spa.vdevs.len(), 3, "root + original disk + new disk");
        assert_eq!(
            spa.vdevs[0].children.len(),
            2,
            "two tops after the single add"
        );
        assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
        assert_eq!(
            spa.vdevs[2].top,
            Some(NonZeroU64::try_from(3).unwrap()),
            "the new disk is its own top"
        );
        assert_eq!(
            spa.vdevs[2].parent,
            Some(NonZeroU64::try_from(1).unwrap()),
            "child of the root"
        );

        // ── Add a mirror top ───────────────────────────────────────────
        spa.vdev_add(
            vec![
                ("add2".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
                ("add3".to_string(), VdevKind::Disk, dev3.clone(), PSIZE),
            ],
            &FixedTime(T1),
        )
        .unwrap();
        assert_eq!(
            spa.vdevs.len(),
            6,
            "root + 2 disk tops + mirror + 2 mirror legs"
        );
        assert!(matches!(spa.vdevs[3].kind, VdevKind::Mirror));
        assert_eq!(spa.vdevs[3].children.len(), 2, "the mirror has 2 legs");
        assert_eq!(spa.vdevs[0].children.len(), 3, "three tops after both adds");

        // ── The guid_sum formula (the parity trap), pinned on the real tree:
        //    root = root.guid + Σ tops; each top = its guid + Σ children.
        assert_eq!(
            spa.vdevs[0].guid_sum,
            spa.vdevs[0]
                .guid
                .wrapping_add(spa.vdevs[1].guid_sum)
                .wrapping_add(spa.vdevs[2].guid_sum)
                .wrapping_add(spa.vdevs[3].guid_sum),
            "root guid_sum = root.guid + the three tops' sums"
        );
        assert_eq!(
            spa.vdevs[3].guid_sum,
            spa.vdevs[3]
                .guid
                .wrapping_add(spa.vdevs[4].guid_sum)
                .wrapping_add(spa.vdevs[5].guid_sum),
            "mirror guid_sum = mirror.guid + its two legs' sums"
        );

        // ── status() shows the three tops ──────────────────────────────
        let status = spa.status();
        let tree = status.get_nvlist("vdev_tree").expect("vdev_tree");
        assert_eq!(
            tree.get_string("type"),
            Some("root"),
            "multi-top config: the tree is the root"
        );
        let tops = tree.get_nvlist_array("children").expect("tops");
        assert_eq!(tops.len(), 3, "status shows three tops");
        assert!(tops.iter().any(|t| t.get_string("type") == Some("disk")));
        assert!(tops.iter().any(|t| t.get_string("type") == Some("mirror")));

        // ── The on-disk config (a C reader's view) carries the same tree.
        let cfg = vdev_label_read_best_config(dev0.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        let tree = cfg.get_nvlist("vdev_tree").expect("vdev_tree");
        assert_eq!(tree.get_string("type"), Some("root"));
        let tops = tree.get_nvlist_array("children").expect("tops");
        assert_eq!(tops.len(), 3);

        // ── The existing data is untouched (the I/O path is unchanged) ──
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert_eq!(
            spa.data_region_size, data_region_before,
            "the address space is unchanged"
        );
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: the identity carries the new tops ──────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        let imported = Spa::import(vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("add1".to_string(), dev1, PSIZE),
            ("add2".to_string(), dev2, PSIZE),
            ("add3".to_string(), dev3, PSIZE),
        ])
        .unwrap();
        assert_eq!(
            imported.vdevs[0].children.len(),
            3,
            "three tops after re-import"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(imported.dsl().dataset_by_name("tank/data").is_some());
    }

    #[test]
    fn vdev_add_refuses_in_use_and_duplicate() {
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // A device already in the pool is refused (C `vdev_add` EBUSY).
        let err = spa
            .vdev_add(
                vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
                &FixedTime(T1),
            )
            .unwrap_err();
        assert!(matches!(err, Error::AlreadyExists));

        // A device passed twice in one add is refused (C EBUSY duplicate).
        let err = spa
            .vdev_add(
                vec![
                    ("dup".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                    ("dup".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                ],
                &FixedTime(T1),
            )
            .unwrap_err();
        assert!(matches!(err, Error::AlreadyExists));
    }

    // -- K7-5: vdev_attach (single→mirror + resilver) ---------------------

    #[test]
    fn vdev_attach_single_to_mirror_resilvers_the_new_leg() {
        // A single-disk pool with data (a dataset + a sync).
        let mem0 = Arc::new(MemDevice::new(PSIZE));
        let mem1 = Arc::new(MemDevice::new(PSIZE));
        let dev0 = Arc::from_concrete(Arc::clone(&mem0));
        let dev1 = Arc::from_concrete(Arc::clone(&mem1));

        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        let used_before = spa.used_space();
        let data_region_before = spa.data_region_size;
        assert_eq!(spa.vdevs[0].children.len(), 1, "one top before attach");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Disk),
            "a single-disk top"
        );

        // ── Attach a new leg: single → two-leg mirror + resilver ─────────
        spa.vdev_attach(
            ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap();

        // The table: root → mirror → (source, fresh) — four vdevs.
        assert_eq!(spa.vdevs.len(), 4, "root + mirror + source + fresh leg");
        assert_eq!(spa.vdevs[0].children.len(), 1, "still one top");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Mirror),
            "the top is now a mirror"
        );
        assert_eq!(spa.vdevs[1].children.len(), 2, "the mirror has two legs");
        assert!(
            matches!(spa.vdevs[2].kind, VdevKind::Disk),
            "source leg is a disk"
        );
        assert!(
            matches!(spa.vdevs[3].kind, VdevKind::Disk),
            "fresh leg is a disk"
        );

        // All four vdevs are open and healthy.
        assert_eq!(
            spa.vdevs[1].state(),
            crate::vdev::VdevState::Healthy,
            "mirror healthy"
        );
        assert_eq!(
            spa.vdevs[2].state(),
            crate::vdev::VdevState::Healthy,
            "source leg healthy"
        );
        assert_eq!(
            spa.vdevs[3].state(),
            crate::vdev::VdevState::Healthy,
            "fresh leg healthy"
        );

        // The resilver completed: the fresh leg's DTL is empty (fully synced).
        assert!(
            spa.vdevs[3].dtl.lock().is_empty(),
            "the fresh leg is fully resilvered"
        );

        // The fresh leg's MOS is byte-identical to the source's (every real
        // block copied from the good leg — the K7-5 acceptance surface).
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        let os = Objset::open(
            spa.dsl.sb().clone(),
            spa.dsl.arc(),
            MOS_OBJSET_ID,
            txg,
            spa.dsl.exec(),
        )
        .unwrap();
        let mut checked = 0usize;
        for objid in os.object_ids() {
            let Some(dn) = os.dnode(objid) else {
                continue;
            };
            let tree = dn.bptree();
            for (_level, _blkid, bp) in tree.iter() {
                if bp.is_hole() || bp.is_embedded() {
                    continue;
                }
                let offset = bp.blk_dva[0].offset;
                let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
                let src = mem0.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
                let fresh = mem1.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
                assert_eq!(
                    src, fresh,
                    "MOS block at offset {offset} is byte-identical on both legs"
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "at least one real MOS block was copied");

        // The pool's address space + data are unchanged (single→mirror keeps
        // the same contiguous space).
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert_eq!(
            spa.data_region_size, data_region_before,
            "the address space is unchanged"
        );
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: the identity carries the mirror ──────────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        let imported = Spa::import(vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("attach1".to_string(), dev1, PSIZE),
        ])
        .unwrap();
        assert_eq!(
            imported.vdevs[0].children.len(),
            1,
            "one top after re-import"
        );
        assert!(
            matches!(imported.vdevs[1].kind, VdevKind::Mirror),
            "the mirror survives re-import"
        );
        assert_eq!(
            imported.vdevs[1].children.len(),
            2,
            "two legs after re-import"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_detach_mirror_to_single() {
        // A single-disk pool with data, then a second leg attached.
        let mem0 = Arc::new(MemDevice::new(PSIZE));
        let mem1 = Arc::new(MemDevice::new(PSIZE));
        let dev0 = Arc::from_concrete(Arc::clone(&mem0));
        let dev1 = Arc::from_concrete(Arc::clone(&mem1));

        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        spa.vdev_attach(
            ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap();

        let used_before = spa.used_space();
        let data_region_before = spa.data_region_size;
        assert_eq!(spa.vdevs.len(), 4, "mirror pool before detach");

        // ── Detach the fresh leg: mirror → single ────────────────────
        spa.vdev_detach("attach1", &FixedTime(T1)).unwrap();

        // The table is back to `[root, single-disk]` — the surviving leg
        // re-parents under the root and keeps its identity (the same vdev,
        // the pre-attach shape).
        assert_eq!(spa.vdevs.len(), 2, "root + single leg after detach");
        assert_eq!(spa.vdevs[0].children.len(), 1, "one top after detach");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Disk),
            "the top is a disk again"
        );
        assert_eq!(
            spa.vdevs[1].path.as_deref(),
            Some("tank0"),
            "the surviving leg is the original"
        );
        assert_eq!(
            spa.vdevs[1].top,
            Some(NonZeroU64::try_from(2).unwrap()),
            "the survivor is its own top"
        );
        assert_eq!(
            spa.vdevs[1].state(),
            crate::vdev::VdevState::Healthy,
            "survivor healthy"
        );

        // The detached leg's labels are cleared (the device is freed) —
        // the surviving leg still carries the pool identity.
        assert!(
            vdev_label_read_best_config(dev1.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the detached leg's labels are cleared"
        );
        assert!(
            vdev_label_read_best_config(dev0.as_ref(), PSIZE)
                .unwrap()
                .is_some(),
            "the surviving leg's labels are intact"
        );

        // The address space + data are unchanged.
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert_eq!(
            spa.data_region_size, data_region_before,
            "the address space is unchanged"
        );
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: the identity carries the single leg ──
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        // The freed leg may still be passed (a registry that lagged):
        // the config names only the survivor, so the import must ignore
        // it (this exercises the guid-sum invariant on the new shape).
        let imported = Spa::import(vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("attach1".to_string(), dev1, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.vdevs.len(), 2, "single leg after re-import");
        assert!(
            matches!(imported.vdevs[1].kind, VdevKind::Disk),
            "re-imports as a single disk"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_detach_wider_mirror_keeps_the_top() {
        // A three-leg mirror pool with data.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![
                ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                ("leg2".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        let used_before = spa.used_space();
        assert_eq!(spa.vdevs.len(), 5, "root + mirror + three legs");

        // ── Detach the middle leg: the top stays a mirror ─────────────
        spa.vdev_detach("leg1", &FixedTime(T1)).unwrap();

        assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Mirror),
            "still a mirror"
        );
        assert_eq!(
            spa.vdevs[1].children,
            vec![
                NonZeroU64::try_from(3).unwrap(),
                NonZeroU64::try_from(4).unwrap(),
            ],
            "the surviving legs, renumbered"
        );
        assert_eq!(
            spa.vdevs[2].path.as_deref(),
            Some("leg0"),
            "first survivor keeps its slot"
        );
        assert_eq!(
            spa.vdevs[3].path.as_deref(),
            Some("leg2"),
            "the last leg shifted up one slot"
        );

        // The detached leg's labels are cleared; data + space unchanged.
        assert!(
            vdev_label_read_best_config(dev1.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the detached leg's labels are cleared"
        );
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: the two-leg mirror survives ───────────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        let imported = Spa::import(vec![
            ("leg0".to_string(), dev0, PSIZE),
            ("leg2".to_string(), dev2, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.vdevs.len(), 4, "mirror + two legs after re-import");
        assert!(
            matches!(imported.vdevs[1].kind, VdevKind::Mirror),
            "the mirror survives re-import"
        );
        assert_eq!(
            imported.vdevs[1].children.len(),
            2,
            "two legs after re-import"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_detach_refuses_a_non_mirror_top_and_unknown_legs() {
        // A single-disk top: no leg to detach (C ENOTSUP) — regardless of
        // the path given.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_detach("tank0", &FixedTime(T1)),
            Err(Error::NotSupported)
        );
        assert_eq!(
            spa.vdev_detach("nope", &FixedTime(T1)),
            Err(Error::NotSupported)
        );

        // A mirror top: an unknown leg path is a target miss (C EINVAL).
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        spa.vdev_attach(
            ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_detach("nope", &FixedTime(T1)),
            Err(Error::InvalidArgument)
        );

        // Detaching either leg of a mirror is legal (a mirror replicates
        // both): removing the original leg succeeds, collapsing to the
        // fresh leg.
        spa.vdev_detach("tank0", &FixedTime(T1)).unwrap();
        assert_eq!(spa.vdevs.len(), 2, "collapsed to a single leg");
        assert_eq!(
            spa.vdevs[1].path.as_deref(),
            Some("attach1"),
            "the fresh leg survives"
        );
    }

    #[test]
    fn vdev_remove_drops_the_added_top() {
        // A single-disk pool with data, then a new top added (K7-4).
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        spa.vdev_add(
            vec![("added0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .unwrap();

        let used_before = spa.used_space();
        assert_eq!(spa.vdevs[0].children.len(), 2, "two tops after add");

        // ── Remove the added top: the pool is back to one top ─────────
        let removed = spa.vdev_remove("added0", &FixedTime(T1)).unwrap();
        assert_eq!(
            removed,
            vec!["added0".to_string()],
            "the removed leaf is reported"
        );

        assert_eq!(spa.vdevs.len(), 2, "root + single top after remove");
        assert_eq!(spa.vdevs[0].children.len(), 1, "one top after remove");
        assert_eq!(
            spa.vdevs[1].path.as_deref(),
            Some("tank0"),
            "the original top survives"
        );

        // The removed top's labels are cleared (the device is freed).
        assert!(
            vdev_label_read_best_config(dev1.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the removed top's labels are cleared"
        );

        // Data + address space unchanged (the added top held no space).
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: one top, data intact (the guid-sum
        //    invariant holds on the shrunken tree). ────────────────────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        // The freed top may still be passed (a registry that lagged):
        // the config names only the survivor, so the import must ignore
        // it.
        let imported = Spa::import(vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("added0".to_string(), dev1, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_remove_renumbers_the_later_tops() {
        // A single-disk pool; add top A (single) then top B (a two-leg
        // mirror).
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let deva = dev_arc(MemDevice::new(PSIZE));
        let devb0 = dev_arc(MemDevice::new(PSIZE));
        let devb1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        spa.vdev_add(
            vec![("topa".to_string(), VdevKind::Disk, deva.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .unwrap();
        spa.vdev_add(
            vec![
                ("topb0".to_string(), VdevKind::Disk, devb0.clone(), PSIZE),
                ("topb1".to_string(), VdevKind::Disk, devb1.clone(), PSIZE),
            ],
            &FixedTime(T1),
        )
        .unwrap();

        // Table: [root(0), tank0(1), topA(2), mirror(3), topb0(4), topb1(5)].
        assert_eq!(spa.vdevs.len(), 6, "root + three tops (one a mirror)");
        assert_eq!(spa.vdevs[0].children.len(), 3, "three tops");

        // Remove the middle top (topA): top B's mirror + legs renumber.
        let removed = spa.vdev_remove("topa", &FixedTime(T1)).unwrap();
        assert_eq!(removed, vec!["topa".to_string()]);

        // Table: [root(0), tank0(1), mirror(2), topb0(3), topb1(4)].
        assert_eq!(spa.vdevs.len(), 5, "root + two tops + two legs");
        assert_eq!(
            spa.vdevs[0].children,
            vec![
                NonZeroU64::try_from(2).unwrap(),
                NonZeroU64::try_from(3).unwrap(),
            ],
            "the root's tops renumbered"
        );
        assert!(matches!(spa.vdevs[2].kind, VdevKind::Mirror));
        assert_eq!(
            spa.vdevs[2].children,
            vec![
                NonZeroU64::try_from(4).unwrap(),
                NonZeroU64::try_from(5).unwrap(),
            ],
            "the mirror's legs renumbered"
        );
        assert_eq!(
            spa.vdevs[2].top,
            Some(NonZeroU64::try_from(3).unwrap()),
            "the mirror is its own top (renumbered)"
        );
        assert_eq!(
            spa.vdevs[3].parent,
            Some(NonZeroU64::try_from(3).unwrap()),
            "the leg's parent renumbered"
        );
        assert_eq!(spa.vdevs[3].path.as_deref(), Some("topb0"));
        assert_eq!(spa.vdevs[4].path.as_deref(), Some("topb1"));

        // The removed top's labels are cleared; the data is untouched.
        assert!(
            vdev_label_read_best_config(deva.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the removed top's labels are cleared"
        );
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: two tops, the mirror intact ────────────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        let imported = Spa::import(vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("topb0".to_string(), devb0, PSIZE),
            ("topb1".to_string(), devb1, PSIZE),
        ])
        .unwrap();
        assert_eq!(
            imported.vdevs[0].children.len(),
            2,
            "two tops after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_remove_refuses_the_data_top_and_unknown_paths() {
        // A single-top pool: there is no removable top at all.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_remove("tank0", &FixedTime(T1)),
            Err(Error::NotSupported)
        );
        assert_eq!(
            spa.vdev_remove("nope", &FixedTime(T1)),
            Err(Error::NotSupported)
        );

        // Two tops: the first (data-holding) top is not removable either,
        // and an unknown path is a target miss (C EINVAL).
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        spa.vdev_add(
            vec![("added0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_remove("tank0", &FixedTime(T1)),
            Err(Error::NotSupported)
        );
        assert_eq!(
            spa.vdev_remove("nope", &FixedTime(T1)),
            Err(Error::InvalidArgument)
        );

        // The added top itself is removable.
        assert!(spa.vdev_remove("added0", &FixedTime(T1)).is_ok());
        assert_eq!(spa.vdevs[0].children.len(), 1, "back to one top");
    }

    // -- K7-5: vdev replace (the verified attach + detach) ------------------

    #[test]
    fn vdev_replace_single_disk_swaps_the_top() {
        // A single-disk pool with data.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        let used_before = spa.used_space();

        // Replace the single disk with dev1: attach (single → mirror,
        // resilver) + detach the old leg (mirror → single), netting a
        // single-disk swap on the new device.
        spa.vdev_replace(
            "tank0",
            ("replace0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap();

        assert_eq!(spa.vdevs.len(), 2, "root + single top after replace");
        assert_eq!(spa.vdevs[0].children.len(), 1, "one top after replace");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Disk),
            "the top is a disk again"
        );
        assert_eq!(
            spa.vdevs[1].path.as_deref(),
            Some("replace0"),
            "the new disk is the top"
        );
        assert_eq!(
            spa.vdevs[1].top,
            Some(NonZeroU64::try_from(2).unwrap()),
            "the new disk is its own top"
        );

        // The old disk's labels are cleared (freed); the new disk carries the
        // pool identity.
        assert!(
            vdev_label_read_best_config(dev0.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the old disk's labels are cleared"
        );
        assert!(
            vdev_label_read_best_config(dev1.as_ref(), PSIZE)
                .unwrap()
                .is_some(),
            "the new disk carries the pool identity"
        );

        // Data + address space unchanged (the new leg was resilvered from
        // the old one).
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: a single disk, the new one, data intact ──
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        // The freed old disk may still be passed (a lagging registry): the
        // config names only the new disk, so the import must ignore it.
        let imported = Spa::import(vec![
            ("replace0".to_string(), dev1, PSIZE),
            ("tank0".to_string(), dev0, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
        assert_eq!(
            imported.vdevs[1].path.as_deref(),
            Some("replace0"),
            "the new disk survives re-import"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_replace_mirror_leg_keeps_the_top() {
        // A two-leg mirror pool with data.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![
                ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        let used_before = spa.used_space();

        assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs");
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Mirror));

        // Replace leg0 with dev2: add dev2 to the mirror, resilver it from
        // leg0, free leg0, drop it — the mirror keeps two legs.
        spa.vdev_replace(
            "leg0",
            ("newleg".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap();

        assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs after replace");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Mirror),
            "still a mirror"
        );
        assert_eq!(spa.vdevs[1].children.len(), 2, "two legs after replace");

        // The new leg is present, the old leg is gone, the other leg survives.
        let paths: Vec<_> = spa.vdevs[1]
            .children
            .iter()
            .map(|id| spa.vdevs[id.get() as usize - 1].path.clone().unwrap())
            .collect();
        assert!(
            paths.iter().any(|p| p == "newleg"),
            "the new leg is present: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p == "leg0"),
            "the old leg is gone: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p == "leg1"),
            "the other leg survives: {paths:?}"
        );

        // The old leg's labels are cleared (freed); the new leg carries the
        // pool identity; data + space unchanged.
        assert!(
            vdev_label_read_best_config(dev0.as_ref(), PSIZE)
                .unwrap()
                .is_none(),
            "the old leg's labels are cleared"
        );
        assert!(
            vdev_label_read_best_config(dev2.as_ref(), PSIZE)
                .unwrap()
                .is_some(),
            "the new leg carries the pool identity"
        );
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Export → re-import: a two-leg mirror, the new leg in place of
        //    the old, data intact. ────────────────────────────────
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        let imported = Spa::import(vec![
            ("leg1".to_string(), dev1, PSIZE),
            ("newleg".to_string(), dev2, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.vdevs.len(), 4, "mirror + two legs after re-import");
        assert!(matches!(imported.vdevs[1].kind, VdevKind::Mirror));
        assert_eq!(
            imported.vdevs[1].children.len(),
            2,
            "two legs after re-import"
        );
        assert_eq!(
            imported.used_space(),
            used_before,
            "data intact after re-import"
        );
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_replace_refuses_unknown_and_in_use() {
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // An unknown old path is a target miss (C EINVAL).
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        assert_eq!(
            spa.vdev_replace(
                "nope",
                ("x".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                &FixedTime(T1),
            ),
            Err(Error::InvalidArgument),
            "an unknown old path is a target miss (C EINVAL)"
        );

        // Reusing the pool's own device as the "new" one is refused (C EBUSY
        // duplicate).
        assert_eq!(
            spa.vdev_replace(
                "tank0",
                ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                &FixedTime(T1),
            ),
            Err(Error::AlreadyExists),
            "the new device is already in the pool (C EBUSY)"
        );

        // A new device that already carries a pool label is refused (C EBUSY
        // in-use).
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        Spa::create(
            "other",
            vec![("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_replace(
                "tank0",
                ("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
                &FixedTime(T1),
            ),
            Err(Error::AlreadyExists),
            "the new device already carries a pool label (C EBUSY)"
        );
    }

    #[test]
    fn vdev_split_makes_two_independent_pools() {
        // A two-leg mirror pool with data.
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![
                ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();
        let used_before = spa.used_space();

        // Split the mirror into two pools: "tank" keeps leg0; "tank2" gets
        // leg1 (a fresh guid derived from its name, as `create` does).
        let leg = spa.vdev_split("tank2", &FixedTime(T1)).unwrap();
        assert_eq!(
            leg.as_str(),
            "leg1",
            "the second leg (config order) goes to the new pool"
        );

        // The original pool is now a single disk (leg0), identity kept.
        assert_eq!(spa.vdevs.len(), 2, "root + single top after split");
        assert!(
            matches!(spa.vdevs[1].kind, VdevKind::Disk),
            "the top is a disk again"
        );
        assert_eq!(
            spa.vdevs[1].path.as_deref(),
            Some("leg0"),
            "leg0 is the survivor"
        );
        assert_eq!(spa.name, "tank");
        assert_eq!(
            spa.guid,
            guid_from_seed("tank", 0),
            "the original guid is unchanged"
        );

        // The split leg's labels now carry the NEW pool's identity: the new
        // name, the new guid, and a single-disk tree.
        let new_config = vdev_label_read_best_config(dev1.as_ref(), PSIZE)
            .unwrap()
            .expect("leg1 carries a config");
        assert_eq!(new_config.get_string("name"), Some("tank2"));
        assert_eq!(
            new_config.get_u64("pool_guid"),
            Some(guid_from_seed("tank2", 0))
        );

        // The pool's data is unchanged (the leg was a full replica).
        assert_eq!(spa.used_space(), used_before, "used space unchanged");
        assert!(
            spa.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives"
        );

        // ── Re-import: both pools independently, data intact ─────────
        spa.export(false, &FixedTime(T0)).unwrap();
        let imported = Spa::import(vec![("leg0".to_string(), dev0, PSIZE)]).unwrap();
        assert_eq!(imported.name, "tank");
        assert_eq!(imported.guid, guid_from_seed("tank", 0));
        assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
        assert_eq!(
            imported.vdevs[1].path.as_deref(),
            Some("leg0"),
            "leg0 survives"
        );
        assert_eq!(imported.used_space(), used_before, "data intact");
        assert!(
            imported.dsl().dataset_by_name("tank/data").is_some(),
            "the dataset survives re-import"
        );

        let imported2 = Spa::import(vec![("leg1".to_string(), dev1, PSIZE)]).unwrap();
        assert_eq!(imported2.name, "tank2");
        assert_eq!(
            imported2.guid,
            guid_from_seed("tank2", 0),
            "the new pool has its own guid"
        );
        assert_eq!(imported2.vdevs.len(), 2, "single top after re-import");
        assert_eq!(
            imported2.vdevs[1].path.as_deref(),
            Some("leg1"),
            "leg1 survives as the new pool's disk"
        );
        assert_eq!(imported2.used_space(), used_before, "data intact");
        // The new pool addresses its datasets under its own name: the
        // on-disk child map stores segments, and open rebuilds the full
        // name as `{pool_name}/{segments}` (the original pool's "tank/data"
        // re-surfaces here as "tank2/data").
        assert!(
            imported2.dsl().dataset_by_name("tank2/data").is_some(),
            "the dataset survives re-import"
        );
    }

    #[test]
    fn vdev_split_refuses_non_two_leg() {
        // A single-disk pool has no mirror to split (C ENOTSUP).
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            spa.vdev_split("tank2", &FixedTime(T1)),
            Err(Error::NotSupported),
            "a single-disk top has no splitable mirror (C ENOTSUP)"
        );

        // Splitting into the pool's own name is refused (C EEXIST). Fresh
        // devices: `dev0` still carries the first pool's labels, and
        // `create` refuses in-use devices (C EBUSY).
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let mut mirror = Spa::create(
            "tank",
            vec![
                ("leg0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                ("leg1".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        assert_eq!(
            mirror.vdev_split("tank", &FixedTime(T1)),
            Err(Error::InvalidArgument),
            "the new pool name must be a fresh name"
        );
    }

    #[test]
    fn vdev_attach_refuses_a_non_leaf_target() {
        // A two-leg MIRROR pool: attaching to it is refused (C
        // `spa_vdev_attach`'s `!vdev_op_leaf → ENOTSUP` — the target must be a
        // single leaf, not an existing mirror).
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![
                ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                ("tank1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        let err = spa
            .vdev_attach(
                ("attach1".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
                &FixedTime(T1),
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::NotSupported),
            "a mirror top is not a single leaf (C ENOTSUP)"
        );
    }

    #[test]
    fn vdev_attach_refuses_in_use_and_duplicate() {
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "tank",
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // A device already in the pool is refused (C `vdev_add` EBUSY
        // duplicate).
        let err = spa
            .vdev_attach(
                ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                &FixedTime(T1),
            )
            .unwrap_err();
        assert!(matches!(err, Error::AlreadyExists));

        // A device that already carries a pool label is refused (C
        // `vdev_inuse`).
        let dev2 = dev_arc(MemDevice::new(PSIZE));
        let _other = Spa::create(
            "other",
            vec![("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        let err = spa
            .vdev_attach(
                ("labeled".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
                &FixedTime(T1),
            )
            .unwrap_err();
        assert!(matches!(err, Error::AlreadyExists));
    }

    // -- K7-6: scan hook into Spa::sync ------------------------------------

    #[test]
    fn sync_with_active_scan_advances_and_finishes() {
        // A single-disk pool with data (a dataset + a sync).
        let mem = Arc::new(MemDevice::new(PSIZE));
        let dev = Arc::from_concrete(Arc::clone(&mem));
        let mut spa = Spa::create(
            "tank",
            vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        // Start a scrub (K7-6: the scan lives on Spa, driven by sync()).
        let unix = T1 / NANOS_PER_SEC;
        spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();

        // The scan is active (scanning, not yet done).
        let stat = spa.scan_status().unwrap();
        assert_eq!(stat.zs_state, 3, "scrub in progress → zs_state == 3");
        assert_eq!(stat.zs_pct, 0, "no blocks visited yet → 0%");

        // sync() drives the scan: it processes all blocks and finishes.
        spa.sync(&FixedTime(T1)).unwrap();

        let stat = spa.scan_status().unwrap();
        assert_eq!(stat.zs_state, 0, "scan finished → zs_state == 0");
        assert_eq!(stat.zs_pct, 100, "all blocks visited → 100%");
        assert_eq!(
            stat.zs_bytes_to_scan, stat.zs_bytes_examined,
            "examined == to_scan"
        );

        // The pool is still functional: the dataset is intact.
        assert!(!spa.datasets().is_empty());
    }

    #[test]
    fn sync_without_scan_is_noop() {
        // A single-disk pool with data.
        let mem = Arc::new(MemDevice::new(PSIZE));
        let dev = Arc::from_concrete(Arc::clone(&mem));
        let mut spa = Spa::create(
            "tank",
            vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();

        // No scan started: sync() must behave exactly as before.
        spa.sync(&FixedTime(T1)).unwrap();

        // scan_status is None (no scan was started).
        assert!(spa.scan_status().is_none());

        // The pool is still functional.
        assert!(!spa.datasets().is_empty());
    }

    #[test]
    fn cancel_scan_mid_sweep_leaves_pool_intact() {
        // A single-disk pool with data.
        let mem = Arc::new(MemDevice::new(PSIZE));
        let dev = Arc::from_concrete(Arc::clone(&mem));
        let mut spa = Spa::create(
            "tank",
            vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        // Start a scrub, then cancel it before any sync() drives it.
        let unix = T1 / NANOS_PER_SEC;
        spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();
        spa.cancel_scan(unix).unwrap();

        let stat = spa.scan_status().unwrap();
        assert_eq!(stat.zs_state, 0, "canceled → zs_state == 0 (terminal)");
        assert_eq!(stat.zs_pct, 0, "no blocks visited → 0%");

        // The pool is still importable and the data is intact.
        assert!(!spa.datasets().is_empty());
        assert_eq!(spa.state, SpaState::Open);
    }

    #[test]
    fn scrub_pause_resume_and_error_cases() {
        // A single-disk pool with data.
        let mem = Arc::new(MemDevice::new(PSIZE));
        let dev = Arc::from_concrete(Arc::clone(&mem));
        let mut spa = Spa::create(
            "tank",
            vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.create_dataset("data", &FixedTime(T1)).unwrap();
        spa.sync(&FixedTime(T1)).unwrap();

        let unix = T1 / NANOS_PER_SEC;

        // Pause before any scrub is running is refused (C ENOENT → NotFound).
        assert_eq!(spa.scrub_pause(unix), Err(Error::NotFound));

        // Start a scrub, then pause it (C `zpool scrub -p`).
        spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();
        spa.scrub_pause(unix + 100).unwrap();
        // The pause is surfaced via pss_pass_scrub_pause != 0 (C
        // libzfs_pool.c) while the scan is still scanning (not terminal).
        let stat = spa.scan_status().unwrap();
        assert_eq!(stat.zs_state, 3, "scrub still in progress while paused");
        assert_eq!(
            spa.pool_scan_stat().unwrap()[11],
            unix + 100,
            "pause time set"
        );

        // Re-pausing is refused (C EBUSY → TemporarilyUnavailable).
        assert_eq!(
            spa.scrub_pause(unix + 200),
            Err(Error::TemporarilyUnavailable)
        );

        // Resume (C `zpool scrub`): clears the pause time and folds the
        // 300s pause into the spent time.
        spa.scrub_resume(unix + 400);
        assert_eq!(spa.pool_scan_stat().unwrap()[11], 0, "pause time cleared");
        assert_eq!(
            spa.pool_scan_stat().unwrap()[12],
            300,
            "300s folded into spent time"
        );

        // The pool is intact and open after pause/resume.
        assert_eq!(spa.state, SpaState::Open);
        assert!(!spa.datasets().is_empty());
    }

    // -- O2 L4 pins: the import decision surface -----------------------

    /// C `vdev_uberblock_load` (vdev_label.c:1597) compares every valid
    /// uberblock across all labels **and all legs** (max txg wins, C
    /// `vdev_uberblock_compare`) and the import opens the winner's state.
    /// Pins the cross-leg selection: a mirror's legs diverged (leg1 stale
    /// at txg 1, leg0 current at txg 2) — the import must land on the
    /// current leg's uberblock, not the stale one, even when the stale
    /// leg's device leads the import.
    #[test]
    fn import_selects_the_best_uberblock_across_leaves() {
        let dev0 = dev_arc(MemDevice::new(PSIZE));
        let dev1 = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "dualedge",
            vec![
                ("dualedge0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
                ("dualedge1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ],
            &FixedTime(T0),
        )
        .unwrap();
        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();
        let cur = spa.uberblock.clone().unwrap();
        assert_eq!(cur.ub_txg, 2, "create @ txg 1 + one more sync @ txg 2");
        drop(spa);

        // Diverge leg1: wipe its uberblock ring, then stamp a single stale
        // uberblock (txg 1; the same guid sum and root block pointer, so
        // the only difference is the selection-relevant txg).
        let zeros = vec![0u8; crate::vdev::label::VDEV_UBERBLOCK_RING as usize];
        for l in 0..crate::vdev::VDEV_LABELS {
            let off = crate::vdev::label::vdev_label_offset(PSIZE, l)
                + crate::vdev::label::VDEV_UBERBLOCK_OFFSET;
            dev1.write(off, &zeros).unwrap();
        }
        let mut stale = cur.clone();
        stale.ub_txg = 1;
        crate::vdev::label::vdev_uberblock_sync(dev1.as_ref(), PSIZE, 9, &stale).unwrap();

        // The stale leg leads the import; the best uberblock across the
        // legs (leg0's txg 2) must still win.
        let leaves = vec![
            ("dualedge1".to_string(), dev1, PSIZE),
            ("dualedge0".to_string(), dev0, PSIZE),
        ];
        let imported = Spa::import_opts(leaves, None, None, true).unwrap();
        assert_eq!(
            imported.uberblock.as_ref().unwrap().ub_txg,
            2,
            "the best uberblock across the legs must win"
        );
    }

    /// C `spa_ld_check_features` (spa.c:5179): a feature present in the
    /// pool's `features_for_read` ZAP but unknown to the importing
    /// software fails the import (ENOTSUP, "pool uses unsupported
    /// features", spa.c:5253-5258); a missing *write* feature degrades it
    /// to a read-only import (spa.c:5212-5217, `ZPOOL_CONFIG_CAN_RDONLY`
    /// at spa.c:5229). OX pins the **lenient deviation**: the import path
    /// never gates on the feature tables (OX's create stamps C's exact
    /// 47-feature set — `POOL_FEATURES`, and OX never writes a feature it
    /// does not understand), so a pool carrying an unknown feature name
    /// still imports and is usable RW.
    #[test]
    fn import_ignores_unknown_feature_tables() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "featgate",
            vec![("featgate0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();

        // Patch the `features_for_read` ZAP (MOS object 24 in the new
        // layout — `create_with_config`: `feat_read = mos.next_object();
        // // 24`) with an unknown feature at a non-zero refcount — the
        // shape C's `spa_features_check` walks (zfeature.c:175).
        //
        // The executor must carry the pool's label-region skip (`Spa::create`
        // writes through a `PoolExecutor` that translates pool offset `o` →
        // device offset `o + VDEV_LABEL_START_SIZE`): a raw `MockExecutor`
        // would address the label bytes as pool data.
        {
            let arc = crate::ArcCache::new(1 << 20);
            let exec = crate::dsl::pool::DslExecutor::new(PoolExecutor::new(
                vec![dev.clone()],
                VDEV_LABEL_START_SIZE,
            ));
            let io = crate::zap::core::ZapIo::new(Txg::from_u64(1), &arc, &exec);
            let mut zap = crate::zap::core::Zap::open(
                spa.dsl().sb().clone(),
                crate::dsl::pool::MOS_OBJSET_ID,
                24,
                &io,
            )
            .unwrap();
            zap.update(b"com.parity:unknown_probe", 1, &io).unwrap();
            spa.dsl_mut().adopt_superblock(zap.close());
        }

        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);

        // C would refuse this pool (ENOTSUP) or import it read-only; OX
        // imports it RW — the pinned lenient deviation.
        let mut imported = Spa::import_opts(
            vec![("featgate0".to_string(), dev.clone(), PSIZE)],
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(imported.name, "featgate");
        imported.create_dataset("data", &FixedTime(T1)).unwrap();
        imported.sync(&FixedTime(T1)).unwrap();
    }

    /// C `vdev_validate` (vdev.c:4120-4123): a label config whose
    /// `version` is unsupported (`!SPA_VERSION_IS_SUPPORTED`) CANT_OPENs
    /// the vdev (`VDEV_AUX_CORRUPT_DATA`); an absent `version` defaults to
    /// `SPA_VERSION_INITIAL` (spa.c:4551-4556). OX pins the **lenient
    /// deviation**: the import path never consults the label's `version`
    /// (it only writes `SPA_VERSION` = 5000, `vdev/label.rs:110`), so a
    /// pool stamped with a higher version still imports and is usable.
    #[test]
    fn import_ignores_a_higher_label_version() {
        let dev = dev_arc(MemDevice::new(PSIZE));
        let mut spa = Spa::create(
            "vergate",
            vec![("vergate0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T0),
        )
        .unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);

        // Raise every label's config `version` above OX's `SPA_VERSION`.
        let mut config = vdev_label_read_best_config(dev.as_ref(), PSIZE)
            .unwrap()
            .unwrap();
        config.set_u64("version", 5001);
        for l in 0..crate::vdev::VDEV_LABELS {
            crate::vdev::label::vdev_label_write_config(dev.as_ref(), PSIZE, l, &config).unwrap();
        }

        // OX imports the higher-version pool anyway (lenient deviation),
        // and it is usable RW.
        let mut imported = Spa::import_opts(
            vec![("vergate0".to_string(), dev.clone(), PSIZE)],
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(imported.name, "vergate");
        imported.create_dataset("data", &FixedTime(T1)).unwrap();
        imported.sync(&FixedTime(T1)).unwrap();
    }
}
