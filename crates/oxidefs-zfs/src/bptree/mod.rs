//! # Layer 4 — `bptree`: the per-dnode block map (PLAN_LAYER_04 §3/§4.2)
//!
//! A `bptree` is the ordered map of an object's allocated blocks, keyed by
//! `(level, blkid)`, holding each block's [`BlkPtr`] (the C `bptree_t`,
//! consolidated). The DMU keeps one per [`crate::dmu::dnode::Dnode`]; it is
//! the bookkeeping behind `dnode_alloc`/`dnode_free` and the source the
//! dnode's on-disk `dn_blkptr[]` array is (de)serialized from at sync.
//!
//! This is a **pure in-memory data structure — no I/O** (the C `bptree.c`
//! helpers that touch storage are the DMU's job, not the tree's), so it is
//! fully unit-testable under `std`.
//!
//! ## Invariants (PLAN §4.2)
//!
//! - **lowest-first alloc**: [`Bptree::alloc_by_offset`] returns the lowest
//!   free `(level, blkid)` — a previously-freed slot is always reused before
//!   a new high slot is handed out;
//! - **free removes it**: [`Bptree::free_by_offset`] / [`Bptree::remove`]
//!   drop the slot and make its `blkid` reusable;
//! - **ordered iterate**: [`Bptree::iter`] visits slots in `(level, blkid)`
//!   order (the order the dnode's `dn_blkptr[]` is written);
//! - **exact count**: [`Bptree::count`] is the number of allocated slots;
//! - **full-tree rollover**: a level's `blkid`s are all allocated before the
//!   next fresh `blkid` is touched (lowest-first across the whole key space).
//!
//! ## no_std
//!
//! `no_std`-clean: the slot map is the **no-growth, allocation-free-on-the-
//! hot-path** `oxidefs_arena::AvlTree` (the Phase-2 migration off `BTreeMap`,
//! whose `get`/`insert` re-entrantly call `std::alloc` = `GFP_KERNEL`, unsafe
//! in the ioctl fault/atomic context), no locks (the owning
//! [`crate::dmu::dnode::Dnode`] is single-writer during a transaction; the
//! DMU serializes access — see PLAN §4.7 lock order).

use crate::io::BlkPtr;
use oxidefs_arena::AvlTree;

/// The ordered `(level, blkid)` block key (the sort order of the dnode's
/// `dn_blkptr[]` array: level first, then block id — the top level's blocks
/// come first).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BpKey {
    /// The indirection level (`0` = leaf / data).
    pub level: u64,
    /// The block id within the level.
    pub blkid: u64,
}

impl BpKey {
    /// Construct a key.
    #[must_use]
    pub const fn new(level: u64, blkid: u64) -> Self {
        Self { level, blkid }
    }
}

/// The `(level, blkid)` key compare (mirrors [`BpKey`]'s `Ord`: level first,
/// then block id). The `AvlTree`'s `Compare<BpKey>`.
pub fn bp_key_compare(a: &BpKey, b: &BpKey) -> i32 {
    match a.level.cmp(&b.level) {
        core::cmp::Ordering::Equal => a.blkid.cmp(&b.blkid) as i32,
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Greater => 1,
    }
}

/// The per-object block map (C `bptree_t`).
///
/// An ordered set of allocated `(level, blkid)` slots, each carrying its
/// [`BlkPtr`], plus the free-slot bookkeeping that makes
/// [`Bptree::alloc_by_offset`] lowest-first.
///
/// All three maps are the **no-growth, allocation-free-on-the-hot-path**
/// `oxidefs_arena::AvlTree` (the Phase-2 migration off `BTreeMap` /
/// `BTreeSet`): the hot path (`get`/`insert`/`remove`/iterate) is a slab
/// free-list pop/push + a tree walk — no `std::alloc`, legal in the ioctl
/// fault/atomic context.
#[derive(Debug, Clone)]
pub struct Bptree {
    /// Allocated slots: `(level, blkid) -> BlkPtr`.
    slots: AvlTree<BpKey, BlkPtr>,
    /// Reusable (freed) `blkid`s per level (lowest-first on reuse) — an
    /// `AvlTree` over `(level, blkid)` keyed by `bp_key_compare` (the value is
    /// carried so the AVL's `V: Copy` bound holds).
    free: AvlTree<BpKey, u64>,
    /// Per-level high-water mark: the next fresh `blkid` to hand out.
    high_water: AvlTree<u64, u64>,
}

impl Bptree {
    /// An empty tree (no allocated blocks) with the default slot capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    /// An empty tree with a fixed slot capacity of `n` (the no-growth
    /// preallocation — the owner's init, in a sleepable context; after this
    /// the hot path is allocation-free).
    #[must_use]
    pub fn with_capacity(n: usize) -> Self {
        Self {
            slots: AvlTree::with_capacity(bp_key_compare, n),
            free: AvlTree::with_capacity(bp_key_compare, n),
            high_water: AvlTree::with_capacity(oxidefs_arena::u64_compare, 64),
        }
    }

    // -- allocation (lowest-first) -------------------------------------

    /// Reserve the lowest free slot at `level` and return its `blkid`
    /// (C `bptree_alloc_by_offset`): a previously-freed `blkid` is reused
    /// (lowest first) before any new high `blkid` is allocated.
    ///
    /// The slot is inserted as a **hole** ([`BlkPtr::ZERO`]); the caller fills
    /// it with the real [`BlkPtr`] via [`Bptree::insert`] before the dnode is
    /// synced.
    ///
    /// # Returns
    ///
    /// The reserved `blkid`. A fresh allocation always succeeds; only an
    /// overflow of the `blkid` key space (`u64::MAX`) can fail.
    pub fn alloc_by_offset(&mut self, level: u64) -> Option<u64> {
        // Reuse the lowest freed blkid at this level, if any.
        if let Some((k, _)) = self.free.first().filter(|(k, _)| k.level == level) {
            let blkid = k.blkid;
            self.free.remove(k);
            self.slots.insert(BpKey::new(level, blkid), BlkPtr::ZERO).ok();
            return Some(blkid);
        }
        // Otherwise hand out the next fresh blkid (the high-water mark).
        let next = self.high_water.find(level).unwrap_or(0);
        if next == u64::MAX {
            return None;
        }
        self.high_water.insert(level, next.wrapping_add(1)).ok();
        self.slots.insert(BpKey::new(level, next), BlkPtr::ZERO).ok();
        Some(next)
    }

    /// Set a slot's [`BlkPtr`] (fill a reserved hole, or overwrite an
    /// existing allocation) (C `bptree_insert`).
    pub fn insert(&mut self, level: u64, blkid: u64, bp: BlkPtr) {
        let key = BpKey::new(level, blkid);
        // Keep the bookkeeping consistent if this is a brand-new slot.
        let hw = self.high_water.find(level).unwrap_or(0);
        if blkid >= hw {
            self.high_water.insert(level, blkid.wrapping_add(1)).ok();
        }
        self.free.remove(key);
        self.slots.insert(key, bp).ok();
    }

    /// Alias for [`Bptree::insert`].
    pub fn set(&mut self, level: u64, blkid: u64, bp: BlkPtr) {
        self.insert(level, blkid, bp);
    }

    // -- freeing -------------------------------------------------------

    /// Remove the slot at `(level, blkid)`, returning its [`BlkPtr`]
    /// (C `bptree_remove`). A slot below the high-water mark becomes
    /// reusable (lowest-first on the next alloc); a slot at/above it simply
    /// disappears.
    pub fn remove(&mut self, level: u64, blkid: u64) -> Option<BlkPtr> {
        let key = BpKey::new(level, blkid);
        let bp = self.slots.remove(key)?;
        let hw = self.high_water.find(level).unwrap_or(0);
        if blkid < hw {
            self.free.insert(key, blkid).ok();
        }
        Some(bp)
    }

    /// Free the slot at `(level, blkid)` (C `bptree_free_by_offset`): remove
    /// it and make its `blkid` reusable, discarding its [`BlkPtr`].
    pub fn free_by_offset(&mut self, level: u64, blkid: u64) {
        let _ = self.remove(level, blkid);
    }

    // -- queries -------------------------------------------------------

    /// The [`BlkPtr`] at `(level, blkid)`, if allocated (an owned copy — the
    /// AVL stores values inline, so `find` hands back the value itself;
    /// `BlkPtr` is `Copy`, so this is observationally identical to a borrow).
    #[must_use]
    pub fn get(&self, level: u64, blkid: u64) -> Option<BlkPtr> {
        self.slots.find(BpKey::new(level, blkid))
    }

    /// Whether `(level, blkid)` is allocated.
    #[must_use]
    pub fn contains(&self, level: u64, blkid: u64) -> bool {
        self.slots.find(BpKey::new(level, blkid)).is_some()
    }

    /// The number of allocated slots (exact).
    #[must_use]
    pub fn count(&self) -> usize {
        self.slots.numnodes() as usize
    }

    /// Whether the tree has no allocated blocks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The highest allocated `blkid` at `level` (a `dn_maxblkid` candidate),
    /// or `0` if the level is empty.
    #[must_use]
    pub fn level_maxblkid(&self, level: u64) -> u64 {
        // The tree is ordered `(level, blkid)`. The level's slots form a
        // contiguous run in that order; the **last** slot of the run (the
        // largest `(level, blkid)` with this level) carries the max blkid.
        // `last()` gives the tree's overall max key; if its level matches, it
        // is the answer. Otherwise walk `prev` from the end until the level
        // appears (each step an allocation-free tree walk).
        if let Some((k, _)) = self.slots.last() {
            if k.level == level {
                return k.blkid;
            }
            // The tree's max key is at a higher level than `level`; walk
            // backwards until we reach `level` (or run out of keys).
            let mut k = k;
            while let Some((p, _)) = self.slots.prev(k) {
                if p.level < level {
                    return 0; // no slot at `level`
                }
                if p.level == level {
                    return p.blkid;
                }
                k = p;
            }
        }
        0
    }

    /// The highest allocated level (`0` if empty), i.e. `nlevels - 1`.
    #[must_use]
    pub fn top_level(&self) -> u64 {
        self.slots.last().map(|(k, _)| k.level).unwrap_or(0)
    }

    /// Iterate the allocated slots in `(level, blkid)` order (the
    /// `dn_blkptr[]` write order), yielding `(level, blkid, BlkPtr)` (owned
    /// copies — `BlkPtr` is `Copy`).
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, BlkPtr)> + '_ {
        self.slots.iter().map(|(k, bp)| (k.level, k.blkid, bp))
    }

    /// Visit every allocated slot in order (C `bptree_iterate`), calling
    /// `f(level, blkid, bp)`; stop early if `f` returns `false`.
    pub fn iterate(&self, mut f: impl FnMut(u64, u64, &BlkPtr) -> bool) {
        for (level, blkid, bp) in self.iter() {
            if !f(level, blkid, &bp) {
                break;
            }
        }
    }

    /// Drop all slots and bookkeeping.
    pub fn clear(&mut self) {
        self.slots = Self::with_capacity(1024).slots;
        self.free = Self::with_capacity(1024).free;
        self.high_water = Self::with_capacity(1024).high_water;
    }
}

impl Default for Bptree {
    /// A default empty tree (slot capacity 1024) — equivalent to
    /// [`Bptree::new`].
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn bp(tag: u64, level: u64) -> BlkPtr {
        let mut b = BlkPtr::ZERO;
        b.lsize = 4096;
        b.psize = 4096;
        b.level = level as u8;
        b.fill = tag; // a unique marker per block
        b
    }

    #[test]
    fn alloc_is_lowest_first() {
        let mut t = Bptree::new();
        let a = t.alloc_by_offset(0).expect("alloc");
        let b = t.alloc_by_offset(0).expect("alloc");
        let c = t.alloc_by_offset(0).expect("alloc");
        assert_eq!((a, b, c), (0, 1, 2), "fresh allocs are lowest-first");
        assert_eq!(t.count(), 3);
    }

    #[test]
    fn free_reuses_lowest_freed_slot() {
        let mut t = Bptree::new();
        let a = t.alloc_by_offset(0).unwrap(); // 0
        let _b = t.alloc_by_offset(0).unwrap(); // 1
        let c = t.alloc_by_offset(0).unwrap(); // 2
        t.free_by_offset(0, a); // free 0
        t.free_by_offset(0, c); // free 2
                                // Lowest freed (0) is reused before a fresh (3) is handed out.
        let d = t.alloc_by_offset(0).unwrap();
        assert_eq!(d, 0, "lowest freed slot is reused");
        let e = t.alloc_by_offset(0).unwrap();
        assert_eq!(e, 2, "next lowest freed slot is reused");
        let f = t.alloc_by_offset(0).unwrap();
        assert_eq!(f, 3, "then the next fresh slot");
    }

    #[test]
    fn alloc_is_independent_per_level() {
        let mut t = Bptree::new();
        assert_eq!(t.alloc_by_offset(0), Some(0));
        assert_eq!(t.alloc_by_offset(1), Some(0), "level 1 starts at blkid 0");
        assert_eq!(t.alloc_by_offset(0), Some(1), "level 0 continues");
        assert_eq!(t.count(), 3);
        assert!(t.contains(0, 0));
        assert!(t.contains(0, 1));
        assert!(t.contains(1, 0));
    }

    #[test]
    fn iterate_is_ordered() {
        let mut t = Bptree::new();
        t.insert(0, 1, bp(101, 0));
        t.insert(0, 0, bp(100, 0));
        t.insert(1, 0, bp(200, 1));
        let got: Vec<(u64, u64)> = t.iter().map(|(l, b, _)| (l, b)).collect();
        assert_eq!(
            got,
            vec![(0, 0), (0, 1), (1, 0)],
            "iterate is (level,blkid) order"
        );
    }

    #[test]
    fn count_is_exact_and_remove_frees() {
        let mut t = Bptree::new();
        t.insert(0, 0, bp(1, 0));
        t.insert(0, 1, bp(2, 0));
        assert_eq!(t.count(), 2);
        let removed = t.remove(0, 0).expect("remove");
        assert_eq!(removed.fill, 1);
        assert_eq!(t.count(), 1);
        assert!(!t.contains(0, 0));
        // The freed (0,0) is reusable and lowest-first.
        assert_eq!(t.alloc_by_offset(0), Some(0));
    }

    #[test]
    fn full_tree_rollover_order() {
        // A "full B-tree": level 0 is filled (blkid 0..3) before any level-1
        // blkid is touched, and within each level blkids are lowest-first.
        let mut t = Bptree::new();
        let level0: Vec<u64> = (0..4).map(|_| t.alloc_by_offset(0).unwrap()).collect();
        assert_eq!(level0, vec![0, 1, 2, 3]);
        let l1 = t.alloc_by_offset(1).unwrap();
        assert_eq!(l1, 0, "level 1 starts only as a fresh slot");
        assert_eq!(t.count(), 5);
    }

    #[test]
    fn set_fills_a_hole() {
        let mut t = Bptree::new();
        let blkid = t.alloc_by_offset(0).unwrap();
        assert!(t.get(0, blkid).unwrap().is_hole(), "new slot is a hole");
        t.set(0, blkid, bp(42, 0));
        assert_eq!(t.get(0, blkid).unwrap().fill, 42, "set fills the slot");
    }

    #[test]
    fn top_level_and_maxblkid() {
        let mut t = Bptree::new();
        t.insert(0, 3, bp(1, 0));
        t.insert(1, 0, bp(2, 1));
        assert_eq!(t.top_level(), 1);
        assert_eq!(t.level_maxblkid(0), 3);
        assert_eq!(t.level_maxblkid(1), 0);
        assert_eq!(t.level_maxblkid(2), 0, "empty level -> 0");
    }
}
