//! Metaslab - stable allocation for vdevs, backed by the space-map model.
//!
//! Each leaf vdev has one or more metaslabs that track free/allocated space.
//! The allocation policy must be byte-for-byte compatible with OpenZFS so the
//! allocated/free space and blkptr offsets stay consistent across
//! import/export.
//!
//! This is K9 **Work Item B**: the metaslab layer built directly on the
//! [`crate::dmu::spacemap::SpaceMap`] codec (Work Item A). Each [`Metaslab`]
//! owns one `SpaceMap` — the per-metaslab ALLOC/FREE entry list — so
//! `alloc`/`free`/`claim` translate one-to-one into space-map ALLOC/FREE
//! entries, and the map is both the in-memory working set and the byte
//! source for the on-disk space-map object (`SpaceMap::encode` / `decode_phys`),
//! exactly as C uses a range tree loaded from / synced to the space map.
//!
//! Geometry (C `vdev.c` / `metaslab.c`):
//!   - `ms_size  = 1 << ms_shift`, `ms_start = id << ms_shift`
//!   - `ms_count = asize >> ms_shift`
//!   - the space-map unit is `2^ashift` (`sm_shift = vdev_ashift`), so a
//!     metaslab of `2^ms_shift` bytes holds `2^(ms_shift - ashift)` units.
//!
//! **Lazy space maps (fresh pool):** a metaslab that has never allocated is
//! all-free and has *no* space-map object (the `metaslab_array` entry is 0).
//! [`MetaslabGroup::encode_maps`] emits `None` for such a metaslab and a
//! `(SpaceMapPhys, body)` for every other one, reproducing C's lazy-open
//! contract. [`MetaslabGroup::decode_from_array`] reads entry 0 as all-free and
//! opens the rest through the codec.
//!
//! Layout:
//!   [meta region: labels] [data region: allocated by the metaslabs]
//!
//! Both [`Metaslab`] and [`MetaslabGroup`] are shared, `Send + Sync`
//! handles: their mutable state is mutex-guarded and every operation takes
//! `&self` (the C `metaslab_t` / `metaslab_group_t` are shared handles
//! mutated under locking). Group-level `free_space` / `alloc_space`
//! counters are maintained on every alloc/free, as in C (`mg_free` /
//! `mg_alloc`).

pub mod range_tree;

use crate::dmu::spacemap::{MapType, SpaceMap, SpaceMapEntry, SpaceMapPhys};
use crate::txg::TxgNumber;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};
use oxidefs_kernel::sync::Mutex;

/// Size of each metaslab region (default 256 MiB)
pub const METASLAB_REGION_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum size of a metaslab region
pub const METASLAB_REGION_MAX: u64 = 1024 * 1024 * 1024;

/// Transaction group number
pub type Txg = TxgNumber;

/// Per-metaslab mutable state, guarded by a [`Mutex`] so [`Metaslab`] is a
/// shared, `Send + Sync` handle (the C `metaslab_t`).
#[derive(Debug)]
struct MsInner {
    /// The per-metaslab space map: the coalesced ALLOC/FREE entry list over
    /// `[start, start + 2^shift · size)`. This is both the working set for
    /// alloc/free/claim and the source of the on-disk space-map object.
    map: SpaceMap,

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
/// Identity fields (`vd`, `region`, `start`, `size`, `shift`) are immutable;
/// all mutable state lives behind a mutex and is accessed through `&self`
/// methods. `start`/`size`/`shift` describe the region in **bytes** and the
/// allocation granularity (`2^shift` = `2^ashift`); the underlying
/// [`SpaceMap`] tracks the same region in `2^shift`-byte units.
#[derive(Debug)]
pub struct Metaslab {
    /// vdev id this metaslab belongs to (`None` when unattached / standalone).
    ///
    /// A `Vdev` is not `Clone` and is owned by the SPA layer's flat vdev
    /// table, so the metaslab only records the vdev id it manages space for.
    pub vd: Option<u64>,

    /// Region index (the C `ms_id` / `metaslab_array` entry position).
    pub region: u64,

    /// Start offset of this region within the vdev (bytes).
    pub start: u64,

    /// Size of this region (bytes; `= 2^ms_shift` in the C model).
    pub size: u64,

    /// Allocation granularity exponent: the space-map unit is `2^shift` bytes
    /// (`shift = vdev_ashift`). `0` gives byte granularity (the legacy/test
    /// model).
    pub shift: u64,

    /// Guarded mutable state (space map, txg counters, weights).
    inner: Mutex<MsInner>,
}

/// Per-group mutable state, guarded by a [`Mutex`] so [`MetaslabGroup`] is
/// a shared, `Send + Sync` handle (the C `metaslab_group_t`).
#[derive(Debug)]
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
#[derive(Debug)]
pub struct MetaslabGroup {
    /// vdev id this group belongs to (`None` when unattached / standalone).
    pub vd: Option<u64>,

    /// Guarded mutable state (metaslabs + space counters).
    inner: Mutex<MgInner>,
}

impl Metaslab {
    /// Create a new all-free, **byte-granularity** metaslab for the given
    /// region (allocation unit = 1 byte). This is the legacy/test form; the
    /// C model uses [`Metaslab::new_with_shift`] with `shift = vdev_ashift`.
    pub fn new(vd: Option<u64>, region: u64, start: u64, size: u64) -> Self {
        assert!(size > 0, "metaslab new: size must be > 0");
        Self::new_with_shift(vd, region, start, size, 0)
            .expect("a byte-granularity (shift = 0) all-free map is always valid")
    }

    /// Create a new all-free metaslab over `[start, start + size)` (bytes) with
    /// allocation granularity `2^shift` bytes (C: `shift = vdev_ashift`).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `size >> shift` is zero (a region smaller
    /// than one allocation unit).
    pub fn new_with_shift(
        vd: Option<u64>,
        region: u64,
        start: u64,
        size: u64,
        shift: u64,
    ) -> OxideResult<Self> {
        let size_units = if shift == 0 { size } else { size >> shift };
        let map = SpaceMap::new(start, size_units, shift)?;
        Ok(Self::from_map(vd, region, map))
    }

    /// Build a metaslab from an already-decoded [`SpaceMap`] (the map is the
    /// source of truth for `start` / size / shift). Used by
    /// [`MetaslabGroup::decode_from_array`] when opening an existing space
    /// map.
    pub fn from_map(vd: Option<u64>, region: u64, map: SpaceMap) -> Self {
        let shift = map.shift();
        let size = if shift == 0 {
            map.size()
        } else {
            map.size() << shift
        };
        Metaslab {
            vd,
            region,
            start: map.start(),
            size,
            shift,
            inner: Mutex::new(MsInner {
                map,
                alloc_this_txg: 0,
                current_txg: 0,
                weight: 0,
                activation_weight: 0,
            }),
        }
    }

    /// Convert a byte count to allocation units (`2^shift`), rounding up so an
    /// unaligned request never under-allocates.
    fn units_from_bytes(&self, bytes: u64) -> u64 {
        if self.shift == 0 {
            bytes
        } else {
            (bytes + (1u64 << self.shift) - 1) >> self.shift
        }
    }

    /// Convert allocation units back to bytes.
    fn bytes_from_units(&self, units: u64) -> u64 {
        if self.shift == 0 {
            units
        } else {
            units << self.shift
        }
    }

    /// The bytes this metaslab's space map reserves for (or returns on
    /// freeing) an `asize`-byte operation: `asize` rounded up to whole
    /// `2^shift` units.
    ///
    /// C charges the **unit-rounded** size: `metaslab_block_alloc`
    /// verifies `P2PHASE(size, 1 << vdev_ashift)` after the allocation and
    /// the rounded size is what enters the range trees and the class's
    /// `mc_alloc` / `mc_space` counters. The map can only reserve in
    /// `2^ashift` units, so the group counters must be kept in these same
    /// rounded bytes — a 512-byte dnode record on a `2^12` vdev reserves one
    /// full 4 KiB unit and its free returns that same unit (counting the
    /// raw 512 would drift the counters from the map they track, and a
    /// re-import's decoded counters — which are map-derived — would no
    /// longer match them).
    pub fn charged_bytes(&self, asize: u64) -> u64 {
        let unit = 1u64 << self.shift;
        (asize + unit - 1) / unit * unit
    }

    /// The unit offset of a vdev byte offset within this metaslab (phase
    /// offsets are zero by construction, as in C's `P2PHASE(asize, 1 << ashift)`
    /// invariant).
    fn local_units_from_offset(&self, offset: u64) -> u64 {
        if self.shift == 0 {
            offset - self.start
        } else {
            (offset - self.start) >> self.shift
        }
    }

    /// Set the size of the meta region (labels) at the head of this metaslab,
    /// reserving the first `meta_size` bytes from allocation.
    pub fn set_meta_size(&self, meta_size: u64) {
        if meta_size == 0 {
            return;
        }
        let mut st = self.inner.lock();
        let units = self.units_from_bytes(meta_size);
        st.map
            .alloc_region(0, units)
            .expect("set_meta_size: the head of a fresh metaslab is free");
    }

    /// Allocate space from this metaslab (C `metaslab_alloc` → `space_map_alloc`):
    /// take the lowest contiguous free region of at least `asize` bytes.
    ///
    /// Returns the offset within the vdev, or `None` if no contiguous free
    /// region is large enough.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        let mut st = self.inner.lock();
        let units = self.units_from_bytes(asize);
        let local = st.map.alloc(units).ok()?;
        st.alloc_this_txg += self.bytes_from_units(units);
        // The map's `start` is the metaslab's vdev start; `local` is a unit
        // offset from it.
        Some(st.map.start() + self.bytes_from_units(local))
    }

    /// Free space in this metaslab (C `metaslab_free` → `space_map_free`):
    /// the region is marked free.
    ///
    /// **C parity (`metaslab_free_impl`):** a region that is already
    /// fully free is a **no-op success** — the map is untouched and no
    /// charge is taken (C returns before `metaslab_group_free`); a
    /// partially-free region is marked free wholesale (C
    /// `metaslab_map_unalloc`) and charged in full. This is what keeps an
    /// A→B import of a C pool whose dnode history references an already-
    /// freed block from wedging: C's `metaslab_free_impl` no-ops the same
    /// situation rather than failing the sync.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if the rounded `units` is zero.
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not within this metaslab's region
    /// (`[start, start + size)`): the within-region offset is derived by
    /// subtraction, so an out-of-region offset would wrap (debug) or
    /// underflow (release). Group-level [`MetaslabGroup::free`] range-checks
    /// before dispatching here; this guard protects direct callers.
    pub fn free(&self, offset: u64, size: u64) -> OxideResult<()> {
        assert!(
            self.start <= offset && offset < self.start + self.size,
            "metaslab free: offset {offset} outside region [{}..{}]",
            self.start,
            self.start + self.size
        );
        let mut st = self.inner.lock();
        let local = self.local_units_from_offset(offset);
        let units = self.units_from_bytes(size);
        // C `metaslab_free_impl`: an already-unallocated range is a no-op
        // success (no charge — C's early return is before the free book-
        // keeping); otherwise mark the range free and charge it.
        if st.map.region_is(local, units, MapType::Free) {
            return Ok(());
        }
        st.map.free(local, units)?;
        st.alloc_this_txg = st
            .alloc_this_txg
            .saturating_sub(self.bytes_from_units(units));
        Ok(())
    }

    /// Whether `[offset, offset + size)` is entirely FREE in this metaslab's
    /// space map (C `metaslab_free_impl`'s `metaslab_map_unallocated`
    /// early-return test) — the no-op case of [`Self::free`], exposed so the
    /// group can skip its `mg_free` / `mg_alloc` charge on the same path.
    #[must_use]
    pub fn region_is_free(&self, offset: u64, size: u64) -> bool {
        assert!(
            self.start <= offset && offset < self.start + self.size,
            "metaslab region_is_free: offset {offset} outside region [{}..{}]",
            self.start,
            self.start + self.size
        );
        let st = self.inner.lock();
        let local = self.local_units_from_offset(offset);
        let units = self.units_from_bytes(size);
        st.map.region_is(local, units, MapType::Free)
    }

    /// Claim space at a known-free offset (C `metaslab_claim`, for a mirror-leg
    /// takeover or an intent-log reservation): take that specific free region
    /// out of the allocatable set.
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
        let mut st = self.inner.lock();
        let local = self.local_units_from_offset(offset);
        let units = self.units_from_bytes(size);
        st.map
            .alloc_region(local, units)
            .expect("metaslab claim: region must be free");
        st.alloc_this_txg += self.bytes_from_units(units);
    }

    /// Unclaim space.
    ///
    /// # Errors
    ///
    /// As [`Metaslab::free`] — an already-free region is a no-op success
    /// (C parity).
    pub fn unclaim(&self, offset: u64, size: u64) -> OxideResult<()> {
        self.free(offset, size)
    }

    /// Get total free space (bytes).
    pub fn free_space(&self) -> u64 {
        let st = self.inner.lock();
        self.bytes_from_units(st.map.free_space())
    }

    /// Get total allocated space (bytes).
    pub fn alloc_space(&self) -> u64 {
        let st = self.inner.lock();
        self.bytes_from_units(st.map.alloc_space())
    }

    /// Whether the whole region is still free (nothing allocated) — such a
    /// metaslab needs no space-map object (C lazy-open: the `metaslab_array`
    /// entry is 0).
    pub fn is_all_free(&self) -> bool {
        self.inner.lock().map.alloc_space() == 0
    }

    /// Whether the vdev byte `offset` is allocated in this metaslab (C: the
    /// space map marks it ALLOC). `false` for an offset outside the region
    /// `[start, start + size)`. Introspection helper — the durable allocation
    /// set a re-import must agree with (never re-hand-out the same bytes).
    #[must_use]
    pub fn is_allocated(&self, offset: u64) -> bool {
        if !((self.start..self.start + self.size).contains(&offset)) {
            return false;
        }
        let st = self.inner.lock();
        st.map.is_allocated(self.local_units_from_offset(offset))
    }

    /// Encode this metaslab's space map for the on-disk space-map object: the
    /// `space_map_phys_t` header (the dnode bonus) plus the packed entry bytes
    /// (the object body). Round-trips through `SpaceMap::decode_phys`; see
    /// [`crate::dmu::spacemap`] for the byte format.
    #[must_use]
    pub fn encode(&self, blocksize: u64) -> (SpaceMapPhys, Vec<u8>) {
        self.inner.lock().map.encode(blocksize)
    }

    /// Open this metaslab for a new txg.
    pub fn open(&self, txg: Txg) {
        let mut st = self.inner.lock();
        st.current_txg = txg;
        st.alloc_this_txg = 0;
    }

    /// Sync this metaslab (flush dirty space map).
    ///
    /// The durable write of the encoded map (see [`Self::encode`]) is the
    /// DMU/SPA layer's job (K9 Work Item E); for the self-contained model this
    /// is a no-op.
    pub fn sync(&self) -> Result<(), crate::io::error::ZioError> {
        Ok(())
    }

    /// Rebalance free space within this metaslab.
    ///
    /// No-op for the MVP (weighted activation is deferred; the allocation
    /// policy is "lowest metaslab with space").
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
    /// This is the **single space-accounting path**: adding a metaslab
    /// increments the group's `free_space` **and** `alloc_space` counters by
    /// the amounts that metaslab reports (C: `metaslab_group_open` folds each
    /// `ms_free` / `ms_alloc` into `mg_free` / `mg_alloc`). A freshly decoded
    /// metaslab therefore contributes its allocated space exactly once. [`MetaslabGroup::init`]
    /// and direct construction both go through it, so the counters can never
    /// be double-counted.
    pub fn add_metaslab(&self, ms: Metaslab) {
        let mut g = self.inner.lock();
        Self::add_metaslab_locked(&mut g, ms);
    }

    /// The shared accounting step (call with the group lock held).
    fn add_metaslab_locked(g: &mut MgInner, ms: Metaslab) {
        g.free_space += ms.free_space();
        g.alloc_space += ms.alloc_space();
        g.metaslabs.push(ms);
    }

    /// Remove a metaslab from this group.
    pub fn remove_metaslab(&self, region: u64) {
        let mut g = self.inner.lock();
        for i in 0..g.metaslabs.len() {
            if g.metaslabs[i].region == region {
                let ms = g.metaslabs.remove(i);
                g.free_space = g.free_space.saturating_sub(ms.free_space());
                g.alloc_space = g.alloc_space.saturating_sub(ms.alloc_space());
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

    /// Build an **all-free** metaslab group from the C geometry (K9 Work
    /// Item B): metaslabs of `2^ms_shift` bytes tiling the allocatable span
    /// `[data_start, data_start + asize)`, each backed by a space map with
    /// unit `2^ashift` (C: `sm_shift = vdev_ashift`, `ms_count = asize >> ms_shift`).
    ///
    /// A fresh pool has **zero space maps** — every metaslab is all-free —
    /// which is exactly the state this constructor produces (the C
    /// `metaslab.c` lazy-open contract). Use [`Self::decode_from_array`] to
    /// open an existing pool's space maps.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `asize` is zero or `ms_shift < ashift`
    /// (a region smaller than one allocation unit).
    pub fn from_geometry(
        vd: Option<u64>,
        ashift: u64,
        ms_shift: u64,
        data_start: u64,
        asize: u64,
    ) -> OxideResult<Self> {
        if asize == 0 || ms_shift < ashift {
            return Err(Error::InvalidArgument);
        }
        let geom = Geometry {
            ms_shift,
            data_start,
            asize,
        };
        let g = MetaslabGroup::new(vd);
        for m in 0..geom.ms_count() {
            let (start, size) = geom.metaslab(m);
            let ms = Metaslab::new_with_shift(vd, m, start, size, ashift)?;
            g.add_metaslab(ms);
        }
        Ok(g)
    }

    /// Build a metaslab group by opening the space maps referenced by the
    /// `metaslab_array` (entry `m` → the space-map object id for metaslab `m`,
    /// or `0` = all-free / no map yet). This is the C import path —
    /// `metaslab_init` → `space_map_open`/`space_map_load` for each existing
    /// map, all-free otherwise (K9 Work Items B/C).
    ///
    /// `fetch_map(object)` returns the object's `(phys header, entry body)`
    /// bytes (e.g. read by the DMU layer); it is called only for non-zero
    /// entries, so a fresh pool (all-zero array) needs no I/O.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if the geometry is invalid;
    /// [`Error::Corrupt`] if `array.len()` does not match the geometry's
    /// `array.len()` does not match the geometry's
    /// metaslab count; any error from [`SpaceMap::decode_phys`] or
    /// `fetch_map`.
    pub fn decode_from_array(
        vd: Option<u64>,
        ashift: u64,
        ms_shift: u64,
        data_start: u64,
        asize: u64,
        array: &[u64],
        mut fetch_map: impl FnMut(u64) -> OxideResult<(SpaceMapPhys, Vec<u8>)>,
    ) -> OxideResult<Self> {
        if asize == 0 || ms_shift < ashift {
            return Err(Error::InvalidArgument);
        }
        let geom = Geometry {
            ms_shift,
            data_start,
            asize,
        };
        if (array.len() as u64) != geom.ms_count() {
            return Err(Error::Corrupt);
        }
        let g = MetaslabGroup::new(vd);
        for (m, &object) in array.iter().enumerate() {
            let m = m as u64;
            let (start, size) = geom.metaslab(m);
            let size_units = if ashift == 0 { size } else { size >> ashift };
            let map = if object == 0 {
                SpaceMap::new(start, size_units, ashift)?
            } else {
                let (phys, data) = fetch_map(object)?;
                SpaceMap::decode_phys(&phys, &data, start, size_units, ashift)?
            };
            g.add_metaslab(Metaslab::from_map(vd, m, map));
        }
        Ok(g)
    }

    /// Replay C log space maps (`com.delphix:log_spacemap`) onto this group's
    /// metaslabs — C's import path (`spa_ld_log_sm_cb`): for each log object
    /// (ascending txg) and each entry (on-disk order), convert the entry's
    /// ALLOC/FREE run in the containing metaslab, last write wins. A log is
    /// skipped for a metaslab whose `metaslab_unflushed_txg` is **strictly
    /// greater** than the log's txg (those deltas were already folded into
    /// that metaslab's space map by a previous import/sync).
    ///
    /// Log entries are in 512-byte (`2^9`) units with **absolute vdev byte
    /// offsets** (C opens the log maps at `sm_shift = SPA_MINBLOCKSHIFT`);
    /// this converts them to each metaslab's `2^ms.shift` units, and the
    /// conversion is **exact**: C's log deltas are whole `2^ashift` blocks
    /// (they come from metaslab allocations), so an entry whose byte range is
    /// not aligned to the containing metaslab's unit is corrupt — it cannot
    /// be represented in that metaslab's space map and is rejected rather
    /// than truncated lossily. Application is unconditional (the
    /// [`SpaceMap::apply`] replay primitive) — the
    /// pre-condition-checked `alloc`/`free` paths would reject a delta applied
    /// over an arbitrary base state, which is exactly the A→B import bug this
    /// fixes.
    ///
    /// After all logs are applied, the group's `free_space` / `alloc_space`
    /// counters are re-derived from the metaslabs.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if an entry's 512-byte range falls outside every
    /// metaslab (or overflows), is not aligned to the containing metaslab's
    /// `2^ms.shift` unit, or a [`SpaceMap::apply`] bounds error.
    pub fn replay_log_spacemaps(
        &self,
        unflushed: &[u64],
        logs: &[(u64, Vec<SpaceMapEntry>)],
    ) -> OxideResult<()> {
        let mut g = self.inner.lock();
        for (log_txg, entries) in logs {
            for e in entries {
                if e.run == 0 {
                    continue;
                }
                let end = e.offset.checked_add(e.run).ok_or(Error::Corrupt)?;
                let b0 = e.offset.checked_mul(1 << 9).ok_or(Error::Corrupt)?;
                let b1 = end.checked_mul(1 << 9).ok_or(Error::Corrupt)?;
                // The containing metaslab; C never emits a log entry crossing
                // a metaslab boundary, so a straddling entry is corruption.
                let ms = g
                    .metaslabs
                    .iter()
                    .find(|ms| ms.start <= b0 && b1 <= ms.start + ms.size)
                    .ok_or(Error::Corrupt)?;
                // C's skip rule: apply only logs at or after the metaslab's
                // unflushed txg (strict `<` is the only skip).
                let unflushed_txg = unflushed.get(ms.region as usize).copied().unwrap_or(0);
                if *log_txg < unflushed_txg {
                    continue;
                }
                // Bytes → the containing metaslab's `2^ms.shift` units, exact.
                // C's log deltas are whole blocks (they come from metaslab
                // allocations), so a 512-byte entry misaligned to the
                // metaslab's unit cannot be represented in its space map —
                // reject it as corrupt rather than truncate it lossily.
                let unit = 1u64 << ms.shift;
                if b0 % unit != 0 || (b1 - b0) % unit != 0 {
                    return Err(Error::Corrupt);
                }
                let lo = (b0 - ms.start) / unit;
                let hi = (b1 - ms.start) / unit;
                let mut st = ms.inner.lock();
                st.map.apply(lo, hi - lo, e.typ)?;
            }
        }
        // Re-derive the group counters from the settled metaslabs (the
        // replayed deltas change each map's alloc/free split).
        g.free_space = g.metaslabs.iter().map(Metaslab::free_space).sum();
        g.alloc_space = g.metaslabs.iter().map(Metaslab::alloc_space).sum();
        Ok(())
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
                // `mg_alloc`), in the unit-rounded bytes the map actually
                // reserved (see [`Metaslab::charged_bytes`]).
                let charged = ms.charged_bytes(asize);
                g.free_space = g.free_space.saturating_sub(charged);
                g.alloc_space += charged;
                return Some(offset);
            }
        }
        None
    }

    /// Free space in the group.
    ///
    /// **C parity (`metaslab_free_impl`):** an already-free region is a
    /// no-op success — the group's `mg_free` / `mg_alloc` counters are
    /// untouched (C's early return is before `metaslab_group_free`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if `offset` is outside every metaslab of the
    /// group (the block is not in this top vdev's address space at all).
    pub fn free(&self, offset: u64, size: u64) -> OxideResult<()> {
        let mut g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            if ms.start <= offset && offset < ms.start + ms.size {
                // C `metaslab_free_impl`: the already-free no-op skips the
                // group charge as well.
                if ms.region_is_free(offset, size) {
                    return Ok(());
                }
                let charged = ms.charged_bytes(size);
                ms.free(offset, size)?;
                // C parity: keep the group counters current on every free
                // (`metaslab_group_free` updates `mg_free` /
                // `mg_alloc`), in the unit-rounded bytes the map returns
                // (the allocation reserved whole units — see
                // [`Metaslab::charged_bytes`]).
                g.free_space += charged;
                g.alloc_space = g.alloc_space.saturating_sub(charged);
                return Ok(());
            }
        }
        Err(Error::Corrupt)
    }

    /// The bytes this group's space maps reserve (or return) for an
    /// `asize`-byte operation: `asize` rounded up to whole `2^ashift` units
    /// ([`Metaslab::charged_bytes`] of the containing metaslab — the group's
    /// metaslabs all share the group's unit, so any one answers; an empty
    /// group reserves nothing beyond the raw `asize`).
    ///
    /// This is the size an in-place rewrite of a reserved block may write:
    /// the reservation occupies whole units starting at the (unit-aligned)
    /// block offset, so the write is legal up to the unit-rounded size even
    /// when the block's `asize` field is smaller (a `1024`-byte reservation
    /// on a `2^12` vdev occupies one full 4 KiB unit — the allocator never
    /// hands out any of those remaining bytes, so writing up to the unit's
    /// full size stays inside reserved space and charges nothing new).
    #[must_use]
    pub fn charged_bytes(&self, asize: u64) -> u64 {
        let g = self.inner.lock();
        g.metaslabs
            .iter()
            .map(|ms| ms.charged_bytes(asize))
            .max()
            .unwrap_or(asize)
    }

    /// Get total free space in the group.
    pub fn free_space(&self) -> u64 {
        self.inner.lock().free_space
    }

    /// Get total allocated space in the group.
    pub fn alloc_space(&self) -> u64 {
        self.inner.lock().alloc_space
    }

    /// Whether the vdev byte `offset` is allocated in this group: `true` iff
    /// the containing metaslab's space map marks it ALLOC (an offset no
    /// metaslab covers is `false`). Introspection helper for the no-double-
    /// allocation parity check (a re-import must never re-hand-out these bytes).
    #[must_use]
    pub fn is_allocated(&self, offset: u64) -> bool {
        let g = self.inner.lock();
        g.metaslabs
            .iter()
            .any(|ms| ms.start <= offset && offset < ms.start + ms.size && ms.is_allocated(offset))
    }

    /// The group's metaslab count (the `metaslab_array` entry count — the
    /// `space_map_objs` / `metaslab_array` array length the DMU layer sizes
    /// its bookkeeping to).
    #[must_use]
    pub fn metaslab_count(&self) -> u64 {
        self.inner.lock().metaslabs.len() as u64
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

    /// Serialize the group for the B→A write path (K9 Work Item E), in metaslab
    /// order: `None` for a still-all-free metaslab (its `metaslab_array` entry
    /// stays `0` — no space-map object, the C lazy-open contract) and
    /// `Some((phys, body))` for each other one, to be written as a space-map
    /// object whose object id then fills the matching `metaslab_array` entry
    /// (encode with [`array_to_bytes`]).
    #[must_use]
    pub fn encode_maps(&self, blocksize: u64) -> Vec<Option<(SpaceMapPhys, Vec<u8>)>> {
        let g = self.inner.lock();
        g.metaslabs
            .iter()
            .map(|ms| {
                if ms.is_all_free() {
                    None
                } else {
                    Some(ms.encode(blocksize))
                }
            })
            .collect()
    }

    /// The space-map encoding of metaslab `m` — the [`Self::encode_maps`] element
    /// **without** the lazy filter: an all-free metaslab still encodes, to the
    /// all-free header (`smp_length == 0`, `smp_alloc == 0`, the one free
    /// segment's histogram) and an empty body. `None` if `m` is out of range.
    ///
    /// C's `metaslab_flush` condense branch (always taken when the metaslab
    /// is empty — `metaslab_should_condense`: "We always condense metaslabs
    /// that are empty", `metaslab.c:3836`) needs exactly this shape for a
    /// materialized-then-drained metaslab: `space_map_truncate` (`space_map.c:860`)
    /// frees the body and zeroes the header, and the flush re-adds the whole
    /// range as one free segment (`space_map_histogram_add`) — while
    /// [`Self::encode_maps`] reports the same metaslab as `None` (its
    /// `metaslab_array` entry semantics: a *never-touched* metaslab has no
    /// object at all, `metaslab_sync` early-return, `metaslab.c:4245`).
    #[must_use]
    pub fn encode_map(&self, m: usize, blocksize: u64) -> Option<(SpaceMapPhys, Vec<u8>)> {
        self.inner
            .lock()
            .metaslabs
            .get(m)
            .map(|ms| ms.encode(blocksize))
    }
}

/// The metaslab geometry derived from the vdev label config
/// (`metaslab_shift`, `asize`) — shared by [`MetaslabGroup::from_geometry`]
/// and [`MetaslabGroup::decode_from_array`].
struct Geometry {
    ms_shift: u64,
    data_start: u64,
    asize: u64,
}

impl Geometry {
    /// `ms_size = 1 << ms_shift` (C `metaslab_init`).
    fn ms_size(&self) -> u64 {
        1u64 << self.ms_shift
    }

    /// `ms_count = asize >> ms_shift` — C `vdev_metaslab_init` computes
    /// `newc = vdev_asize >> vdev_ms_shift` (a floor, **no** minimum-1 guard)
    /// and each metaslab is exactly `1 << ms_shift` bytes (`metaslab_init`),
    /// so a span that is not a whole number of metaslabs leaves the tail
    /// bytes unallocated on the C side too. Round-up would produce an extra
    /// metaslab whose `metaslab_array` entry C never has (import
    /// length-check failure) and whose entry C would read as the space map
    /// of a non-existent last metaslab (B→A corruption).
    ///
    /// The `.max(1)` is a Rust create-side floor only — this fork's C has no
    /// such guard (vdev.c `vdev_metaslab_init`). It is load-bearing for
    /// Rust-created sub-metaslab pools (the geometry must name at least one
    /// metaslab) and is invisible to C on import, which reads the stored
    /// `metaslab_array` length and `metaslab_shift` rather than recomputing
    /// the count.
    fn ms_count(&self) -> u64 {
        (self.asize >> self.ms_shift).max(1)
    }

    /// `(start, size)` in bytes for metaslab `m` (C: `ms_start = id << ms_shift`,
    /// clamped to the data span).
    fn metaslab(&self, m: u64) -> (u64, u64) {
        let ms_size = self.ms_size();
        let data_end = self.data_start + self.asize;
        let start = self.data_start + m * ms_size;
        let size = core::cmp::min(ms_size, data_end.saturating_sub(start));
        (start, size)
    }
}

/// Encode the `metaslab_array` as the plain DMU object-array body: one
/// little-endian `u64` per metaslab (the space-map object id, `0` = none).
/// This is C's `DMU_OT_OBJECT_ARRAY` form (`vdev.c::vdev_sync` / `dmu_read`),
/// **not** a ZAP.
#[must_use]
pub fn array_to_bytes(array: &[u64]) -> Vec<u8> {
    let mut v = Vec::with_capacity(array.len() * 8);
    for &w in array {
        v.extend_from_slice(&w.to_le_bytes());
    }
    v
}

/// Decode a `metaslab_array` body (little-endian `u64` per metaslab) back into
/// the entry list.
///
/// # Errors
///
/// [`Error::Corrupt`] if the body length is not a multiple of 8.
pub fn array_from_bytes(bytes: &[u8]) -> OxideResult<Vec<u64>> {
    if bytes.len() % 8 != 0 {
        return Err(Error::Corrupt);
    }
    Ok(bytes
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().expect("chunks_exact(8) is 8 bytes")))
        .collect())
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::spacemap::MapType;

    #[test]
    fn metaslab_alloc_free() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        let offset = ms.alloc(128).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(ms.free_space(), 896);
        ms.free(offset, 128).unwrap();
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
        mg.free(offset, 4096).unwrap();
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
        let _ = ms.free(0, 128); // before the region (panics on the guard)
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
        mg.free(base, 4096).unwrap();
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
        mg.free(offset, 4096).unwrap();
        assert_eq!(mg.alloc_space(), 0);
        mg.sync().unwrap();
    }

    #[test]
    fn shared_metaslab_rebalance_and_sync() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        ms.rebalance();
        ms.sync().unwrap();
        let offset = ms.alloc(64).unwrap();
        ms.unclaim(offset, 64).unwrap();
        assert_eq!(ms.free_space(), 1024);
    }

    // ── Work Item B: space-map-backed metaslabs (K9) ────────────────────

    // A realistic C geometry: 4 KiB blocks, 512 MiB metaslabs, a 2 GiB
    // allocatable span starting after the 5 MiB label region.
    const A_SHIFT: u64 = 12;
    const MS_SHIFT: u64 = 29;
    const DATA_START: u64 = 5 * 1024 * 1024;
    const ASIZE: u64 = 1 << 31;
    const MS_SIZE: u64 = 1 << MS_SHIFT;

    #[test]
    fn from_geometry_tiles_the_data_span() {
        let mg = MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, ASIZE).unwrap();
        assert_eq!(mg.num_metaslabs(), 4);
        assert_eq!(mg.free_space(), ASIZE);
        assert_eq!(mg.alloc_space(), 0);
        // The first alloc lands at the head of the first metaslab (lowest free).
        let off = mg.alloc(4096).unwrap();
        assert_eq!(off, DATA_START);
        assert_eq!(mg.alloc_space(), 4096);
        assert_eq!(mg.free_space(), ASIZE - 4096);
        mg.free(off, 4096).unwrap();
        assert_eq!(mg.alloc_space(), 0);
    }

    #[test]
    fn from_geometry_alloc_is_phase_aligned() {
        let mg = MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, ASIZE).unwrap();
        // Two 4 KiB allocs are adjacent and unit-aligned.
        let a = mg.alloc(4096).unwrap();
        let b = mg.alloc(4096).unwrap();
        assert_eq!(a, DATA_START);
        assert_eq!(b, DATA_START + 4096);
        assert_eq!(mg.alloc_space(), 8192);
        mg.free(a, 4096).unwrap();
        mg.free(b, 4096).unwrap();
        assert_eq!(mg.alloc_space(), 0);
    }

    #[test]
    fn from_geometry_rejects_bad_geometry() {
        assert!(matches!(
            MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, 0),
            Err(Error::InvalidArgument)
        ));
        // ms_shift < ashift → a metaslab smaller than one allocation unit.
        assert!(matches!(
            MetaslabGroup::from_geometry(None, 20, 12, DATA_START, 1 << 20),
            Err(Error::InvalidArgument)
        ));
    }

    #[test]
    fn encode_emits_alloc_entries() {
        let mg = MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, ASIZE).unwrap();
        mg.alloc(4096).unwrap(); // 1 unit allocated in metaslab 0
        let (phys, body) = mg.encode_maps(1 << 14)[0].clone().unwrap();
        // The phys header is the authoritative allocated-space counter (bytes).
        assert_eq!(phys.smp_alloc, 1 << A_SHIFT);
        assert_eq!(body.len(), phys.smp_length as usize);
        assert_eq!(body.len() % 8, 0);
        // Decoding over the all-FREE base recovers the allocation.
        let size_units = MS_SIZE >> A_SHIFT;
        let sm = SpaceMap::decode_phys(&phys, &body, DATA_START, size_units, A_SHIFT).unwrap();
        assert_eq!(sm.alloc_space(), 1);
        assert_eq!(sm.free_space(), size_units - 1);
    }

    #[test]
    fn encode_decode_roundtrip_preserves_allocation() {
        let mg = MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, ASIZE).unwrap();
        // A non-trivial pattern: alloc two units, free the first (a hole), then
        // realloc it — proving free/alloc round-trips through the entries.
        let a = mg.alloc(8192).unwrap();
        mg.free(a, 4096).unwrap();
        let c = mg.alloc(4096).unwrap();
        assert_eq!(c, a);
        assert_eq!(mg.alloc_space(), 8192);

        let maps = mg.encode_maps(1 << 14);
        assert_eq!(maps.len(), 4);
        assert!(maps[0].is_some());
        assert!(maps[1].is_none() && maps[2].is_none() && maps[3].is_none());
        let (phys, body) = maps[0].clone().unwrap();

        // Re-import: open the metaslab array (metaslab 0 → object id 1, the
        // rest all-free). Only the referenced object is fetched.
        let mg2 = MetaslabGroup::decode_from_array(
            None,
            A_SHIFT,
            MS_SHIFT,
            DATA_START,
            ASIZE,
            &[1, 0, 0, 0],
            |oid| {
                assert_eq!(oid, 1);
                Ok((phys, body.clone()))
            },
        )
        .unwrap();
        assert_eq!(mg2.alloc_space(), 8192);
        assert_eq!(mg2.free_space(), ASIZE - 8192);
        // Both groups now hold units 0 and 1 (8192 bytes) allocated, so the
        // next allocation on each lands at the same lowest-free offset (unit 2)
        // — proving the re-imported state is identical to the original.
        assert_eq!(mg2.alloc(4096).unwrap(), mg.alloc(4096).unwrap());
    }

    #[test]
    fn decode_from_array_all_zero_is_all_free() {
        let mg = MetaslabGroup::decode_from_array(
            None,
            A_SHIFT,
            MS_SHIFT,
            DATA_START,
            ASIZE,
            &[0, 0, 0, 0],
            |oid| panic!("fresh pool has no space maps; fetch_map({oid}) must not be called"),
        )
        .unwrap();
        assert_eq!(mg.num_metaslabs(), 4);
        assert_eq!(mg.alloc_space(), 0);
        assert_eq!(mg.free_space(), ASIZE);
    }

    #[test]
    fn decode_from_array_rejects_length_mismatch() {
        let res = MetaslabGroup::decode_from_array(
            None,
            A_SHIFT,
            MS_SHIFT,
            DATA_START,
            ASIZE,
            &[0, 0, 0],
            |_| Ok((SpaceMapPhys::zeroed(), Vec::new())),
        );
        assert!(matches!(res, Err(Error::Corrupt)));
    }

    #[test]
    fn encode_maps_honours_the_lazy_contract() {
        let mg = MetaslabGroup::from_geometry(None, A_SHIFT, MS_SHIFT, DATA_START, ASIZE).unwrap();
        // Nothing allocated yet: no metaslab needs a space-map object.
        assert!(mg.encode_maps(1 << 14).iter().all(|m| m.is_none()));
        // Allocate in two different metaslabs; only those get objects.
        let _ = mg.alloc(MS_SIZE).unwrap(); // fills metaslab 0
        let _ = mg.alloc(4096).unwrap(); // into metaslab 1
        let maps = mg.encode_maps(1 << 14);
        assert!(maps[0].is_some());
        assert!(maps[1].is_some());
        assert!(maps[2].is_none() && maps[3].is_none());
    }

    #[test]
    fn metaslab_array_codec_roundtrip() {
        let array = [0u64, 42, 0, 7];
        let bytes = array_to_bytes(&array);
        assert_eq!(bytes.len(), 4 * 8);
        let back = array_from_bytes(&bytes).unwrap();
        assert_eq!(back, array);
        // A body whose length is not a multiple of 8 is corrupt.
        assert_eq!(array_from_bytes(&[0u8, 1, 2]), Err(Error::Corrupt));
    }

    #[test]
    fn shifted_alloc_and_claim_in_units() {
        // A 64 KiB metaslab with 4 KiB units (ms_shift 16, ashift 12).
        let ms = Metaslab::new_with_shift(None, 0, 0, 1 << 16, 12).unwrap();
        assert_eq!(ms.free_space(), 1 << 16);
        let off = ms.alloc(4096).unwrap();
        assert_eq!(off, 0);
        assert_eq!(ms.alloc_space(), 4096);
        assert_eq!(ms.free_space(), (1 << 16) - 4096);
        // Claim a specific free region (C `metaslab_claim`).
        ms.claim(4096, 4096);
        assert_eq!(ms.alloc_space(), 8192);
        // Freeing allocated space works.
        ms.free(off, 4096).unwrap();
        assert_eq!(ms.alloc_space(), 4096);
    }

    #[test]
    fn cpool_geometry_floors_to_three_metaslabs() {
        // The cpool oracle (`/tmp/cpool/p.img`, C-created): `asize=62390272`
        // (0x3C80000), `ashift=9`, `metaslab_shift=24`. C computes
        // `ms_count = asize >> ms_shift` = 0x3C80000 >> 24 = **3** metaslabs of
        // 16 MiB, leaving the 512 KiB tail (0x3C80000 - 3·0x1000000) outside
        // every metaslab — C never allocates it. A round-up count (4) would
        // break import (array length mismatch) and B→A (a 4th entry C never
        // reads) — cpool proves floor is the C contract.
        const ASIZE: u64 = 62_390_272;
        let mg = MetaslabGroup::from_geometry(None, 9, 24, 0, ASIZE).unwrap();
        assert_eq!(mg.num_metaslabs(), 3);
        // Free space is what C would report: 3 · 16 MiB, not `asize`.
        assert_eq!(mg.free_space(), 3 * (1 << 24));
        assert_eq!(mg.alloc_space(), 0);
        // `encode_maps` must emit exactly three entries — the same width as
        // C's `metaslab_array` object (3 × u64).
        let maps = mg.encode_maps(1 << 14);
        assert_eq!(maps.len(), 3);
        // And a decoded array of C's width accepts it (C's cpool array is
        // `[132, 0, 0]` after its first write).
        let mg2 = MetaslabGroup::decode_from_array(None, 9, 24, 0, ASIZE, &[0, 0, 0], |_| {
            panic!("all-zero array must not fetch")
        })
        .unwrap();
        assert_eq!(mg2.free_space(), 3 * (1 << 24));
        // A 4-entry array (what the old round-up geometry wrote) is corrupt
        // for this geometry.
        assert!(matches!(
            MetaslabGroup::decode_from_array(None, 9, 24, 0, ASIZE, &[0, 0, 0, 0], |_| Ok((
                SpaceMapPhys::zeroed(),
                Vec::new()
            ))),
            Err(Error::Corrupt)
        ));
    }

    // ── Log space-map replay (the A→B import path) ────────────────────────

    // Two 16 MiB metaslabs (ms_shift 24), a 32 MiB data span starting at 0:
    // metaslab 0 = [0 .. 16 MiB), metaslab 1 = [16 MiB .. 32 MiB). All
    // sizes below are derived from the named shifts — nothing is a literal.
    const R_ASHIFT: u64 = 12;
    const R_MSSHIFT: u64 = 24;
    /// One allocation unit: a `2^R_ASHIFT` block.
    const R_UNIT: u64 = 1 << R_ASHIFT;
    /// C's log-space-map unit: `2^SPA_MINBLOCKSHIFT` (512 B), fixed by the
    /// on-disk entry encoding, independent of the metaslab's ashift.
    const R_MINBLK: u64 = 1 << 9;
    const R_MSSIZE: u64 = 1 << R_MSSHIFT;
    const R_ASIZE: u64 = 2 << R_MSSHIFT;

    /// A log entry in 512-byte units (`offset`/`run` in `2^R_MINBLK` units).
    fn log_entry(typ: MapType, byte_offset: u64, bytes: u64) -> SpaceMapEntry {
        SpaceMapEntry {
            typ,
            vdev: 0,
            offset: byte_offset / R_MINBLK,
            run: bytes / R_MINBLK,
        }
    }

    #[test]
    fn replay_applies_alloc_and_free_deltas() {
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        // Base state: one unit allocated in metaslab 0 (unit 0).
        mg.alloc(R_UNIT).unwrap();
        let base_alloc = mg.alloc_space();
        assert_eq!(base_alloc, R_UNIT);

        // Log @ txg 5: allocate 2 units in metaslab 1 (offset 10 units) and
        // free one unit in metaslab 0 (unit 50 — still free in the base,
        // proving a FREE delta over an arbitrary base state is legal).
        let logs = vec![(
            5u64,
            vec![
                log_entry(MapType::Alloc, R_MSSIZE + 10 * R_UNIT, 2 * R_UNIT),
                log_entry(MapType::Free, 50 * R_UNIT, R_UNIT),
            ],
        )];
        mg.replay_log_spacemaps(&[0, 0], &logs).unwrap();

        // Metaslab 1 gained exactly the 2 units; metaslab 0 unchanged.
        assert_eq!(mg.alloc_space(), base_alloc + 2 * R_UNIT);
        assert_eq!(mg.free_space(), R_ASIZE - mg.alloc_space());
        assert!(mg.is_allocated(R_MSSIZE + 10 * R_UNIT));
        assert!(mg.is_allocated(R_MSSIZE + 11 * R_UNIT));
        assert!(!mg.is_allocated(R_MSSIZE + 12 * R_UNIT));
        assert!(mg.is_allocated(0)); // base allocation survived the replay
    }

    #[test]
    fn replay_skips_logs_before_the_metaslabs_unflushed_txg() {
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        mg.alloc(R_UNIT).unwrap(); // unit 0 of metaslab 0
        let base_alloc = mg.alloc_space();

        // Metaslab 0 already has the txg-5 deltas folded in (unflushed txg 7);
        // the txg-5 log must not be applied a second time.
        let logs = vec![(
            5u64,
            vec![log_entry(MapType::Alloc, 10 * R_UNIT, 2 * R_UNIT)],
        )];
        mg.replay_log_spacemaps(&[7, 0], &logs).unwrap();
        assert_eq!(mg.alloc_space(), base_alloc);
        assert!(!mg.is_allocated(10 * R_UNIT));

        // The same log at or after the unflushed txg applies.
        let logs = vec![(
            7u64,
            vec![log_entry(MapType::Alloc, 10 * R_UNIT, 2 * R_UNIT)],
        )];
        mg.replay_log_spacemaps(&[7, 0], &logs).unwrap();
        assert_eq!(mg.alloc_space(), base_alloc + 2 * R_UNIT);
        assert!(mg.is_allocated(10 * R_UNIT));
    }

    #[test]
    fn replay_is_last_write_wins_in_txg_order() {
        // ALLOC then FREE (ascending txg) → back to all-free.
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        let logs = vec![
            (5u64, vec![log_entry(MapType::Alloc, 0, R_UNIT)]),
            (6u64, vec![log_entry(MapType::Free, 0, R_UNIT)]),
        ];
        mg.replay_log_spacemaps(&[0, 0], &logs).unwrap();
        assert_eq!(mg.alloc_space(), 0);
        assert!(!mg.is_allocated(0));

        // FREE then ALLOC → allocated.
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        let logs = vec![
            (5u64, vec![log_entry(MapType::Free, 0, R_UNIT)]),
            (6u64, vec![log_entry(MapType::Alloc, 0, R_UNIT)]),
        ];
        mg.replay_log_spacemaps(&[0, 0], &logs).unwrap();
        assert_eq!(mg.alloc_space(), R_UNIT);
        assert!(mg.is_allocated(0));
    }

    #[test]
    fn replay_rejects_entries_outside_all_metaslabs() {
        // A tail (one 512-byte log unit) past the last metaslab — C would
        // read the entry as outside every metaslab (out of bounds).
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_MSSIZE + R_MINBLK)
            .unwrap();
        let logs = vec![(5u64, vec![log_entry(MapType::Alloc, R_MSSIZE, R_MINBLK)])];
        assert!(matches!(
            mg.replay_log_spacemaps(&[0], &logs),
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn replay_rejects_entries_misaligned_to_the_metaslab_unit() {
        // C's log deltas are whole `2^ashift` blocks; a 512-byte entry
        // misaligned to the metaslab's unit cannot be represented in its
        // space map — corrupt, not lossily truncated.
        let mg = MetaslabGroup::from_geometry(None, R_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        // A 1.5-block run (512-byte aligned, not `2^ashift` aligned).
        let logs = vec![(5u64, vec![log_entry(MapType::Alloc, 0, R_UNIT + R_MINBLK)])];
        assert!(matches!(
            mg.replay_log_spacemaps(&[0, 0], &logs),
            Err(Error::Corrupt)
        ));
        // A whole-block run at a sub-block offset.
        let logs = vec![(5u64, vec![log_entry(MapType::Alloc, R_MINBLK, R_UNIT)])];
        assert!(matches!(
            mg.replay_log_spacemaps(&[0, 0], &logs),
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn replay_honors_a_wider_ashift() {
        // Same byte geometry, ashift 16: the 512-byte → unit conversion must
        // follow the metaslab's `2^ashift`, not a fixed 12.
        const W_ASHIFT: u64 = 16;
        let mg = MetaslabGroup::from_geometry(None, W_ASHIFT, R_MSSHIFT, 0, R_ASIZE).unwrap();
        let block = 1u64 << W_ASHIFT;
        let logs = vec![(5u64, vec![log_entry(MapType::Alloc, 2 * block, block)])];
        mg.replay_log_spacemaps(&[0, 0], &logs).unwrap();
        assert_eq!(mg.alloc_space(), block);
        assert_eq!(mg.free_space(), R_ASIZE - block);
        assert!(mg.is_allocated(2 * block));
        assert!(!mg.is_allocated(3 * block));
        // A run smaller than one `2^W_ASHIFT` block is misaligned → corrupt.
        let logs = vec![(5u64, vec![log_entry(MapType::Alloc, 0, block / 2)])];
        assert!(matches!(
            mg.replay_log_spacemaps(&[0, 0], &logs),
            Err(Error::Corrupt)
        ));
    }
}
