//! # Layer 4 — `dmu::space`: the persistent space allocator + superblock
//!
//! The MVP data allocator (PLAN §4.2/§4.4): the single durable reservation
//! point the DMU drives allocations through. Where OpenZFS uses the
//! metaslab (Layer 2) for MOS/objset space, the MVP keeps a self-contained
//! **bump + first-fit free-list** allocator over a contiguous data region of
//! the vdev, plus the **pool superblock** — the durable record of the
//! allocator state and the objset registry (`objid → dnode offset`).
//!
//! ## On-disk layout (vdev offsets, bytes)
//!
//! ```text
//! [0]                 superblock — a length-prefixed serialized [`DmuSuperblock`]
//! [DATA_START]        data region start (dnode / data / interior blocks)
//! [..]                dnodes (512 B), data blocks (dblksz), interior blocks
//!                     (2^dn_indblkshift — 128 KiB at the OX default shift 17)
//! [data_end]          end of the data region (= vdev_size)
//! ```
//!
//! All blocks are allocated out of `[data_start, data_end)` at 512-byte
//! granularity (the min block size, `SPA_MINBLOCKSIZE`); a dnode is 512 B, a
//! data block is the object's `dblksz`, an interior block is `2^dn_indblkshift`
//! bytes per dnode (the OX default shift 17 → 128 KiB =
//! `1024 × sizeof(blkptr_t)`; a C-origin dnode at shift 12 → 4 KiB).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc::collections::BTreeMap` for the free list and the
//! registry, plain integers elsewhere. The mutex guarding the live superblock
//! lives on the [`crate::dmu::Dmu`] context, not here (this module is pure
//! state + I/O-free allocation logic).

use core::mem;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::sync::{Arc, Mutex};

use crate::dmu::objset::write_raw;
use crate::dmu::phys::{blkptr_raw_from_bytes, blkptr_raw_to_bytes, DNODES_PER_ARRAY_BLOCK};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::zio::ZioExecutor;

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// The superblock magic ("OXDMU412" in ASCII, little-endian on disk).
pub const DMU_SUPERBLOCK_MAGIC: u64 = 0x323134554D44584F;
/// The superblock format version.
pub const DMU_SUPERBLOCK_VERSION: u64 = 1;
/// The minimum block size (bytes) — allocation granularity (`SPA_MINBLOCKSIZE`).
pub const MIN_BLKSIZE: u64 = 512;
/// The pool's meta objset id (C `dp_mos` — the MOS, always object-set 1:
/// `dsl_pool_create` opens it first). The DMU layer's single definition —
/// the DSL layer aliases it — so the dnode-record rewrite policy (the
/// MOS's records live in the dnode array and are rewritten in place,
/// C `dnode_sync`) can key off the objset id without a DSL import.
pub const DMU_MOS_OBJSET_ID: u64 = 1;
/// A dnode's on-disk size in bytes (`DNODE_MIN_SIZE`).
pub const DNODE_BYTES: u64 = 512;
/// The number of blkptrs an interior block holds at the *minimum* shift
/// (`DN_MIN_INDBLKSHIFT` = 12 → `4096 / 128`); a dnode's actual geometry is
/// its own `dn_indblkshift` (the OX default 17 → 1024).
pub const IND_BLOCKPTRS: u64 = 32;
/// An interior block's size in bytes at the *minimum* shift
/// (`32 × sizeof(blkptr_t)` = 4096).
pub const IND_BLOCKSIZE: u64 = 4096;
/// The maximum indirection levels a dnode's B-tree may have (the C
/// `DNODE_MAX_LEVELS` = 10: top = level 9). A bonus-holding dnode's tail
/// exposes only one top-level slot, so its extent shrinks by one level
/// (see [`crate::dmu::dnode::Dnode::tail_nblkptr`]).
pub const MAX_NLEVELS: u8 = 10;
/// The top-level blkptrs a dnode tail holds (`DN_MAX_NBLKPTR` = 3).
pub const DN_MAX_NBLKPTR: usize = 3;
/// The lower bound of a dnode's interior-block shift (`DN_MIN_INDBLKSHIFT`
/// = 12 → 4 KiB interiors, 32 blkptrs; C `dnode.h`).
pub const DN_MIN_INDBLKSHIFT: u8 = 12;
/// The upper bound of a dnode's interior-block shift (`DN_MAX_INDBLKSHIFT`
/// = 17 → 128 KiB interiors, 1024 blkptrs; C `dnode.h`) — also C's
/// `zfs_default_ibs` (C `dnode.c:83`): every dnode C allocates carries 17
/// unless an explicit shift is passed (`dmu_object_alloc_ibs`).
pub const DN_MAX_INDBLKSHIFT: u8 = 17;
/// The two-level data-block extent a *bonus-less* dnode's tail directly
/// spans at the *minimum* shift (`3 × 32` = 96; a default-shift 17 dnode
/// spans `3 × 1024` = 3072) — the largest object that stays **one interior
/// level** deep (levels 0–1). Objects beyond this promote to level 2 and up
/// (up to [`MAX_NLEVELS`]), so this is a *boundary*, not a hard cap; retained
/// as a named constant for the two-level boundary tests.
pub const MAX_DATA_BLOCKS: u64 = (DN_MAX_NBLKPTR as u64) * IND_BLOCKPTRS;
/// The offset of the superblock within the vdev (fixed).
pub const SUPERBLOCK_OFFSET: u64 = 0;
/// The start of the data region (leaves headroom for the superblock).
pub const DATA_START: u64 = 1 << 20; // 1 MiB

// ─────────────────────────────────────────────────────────────────────
// DmuSpace — the bump + first-fit free-list allocator
// ─────────────────────────────────────────────────────────────────────

/// The persistent block allocator over `[data_start, data_end)` (the MVP
/// stand-in for the metaslab): a bump cursor for fresh allocations plus a
/// first-fit free list (lowest offset first) for reuse of freed blocks.
///
/// All sizes are rounded up to [`MIN_BLKSIZE`]. Offsets are absolute vdev
/// offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmuSpace {
    /// The first allocatable offset.
    pub data_start: u64,
    /// One past the last allocatable offset (exclusive end).
    pub data_end: u64,
    /// The bump cursor: the next fresh offset to hand out.
    pub cursor: u64,
    /// Reusable freed blocks: `offset → size` (ordered by offset, so
    /// first-fit = the lowest offset that fits).
    pub free: BTreeMap<u64, u64>,
}

impl DmuSpace {
    /// A fresh allocator over `[data_start, data_end)`.
    #[must_use]
    pub fn new(data_start: u64, data_end: u64) -> Self {
        Self {
            data_start,
            data_end,
            cursor: data_start,
            free: BTreeMap::new(),
        }
    }

    /// The allocatable region size.
    #[must_use]
    pub const fn capacity(&self) -> u64 {
        self.data_end.saturating_sub(self.data_start)
    }

    /// The bytes currently free (the tail past the cursor + the free holes).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.free.values().sum::<u64>() + self.data_end.saturating_sub(self.cursor)
    }

    /// Allocate `size` bytes (rounded up to [`MIN_BLKSIZE`]) and return the
    /// offset (the C `metaslab_alloc` MVP analog).
    ///
    /// First-fit over the free list (the lowest freed block that fits is
    /// reused, split if it is larger); otherwise the bump cursor advances.
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the region is exhausted; [`Error::InvalidArgument`]
    /// for a zero size or an over-capacity request.
    pub fn alloc(&mut self, size: u64) -> OxideResult<u64> {
        if size == 0 {
            return Err(Error::InvalidArgument);
        }
        let size = round_up(size, MIN_BLKSIZE);
        if size > self.data_end.saturating_sub(self.data_start) {
            return Err(Error::NoSpaceLeft);
        }

        // First-fit: the lowest offset whose free block fits.
        if let Some((&off, &fsz)) = self.free.iter().find(|(_, fsz)| **fsz >= size) {
            // Take the hole out of the free list first; only a split leaves a
            // (smaller) tail entry behind. Leaving the original entry in place
            // on the split path would double-allocate the overlapping region.
            self.free.remove(&off);
            if fsz > size {
                // Split: hand out the front, keep the tail.
                self.free.insert(off + size, fsz - size);
            }
            // A reused offset is below the cursor: also reclaim any
            // contiguous tail so the bump stays honest.
            if off + size <= self.cursor {
                // nothing to do — the cursor already covers it
            } else {
                // The free block was ahead of the cursor (a freed tail):
                // shrink the cursor to the block end if it extended past.
                self.cursor = self.cursor.min(off + size);
            }
            return Ok(off);
        }

        // Bump: hand out the next fresh offset.
        let off = self.cursor;
        if off + size > self.data_end {
            return Err(Error::NoSpaceLeft);
        }
        self.cursor = off + size;
        Ok(off)
    }

    /// Free the block at `offset` of `size` bytes (the C `metaslab_free` MVP
    /// analog). Coalesces with the immediately adjacent free blocks.
    pub fn free(&mut self, offset: u64, size: u64) {
        let size = round_up(size, MIN_BLKSIZE);
        let mut off = offset;
        let mut sz = size;

        // Coalesce with the immediately following free block.
        if let Some(next_sz) = self.free.remove(&off.wrapping_add(sz)) {
            sz += next_sz;
        }
        // Coalesce with the immediately preceding free block.
        if let Some((&prev_off, &prev_sz)) = self.free.iter().rev().find(|(o, _)| **o < off) {
            if prev_off + prev_sz == off {
                self.free.remove(&prev_off);
                off = prev_off;
                sz += prev_sz;
            }
        }
        self.free.insert(off, sz);

        // Keep the cursor from straying into the (now) free region: if the
        // cursor fell inside the merged free block, pull it back to its end.
        if off < self.cursor && self.cursor < off + sz {
            self.cursor = off + sz;
        }
    }

    /// Whether `offset` (of any size) is currently allocated (not in the free
    /// list and below the cursor).
    #[must_use]
    pub fn contains(&self, offset: u64) -> bool {
        offset >= self.data_start && offset < self.cursor && !self.free.contains_key(&offset)
    }
}

/// Round `size` up to a multiple of `gran` (both > 0).
const fn round_up(size: u64, gran: u64) -> u64 {
    (size + gran - 1) / gran * gran
}

// ─────────────────────────────────────────────────────────────────────
// ObjsetRecord — the pool's registry entry for one objset
// ─────────────────────────────────────────────────────────────────────

/// The pool superblock's record for one objset (the durable half of
/// [`crate::dmu::objset::Objset`]): its geometry, its used-space accounting,
/// and the object registry (`objid → dnode offset`).
///
/// The in-memory `Objset` keeps the full state (dnode trees, dirty flags);
/// this record is what survives a close/reopen, so it must capture everything
/// needed to reconstruct the objset's object set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjsetRecord {
    /// The objset's data block size (bytes).
    pub blocksize: u64,
    /// The objset's quota (0 = unbounded).
    pub quota: u64,
    /// The committed used space (bytes: dnodes + data + interior blocks).
    pub used: u64,
    /// The object registry: `objid → dnode offset`.
    pub objects: BTreeMap<u64, u64>,
    /// Object ids already handed out (`next_object` / `next_zoid`) but not
    /// yet materialized (no dnode, absent from `objects`) — e.g. the pre-wired
    /// canonical space-map ids at pool create. These must survive a
    /// close/reopen: `Objset::open` seeds its claim set from here, and a
    /// later `next_object` on the re-opened objset would otherwise re-hand
    /// them (the in-memory-only claim set was lost at open, letting a
    /// dataset's dir/dsobj/childmap collide with the space-map slots).
    pub claimed: BTreeSet<u64>,
}

impl ObjsetRecord {
    /// A fresh record (no objects, no claims).
    #[must_use]
    pub fn new(blocksize: u64) -> Self {
        Self {
            blocksize,
            quota: 0,
            used: 0,
            objects: BTreeMap::new(),
            claimed: BTreeSet::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// SpaSpace — the per-top metaslab-group holder (K7-4)
// ─────────────────────────────────────────────────────────────────────

/// The pool's C-compatible space allocator (K7-4 phase 1): the set of per-top
/// [`crate::metaslab::MetaslabGroup`]s, one per top-level vdev, routed by the
/// DVA's `vdev` field.
///
/// C (`metaslab.c`) allocates and frees through a *metaslab class* that spans
/// one group per top vdev (`mg->mg_vd`), with a rotor (`mca_rotor`) choosing
/// where the next group-order walk starts, and every DVA stamped with the
/// owning top's id (`metaslab.c:5530`). This mirrors that shape: each top's
/// group owns that top's `[0, vdev_asize)` address space, and every alloc/free
/// names the top by its vdev id. A single-top pool is a map of exactly one
/// group (vdev 0) — byte-identical to the pre-K7-4 single group, so this is
/// behavior-neutral for every existing pool.
#[derive(Debug)]
pub struct SpaSpace {
    inner: Mutex<SpaSpaceInner>,
}

#[derive(Debug)]
struct SpaSpaceInner {
    /// The per-top groups, sorted by vdev id (= the top's 0-based child index
    /// in the root, C `spa.c:9189`; *not* the OX vdev-table index, which is
    /// `vdevs[id + 1]` since the root is index 0). `in_rotor` marks the tops
    /// that are part of the pool's **normal-class** allocation rotor (C
    /// `spa_preferred_class`, `spa_misc.c:2138-2180`): a `Special` / `Log`
    /// top belongs to its *own* metaslab class and is **not** in the normal
    /// class, so its group stays present (for routing / freeing a block C
    /// placed there — the F-1 C-import stays green) but is excluded from the
    /// alloc walk (G-11 Bug 2 — the special top was in the rotor and OX's own
    /// MOS/dataset blocks were triplicated *across* the data and special tops,
    /// double-allocating; C keeps a block's replicas within one class).
    groups: Vec<(u64, Arc<crate::metaslab::MetaslabGroup>, bool)>,
    /// The rotor (C `mca_rotor`): index into `groups` for the next alloc walk.
    rotor: usize,
}

impl SpaSpace {
    /// A single-top space: exactly one group for `vdev` (0 for the one-top
    /// pools phase 1 covers). The legacy entry point
    /// ([`DmuSuperblock::set_c_space`]) wraps the pool's single group here.
    pub fn new_single(vdev: u64, group: Arc<crate::metaslab::MetaslabGroup>) -> Arc<Self> {
        let mut groups = alloc::vec::Vec::with_capacity(1);
        groups.push((vdev, group, true)); // a single top is a normal-class top
        Arc::new(Self {
            inner: Mutex::new(SpaSpaceInner { groups, rotor: 0 }),
        })
    }

    /// Add a top's group (inserted in vdev-id order) so it enters the rotor —
    /// the `zpool add`'d top becomes allocatable. `in_rotor == false` adds a
    /// group that is present (routable / freeable) but excluded from the
    /// normal-class alloc walk (a `Special` / `Log` top — C
    /// `spa_preferred_class`).
    pub fn add_group(
        &self,
        vdev: u64,
        group: Arc<crate::metaslab::MetaslabGroup>,
        in_rotor: bool,
    ) {
        let mut st = self.inner.lock();
        let pos = st.groups.partition_point(|(id, _, _)| *id < vdev);
        st.groups.insert(pos, (vdev, group, in_rotor));
    }

    /// Mark `vdev`'s group as **not** in the normal-class allocation rotor (a
    /// `Special` / `Log` top: present for routing / freeing, excluded from
    /// alloc — C `spa_preferred_class` keeps it in its own metaslab class).
    pub fn clear_rotor(&self, vdev: u64) {
        let mut st = self.inner.lock();
        if let Some((_, _, r)) = st.groups.iter_mut().find(|(id, _, _)| *id == vdev) {
            *r = false;
        }
    }

    /// Remove a top's group (it exits the rotor and the space accounting) —
    /// the inverse of [`Self::add_group`]: a `zpool remove`'d top's space no
    /// longer belongs to the pool (C `vdev_free` frees the vdev's metaslabs
    /// — its space is neither allocatable nor counted as free). The rotor
    /// stays in range. `false` when the space has no such top.
    pub fn remove_group(&self, vdev: u64) -> bool {
        let mut st = self.inner.lock();
        let before = st.groups.len();
        st.groups.retain(|(id, _, _)| *id != vdev);
        if st.groups.len() != before {
            st.rotor = st.rotor % st.groups.len().max(1);
            true
        } else {
            false
        }
    }

    /// The number of tops in the space.
    #[must_use]
    pub fn count(&self) -> usize {
        self.inner.lock().groups.len()
    }

    /// The group for `vdev`, if this space has that top (C
    /// `vdev_lookup_top`); `None` = a DVA naming a top this pool does not model.
    #[must_use]
    pub fn get(&self, vdev: u64) -> Option<Arc<crate::metaslab::MetaslabGroup>> {
        self.inner
            .lock()
            .groups
            .iter()
            .find(|(id, _, _)| *id == vdev)
            .map(|(_, g, _)| Arc::clone(g))
    }

    /// The first (lowest vdev id) group — the single group a phase-1 single-top
    /// pool carries (used by the per-group space-map sync and the pool-space
    /// accounting that predate per-top routing).
    #[must_use]
    pub fn first(&self) -> Option<Arc<crate::metaslab::MetaslabGroup>> {
        self.inner.lock().groups.first().map(|(_, g, _)| Arc::clone(g))
    }

    /// The free space across all tops (C: pool free = Σ tops' free).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.inner
            .lock()
            .groups
            .iter()
            .map(|(_, g, _)| g.free_space())
            .sum()
    }

    /// The allocated space across all tops.
    #[must_use]
    pub fn alloc_space(&self) -> u64 {
        self.inner
            .lock()
            .groups
            .iter()
            .map(|(_, g, _)| g.alloc_space())
            .sum()
    }

    /// The bytes an `asize`-byte reservation charges (the first group's unit
    /// rounding — all tops of a pool share the ashift in practice).
    #[must_use]
    pub fn charged_bytes(&self, asize: u64) -> u64 {
        match self.inner.lock().groups.first() {
            Some((_, g, _)) => g.charged_bytes(asize),
            None => asize,
        }
    }

    /// Allocate `asize` bytes, routing across the tops by the rotor (C
    /// `metaslab_alloc` class walk), returning `(vdev, offset)` for the top that
    /// satisfied it. `None` when no top has a contiguous free region of that
    /// size.
    /// The rotor-eligible groups in vdev-id order (those in the pool's
    /// normal-class rotor — `in_rotor == true`). A `Special` / `Log` top's
    /// group is present (for routing / freeing) but **not** in this set: C's
    /// `spa_preferred_class` keeps it in its own metaslab class, so the pool's
    /// own MOS/dataset (normal-class) blocks must never allocate onto it.
    #[must_use]
    fn rotor_groups(st: &SpaSpaceInner) -> alloc::vec::Vec<(usize, u64)> {
        let mut out = alloc::vec::Vec::new();
        for (i, &(id, _, in_rotor)) in st.groups.iter().enumerate() {
            if in_rotor {
                out.push((i, id));
            }
        }
        out
    }

    pub fn alloc(&self, asize: u64) -> Option<(u64, u64)> {
        let mut st = self.inner.lock();
        // The rotor spans the rotor-eligible groups (the normal class); a
        // special / log top is present but excluded (G-11 Bug 2).
        let rg = Self::rotor_groups(&st);
        let n = rg.len();
        if n == 0 {
            return None;
        }
        // Walk starting at the rotor (index into `rg`); on success advance the
        // rotor past the group that served it (C `mca_rotor`), wrapping.
        for step in 0..n {
            let (gi, vdev) = rg[(st.rotor % n + step) % n];
            let off = st.groups[gi].1.alloc(asize);
            if let Some(off) = off {
                st.rotor = (st.rotor % n + 1) % n;
                return Some((vdev, off));
            }
        }
        None
    }

    /// Allocate one DVA — a single copy of a ditto block — of `asize` bytes,
    /// with the C per-copy (PRIMARY / SECONDARY / CLAIM) metaslab selection:
    /// `prior_dvas` are this block's already-placed earlier copies as
    /// `(vdev, offset)` (`metaslab.c:5020-5030` demotion + `metaslab.c:4704`
    /// uniqueness), and `allocator` the C `spa_select_allocator` index (the
    /// DMU supplies `0`). Returns `(vdev, offset)` for the top that satisfied
    /// it, or `None` when no top can satisfy the copy (C `ENOSPC`).
    ///
    /// C `metaslab_alloc_dva_range` (`metaslab.c:5431`): for copy `d > 0` the
    /// rotor walk resumes at the group *after* the one that owns copy `d-1`
    /// (`vdev_get_mg(vd, mc)->mg_next`) — that is what spreads ditto across
    /// distinct tops in the multi-top case.
    pub fn alloc_dva(
        &self,
        asize: u64,
        prior_dvas: &[(u64, u64)],
        allocator: u32,
    ) -> Option<(u64, u64)> {
        let mut st = self.inner.lock();
        // The rotor-eligible groups (the normal class). A special / log top is
        // present for routing/free but never an alloc target — C keeps a block's
        // ditto replicas within one class, so spreading them onto the special
        // top (the old cross-top spread) is the G-11 Bug 2 double-allocation.
        let rg = Self::rotor_groups(&st);
        let n = rg.len();
        if n == 0 {
            return None;
        }
        let start = match prior_dvas.last() {
            Some(&(prev, _)) => match rg.iter().position(|&(i, id)| id == prev) {
                Some(p) => (p + 1) % n, // C `mg_next`
                None => st.rotor % n,
            },
            None => st.rotor % n,
        };
        for step in 0..n {
            let (gi, vdev) = rg[(start + step) % n];
            let off = st.groups[gi].1.alloc_dva(asize, prior_dvas, allocator);
            if let Some(off) = off {
                st.rotor = (st.rotor % n + 1) % n;
                return Some((vdev, off));
            }
        }
        None
    }

    /// Free `size` bytes at `offset` on top `vdev` (C `metaslab_free_dva` →
    /// `vdev_lookup_top` → `metaslab_free_impl(vd, ...)`).
    ///
    /// **C parity:** a region the top's map already has free is a no-op
    /// success (C `metaslab_free_impl`'s `metaslab_map_unallocated`
    /// early return) — it does not fail the sync.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the space has no top `vdev`.
    pub fn free(&self, vdev: u64, offset: u64, size: u64) -> OxideResult<()> {
        let st = self.inner.lock();
        let group = st
            .groups
            .iter()
            .find(|(id, _, _)| *id == vdev)
            .map(|(_, g, _)| g)
            .ok_or_else(|| Error::Corrupt)?;
        match group.free(offset, size) {
            Ok(()) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// DmuSuperblock — the durable pool state
// ─────────────────────────────────────────────────────────────────────

/// The durable pool state (the MVP superblock): the space allocator, the
/// objset registry, and the next-objset-id counter. This is the single
/// structure serialized to / deserialized from the vdev at
/// [`SUPERBLOCK_OFFSET`] — the crash-consistency commit point the DMU
/// commits through (PLAN §4.4: data → interior → dnode → **superblock**).
///
/// `PartialEq` / `Eq` are not derived: a C-model pool carries a
/// `c_space` group handle, which is not comparable by value.
#[derive(Debug, Clone)]
pub struct DmuSuperblock {
    /// [`DMU_SUPERBLOCK_MAGIC`].
    pub magic: u64,
    /// [`DMU_SUPERBLOCK_VERSION`].
    pub version: u64,
    /// The vdev size the pool was created with.
    pub vdev_size: u64,
    /// The space allocator state.
    pub space: DmuSpace,
    /// The next objset id to hand out.
    pub next_objset_id: u64,
    /// The objset registry: `objset_id → record`.
    pub objsets: BTreeMap<u64, ObjsetRecord>,
    /// The A→B C-dnode-array view (K9 Work Item C, G3.1): for an imported C
    /// pool, `(objset_id, objid) → (the dnode-array block's blkptr, the slot
    /// within it)` — the object's 512-byte record lives *inside* the
    /// (possibly LZ4-compressed) 16 KiB C dnode-array block at that slot, and
    /// [`crate::dmu::objset::Objset`] reads it through the ARC (decompress +
    /// verify) instead of a raw device offset. The key is per-objset: the MOS
    /// and every imported dataset's data objset each carry their own object
    /// ids (object 1 in the MOS and object 1 in a dataset are distinct
    /// records, so a bare objid key would collide them). Empty for a B→A pool
    /// (whose records are raw 512-byte regions addressed by
    /// [`ObjsetRecord::objects`]).
    pub c_views: BTreeMap<(u64, u64), (BlkPtr, u64)>,
    /// The C-compatible space allocator (K9 Work Items D/E/F, K7-4):
    /// the per-top metaslab-group holder whose `alloc` / `free` are routed
    /// through [`Self::alloc_block`] / [`Self::free_block`] / [`Self::free_space`].
    ///
    /// `None` = a legacy (Old-layout) pool, where the [`DmuSpace`] bump
    /// allocator above is the source of truth and the superblock blob at
    /// [`SUPERBLOCK_OFFSET`] is persisted on sync. `Some` = a C-model pool:
    /// space state lives in the per-metaslab space-map objects (not in this
    /// blob, which is *not* persisted — C allocates from offset 0 up), so
    /// every allocator entry point routes to the holder instead of `space`.
    pub c_space: Option<Arc<SpaSpace>>,
    /// The pool top's RAID-Z geometry for psize→asize reservation
    /// ([`Self::alloc_block`] / [`Self::free_block`] route the reservation
    /// through it, C `vdev_psize_to_asize` at the metaslab layer). `None` =
    /// psize is 1:1 with asize (C `vdev_default_asize` for a mirror / single
    /// In-memory only — the durable state is the geometry's own home
    /// (the label config's raidz node).
    pub raidz: Option<crate::vdev::raidz::RaidzScale>,
    /// The number of **ditto replicas** a MOS metadata block is written with
    /// (C `os_copies` = `spa_max_replication(spa)` = `SPA_DVAS_PER_BP` = 3 when
    /// the fork's ditto-blocks feature is enabled; 1 otherwise). Every non-
    /// embedded MOS block (the object graph, the dnode-array / interior /
    /// root layers, the spill block) reserves `mos_copies` distinct allocations
    /// and carries that many DVAs in its blkptr — the C `zp_copies = 3` shape
    /// the O1 L1 diff requires (`selection.rootbp.nv_dva == 3`). Dataset-data
    /// blocks stay single-copy (C `os_copies = 1` for a dataset objset) and do
    /// not use this field. In-memory only (like `c_space` / `raidz`) — never
    /// serialized: it is set at create from the pool's max replication, and a
    /// re-opened pool's replicas are the DVAs its durable blkptrs already
    /// carry. Default 1 (a legacy / OLD-layout pool does not triplicate).
    pub mos_copies: u8,
    /// The in-flight temporary reservations (C `Σ dd_tempreserved`): the
    /// space reserved by assigned-but-uncommitted txs (C
    /// `dsl_dir_tempreserve_space`), not yet charged to the pool. In-memory
    /// only (like `c_space` / `raidz`) — never serialized: a pool opened
    /// after a crash has no in-flight txs.
    pub tempreserved: u64,
    /// RAW dnode homes that are **COW'd working copies** (a C-view record
    /// rewritten to a fresh raw home by [`crate::dmu::objset::Objset`]'s
    /// record sync, keyed `(objset_id, objid)`) — the re-pack's converge+
    /// free must **keep** them (their record is the registry's authoritative
    /// location and [`crate::dmu::objset::Objset::free_object`] returns them
    /// to the allocator on object free; converging them would move the
    /// registry onto the shared array slot, whose bytes the array block owns
    /// — the free would then miss its 512-byte charge or double-free the
    /// slot). In-memory only (like `c_space` / `raidz`) — never
    /// serialized: the set is rebuilt by the record-sync path that COWs.
    pub cow_homes: BTreeSet<(u64, u64)>,
}

/// The lowest object id at or above 1 not in `used` — a hole a freed object
/// left behind — or one past the highest used id when the low range is full.
///
/// C `dmu_object_alloc` hands out ids in this **lowest-free order** (a
/// sparse-block scan over the dnode array), so an imported pool with holes
/// must reuse them before extending past the cursor (G4 — the `max + 1`
/// seed is C-parity only when the low range is contiguous).
pub fn next_free_id(used: &BTreeSet<u64>) -> u64 {
    let mut candidate = 1;
    loop {
        if used.contains(&candidate) {
            candidate = candidate.saturating_add(1);
            // Past the highest used id there is nothing left that can be a
            // hole: the next id is one past it.
            if let Some(max) = used.iter().next_back() {
                if candidate > *max {
                    return max.saturating_add(1);
                }
            } else {
                return candidate;
            }
        } else {
            return candidate;
        }
    }
}

impl DmuSuperblock {
    /// A fresh pool superblock for a vdev of `vdev_size` bytes.
    #[must_use]
    pub fn new(vdev_size: u64) -> Self {
        Self {
            magic: DMU_SUPERBLOCK_MAGIC,
            version: DMU_SUPERBLOCK_VERSION,
            vdev_size,
            space: DmuSpace::new(DATA_START, vdev_size),
            next_objset_id: 1,
            objsets: BTreeMap::new(),
            c_views: BTreeMap::new(),
            c_space: None,
            raidz: None,
            mos_copies: 1,
            tempreserved: 0,
            cow_homes: BTreeSet::new(),
        }
    }

    // -- objset registry --------------------------------------------------

    /// Allocate a fresh objset id (and reserve the slot in the registry).
    pub fn alloc_objset(&mut self) -> u64 {
        let id = self.next_objset_id;
        self.next_objset_id = id.wrapping_add(1);
        id
    }

    /// The record for `objset_id`, if present.
    #[must_use]
    pub fn objset(&self, objset_id: u64) -> Option<&ObjsetRecord> {
        self.objsets.get(&objset_id)
    }

    /// Mutable access to the record for `objset_id`, if present.
    pub fn objset_mut(&mut self, objset_id: u64) -> Option<&mut ObjsetRecord> {
        self.objsets.get_mut(&objset_id)
    }

    // -- space ------------------------------------------------------------

    /// The free space in the pool (bytes).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        if let Some(group) = &self.c_space {
            return group.free_space();
        }
        self.space.free_space()
    }

    /// Allocate `size` bytes (psize) from the pool (see [`DmuSpace::alloc`]).
    ///
    /// The reservation is the block's **asize** (C `vdev_psize_to_asize` at
    /// the metaslab layer, `metaslab.c:5440`): a RAID-Z top's block reserves
    /// its data sectors plus its rows' parity sectors (rounded to the row),
    /// which is what keeps two adjacent blocks from aliasing the same leg
    /// region; any other top reserves psize 1:1 (C `vdev_default_asize`).
    ///
    /// A C-model pool routes to its metaslab group (allocation policy and
    /// unit rounding are the C ones: the lowest contiguous free region of at
    /// least `size` bytes, rounded up to the vdev's `2^ashift` unit); a
    /// legacy pool uses the [`DmuSpace`] bump + first-fit allocator.
    pub fn alloc_block(&mut self, size: u64) -> OxideResult<(u64, u64)> {
        let asize = self.psize_to_asize(size);
        if let Some(space) = &self.c_space {
            space.alloc(asize).ok_or(Error::NoSpaceLeft)
        } else {
            Ok((0, self.space.alloc(asize)?))
        }
    }

    /// Allocate a dnode **home** (a standalone 512-byte record) — the first
    /// top only (vdev 0). The DMU registry names a dnode by its **bare**
    /// offset (`objects` / `cow_homes`), the RAW record sync writes at that
    /// offset on the top-0 fall-through (`write_raw`), and a free returns it
    /// to vdev 0 (`free_block(0, …)`) — a dnode home on a later top would be
    /// unreadable / un-freeable through that bare-offset path. The generic
    /// [`Self::alloc_block`] rotor is for DVA-stamped blocks only.
    pub fn alloc_block_top0(&mut self, size: u64) -> OxideResult<u64> {
        let asize = self.psize_to_asize(size);
        let res = match &self.c_space {
            Some(space) => space
                .first()
                .ok_or(Error::NoSpaceLeft)?
                .alloc(asize)
                .ok_or(Error::NoSpaceLeft),
            None => Ok(self.space.alloc(asize)?),
        };
        crate::recv_dbg!(
            "TRC sb.alloc_block_top0 size={} asize={} -> {:?}",
            size,
            asize,
            res
        );
        res
    }

    /// Free a block (see [`DmuSpace::free`]).
    ///
    /// The freed span is the block's **asize** reservation (C
    /// `metaslab_free` takes the asize the allocation reserved — the same
    /// deterministic [`Self::psize_to_asize`] the allocation used). A
    /// C-model pool routes to its metaslab group (the owning metaslab's
    /// space map marks the region free, unit-rounded); a legacy pool uses the
    /// [`DmuSpace`] free list.
    ///
    /// **C parity:** a region the map already has free is a no-op success
    /// (C `metaslab_free_impl` no-ops it rather than failing the sync) —
    /// the legacy path is idempotent for the same reason.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the C-model pool's group does not cover the
    /// offset (the block is not in this top vdev's address space).
    pub fn free_block(&mut self, vdev: u64, offset: u64, size: u64) -> OxideResult<()> {
        crate::recv_dbg!(
            "TRC sb.free_block vdev={} offset={} size={} asize={}",
            vdev,
            offset,
            size,
            self.psize_to_asize(size)
        );
        let asize = self.psize_to_asize(size);
        self.free_block_asize(vdev, offset, asize)
    }

    /// Free a reservation of `asize` **bytes** at `offset` (vdev) — `asize`
    /// is the already-scaled reservation (the DVA's `asize`, `psize_to_asize`
    /// applied once), NOT a psize to scale again. The [`Self::free_block`]
    /// inverse for a caller that already holds the exact charge: re-running
    /// `psize_to_asize` over it double-scales (frees `psize_to_asize²(stored)`)
    /// and over-returns rows that still hold live blocks — the draid1
    /// tiny-shape promote/destroy clobber (`oxide-draid1-tiny-promote-destroy`).
    pub fn free_block_asize(&mut self, vdev: u64, offset: u64, asize: u64) -> OxideResult<()> {
        if let Some(space) = &self.c_space {
            space.free(vdev, offset, asize)
        } else {
            self.space.free(offset, asize);
            Ok(())
        }
    }

    /// The asize (bytes) a psize (bytes) block reserves in the pool's space
    /// (C `vdev_psize_to_asize`): the RAID-Z scale's reservation when set,
    /// the identity otherwise (C `vdev_default_asize`).
    #[must_use]
    pub fn psize_to_asize(&self, psize: u64) -> u64 {
        match self.raidz {
            Some(scale) => scale.psize_to_asize(psize),
            None => psize,
        }
    }

    /// The bytes the pool's space map actually reserves for an `asize`-byte
    /// reservation: the C-model pool's unit-rounded charge
    /// ([`MetaslabGroup::charged_bytes`]) or, for a legacy pool, the
    /// `asize` rounded up to the [`MIN_BLKSIZE`] granularity its [`DmuSpace`]
    /// allocator charges.
    ///
    /// This is the write budget of an in-place rewrite of a reserved block:
    /// the reservation occupies whole units starting at the (unit-aligned)
    /// block offset, and the allocator never hands any of those bytes out
    /// again, so the rewrite is size-safe up to this budget even when the
    /// block's `asize` field is smaller (C compresses before allocating, so
    /// a C-owned reservation is sized for the block's *then*-stored size,
    /// which grows as the block's contents change — as long as the grown
    /// write still fits the reserved units, rewriting in place is what C
    /// does and charges nothing new).
    #[must_use]
    pub fn reserved_bytes(&self, asize: u64) -> u64 {
        match &self.c_space {
            Some(group) => group.charged_bytes(asize),
            None => (asize + MIN_BLKSIZE - 1) / MIN_BLKSIZE * MIN_BLKSIZE,
        }
    }

    /// Install the C-compatible metaslab group as this pool's space allocator
    /// (K9 Work Item D: B→A creation seeds a fresh all-free group from the
    /// pool geometry; A→B import decodes one from the `metaslab_array`).
    /// From then on, [`Self::alloc_block`] / [`Self::free_block`] /
    /// [`Self::free_space`] route to the group, and the legacy [`DmuSpace`]
    /// (and the superblock blob at [`SUPERBLOCK_OFFSET`]) are inert.
    pub fn set_c_space(&mut self, group: Arc<crate::metaslab::MetaslabGroup>) {
        // A single-top pool wraps its one group as vdev 0 (the one-top pools
        // are all root child 0 — byte-identical to the pre-K7-4 group).
        self.c_space = Some(SpaSpace::new_single(0, group));
    }

    /// Install the C-compatible metaslab groups (one per top vdev) as this
    /// pool's space allocator — the A→B multi-top import (K7-4): each top's
    /// group is decoded from its own `metaslab_array` (C `vd->vdev_ms_array`)
    /// and registered under the top's vdev id (the DVA vdev id C writes — the
    /// top's 0-based label `id`). From then on, [`Self::alloc_block`] /
    /// [`Self::free_block`] / [`Self::free_space`] route across the tops by the
    /// rotor, and a ditto replica naming **any** top is freed / allocated on
    /// that top (the single-group [`Self::set_c_space`] could only model vdev 0).
    ///
    /// `groups` is `(vdev id, group, in_rotor)` in any order (sorted by vdev id
    /// on install so the rotor is deterministic). `in_rotor` marks a top that is
    /// part of the pool's **normal-class** allocation rotor (C
    /// `spa_preferred_class`): a `Special` / `Log` top's group is present (so a
    /// block C placed there is still routable / freeable — the F-1 C-import
    /// stays green) but **not** in the rotor, so the pool's own MOS/dataset
    /// blocks are not allocated onto it (G-11 Bug 2 — the cross-top replica
    /// spread double-allocated). A single-top pool is the one-entry case
    /// (byte-identical to [`Self::set_c_space`]). An empty list is a no-op (no
    /// C-model allocator — a legacy pool).
    pub fn set_c_space_multi(
        &mut self,
        groups: Vec<(u64, Arc<crate::metaslab::MetaslabGroup>, bool)>,
    ) {
        if groups.is_empty() {
            return;
        }
        let mut groups = groups;
        // Vdev ids are unique — total order, unstable avoids the stable path's
        // 4K stack scratch (kernel 16 KiB task stack).
        groups.sort_unstable_by_key(|(id, _, _)| *id);
        let (first_id, first, first_rotor) = groups.remove(0);
        let space = SpaSpace::new_single(first_id, first);
        if !first_rotor {
            space.clear_rotor(first_id);
        }
        for (id, g, rotor) in groups {
            space.add_group(id, g, rotor);
        }
        self.c_space = Some(space);
    }

    /// Remove `vdev`'s group from the C-model allocator — the inverse of the
    /// import's per-top install ([`Self::set_c_space_multi`]): a
    /// `zpool remove`'d top's space leaves the pool (C `vdev_free` frees the
    /// vdev's metaslabs — the space is neither allocatable nor counted as
    /// free), and the space-map sync stops materializing the top's
    /// `metaslab_array` / space maps. `false` when the pool has no C-model
    /// allocator or no such top.
    pub fn remove_c_space_group(&self, vdev: u64) -> bool {
        match &self.c_space {
            Some(space) => space.remove_group(vdev),
            None => false,
        }
    }

    /// Install the pool top's RAID-Z geometry for psize→asize reservation
    /// (`None` = identity, the non-RAID-Z default):
    /// [`Self::alloc_block`] / [`Self::free_block`] then reserve each block's
    /// asize (its data sectors plus its rows' parity sectors) instead of its
    /// raw psize. In-memory only, set at create / import before any DMU
    /// allocation.
    pub fn set_raidz_scale(&mut self, scale: Option<crate::vdev::raidz::RaidzScale>) {
        self.raidz = scale;
    }

    // -- ditto replicas (C `os_copies` / `spa_max_replication`) ----------

    /// The number of ditto replicas a MOS metadata block is written with
    /// (C `os_copies`; see the [`Self::mos_copies`] field).
    #[must_use]
    pub const fn mos_copies(&self) -> u8 {
        self.mos_copies
    }

    /// Set the number of ditto replicas a MOS metadata block is written with
    /// (C `os_copies = spa_max_replication(spa)`, clamped to `1..=3` — the C
    /// `SPA_DVAS_PER_BP` ceiling). Set at create (a C-model pool installs 3,
    /// the fork's ditto-blocks shape) before the first DMU allocation so the
    /// object graph reserves the replicas from the start.
    pub fn set_mos_copies(&mut self, n: u8) {
        self.mos_copies = n.clamp(1, 3);
    }

    /// Allocate `copies` distinct blocks of `size` bytes (psize) and return
    /// their offsets as a `[u64; 3]` (unused slots are zero). The caller writes
    /// identical bytes to every non-zero slot, keeps the offsets for an in-
    /// place re-write, and releases every replica on free. This is the C
    /// `zio_dva_allocate` / `metaslab_alloc(…, ndvas = zp_copies, …)` step: a
    /// triplicated MOS block occupies three separate allocations (each reserving
    /// its own asize), not one.
    ///
    /// **C-model pools** take the C per-copy path
    /// (`metaslab_alloc_range`, `metaslab.c:6001`): copy 0 is PRIMARY, the
    /// first repeat on a top is SECONDARY, the next CLAIM (demotion on the
    /// earlier copies' tops), each picked by the group's sticky /
    /// `find_valid_metaslab` walk with the earlier copies as the uniqueness
    /// reference — so a triplicated block lands on three *distinct*
    /// metaslabs, and a failed copy rolls the earlier ones back
    /// (`metaslab_unalloc_dva`).
    ///
    /// **Offset encoding:** each slot stores `(vdev, offset + 1)` — the
    /// `(0, 0)` slot is the "no replica" sentinel, and the `+1` keeps a real
    /// replica at **offset 0** (C allocates from asize 0 up) distinguishable
    /// from it. Consumers (`arc_write_replicas`, [`Self::free_block_replicas`])
    /// decode with `-1`.
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] when any of the `copies` allocations cannot be
    /// satisfied (C-model pools roll the earlier replicas back; a legacy pool
    /// leaves them allocated — the caller releases them on the error path).
    pub fn alloc_block_replicas(&mut self, size: u64, copies: u8) -> OxideResult<[(u64, u64); 3]> {
        let asize = self.psize_to_asize(size);
        let space = self.c_space.clone();
        let Some(space) = space else {
            // Legacy (Old-layout) pool: the bump + first-fit allocator
            // (behavior unchanged — the earlier replicas stay allocated on a
            // failure; the caller releases them on the error path).
            let mut dvas = [(0u64, 0u64); 3];
            for i in 0..copies.min(3) as usize {
                let off = self.space.alloc(asize)?;
                dvas[i] = (0, off + 1); // offset+1: 0 in a slot means "no replica"
            }
            return Ok(dvas);
        };

        // C-model: per-copy PRIMARY / SECONDARY / CLAIM selection with the
        // C `metaslab_alloc_range` rollback on a failed copy.
        let mut dvas = [(0u64, 0u64); 3];
        let mut prior: Vec<(u64, u64)> = Vec::new();
        for i in 0..copies.min(3) as usize {
            match space.alloc_dva(asize, &prior, 0) {
                Some((vdev, off)) => {
                    dvas[i] = (vdev, off + 1); // offset+1: 0 in a slot means "no replica"
                    prior.push((vdev, off));
                }
                None => {
                    // C `metaslab_alloc_range` (metaslab.c:6032-6041): roll the
                    // already-placed earlier copies back before failing.
                    for &(vdev, off) in prior.iter() {
                        let _ = space.free(vdev, off, asize);
                    }
                    return Err(Error::NoSpaceLeft);
                }
            }
        }
        crate::recv_dbg!(
            "TRC sb.alloc_block_replicas size={} copies={} -> {:?}",
            size,
            copies,
            dvas
        );
        Ok(dvas)
    }

    /// Release every non-zero replica in `offs` (each reserving `size` bytes of
    /// psize), so a block with `N` replicas returns all `N` allocations to the
    /// allocator — the inverse of [`Self::alloc_block_replicas`]. A zero slot is
    /// skipped (the block had fewer than three replicas, e.g. a legacy pool or
    /// a dataset-data block).
    ///
    /// The slots carry the [`Self::alloc_block_replicas`] offset+1 encoding;
    /// each live offset is decoded with `-1` (a replica at offset 0 frees unit 0).
    ///
    /// # Errors
    ///
    /// As [`Self::free_block`]: a replica on a top this pool does not model
    /// (offset outside every group) fails the call; a replica whose region is
    /// already free is a no-op success (C parity).
    pub fn free_block_replicas(&mut self, dvas: &[(u64, u64); 3], size: u64) -> OxideResult<()> {
        for &(vdev, off) in dvas.iter() {
            if off != 0 {
                self.free_block(vdev, off - 1, size)?;
            }
        }
        Ok(())
    }

    // -- in-flight reservations (C `dd_tempreserved`) ---------------------

    /// Reserve `bytes` of the pool's budget for an assigned-but-uncommitted
    /// tx (C `dsl_dir_tempreserve_space`, called from
    /// `dmu_tx_try_assign`): the space stays out of reach of the other txs'
    /// budget checks (C `est_inflight`) until it is released — the reservation
    /// is what makes the pool's budget visible at hold/assign time, not only
    /// when [`Self::alloc_block`] runs at commit.
    pub fn tempreserve(&mut self, bytes: u64) {
        self.tempreserved = self.tempreserved.saturating_add(bytes);
    }

    /// Release a temporary reservation (C `dsl_dir_tempreserve_clear`): on
    /// commit (the space has become the real charge via
    /// [`Self::alloc_block`]) or on abort.
    pub fn unreserve(&mut self, bytes: u64) {
        self.tempreserved = self.tempreserved.saturating_sub(bytes);
    }

    /// The in-flight reserved bytes (C `Σ dd_tempreserved`).
    #[must_use]
    pub const fn tempreserved(&self) -> u64 {
        self.tempreserved
    }

    /// Persist this superblock durably (the crash-consistent commit point the
    /// DMU drives every mutation through).
    ///
    /// A **C-model pool** (`c_space` set) does **not** write the legacy
    /// superblock blob: its space state lives in the per-metaslab space-map
    /// objects, and C allocates from asize 0 up — a blob at
    /// [`SUPERBLOCK_OFFSET`] would clobber C-managed space (every DMU mutation
    /// writes it). So this is a no-op for such a pool. A legacy (Old-layout)
    /// pool writes the serialized blob to [`SUPERBLOCK_OFFSET`], as before.
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure (legacy pools only).
    pub fn persist(&self, txg: Txg, executor: &impl ZioExecutor) -> OxideResult<()> {
        if self.c_space.is_some() {
            return Ok(()); // C-model: the blob must not exist (see above)
        }
        write_raw(SUPERBLOCK_OFFSET, &self.serialize(), txg, executor)
    }

    /// Refresh the stored blkptr for **every** C-view slot in array block
    /// `block_idx` of objset `os_id` to `bp` (keeping each slot's own index).
    ///
    /// The [`DNODES_PER_ARRAY_BLOCK`] slots of a 16 KiB dnode-array block
    /// share one on-disk block and therefore one checksum. Rewriting the
    /// block in place (patching a single slot, then writing the whole block
    /// back through the ARC) moves that checksum; every sibling slot's stored
    /// blkptr must be refreshed to the fresh one, or a later **cache-miss**
    /// read of a sibling verifies the device bytes against the stale
    /// pre-rewrite checksum and fails as corrupt (a cache *hit* masks this,
    /// because the ARC returns the cached bytes without re-verifying).
    pub fn refresh_c_view_block(&mut self, os_id: u64, block_idx: u64, bp: BlkPtr) {
        let lo = block_idx.saturating_mul(DNODES_PER_ARRAY_BLOCK);
        let hi = lo.saturating_add(DNODES_PER_ARRAY_BLOCK);
        // Collect the sibling keys first (the `Vec` avoids mutating `c_views`
        // while iterating it).
        let siblings: alloc::vec::Vec<u64> = self
            .c_views
            .keys()
            .filter(|&&(os, obj)| os == os_id && (lo..hi).contains(&obj))
            .map(|&(_, obj)| obj)
            .collect();
        for obj in siblings {
            if let Some((_, slot)) = self.c_views.get(&(os_id, obj)) {
                self.c_views.insert((os_id, obj), (bp, *slot));
            }
        }
    }

    /// COW a C-view record to a **fresh raw home** (a fresh 512-byte
    /// allocation): write `record` there, move the objset's registry entry to
    /// it, drop the `c_views` slot, and claim the home in
    /// [`Self::cow_homes`] (the re-pack's converge+free keeps it, and
    /// [`crate::dmu::objset::Objset::free_object`] returns it to the
    /// allocator on object free).
    ///
    /// The escape hatch for the in-place C-view rewrite (a record slot
    /// re-patched through its ARC dnode-array block) when the block's
    /// *stored* size has outgrown the units the block's reservation charges
    /// ([`Self::reserved_bytes`]): C compresses before allocating, so a
    /// C-owned reservation is sized for the block's *then*-stored size, which
    /// grows as the block's contents change (worse LZ4) — a write past the
    /// reserved units would spill into adjacent live space (clobbering a
    /// separately allocated record). A standalone 512-byte home always fits
    /// its own reservation, and the re-pack
    /// ([`crate::dsl::DslPool::assemble_mos_root`]) carries the record into
    /// the array with its size-safe reserve/reuse growth path.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full for the record;
    /// - the mapped ZIO error on a write failure.
    pub fn cow_c_view(
        &mut self,
        os_id: u64,
        objid: u64,
        record: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        // The dnode home is a standalone record named by its **bare** offset
        // in the registry (and freed back to vdev 0 — `free_block(0, …)`),
        // so it must live on the first top: a rotor pick on a later top would
        // leave the record unreadable / un-freeable through the RAW path.
        let fresh = self.alloc_block_top0(DNODE_BYTES)?;
        crate::recv_dbg!(
            "TRC sb.cow_c_view os={} obj={} fresh_home={}",
            os_id,
            objid,
            fresh
        );
        write_raw(fresh, record, txg, executor)?;
        self.objset_mut(os_id)
            .expect("objset record present")
            .objects
            .insert(objid, fresh);
        self.c_views.remove(&(os_id, objid));
        self.cow_homes.insert((os_id, objid));
        Ok(())
    }

    // -- serialization ----------------------------------------------------

    /// Serialize to a little-endian byte blob (the on-disk superblock body).
    pub fn serialize(&self) -> alloc::vec::Vec<u8> {
        let mut v: alloc::vec::Vec<u8> =
            alloc::vec::Vec::with_capacity(64 + (self.space.free.len() + self.objsets.len()) * 40);
        v.extend_from_slice(&self.magic.to_le_bytes());
        v.extend_from_slice(&self.version.to_le_bytes());
        v.extend_from_slice(&self.vdev_size.to_le_bytes());
        // space
        v.extend_from_slice(&self.space.data_start.to_le_bytes());
        v.extend_from_slice(&self.space.data_end.to_le_bytes());
        v.extend_from_slice(&self.space.cursor.to_le_bytes());
        v.extend_from_slice(&(self.space.free.len() as u32).to_le_bytes());
        for (&off, &sz) in &self.space.free {
            v.extend_from_slice(&off.to_le_bytes());
            v.extend_from_slice(&sz.to_le_bytes());
        }
        v.extend_from_slice(&self.next_objset_id.to_le_bytes());
        v.extend_from_slice(&(self.objsets.len() as u32).to_le_bytes());
        for (&id, rec) in &self.objsets {
            v.extend_from_slice(&id.to_le_bytes());
            v.extend_from_slice(&rec.blocksize.to_le_bytes());
            v.extend_from_slice(&rec.quota.to_le_bytes());
            v.extend_from_slice(&rec.used.to_le_bytes());
            v.extend_from_slice(&(rec.objects.len() as u32).to_le_bytes());
            for (&objid, &dnode_offset) in &rec.objects {
                v.extend_from_slice(&objid.to_le_bytes());
                v.extend_from_slice(&dnode_offset.to_le_bytes());
            }
        }
        // The C-dnode-array view (a trailing, self-terminating section: a
        // v1 blob without it deserializes with an empty view — backward-
        // compatible). Zero for a B→A pool, so its on-disk form is unchanged.
        v.extend_from_slice(&(self.c_views.len() as u32).to_le_bytes());
        for (&(os_id, objid), (bp, slot)) in &self.c_views {
            v.extend_from_slice(&os_id.to_le_bytes());
            v.extend_from_slice(&objid.to_le_bytes());
            v.extend_from_slice(&slot.to_le_bytes());
            v.extend_from_slice(&blkptr_raw_to_bytes(&bp.to_raw()));
        }
        // The claimed object ids (handed out, not yet materialized — the
        // durable half of the claim set, so a re-opened objset cannot re-hand
        // them): a trailing, self-terminating section, like the C-view one —
        // a blob without it (the old format) deserializes with no claims.
        let mut claims: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
        for (&os_id, rec) in &self.objsets {
            for &objid in &rec.claimed {
                claims.push((os_id, objid));
            }
        }
        v.extend_from_slice(&(claims.len() as u32).to_le_bytes());
        for (os_id, objid) in claims {
            v.extend_from_slice(&os_id.to_le_bytes());
            v.extend_from_slice(&objid.to_le_bytes());
        }
        v
    }

    /// Deserialize from a superblock body (the inverse of [`Self::serialize`]).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a bad magic / version or a truncated blob.
    pub fn deserialize(bytes: &[u8]) -> OxideResult<Self> {
        let mut r = Reader::new(bytes);
        let magic = r.u64()?;
        if magic != DMU_SUPERBLOCK_MAGIC {
            return Err(Error::Corrupt);
        }
        let version = r.u64()?;
        if version != DMU_SUPERBLOCK_VERSION {
            return Err(Error::Corrupt);
        }
        let vdev_size = r.u64()?;

        let data_start = r.u64()?;
        let data_end = r.u64()?;
        let cursor = r.u64()?;
        if cursor < data_start || cursor > data_end {
            return Err(Error::Corrupt);
        }
        let mut free = BTreeMap::new();
        for _ in 0..r.u32()? {
            let off = r.u64()?;
            let sz = r.u64()?;
            free.insert(off, sz);
        }

        let next_objset_id = r.u64()?;
        let mut objsets = BTreeMap::new();
        for _ in 0..r.u32()? {
            let id = r.u64()?;
            let blocksize = r.u64()?;
            let quota = r.u64()?;
            let used = r.u64()?;
            let mut objects = BTreeMap::new();
            for _ in 0..r.u32()? {
                let objid = r.u64()?;
                let dnode_offset = r.u64()?;
                objects.insert(objid, dnode_offset);
            }
            objsets.insert(
                id,
                ObjsetRecord {
                    blocksize,
                    quota,
                    used,
                    objects,
                    claimed: BTreeSet::new(),
                },
            );
        }

        // The C-dnode-array view: present only when the blob carries the
        // trailing section (a v1 blob without it — or the zeroed tail of a
        // 256 KiB device read — yields an empty view).
        let mut c_views = BTreeMap::new();
        if r.pos < r.buf.len() {
            for _ in 0..r.u32()? {
                let os_id = r.u64()?;
                let objid = r.u64()?;
                let slot = r.u64()?;
                let raw = blkptr_raw_from_bytes(r.take(mem::size_of::<BlkPtrRaw>())?);
                c_views.insert((os_id, objid), (BlkPtr::from_raw(raw), slot));
            }
        }

        // The claimed ids: a second trailing section, the same self-terminating
        // pattern — an old-format blob (or its zeroed device tail) yields no
        // claims.
        if r.pos < r.buf.len() {
            for _ in 0..r.u32()? {
                let os_id = r.u64()?;
                let objid = r.u64()?;
                objsets
                    .get_mut(&os_id)
                    .expect("a claimed id names a registered objset")
                    .claimed
                    .insert(objid);
            }
        }

        Ok(Self {
            magic,
            version,
            vdev_size,
            space: DmuSpace {
                data_start,
                data_end,
                cursor,
                free,
            },
            next_objset_id,
            objsets,
            c_views,
            // In-memory only: never serialized (a C-model pool's space state
            // lives in its space-map objects, rebuilt at open — K9 Work Item C).
            c_space: None,
            raidz: None,
            // In-memory only, like `c_space` above — a deserialized pool
            // re-opens single-copy; a caller wanting the fork's triplicated
            // MOS installs it via `set_mos_copies`.
            mos_copies: 1,
            // In-flight reservations never survive a crash (the in-flight txs
            // are gone) — always re-open at zero.
            tempreserved: 0,
            // COW working-copy homes are rebuilt by the record-sync path that
            // creates them — an opened pool starts with none.
            cow_homes: BTreeSet::new(),
        })
    }
}

/// A bounds-checked little-endian reader over a byte slice.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> OxideResult<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(Error::Corrupt);
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u32(&mut self) -> OxideResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> OxideResult<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    const VDEV: u64 = 1 << 24; // 16 MiB

    // -- G4: `next_free_id` (C `dmu_object_alloc` lowest-free scan) --------

    #[test]
    fn next_free_id_of_an_empty_set_is_first() {
        let used: BTreeSet<u64> = BTreeSet::new();
        assert_eq!(next_free_id(&used), 1);
    }

    #[test]
    fn next_free_id_extends_past_a_contiguous_low_range() {
        // No holes: one past the highest used id (the old `max + 1` behavior,
        // still correct when the low range is contiguous).
        let used = BTreeSet::from([1u64, 2, 3, 4, 5]);
        assert_eq!(next_free_id(&used), 6);
    }

    #[test]
    fn next_free_id_reuses_the_lowest_hole() {
        // Objects 1, 2, 4 — a hole at 3 (the G4 scenario: C creates three
        // objects, frees the middle one; the next hand-out is the hole, not
        // `max + 1 == 5`).
        let used = BTreeSet::from([1u64, 2, 4]);
        assert_eq!(next_free_id(&used), 3);
    }

    #[test]
    fn next_free_id_walks_a_gap_below_the_first_used() {
        // A hole below the lowest used id: the low range itself is a hole.
        let used = BTreeSet::from([7u64, 8]);
        assert_eq!(next_free_id(&used), 1);
    }

    #[test]
    fn next_free_id_reuses_the_lowest_of_several_holes() {
        // Holes at 2 and 4: the lowest (2) is handed out first.
        let used = BTreeSet::from([1u64, 3, 5]);
        assert_eq!(next_free_id(&used), 2);
    }

    // -- `fresh_pool_has_expected_geometry` ------------------------------

    #[test]
    fn fresh_pool_has_expected_geometry() {
        let sb = DmuSuperblock::new(VDEV);
        assert_eq!(sb.magic, DMU_SUPERBLOCK_MAGIC);
        assert_eq!(sb.version, DMU_SUPERBLOCK_VERSION);
        assert_eq!(sb.space.data_start, DATA_START);
        assert_eq!(sb.space.data_end, VDEV);
        assert_eq!(sb.space.cursor, DATA_START);
        assert_eq!(sb.space.free_space(), VDEV - DATA_START);
        assert_eq!(sb.objsets.len(), 0);
        assert_eq!(sb.next_objset_id, 1);
    }

    #[test]
    fn alloc_is_lowest_first_and_512_granular() {
        let mut sb = DmuSuperblock::new(VDEV);
        let (_, a) = sb.alloc_block(512).unwrap();
        let (_, b) = sb.alloc_block(100).unwrap(); // rounds to 512
        let (_, c) = sb.alloc_block(4096).unwrap();
        assert_eq!(a, DATA_START);
        assert_eq!(b, DATA_START + 512);
        assert_eq!(c, DATA_START + 1024);
        assert_eq!(
            sb.space.free_space(),
            VDEV - DATA_START - (512 + 512 + 4096)
        );
    }

    #[test]
    fn free_reuses_lowest_freed_block() {
        let mut sb = DmuSuperblock::new(VDEV);
        let (_, a) = sb.alloc_block(512).unwrap();
        let (_, b) = sb.alloc_block(512).unwrap();
        let (_, c) = sb.alloc_block(512).unwrap();
        sb.free_block(0, c, 512).unwrap();
        sb.free_block(0, a, 512).unwrap();
        // Lowest freed (a) is reused before a fresh offset is handed out.
        let (_, d) = sb.alloc_block(512).unwrap();
        assert_eq!(d, a);
        // `b` is untouched, and `c` (freed earlier, higher) is next.
        let (_, e) = sb.alloc_block(512).unwrap();
        assert_eq!(e, c);
        let _ = b;
    }

    #[test]
    fn free_coalesces_adjacent_blocks() {
        let mut sb = DmuSuperblock::new(VDEV);
        let (_, a) = sb.alloc_block(512).unwrap();
        let (_, b) = sb.alloc_block(512).unwrap();
        let _ = sb.alloc_block(512).unwrap();
        sb.free_block(0, a, 512).unwrap();
        sb.free_block(0, b, 512).unwrap();
        // a + b are now one 1024-byte hole.
        assert_eq!(sb.space.free.get(&a), Some(&1024));
        // A 1024-byte request must fit in the coalesced hole.
        let (_, d) = sb.alloc_block(1024).unwrap();
        assert_eq!(d, a);
    }

    #[test]
    fn split_does_not_double_allocate() {
        // Regression: a split must remove the original hole from the free list,
        // leaving only the (smaller) tail. Otherwise the full hole is handed
        // out again and two live allocations overlap the same offset.
        let mut sb = DmuSuperblock::new(VDEV);
        // Carve out a 4096-byte hole (with a live block behind the cursor).
        let (_, hole) = sb.alloc_block(4096).unwrap();
        let _ = sb.alloc_block(512).unwrap();
        sb.free_block(0, hole, 4096).unwrap();
        assert_eq!(sb.space.free.get(&hole), Some(&4096));

        // Split the hole with a 512-byte request: the front is handed out and
        // only the 3584-byte tail may remain as a free entry.
        let (_, front) = sb.alloc_block(512).unwrap();
        assert_eq!(front, hole);
        assert_eq!(
            sb.space.free.get(&hole),
            None,
            "the original hole must be gone after the split"
        );
        assert_eq!(sb.space.free.get(&(hole + 512)), Some(&3584));

        // A 4096-byte request must not overlap the 512-byte allocation.
        let (_, big) = sb.alloc_block(4096).unwrap();
        let big_start = big;
        let big_end = big + 4096;
        let front_end = hole + 512;
        assert!(
            big_start >= hole + 4096 || big_end <= front_end,
            "double allocation: 4096B at {big_start:#x} overlaps the 512B at {hole:#x}"
        );
    }

    #[test]
    fn alloc_fails_with_no_space_left() {
        // A tiny region: 2 KiB of data.
        let mut sb = DmuSuperblock::new(DATA_START + 2048);
        assert_eq!(sb.alloc_block(512), Ok((0, DATA_START)));
        assert_eq!(sb.alloc_block(512), Ok((0, DATA_START + 512)));
        assert_eq!(sb.alloc_block(512), Ok((0, DATA_START + 1024)));
        assert_eq!(sb.alloc_block(512), Ok((0, DATA_START + 1536)));
        assert_eq!(sb.alloc_block(512), Err(Error::NoSpaceLeft));
    }

    #[test]
    fn objset_registry_allocs_ids() {
        let mut sb = DmuSuperblock::new(VDEV);
        let o1 = sb.alloc_objset();
        let o2 = sb.alloc_objset();
        assert_eq!((o1, o2), (1, 2));
        sb.objsets.insert(o1, ObjsetRecord::new(4096));
        assert!(sb.objset(o1).is_some());
        assert!(sb.objset(o2).is_none());
        assert_eq!(sb.objset(o1).unwrap().blocksize, 4096);
    }

    #[test]
    fn serialize_roundtrip_preserves_state() {
        let mut sb = DmuSuperblock::new(VDEV);
        let o1 = sb.alloc_objset();
        let d1 = sb.alloc_block(512).unwrap();
        let d2 = sb.alloc_block(512).unwrap();
        // Free a hole so the free list is non-empty.
        sb.free_block(d1.0, d1.1, 512).unwrap();
        let rec = sb
            .objsets
            .entry(o1)
            .or_insert_with(|| ObjsetRecord::new(8192));
        rec.quota = 1 << 20;
        rec.used = 65536;
        rec.objects.insert(1, d1.1);
        rec.objects.insert(7, d2.1);
        // The claimed (handed-out, unmaterialized) ids round-trip too.
        rec.claimed.insert(32);
        rec.claimed.insert(140);
        // The A→B C-dnode-array view (K9 C) round-trips too.
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = crate::io::blkptr::Dva {
            asize: 1 << 14,
            vdev: 2,
            offset: 0x10_0000,
            gang: false,
        };
        bp.lsize = 1 << 14;
        bp.psize = 1 << 14;
        sb.c_views.insert((1, 3), (bp, 5));

        let bytes = sb.serialize();
        let back = DmuSuperblock::deserialize(&bytes).unwrap();
        assert_eq!(back.serialize(), bytes);
        let claims: BTreeSet<u64> = [32u64, 140].into_iter().collect();
        assert_eq!(back.objsets.get(&o1).unwrap().claimed, claims);

        // A v1 blob without the trailing sections (the old format — truncated
        // at the `objsets` section) still deserializes: empty view, no claims.
        let legacy = &bytes[..bytes.len() - 192]; // cut `claims` (4 + 32) + `c_views` (4 + 152)
        let back = DmuSuperblock::deserialize(legacy).unwrap();
        assert!(back.c_views.is_empty());
        assert!(back.objsets.get(&o1).unwrap().claimed.is_empty());
    }

    #[test]
    fn deserialize_rejects_bad_magic_and_truncation() {
        let sb = DmuSuperblock::new(VDEV);
        let mut bytes = sb.serialize();
        bytes[0] ^= 0xFF; // corrupt the magic
        assert_eq!(
            DmuSuperblock::deserialize(&bytes).unwrap_err(),
            Error::Corrupt
        );

        let good = DmuSuperblock::new(VDEV);
        let bytes = good.serialize();
        // Truncate into the mandatory body (the `objsets` count): the
        // trailing zero-count `c_views` section is optional, but a cut that
        // leaves a partial mandatory field is still corrupt.
        assert_eq!(
            DmuSuperblock::deserialize(&bytes[..bytes.len() - 20]).unwrap_err(),
            Error::Corrupt
        );
    }

    #[test]
    fn free_space_accounting_is_consistent() {
        let mut sb = DmuSuperblock::new(VDEV);
        let start = sb.free_space();
        let (_, a) = sb.alloc_block(4096).unwrap();
        assert_eq!(sb.free_space(), start - 4096);
        sb.free_block(0, a, 4096).unwrap();
        assert_eq!(sb.free_space(), start);
    }
}
