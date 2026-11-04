// SPDX-License-Identifier: MIT OR Apache-2.0
//! The commit path (C `dnode_sync` + `dbuf_write`).

use alloc::vec;

use super::*;

impl Dnode {
    // -- the commit path (C `dnode_sync` + `dbuf_write`) ----------------

    /// Write a dirty block (C `dbuf_write` + `dnode_alloc_block`,
    /// consolidated): if the slot is a hole, allocate pool space for it;
    /// drive the write-through ARC write; store the **final** blkptr in the
    /// bptree. The caller passes the block's full bytes (a data block's
    /// `dblksz`, or an interior block's `IND_BLOCKSIZE`).
    ///
    /// A non-hole, non-embedded slot is re-written **in place** (C's DVA
    /// reused) only when the new block's physical size fits the old one
    /// (`lsize <= prev.psize`). This path always writes uncompressed
    /// (`compress=Off`, so `psize == lsize`); when C stored the slot
    /// compressed, its on-disk allocation is smaller than `lsize`, and an
    /// in-place write would overflow it into the next allocation and clobber
    /// a neighbor. In that case the block is re-allocated at a fresh offset
    /// and C's old allocation is released — mirroring C `dbuf_write` /
    /// `dnode_alloc_block` re-allocating on growth.
    ///
    /// The returned blkptr is the one to trust (resolved `psize` /
    /// checksum).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is exhausted; the mapped ZIO error
    /// otherwise (see [`zio_err`]).
    pub fn sync_block(
        &self,
        level: u64,
        blkid: u64,
        data: &[u8],
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        let lsize = data.len() as u64;
        let zb = self.bookmark(level, blkid);
        // Snapshot the previous blkptr — the I/O below runs with the dnode
        // lock released (snapshot → write → install, PLAN §4.7).
        let prev = self.block(level, blkid).unwrap_or(BlkPtr::ZERO);

        // -- Klaras embedded block (C `encode_embedded_bp_compressed`) ----
        // A slot that already holds an **embedded** block must be re-written
        // as an embedded block (the C `zio_compress` path): the compressed
        // payload is packed into the blkptr's 112 payload words — no device
        // I/O, no allocation. C reads the bytes back from the blkptr words
        // (`decode_embedded_bp_compressed`), and the dnode record (the tail
        // carrying this blkptr) is re-written by the caller (C `dnode_sync`
        // + the record write in `Objset::sync_dnode_record`). The encoding
        // mirrors C byte-for-byte: `memset(bp, 0)` → embedded/compress/
        // byteorder → `BPE_SET_LSIZE/PSIZE` → payload → etype 0 /
        // `BP_SET_TYPE` (the dnode type) / `BP_SET_LEVEL` → logical birth.
        // If LZ4 is unavailable or the on-disk form (4-byte BE length +
        // payload) exceeds the 112-byte payload, C falls back to a regular
        // block — the regular path below, which must *allocate* (the
        // embedded slot's `blk_dva` words are payload, not an address).
        if prev.is_embedded() {
            if let Some(compressed) = lz4_compress(data).filter(|c| c.len() <= BPE_PAYLOAD_SIZE) {
                let mut raw = BlkPtrRaw::ZERO; // C: `memset(bp, 0, sizeof (*bp))`
                raw.bpe_set_sizes(lsize, compressed.len() as u64);
                raw.blk_prop |= ((ZioCompress::Lz4.as_u8() as u64) & 0x7F) << 32;
                raw.blk_prop |= 1u64 << 39; // `BP_SET_EMBEDDED`
                raw.blk_prop |= 1u64 << 63; // `BP_SET_BYTEORDER(ZFS_HOST_BYTEORDER)` (LE)
                                            // `BPE_SET_ETYPE(bp, BP_EMBEDDED_TYPE_DATA)` — 0 (bits 40–47).
                raw.blk_prop |= (self.phys().dn_type as u64 & 0xFF) << 48; // `BP_SET_TYPE`
                raw.blk_prop |= ((level & 0x1F) as u64) << 56; // `BP_SET_LEVEL`
                                                               // `BP_SET_LOGICAL_BIRTH(bp, zio->io_txg)` — `blk_birth_word[1]`
                                                               // (a non-payload word; the physical birth stays 0 — C
                                                               // `BP_GET_PHYSICAL_BIRTH` falls back to the logical birth).
                raw.blk_birth_word[1] = txg.0.max(1);
                raw.bpe_set_payload(&compressed);
                let new_bp = BlkPtr::from_raw(raw);
                self.set_block(level, blkid, new_bp);
                return Ok(new_bp);
            }
            // Fallback: the slot is not a hole — but its DVA words are
            // payload, so a regular block must be freshly allocated (with the
            // pool's ditto replica count).
            let offs = sb.alloc_block_replicas(lsize, sb.mos_copies())?;
            return self.write_regular(zb, lsize, offs, level, data, txg, arc, executor);
        }

        let offs = if prev.is_hole() {
            sb.alloc_block_replicas(lsize, sb.mos_copies())
                .map_err(|e| {
                    e
                })?
        } else if lsize > prev.psize {
            // C stored this slot compressed, so its on-disk allocation is
            // `prev.psize < lsize` bytes. Re-writing it uncompressed
            // (`compress=Off`, `psize == lsize`) at C's offset would overflow
            // C's smaller allocation into the next allocation and clobber it
            // (surfacing as the neighbor's `BadChecksum` on the next read).
            // Re-allocate fresh replicas (C `dbuf_write` / `dnode_alloc_block`
            // re-allocate on growth), then release C's now-orphaned
            // allocation(s).
            // Allocate **before** freeing so a `NoSpaceLeft` leaves the pool
            // (and the still-referenced old block) untouched.
            let offs = sb
                .alloc_block_replicas(lsize, sb.mos_copies())
                .map_err(|e| {
                    e
                })?;
            // Release the old block's **every** replica (each reserved space,
            // C `metaslab_free` per copy) so a triplicated slot does not leak
            // two of its three allocations. Each replica is freed on the top
            // its DVA names (C `metaslab_free_dva`).
            //
            // `free_block_replicas` takes the offset+1 encoded slots (a
            // `(0, 0)` slot = no replica); the prev blkptr's DVAs carry the
            // decoded raw byte offsets, so re-encode each live one (an
            // empty DVA stays the sentinel).
            let prev_dvas = [
                Self::replica_slot(&prev.blk_dva[0]),
                Self::replica_slot(&prev.blk_dva[1]),
                Self::replica_slot(&prev.blk_dva[2]),
            ];
            sb.free_block_replicas(&prev_dvas, prev.psize).map_err(|e| {
                e
            })?;
            offs
        } else {
            // In place: reuse the old block's existing replicas (however many
            // — 1 for a legacy pool, up to 3 for a ditto pool), on the tops
            // their DVAs name. C re-writes a block in place over its current
            // DVAs; it does not grow a single-copy block into a triplicated one.
            // Re-encode into the offset+1 slot form `arc_write_replicas`
            // decodes (an empty DVA stays the `(0, 0)` "no replica" sentinel).
            [
                Self::replica_slot(&prev.blk_dva[0]),
                Self::replica_slot(&prev.blk_dva[1]),
                Self::replica_slot(&prev.blk_dva[2]),
            ]
        };
        self.write_regular(zb, lsize, offs, level, data, txg, arc, executor)
    }

    /// The offset+1 encoded slot form of a replica DVA (the
    /// [`DmuSuperblock::alloc_block_replicas`] contract): an empty DVA is the
    /// `(0, 0)` "no replica" sentinel; a live replica at byte offset `o` is
    /// `(vdev, o + 1)` — decoded with `-1` by
    /// [`DmuSuperblock::free_block_replicas`] and [`arc_write_replicas`].
    fn replica_slot(dva: &Dva) -> (u64, u64) {
        if dva.is_empty() {
            (0, 0)
        } else {
            (dva.vdev, dva.offset + 1)
        }
    }

    /// The regular (non-embedded) block write: drive the write-through ARC
    /// write for every replica (C `dbuf_write`), installing the merged final
    /// blkptr (all replicas) in the bptree. Split out so the embedded branch
    /// (above) can share it.
    fn write_regular(
        &self,
        zb: Zbookmark,
        lsize: u64,
        dvas: [(u64, u64); 3],
        level: u64,
        data: &[u8],
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        // Every non-zero replica gets an independent ARC write and the merged
        // blkptr carries them all (C `zp_copies` replicas, see
        // [`arc_write_replicas`]). The block type stays the blkptr default
        // (0) — this path carries the object type in the dnode's `dn_type`,
        // not the block's `bp_type`.
        let final_bp = arc_write_replicas(
            zb,
            lsize,
            &dvas,
            0,
            level as u8,
            ZioCompress::Off,
            data,
            txg,
            arc,
            executor,
        )?;
        self.set_block(level, zb.blkid, final_bp);
        Ok(final_bp)
    }

    /// Write a spill block (C `dnode_set_spill` + the spill dbuf write): allocate
    /// a device block, write `data` through the ARC at the spill bookmark
    /// ([`SPILL_BLKID`]), and install the resulting blkptr in the dnode's spill
    /// slot. The spill block is not in the level-0 tree — it is named only by
    /// the spill slot (C `dmu_recv_spill` / `dbuf_spill_set_blksz`).
    ///
    /// The dnode record (carrying the new spill slot) is re-written by the
    /// caller (C `dnode_sync` + the record write in `Objset::sync_dnode_record`).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn sync_spill(
        &self,
        blksz: u64,
        data: &[u8],
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let zb = self.bookmark(0, SPILL_BLKID);
        // The spill block is MOS metadata — it is written with the pool's
        // ditto replica count (C `os_copies`), like every other non-embedded
        // MOS block.
        let offs = sb.alloc_block_replicas(blksz, sb.mos_copies())?;
        let final_bp = arc_write_replicas(
            zb,
            blksz,
            &offs,
            0,
            0,
            ZioCompress::Off,
            data,
            txg,
            arc,
            executor,
        )?;
        self.set_spill(final_bp);
        Ok(())
    }

    /// Install an **embedded** block at level 0 / `blkid` (C `encode_embedded_bp`
    /// / `encode_embedded_bp_compressed`): pack `payload` into the blkptr's
    /// inline payload words — no device I/O, no allocation (the `blk_dva` words
    /// carry the payload, not an address). The caller allocates the slot first
    /// (C `dnode_alloc_block`) and re-writes the dnode record after (C
    /// `dnode_sync` + `Objset::sync_dnode_record`).
    ///
    /// `etype`, `compression`, `lsize` and `psize` are taken verbatim from the
    /// received `DRR_WRITE_EMBEDDED` record (C `dmu_write_embedded`), so a
    /// re-send of the reconstructed blkptr is byte-identical to the source.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `psize` exceeds the inline payload size.
    pub fn set_embedded_block(
        &self,
        blkid: u64,
        etype: u8,
        compression: u8,
        lsize: u64,
        psize: u64,
        payload: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        if psize as usize > BPE_PAYLOAD_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut raw = BlkPtrRaw::ZERO; // C: `memset(bp, 0, sizeof (*bp))`
        raw.bpe_set_sizes(lsize, psize);
        raw.blk_prop |= ((compression as u64) & 0x7F) << 32; // compress
        raw.blk_prop |= 1u64 << 39; // `BP_SET_EMBEDDED`
        raw.blk_prop |= ((etype as u64) & 0xFF) << 40; // `BPE_SET_ETYPE`
        raw.blk_prop |= ((self.phys().dn_type as u64) & 0xFF) << 48; // `BP_SET_TYPE`
        raw.blk_prop |= (0u64 & 0x1F) << 56; // `BP_SET_LEVEL(0)`
        raw.blk_prop |= 1u64 << 63; // `BP_SET_BYTEORDER(ZFS_HOST_BYTEORDER)` (LE)
        raw.blk_birth_word[1] = txg.0.max(1); // `BP_SET_LOGICAL_BIRTH(bp, zio->io_txg)`
        raw.bpe_set_payload(&payload[..(psize as usize).min(payload.len())]);
        self.set_block(0, blkid, BlkPtr::from_raw(raw));
        Ok(())
    }

    /// Serialize the block map into the on-disk dnode (C `dnode_sync`):
    ///
    /// 0. **free gate** (C `dnode_sync`: `freeing_dnode = dn_free_txg > 0 &&
    ///    dn_free_txg <= txg`): a dnode being freed in this (or an earlier)
    ///    txg never (re)serializes its blocks — `dnode_sync_free` zeroes the
    ///    record (`memset(dn_phys, 0)` → `dn_type = DMU_OT_NONE`) and drops
    ///    `dn_used` to the dnode record. The unique blocks were already
    ///    collected and released by the caller's free path; the shared ones
    ///    (birth ≤ the snapshot's txg) are holed out of the record, **not**
    ///    rewritten — the other holder still references them on disk;
    /// 1. re-write every **dirty** interior block (its 32 child blkptrs,
    ///    child level before parent — the data blocks were already written);
    /// 2. copy the top-level blkptrs into the dnode tail and refresh
    ///    `dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used`;
    ///
    /// A freshly allocated dnode (`dn_allocated_txg == txg`, C `dnode_sync`
    /// first-alloc path) needs no block (re)serialization: [`Self::allocate`]
    /// already wrote the type / bonus / blkptr count to the record, and a
    /// new dnode has no blocks to sync.
    ///
    /// The caller writes the dnode's 512-byte record (and the superblock)
    /// **after** this returns — never before.
    ///
    /// `dirty` is the set of `(level, blkid)` blocks this txg touched
    /// (the C `dn_dirty_records` list).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the tree exceeds [`MAX_NLEVELS`];
    /// - [`Error::NoSpaceLeft`] / the mapped ZIO error on a write failure.
    pub fn dnode_sync(
        &self,
        dirty: &BTreeSet<(u64, u64)>,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        // Free gate first (C `dnode_sync` → `dnode_sync_free`): a dnode being
        // freed in this (or an earlier) txg syncs to a fully zeroed record —
        // no block may be (re)written, not even a shared one still sitting
        // in the in-memory map (C `dnode_sync_free` memsets the phys, and
        // `dsl_dataset_block_kill` keeps the shared block *on disk* but out
        // of the record, and `dnode_diduse_space(-used)` drops it out of
        // `dn_used`).
        {
            let mut inner = self.inner.lock();
            if inner.free_txg != Txg::INITIAL && inner.free_txg <= txg {
                inner.phys.set_bonuslen(0);
                inner.phys.dn_type = ot::NONE;
                inner.phys.dn_bonustype = ot::NONE;
                inner.phys.dn_nlevels = 0;
                inner.phys.clear_blocks();
                inner.phys.dn_nblkptr = 0;
                inner.phys.dn_maxblkid = 0;
                inner.phys.dn_used = DNODE_BYTES;
                inner.staged.clear();
                inner.dirty_records.clear();
                return Ok(());
            }
        }

        // Snapshot the block map (I/O runs with the dnode lock released —
        // snapshot → write → install, PLAN §4.7). The map is only ever
        // *appended to / upgraded* during this sync, so the slot set is
        // stable across the walk.
        let tree = self.bptree();
        if tree.is_empty() {
            // No blocks: a zeroed extent (C: a freeing dnode syncs to
            // `dn_nlevels == 0`). A bonus-holding dnode must still carry
            // `dn_nblkptr == 1` so C reads the bonus at K2's fixed offset
            // (after exactly one blkptr), not at the core.
            let used = self.space(true);
            let mut inner = self.inner.lock();
            inner.phys.dn_nlevels = 0;
            inner.phys.clear_blocks();
            inner.phys.dn_nblkptr = if inner.phys.dn_bonuslen > 0 { 1 } else { 0 };
            inner.phys.dn_maxblkid = 0;
            inner.phys.dn_used = used;
            return Ok(());
        }

        let top = tree.top_level();
        if top + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        // Honor the dnode's own interior-block geometry (C `dn_indblkshift`):
        // each interior block it (re)serializes carries `indblkptrs` child
        // blkptrs (oxide's 4 KiB default, shift 12 → 32; a C-origin object
        // may be larger, e.g. 17 → 1024).
        let indblkptrs = Self::indblkptrs(&self.phys()) as usize;
        if indblkptrs == 0 {
            return Err(Error::Corrupt);
        }
        let indblkptrs64 = indblkptrs as u64;

        // 1) the interior blocks, child level before parent. Each block's
        //    children are read from a *fresh* snapshot: a child level written
        //    earlier in this walk carries its just-installed blkptrs (C
        //    `dnode_sync` serializes on the live `dn_dbufs`).
        for level in 1..=top {
            let maxblk = tree.level_maxblkid(level);
            for i in 0..=maxblk {
                if !dirty.contains(&(level, i)) {
                    continue; // an untouched interior block stays on disk
                }
                let children = self.bptree();
                let mut buf = vec![0u8; indblkptrs * mem::size_of::<BlkPtrRaw>()];
                for j in 0..indblkptrs {
                    let cbid = i * indblkptrs64 + j as u64;
                    let cbp = children
                        .get(level - 1, cbid)
                        .copied()
                        .unwrap_or(BlkPtr::ZERO);
                    let raw = blkptr_raw_to_bytes(&cbp.to_raw());
                    let off = j * mem::size_of::<BlkPtrRaw>();
                    buf[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
                }
                self.sync_block(level, i, &buf, sb, arc, txg, executor)?;
            }
        }

        // 2) the top-level blkptrs into the dnode tail (the live map: a top
        //    block written in step 1 carries its final blkptr now). A
        //    bonus-holding dnode exposes only `blkptr[0]` in the tail.
        let ntop = (tree.level_maxblkid(top) + 1)
            .min(DN_MAX_NBLKPTR as u64)
            .min(Self::tail_nblkptr(self.phys().dn_bonuslen)) as usize;
        let mut top_bps = Vec::with_capacity(ntop);
        for i in 0..ntop {
            top_bps.push(self.block(top, i as u64).unwrap_or(BlkPtr::ZERO));
        }

        // 3) the accounting fields (C `dnode_sync`).
        let maxblkid = tree.level_maxblkid(0);
        let used = self.space(true);
        let mut inner = self.inner.lock();
        inner.phys.dn_nlevels = (top + 1) as u8;
        for (i, bp) in top_bps.iter().enumerate() {
            inner.phys.set_blkptr(i, *bp);
        }
        inner.phys.dn_nblkptr = ntop as u8;
        inner.phys.dn_maxblkid = maxblkid;
        inner.phys.dn_used = used;
        Ok(())
    }
}
