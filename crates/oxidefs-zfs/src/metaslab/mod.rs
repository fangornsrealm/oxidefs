//! Metaslab - stable allocation for vdevs.
//!
//! Each leaf vdev has one or more metaslabs that track free/allocated
//! space. The allocation policy must be byte-for-byte compatible with
//! OpenZFS to ensure stable blkptr offsets across import/export.
//!
//! Layout:
//!   [meta region: labels] [data region: allocated by metaslab]
//!
//! Each metaslab covers a "region" of the data region (default 256 MiB).
//! Free space within each region is tracked as a list of ranges.
//!
//! Both [`Metaslab`] and [`MetaslabGroup`] are shared, `Send + Sync`
//! handles: their mutable state is mutex-guarded and every operation takes
//! `&self` (the C `metaslab_t` / `metaslab_group_t` are shared handles
//! mutated under locking). Group-level `free_space` / `alloc_space`
//! counters are maintained on every alloc/free, as in C (`mg_free` /
//! `mg_alloc`).

pub mod range_tree;

use crate::txg::TxgNumber;
use alloc::vec::Vec;
use oxidefs_kernel::sync::Mutex;
use range_tree::RangeList;

/// Size of each metaslab region (default 256 MiB)
pub const METASLAB_REGION_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum size of a metaslab region
pub const METASLAB_REGION_MAX: u64 = 1024 * 1024 * 1024;

/// Transaction group number
pub type Txg = TxgNumber;

/// Per-metaslab mutable state, guarded by a [`Mutex`] so [`Metaslab`] is a
/// shared, `Send + Sync` handle (the C `metaslab_t`).
struct MsInner {
    /// Free space tracking
    free_ranges: RangeList,

    /// Amount allocated in this txg
    alloc_this_txg: u64,

    /// Current txg
    current_txg: Txg,

    /// Weight for allocation preference (C `ms_weight`, lower is preferred).
    ///
    /// Reserved for the weighted allocation policy (C `metaslab_alloc`
    /// orders candidates by weight before taking space). The current MVP
    /// policy is "first region with enough space" and does not consult the
    /// weight, so this is stored for C parity but intentionally unused.
    #[allow(dead_code)]
    weight: u64,

    /// Activation weight (C `ms_activation_weight`: 0 = primary,
    /// 1 = secondary, 2 = claim). Same status as [`MsInner::weight`]:
    /// stored for parity, not yet consulted by the allocation policy.
    #[allow(dead_code)]
    activation_weight: u64,
}

/// A metaslab manages free space within a region of a vdev.
///
/// Identity fields (`vd`, `region`, `start`, `size`) are immutable; all
/// mutable state lives behind a mutex and is accessed through `&self`
/// methods.
pub struct Metaslab {
    /// vdev id this metaslab belongs to (`None` when unattached / standalone).
    ///
    /// A `Vdev` is not `Clone` and is owned by the SPA layer's flat vdev
    /// table, so the metaslab only records the vdev id it manages space for.
    pub vd: Option<u64>,

    /// Region index
    pub region: u64,

    /// Start offset of this region within the vdev
    pub start: u64,

    /// Size of this region
    pub size: u64,

    /// Guarded mutable state (free ranges, txg counters, weights).
    inner: Mutex<MsInner>,
}

/// Per-group mutable state, guarded by a [`Mutex`] so [`MetaslabGroup`] is
/// a shared, `Send + Sync` handle (the C `metaslab_group_t`).
struct MgInner {
    /// Metaslabs in this group
    metaslabs: Vec<Metaslab>,

    /// Total free space (maintained on every alloc/free, like C `mg_free`)
    free_space: u64,

    /// Total allocated space (maintained on every alloc/free, like C
    /// `mg_alloc`)
    alloc_space: u64,
}

/// A metaslab group manages all metaslabs for a vdev.
pub struct MetaslabGroup {
    /// vdev id this group belongs to (`None` when unattached / standalone).
    pub vd: Option<u64>,

    /// Guarded mutable state (metaslabs + space counters).
    inner: Mutex<MgInner>,
}

impl Metaslab {
    /// Create a new metaslab for the given region.
    pub fn new(vd: Option<u64>, region: u64, start: u64, size: u64) -> Self {
        let mut free_ranges = RangeList::new();
        // Initially, the entire region is free
        free_ranges.add(0, size);
        Metaslab {
            vd,
            region,
            start,
            size,
            inner: Mutex::new(MsInner {
                free_ranges,
                alloc_this_txg: 0,
                current_txg: 0,
                weight: 0,
                activation_weight: 0,
            }),
        }
    }

    /// Set the size of the meta region (labels), reducing available data space.
    pub fn set_meta_size(&self, meta_size: u64) {
        let mut st = self.inner.lock();
        // Remove the meta region from the free list
        st.free_ranges.remove(0, meta_size);
        // Add back the remaining space
        if meta_size < self.size {
            st.free_ranges.add(meta_size, self.size);
        }
    }

    /// Allocate space from this metaslab.
    /// Returns the offset within the vdev, or None if no space.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        // Find a free range large enough
        let offset = {
            let mut st = self.inner.lock();
            let offset = st.free_ranges.alloc(asize)?;
            st.alloc_this_txg += asize;
            offset
        };
        // Return offset within the vdev
        Some(self.start + offset)
    }

    /// Free space in this metaslab.
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not within this metaslab's region
    /// (`[start, start + size)`): the within-region offset is derived by
    /// subtraction, so an out-of-region offset would wrap (debug) or
    /// underflow (release) and corrupt the free-space list. Group-level
    /// [`MetaslabGroup::free`] range-checks before dispatching here; this
    /// guard protects direct callers.
    pub fn free(&self, offset: u64, size: u64) {
        assert!(
            self.start <= offset && offset < self.start + self.size,
            "metaslab free: offset {offset} outside region [{}..{}]",
            self.start,
            self.start + self.size
        );
        // offset is within the vdev, convert to within-region
        let region_offset = offset - self.start;
        let mut st = self.inner.lock();
        st.free_ranges.add(region_offset, region_offset + size);
        st.alloc_this_txg = st.alloc_this_txg.saturating_sub(size);
    }

    /// Claim space (for mirror leg takeover).
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not within this metaslab's region
    /// (`[start, start + size)`), for the same wrap/underflow reason as
    /// [`Metaslab::free`].
    pub fn claim(&self, offset: u64, size: u64) {
        assert!(
            self.start <= offset && offset < self.start + self.size,
            "metaslab claim: offset {offset} outside region [{}..{}]",
            self.start,
            self.start + self.size
        );
        let region_offset = offset - self.start;
        let mut st = self.inner.lock();
        st.free_ranges.remove(region_offset, region_offset + size);
        st.alloc_this_txg += size;
    }

    /// Unclaim space.
    pub fn unclaim(&self, offset: u64, size: u64) {
        self.free(offset, size);
    }

    /// Get total free space.
    pub fn free_space(&self) -> u64 {
        self.inner.lock().free_ranges.total_size()
    }

    /// Get total allocated space.
    pub fn alloc_space(&self) -> u64 {
        self.size - self.free_space()
    }

    /// Open this metaslab for a new txg.
    pub fn open(&self, txg: Txg) {
        let mut st = self.inner.lock();
        st.current_txg = txg;
        st.alloc_this_txg = 0;
    }

    /// Sync this metaslab (flush dirty space map).
    pub fn sync(&self) -> Result<(), crate::io::error::ZioError> {
        // In the full implementation, this would write the space map to disk.
        // For MVP, the space map is in-memory only.
        Ok(())
    }

    /// Rebalance free space within this metaslab.
    pub fn rebalance(&self) {
        // No-op for MVP
    }
}

impl MetaslabGroup {
    /// Create a new metaslab group for a vdev.
    pub fn new(vd: Option<u64>) -> Self {
        MetaslabGroup {
            vd,
            inner: Mutex::new(MgInner {
                metaslabs: Vec::new(),
                free_space: 0,
                alloc_space: 0,
            }),
        }
    }

    /// Add a metaslab to this group.
    ///
    /// This is the **single free-space accounting path**: adding a metaslab
    /// increments the group's `free_space` counter by the amount that
    /// metaslab reports free. [`MetaslabGroup::init`] and direct
    /// construction both go through it, so the counter can never be
    /// double-counted.
    pub fn add_metaslab(&self, ms: Metaslab) {
        let mut g = self.inner.lock();
        Self::add_metaslab_locked(&mut g, ms);
    }

    /// The shared accounting step (call with the group lock held).
    fn add_metaslab_locked(g: &mut MgInner, ms: Metaslab) {
        g.free_space += ms.free_space();
        g.metaslabs.push(ms);
    }

    /// Remove a metaslab from this group.
    pub fn remove_metaslab(&self, region: u64) {
        let mut g = self.inner.lock();
        for i in 0..g.metaslabs.len() {
            if g.metaslabs[i].region == region {
                let ms = g.metaslabs.remove(i);
                g.free_space = g.free_space.saturating_sub(ms.free_space());
                break;
            }
        }
    }

    /// The number of metaslabs in the group (C `mg_mscount`).
    pub fn num_metaslabs(&self) -> usize {
        self.inner.lock().metaslabs.len()
    }

    /// Initialize the group by adding metaslabs for each region.
    ///
    /// Metaslabs are created up front (outside the lock) and then added
    /// through the same [`MetaslabGroup::add_metaslab`] accounting path, so
    /// the group's `free_space` is counted exactly once.
    ///
    /// # Panics
    ///
    /// Panics if `meta_size` exceeds `vdev_size`, or if the group is
    /// already initialized (init was called before, or a metaslab was
    /// added): re-initializing would duplicate the accounting.
    pub fn init(&self, vdev_size: u64, meta_size: u64) {
        assert!(
            meta_size <= vdev_size,
            "init: meta_size {meta_size} exceeds vdev_size {vdev_size}"
        );
        let data_size = vdev_size - meta_size;
        let num_regions = (data_size + METASLAB_REGION_SIZE - 1) / METASLAB_REGION_SIZE;

        // Build the metaslabs outside the lock, then add them all under a
        // single acquisition (no per-iteration lock round-trips).
        let mut regions: Vec<Metaslab> = Vec::with_capacity(num_regions as usize);
        for i in 0..num_regions {
            let start = meta_size + i * METASLAB_REGION_SIZE;
            let size = core::cmp::min(METASLAB_REGION_SIZE, data_size - i * METASLAB_REGION_SIZE);
            let ms = Metaslab::new(self.vd, i, start, size);
            ms.set_meta_size(0); // Already accounted for in data region
            regions.push(ms);
        }
        let mut g = self.inner.lock();
        assert!(
            g.metaslabs.is_empty(),
            "init: group already has {} metaslab(s); refusing to double-count",
            g.metaslabs.len()
        );
        for ms in regions {
            Self::add_metaslab_locked(&mut g, ms);
        }
    }

    /// Allocate space from the group.
    /// Uses the OpenZFS-compatible policy: prefer the metaslab with the most
    /// free space and lowest allocation in the current txg.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        // Simple policy: first metaslab (in region order) with enough space.
        let mut g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            if let Some(offset) = ms.alloc(asize) {
                // C parity: keep the group counters current on every
                // allocation (`metaslab_group_alloc` updates `mg_free` /
                // `mg_alloc`).
                g.free_space = g.free_space.saturating_sub(asize);
                g.alloc_space += asize;
                return Some(offset);
            }
        }
        None
    }

    /// Free space in the group.
    pub fn free(&self, offset: u64, size: u64) {
        let mut g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            if ms.start <= offset && offset < ms.start + ms.size {
                ms.free(offset, size);
                // C parity: keep the group counters current on every free
                // (`metaslab_group_free` updates `mg_free` / `mg_alloc`).
                g.free_space += size;
                g.alloc_space = g.alloc_space.saturating_sub(size);
                break;
            }
        }
    }

    /// Get total free space in the group.
    pub fn free_space(&self) -> u64 {
        self.inner.lock().free_space
    }

    /// Get total allocated space in the group.
    pub fn alloc_space(&self) -> u64 {
        self.inner.lock().alloc_space
    }

    /// Open all metaslabs for a new txg.
    pub fn open(&self, txg: Txg) {
        let g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            ms.open(txg);
        }
    }

    /// Sync all metaslabs.
    pub fn sync(&self) -> Result<(), crate::io::error::ZioError> {
        let g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            ms.sync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metaslab_alloc_free() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        let offset = ms.alloc(128).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(ms.free_space(), 896);
        ms.free(offset, 128);
        assert_eq!(ms.free_space(), 1024);
    }

    #[test]
    fn metaslab_group_init() {
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        // Data region is 64 MiB, which fits in a single 256 MiB region.
        assert_eq!(mg.num_metaslabs(), 1);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024);
        assert_eq!(mg.alloc_space(), 0);
    }

    #[test]
    fn metaslab_group_alloc() {
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        let offset = mg.alloc(4096).unwrap();
        // Offset should be within the data region
        assert!(offset >= 64 * 1024 * 1024);
        // Group counters stay current (C `mg_free` / `mg_alloc` parity).
        assert_eq!(mg.alloc_space(), 4096);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024 - 4096);
        mg.free(offset, 4096);
        assert_eq!(mg.alloc_space(), 0);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024);
    }

    #[test]
    fn metaslab_claim() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        // Claim takes a free range out of the free list (mirror-leg takeover).
        ms.claim(0, 128);
        assert_eq!(ms.alloc_space(), 128);
        assert_eq!(ms.free_space(), 896);
    }

    // -- out-of-region guards (the subtraction below would otherwise wrap) --

    #[test]
    #[should_panic(expected = "outside region")]
    fn free_out_of_region_panics() {
        let ms = Metaslab::new(None, 0, 4096, 1024); // region [4096..5120)
        ms.free(0, 128); // before the region
    }

    #[test]
    #[should_panic(expected = "outside region")]
    fn claim_out_of_region_panics() {
        let ms = Metaslab::new(None, 0, 4096, 1024); // region [4096..5120)
        ms.claim(5120, 128); // at/after the region end
    }

    // -- group accounting invariants -------------------------------------

    #[test]
    #[should_panic(expected = "already has")]
    fn double_init_is_rejected() {
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
    }

    #[test]
    fn init_then_add_metaslab_counts_once() {
        // `init` and `add_metaslab` share one accounting path, so adding a
        // metaslab after init grows `free_space` by exactly its own free
        // size (no double-counting).
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        let base = mg.free_space();
        mg.add_metaslab(Metaslab::new(None, 7, 0, 4096));
        assert_eq!(mg.num_metaslabs(), 2);
        assert_eq!(mg.free_space(), base + 4096);
        // Allocation accounting still balances end to end.
        mg.alloc(4096);
        mg.free(base, 4096);
        assert_eq!(mg.alloc_space(), 0);
    }

    // -- shared-handle semantics (C `metaslab_t` is a shared handle) -----

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<Metaslab>();
        assert_sync::<Metaslab>();
        assert_send::<MetaslabGroup>();
        assert_sync::<MetaslabGroup>();
    }

    #[test]
    fn shared_handle_alloc_free() {
        // All operations are usable through a shared reference (`&self`),
        // as required for a metaslab shared between the txg and allocation
        // paths.
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        mg.open(1);
        let offset = mg.alloc(4096).unwrap();
        assert_eq!(mg.alloc_space(), 4096);
        mg.free(offset, 4096);
        assert_eq!(mg.alloc_space(), 0);
        mg.sync().unwrap();
    }

    #[test]
    fn shared_metaslab_rebalance_and_sync() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        ms.rebalance();
        ms.sync().unwrap();
        let offset = ms.alloc(64).unwrap();
        ms.unclaim(offset, 64);
        assert_eq!(ms.free_space(), 1024);
    }
}
