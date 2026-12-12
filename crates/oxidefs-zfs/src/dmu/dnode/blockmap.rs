// SPDX-License-Identifier: MIT OR Apache-2.0
//! The dnode block map (C `dnode_alloc_block` / ancestor chains).

use super::*;

impl Dnode {
    // -- block map (C `dnode_alloc_block` / `dnode_free`) ---------------

    /// Reserve a block slot at `(level, blkid)` (C `dnode_alloc_block`),
    /// promoting the tree as needed (the C `dnode_increase_indirection`):
    ///
    /// - while the tree is one level (no interior), blkids `0..nblkptr` are
    ///   held **directly** in the dnode tail (level-0 slots only); a
    ///   bonus-holding dnode has `nblkptr = 1`, so it always promotes;
    /// - a level-0 blkid whose extent the current top can't hold promotes
    ///   the tree to the smallest height that does, inserting every ancestor
    ///   slot on the way (the coordinates are unchanged — the interior
    ///   blocks simply (re)serialize them).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — a level above the tree's top, or a level
    ///   above [`MAX_NLEVELS`];
    /// - [`Error::InvalidArgument`] — an interior blkid out of range.
    pub fn alloc_block(&self, level: u64, blkid: u64) -> OxideResult<()> {
        if level + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        let mut inner = self.inner.lock();
        Self::alloc_block_locked(&mut inner, level, blkid)
    }

    /// The [`Self::alloc_block`] body on a locked state (unlocked helper —
    /// no re-entrancy).
    pub(super) fn alloc_block_locked(inner: &mut Inner, level: u64, blkid: u64) -> OxideResult<()> {
        let top = inner.bptree.top_level();
        let ntop = Self::tail_nblkptr(inner.phys.dn_bonuslen);
        // The dnode's own branch factor (C `dnode_next_offset_level`'s
        // `epbs = dn_indblkshift − 7`): every keying step below is by this
        // dnode's interior-block children-per-block, not a global constant.
        let indptrs = Self::indblkptrs(&inner.phys);
        if level > top {
            // A block above the tree's current top has nowhere to hang off
            // yet — a level-0 write below promotes first (the caller passes
            // `level <= top` for an explicit interior slot).
            return Err(Error::NotSupported);
        }
        match level {
            0 => {
                // One-level (direct) layout: valid only while there is no
                // interior level, no bonus, and the block fits a tail slot.
                if top == 0 && inner.phys.dn_bonuslen == 0 && blkid < ntop {
                    if !inner.bptree.contains(0, blkid) {
                        inner.bptree.insert(0, blkid, BlkPtr::ZERO);
                    }
                    return Ok(());
                }
                // Interior-block layout: promote to the smallest height that
                // holds this blkid, inserting every ancestor slot (C
                // `dnode_increase_indirection`).
                let t = Self::required_top(blkid, ntop, indptrs);
                if t + 1 > MAX_NLEVELS as u64 {
                    return Err(Error::NotSupported);
                }
                for l in 1..=t {
                    let anc = Self::ancestor_of(blkid, 0, l, indptrs);
                    if !inner.bptree.contains(l, anc) {
                        inner.bptree.insert(l, anc, BlkPtr::ZERO);
                    }
                }
                if !inner.bptree.contains(0, blkid) {
                    inner.bptree.insert(0, blkid, BlkPtr::ZERO);
                }
                if std::env::var("DBG_ALLOC").is_ok() && blkid % 500 == 0 {
                    eprintln!("DBG alloc_block(0,{}): count={} top={}", blkid, inner.bptree.count(), inner.bptree.top_level());
                }
                Ok(())
            }
            _ => {
                // An explicit interior slot at `level` (≤ top): valid iff it
                // falls in the top level's span at this level —
                // `ntop × indptrs^(top − level)` slots.
                let mut span = ntop;
                for _ in 0..(top - level) {
                    span = span.saturating_mul(indptrs);
                }
                if blkid >= span {
                    return Err(Error::InvalidArgument);
                }
                if !inner.bptree.contains(level, blkid) {
                    inner.bptree.insert(level, blkid, BlkPtr::ZERO);
                }
                Ok(())
            }
        }
    }

    /// The C `dnode_next_offset_level` inverse: the slot at `top` that owns
    /// a level-`level` block `blkid` is `blkid / indptrs^(top − level)`
    /// (`indptrs` = this dnode's interior-block children-per-block).
    pub(super) const fn ancestor_of(blkid: u64, level: u64, top: u64, indptrs: u64) -> u64 {
        let mut shift = 1u64;
        let mut i = 0u64;
        while i < top - level {
            shift = shift.saturating_mul(indptrs);
            i += 1;
        }
        blkid / shift
    }

    /// The top level (index) of the smallest tree that holds `blkid` level-0
    /// blocks given `ntop` top-level tail slots: the smallest `top` with
    /// `blkid < ntop × indptrs^top` (the C `dnode_increase_indirection`
    /// target). `ntop ≥ 1`; capped at [`MAX_NLEVELS`] (the caller rejects it
    /// as [`Error::NotSupported`]); `saturating_mul` keeps `span` overflow
    /// safe up to `indptrs` 1024.
    const fn required_top(blkid: u64, ntop: u64, indptrs: u64) -> u64 {
        let mut top = 0u64;
        let mut span = ntop;
        while span <= blkid && top < MAX_NLEVELS as u64 {
            top += 1;
            span = span.saturating_mul(indptrs);
        }
        top
    }

    /// The ancestor interior slots of a level-`level` block `blkid` (from
    /// `level + 1` up to the tree's top) — the interior blocks a write/free
    /// of this block must (re)serialize at [`Self::dnode_sync`].
    #[must_use]
    pub fn ancestor_chain(&self, level: u64, blkid: u64) -> Vec<(u64, u64)> {
        let inner = self.inner.lock();
        let top = inner.bptree.top_level();
        let indptrs = Self::indblkptrs(&inner.phys);
        let mut chain = Vec::new();
        for l in (level + 1)..=top {
            chain.push((l, Self::ancestor_of(blkid, level, l, indptrs)));
        }
        chain
    }

    /// Mark the ancestor chain of level-`level` block `blkid` dirty on a
    /// locked state (unlocked helper): every interior slot from `level + 1`
    /// up to the top — inserting any that are missing so a freed child's
    /// state can be (re)serialized. Idempotent.
    pub(super) fn mark_ancestors_locked(inner: &mut Inner, level: u64, blkid: u64) {
        let top = inner.bptree.top_level();
        let indptrs = Self::indblkptrs(&inner.phys);
        for l in (level + 1)..=top {
            let anc = Self::ancestor_of(blkid, level, l, indptrs);
            if !inner.bptree.contains(l, anc) {
                inner.bptree.insert(l, anc, BlkPtr::ZERO);
            }
            let _ = inner.dirty_records.insert((l, anc), ());
        }
    }
}
