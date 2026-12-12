// SPDX-License-Identifier: MIT OR Apache-2.0
//! Staged writes (C `dbuf_write`) and the load path (C `dnode_hold`).

use super::*;

impl Dnode {
    // -- staged writes (C `dbuf_write` / `db_dirty` / `db_data`) --------

    /// Stage a write of block `(level, blkid)` (C `dbuf_write` on the dirty
    /// path): reserve the slot (C `dnode_alloc_block`), hold the data, and
    /// mark the block's ancestor interior chain for (re)serialization.
    /// The staged write is **immediately visible** to
    /// [`Self::staged_data`] on every handle to this dnode — the C
    /// `dmu_read` → `db_dirty` write-coherence path (audit §3).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad block id;
    /// - [`Error::NotSupported`] — above [`MAX_NLEVELS`].
    pub fn stage(&self, level: u64, blkid: u64, data: Vec<u8>) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        Self::alloc_block_locked(&mut inner, level, blkid)?;
        // The block sits under its ancestor interior slots (if the tree is
        // promoted): they must (re)serialize at sync (C `dnode_sync` walk).
        Self::mark_ancestors_locked(&mut inner, level, blkid);
        inner.staged.insert((level, blkid), data);
        inner.dirty = true;
        Ok(())
    }

    /// The staged write of block `(level, blkid)`, if any (C `db_dirty` +
    /// `db_data`) — the write-coherence point: a concurrent reader sees the
    /// staged write without I/O.
    #[must_use]
    pub fn staged_data(&self, level: u64, blkid: u64) -> Option<Vec<u8>> {
        self.inner.lock().staged.get(&(level, blkid)).cloned()
    }

    /// Whether the block has a staged write (C `db_dirty`).
    #[must_use]
    pub fn is_staged(&self, level: u64, blkid: u64) -> bool {
        self.inner.lock().staged.contains_key(&(level, blkid))
    }

    /// Drop the staged write of block `(level, blkid)` (C: after the
    /// `dbuf_sync` made it durable).
    pub fn unstage(&self, level: u64, blkid: u64) {
        let mut inner = self.inner.lock();
        inner.staged.remove(&(level, blkid));
    }

    /// Drop all staged writes (C: after the txg's `dnode_sync`).
    pub fn clear_staged(&self) {
        let mut inner = self.inner.lock();
        inner.staged.clear();
    }

    /// Mark block `(level, blkid)` dirty for the next [`Self::dnode_sync`]
    /// (C `dn_dirty_records` bookkeeping). Idempotent.
    pub fn mark_dirty_block(&self, level: u64, blkid: u64) {
        let mut inner = self.inner.lock();
        let _ = inner.dirty_records.insert((level, blkid), ());
    }

    /// The blocks marked dirty for the next sync (C `dn_dirty_records`).
    /// Returns a clone (the AVL is `Clone`); the caller reads it
    /// (`.find`/`.numnodes`) and passes it to [`Self::dnode_sync`].
    #[must_use]
    pub fn dirty_records(&self) -> AvlTree<(u64, u64), ()> {
        self.inner.lock().dirty_records.clone()
    }

    /// Free every allocated block (C `dnode_free` + the `dnode_sync_free`
    /// collection): return the on-disk blocks to release to the pool and
    /// empty the block map. Each entry is `(vdev, offset, size)` — the vdev is
    /// the top the block's DVA names (C `metaslab_free_dva` routes the free
    /// there), so a multi-top pool returns each replica to its own top.
    /// The caller (the tx) frees the space and marks
    /// the object's dnode record for the zeroed sync.
    pub fn free_all(&self, txg: Txg) -> Vec<(u64, u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        for (_, _, bp) in inner.bptree.iter() {
            if !bp.is_hole() {
                // Embedded blocks (C `BP_IS_EMBEDDED`) carry their payload in
                // the blkptr itself — the DVA words are payload, not
                // addresses, so freeing them as offsets corrupts the space map
                // (C `kill_blkptr` skips them; the `block_kill` / `free_object`
                // gated paths already carry this guard — B3, 99.08 P1.3).
                if !bp.is_embedded() {
                    // Return every replica (a ditto block reserves one
                    // allocation per DVA, C `metaslab_free` per copy).
                    for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                        freed.push((dva.vdev, dva.offset, Self::block_size(&bp)));
                    }
                }
            }
        }
        inner.bptree.clear();
        inner.free_txg = txg;
        inner.dirty = true;
        freed
    }

    /// Zero the dnode's on-disk record (C `dnode_sync_free`'s
    /// `memset(dn_phys, 0)` → `dn_type = DMU_OT_NONE`). Call this on the
    /// object-free path — not in [`Self::free_all`], which the reclaim / send-
    /// recv path re-allocates straight after — so a raw/B→A free that returns
    /// the record's home to the space allocator leaves clean bytes: a stale
    /// non-zero `dn_type` / `dn_nlevels` in re-hand-out space skips C's
    /// `dnode_sync` first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
    /// equal-level `dnode_increase_indirection` oops (NOTES_oxidefs_p07x.md §7).
    pub fn zero_phys_for_free(&self) {
        let mut inner = self.inner.lock();
        inner.phys = DnodePhys::zeroed();
        inner.staged.clear();
        inner.dirty_records.clear();
    }

    /// Free the data blocks that fall in `[off, off + len)` (C
    /// `dnode_free_range`, MVP: whole blocks; the dmu layer zeroes the
    /// partial head/tail blocks through `dbuf` writes first). Returns the
    /// on-disk blocks to release and leaves the freed slots as holes (the
    /// extent — and any containing interior block — survives).
    pub fn free_range(&self, off: u64, len: u64) -> Vec<(u64, u64, u64)> {
        let mut inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        let mut freed = Vec::new();
        if blksz == 0 || len == 0 {
            return freed;
        }
        let first = off / blksz;
        let last = (off + len - 1) / blksz;
        for blkid in first..=last.min(inner.bptree.level_maxblkid(0)) {
            if let Some(bp) = inner.bptree.get(0, blkid) {
                if !bp.is_hole() {
                    // Embedded blocks carry their payload in the blkptr — the
                    // DVA words are payload, not addresses (B3, 99.08 P1.3);
                    // the slot still becomes a hole, only the space free is
                    // skipped.
                    if !bp.is_embedded() {
                        // Return every replica (see `free_all`).
                        for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                            freed.push((dva.vdev, dva.offset, Self::block_size(&bp)));
                        }
                    }
                    inner.bptree.set(0, blkid, BlkPtr::ZERO);
                    // The freed slot sits under its ancestor interior slots:
                    // mark each for (re)serialization so `dnode_sync` re-writes
                    // them (C `dnode_free_range`).
                    Self::mark_ancestors_locked(&mut inner, 0, blkid);
                    // The dnode is dirty only if a block was actually freed —
                    // C `dnode_free_range` returns without dirtying when the
                    // range holds no allocated block (dnode.c:2265).
                    inner.dirty = true;
                }
            }
        }
        freed
    }

    /// The physical size a blkptr occupies (C `bp_get_dsize`).
    pub(super) const fn block_size(bp: &BlkPtr) -> u64 {
        if bp.psize != 0 {
            bp.psize
        } else {
            bp.lsize
        }
    }

    // -- load path (C `dnode_hold` + the `dbuf` reads) -------------------

    /// Load the block map from disk (C `dnode_hold_impl` + the interior-block
    /// `dbuf_read`s): materialize every `(level, blkid) → BlkPtr` the on-disk
    /// dnode references, expanding top-down. Must run right after
    /// [`Self::from_phys`], before any read/write.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — more than [`MAX_NLEVELS`] levels on disk;
    /// - [`Error::Corrupt`] — an interior block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn load_blocks(
        &self,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let phys = self.phys();
        if phys.dn_nlevels == 0 || phys.dn_nblkptr == 0 || phys.dn_used == 0 {
            // An empty object (no blocks), or a C **embedded** dnode whose
            // tail holds inline payload/bonus bytes (SA master, unlinked set,
            // root znode) rather than block pointers. Both carry
            // `dn_nlevels == 1` and `dn_nblkptr > 0`, so the level/pointer
            // checks alone don't distinguish them — but neither has any
            // allocated data block, which `dn_used == 0` captures (C
            // `dnode_diduse_space` keeps `dn_used` at 0 until a real block
            // lands). Reading such a tail as blkptrs would decode the inline
            // bytes into bogus sizes and over-free on the `free_all` path.
            return Ok(());
        }
        if phys.dn_nlevels > MAX_NLEVELS {
            return Err(Error::NotSupported);
        }
        // Honor the dnode's own interior-block geometry (C `dn_indblkshift`):
        // oxide objects are 4 KiB (shift 12, 32 blkptrs/block), but a C-origin
        // object may carry a larger shift (e.g. 17 → 128 KiB = 1024 blkptrs),
        // so both the block size and the children-per-block are derived from
        // the dnode, not the [`IND_BLOCKSIZE`] / [`IND_BLOCKPTRS`] defaults.
        let indblkptrs = Self::indblkptrs(&phys) as usize;
        if indblkptrs == 0 {
            // `dn_indblkshift < 7` would hold < 1 blkptr — malformed.
            return Err(Error::Corrupt);
        }
        let indblksize = indblkptrs * mem::size_of::<BlkPtrRaw>();
        let top = phys.dn_nlevels as u64 - 1;
        // A bonus-holding dnode exposes only `blkptr[0]` in the tail (the
        // interior-block pointer) — the bonus occupies the rest of the tail,
        // so never read the (overlapping) higher slots as blkptrs.
        let nblkptr = (phys.dn_nblkptr as usize).min(Self::tail_nblkptr(phys.dn_bonuslen) as usize);
        let maxblkid = phys.dn_maxblkid;

        // Expand top-down (a stack): seed with the dnode tail's top-level
        // slots, then each non-hole interior block decodes its level-(L−1)
        // children. Only slots inside the on-disk extent are kept — level 0
        // is bounded by `dn_maxblkid`, an intermediate level by its parent's
        // 32-slot window — the rest are beyond the extent and unallocated.
        // (The I/O runs with the dnode lock released — snapshot → read →
        // install, PLAN §4.7.)
        let mut blocks: Vec<(u64, u64, BlkPtr)> = Vec::new();
        let mut frontier: Vec<(u64, u64, BlkPtr)> = (0..nblkptr)
            .map(|i| (top, i as u64, phys.blkptr(i)))
            .collect();
        while let Some((lvl, id, bp)) = frontier.pop() {
            blocks.push((lvl, id, bp));
            if lvl == 0 || bp.is_hole() {
                continue; // a leaf, or a hole (nothing below it)
            }
            let zb = self.bookmark(lvl, id);
            let data = arc.read(zb, &bp, txg, executor).map_err(zio_err)?;
            if data.len() != indblksize {
                return Err(Error::Corrupt);
            }
            let indblkptrs64 = indblkptrs as u64;
            let child_max = if lvl - 1 == 0 {
                maxblkid
            } else {
                id * indblkptrs64 + (indblkptrs64 - 1)
            };
            for j in 0..indblkptrs {
                let cbid = id * indblkptrs64 + j as u64;
                if cbid > child_max {
                    continue; // beyond the on-disk extent: unallocated
                }
                let off = j * mem::size_of::<BlkPtrRaw>();
                let raw = blkptr_raw_from_bytes(&data[off..off + mem::size_of::<BlkPtrRaw>()]);
                frontier.push((lvl - 1, cbid, BlkPtr::from_raw(raw)));
            }
        }
        // Install the whole map at once (C `dnode_hold` populates `dn_dbufs`
        // after the reads complete).
        let mut inner = self.inner.lock();
        for (lvl, id, bp) in blocks {
            inner.bptree.insert(lvl, id, bp);
        }
        Ok(())
    }
}
