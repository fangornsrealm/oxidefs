//! # Layer 7 — DSL deadlist (C `dsl_deadlist.c`)
//!
//! A deadlist is the record of the blocks a dataset owns that must be freed
//! when it is destroyed (`module/zfs/dsl_deadlist.c`). In OpenZFS it is an
//! AVL tree of `dsl_deadlist_entry_t` (one per block, with a `livelist`
//! sub-list for the subset that is also referenced by a clone).
//!
//! ## MVP model (`PLAN_LAYER_07_dsl.md` §2/§4.4)
//!
//! One entry per block: an `{offset, size}` pair (16 bytes; 256 entries fit in
//! a 4096-byte block). The MVP keeps the tree in memory over a
//! [`alloc::collections::BTreeMap`] keyed by offset (so `first`/`last` are the
//! lowest / highest offset) and implements:
//!
//! - [`Deadlist::insert`] / [`Deadlist::first`] / [`Deadlist::last`];
//! - [`Deadlist::space`] / [`Deadlist::space_range`] (the bytes to free);
//! - [`Deadlist::regenerate`] (rebuild from the pending entries — a no-op
//!   merge in the MVP);
//! - [`Deadlist::merge`] (combine two deadlists, C `dsl_deadlist_merge`);
//! - [`Deadlist::iterate`] (yield the entries in offset order);
//! - [`Deadlist::process_sub_livelist`] (free the blocks against the pool
//!   space allocator, C `dsl_process_sub_livelist`);
//! - [`Deadlist::serialize`] / [`Deadlist::deserialize`] (the durable form,
//!   the `free_bpobj` / per-dataset deadlist object).
//!
//! Deferred (K6): the `insert_bpobj` / `prefetch_bpobj` / `insert_cb` /
//! `move_bpobj` indirect-block paths. `dsl_deadlist_clone` (K5 D5) is
//! [`Deadlist::clone_from`].

use oxidefs_arena::AvlTree;
use alloc::vec::Vec;

use crate::dmu::space::DmuSuperblock;

/// One deadlist entry: a block to free (`offset` = vdev offset, `size` = bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadlistEntry {
    /// The vdev offset of the block.
    pub offset: u64,
    /// The block size in bytes.
    pub size: u64,
}

/// A deadlist: the set of blocks a dataset owns (C `dsl_deadlist_t`).
#[derive(Debug, Clone)]
pub struct Deadlist {
    /// The entries, keyed by offset (ordered, so `first`/`last` are trivial).
    /// The no-growth, allocation-free `AvlTree` (Phase-2 migration off
    /// `BTreeMap`): the hot path (`insert`/`first`/`last`/`iterate`) is a
    /// slab free-list pop/push + a tree walk — no `std::alloc`.
    entries: AvlTree<u64, u64>,
}

impl Default for Deadlist {
    fn default() -> Self {
        Self::new()
    }
}

impl Deadlist {
    /// An empty deadlist.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: AvlTree::new(oxidefs_arena::u64_compare),
        }
    }

    /// `dsl_deadlist_insert` — record the block `{offset, size}` for freeing.
    /// A re-insert of the same offset overwrites the size.
    pub fn insert(&mut self, offset: u64, size: u64) {
        if size == 0 {
            return;
        }
        let _ = self.entries.insert(offset, size);
    }

    /// Whether the deadlist is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.numnodes() as usize
    }

    /// `dsl_deadlist_first` — the lowest-offset entry (if any).
    #[must_use]
    pub fn first(&self) -> Option<DeadlistEntry> {
        self.entries
            .first()
            .map(|(offset, size)| DeadlistEntry {
                offset,
                size,
            })
    }

    /// `dsl_deadlist_last` — the highest-offset entry (if any).
    #[must_use]
    pub fn last(&self) -> Option<DeadlistEntry> {
        self.entries
            .last()
            .map(|(offset, size)| DeadlistEntry {
                offset,
                size,
            })
    }

    /// `dsl_deadlist_space` — the total bytes to free.
    #[must_use]
    pub fn space(&self) -> u64 {
        self.entries.iter().map(|(_, size)| size).sum()
    }

    /// `dsl_deadlist_space_range` — the bytes to free within `[start, end)`.
    #[must_use]
    pub fn space_range(&self, start: u64, end: u64) -> u64 {
        self.entries.iter().filter(|(o, _)| *o >= start && *o < end).map(|(_, size)| size).sum()
    }

    /// `dsl_deadlist_regenerate` — rebuild the deadlist from its pending
    /// entries. The MVP keeps the entries authoritative, so this is a no-op
    /// (the call site's invariant: call after all `insert`s).
    pub fn regenerate(&mut self) {
        // The in-memory tree is already the regenerated form (C's regenerate
        // re-drives a pending list into the tree; the MVP inserts directly).
    }

    /// `dsl_deadlist_clone` (dsl_deadlist.c:711, K5 D5): the clone inherits
    /// a copy of the origin's pending-free entries so a later origin destroy
    /// attributes the free to the right dir (the clone's dir must not lose
    /// the attribution when the origin goes first).
    #[must_use]
    pub fn clone_from(&self) -> Self {
        self.clone()
    }

    /// `dsl_deadlist_merge` — fold `other`'s entries into `self`.
    /// Re-inserted offsets take the larger of the two sizes (a duplicated
    /// offset is the same physical block in both lists; never under-count the
    /// bytes to free).
    pub fn merge(&mut self, other: Self) {
        for (offset, size) in other.entries.iter().map(|(o, s)| (o, s)) {
            match self.entries.find(offset) {
                Some(current) if current >= size => {}
                _ => {
                    let _ = self.entries.insert(offset, size);
                }
            }
        }
    }

    /// `dsl_deadlist_iterate` — the entries in offset order.
    #[must_use]
    pub fn iterate(&self) -> Vec<DeadlistEntry> {
        self.entries
            .iter()
            .map(|(offset, size)| DeadlistEntry {
                offset,
                size,
            })
            .collect()
    }

    /// `dsl_process_sub_livelist` — free the deadlist's blocks against the
    /// pool space allocator. When `sub` is `Some((start, end))`, only the
    /// entries in that offset range are freed (the "sub" livelist); otherwise
    /// every entry is freed. Returns the bytes freed and clears them.
    ///
    /// This is the P04 space-reclaim step: after it, `sb.free_space()` has
    /// grown by exactly the freed bytes.
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: an entry naming a top this pool
    /// does not model fails the call; an entry whose region is already free
    /// is a no-op success (C parity).
    pub fn process_sub_livelist(
        &mut self,
        sb: &mut DmuSuperblock,
        sub: Option<(u64, u64)>,
    ) -> oxidefs_core::OxideResult<u64> {
        let to_free: Vec<(u64, u64)> = match sub {
            Some((start, end)) => self
                .entries
                .iter().filter(|(o, _)| *o >= start && *o < end).map(|(o, s)| (o, s)).collect(),
            None => self.entries.iter().map(|(o, s)| (o, s)).collect(),
        };
        let mut freed = 0u64;
        for (offset, size) in to_free {
            // Phase 1: the deadlist is a single-top (offset, size) model —
            // its blocks live on top 0. Multi-top (K7-4 phase 4) will carry
            // the DVA's vdev per entry.
            sb.free_block(0, offset, size)?;
            let _ = self.entries.remove(offset);
            freed += size;
        }
        Ok(freed)
    }

    // -- persistence (the durable deadlist object form) -------------------

    /// Serialize to a length-prefixed little-endian blob (`count` + one
    /// `{offset, size}` pair each).
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::with_capacity(8 + self.entries.numnodes() as usize * 16);
        v.extend_from_slice(&(self.entries.numnodes() as u64).to_le_bytes());
        for (offset, size) in self.entries.iter().map(|(o, s2)| (o, s2)) {
            v.extend_from_slice(offset.to_le_bytes().as_slice());
            v.extend_from_slice(size.to_le_bytes().as_slice());
        }
        v
    }

    /// Reconstruct from a [`Self::serialize`] blob.
    ///
    /// # Errors
    ///
    /// [`oxidefs_core::Error::Corrupt`] on a truncated blob.
    pub fn deserialize(bytes: &[u8]) -> oxidefs_core::OxideResult<Self> {
        let count = u64::from_le_bytes(
            bytes
                .get(..8)
                .ok_or(oxidefs_core::Error::Corrupt)?
                .try_into()
                .map_err(|_| oxidefs_core::Error::Corrupt)?,
        ) as usize;
        let mut entries = AvlTree::new(oxidefs_arena::u64_compare);
        let mut pos = 8usize;
        for _ in 0..count {
            if pos + 16 > bytes.len() {
                return Err(oxidefs_core::Error::Corrupt);
            }
            let offset = u64::from_le_bytes(
                bytes[pos..pos + 8]
                    .try_into()
                    .map_err(|_| oxidefs_core::Error::Corrupt)?,
            );
            pos += 8;
            let size = u64::from_le_bytes(
                bytes[pos..pos + 8]
                    .try_into()
                    .map_err(|_| oxidefs_core::Error::Corrupt)?,
            );
            pos += 8;
            if size != 0 {
                let _ = entries.insert(offset, size);
            }
        }
        Ok(Self { entries })
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn insert_space_first_last() {
        let mut d = Deadlist::new();
        d.insert(1000, 512);
        d.insert(2000, 1024);
        d.insert(3000, 4096);
        assert_eq!(d.len(), 3);
        assert!(!d.is_empty());
        assert_eq!(d.space(), 512 + 1024 + 4096);
        assert_eq!(
            d.first(),
            Some(DeadlistEntry {
                offset: 1000,
                size: 512
            })
        );
        assert_eq!(
            d.last(),
            Some(DeadlistEntry {
                offset: 3000,
                size: 4096
            })
        );
    }

    #[test]
    fn space_range_only_counts_in_range() {
        let mut d = Deadlist::new();
        d.insert(1000, 512);
        d.insert(2000, 1024);
        d.insert(3000, 4096);
        assert_eq!(d.space_range(2000, 3000), 1024);
        assert_eq!(d.space_range(0, 1000), 0);
        assert_eq!(d.space_range(1000, 4000), 512 + 1024 + 4096);
    }

    #[test]
    fn merge_combines_two_deadlists() {
        let mut a = Deadlist::new();
        a.insert(1000, 512);
        let mut b = Deadlist::new();
        b.insert(2000, 1024);
        b.insert(1000, 2048); // same offset: b wins
        let before_a = a.space();
        let before_b = b.space();
        a.merge(b);
        // Offset 1000 is in both lists: a's 512-byte entry is superseded by
        // b's 2048-byte entry (already counted in before_b), so the combined
        // space is the sum of the two spaces minus a's superseded 512.
        assert_eq!(a.space(), before_a + before_b - 512);
        assert_eq!(a.len(), 2);
        assert_eq!(
            a.iterate()[0],
            DeadlistEntry {
                offset: 1000,
                size: 2048
            }
        );
    }

    #[test]
    fn process_sub_livelist_frees_blocks() {
        let vdev = 1 << 24;
        let mut sb = DmuSuperblock::new(vdev);
        let (_, off1) = sb.alloc_block(512).unwrap();
        let (_, off2) = sb.alloc_block(4096).unwrap();
        let free_before = sb.free_space();

        let mut d = Deadlist::new();
        d.insert(off1, 512);
        d.insert(off2, 4096);
        // Free a sub-range covering only the first block.
        let end = off1 + 512;
        let freed = d.process_sub_livelist(&mut sb, Some((0, end))).unwrap();
        assert_eq!(freed, 512);
        assert_eq!(sb.free_space(), free_before + 512);
        // The second block is still allocated.
        assert!(d.iterate().iter().any(|e| e.offset == off2));
    }

    #[test]
    fn process_sub_livelist_none_frees_all() {
        let vdev = 1 << 24;
        let mut sb = DmuSuperblock::new(vdev);
        let (_, off1) = sb.alloc_block(512).unwrap();
        let (_, off2) = sb.alloc_block(4096).unwrap();
        let free_before = sb.free_space();
        let mut d = Deadlist::new();
        d.insert(off1, 512);
        d.insert(off2, 4096);
        let freed = d.process_sub_livelist(&mut sb, None).unwrap();
        assert_eq!(freed, 512 + 4096);
        assert_eq!(sb.free_space(), free_before + 512 + 4096);
        assert!(d.is_empty());
    }

    #[test]
    fn serialize_deserialize_roundtrip() {
        let mut d = Deadlist::new();
        d.insert(1000, 512);
        d.insert(2000, 1024);
        d.insert(3000, 4096);
        let bytes = d.serialize();
        let back = Deadlist::deserialize(&bytes).unwrap();
        assert_eq!(back.iterate(), d.iterate());
    }

    #[test]
    fn deserialize_rejects_truncated() {
        let mut d = Deadlist::new();
        d.insert(1000, 512);
        let bytes = d.serialize();
        let truncated = &bytes[..bytes.len() - 4];
        assert!(Deadlist::deserialize(truncated).is_err());
    }

    #[test]
    fn regenerate_is_a_noop() {
        let mut d = Deadlist::new();
        d.insert(1000, 512);
        d.regenerate();
        assert_eq!(d.space(), 512);
    }

    #[test]
    fn clone_from_copies_the_origin_entries() {
        // C `dsl_deadlist_clone`: the clone carries the origin's
        // pending-free entries (an independent copy — mutating one must not
        // touch the other).
        let mut origin = Deadlist::new();
        origin.insert(1000, 512);
        origin.insert(2000, 1024);
        let cloned = origin.clone_from();
        assert_eq!(cloned.iterate(), origin.iterate());
        assert_eq!(cloned.space(), 512 + 1024);
        origin.insert(3000, 4096);
        assert_eq!(origin.len(), 3, "the origin grows independently");
        assert_eq!(
            cloned.len(),
            2,
            "the clone keeps the origin's set at clone time"
        );
    }
}
