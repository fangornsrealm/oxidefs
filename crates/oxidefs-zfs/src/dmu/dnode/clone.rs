// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clone mechanics (K5: C `dnode_sync_clone` / `dnode_block_*`).

use super::*;

impl Dnode {
    // -- clone mechanics (K5: C `dnode_sync_clone` / `dnode_block_*`) ----

    /// The dnode flags (C `dn_flags`).
    #[must_use]
    pub fn flags(&self) -> u8 {
        self.inner.lock().phys.dn_flags
    }

    /// Whether this dnode is a clone (codebase extension; C tracks sharing
    /// by block birth — see [`super::dnode_flags`]).
    #[must_use]
    pub fn is_clone(&self) -> bool {
        self.flags() & dnode_flags::CLONE != 0
    }

    /// Whether this dnode's blocks are shared with a clone (codebase
    /// extension; C tracks sharing by block birth).
    #[must_use]
    pub fn is_cloned(&self) -> bool {
        self.flags() & dnode_flags::CLONED != 0
    }

    /// Make this dnode a clone of `origin` (C `dnode_sync_clone`, driven by
    /// `dsl_dataset_clone_sync`): copy the origin's on-disk geometry (type /
    /// data block size / bonus / checksum / compress) and its block map —
    /// the **shared** blkptrs, birth included — and mark the clone
    /// relationship on both sides with the codebase extension bits
    /// ([`dnode_flags::CLONE`] | [`dnode_flags::CLONED_OBJECT`] here, and
    /// [`dnode_flags::CLONED`] | [`dnode_flags::CLONE_OBJECT`] on `origin`;
    /// C itself sets no such flags — sharing is tracked by block birth):
    ///
    /// The clone's block map is a **point-in-time snapshot** of the origin's
    /// (the C `dn_dnext` read-through equivalent): the clone sees exactly the
    /// origin's state at clone time, so blocks the origin allocates after
    /// the clone are outside the clone's extent and read as holes.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — this dnode is already allocated;
    /// - [`Error::NotFound`] — the origin is not allocated.
    pub fn sync_clone(&self, origin: &Dnode) -> OxideResult<()> {
        {
            let inner = self.inner.lock();
            if inner.phys.dn_type != ot::NONE {
                return Err(Error::AlreadyExists);
            }
        }
        let (op_phys, op_tree) = {
            let inner = origin.inner.lock();
            if inner.phys.dn_type == ot::NONE {
                return Err(Error::NotFound);
            }
            (inner.phys, inner.bptree.clone())
        };
        {
            let mut inner = self.inner.lock();
            // The whole phys (geometry + the tail's top-level blkptrs), then
            // the clone flags (the origin's flags — if any — are not a clone's).
            inner.phys = op_phys;
            inner.phys.dn_flags |= dnode_flags::CLONE | dnode_flags::CLONED_OBJECT;
            for (level, blkid, bp) in op_tree.iter() {
                if !bp.is_hole() {
                    inner.bptree.insert(level, blkid, *bp);
                }
            }
            inner.dirty = true;
        }
        {
            let mut inner = origin.inner.lock();
            inner.phys.dn_flags |= dnode_flags::CLONED | dnode_flags::CLONE_OBJECT;
            inner.dirty = true;
        }
        Ok(())
    }

    /// Copy-on-write a shared block into this dnode (C
    /// `dnode_block_remapped`): read the block's current contents — decoding
    /// an embedded payload (LZ4 included) or reading a regular block through
    /// the ARC — and write them to a **freshly allocated** block carrying the
    /// write's birth. The shared block (the origin's copy) is left untouched.
    ///
    /// A hole slot has nothing to copy: the write path allocates fresh
    /// anyway, so this is a no-op returning the hole.
    ///
    /// Callers should invoke this only for blocks shared with a snapshot or
    /// clone (birth ≤ the last snapshot's txg) — for an already-owned block
    /// the in-place [`Self::sync_block`] rewrite is cheaper.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] / [`Error::NotSupported`] — an embedded block
    ///   that cannot be decoded;
    /// - [`Error::NoSpaceLeft`] — the pool is exhausted for the fresh block;
    /// - the mapped ZIO error on a read / write failure.
    pub fn block_remapped(
        &self,
        level: u64,
        blkid: u64,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        let prev = self.block(level, blkid).unwrap_or(BlkPtr::ZERO);
        if prev.is_hole() {
            return Ok(BlkPtr::ZERO);
        }
        // The shared contents (the C `dbuf_read` of the block being remapped).
        let data = if prev.is_embedded() {
            crate::dmu::objset::Objset::decode_embedded_blkptr(prev.to_raw())
        } else {
            arc.read(self.bookmark(level, blkid), &prev, txg, executor)
                .map_err(zio_err)
        }?;
        // The slot no longer points at the shared block: the write below
        // allocates a fresh one and installs the new blkptr with the write's
        // birth (the C `dnode_block_remapped` new-bp install).
        self.set_block(level, blkid, BlkPtr::ZERO);
        let bp = self.sync_block(level, blkid, &data, sb, arc, txg, executor)?;
        Ok(*bp)
    }

    /// Adopt a shared block (C `dnode_block_claim`, the `promote` path): the
    /// block's contents are unchanged — claiming is pure bookkeeping. The
    /// block's logical birth moves to `txg` (the promotion txg), marking it
    /// as owned by this dnode from `txg` on, and [`dnode_flags::CLONE`] is
    /// set on this dnode (its blocks are shared with the former origin —
    /// which becomes a clone of this one on promotion).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] — the slot is not allocated (beyond the extent)
    /// or is a hole.
    pub fn block_claim(&self, level: u64, blkid: u64, txg: Txg) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        let bp = match inner.bptree.get(level, blkid).copied() {
            Some(bp) if !bp.is_hole() => bp,
            _ => return Err(Error::NotFound),
        };
        let mut bp = bp;
        bp.birth_word[1] = txg.0.max(1);
        inner.bptree.set(level, blkid, bp);
        inner.phys.dn_flags |= dnode_flags::CLONE;
        inner.dirty = true;
        Ok(())
    }

    /// Claim this dnode's shared blocks in one pass (K5 I3, the `promote`
    /// data-plane half — the bulk of [`Self::block_claim`]): for every
    /// non-hole block born at or before `gate`, move the block's logical birth
    /// to `txg` (the promote txg, never lowering an already-later birth) and
    /// set [`dnode_flags::CLONE`] — the blocks are owned by this dnode's head
    /// from `txg` on, and the former origin (now a clone of this head) reads
    /// them unchanged. Pure bookkeeping: the block contents and address are
    /// untouched (no data movement). Blocks born after `gate` are already
    /// unique to this dnode and are left alone.
    ///
    /// Returns the number of blocks claimed (a dnode with no shared blocks
    /// claims nothing and is left un-dirtied).
    #[must_use]
    pub fn claim_shared_blocks(&self, txg: Txg, gate: Txg) -> usize {
        let mut inner = self.inner.lock();
        let slots: Vec<(u64, u64, BlkPtr)> =
            inner.bptree.iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        let mut claimed = 0usize;
        for (level, blkid, bp) in slots {
            if bp.is_hole() || bp.birth_word[1] > gate.0 {
                continue; // unallocated, or already unique to this dnode
            }
            let mut bp = bp;
            bp.birth_word[1] = bp.birth_word[1].max(txg.0.max(1));
            inner.bptree.set(level, blkid, bp);
            claimed += 1;
        }
        if claimed > 0 {
            inner.phys.dn_flags |= dnode_flags::CLONE;
            inner.dirty = true;
        }
        claimed
    }

    /// Birth-gated free of one block (C `dnode_block_kill`): free the block
    /// only if it is not shared — i.e. its birth txg is strictly after
    /// `snap_txg` (the last snapshot before the destroyed one;
    /// [`Txg::INITIAL`] when there is no earlier snapshot). A shared block
    /// (birth ≤ `snap_txg`) survives on disk — the other holder still
    /// references it — and its slot is left untouched.
    ///
    /// Returns the on-disk blocks to release to the pool. Embedded blocks
    /// return nothing: their space lives in the dnode record, not on the
    /// device. The caller re-serializes the block's ancestor interior chain
    /// at sync and frees the returned space.
    pub fn block_kill(&self, level: u64, blkid: u64, snap_txg: Txg) -> Vec<(u64, u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        let bp = match inner.bptree.get(level, blkid).copied() {
            Some(bp) if !bp.is_hole() => bp,
            _ => return freed, // a hole (or missing slot): nothing to free
        };
        if bp.birth_word[1] <= snap_txg.0 {
            return freed; // shared with a snapshot at/after this txg
        }
        if !bp.is_embedded() {
            // Return every replica (a ditto block reserves one allocation
            // per DVA, C `metaslab_free` per copy).
            for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                freed.push((dva.vdev, dva.offset, Self::block_size(&bp)));
            }
        }
        inner.bptree.set(level, blkid, BlkPtr::ZERO);
        Self::mark_ancestors_locked(&mut inner, level, blkid);
        inner.dirty = true;
        freed
    }

    /// Free the object's blocks with sharing awareness (C
    /// `dnode_free_object` with the `dnode_block_kill` gate): each non-hole
    /// block is freed only if its birth txg is strictly after `snap_txg`
    /// (the last snapshot before the destroyed one; [`Txg::INITIAL`] when
    /// there is none earlier). Shared blocks (birth ≤ `snap_txg`) survive on
    /// disk — a snapshot, clone, or the origin still references them — and
    /// stay in the block map; unique blocks are holed out and returned.
    ///
    /// The caller (the objset / DSL destroy path) returns the freed blocks
    /// to the pool allocator, frees the 512-byte dnode record, and re-syncs
    /// the durable state (the shared blocks themselves need no write — the
    /// allocator record is the source of truth).
    pub fn free_object(&self, txg: Txg, snap_txg: Txg) -> Vec<(u64, u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        let slots: Vec<(u64, u64, BlkPtr)> =
            inner.bptree.iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        for (level, blkid, bp) in slots {
            if bp.is_hole() || bp.birth_word[1] <= snap_txg.0 {
                continue; // unallocated, or shared — the other holder keeps it
            }
            if !bp.is_embedded() {
                // Return every replica (a ditto block reserves one
                // allocation per DVA, C `metaslab_free` per copy).
                for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                    freed.push((dva.vdev, dva.offset, Self::block_size(&bp)));
                }
            }
            inner.bptree.set(level, blkid, BlkPtr::ZERO);
        }
        inner.free_txg = txg;
        inner.dirty = true;
        freed
    }
}
