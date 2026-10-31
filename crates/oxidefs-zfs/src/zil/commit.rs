//! Layer 6 — ZIL commit engine (write path).
//!
//! The port of the `zil_commit` / LWB surface (`zil_lwb_plan`,
//! `zil_alloc_lwb`, `zil_lwb_assign`, `zil_lwb_write_issue`,
//! `zil_lwb_write_done`, `zil_sync`, `zil_clean`, `zil_alloc_lwb`,
//! `zil_free_lwb`). MVP: synchronous, single-threaded commit on the caller
//! thread (PLAN §4.2) — the LWB is planned, the itxs assigned (seq + data
//! resolved), the block written through the Layer-1 pipeline and
//! **acknowledged durable before `commit` returns** (the D04 fsync
//! guarantee), then the `zh_log` chain is advanced and the itxs are marked
//! synced / their callbacks fired.
//!
//! Block layout (the slim form, `abi` module): the [`ZilChain`] sits at
//! offset 0 (`zc_nused` counts it), the records follow at
//! [`ZilChain::SIZE`] .. `zc_nused`, and the rest of the block is zero
//! padding. The chain is built newest-first (a new block is prepended to the
//! head, [`ZilChain::zc_next_blk`] = the previous head, a hole ends the
//! chain), so a single `commit` is an O(new-blocks) write with no tail
//! rewrite.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::dmu::space::DmuSuperblock;
use crate::io::api::zio_write_phys;
use crate::io::blkptr::{BlkPtr, Dva};
use crate::io::eck::ZEC_MAGIC;
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;
use crate::zil::abi::{
    LrWrite, LwbState, WrState, ZilChain, TX_WRITE, ZIL_MIN_BLKSZ, ZIL_REPLAY_NEEDED,
};
use crate::zil::zlog::{GetWriteData, Itx, Lwb, Zilog};

/// The `LWB_FLAG_SLIM` flag value (re-exported for the block-builder).
const LWB_FLAG_SLIM: u32 = 1 << 0;

/// Map a ZIO error class to the workspace error (the C `zio_error → errno`).
fn zio_err(e: ZioError) -> Error {
    e.to_oxidefs_error()
}

/// The LWB block size: the pool ceiling clamped to the ZIL minimum.
#[must_use]
pub fn lwb_size(zl: &Zilog) -> u64 {
    core::cmp::max(zl.max_block_size, ZIL_MIN_BLKSZ)
}

impl Zilog {
    // -- allocation (C `zil_alloc_lwb` / `zil_free_lwb`) -------------------

    /// `zil_alloc_lwb(zl, txg)` — allocate a fresh LWB block from the pool.
    ///
    /// The block is taken from the pool's allocatable space (SLOG deferred —
    /// PLAN §2) and recorded in `zl_lwb_list`. The size is the pool ceiling
    /// (clamped to [`ZIL_MIN_BLKSZ`]); `min_sz` is the flexible-allocation
    /// floor (the MVP does not flex, but the field is kept for ABI).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full.
    pub fn lwb_alloc(&mut self, sb: &mut DmuSuperblock, txg: u64) -> OxideResult<usize> {
        let sz = lwb_size(self);
        let min_sz = core::cmp::min(sz, 16384);
        let (vdev, offset) = sb.alloc_block(sz)?;
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: sz,
            vdev,
            offset,
            gang: false,
        };
        bp.lsize = sz;
        bp.psize = sz;
        let lwb = Lwb::new(bp, LWB_FLAG_SLIM, min_sz, sz, txg);
        self.lwbs.push(lwb);
        self.lwb_inflight[txg as usize & 3] += 1;
        self.lwb_max_issued_txg = core::cmp::max(self.lwb_max_issued_txg, txg);
        Ok(self.lwbs.len() - 1)
    }

    /// `zil_free_lwb(lwb)` — release the pool space of an LWB block.
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: the block's region not allocated
    /// (a double-free, or an out-of-model top vdev — the K7-4 limit).
    pub fn lwb_free(&mut self, sb: &mut DmuSuperblock, lwb: &Lwb) -> OxideResult<()> {
        let off = lwb.blk.blk_dva[0].offset;
        let vdev = lwb.blk.blk_dva[0].vdev;
        if off != 0 {
            sb.free_block(vdev, off, lwb.sz)?;
        }
        Ok(())
    }

    // -- commit (C `zil_commit` / `zil_commit_impl`) -----------------------

    /// `zil_commit(zl, foid)` — batch the pending itxs into LWB(s), write
    /// them durably, and acknowledge.
    ///
    /// The caller (ZPL / ZVOL fsync or `O_SYNC` write) invokes this after
    /// `dmu_tx_commit` attached the itxs via [`Zilog::itx_assign`]. It
    /// returns **only after the LWB write is durable** (PLAN §2 MVP
    /// durability contract) — the data the records describe is thus
    /// replay-able against the (old) data before the caller proceeds.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full, or a single record
    ///   exceeds the per-block record budget (`zil_max_log_data`);
    /// - the mapped ZIO error on a durable write failure.
    pub fn commit(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
        txg: u64,
        foid: u64,
        _commit: bool,
    ) -> OxideResult<()> {
        if !self.sync_enabled {
            return Ok(());
        }
        if self.suspend > 0 {
            // `zil_suspend`: the commit is deferred; the itxs stay in the
            // itxg slots for `zil_resume` + a later commit to drain.
            return Ok(());
        }

        // Pull the target file's async writes into the sync list (C
        // `zil_commit` → `zil_async_to_sync(zl, foid)`).
        if foid != 0 {
            self.async_to_sync(foid);
        }

        // `zil_get_commit_list(zl)`.
        let _wtxg = self.get_commit_list();
        if self.itx_commit_list.is_empty() {
            return Ok(());
        }

        // `zil_max_log_data(zl, 0)` — the per-block record budget (the slim
        // chain at the head consumes `ZIL_CHAIN` bytes).
        let usable = self.max_log_data(0);

        // `zil_lwb_plan`: partition the commit list into per-block chunks.
        let commit_list = core::mem::take(&mut self.itx_commit_list);
        let mut chunks: Vec<Vec<Itx>> = Vec::new();
        let mut cur: Vec<Itx> = Vec::new();
        let mut cur_size = 0u64;
        for mut itx in commit_list {
            let full = itx.full_size();
            if full > usable {
                // A single record larger than any block (C: ENOSPC).
                for prev in &mut cur {
                    fire_callbacks(prev, -1);
                }
                fire_callbacks(&mut itx, -1);
                return Err(Error::NoSpaceLeft);
            }
            if !cur.is_empty() && cur_size + full > usable {
                chunks.push(core::mem::take(&mut cur));
                cur_size = 0;
            }
            cur.push(itx);
            cur_size += full;
        }
        if !cur.is_empty() {
            chunks.push(cur);
        }

        // `zil_lwb_write_issue` for each chunk, oldest → newest. Each new
        // block is prepended to the head of the chain (newest = head), so a
        // crash mid-commit leaves a valid, replay-able prefix.
        let mut head = self.header.log();
        // Every LWB allocated for this commit, in allocation order. On any
        // mid-commit failure these are all rolled back (callbacks fired with
        // the error, blocks freed, LWBs removed) so no fsync waiter hangs and
        // no block leaks — including chunks that already wrote durably.
        let mut written: Vec<usize> = Vec::new();
        let mut fail: Option<Error> = None;
        for chunk in chunks {
            // `zil_lwb_assign`: assign the itxs (seq) to a fresh LWB.
            let mut itxs = chunk;
            for itx in &mut itxs {
                self.lr_seq += 1;
                itx.set_seq(self.lr_seq);
            }
            let idx = self.lwb_alloc(sb, txg)?;
            self.lwbs[idx].itxs = itxs;
            self.lwbs[idx].max_txg = txg;
            self.lwbs[idx].state = LwbState::Ready;
            // `zil_lwb_add_txg` (inlined: the receiver and the `lwb` argument
            // both borrow `self`, so the C helper is applied directly).
            self.lwbs[idx].max_txg = core::cmp::max(self.lwbs[idx].max_txg, txg);
            self.dirty(txg);
            written.push(idx);

            // Serialize the block (slim: chain at the head). A `get_data`
            // error is a mid-commit failure (rolled back below).
            let buf = match build_lwb_block(
                &self.lwbs[idx],
                head,
                self.objset_id,
                self.get_data.as_deref(),
            ) {
                Ok(buf) => buf,
                Err(e) => {
                    fail = Some(e);
                    break;
                }
            };

            // Write it durable through the Layer-1 pipeline.
            let offset = self.lwbs[idx].blk.blk_dva[0].offset;
            let sz = self.lwbs[idx].sz;
            let z = zio_write_phys(Txg::from_u64(txg), ZioPriority::SyncWrite, offset, sz);
            z.set_data(&buf);
            let err = z.execute(executor);
            if !err.is_ok() {
                fail = Some(zio_err(err));
                break;
            }

            // `zil_lwb_write_done` (success): the block is durable.
            self.lwbs[idx].state = LwbState::WriteDone;
            head = self.lwbs[idx].blk;
        }

        if let Some(e) = fail {
            // A mid-commit failure: roll back every LWB allocated for this
            // commit. Fire each itx's callback with the error (waking the
            // fsync waiter) and release each block — including the chunks that
            // already wrote durably — so nothing hangs and no block leaks.
            // The header was not advanced, so none of these blocks is linked
            // into a reachable chain; freeing them is safe.
            for &idx in &written {
                for itx in &mut self.lwbs[idx].itxs {
                    fire_callbacks(itx, -e.to_errno());
                }
                let off = self.lwbs[idx].blk.blk_dva[0].offset;
                let vdev = self.lwbs[idx].blk.blk_dva[0].vdev;
                let sz = self.lwbs[idx].sz;
                if off != 0 {
                    // Best-effort: the commit already failed with `e`, which
                    // is the error that matters; a free that cannot be
                    // honored (e.g. an out-of-model top vdev) does not
                    // supersede it.
                    let _ = sb.free_block(vdev, off, sz);
                }
            }
            // The rolled-back LWBs are the last `written.len()` entries
            // (`lwb_alloc` pushes in order and nothing else mutates `lwbs`
            // between allocations).
            self.lwbs.truncate(self.lwbs.len() - written.len());
            return Err(e);
        }

        // All chunks written durable. Advance the chain head to the newest
        // block (C `zil_lwb_commit`).
        self.header.set_log(head);
        self.dirty(txg);
        // A crash before the next open must re-apply these records (C
        // `zil_lwb_commit` sets `ZIL_REPLAY_NEEDED` on the durable path).
        self.header.zh_flags |= ZIL_REPLAY_NEEDED;

        // `zil_itx_destroy(itx, 0)` — fire the commit callbacks (the fsync
        // waiter is woken here, after the durable write).
        for &idx in &written {
            for itx in &mut self.lwbs[idx].itxs {
                fire_callbacks(itx, 0);
            }
        }
        Ok(())
    }

    // -- txg lifecycle (C `zil_sync` / `zil_clean`) ------------------------

    /// `zil_sync(zl, txg)` — the pool's txg-sync hook: mark the itxs of `txg`
    /// synced and advance `zh_replay_seq` past every LWB fully contained in
    /// txgs ≤ `txg`. The log blocks are **not** freed here (that is
    /// [`Zilog::clean`]).
    pub fn sync(&mut self, txg: u64) {
        self.last_synced_txg = core::cmp::max(self.last_synced_txg, txg);
        let max_seq = self
            .lwbs
            .iter()
            .filter(|lwb| lwb.max_txg <= txg)
            .map(lwb_max_seq)
            .max()
            .unwrap_or(0);
        self.header.zh_replay_seq = core::cmp::max(self.header.zh_replay_seq, max_seq);
    }

    /// `zil_clean(zl, txg)` — free the log blocks whose records are all in
    /// txgs ≤ `txg` (i.e. the itxs are synced, so a crash can no longer
    /// replay them). A block with an un-synced (un-replay-able) record is
    /// **never** freed.
    ///
    /// Note: this does **not** yet consult `zh_claim_txg` — the origin-side
    /// gate that keeps a block claimed by a clone (see [`Self::claim`]) out
    /// of the origin's reclaim. That gate lands with the DSL K5 clone path
    /// (the only producer of claimed blocks); until then the clone is the
    /// sole freeer of a claimed block, so the invariant holds.
    pub fn clean(&mut self, sb: &mut DmuSuperblock, txg: u64) -> OxideResult<()> {
        // Only free blocks whose every record is ≤ `txg` *and* the pool has
        // synced up to `txg` (the caller runs `sync(txg)` first — the C
        // `spa_sync` ordering).
        let freeable = self.last_synced_txg >= txg;
        if !freeable {
            return Ok(());
        }
        let freed: Vec<(u64, u64, u64)> = self
            .lwbs
            .iter()
            .filter(|lwb| lwb.max_txg <= txg)
            .map(|lwb| (lwb.blk.blk_dva[0].vdev, lwb.blk.blk_dva[0].offset, lwb.sz))
            .collect();
        for (vdev, offset, sz) in freed {
            sb.free_block(vdev, offset, sz)?;
        }
        self.lwbs.retain(|lwb| lwb.max_txg > txg);
        // Re-point the chain head at the first surviving (oldest) block.
        if let Some(first) = self.lwbs.first() {
            self.header.set_log(first.blk);
        } else if !self.header.log().is_hole() {
            // The chain was non-empty, so the header pointed at a real
            // block: clear it to a hole. If it already points at a hole
            // (an empty log), leave `zh_log` byte-for-byte alone: on a
            // little-endian host `BlkPtr::ZERO` encodes the byte-order
            // bit, so re-pointing a hole at `BlkPtr::ZERO` would flip a
            // bit in `zh_log` and dirty the objset dnode on every sync
            // (C leaves an all-zero `zh_log` untouched).
            self.header.set_log(BlkPtr::ZERO);
        }
        Ok(())
    }
}

/// `itx_destroy(itx, err)` — fire (and clear) the itx's callback.
fn fire_callbacks(itx: &mut Itx, code: i32) {
    if let Some(cb) = itx.itx_callback.take() {
        cb(code);
    }
}

/// The highest record seq in an LWB (its block `zc_seq`).
pub fn lwb_max_seq(lwb: &Lwb) -> u64 {
    lwb.itxs.iter().map(Itx::seq).max().unwrap_or(0)
}

/// Serialize an LWB into its on-disk block (the slim form): the
/// [`ZilChain`] at offset 0 (`zc_nused` counts it), the records at
/// [`ZilChain::SIZE`] .. `zc_nused`, and zero padding to the block size.
///
/// For a `TX_WRITE` the write data is resolved here:
/// - `WR_COPIED` — the data is already inline in the record;
/// - `WR_NEED_COPY` — fetched via [`GetWriteData`] (appended after the
///   record);
/// - `WR_INDIRECT` — [`GetWriteData`] fills `lr_blkptr`, which is written
///   back into the record.
///
/// # Errors
///
/// - [`Error::NotSupported`] — a fetched/indirect write but no `get_data`
///   callback is registered;
/// - the error the `get_data` callback returns.
fn build_lwb_block(
    lwb: &Lwb,
    next_bp: BlkPtr,
    objset_id: u64,
    get_data: Option<&(dyn GetWriteData + Send)>,
) -> OxideResult<Vec<u8>> {
    let sz = lwb.sz as usize;
    let mut buf = vec![0u8; sz];
    let mut off = ZilChain::SIZE;
    let mut max_seq = 0u64;

    for itx in &lwb.itxs {
        let mut prefix_owned: Option<Vec<u8>> = None;
        let mut data: Option<Vec<u8>> = None;
        if itx.txtype_nci() == TX_WRITE {
            let dlen = itx.full_size().saturating_sub(itx.reclen()) as usize;
            match itx.itx_wr_state {
                WrState::Copied => {
                    // The data is inline in the record (`itx.lr`).
                }
                WrState::NeedCopy => {
                    let mut lrw = LrWrite::from_bytes(&itx.lr);
                    let oid = lrw.lr_foid & 0xFFFF_FFFF_FFFF;
                    let gd = get_data.ok_or(Error::NotSupported)?;
                    let mut d = vec![0u8; dlen];
                    gd.get_data(
                        oid,
                        lrw.lr_offset,
                        lrw.lr_length,
                        itx.itx_gen,
                        &mut lrw,
                        &mut d,
                    )?;
                    // C `zil_lwb_commit`: `lrb->lrc_reclen += dlen` — the
                    // on-disk record extent must span the appended in-band
                    // data (the replay walk advances records by `lrc_reclen`).
                    lrw.common.lrc_reclen += d.len() as u64;
                    prefix_owned = Some(lrw.to_bytes());
                    data = Some(d);
                }
                WrState::Indirect => {
                    let mut lrw = LrWrite::from_bytes(&itx.lr);
                    let oid = lrw.lr_foid & 0xFFFF_FFFF_FFFF;
                    if let Some(gd) = get_data {
                        gd.get_data(
                            oid,
                            lrw.lr_offset,
                            lrw.lr_length,
                            itx.itx_gen,
                            &mut lrw,
                            &mut [],
                        )?;
                    }
                    prefix_owned = Some(lrw.to_bytes());
                }
            }
        }
        let prefix = prefix_owned.as_deref().unwrap_or(&itx.lr);
        buf[off..off + prefix.len()].copy_from_slice(prefix);
        if let Some(d) = &data {
            buf[off + prefix.len()..off + prefix.len() + d.len()].copy_from_slice(d);
        }
        off += prefix.len() + data.as_ref().map(Vec::len).unwrap_or(0);
        max_seq = core::cmp::max(max_seq, itx.seq());
    }

    let mut chain = ZilChain::zeroed();
    chain.zc_next_blk = next_bp.to_raw();
    chain.zc_nused = off as u64;
    chain.set_words([0, 0, objset_id, max_seq]);
    chain.zc_eck.zec_magic = ZEC_MAGIC;
    buf[..ZilChain::SIZE].copy_from_slice(&chain.to_bytes());
    Ok(buf)
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::io::blkptr::BlkPtr;
    use crate::io::eck::ZEC_MAGIC;
    use crate::io::{Zio, ZioError, ZioExecutor};
    use crate::zil::abi::{
        LrSetattr, LrTruncate, LrWrite, WrState, ZilChain, TX_SETATTR, TX_TRUNCATE,
        ZIL_REPLAY_NEEDED,
    };
    use crate::zil::testutil::*;
    use crate::zil::zlog::Zilog;

    /// (a) A single itx commits to one durable LWB: the block is written
    /// byte-exact (chain + record), `zh_log` advances, the flag is set, and
    /// the commit callback fires with 0 **after** the durable write.
    #[test]
    fn commit_single_itx_durable() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);

        let lr = truncate_rec(100, 0, 512);
        let cb: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let cb2 = cb.clone();
        let itx = make_itx(
            lr.clone(),
            WrState::Indirect,
            Some(Box::new(move |code| *cb2.lock().unwrap() = Some(code))),
        );
        zl.itx_assign(itx, TXG);

        let free_before = pool.sb.free_space();
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();

        // The fsync-waiter callback fired with success (0), post-write.
        assert_eq!(*cb.lock().unwrap(), Some(0));
        // One LWB, sized to the block ceiling; the pool consumed exactly it.
        assert_eq!(zl.lwbs.len(), 1);
        let lwb = &zl.lwbs[0];
        assert_eq!(lwb.sz, BLOCK_SIZE);
        assert_eq!(pool.sb.free_space(), free_before - BLOCK_SIZE);
        // `zh_log` points at the block; `ZIL_REPLAY_NEEDED` is set.
        let head = zl.header.log();
        assert!(!head.is_hole());
        assert_eq!(head.blk_dva[0].offset, lwb.blk.blk_dva[0].offset);
        assert_ne!(zl.header.zh_flags & ZIL_REPLAY_NEEDED, 0);

        // Byte-exact device image: chain magic, seq, objset, nused, record.
        let off = lwb.blk.blk_dva[0].offset;
        let block = pool.read(off, lwb.sz as usize);
        let chain = ZilChain::from_bytes(&block[..ZilChain::SIZE]);
        assert_eq!(chain.zc_eck.zec_magic, ZEC_MAGIC);
        assert_eq!(chain.seq(), 1);
        assert_eq!(chain.words()[2], OBJSET_ID);
        assert_eq!(chain.zc_nused, (ZilChain::SIZE + lr.len()) as u64);
        let rec = LrTruncate::from_bytes(&block[ZilChain::SIZE..]);
        assert_eq!(rec.common.lrc_txtype, TX_TRUNCATE);
        assert_eq!(rec.common.lrc_seq, 1);
        assert_eq!(rec.lr_foid, 100);
        assert_eq!(rec.lr_length, 512);
    }

    /// (b) Concurrent itxs batch into a single LWB with ascending seqs.
    #[test]
    fn commit_batches_itxs_into_one_lwb() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);

        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();

        assert_eq!(zl.lwbs.len(), 1);
        let lwb = &zl.lwbs[0];
        assert_eq!(lwb.itxs.len(), 2);
        assert_eq!(lwb.itxs[0].seq(), 1);
        assert_eq!(lwb.itxs[1].seq(), 2);

        let block = pool.read(lwb.blk.blk_dva[0].offset, lwb.sz as usize);
        let chain = ZilChain::from_bytes(&block[..ZilChain::SIZE]);
        assert_eq!(chain.seq(), 2);
        assert_eq!(chain.zc_nused, (ZilChain::SIZE + 56 + 112) as u64);

        let r1 = LrTruncate::from_bytes(&block[ZilChain::SIZE..]);
        assert_eq!(r1.common.lrc_txtype, TX_TRUNCATE);
        assert_eq!(r1.common.lrc_seq, 1);
        let r2 = LrSetattr::from_bytes(&block[ZilChain::SIZE + 56..]);
        assert_eq!(r2.common.lrc_txtype, TX_SETATTR);
        assert_eq!(r2.common.lrc_seq, 2);
        assert_eq!(r2.lr_mode, 0o644);
    }

    /// (c) Records that don't jointly fit a block split across LWBs; the chain
    /// is built newest-first and each block carries its own seq.
    #[test]
    fn commit_splits_oversized_records() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        let usable = zl.max_log_data(0);
        // Each record is > usable/2 (so the pair won't fit one block) but
        // each individually fits.
        let rec_size = usable / 2 + 100;
        let data = vec![0xABu8; (rec_size - 192) as usize];
        zl.itx_assign(
            make_itx(write_rec_copied(100, 0, &data), WrState::Copied, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(
                write_rec_copied(100, rec_size, &data),
                WrState::Copied,
                None,
            ),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();

        assert_eq!(zl.lwbs.len(), 2);
        let b0 = &zl.lwbs[0]; // oldest
        let b1 = &zl.lwbs[1]; // newest (head)
        assert_eq!(zl.header.log().blk_dva[0].offset, b1.blk.blk_dva[0].offset);

        let c1 = ZilChain::from_bytes(&pool.read(b1.blk.blk_dva[0].offset, ZilChain::SIZE));
        let c0 = ZilChain::from_bytes(&pool.read(b0.blk.blk_dva[0].offset, ZilChain::SIZE));
        // Chain: b1 (seq 2) → b0 (seq 1) → hole.
        assert_eq!(c1.seq(), 2);
        assert_eq!(c0.seq(), 1);
        assert_eq!(
            BlkPtr::from_raw(c1.zc_next_blk).blk_dva[0].offset,
            b0.blk.blk_dva[0].offset
        );
        assert!(BlkPtr::from_raw(c0.zc_next_blk).is_hole());
    }

    /// (b2) `WR_NEED_COPY`: the data is fetched via `get_data` at commit and
    /// appended in-band; the durable record's `lrc_reclen` spans it (the C
    /// `zil_lwb_commit` `lrb->lrc_reclen += dlen` invariant).
    #[test]
    fn commit_need_copy_appends_data_reclen_spans() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        let payload = vec![0xC7u8; 104];
        zl.get_data = Some(Box::new(FakeGetData::new(payload.clone())));
        zl.itx_assign(
            make_itx(
                write_rec(100, 0, payload.len() as u64),
                WrState::NeedCopy,
                None,
            ),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();

        let off = zl.lwbs[0].blk.blk_dva[0].offset;
        let lwb_sz = zl.lwbs[0].sz;
        let block = pool.read(off, lwb_sz as usize);
        let chain = ZilChain::from_bytes(&block[..ZilChain::SIZE]);
        assert_eq!(chain.zc_nused, (ZilChain::SIZE + 192 + 104) as u64);
        // The 192-byte prefix carries the (grown) reclen; the data follows.
        let prefix =
            LrWrite::from_bytes(&block[ZilChain::SIZE as usize..ZilChain::SIZE as usize + 192]);
        assert_eq!(prefix.common.lrc_reclen, 192 + 104);
        let ondisk_data = &block[(ZilChain::SIZE + 192) as usize..(ZilChain::SIZE + 296) as usize];
        assert_eq!(ondisk_data, payload.as_slice());
    }

    /// (d) `sync(N)` then `clean(N)` frees exactly the blocks at txg ≤ N.
    #[test]
    fn sync_clean_frees_synced_blocks() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        assert_eq!(zl.lwbs.len(), 1);

        let free_before = pool.sb.free_space();
        zl.sync(TXG);
        assert_eq!(zl.header.zh_replay_seq, 1);
        zl.clean(&mut pool.sb, TXG).unwrap();

        assert_eq!(zl.lwbs.len(), 0);
        assert_eq!(pool.sb.free_space(), free_before + BLOCK_SIZE);
        assert!(zl.header.log().is_hole());
    }

    /// (e) `clean` never frees a block whose records are in an un-synced txg;
    /// it frees only the synced blocks and re-points the chain head.
    #[test]
    fn clean_keeps_unsynced_blocks() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        // Block A at txg 1, block B at txg 2.
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            1,
        );
        zl.commit(&mut pool.sb, &pool.dev, 1, 0, false).unwrap();
        zl.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            2,
        );
        zl.commit(&mut pool.sb, &pool.dev, 2, 0, false).unwrap();
        assert_eq!(zl.lwbs.len(), 2);
        let off_b = zl.lwbs[1].blk.blk_dva[0].offset;

        let free_before = pool.sb.free_space();
        zl.sync(1);
        zl.clean(&mut pool.sb, 1).unwrap();

        // Block A (txg 1) freed; block B (txg 2) kept and is the new head.
        assert_eq!(zl.lwbs.len(), 1);
        assert_eq!(zl.lwbs[0].blk.blk_dva[0].offset, off_b);
        assert_eq!(pool.sb.free_space(), free_before + BLOCK_SIZE);
        assert_eq!(zl.header.log().blk_dva[0].offset, off_b);
    }

    /// (f) A mid-commit write failure rolls back **every** LWB of the commit —
    /// including chunks that already wrote durably: each itx's callback fires
    /// with an error (no fsync waiter hangs) and every allocated block is
    /// freed (no leak). The 2nd write is made to fail, so the 1st chunk
    /// succeeds and the 2nd fails.
    #[test]
    fn commit_midfailure_rolls_back_all_chunks() {
        use core::sync::atomic::{AtomicUsize, Ordering as AO};

        /// A `ZioExecutor` that fails on the 2nd `write` (and only it).
        struct FailSecondWrite {
            inner: crate::io::zio::MockExecutor,
            writes: AtomicUsize,
        }
        impl ZioExecutor for FailSecondWrite {
            fn read(&self, zio: &Zio) -> Result<(), ZioError> {
                self.inner.read(zio)
            }
            fn write(&self, zio: &Zio) -> Result<(), ZioError> {
                if self.writes.fetch_add(1, AO::SeqCst) == 1 {
                    return Err(ZioError::Io);
                }
                self.inner.write(zio)
            }
            fn flush(&self) -> Result<(), ZioError> {
                self.inner.flush()
            }
        }

        let mut pool = Pool::new();
        let executor = FailSecondWrite {
            inner: crate::io::zio::MockExecutor::new(VDEV_SIZE as usize),
            writes: AtomicUsize::new(0),
        };
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        let usable = zl.max_log_data(0);
        // Two records that don't jointly fit a block → two LWB chunks.
        let rec_size = usable / 2 + 100;
        let data = vec![0xABu8; (rec_size - 192) as usize];

        // Collect every itx callback's error code so we can assert both fired.
        let codes: Arc<Mutex<Vec<i32>>> = Arc::new(Mutex::new(Vec::new()));
        for off in [0u64, rec_size] {
            let lr = write_rec_copied(100, off, &data);
            let c = codes.clone();
            zl.itx_assign(
                make_itx(
                    lr,
                    WrState::Copied,
                    Some(Box::new(move |code| c.lock().unwrap().push(code))),
                ),
                TXG,
            );
        }

        let free_before = pool.sb.free_space();
        let err = zl.commit(&mut pool.sb, &executor, TXG, 0, false);
        assert!(err.is_err(), "the 2nd write must fail the commit");

        // Both itx callbacks fired with an error — no fsync waiter was left
        // hanging on the (rolled-back) chunk that had already written.
        let got = codes.lock().unwrap().clone();
        assert_eq!(got.len(), 2, "both itx callbacks must fire");
        assert!(
            got.iter().all(|c| *c < 0),
            "expected error codes, got {got:?}"
        );

        // Every allocated block was rolled back: no LWBs, no space leak.
        assert_eq!(zl.lwbs.len(), 0);
        assert_eq!(pool.sb.free_space(), free_before);
    }
}
