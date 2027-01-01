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

// ─────────────────────────────────────────────────────────────────────
// C allocator constants (module/zfs/metaslab.c, include/sys/metaslab_impl.h)
// ─────────────────────────────────────────────────────────────────────

/// `MAX_LBAS` (metaslab_impl.h:283) — the per-alignment-bucket cursor array
/// width. Bucket `i` holds the cursor for blocks whose alignment is `2^(i+1)`.
const MAX_LBAS: usize = 64;

// The 3-bit active mask of the C metaslab weight (`metaslab_impl.h:77-83`):
// bit 63 = PRIMARY, bit 62 = SECONDARY, bit 61 = CLAIM. ORed into the weight
// so an activated metaslab's sort key carries its role (a claim metaslab sorts
// above a plain fresh one within the inactive class).
const MSW_PRIMARY: u64 = 1 << 63;
const MSW_SECONDARY: u64 = 1 << 62;
const MSW_CLAIM: u64 = 1 << 61;
const MSW_ACTIVE_MASK: u64 = MSW_PRIMARY | MSW_SECONDARY | MSW_CLAIM;

/// The 54-bit count field of the C segment weight (bits 0..53).
const MSW_COUNT_MASK: u64 = (1 << 54) - 1;

/// `metaslab_df_max_search` (metaslab.c:192) — the forward search window the
/// cursor picker scans before falling back to a by-size fit.
const METASLAB_DF_MAX_SEARCH: u64 = 16 * 1024 * 1024;

/// `metaslab_min_search_count` (metaslab.c:199) — the minimum number of free
/// segments the picker scans before giving up on the forward window.
const METASLAB_MIN_SEARCH_COUNT: u64 = 100;

/// `metaslab_df_alloc_threshold` (metaslab.c:169, `SPA_OLD_MAXBLOCKSIZE`) —
/// below this largest allocatable run the picker skips the forward search and
/// uses a by-size (lowest) fit directly.
const METASLAB_DF_ALLOC_THRESHOLD: u64 = 128 * 1024;

/// `metaslab_df_free_pct` (metaslab.c:177) — below this free-space percentage
/// the picker switches to a by-size (lowest) fit directly.
const METASLAB_DF_FREE_PCT: u32 = 4;

/// `zfs_metaslab_switch_threshold` (metaslab.c:266) — a metaslab is
/// proactively passivated once its largest free segment's bucket has dropped
/// this many buckets below the bucket it had when activated.
const METASLAB_SWITCH_THRESHOLD: u64 = 2;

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

    /// The current C metaslab weight (see [`metaslab_weight`]), kept current on
    /// every alloc/free/activate/passivate. This is the sort key used by
    /// [`MetaslabGroup::alloc_dva`]'s `find_valid_metaslab` walk (C `ms_weight`):
    /// the segment `(idx, count)` with the active-mask bits (PRIMARY/SECONDARY/
    /// CLAIM) ORed in.
    weight: u64,

    /// The weight at the moment this metaslab was activated (C
    /// `ms_activation_weight`); `0` = not currently activated. Used by the
    /// proactive passivation test ([`Metaslab::segment_may_passivate`]).
    activation_weight: u64,

    /// Owning allocator index, or `-1` when inactive or claim-activated
    /// (C `ms_allocator`). A claim metaslab deliberately keeps `-1` so it is
    /// re-selected fresh each time via the `find_valid_metaslab` walk.
    allocator: i32,

    /// Whether this metaslab is an **active primary** (vs. an active secondary)
    /// for `allocator` (C `ms_primary`).
    primary: bool,

    /// Whether this metaslab is **claim-activated** (C `ms_weight &
    /// METASLAB_WEIGHT_CLAIM`): it hosts CLAIM copies and sorts to the top of
    /// the inactive class, so claims keep landing here until it passivates.
    claim: bool,

    /// Per-alignment-bucket allocation cursors — vdev byte offsets, `0` = unset
    /// (C `ms_lbas[MAX_LBAS]`, indexed by `highbit64(align) - 1`). The picker
    /// packs allocations forward from the cursor and only falls back to a
    /// by-size (lowest) fit after the forward window is exhausted.
    lbas: [u64; MAX_LBAS],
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

/// The C default allocator count (`spa_num_allocators`, spa_misc.c:398) — the
/// number of per-allocator sticky primary/secondary slots a group carries. On
/// the parity-target host `spa_alloc_count` resolves to this value, and C's
/// `mg_allocator[]` (a flexible array in `metaslab_impl.h:275`) is sized to it.
const SPA_ALLOC_COUNT: usize = 4;

/// One allocator's sticky metaslab bindings (C `metaslab_group_allocator_t`
/// `mga_primary` / `mga_secondary`): the region ids of the metaslabs this
/// allocator currently owns as its primary and secondary, or `None`. A CLAIM
/// metaslab never binds a slot (C keeps `ms_allocator == -1` for claims).
#[derive(Debug, Clone, Copy, Default)]
struct AllocatorSlots {
    /// Region id of this allocator's sticky **primary** metaslab, if any.
    primary: Option<u64>,
    /// Region id of this allocator's sticky **secondary** metaslab, if any.
    secondary: Option<u64>,
}

/// The outcome of a C `metaslab_activate` attempt (its return code, reduced to
/// the single-threaded OX model): drives `activated` in `metaslab_group_alloc`
/// and therefore whether a failed allocation passivates the metaslab or simply
/// re-sorts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivateStatus {
    /// `error == 0` — activated for this request (or already active for it).
    /// A failed allocation from it will passivate it (clear the slot).
    Activated,
    /// `EBUSY` / `EEXIST` — the metaslab is active (for another allocator, or
    /// its slot is taken). Use it for this allocation but it was **not**
    /// (re)bound to our slot, so a failure must not passivate it (C keeps the
    /// active mask and re-sorts it).
    Stealed,
    /// Other error (`ENOSPC` — the metaslab has no space): skip to the next
    /// candidate metaslab (C `metaslab_group_alloc`'s `continue`).
    NoSpace,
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

    /// Per-allocator sticky primary/secondary metaslabs (C
    /// `mg_allocator[allocator]`), indexed by allocator index
    /// (`0..SPA_ALLOC_COUNT`).
    allocators: [AllocatorSlots; SPA_ALLOC_COUNT],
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
        let start = map.start();
        let size = if shift == 0 {
            map.size()
        } else {
            map.size() << shift
        };
        let mut inner = MsInner {
            map,
            alloc_this_txg: 0,
            current_txg: 0,
            weight: 0,
            activation_weight: 0,
            allocator: -1,
            primary: false,
            claim: false,
            lbas: [0; MAX_LBAS],
        };
        // C initializes the weight at creation (`metaslab_weight` →
        // `metaslab_segment_weight`): a fully-free metaslab carries
        // `(idx = log2(size), count = 1)`, which sorts it above any
        // partially-allocated metaslab in `find_valid_metaslab`.
        Self::recompute_weight(&mut inner);
        Metaslab {
            vd,
            region,
            start,
            size,
            shift,
            inner: Mutex::new(inner),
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

    /// Allocate space from this metaslab (C `metaslab_alloc` →
    /// `metaslab_df_alloc`): the **dynamic-fit** picker packs forward from the
    /// per-alignment cursor within the search window, else falls back to the
    /// smallest (by-size) free run that fits. Returns the offset within the
    /// vdev, or `None` if no free run is large enough.
    ///
    /// This is the OX stand-in for C's range-tree `ms_lbas[]` cursor picker:
    /// on a fresh metaslab it packs from the metaslab start (identical to the
    /// old "lowest free region"), and it only diverges once frees create holes
    /// ahead of the cursor (the C behaviour OX previously lacked).
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        let mut st = self.inner.lock();
        let (local, found_units) = self.alloc_df_locked(&mut st, asize, asize)?;
        st.alloc_this_txg += self.bytes_from_units(found_units);
        // The map's `start` is the metaslab's vdev start; `local` is a unit
        // offset from it.
        Some(st.map.start() + self.bytes_from_units(local))
    }

    /// The C `metaslab_df_alloc` picker over this metaslab's space map (called
    /// with the metaslab lock held): reserve `[local, local + found_units)`
    /// (units) and return them, or `None` when nothing fits. Advances the
    /// per-alignment cursor exactly as C `metaslab_block_picker` does.
    fn alloc_df_locked(&self, st: &mut MsInner, asize: u64, max_asize: u64) -> Option<(u64, u64)> {
        let units = self.units_from_bytes(asize);
        if units == 0 {
            return None;
        }
        let max_units = self.units_from_bytes(max_asize);
        let shift = st.map.shift();
        let unit = if shift == 0 { 1 } else { 1 << shift };

        // C low-space fast path (`metaslab_df_alloc`): once the largest
        // allocatable run drops below the threshold, or free space falls below
        // the pct, skip the forward search and take a by-size fit directly.
        let total_bytes = st.map.size() * unit;
        let free_bytes = st.map.free_space() * unit;
        let free_pct = if total_bytes > 0 {
            free_bytes * 100 / total_bytes
        } else {
            0
        };
        let largest_bytes = Self::largest_free_run_bytes(&st.map);
        let use_forward =
            largest_bytes >= METASLAB_DF_ALLOC_THRESHOLD && free_pct >= METASLAB_DF_FREE_PCT as u64;

        // The alignment bucket for the cursor (`highbit64(max_size & -max_size) - 1`).
        let align = max_asize & (!max_asize + 1);
        let bucket = if align > 1 {
            (63 - align.leading_zeros()) as usize
        } else {
            0
        };

        let mut cursor = st.lbas[bucket];
        let (local, found_units) = if use_forward {
            match Self::block_picker(&st.map, &mut cursor, units, max_units) {
                // C: on a pick, `*cursor = offset + found_size` —
                // `block_picker` already advanced it; commit that value.
                Some(p) => {
                    st.lbas[bucket] = cursor;
                    p
                }
                // C: the picker resets `*cursor = 0` on a no-fit and the
                // by-size fallback runs with the cursor left at 0.
                None => {
                    st.lbas[bucket] = 0;
                    // C by-size fallback: the smallest free run that fits.
                    Self::by_size_fit(&st.map, units)?
                }
            }
        } else {
            // C low-space fast path (`metaslab_block_alloc` directly): the
            // cursor is left untouched.
            Self::by_size_fit(&st.map, units)?
        };

        // Commit the reservation (C `metaslab_block_alloc` reserves exactly
        // `size` from the run's start, splitting the run).
        st.map
            .alloc_region(local, found_units)
            .expect("alloc_df: the picked run is free");
        Self::recompute_weight(st);
        Some((local, found_units))
    }

    /// Recompute this metaslab's C weight from the current space map, preserving
    /// the active-mask bits (C keeps `ms_weight & METASLAB_ACTIVE_MASK` stable
    /// while the metaslab stays activated; only the segment `(idx, count)` part
    /// moves as space is allocated / freed).
    ///
    /// The segment weight mirrors C `metaslab_weight_from_range_tree`: the
    /// highest non-empty free-run bucket (byte-based `idx = unit_bucket +
    /// ashift`) and the run count in it. A fully-free metaslab gets
    /// `(idx = log2(size_bytes), count = 1)` — C's `metaslab_segment_weight`
    /// special case — which sorts above any partially-allocated metaslab, so
    /// fresh metaslabs are preferred (C "fresh = unused" ordering).
    fn recompute_weight(st: &mut MsInner) {
        let active = if st.allocator >= 0 {
            if st.primary {
                MSW_PRIMARY
            } else {
                MSW_SECONDARY
            }
        } else if st.claim {
            MSW_CLAIM
        } else {
            0
        };
        let shift = st.map.shift();
        let size_bytes = st.map.size() << shift;
        let (idx, count) = if st.map.alloc_space() == 0 {
            // C `metaslab_segment_weight`: idx = highbit64(size_bytes) - 1, count = 1.
            (63u64 - u64::from(size_bytes.leading_zeros().min(63)), 1u64)
        } else {
            let h = st.map.histogram();
            let mut found = None;
            for i in (0..h.len()).rev() {
                if h[i] != 0 {
                    found = Some((i as u64 + shift, h[i]));
                    break;
                }
            }
            found.unwrap_or((0, 0))
        };
        st.weight = active | ((idx & 0x3F) << 54) | (count & MSW_COUNT_MASK);
    }

    /// The C `metaslab_block_picker`: find a free run at/after the cursor that
    /// holds `units`, scanning forward within the search window (or up to the
    /// minimum segment count). Advances `cursor` past the pick. Returns
    /// `(local offset, reserved units)` or `None` (and resets the cursor).
    fn block_picker(
        map: &SpaceMap,
        cursor: &mut u64,
        units: u64,
        max_units: u64,
    ) -> Option<(u64, u64)> {
        let unit = if map.shift() == 0 {
            1
        } else {
            1 << map.shift()
        };
        if *cursor == 0 {
            *cursor = map.start(); // C: *cursor = rt->rt_start
        }
        let mut first_found: Option<u64> = None; // vdev byte offset
        let mut count = 0u64;
        for e in map.entries() {
            if e.typ != MapType::Free || e.run == 0 {
                continue;
            }
            let off = map.start() + e.offset * unit; // run start (vdev bytes)
            let end = off + e.run * unit;
            if end <= *cursor {
                continue; // run entirely ahead of the cursor — skip
            }
            let base = first_found.get_or_insert(off);
            if off - *base > METASLAB_DF_MAX_SEARCH && count >= METASLAB_MIN_SEARCH_COUNT {
                break; // window + count both exhausted
            }
            count += 1;
            if e.run >= units {
                let found = e.run.min(max_units);
                *cursor = off + found * unit;
                return Some((e.offset, found));
            }
        }
        *cursor = 0; // C: no fit → reset cursor
        None
    }

    /// The C by-size fallback: the smallest free run that holds `units` (on a
    /// tie, the lowest offset). C `metaslab_block_alloc` reserves exactly
    /// `size` units from the run's start (splitting it), so the returned
    /// count is `units`, not the run's full length.
    fn by_size_fit(map: &SpaceMap, units: u64) -> Option<(u64, u64)> {
        let mut best: Option<(u64, u64)> = None; // (run_len, offset)
        for e in map.entries() {
            if e.typ != MapType::Free || e.run < units {
                continue;
            }
            let Some((blen, _)) = best else {
                best = Some((e.run, e.offset));
                continue;
            };
            if e.run < blen {
                best = Some((e.run, e.offset));
            }
        }
        best.map(|(_, off)| (off, units))
    }

    /// The largest free run in this metaslab, in bytes (C
    /// `metaslab_largest_allocatable`).
    pub fn largest_allocatable(&self) -> u64 {
        let st = self.inner.lock();
        Self::largest_free_run_bytes(&st.map)
    }

    /// Free-run length helper: the largest FREE run in `map`, in bytes.
    fn largest_free_run_bytes(map: &SpaceMap) -> u64 {
        let unit = if map.shift() == 0 {
            1
        } else {
            1 << map.shift()
        };
        map.entries()
            .iter()
            .filter(|e| e.typ == MapType::Free && e.run != 0)
            .map(|e| e.run * unit)
            .max()
            .unwrap_or(0)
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
        // Keep the C weight current on frees too (C `metaslab_free` re-sorts
        // the metaslab by its new fragment-weighted free space).
        Self::recompute_weight(&mut st);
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
        // Keep the C weight current on claims (a claim shrinks the allocatable
        // set, so the fragment-weighted free space — the sort key — moves).
        Self::recompute_weight(&mut st);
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

    /// Enumerate this metaslab's ALLOC entries as absolute vdev byte ranges
    /// `(start, size)`, in offset order (the coalesced space-map ALLOC runs).
    ///
    /// The RESILVER DTL equivalent: C `vdev_resilver` iterates the dirty-txg
    /// list (the set of ranges a new leg still needs), which for a fresh leg
    /// is exactly the pool's allocated space — the set the space map tracks.
    /// Holes are never enumerated (only ALLOC runs), so a sparse dataset
    /// contributes only its allocated blocks to the resilver (C
    /// `zpool attach` / `zpool replace` rebuild the DTL, not the whole
    /// device).
    #[must_use]
    pub fn allocated_runs(&self) -> Vec<(u64, u64)> {
        let st = self.inner.lock();
        let unit: u64 = if st.map.shift() == 0 { 1 } else { 1 << st.map.shift() };
        let base = st.map.start();
        st.map
            .entries()
            .iter()
            .filter(|e| e.typ == MapType::Alloc && e.run > 0)
            .map(|e| (base + e.offset * unit, e.run * unit))
            .collect()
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
                allocators: [AllocatorSlots::default(); SPA_ALLOC_COUNT],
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
        Self::build_group(vd, ashift, ms_shift, data_start, asize, 0)
    }

    /// Build an all-free metaslab group with **dRAID row-width alignment**
    /// (C `vdev_draid_metaslab_init`): each metaslab's start is rounded up to
    /// `groupwidth << ashift` and its size is floored to a whole multiple of
    /// that row. `row_bytes` must be `(ndata + nparity) << ashift` for a
    /// dRAID top; `0` is equivalent to [`Self::from_geometry`] (non-dRAID).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `asize` is zero or `ms_shift < ashift`.
    pub fn from_geometry_row(
        vd: Option<u64>,
        ashift: u64,
        ms_shift: u64,
        data_start: u64,
        asize: u64,
        row_bytes: u64,
    ) -> OxideResult<Self> {
        Self::build_group(vd, ashift, ms_shift, data_start, asize, row_bytes)
    }

    fn build_group(
        vd: Option<u64>,
        ashift: u64,
        ms_shift: u64,
        data_start: u64,
        asize: u64,
        draid_row: u64,
    ) -> OxideResult<Self> {
        if asize == 0 || ms_shift < ashift {
            return Err(Error::InvalidArgument);
        }
        let geom = Geometry {
            ms_shift,
            data_start,
            asize,
            draid_row,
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
        Self::decode_from_array_row(vd, ashift, ms_shift, data_start, asize, array, 0, fetch_map)
    }

    /// The dRAID variant of [`Self::decode_from_array`]: each metaslab's
    /// boundaries are rounded to the dRAID group-width row (C
    /// `vdev_draid_metaslab_init`) before its space map is decoded. The
    /// space-map entries on disk are **relative** to the metaslab's `sm_start`
    /// (C adds `sm_start` when loading, `space_map.c:357`), so the boundaries
    /// must match C's exactly or C decodes them to the wrong absolute offsets
    /// (F-7 — the draid2 overlap panic). `row_bytes` is
    /// `(ndata + nparity) << ashift`; `0` is the non-dRAID uniform layout.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if the geometry is invalid;
    /// [`Error::Corrupt`] if `array.len()` does not match the geometry's
    /// metaslab count; any error from [`SpaceMap::decode_phys`] or
    /// `fetch_map`.
    pub fn decode_from_array_row(
        vd: Option<u64>,
        ashift: u64,
        ms_shift: u64,
        data_start: u64,
        asize: u64,
        array: &[u64],
        draid_row: u64,
        mut fetch_map: impl FnMut(u64) -> OxideResult<(SpaceMapPhys, Vec<u8>)>,
    ) -> OxideResult<Self> {
        if asize == 0 || ms_shift < ashift {
            return Err(Error::InvalidArgument);
        }
        let geom = Geometry {
            ms_shift,
            data_start,
            asize,
            draid_row,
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
    ///
    /// **C parity (`metaslab_group_alloc`, `metaslab.c:5012`):** a single-copy
    /// block (a dnode record) has no earlier copies on the top — `numpriors == 0`
    /// — so it is a **PRIMARY** and takes exactly the sticky P/S path of
    /// [`Self::alloc_dva`]: the first allocation picks the best fresh metaslab
    /// (the weight comparator prefers fresh over partially-used, so a fresh
    /// pool anchors its first allocations on ms0, as in C) and *binds* the
    /// allocator's primary slot to it; later single-copy allocations reuse the
    /// bound metaslab until it is passivated. This is what keeps a fresh pool's
    /// dnode records on ms0 instead of the region-order first-fit that a plain
    /// per-metaslab walk would give once ms0's weight drops below the others'.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        // One copy, no prior DVAs (PRIMARY role); allocator 0, the DMU
        // convention (`DmuSuperblock::alloc_block_replicas`).
        self.alloc_dva(asize, &[], 0)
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

    /// Enumerate the group's ALLOC runs as absolute vdev byte ranges
    /// `(start, size)`, sorted by start (the metaslabs are added in offset
    /// order, so the concatenation of each metaslab's ALLOC runs is already
    /// in order). The pool's DTL equivalent — the set a fresh leg must be
    /// resilvered (C `vdev_resilver`'s dirty-txg-list iteration over the
    /// allocated blocks, not the whole device).
    #[must_use]
    pub fn allocated_runs(&self) -> Vec<(u64, u64)> {
        let g = self.inner.lock();
        let mut out = Vec::new();
        for ms in g.metaslabs.iter() {
            out.extend(ms.allocated_runs());
        }
        out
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

    /// The `(start, size, shift)` geometry of every metaslab in the group,
    /// in region order. Introspection (forensics / parity probes) — a vdev
    /// byte offset maps to metaslab `m` iff `[start_m, start_m + size_m)`
    /// contains it, and to unit `(offset − start_m) >> shift` within it.
    #[must_use]
    pub fn metaslab_bounds(&self) -> Vec<(u64, u64, u64)> {
        let g = self.inner.lock();
        g.metaslabs
            .iter()
            .map(|ms| (ms.start, ms.size, ms.shift))
            .collect()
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

    // ─────────────────────────────────────────────────────────────────
    // Component 3 — C-parity per-copy (PRIMARY / SECONDARY / CLAIM) selection
    // (port of `metaslab_group_alloc`, module/zfs/metaslab.c:5012)
    // ─────────────────────────────────────────────────────────────────

    /// Allocate one DVA (a single copy of a ditto block) of `asize` bytes,
    /// choosing its metaslab exactly as C `metaslab_group_alloc` does:
    ///
    /// * **per-copy demotion** (`metaslab.c:5020-5030`): how many of this
    ///   group's own copies are already placed earlier decides the role — copy 0
    ///   is PRIMARY, the group's first repeat is SECONDARY, its second repeat
    ///   CLAIM (`prior_dvas` are the block's earlier copies as `(vdev, offset)`);
    /// * **sticky fast-path** (`metaslab.c:5058-5087`): an allocator reuses its
    ///   bound primary/secondary metaslab until it is passivated;
    /// * **`find_valid_metaslab`** (`metaslab.c:4912`): metaslabs are walked in
    ///   comparator order (inactive → primary → secondary, weight descending,
    ///   start ascending); PRIMARY accepts the first that fits, while SECONDARY /
    ///   CLAIM on an inactive metaslab additionally require it be **unique** vs
    ///   every earlier copy on this top (`metaslab_is_unique`, `metaslab.c:4704`);
    /// * **activation / passivation** (`metaslab_activate` / `metaslab_passivate`,
    ///   `metaslab.c:3549` / `3700`): a chosen metaslab binds the allocator's
    ///   primary/secondary slot (CLAIM keeps `ms_allocator == -1`); a failed
    ///   allocation passivates it and the walk continues to the next candidate;
    /// * **dynamic-fit picker** ([`Metaslab::alloc`]): the chosen offset packs
    ///   from the per-alignment cursor, else the smallest fit.
    ///
    /// `allocator_in` is the C `spa_select_allocator` index (`0..spa_alloc_count`);
    /// the DMU currently supplies `0` (see `DmuSuperblock::alloc_block_replicas`).
    /// Returns the offset within this group's vdev, or `None` when no metaslab
    /// can satisfy the copy (C `ENOSPC`).
    pub fn alloc_dva(
        &self,
        asize: u64,
        prior_dvas: &[(u64, u64)],
        allocator_in: u32,
    ) -> Option<u64> {
        let mut g = self.inner.lock();
        Self::alloc_dva_locked(&mut g, self.vd, asize, prior_dvas, allocator_in)
    }

    /// The C `metaslab_group_alloc` loop (called with the group lock held).
    fn alloc_dva_locked(
        g: &mut MgInner,
        my_vd: Option<u64>,
        asize: u64,
        prior_dvas: &[(u64, u64)],
        allocator_in: u32,
    ) -> Option<u64> {
        if g.metaslabs.is_empty() {
            return None;
        }
        // C `metaslab.c:5035`: not enough ready metaslabs to spread across
        // allocators → fall back to the 0th slot.
        let allocator = if (allocator_in as u64) >= (g.metaslabs.len() as u64 / 3) {
            0
        } else {
            allocator_in as usize % SPA_ALLOC_COUNT
        };

        // Per-copy demotion (C `metaslab.c:5020-5030`): count earlier copies on
        // this group's own top → PRIMARY → SECONDARY → CLAIM.
        let mut activation_weight = MSW_PRIMARY;
        for &(vd, _) in prior_dvas {
            if activation_weight == MSW_PRIMARY && Some(vd) == my_vd {
                activation_weight = MSW_SECONDARY;
            } else if activation_weight == MSW_SECONDARY && Some(vd) == my_vd {
                activation_weight = MSW_CLAIM;
                break;
            }
        }

        // Metaslabs already examined this call (C `find_valid_metaslab`'s
        // `search` cursor: each candidate is considered at most once, so the
        // walk terminates instead of re-examining the same metaslabs).
        let mut tried: Vec<u64> = Vec::new();
        for _ in 0..(2 * g.metaslabs.len() + 1) {
            // Sticky fast-path (C `metaslab.c:5058-5087`).
            let mut chosen: Option<(usize, bool /* was_active */)> = None;
            if activation_weight == MSW_PRIMARY {
                if let Some(r) = g.allocators[allocator].primary {
                    if let Some(i) = Self::index_of(g, r) {
                        chosen = Some((i, true));
                    }
                }
            } else if activation_weight == MSW_SECONDARY {
                if let Some(r) = g.allocators[allocator].secondary {
                    if let Some(i) = Self::index_of(g, r) {
                        chosen = Some((i, true));
                    }
                }
            }
            let (idx, was_active) = match chosen {
                Some(c) => c,
                None => match Self::find_valid_locked(
                    g,
                    my_vd,
                    activation_weight,
                    prior_dvas,
                    asize,
                    &mut tried,
                ) {
                    Some(c) => c,
                    None => break,
                },
            };
            tried.push(g.metaslabs[idx].region);

            // C `metaslab.c:5119`: it went inactive since we chose it → re-select.
            if was_active && !Self::is_active(g, idx) {
                continue;
            }
            // C `metaslab.c:5149`: a CLAIM metaslab while allocating P/S.
            if Self::weight_bit(g, idx, MSW_CLAIM) && activation_weight != MSW_CLAIM {
                let w = {
                    let mut st = g.metaslabs[idx].inner.lock();
                    Metaslab::recompute_weight(&mut st);
                    st.weight
                };
                Self::passivate(g, idx, w & !MSW_CLAIM);
                continue;
            }

            let status = Self::activate(g, idx, allocator as i32, activation_weight);
            let activated = match status {
                ActivateStatus::Activated => true,
                ActivateStatus::Stealed => false,
                ActivateStatus::NoSpace => continue, // C: `continue` on ENOSPC
            };

            // C `metaslab.c:5196`: still can't hold the request → passivate, retry.
            if !Self::should_allocate(g, idx, asize) {
                Self::on_fail(g, idx, activated);
                continue;
            }

            if let Some(off) = Self::block_alloc(g, idx, asize) {
                if activated {
                    Self::segment_may_passivate(g, idx);
                }
                let charged = g.metaslabs[idx].charged_bytes(asize);
                g.free_space = g.free_space.saturating_sub(charged);
                g.alloc_space += charged;
                return Some(off);
            }

            // Allocation failed from this metaslab → passivate + retry
            // (C `metaslab.c:5243-5292`).
            Self::on_fail(g, idx, activated);
        }
        None
    }

    /// The index of the metaslab with region `region`, or `None`.
    fn index_of(g: &MgInner, region: u64) -> Option<usize> {
        g.metaslabs.iter().position(|m| m.region == region)
    }

    /// The region containing vdev byte `offset` in this group (for
    /// `metaslab_is_unique`), or `None` if no metaslab covers it.
    fn region_of(g: &MgInner, offset: u64) -> Option<u64> {
        g.metaslabs
            .iter()
            .find(|m| m.start <= offset && offset < m.start + m.size)
            .map(|m| m.region)
    }

    fn is_active(g: &MgInner, idx: usize) -> bool {
        Self::weight_bit(g, idx, MSW_ACTIVE_MASK)
    }

    fn weight_bit(g: &MgInner, idx: usize, bit: u64) -> bool {
        g.metaslabs[idx].inner.lock().weight & bit != 0
    }

    /// C `metaslab_should_allocate` (loaded fast path): the metaslab's largest
    /// free run must hold the request.
    fn should_allocate(g: &MgInner, idx: usize, asize: u64) -> bool {
        g.metaslabs[idx].largest_allocatable() >= asize
    }

    /// C `metaslab_block_alloc` → `metaslab_df_alloc` (the dynamic-fit picker).
    fn block_alloc(g: &MgInner, idx: usize, asize: u64) -> Option<u64> {
        g.metaslabs[idx].alloc(asize)
    }

    /// C `find_valid_metaslab` (`metaslab.c:4912`): the first metaslab in
    /// comparator order that holds the request and satisfies the role's
    /// uniqueness rule, skipping metaslabs already examined this call.
    fn find_valid_locked(
        g: &mut MgInner,
        my_vd: Option<u64>,
        activation_weight: u64,
        prior_dvas: &[(u64, u64)],
        asize: u64,
        tried: &mut Vec<u64>,
    ) -> Option<(usize, bool /* was_active */)> {
        // Comparator order (C `metaslab_compare`, `metaslab.c:931`): class
        // ascending (inactive → primary → secondary), weight descending, start
        // ascending.
        // C `find_valid_metaslab` (metaslab.c:4912) walks a **pre-ordered**
        // AVL tree with `avl_find` + a forward `AVL_NEXT` scan — it does NOT
        // sort per call. The Rust port's `order.sort_unstable_by(...)` (and
        // the `sort_by_key` swap) sorted an array sized by the pool's
        // metaslab count (128 for a 64 GiB leg, 512 for an 8 TiB leg) using
        // a **recursive** quicksort — a 16 KiB kworker stack overflow
        // (2026-12-15 bluescreen, `find_valid_locked` → `quicksort` →
        // `median3_rec` → `sort4_stable`, CR2 == RSP). Rust's stable and
        // unstable sorts both recurse (limit-bounded), so swapping the
        // algorithm does not fix it; the faithful C behavior is to select
        // the minimum candidate by a flat scan, with no sort and no heap.
        //
        // The comparator order (C `metaslab_compare`, metaslab.c:931) is a
        // lexicographic minimum over `(class ↑, weight ↓, start ↑)`, with the
        // index as the final tiebreak (a deterministic total order — matching
        // the C tree's distinct-keyed, per-index walk). We walk the
        // metaslabs in that order by repeatedly selecting the current best
        // among the un-tried set — O(n²) time but **flat on the stack** (no
        // sort, no heap, no recursion). n is small (≤ 512 for an 8 TiB leg),
        // so the cost is negligible against the I/O this allocation performs.
        let n = g.metaslabs.len();
        // Pre-compute the comparator key for every metaslab (one pass,
        // locking + dropping each inner lock in turn — the same pattern the
        // pre-sort version used, so the observable locking order is
        // unchanged). Then do a single linear scan over all indices,
        // picking the smallest key (ties broken by index), and apply the
        // same per-candidate rules (tried-skip, should_allocate,
        // PRIMARY/active shortcut, SECONDARY/CLAIM uniqueness) to each
        // candidate in best→worst order.
        //
        // `keys` is heap-allocated (Vec) so the function's own stack frame
        // stays flat — no recursive sort, no sort-internal heap, no
        // recursion. The key tuple is 16 bytes each (u8 + 3 u64, padded),
        // so for n = 512 (the 8 TiB leg worst case) the heap vec is ~8 KiB
        // and the frame is tens of bytes. This matches C's `avl_find` +
        // `AVL_NEXT` linear scan over a pre-ordered tree, minus the AVL.
        let keys: Vec<(u8, u64, u64, usize)> = (0..n)
            .map(|i| {
                let st = g.metaslabs[i].inner.lock();
                let class = if st.allocator >= 0 {
                    if st.primary {
                        1
                    } else {
                        2
                    }
                } else {
                    0
                };
                let weight = st.weight;
                drop(st);
                (class, u64::MAX - weight, g.metaslabs[i].start, i)
            })
            .collect();
        // Best→worst order: walk the remaining candidates by repeatedly
        // selecting the smallest key — flat on the stack (no sort, no
        // recursion). Each iteration is O(n) (one min-scan + one retain);
        // n is ≤ 512 (the 8 TiB leg worst case), so at most ~512 × 512
        // comparisons — trivial against the I/O the allocation performs.
        let mut remaining: Vec<usize> = (0..n).collect();
        while let Some(i) = {
            let mut best: Option<usize> = None;
            for &i in &remaining {
                if best.map_or(true, |b| keys[i] < keys[b]) {
                    best = Some(i);
                }
            }
            best
        } {
            remaining.retain(|&x| x != i); // considered now
            let region = g.metaslabs[i].region;
            if tried.contains(&region) {
                continue;
            }
            tried.push(region);
            if !Self::should_allocate(g, i, asize) {
                continue; // C: too small → next candidate
            }
            let was_active = g.metaslabs[i].inner.lock().allocator != -1;
            // C `metaslab.c:4954`: PRIMARY (first allocation on this top) or an
            // already-active metaslab (we're stealing one) needs no uniqueness.
            if activation_weight == MSW_PRIMARY || was_active {
                return Some((i, was_active));
            }
            // C `metaslab.c:4957-4964`: SECONDARY / CLAIM on an inactive metaslab
            // must be unique versus every earlier copy on this top.
            let unique = prior_dvas.iter().all(|&(vd, off)| {
                if Some(vd) != my_vd {
                    return true; // different top
                }
                match Self::region_of(g, off) {
                    Some(r) => r != g.metaslabs[i].region,
                    None => true,
                }
            });
            if unique {
                return Some((i, was_active));
            }
        }
        None
    }

    /// C `metaslab_activate` + `metaslab_activate_allocator`
    /// (`metaslab.c:3590` / `3549`), single-threaded.
    fn activate(
        g: &mut MgInner,
        idx: usize,
        allocator: i32,
        activation_weight: u64,
    ) -> ActivateStatus {
        // `metaslab_activate`: already active? C returns 0 here (use as-is;
        // `activated = true`) — whether for us or another allocator.
        {
            let st = g.metaslabs[idx].inner.lock();
            if st.weight & MSW_ACTIVE_MASK != 0 {
                return ActivateStatus::Activated;
            }
            if st.weight == 0 {
                return ActivateStatus::NoSpace;
            }
        }
        // CLAIM: no allocator slot (C keeps `ms_allocator == -1`); just flag it.
        if activation_weight == MSW_CLAIM {
            let mut st = g.metaslabs[idx].inner.lock();
            st.claim = true;
            st.allocator = -1;
            st.primary = false;
            st.activation_weight = st.weight;
            st.weight |= MSW_CLAIM;
            return ActivateStatus::Activated;
        }
        // PRIMARY / SECONDARY: bind the allocator's slot (free in the single-
        // threaded model; a taken slot is C `EEXIST` → use as-is).
        let want_primary = activation_weight == MSW_PRIMARY;
        {
            let slots = &mut g.allocators[allocator as usize];
            let slot = if want_primary {
                &mut slots.primary
            } else {
                &mut slots.secondary
            };
            if slot.is_some() {
                return ActivateStatus::Stealed;
            }
            *slot = Some(g.metaslabs[idx].region);
        }
        {
            let mut st = g.metaslabs[idx].inner.lock();
            st.allocator = allocator;
            st.primary = want_primary;
            st.claim = false;
            st.activation_weight = st.weight;
            st.weight |= activation_weight;
        }
        ActivateStatus::Activated
    }

    /// C `metaslab_passivate` + `metaslab_passivate_allocator`
    /// (`metaslab.c:3700` / `3668`): clear the owning slot, drop the activation
    /// mask, and re-sort by the (non-active) weight.
    fn passivate(g: &mut MgInner, idx: usize, new_weight: u64) {
        let (owner, was_primary) = {
            let st = g.metaslabs[idx].inner.lock();
            (st.allocator, st.primary)
        };
        if owner >= 0 {
            let slots = &mut g.allocators[owner as usize];
            if was_primary {
                slots.primary = None;
            } else {
                slots.secondary = None;
            }
        }
        let mut st = g.metaslabs[idx].inner.lock();
        st.allocator = -1;
        st.primary = false;
        st.claim = false;
        st.activation_weight = 0;
        st.weight = new_weight & !MSW_ACTIVE_MASK;
    }

    /// C `metaslab_segment_may_passivate` (`metaslab.c:3732`): proactively
    /// passivate once the largest free run's bucket has fallen this far below
    /// the bucket at activation, unless one run still dominates the free space
    /// (the 15/16 rule).
    fn segment_may_passivate(g: &mut MgInner, idx: usize) {
        let activation_idx = {
            let st = g.metaslabs[idx].inner.lock();
            (st.activation_weight >> 54) & 0x3F
        };
        // 15/16 rule: a single dominant free run → not fragmented → keep it.
        let (largest, total) = {
            let st = g.metaslabs[idx].inner.lock();
            let unit = if st.map.shift() == 0 {
                1
            } else {
                1 << st.map.shift()
            };
            (
                Metaslab::largest_free_run_bytes(&st.map),
                st.map.free_space() * unit,
            )
        };
        if largest > total * 15 / 16 {
            return;
        }
        let current_idx = {
            let mut st = g.metaslabs[idx].inner.lock();
            Metaslab::recompute_weight(&mut st);
            (st.weight >> 54) & 0x3F
        };
        if current_idx <= activation_idx.saturating_sub(METASLAB_SWITCH_THRESHOLD) {
            let w = {
                let st = g.metaslabs[idx].inner.lock();
                st.weight & !MSW_ACTIVE_MASK
            };
            Self::passivate(g, idx, w);
        }
    }

    /// C `metaslab_group_alloc`'s `next:` bookkeeping (`metaslab.c:5262-5281`):
    /// recompute the weight; passivate (clear the slot) if we activated it,
    /// otherwise keep the active mask (we used another allocator's metaslab).
    fn on_fail(g: &mut MgInner, idx: usize, activated: bool) {
        let new_weight = {
            let mut st = g.metaslabs[idx].inner.lock();
            Metaslab::recompute_weight(&mut st);
            st.weight
        };
        if activated {
            Self::passivate(g, idx, new_weight);
        }
        // else: recompute_weight already preserved the active mask — no change.
    }
}

/// The metaslab geometry derived from the vdev label config
/// (`metaslab_shift`, `asize`) — shared by [`MetaslabGroup::from_geometry`]
/// and [`MetaslabGroup::decode_from_array`].
struct Geometry {
    ms_shift: u64,
    data_start: u64,
    asize: u64,
    /// dRAID group-width row in **bytes** (`groupwidth << ashift`), `0` for a
    /// non-dRAID top. When non-zero, each metaslab's boundaries are rounded to
    /// this row — the C `vdev_draid_metaslab_init` contract (see
    /// [`Self::metaslab`]).
    draid_row: u64,
}

impl Geometry {
    /// The C `vdev_draid_get_astart`: the next row-aligned (to `draid_row`)
    /// offset usable as a metaslab start; a no-op for a non-dRAID top
    /// (`draid_row == 0`).
    fn astart(&self, raw: u64) -> u64 {
        let row = self.draid_row;
        if row == 0 {
            return raw;
        }
        raw.div_ceil(row) * row
    }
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

    /// `(start, size)` in bytes for metaslab `m`.
    ///
    /// Non-dRAID tops (C `metaslab_init`): `ms_start = id << ms_shift`,
    /// `ms_size = 1 << ms_shift`, clamped to the data span.
    ///
    /// dRAID tops additionally apply the C `vdev_draid_metaslab_init`
    /// contract (vdev_draid.c:1648): round the metaslab's start **up** to the
    /// group-width row (`groupwidth << ashift`) and shrink its size to a whole
    /// multiple of that row. C's `vdev_draid_get_astart` +
    /// `asize = ((ms_size - (astart - raw_start)) / row) * row`. The rounding
    /// is a **no-op** for a parity-1 dRAID whose row divides the metaslab size
    /// (e.g. a 2 GiB metaslab with row `4<<9 = 0x800`) but **shifts** the
    /// boundaries for parity-2 (row `6<<9 = 0xC00` does not divide 2 GiB) —
    /// exactly why OX's earlier uniform tiling imported cleanly for draid1
    /// but made C panic on draid2 (the space-map relative offsets decoded to
    /// overlapping absolute segments). See F-7.
    fn metaslab(&self, m: u64) -> (u64, u64) {
        let ms_size = self.ms_size();
        let raw_start = self.data_start + m * ms_size;
        if self.draid_row == 0 {
            // Non-dRAID (C `metaslab_init`): uniform, clamped to the data span.
            let data_end = self.data_start + self.asize;
            let size = core::cmp::min(ms_size, data_end.saturating_sub(raw_start));
            return (raw_start, size);
        }
        // dRAID (C `vdev_draid_metaslab_init`): round start up to the row and
        // floor size to a whole multiple of the row. C does **not** clamp the
        // dRAID metaslab size to `asize` (it uses the full `1 << ms_shift`),
        // so we neither — the vdev `asize` is itself a whole number of rows
        // (C `vdev_draid_open` rounds it down), so every metaslab fits.
        let row = self.draid_row;
        let astart = self.astart(raw_start);
        let asize = (ms_size.saturating_sub(astart - raw_start) / row) * row;
        (astart, asize)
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

    #[test]
    fn metaslab_lifecycle_three_chunk_writes_do_not_stall() {
        // Discriminates the parity-lifecycle failure: a 320 KiB file is
        // written in three growing-offset chunks (128 KiB, 128 KiB, 64 KiB).
        // The first write reserves 8 × 16 KiB blocks. Each of the next two
        // must find a free run — with 120 MiB still free, the by-size
        // fallback can't be the problem (the largest free run is huge),
        // so if this stalls the forward `block_picker`'s cursor logic is
        // the cause, not the spacemap or the fallback.
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024); // 64 MiB data region

        // WRITE#1: 128 KiB at file offset 0 → blocks 0..8
        let o1 = mg.alloc(128 * 1024).unwrap();
        assert_eq!(mg.alloc_space(), 128 * 1024);
        // WRITE#2: 128 KiB at file offset 128 KiB → blocks 8..16
        let o2 = mg.alloc(128 * 1024).unwrap();
        assert_eq!(mg.alloc_space(), 256 * 1024);
        assert_ne!(o1, o2, "second write must reserve a distinct block");
        // WRITE#3: 64 KiB at file offset 256 KiB → blocks 16..20
        let o3 = mg.alloc(64 * 1024).unwrap();
        assert_eq!(mg.alloc_space(), 320 * 1024);
        assert_ne!(o1, o3);
        assert_ne!(o2, o3);
        // And we must not have wedged: another 128 KiB must still reserve.
        let _o4 = mg.alloc(128 * 1024).unwrap();
        assert_eq!(mg.alloc_space(), 448 * 1024);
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

    // ── F-7: dRAID group-width metaslab alignment (C `vdev_draid_metaslab_init`) ──
    //
    // The dRAID metaslab boundaries must match C exactly (box-safe evidence,
    // 2026-12-31): a C-built draid2 pool (`zdb -mm`) shows non-uniform offsets
    // `0, 0x80000400, 0x100000800, 0x180000000, ...` while a C-built draid1 pool
    // is uniform `0, 0x80000000, 0x100000000, ...`. The difference is the
    // group-width row rounding: draid2 row `6<<9 = 0xC00` does not divide a 2 GiB
    // metaslab so the start shifts up (roundup to 0x400/0x800 pattern), while
    // draid1 row `4<<9 = 0x800` does, making it a no-op. OX previously wrote
    // uniform boundaries for both, so C's `zpool import` of an OX draid2 pool
    // panicked in `zfs_range_tree_add_impl` (the space-map relative offsets
    // decoded to overlapping absolute segments).

    #[test]
    fn draid2_metaslab_boundaries_match_c() {
        // C draid2: 4 data + 2 parity, ashift 9, ms_shift 31, asize 0x5fee000000
        // (the real pool `s2` / `c_s2` geometry).
        const DRAID_A_SHIFT: u64 = 9;
        const DRAID_MS_SHIFT: u64 = 31;
        const DRAID_ASIZE: u64 = 412014870528; // 0x5fee000000 — the real d2 pool asize
        let row = (4u64 + 2) << DRAID_A_SHIFT; // groupwidth 6 * 512 = 0xC00
        let mg = MetaslabGroup::from_geometry_row(None, DRAID_A_SHIFT, DRAID_MS_SHIFT, 0, DRAID_ASIZE, row).unwrap();
        let bounds = mg.metaslab_bounds();
        // Exactly the C zdb -mm offsets (box-safe, 2026-12-31):
        let expected_starts: Vec<u64> = vec![
            0x0,         // ms0
            0x80000400,  // ms1  (roundup 0x80000000 to 0xC00 boundary = +0x400)
            0x100000800, // ms2  (roundup 0x100000000 to 0xC00 = +0x800)
            0x180000000, // ms3  (0x180000000 % 0xC00 == 0 → unchanged)
            0x200000400, // ms4  (roundup 0x200000000 to 0xC00 = +0x400)
            0x280000800, // ms5  (roundup 0x280000000 to 0xC00 = +0x800)
            0x300000000, // ms6  (0x300000000 % 0xC00 == 0 → unchanged)
        ];
        for (i, exp) in expected_starts.iter().enumerate() {
            assert_eq!(bounds[i].0, *exp, "metaslab {i} start mismatch: got {:x}, expected {:x}", bounds[i].0, exp);
        }
        // Sizes: C's `vdev_draid_metaslab_init` does `asize = ((1<<ms_shift - offset_in) / row) * row`.
        // For ms1: (0x80000000 - 0x400) / 0xC00 * 0xC00 = 0x7ffff800
        assert_eq!(bounds[1].1, 0x7ffff800, "metaslab 1 size mismatch");
        // The row is a whole multiple of `asize` (C `vdev_draid_open` rounds
        // asize to a whole number of rows), so every metaslab's end is within
        // the data span.
        for (start, size, _) in &bounds {
            assert_eq!(size % row, 0, "metaslab size {size:#x} not a multiple of row {row:#x}");
        }
    }

    #[test]
    fn draid1_metaslab_boundaries_uniform() {
        // C draid1: 3 data + 1 parity, ashift 9, ms_shift 31.
        // Row = (3+1)<<9 = 0x800, which divides 2GiB, so the boundaries are
        // uniform — matching C's draid1 pool (which imports cleanly).
        const DRAID_A_SHIFT: u64 = 9;
        const DRAID_MS_SHIFT: u64 = 31;
        const DRAID_ASIZE: u64 = 412014870528;
        let row = (3u64 + 1) << DRAID_A_SHIFT; // 0x800
        let mg = MetaslabGroup::from_geometry_row(None, DRAID_A_SHIFT, DRAID_MS_SHIFT, 0, DRAID_ASIZE, row).unwrap();
        let bounds = mg.metaslab_bounds();
        for i in 0..bounds.len() {
            let expected = (i as u64) << DRAID_MS_SHIFT;
            assert_eq!(bounds[i].0, expected, "metaslab {i} start mismatch (draid1 should be uniform)");
        }
    }

    #[test]
    fn non_draid_metaslab_boundaries_uniform() {
        // Non-dRAID: row_bytes = 0 → `Geometry::astart` is a no-op → uniform
        // `m << ms_shift` boundaries (the pre-F-7 behavior, unchanged).
        const DRAID_A_SHIFT: u64 = 9;
        const DRAID_MS_SHIFT: u64 = 31;
        const DRAID_ASIZE: u64 = 412014870528;
        let mg = MetaslabGroup::from_geometry(None, DRAID_A_SHIFT, DRAID_MS_SHIFT, 0, DRAID_ASIZE).unwrap();
        let bounds = mg.metaslab_bounds();
        for i in 0..bounds.len() {
            let expected = (i as u64) << DRAID_MS_SHIFT;
            assert_eq!(bounds[i].0, expected, "metaslab {i} start mismatch (non-draid should be uniform)");
        }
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
        // The space-map state round-tripped identically (counters above). The
        // next allocation then diverges *by design* (`metaslab_group_alloc`):
        // the live pool still holds its sticky primary binding (in-memory state,
        // `metaslab.c:5058-5087`) and keeps packing ms0 at its next free unit,
        // while a re-imported pool starts with no allocator binding — its
        // `find_valid_metaslab` walk (`metaslab.c:931`) sees ms0 as
        // partially-used (weight below the fresh metaslabs') and anchors ms1.
        assert_eq!(mg.alloc(4096).unwrap(), a + 8192);
        assert_eq!(mg2.alloc(4096).unwrap(), DATA_START + MS_SIZE);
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

    // ── Component 3: per-copy (PRIMARY / SECONDARY / CLAIM) selection ──────

    /// Map a vdev byte offset to the owning metaslab region of a
    /// [`MetaslabGroup::from_geometry`] group (metaslab `m` spans
    /// `[data_start + m·ms_size, data_start + (m+1)·ms_size)`).
    fn region_of_offset(offset: u64, data_start: u64, ms_size: u64) -> u64 {
        (offset - data_start) / ms_size
    }

    #[test]
    fn alloc_dva_spreads_a_triplicated_block_across_metaslabs() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18; // 256 KiB metaslabs
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 3 * MS_SIZE)
            .unwrap();
        assert_eq!(mg.num_metaslabs(), 3);

        // One triplicated block laid out per-copy (C `metaslab_alloc_dva_range`):
        // copy 0 PRIMARY, copy 1 SECONDARY, copy 2 CLAIM.
        let d0 = mg.alloc_dva(4096, &[], 0).unwrap();
        let d1 = mg.alloc_dva(4096, &[(0, d0)], 0).unwrap();
        let d2 = mg.alloc_dva(4096, &[(0, d0), (0, d1)], 0).unwrap();

        // Fresh pool: the three copies land in three distinct metaslabs, at
        // the head of each (C `metaslab_group_alloc` demotion + uniqueness).
        assert_eq!(region_of_offset(d0, DATA_START, MS_SIZE), 0);
        assert_eq!(region_of_offset(d1, DATA_START, MS_SIZE), 1);
        assert_eq!(region_of_offset(d2, DATA_START, MS_SIZE), 2);
        assert_eq!(d0, DATA_START);
        assert_eq!(d1, DATA_START + MS_SIZE);
        assert_eq!(d2, DATA_START + 2 * MS_SIZE);
    }

    #[test]
    fn alloc_dva_second_block_reuses_sticky_metaslabs() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18;
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 3 * MS_SIZE)
            .unwrap();

        // Block 1 establishes the sticky primaries/secondaries + the claim metaslab.
        let b1c0 = mg.alloc_dva(4096, &[], 0).unwrap();
        let b1c1 = mg.alloc_dva(4096, &[(0, b1c0)], 0).unwrap();
        let b1c2 = mg.alloc_dva(4096, &[(0, b1c0), (0, b1c1)], 0).unwrap();
        assert_eq!(
            (
                region_of_offset(b1c0, DATA_START, MS_SIZE),
                region_of_offset(b1c1, DATA_START, MS_SIZE),
                region_of_offset(b1c2, DATA_START, MS_SIZE)
            ),
            (0, 1, 2)
        );

        // Block 2 reuses those metaslabs (sticky P/S, and the claim metaslab
        // stays claim-activated so the third copy keeps landing there), each
        // offset packing forward right after block 1's.
        let b2c0 = mg.alloc_dva(4096, &[], 0).unwrap();
        let b2c1 = mg.alloc_dva(4096, &[(0, b2c0)], 0).unwrap();
        let b2c2 = mg.alloc_dva(4096, &[(0, b2c0), (0, b2c1)], 0).unwrap();
        assert_eq!(b2c0, b1c0 + 4096);
        assert_eq!(b2c1, b1c1 + 4096);
        assert_eq!(b2c2, b1c2 + 4096);
    }

    #[test]
    fn alloc_dva_secondary_is_rejected_off_the_primarys_metaslab() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18;
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 2 * MS_SIZE)
            .unwrap();
        assert_eq!(mg.num_metaslabs(), 2);

        // PRIMARY → ms0. SECONDARY must not reuse ms0 (it is non-unique — it
        // already holds copy 0), so it lands in the unique ms1.
        let d0 = mg.alloc_dva(4096, &[], 0).unwrap();
        let d1 = mg.alloc_dva(4096, &[(0, d0)], 0).unwrap();
        assert_eq!(region_of_offset(d0, DATA_START, MS_SIZE), 0);
        assert_eq!(region_of_offset(d1, DATA_START, MS_SIZE), 1);
    }

    #[test]
    fn alloc_dva_claim_reuses_active_metaslab_when_none_unique_left() {
        // With only two metaslabs, a triplicated block's third (CLAIM) copy has
        // no *unique* inactive metaslab. C does not fail this: `find_valid_metaslab`
        // accepts an already-active metaslab *before* the uniqueness check
        // (metaslab.c:4954, the `*was_active` short-circuit), so the claim reuses
        // the active primary rather than returning ENOSPC.
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18;
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 2 * MS_SIZE)
            .unwrap();

        let d0 = mg.alloc_dva(4096, &[], 0).unwrap();
        let d1 = mg.alloc_dva(4096, &[(0, d0)], 0).unwrap();
        let d2 = mg.alloc_dva(4096, &[(0, d0), (0, d1)], 0);

        // The claim succeeds by reusing the active primary (ms0) — not ENOSPC.
        assert_eq!(region_of_offset(d2.unwrap(), DATA_START, MS_SIZE), 0);
        assert_ne!(d2.unwrap(), d0); // a distinct offset from the primary copy
    }

    #[test]
    fn alloc_dva_returns_none_when_no_metaslab_holds_the_request() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18;
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 3 * MS_SIZE)
            .unwrap();

        // A request larger than any single metaslab can never be satisfied
        // (C `metaslab_group_alloc` returns -1 / ENOSPC).
        assert!(mg.alloc_dva(2 * MS_SIZE, &[], 0).is_none());
    }

    #[test]
    fn alloc_dva_passivates_a_sticky_primary_that_cant_hold_the_request() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 16; // 64 KiB metaslabs
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const DATA_START: u64 = 5 * 1024 * 1024;
        let mg = MetaslabGroup::from_geometry(Some(0), A_SHIFT, MS_SHIFT, DATA_START, 2 * MS_SIZE)
            .unwrap();

        // Occupy a sliver of ms0 → it becomes allocator 0's sticky primary.
        let sliver = mg.alloc_dva(4096, &[], 0).unwrap();
        assert_eq!(region_of_offset(sliver, DATA_START, MS_SIZE), 0);

        // A 64 KiB request exceeds ms0's largest free run (60 KiB): the sticky
        // primary is passivated and the block moves to the next metaslab.
        let big = mg.alloc_dva(MS_SIZE, &[], 0).unwrap();
        assert_eq!(region_of_offset(big, DATA_START, MS_SIZE), 1);
    }

    // ── Component 3: the dynamic-fit picker (C `metaslab_df_alloc`) ─────────

    #[test]
    fn metaslab_reuses_a_hole_once_the_forward_run_exhausts() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 20; // 1 MiB = 256 × 4 KiB units
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        const REQ: u64 = 128 * 1024; // 128 KiB = 32 units
        let ms = Metaslab::new_with_shift(None, 0, 0, MS_SIZE, A_SHIFT).unwrap();

        // Two forward requests, then free the first (a hole ahead of the cursor).
        assert_eq!(ms.alloc(REQ).unwrap(), 0);
        assert_eq!(ms.alloc(REQ).unwrap(), REQ);
        ms.free(0, REQ).unwrap();
        // The picker keeps packing forward into the large trailing run...
        let mut off = 2 * REQ;
        for _ in 0..6 {
            assert_eq!(ms.alloc(REQ).unwrap(), off);
            off += REQ;
        }
        // ...until the trailing run is exhausted; the by-size (lowest) fit then
        // reuses the earliest hole — the one freed at the head.
        assert_eq!(ms.alloc(REQ).unwrap(), 0);
        // And the metaslab is now full.
        assert!(ms.alloc(REQ).is_none());
    }

    #[test]
    fn metaslab_low_space_takes_a_by_size_fit_directly() {
        const A_SHIFT: u64 = 12;
        const MS_SHIFT: u64 = 18; // 256 KiB = 64 units
        const MS_SIZE: u64 = 1 << MS_SHIFT;
        let ms = Metaslab::new_with_shift(None, 0, 0, MS_SIZE, A_SHIFT).unwrap();

        // Occupy the front 192 KiB so the largest free run (64 KiB) drops below
        // the 128 KiB forward-search threshold → the picker takes a by-size
        // (lowest) fit directly, leaving the per-alignment cursor untouched.
        assert_eq!(ms.alloc(192 * 1024).unwrap(), 0);
        assert_eq!(ms.alloc(32 * 1024).unwrap(), 192 * 1024);
    }
}
