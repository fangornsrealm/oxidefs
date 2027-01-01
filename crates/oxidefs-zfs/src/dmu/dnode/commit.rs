// SPDX-License-Identifier: MIT OR Apache-2.0
//! The commit path (C `dnode_sync` + `dbuf_write`).

use alloc::boxed::Box;
use oxidefs_arena::AvlTree;
use alloc::vec;

use super::*;

impl Dnode {
    // -- the commit path (C `dnode_sync` + `dbuf_write`) ----------------

    /// Write a dirty block (C `dbuf_write` + `dnode_alloc_block`,
    /// consolidated): if the slot is a hole, allocate pool space for it;
    /// drive the write-through ARC write; store the **final** blkptr in the
    /// bptree. The caller passes the block's full bytes (a data block's
    /// `dblksz`, or an interior block's `indblksize`).
    ///
    /// **C `dmu_write_policy` (dmu.c:2358):** the MOS is compressed
    /// unconditionally (`dmu_objset.c:648` — `os->os_compress =
    /// ZIO_COMPRESS_ON`, → LZ4 in this fork), and C compresses **before**
    /// allocating (`zio_write_compress`): the reservation and the DVA `asize`
    /// are the *stored* size (`arc_write_replicas` → `lz4_stored_size`, the
    /// alloc-unit-rounded compressed size), and a block that does not reach
    /// the 12.5% savings is stored uncompressed at `lsize`. Dataset blocks
    /// (a non-MOS objset, or a legacy single-copy pool) stay at the pool
    /// default — uncompressed.
    ///
    /// A non-hole, non-embedded slot is re-written **in place** (C's DVA
    /// reused) only when the new block's *stored* size fits the old one
    /// (`stored <= prev.psize`) — C's reservation is sized for the block's
    /// then-stored size, and a rewrite within the reserved units is exactly
    /// what C does; a larger stored size re-allocates at a fresh offset and
    /// releases the old allocation (C `dbuf_write` / `dnode_alloc_block`
    /// re-allocate on growth).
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
    ) -> OxideResult<Box<BlkPtr>> {
        let lsize = data.len() as u64;
        let zb = self.bookmark(level, blkid);
        // C `dmu_write_policy`: the MOS (C `dmu_objset.c:648`) is
        // compressed unconditionally (→ LZ4 in this fork); dataset blocks
        // stay at the pool default (off). The "C-model pool" signal is
        // `mos_copies > 1` (the ditto flag), so a legacy single-copy pool —
        // including the test pools that host a *dataset* at objset 1 —
        // stays uncompressed.
        //
        // G-10: a dataset's **explicit** `compression` policy (registered on
        // the shared ARC at mount, keyed by its data-objset — C
        // `dmu_write_policy` / `os->os_compress` set from the dataset's
        // `ds_compress` at objset open) overrides the pool default for its
        // non-MOS data blocks. A `None` lookup (no explicit policy) keeps the
        // pre-G-10 behavior (non-MOS stays uncompressed), so an
        // unregistered dataset is byte-for-byte unchanged.
        let compress = if self.objset == crate::dmu::space::DMU_MOS_OBJSET_ID {
            self.write_compression(sb)
        } else {
            arc.dataset_compress(self.objset).unwrap_or(ZioCompress::Off)
        };
        // The dataset encryption flag (C `dmu_write_policy` + the dataset's
        // `zio_crypt` keyring): a **non-MOS level-0 (leaf) data block** is
        // encrypted iff its objset has a registered dataset key in the ARC
        // (the key registry doubles as the flag — see
        // [`ArcCache::set_dataset_key`]). Interior blocks (`level > 0` —
        // arrays of blkptrs) and the MOS are never encrypted here (documented
        // divergence from C raw-mode, which also encrypts dnode / interior
        // blocks; our dnode records are written raw, so their blkptrs are).
        let crypt = level == 0
            && self.objset != crate::dmu::space::DMU_MOS_OBJSET_ID
            && arc.dataset_key(self.objset).is_some();
        // C compresses *before* allocating: the reservation (below) and the
        // growth test (in place vs re-allocate) both compare the *stored*
        // size — the alloc-unit-rounded compressed size, or `lsize` when the
        // block does not reach the 12.5% savings (the same resolution
        // `arc_write_replicas` applies at write time). An encrypted block
        // stores the ciphertext only (the 16-byte MAC rides in the blkptr's
        // `cksum.w2/w3`), and GCM / CCM are stream modes — `stored == lsize`.
        let stored = match compress {
            ZioCompress::Lz4 => lz4_stored_size(data).map(|s| s as u64).unwrap_or(lsize),
            _ => lsize,
        };
        // Snapshot the previous blkptr — the I/O below runs with the dnode
        // lock released (snapshot → write → install, PLAN §4.7). Boxed (M3
        // kernel-stack budget): 216 B of this frame otherwise.
        let prev = Box::new(self.block(level, blkid).unwrap_or(BlkPtr::ZERO));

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
                let new_bp = Box::new(BlkPtr::from_raw(raw));
                self.set_block(level, blkid, *new_bp);
                return Ok(new_bp);
            }
            // Fallback: the slot is not a hole — but its DVA words are
            // payload, so a regular block must be freshly allocated (with the
            // dnode's objset copy count), at the stored size (C
            // compress-then-allocate).
            let offs = sb.alloc_block_replicas(stored, self.write_copies(sb))?;
            return self.write_regular(
                zb,
                lsize,
                offs,
                level,
                data,
                compress,
                false,
                txg,
                arc,
                executor,
                sb.reserved_bytes(stored),
            );
        }

        let (offs, asize) = if prev.is_hole() {
            // Compress-then-allocate (C `zio_write_compress`): reserve the
            // stored size, not `lsize` — reserving `lsize` but storing
            // `stored` would leak `lsize - stored` per free. The DVA `asize`
            // is the reservation (C `DVA_SET_ASIZE` = `P2ROUNDUP(psize,
            // 2^ashift)` = `reserved_bytes(stored)`).
            let offs = sb
                .alloc_block_replicas(stored, self.write_copies(sb))
                .map_err(|e| e)?;
            (offs, sb.reserved_bytes(stored))
        } else if stored > sb.reserved_bytes(prev.blk_dva[0].asize) {
            // The new stored block outgrows the old **reservation**
            // (`reserved_bytes(prev.blk_dva[0].asize)` — the reserved units,
            // not `prev.psize`; C's `dnode_alloc_block` compares the new psize
            // against the block's reserved asize). Re-writing at the old
            // offset would overflow the reserved units into the next
            // allocation and clobber it (surfacing as the neighbor's
            // `BadChecksum` on the next read). Re-allocate fresh replicas at
            // the new stored size (C `dbuf_write` / `dnode_alloc_block`
            // re-allocate on growth), then release the old allocation(s) at
            // their **reserved** size (the persisted `prev` asize — C frees at
            // the DVA's asize, which is the allocation size, not the current
            // psize).
            // Allocate **before** freeing so a `NoSpaceLeft` leaves the pool
            // (and the still-referenced old block) untouched.
            let reserved = sb.reserved_bytes(prev.blk_dva[0].asize);
            let offs = sb
                .alloc_block_replicas(stored, self.write_copies(sb))
                .map_err(|e| e)?;
            // Release the old block's **every** replica (each reserved space,
            // C `metaslab_free` per copy) so a triplicated slot does not leak
            // two of its three allocations. Each replica is freed on the top
            // its DVA names (C `metaslab_free_dva`). Freeing at the reserved
            // size (not `prev.psize`) is what keeps a shrink-in-place from
            // under-freeing: the reservation occupies `reserved` bytes,
            // whatever the current `psize` is.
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
            sb.free_block_replicas(&prev_dvas, reserved)
                .map_err(|e| e)?;
            (offs, sb.reserved_bytes(stored))
        } else {
            // In place (`stored <= reserved_bytes(prev.asize)`): reuse the old
            // block's existing replicas (however many — 1 for a legacy pool,
            // up to 3 for a ditto pool), on the tops their DVAs name. C
            // re-writes a block in place over its current DVAs within its
            // reserved units; it does not grow a single-copy block into a
            // triplicated one. The `asize` carries the **original** allocation
            // size forward (C `DVA` asize persists across in-place rewrites —
            // only `psize` moves), so a later growth frees the full reserved
            // units rather than the shrunken `psize`.
            // Re-encode into the offset+1 slot form `arc_write_replicas`
            // decodes (an empty DVA stays the `(0, 0)` "no replica" sentinel).
            let offs = [
                Self::replica_slot(&prev.blk_dva[0]),
                Self::replica_slot(&prev.blk_dva[1]),
                Self::replica_slot(&prev.blk_dva[2]),
            ];
            (offs, prev.blk_dva[0].asize)
        };
        self.write_regular(
            zb, lsize, offs, level, data, compress, crypt, txg, arc, executor, asize,
        )
    }

    /// The C `dmu_write_policy` (dmu.c:2358) compression for this dnode's
    /// blocks: the MOS (C `dmu_objset.c:648` — `os->os_compress =
    /// ZIO_COMPRESS_ON`, which this fork resolves to LZ4, `zio_compress.c:107`
    /// — `ZIO_COMPRESS_LZ4_ON_VALUE`) is compressed unconditionally; dataset
    /// level-0 data blocks stay at the pool default (off). A legacy
    /// single-copy pool (`mos_copies == 1` — no ditto shape, so not a C-model
    /// pool) never compresses: its on-disk form has no parity counterpart,
    /// and the test pools host *dataset* dnodes at objset 1, where the
    /// objset test alone would misfire.
    fn write_compression(&self, sb: &DmuSuperblock) -> ZioCompress {
        if self.objset == crate::dmu::space::DMU_MOS_OBJSET_ID && sb.mos_copies() > 1 {
            ZioCompress::Lz4
        } else {
            ZioCompress::Off
        }
    }

    /// The C `dmu_write_policy` copy count for this dnode's blocks: the
    /// copies come from the dnode's **objset** (C `os->os_copies`), not from
    /// the pool — the MOS (C `dmu_objset.c:651` — `os->os_copies =
    /// spa_max_replication(spa)`, the fork's ditto shape) carries the pool's
    /// `mos_copies` (3 on a C-model pool), while a dataset objset stays at
    /// its `copies` property default of **1** (C `copies_changed_cb`;
    /// dataset-data blocks are never triplicated and never read the pool's
    /// ditto field — the [`DmuSuperblock::mos_copies`] field contract).
    fn write_copies(&self, sb: &DmuSuperblock) -> u8 {
        if self.objset == crate::dmu::space::DMU_MOS_OBJSET_ID {
            sb.mos_copies()
        } else {
            1
        }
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
    ///
    /// `compress` is the C `dmu_write_policy` choice for this dnode ([`Self::
    /// write_compression`]); `arc_write_replicas` resolves the stored size
    /// from it (the LZ4 12.5% fallback keeps genuinely incompressible blocks
    /// at OFF exactly as C does). `crypt` marks the block for encryption (the
    /// dataset key is registered in the ARC) — see [`arc_write_replicas`].
    fn write_regular(
        &self,
        zb: Zbookmark,
        lsize: u64,
        dvas: [(u64, u64); 3],
        level: u64,
        data: &[u8],
        compress: ZioCompress,
        crypt: bool,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
        asize: u64,
    ) -> OxideResult<Box<BlkPtr>> {
        // Every non-zero replica gets an independent ARC write and the merged
        // blkptr carries them all (C `zp_copies` replicas, see
        // [`arc_write_replicas`]). The block type is the dnode's object type
        // on **every** data block (C `dbuf_write` → `BP_SET_TYPE(bp,
        // dn->dn_type)`, `zio.c:2009/2119`) — the C image carries it on MOS
        // and dataset blocks alike.
        let final_bp = arc_write_replicas(
            zb,
            lsize,
            &dvas,
            self.phys().dn_type as u8,
            level as u8,
            compress,
            crypt,
            data,
            txg,
            arc,
            executor,
            asize,
        )?;
        self.set_block(level, zb.blkid, *final_bp);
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
        // C `dmu_write_policy`: a spill block is a metadata write (`wp &
        // WP_SPILL`) — compressed (→ LZ4) on a C-model pool (the
        // `mos_copies > 1` ditto signal), like every other MOS block. A
        // **dataset** dnode's spill keeps the dataset's own write policy
        // (compression off, single copy) — the copies/compression both come
        // from the dnode's objset in C, not from the pool.
        let compress = if self.objset == crate::dmu::space::DMU_MOS_OBJSET_ID && sb.mos_copies() > 1
        {
            ZioCompress::Lz4
        } else {
            ZioCompress::Off
        };
        // Compress-then-allocate (C `zio_write_compress`): reserve the
        // stored size — the alloc-unit-rounded compressed size, or `blksz`
        // when the block does not reach the 12.5% savings.
        let stored = match compress {
            ZioCompress::Lz4 => lz4_stored_size(data).map(|s| s as u64).unwrap_or(blksz),
            _ => blksz,
        };
        // The spill block carries the dnode's objset copy count (C
        // `dmu_write_policy`: `zp_copies = os->os_copies` — the MOS
        // `spa_max_replication` ditto shape for a MOS dnode, `copies = 1`
        // for a dataset dnode), and the dnode's object type (C
        // `BP_SET_TYPE(bp, dn->dn_type)`).
        //
        // Spill blocks are dnode **metadata** (bonus / spill) — like dnode
        // records and interior blocks they are *not* encrypted (documented
        // scope: only non-MOS level-0 data blocks are); written unencrypted
        // and read back unencrypted, self-consistent.
        let offs = sb.alloc_block_replicas(stored, self.write_copies(sb))?;
        let final_bp = arc_write_replicas(
            zb,
            blksz,
            &offs,
            self.phys().dn_type as u8,
            0,
            compress,
            false,
            data,
            txg,
            arc,
            executor,
            sb.reserved_bytes(stored),
        )?;
        self.set_spill(*final_bp);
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
        dirty: &AvlTree<(u64, u64), ()>,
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
            // No blocks: a live dnode with an empty extent. C keeps
            // `dn_nlevels == 1` here — the fork's `dnode_sync` sets it on
            // first alloc (`dnode_sync.c:733`) and only the `dnode_sync_free`
            // memset drops it to 0 (`dnode_sync.c:600`); every empty dnode in
            // `img2_0.img` decodes `nlvl=1` (obj 32 `DSL_DIR` bonus=256,
            // obj 33 `DSL_PROPS`, the empty SMs). A bonus-holding dnode must
            // still carry `dn_nblkptr == 1` so C reads the bonus at K2's
            // fixed offset (after exactly one blkptr), not at the core.
            //
            // `dn_used == 0`, never `space(true)`: C charges `dn_used`
            // from real blocks only — `dnode_diduse_space` is driven by
            // `bp_get_dsize_sync` (the `DVA_GET_ASIZE` sum over the DVAs),
            // and the bonus is **never** charged (the fork maintains
            // `dn_used` purely through those increments; `dnode_space`
            // includes the bonus, `dn_used` does not). This branch is the
            // no-entry case; the drained-space-map case (body freed, the
            // slots left as holes — a non-empty map, the bonus header still
            // in the bonus) reaches the same `dn_used == 0` through the
            // non-empty branch's bonus exclusion below (both match C's
            // empty metaslab space maps: `img2_0.img` SMs 259-263 decode
            // `used=0x0` with a 320-byte bonus; the old `space(true)` form
            // wrote `bonuslen` here).
            let mut inner = self.inner.lock();
            if inner.phys.dn_bonuslen > 0 {
                // Bonus-holding dnode: the bonus occupies `tail[128..448]`
                // (the region `blkptr[1]`/`blkptr[2]` would hold), so only
                // `blkptr[0]` is exposed in the tail (see `tail_nblkptr`).
                // Clear just that slot — `clear_blocks` would zero
                // `tail[0..384]` and destroy the bonus, but a live dnode's
                // bonus must survive its sync: C `dnode_sync` never touches
                // `dn_bonus` (only the object-free path's `dnode_sync_free`
                // memset does). Without this the receive's past-EOF `DRR_FREE`
                // (sent before the object's `DRR_WRITE`, into an empty block
                // map) would zero the bonus out from under the record.
                inner.phys.set_blkptr(0, BlkPtr::ZERO);
                inner.phys.dn_nlevels = 1; // C keeps live dnodes at level 1
                inner.phys.dn_nblkptr = 1;
                inner.phys.dn_maxblkid = 0;
                inner.phys.dn_used = 0;
            } else {
                inner.phys.clear_blocks(); // zeros the tail + nlevels/nblkptr/maxblkid
                inner.phys.dn_nlevels = 1; // C keeps live dnodes at level 1 (see above)
                inner.phys.dn_nblkptr = 0;
                inner.phys.dn_used = 0;
            }
            return Ok(());
        }

        let top = tree.top_level();
        if top + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        // Expand the dirty set to include **every** ancestor of each dirty
        // leaf (C `dbuf_will_dirty` holds the parent — and, by induction, the
        // full ancestor chain — at dirty-time, so the dirty-record tree is
        // complete). The caller's set captures the ancestors *before* a write
        // promotes the tree; a freshly inserted interior slot (a
        // `dnode_increase_indirection` ancestor) is not in it, so add it now
        // (post-promotion) so its (re)serialization below is not skipped.
        // M3 kernel-stack budget (2026-12-20): hold ONE `DnodePhys` by-value
        // (512 B) instead of the 3 separate `self.phys()` temporaries the
        // original made (lines that read `indblkptrs`, `tail_nblkptr`, and
        // the top-level `nblkptr`) — 3 × 512 B of redundant stack spills
        // were the bloat in this 1.5 KiB frame (the disasm of the DslExecutor
        // monomorphization shows the max rsp offset at 1216 B).
        let phys = self.phys();
        let indblkptrs64_exp = Self::indblkptrs(&phys);
        let mut dirty = dirty.clone();
        let level0: Vec<u64> = dirty
            .iter()
            .filter(|((l, _), _)| *l == 0)
            .map(|((_, b), _)| b)
            .collect();
        for blkid in &level0 {
            for l in 1..=top {
                let anc = Self::ancestor_of(*blkid, 0, l, indblkptrs64_exp);
                let _ = dirty.insert((l, anc), ());
            }
        }

        // Honor the dnode's own interior-block geometry (C `dn_indblkshift`):
        // each interior block it (re)serializes carries `indblkptrs` child
        // blkptrs (oxide's default shift 17 → 1024; a C-origin object at
        // the shift-12 minimum → 32).
        let indblkptrs = Self::indblkptrs(&phys) as usize;
        if indblkptrs == 0 {
            return Err(Error::Corrupt);
        }
        let indblkptrs64 = indblkptrs as u64;

        // 1) the interior blocks, child level before parent. Each block's
        //    children are read from a *fresh* snapshot: a child level written
        //    earlier in this walk carries its just-installed blkptrs (C
        //    `dnode_sync` serializes on the live `dn_dbufs`).
        //
        // A slot is (re)serialized iff it is marked dirty **or** one of its
        // children was dirtied in this txg (C `dbuf_will_dirty` attaches a
        // child's dirty record to its parent's `dr_children`, and
        // `dbuf_write_ready`'s `*db->db_blkptr = *bp` then writes the parent
        // with the child's final blkptr). The caller's `dirty` set captures
        // the ancestors *before* a write promotes the tree, so a freshly
        // inserted interior slot (a `dnode_increase_indirection` ancestor) is
        // not in it — but its child is, and the slot must still be written.
        // A slot with neither is untouched and stays on disk.
        // A reused serialization scratch (one allocation for the whole
        // interior walk, not one per slot — the C `dnode_sync` serializes
        // into the dnode's preallocated `dbuf` buffers, not a fresh heap
        // buffer per interior block).
        let mut buf = vec![0u8; indblkptrs * mem::size_of::<BlkPtrRaw>()];
        for level in 1..=top {
            let maxblk = tree.level_maxblkid(level);
            for i in 0..=maxblk {
                let dirty_child = (0..indblkptrs as u64).any(|j| {
                    dirty.find((level - 1, i * indblkptrs64 + j)).is_some()
                });
                let self_dirty = dirty.find((level, i)).is_some();
                if !self_dirty && !dirty_child {
                    continue; // an untouched interior block stays on disk
                }
                let children = self.bptree();
                for j in 0..indblkptrs {
                    let cbid = i * indblkptrs64 + j as u64;
                    let cbp = children
                        .get(level - 1, cbid)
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
            .min(Self::tail_nblkptr(phys.dn_bonuslen)) as usize;
        let mut top_bps = Vec::with_capacity(ntop);
        for i in 0..ntop {
            top_bps.push(self.block(top, i as u64).unwrap_or(BlkPtr::ZERO));
        }

        // 3) the accounting fields (C `dnode_sync`). `dn_used` never
        //    charges the bonus (C maintains it incrementally —
        //    `dnode_diduse_space` from `bp_get_dsize_sync` = block bytes
        //    only), so subtract `space(true)`'s bonus term — kept for the
        //    objset-level `refresh_used` accounting. A fully holed body
        //    (a drained space map, freed slots still mapped as holes)
        //    reads `dn_used == 0` through this branch.
        let maxblkid = tree.level_maxblkid(0);
        let used = self.space(true) - phys.dn_bonuslen as u64;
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
