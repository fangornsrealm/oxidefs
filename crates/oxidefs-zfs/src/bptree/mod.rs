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
//! `no_std`-clean: `alloc` (`BTreeMap` / `BTreeSet`) for the slot map, no
//! locks (the owning [`crate::dmu::dnode::Dnode`] is single-writer during a
//! transaction; the DMU serializes access — see PLAN §4.7 lock order).

use alloc::collections::{BTreeMap, BTreeSet};

use crate::io::BlkPtr;

/// The ordered `(level, blkid)` block key (the sort order of the dnode's
/// `dn_blkptr[]` array: level first, then block id — the top level's blocks
/// come first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// The per-object block map (C `bptree_t`).
///
/// An ordered set of allocated `(level, blkid)` slots, each carrying its
/// [`BlkPtr`], plus the free-slot bookkeeping that makes
/// [`Bptree::alloc_by_offset`] lowest-first.
#[derive(Debug, Clone, Default)]
pub struct Bptree {
    /// Allocated slots: `(level, blkid) -> BlkPtr`.
    slots: BTreeMap<BpKey, BlkPtr>,
    /// Reusable (freed) `blkid`s per level (lowest-first on reuse).
    free: BTreeMap<u64, BTreeSet<u64>>,
    /// Per-level high-water mark: the next fresh `blkid` to hand out.
    high_water: BTreeMap<u64, u64>,
}

impl Bptree {
    /// An empty tree (no allocated blocks).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            free: BTreeMap::new(),
            high_water: BTreeMap::new(),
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
        if let Some(set) = self.free.get_mut(&level) {
            if let Some(&blkid) = set.iter().next() {
                set.remove(&blkid);
                if set.is_empty() {
                    self.free.remove(&level);
                }
                self.slots.insert(BpKey::new(level, blkid), BlkPtr::ZERO);
                return Some(blkid);
            }
        }
        // Otherwise hand out the next fresh blkid (the high-water mark).
        let next = self.high_water.get(&level).copied().unwrap_or(0);
        if next == u64::MAX {
            return None;
        }
        self.high_water.insert(level, next.wrapping_add(1));
        self.slots.insert(BpKey::new(level, next), BlkPtr::ZERO);
        Some(next)
    }

    /// Set a slot's [`BlkPtr`] (fill a reserved hole, or overwrite an
    /// existing allocation) (C `bptree_insert`).
    pub fn insert(&mut self, level: u64, blkid: u64, bp: BlkPtr) {
        let key = BpKey::new(level, blkid);
        // Keep the bookkeeping consistent if this is a brand-new slot.
        let hw = self.high_water.get(&level).copied().unwrap_or(0);
        if blkid >= hw {
            self.high_water.insert(level, blkid.wrapping_add(1));
        }
        if let Some(set) = self.free.get_mut(&level) {
            set.remove(&blkid);
            if set.is_empty() {
                self.free.remove(&level);
            }
        }
        self.slots.insert(key, bp);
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
        let bp = self.slots.remove(&key)?;
        let hw = self.high_water.get(&level).copied().unwrap_or(0);
        if blkid < hw {
            self.free.entry(level).or_default().insert(blkid);
        }
        Some(bp)
    }

    /// Free the slot at `(level, blkid)` (C `bptree_free_by_offset`): remove
    /// it and make its `blkid` reusable, discarding its [`BlkPtr`].
    pub fn free_by_offset(&mut self, level: u64, blkid: u64) {
        let _ = self.remove(level, blkid);
    }

    // -- queries -------------------------------------------------------

    /// The [`BlkPtr`] at `(level, blkid)`, if allocated.
    #[must_use]
    pub fn get(&self, level: u64, blkid: u64) -> Option<&BlkPtr> {
        self.slots.get(&BpKey::new(level, blkid))
    }

    /// Whether `(level, blkid)` is allocated.
    #[must_use]
    pub fn contains(&self, level: u64, blkid: u64) -> bool {
        self.slots.contains_key(&BpKey::new(level, blkid))
    }

    /// The number of allocated slots (exact).
    #[must_use]
    pub fn count(&self) -> usize {
        self.slots.len()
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
        self.slots
            .keys()
            .filter(|k| k.level == level)
            .map(|k| k.blkid)
            .max()
            .unwrap_or(0)
    }

    /// The highest allocated level (`0` if empty), i.e. `nlevels - 1`.
    #[must_use]
    pub fn top_level(&self) -> u64 {
        self.slots.keys().map(|k| k.level).max().unwrap_or(0)
    }

    /// Iterate the allocated slots in `(level, blkid)` order (the
    /// `dn_blkptr[]` write order), yielding `(level, blkid, &BlkPtr)`.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, &BlkPtr)> {
        self.slots.iter().map(|(k, bp)| (k.level, k.blkid, bp))
    }

    /// Visit every allocated slot in order (C `bptree_iterate`), calling
    /// `f(level, blkid, bp)`; stop early if `f` returns `false`.
    pub fn iterate(&self, mut f: impl FnMut(u64, u64, &BlkPtr) -> bool) {
        for (level, blkid, bp) in self.iter() {
            if !f(level, blkid, bp) {
                break;
            }
        }
    }

    /// Drop all slots and bookkeeping.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.high_water.clear();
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
