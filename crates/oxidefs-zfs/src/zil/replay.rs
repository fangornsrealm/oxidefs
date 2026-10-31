//! Layer 6 — ZIL read path (replay engine): open-path crash recovery.
//!
//! The port of the `zil.c` replay surface: `zil_read_log_block` (slim +
//! legacy detection), `zil_parse` (the chain walk, exposed here as the
//! block collection in [`Zilog::replay`]), `zil_replay` /
//! `zil_replay_log_record` (re-apply the un-replayed records through the
//! dataset's [`Replay`](super::zlog::Replay) table), `zil_read_log_data`
//! (the `WR_INDIRECT` data fetch), `zil_replaying`, `zil_replay_error`,
//! `zil_reset`, `zil_crash_clean`, `zil_destroy_sync` /
//! `zil_noop_log_record` (the D03 destroy + crash window), and
//! `zil_suspend` / `zil_resume`.
//!
//! Semantics (PLAN §4.3):
//! - A block is skipped when its `zc_seq` (max record seq) is ≤
//!   `zh_replay_seq`; a record when its `lrc_seq` is ≤ `zh_replay_seq`.
//! - A per-record failure (corrupt `lrc_reclen`, a `WR_INDIRECT` data-read
//!   error, or a replay-vector error) records its EIO in `parse_error` (the
//!   C `zl_parse_error`) and stops the walk (the C `goto done`), but does
//!   **not** abort the open (the C `(void) zil_parse`): the mount proceeds.
//! - A corrupted or unreadable **block** (bad chain magic, out-of-bounds
//!   `zc_nused`) is a hard error: the chain cannot be walked, and the open
//!   aborts.
//! - A **cyclic** chain (the walk revisits a block) is a hard `Corrupt`
//!   error: the C walk follows `zc_next_blk` until a hole, so a cycle would
//!   spin forever instead — we detect the repeat and fail the open.
//! - `crash_clean` frees every replayed block and resets the header
//!   (`zh_replay_seq = 0`, `zh_log` = hole, `ZIL_REPLAY_NEEDED` cleared).

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::dmu::space::DmuSuperblock;
use crate::io::api::zio_read_phys;
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::buf::ZioBuf;
use crate::io::eck::{ZEC_MAGIC, ZEC_MAGIC_BYTESWAPPED};
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;
use crate::zil::abi::{Lr, LrWrite, LwbState, ZilChain, TX_CI, TX_WRITE, ZIL_REPLAY_NEEDED};
use crate::zil::zlog::{Lwb, Zilog};

/// The C `zil_read_log_block` result: the normalized chain, the byte-order
/// verdict, and the record area.
#[derive(Debug)]
pub struct LogBlock {
    /// `zc` — the chain (already native byte order).
    pub chain: ZilChain,
    /// `byteswap` — `true` when the block was written on a foreign-endian
    /// host (the record payloads must be byte-swapped by the reader).
    pub byteswap: bool,
    /// The record bytes: the slim `buf[ZilChain::SIZE..zc_nused]` or the
    /// legacy `buf[0..zc_nused]`.
    pub records: Vec<u8>,
    /// The block's on-disk size in bytes.
    pub size: u64,
}

/// `zil_read_log_block(zl, bp, byteswap)` — read one log block from the
/// pool and normalize its chain.
///
/// Slim (ZILOG2) detection: a valid [`ZEC_MAGIC`] (or byteswapped) at
/// offset 0. Legacy (ZILOG): the chain at `size - 184`. Neither →
/// [`Error::Corrupt`].
///
/// # Errors
///
/// - [`Error::Corrupt`] — no valid chain magic at either placement, or
///   `zc_nused` outside `[record start, block size]`;
/// - the mapped ZIO error on a read failure.
pub fn read_log_block(
    executor: &impl ZioExecutor,
    bp: BlkPtr,
    block_size: u64,
) -> OxideResult<LogBlock> {
    let offset = bp.blk_dva[0].offset;
    let sz = block_size as usize;
    let z = zio_read_phys(Txg::MINIMUM, ZioPriority::SyncRead, offset, block_size);
    z.set_data_buf(ZioBuf::with_len(sz));
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    let buf = z.data_slice();

    // Slim: the chain leads the block.
    let mut chain = ZilChain::from_bytes(&buf[..ZilChain::SIZE]);
    let (record_start, byteswap) = match chain.zc_eck.zec_magic {
        ZEC_MAGIC => (ZilChain::SIZE, false),
        ZEC_MAGIC_BYTESWAPPED => (ZilChain::SIZE, true),
        _ => {
            // Legacy: the chain trails the block.
            let mut legacy = ZilChain::from_bytes(&buf[sz - ZilChain::SIZE..]);
            let (rs, bs) = match legacy.zc_eck.zec_magic {
                ZEC_MAGIC => (0usize, false),
                ZEC_MAGIC_BYTESWAPPED => (0, true),
                _ => return Err(Error::Corrupt),
            };
            core::mem::swap(&mut chain, &mut legacy);
            (rs, bs)
        }
    };
    if byteswap {
        chain.byteswap();
    }
    let nused = chain.zc_nused as usize;
    if nused < record_start || nused > sz {
        return Err(Error::Corrupt);
    }
    Ok(LogBlock {
        chain,
        byteswap,
        records: buf[record_start..nused].to_vec(),
        size: block_size,
    })
}

/// Resets `Zilog::replay` to `false` on drop, including during unwind, so a
/// panicking replay callback (or I/O executor) can't leave the re-entrancy
/// flag stuck `true` — a stuck flag would make every later `replay()`/
/// `reset()` call short-circuit the walk. `replay()` points the guard at the
/// flag and sets it `true`; the guard's `Drop` is the unwind path that clears
/// it (the C equivalent is `zl_replaying`, which `zil_replay` always unwinds
/// because C has no exceptions).
///
/// # Safety invariant
///
/// The guard holds a raw pointer to `Zilog::replay` across a `&mut self`
/// call (`replay_blocks`). That is sound only because the code that runs
/// while the guard is live — `replay_blocks` and its helpers `read_log_data`
/// / `replay_log_record` — never reads or writes `Zilog::replay`; they touch
/// only the parse counters, `crash_lwbs`, `header`, `replay_fn`, and the
/// external callback/executor. So this raw pointer is the sole other
/// reference to the flag for its whole lifetime.
struct ReplayGuard {
    flag: *mut bool,
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        // SAFETY: see the `Safety invariant` on `ReplayGuard` — the flag is
        // not accessed by anything else while the guard is live, so writing
        // it through the (still-live) unique pointer is well-defined.
        unsafe {
            *self.flag = false;
        }
    }
}

impl Zilog {
    // -- replay (C `zil_replay`) -------------------------------------------

    /// `zil_replaying(zl)` — `true` while `replay()` is walking the chain.
    #[must_use]
    pub fn replaying(&self) -> bool {
        self.replay
    }

    /// `zil_replay_error(zl, err)` — record a replay failure (the C
    /// `zl_parse_error` bookkeeping).
    fn replay_error(&mut self, err: i32) {
        self.parse_error = err;
    }

    /// `zil_replay_log_record(zl, lwb, lr, byteswap)` — dispatch one record
    /// through the dataset's replay table.
    ///
    /// `txtype` is the `TX_*` value with `TX_CI` stripped; `lr` the raw
    /// on-disk record bytes (`lrc_reclen` long, in-band write data included
    /// for `WR_COPIED` / `WR_NEED_COPY`); `data` the `WR_INDIRECT` payload
    /// ([`Self::read_log_data`]); `byteswap` the block's byte-order verdict.
    fn replay_log_record(
        &mut self,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
        byteswap: bool,
    ) -> OxideResult<()> {
        let Some(replay_fn) = self.replay_fn.as_deref() else {
            return Err(Error::NotSupported);
        };
        replay_fn.replay(txtype, lr, data, byteswap)
    }

    /// `zil_read_log_data(zl, lwb, off, sz, byteswap)` — fetch the data of a
    /// `WR_INDIRECT` write (the block in `lr_blkptr`). `None` when the record
    /// carries no data block.
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a read failure.
    fn read_log_data(
        &mut self,
        executor: &impl ZioExecutor,
        lr: &[u8],
        byteswap: bool,
    ) -> OxideResult<Option<Vec<u8>>> {
        let mut lrw = LrWrite::from_bytes(lr);
        if byteswap {
            lrw.byteswap();
        }
        let bp = BlkPtr::from_raw(lrw.lr_blkptr);
        if bp.is_hole() {
            return Ok(None);
        }
        let offset = bp.blk_dva[0].offset;
        let asize = bp.blk_dva[0].asize;
        let sz = if lrw.lr_length != 0 {
            core::cmp::min(lrw.lr_length, asize)
        } else {
            asize
        };
        if sz == 0 {
            return Ok(None);
        }
        let z = zio_read_phys(Txg::MINIMUM, ZioPriority::SyncRead, offset, sz);
        z.set_data_buf(ZioBuf::with_len(sz as usize));
        let err = z.execute(executor);
        if !err.is_ok() {
            return Err(err.to_oxidefs_error());
        }
        let mut buf = z.data_slice();
        if lrw.lr_length != 0 && buf.len() > lrw.lr_length as usize {
            buf.truncate(lrw.lr_length as usize);
        }
        Ok(Some(buf))
    }

    /// `zil_replay(zl)` — re-apply every record with `lrc_seq >
    /// zh_replay_seq` in the `zh_log` chain (oldest block first, records in
    /// seq order), advancing `zh_replay_seq` past each applied record.
    ///
    /// The replayed blocks are tracked for [`Self::crash_clean`].
    ///
    /// **Tolerance (P1.5 — the C `(void) zil_parse`):** a record-level
    /// failure (a corrupt `lrc_reclen`, a `WR_INDIRECT` data-read error, or a
    /// replay-vector error) records its EIO in [`Self::parse_error`] and stops
    /// the walk (the C `goto done`), but does **not** abort the open: this
    /// returns `Ok`, [`Self::reset`] still crash-cleans, and the mount
    /// proceeds. Only a corrupted or unreadable **chain block** (a hard error
    /// from [`read_log_block`]) aborts the open.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a block's chain is invalid (a corrupted chain
    ///   head, or a **cyclic** chain — the walk revisits a block — aborts
    ///   the open; a cycle would otherwise walk forever);
    /// - the mapped ZIO error on a chain-block read failure.
    pub fn replay(&mut self, executor: &impl ZioExecutor) -> OxideResult<()> {
        if self.replay {
            // Already walking (C: `ASSERT(!zl->zl_replay)`); nothing to do.
            return Ok(());
        }
        let head = self.header.log();
        if head.is_hole() {
            return Ok(());
        }
        let block_size = super::commit::lwb_size(self);

        // `zil_parse`: walk the chain newest → oldest, then replay
        // oldest → newest.
        let mut blocks: Vec<(BlkPtr, LogBlock)> = Vec::new();
        let mut cur = head;
        // A valid chain is a strictly newest → oldest list of *distinct*
        // log blocks (the C walk follows `zc_next_blk` until a hole). If a
        // block's offset repeats, the chain is cyclic and never
        // terminates: fail the open instead of walking forever (a finite
        // pool means any non-terminating walk must eventually repeat a
        // block, so this catches every cycle).
        let mut seen: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        while !cur.is_hole() {
            if !seen.insert(cur.blk_dva[0].offset) {
                return Err(Error::Corrupt);
            }
            let lb = read_log_block(executor, cur, block_size)?;
            let next = BlkPtr::from_raw(lb.chain.zc_next_blk);
            blocks.push((cur, lb));
            cur = next;
        }
        blocks.reverse();

        // `zil_replay` sets `zl_replaying` for the duration of the walk. The
        // guard points at the flag and clears it on drop — including during
        // unwind — so a panicking callback/executor can't leave it stuck
        // `true`. SAFETY: `replay_blocks` (and its helpers) never touch
        // `self.replay`, so the raw pointer held across the `&mut self` call
        // is safe (see the `ReplayGuard` invariant).
        let guard = ReplayGuard {
            flag: &mut self.replay as *mut bool,
        };
        // SAFETY: no other borrow of `self` is live here; the store is
        // through the unique pointer just created.
        unsafe {
            *guard.flag = true;
        }
        self.replay_blocks(&blocks, executor);
        // Any record-level failure was tolerated by `replay_blocks` (recorded
        // in `parse_error`, walk stopped); the open succeeds.
        Ok(())
    }

    /// The record walk over the (oldest-first) block list — split out of
    /// [`Self::replay`] for the `replay` flag bookkeeping.
    ///
    /// A record-level failure (a corrupt `lrc_reclen`, a `WR_INDIRECT`
    /// data-read error, or a replay-vector error) records its EIO in
    /// [`Self::parse_error`] (the C `zl_parse_error`) and **stops the walk**
    /// (the C `zil_parse` `goto done`). It does not return an error: the open
    /// is tolerated (the C `(void) zil_parse`), so [`Self::replay`] still
    /// returns `Ok` and [`Self::reset`] still crash-cleans.
    fn replay_blocks(&mut self, blocks: &[(BlkPtr, LogBlock)], executor: &impl ZioExecutor) {
        'blocks: for (bp, lb) in blocks {
            self.parse_blk_count += 1;
            self.parse_blk_seq = lb.chain.seq();

            // Track every chained block for `crash_clean` (the C
            // `zl_lwb_crash_list`): the reopen owns the stale log space,
            // whether or not its records still need re-applying.
            self.crash_lwbs.push(Lwb::new(*bp, 0, 0, lb.size, 0));

            // `zh_replay_seq` gate: the block (its max record seq) was
            // already replayed by an earlier open.
            if lb.chain.seq() <= self.header.zh_replay_seq {
                continue;
            }

            let records = &lb.records;
            let n = records.len();
            let mut off = 0usize;
            while off + Lr::SIZE <= n {
                let mut lr = Lr::from_bytes(&records[off..]);
                if lb.byteswap {
                    lr.byteswap();
                }
                let reclen = lr.lrc_reclen as usize;
                if reclen < Lr::SIZE || off + reclen > n {
                    // `zil_replay_error`: a torn record (invalid `lrc_reclen`)
                    // bounds the walk (the next record's extent is unknowable).
                    // Tolerated (C `goto done`): record EIO, stop the walk,
                    // keep the open.
                    self.replay_error(Error::Io.to_errno());
                    break 'blocks;
                }
                let seq = lr.lrc_seq;
                let txtype = lr.lrc_txtype;
                self.parse_lr_count += 1;
                self.parse_lr_seq = seq;

                if seq <= self.header.zh_replay_seq {
                    off += reclen;
                    continue;
                }

                // `zil_replay_log_record` (+ `zil_read_log_data` for the
                // `WR_INDIRECT` case: a 192-byte record with a data block).
                let data = if txtype & !TX_CI == TX_WRITE && reclen == LrWrite::SIZE {
                    match self.read_log_data(executor, &records[off..off + reclen], lb.byteswap) {
                        Ok(d) => d,
                        // `zil_read_log_data` failed: tolerated (C
                        // `zil_replay_error`) — record the EIO, stop the walk,
                        // keep the open.
                        Err(e) => {
                            self.replay_error(e.to_errno());
                            break 'blocks;
                        }
                    }
                } else {
                    None
                };
                if let Err(e) = self.replay_log_record(
                    txtype & !TX_CI,
                    &records[off..off + reclen],
                    data.as_deref(),
                    lb.byteswap,
                ) {
                    // `zil_replay_error`: the replay vector failed (C retries
                    // once after a sync, then gives up). Tolerated — record
                    // the EIO, stop the walk, keep the open.
                    self.replay_error(e.to_errno());
                    break 'blocks;
                }
                self.header.zh_replay_seq = core::cmp::max(self.header.zh_replay_seq, seq);
                off += reclen;
            }
        }
    }

    // -- reset / crash clean (C `zil_reset` / `zil_crash_clean`) -----------

    /// `zil_reset(zl)` — the open path: replay-if-needed, then crash-clean.
    ///
    /// A fresh dataset (hole `zh_log`, no `ZIL_REPLAY_NEEDED`) is a no-op.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::replay`]'s hard errors — a corrupted or unreadable
    /// chain block aborts the open. A record-level failure is **tolerated**
    /// (see [`Self::replay`]): the open succeeds and the EIO is recorded in
    /// [`Self::parse_error`].
    pub fn reset(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let log = self.header.log();
        if log.is_hole() && (self.header.zh_flags & ZIL_REPLAY_NEEDED) == 0 {
            return Ok(());
        }
        if !log.is_hole() {
            self.replay(executor)?;
        }
        self.crash_clean(sb)?;
        Ok(())
    }

    /// `zil_crash_clean(zl)` — after a successful replay: free every
    /// replayed log block (and the in-memory LWBs), and reset the header to
    /// a clean state.
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: a block's region not allocated (a
    /// double-free, or an out-of-model top vdev — the K7-4 limit).
    pub fn crash_clean(&mut self, sb: &mut DmuSuperblock) -> OxideResult<()> {
        let mut freed: Vec<(u64, u64, u64)> = Vec::new();
        for lwb in self.crash_lwbs.iter().chain(self.lwbs.iter()) {
            let off = lwb.blk.blk_dva[0].offset;
            let vdev = lwb.blk.blk_dva[0].vdev;
            if off != 0 {
                freed.push((vdev, off, lwb.sz));
            }
        }
        for (vdev, off, sz) in freed {
            sb.free_block(vdev, off, sz)?;
        }
        self.crash_lwbs.clear();
        self.lwbs.clear();
        self.header.zh_replay_seq = 0;
        self.header.set_log(BlkPtr::ZERO);
        self.header.zh_flags &= !ZIL_REPLAY_NEEDED;
        Ok(())
    }

    // -- destroy (C `zil_destroy_sync` / `zil_noop_log_record`) ------------

    /// `zil_noop_log_record(zl)` — rewrite the **first** (oldest) LWB block
    /// as a chain-only block (`zc_next_blk` = hole, no records) and point
    /// `zh_log` at it: the chain now terminates at a record-less block, so a
    /// crash between the destroy and the next open replays nothing (D03).
    ///
    /// The other LWBs' blocks are freed. The block's `zc_seq` and
    /// `zh_replay_seq` are advanced to the highest record seq seen, so even
    /// a stale link cannot re-dispatch the old records.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full and no LWB exists to
    ///   reuse;
    /// - the mapped ZIO error on a durable write failure.
    pub fn noop_log_record(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
        txg: u64,
    ) -> OxideResult<()> {
        if self.lwbs.is_empty() {
            self.lwb_alloc(sb, txg)?;
        }
        let max_seq = self
            .lwbs
            .iter()
            .map(super::commit::lwb_max_seq)
            .max()
            .unwrap_or(self.header.zh_replay_seq);

        // Free every LWB but the first (C `zil_destroy` keeps the first
        // block valid; the rest is reclaimed by the clean).
        let freed: Vec<(u64, u64, u64)> = self
            .lwbs
            .iter()
            .skip(1)
            .map(|lwb| (lwb.blk.blk_dva[0].vdev, lwb.blk.blk_dva[0].offset, lwb.sz))
            .collect();
        for (vdev, off, sz) in freed {
            if off != 0 {
                sb.free_block(vdev, off, sz)?;
            }
        }
        self.lwbs.truncate(1);
        self.lwbs[0].itxs.clear();

        let (blk, sz) = (self.lwbs[0].blk, self.lwbs[0].sz);
        let mut buf = vec![0u8; sz as usize];
        let mut chain = ZilChain::zeroed();
        chain.zc_next_blk = BlkPtrRaw::ZERO; // the chain terminates here
        chain.zc_nused = ZilChain::SIZE as u64;
        chain.set_words([0, 0, self.objset_id, max_seq]);
        chain.zc_eck.zec_magic = ZEC_MAGIC;
        buf[..ZilChain::SIZE].copy_from_slice(&chain.to_bytes());

        let offset = blk.blk_dva[0].offset;
        let z =
            crate::io::api::zio_write_phys(Txg::from_u64(txg), ZioPriority::SyncWrite, offset, sz);
        z.set_data(&buf);
        let err = z.execute(executor);
        if !err.is_ok() {
            return Err(err.to_oxidefs_error());
        }
        self.lwbs[0].state = LwbState::WriteDone;
        self.header.set_log(blk);
        self.header.zh_replay_seq = core::cmp::max(self.header.zh_replay_seq, max_seq);
        Ok(())
    }

    /// `zil_destroy_sync(zl, tx)` — safely tear down the log: suspend
    /// commits, write the noop record (D03), resume.
    ///
    /// A logless zilog (hole `zh_log`, no LWBs) is a no-op (C: the same
    /// guard at the top of `zil_destroy`).
    ///
    /// # Errors
    ///
    /// Propagates [`Self::noop_log_record`]'s errors.
    pub fn destroy_sync(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
        txg: u64,
    ) -> OxideResult<()> {
        if self.header.log().is_hole() && self.lwbs.is_empty() {
            return Ok(());
        }
        self.suspend += 1;
        let res = self.noop_log_record(sb, executor, txg);
        self.suspend = self.suspend.saturating_sub(1);
        res
    }

    // -- suspend / resume (C `zil_suspend` / `zil_resume`) -----------------

    /// `zil_suspend(zl)` — enter the stable-log window: commits return
    /// without writing while `suspend > 0` (the itxs stay in the `itxg`
    /// slots), and every async itx is pulled into the sync lists so
    /// [`Self::resume`] drains them in one commit.
    pub fn suspend(&mut self) {
        self.suspend = self.suspend.saturating_add(1);
        self.suspending = true;
        // C `zil_suspend`: `zil_async_to_sync(zl, 0)` — the suspended itxs
        // must commit (or be dropped) by the resume, in txg order.
        self.async_to_sync(0);
        // Pull the accumulated sync itxs out of the slots into the commit
        // list (C waits for the in-flight commit; the MVP is synchronous, so
        // the list is the only pending state).
        let _wtxg = self.get_commit_list();
    }

    /// `zil_resume(zl)` — leave the stable-log window and **drain**: commit
    /// the itxs accumulated during the suspend.
    ///
    /// # Errors
    ///
    /// Propagates [`Zilog::commit`]'s errors.
    pub fn resume(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
        txg: u64,
    ) -> OxideResult<()> {
        self.suspend = self.suspend.saturating_sub(1);
        if self.suspend == 0 {
            self.suspending = false;
        }
        self.commit(sb, executor, txg, 0, false)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use oxidefs_core::Error;

    use crate::io::blkptr::BlkPtr;
    use crate::zil::abi::{
        LrWrite, WrState, ZilChain, TX_SETATTR, TX_TRUNCATE, TX_WRITE, ZIL_REPLAY_NEEDED,
    };
    use crate::zil::testutil::*;
    use crate::zil::zlog::Zilog;

    /// (a) Crash after a commit, then reopen: `reset` re-applies every
    /// record in seq order (oldest first) through the replay table, and
    /// crash-cleans the stale log space.
    #[test]
    fn crash_reopen_replays_in_seq_order() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        let data = vec![0x7Eu8; 32];
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 512), WrState::Indirect, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(write_rec_copied(100, 0, &data), WrState::Copied, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        assert_eq!(zl.lwbs.len(), 1);

        // The "crash": the zilog is dropped; the device and the durable
        // header survive.
        let free_after_commit = pool.sb.free_space();
        let header = zl.header;
        drop(zl);

        // Reopen and reset (the open path).
        let (_fake, applied) = FakeReplay::new();
        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(_fake));
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();

        // All three records re-applied, in seq order, oldest first.
        let ap = applied.lock().unwrap().clone();
        assert_eq!(ap.len(), 3);
        assert_eq!((ap[0].0, ap[0].1, ap[0].2), (TX_TRUNCATE, 1, 56));
        assert_eq!((ap[1].0, ap[1].1, ap[1].2), (TX_SETATTR, 2, 112));
        // `WR_COPIED`: the in-band data is part of the record (reclen > 192);
        // no separate data fetch.
        assert_eq!((ap[2].0, ap[2].1, ap[2].2), (TX_WRITE, 3, 192 + data.len()));
        assert_eq!(ap[2].3, None);

        // Crash-clean: the stale LWB block is freed, the header is reset.
        assert!(zl2.header.log().is_hole());
        assert_eq!(zl2.header.zh_flags & ZIL_REPLAY_NEEDED, 0);
        assert_eq!(zl2.header.zh_replay_seq, 0);
        assert_eq!(pool.sb.free_space(), free_after_commit + BLOCK_SIZE);
    }

    /// (b) A `WR_INDIRECT` write: the committed record carries the data
    /// block, and replay fetches the block's bytes through `read_log_data`.
    #[test]
    fn crash_reopen_replays_indirect_write_data() {
        let mut pool = Pool::new();
        let payload = vec![0x5Au8; 1024];
        let bp = pool.write_block(payload.len() as u64, &payload);

        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.get_data = Some(Box::new(FakeGetData::new_indirect(bp)));
        zl.itx_assign(
            make_itx(
                write_rec(100, 0, payload.len() as u64),
                WrState::Indirect,
                None,
            ),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();

        // The durable record is the 192-byte prefix pointing at the data
        // block (no in-band data).
        let off = zl.lwbs[0].blk.blk_dva[0].offset;
        let prefix =
            LrWrite::from_bytes(&pool.read(off + ZilChain::SIZE as u64, LrWrite::SIZE as usize));
        assert_eq!(prefix.lr_blkptr, bp.to_raw());

        let header = zl.header;
        let (_fake, applied) = FakeReplay::new();
        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(_fake));
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();

        let ap = applied.lock().unwrap().clone();
        assert_eq!(ap.len(), 1);
        assert_eq!(
            (ap[0].0, ap[0].1, ap[0].2),
            (TX_WRITE, 1, LrWrite::SIZE as usize)
        );
        assert_eq!(ap[0].3, Some(payload));
        assert_eq!(zl2.header.log().is_hole(), true);
    }

    /// (c) A torn record (bounds-violating `lrc_reclen`) is **tolerated**
    /// (P1.5 — the C `(void) zil_parse`): the EIO is recorded in
    /// `parse_error`, the walk stops (no record applied), but the open
    /// succeeds — the mount does not abort.
    #[test]
    fn crash_reopen_corrupt_record_is_tolerated() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        let off = zl.lwbs[0].blk.blk_dva[0].offset;
        let header = zl.header;
        let free_after_commit = pool.sb.free_space();

        // Simulate a torn write: the record's `lrc_reclen` (offset 8 in the
        // `Lr` header) is now below the header size.
        {
            let mem = pool.dev.memory();
            let mut guard = mem.lock();
            let rec_off = (off + ZilChain::SIZE as u64 + 8) as usize;
            guard[rec_off..rec_off + 8].copy_from_slice(&8u64.to_le_bytes());
        }

        let (_fake, applied) = FakeReplay::new();
        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(_fake));
        // Tolerated: the open succeeds (not aborted), the EIO is recorded in
        // `parse_error`, and the corrupt record is not applied.
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();
        assert_eq!(zl2.parse_error, Error::Io.to_errno()); // EIO
        assert!(applied.lock().unwrap().is_empty());
        // Crash-clean still ran: the header is reset, the stale LWB freed.
        assert!(zl2.header.log().is_hole());
        assert_eq!(zl2.header.zh_flags & ZIL_REPLAY_NEEDED, 0);
        assert_eq!(zl2.header.zh_replay_seq, 0);
        assert_eq!(pool.sb.free_space(), free_after_commit + BLOCK_SIZE);
    }

    /// (c2) A well-formed record whose **replay vector fails** is tolerated
    /// (P1.5 — the C `zil_replay_error` + `(void) zil_parse`): the EIO is
    /// recorded in `parse_error`, the walk stops (later records are not
    /// re-applied — the C `goto done`), but the open succeeds.
    #[test]
    fn crash_reopen_dispatch_failure_is_tolerated() {
        use crate::zil::zlog::Replay;
        use std::sync::{Arc, Mutex};

        /// A replay vector that fails (`Error::Io`) on `TX_SETATTR` and
        /// records the rest — simulating a replay vector that returns an
        /// error for one record type.
        struct FailSetattr {
            applied: Arc<Mutex<Applied>>,
        }
        impl Replay for FailSetattr {
            fn replay(
                &self,
                txtype: u64,
                lr: &[u8],
                data: Option<&[u8]>,
                byteswap: bool,
            ) -> oxidefs_core::OxideResult<()> {
                if txtype == TX_SETATTR {
                    return Err(Error::Io);
                }
                let seq = u64::from_le_bytes(lr[24..32].try_into().unwrap());
                self.applied.lock().unwrap().push((
                    txtype,
                    seq,
                    lr.len(),
                    data.map(<[u8]>::to_vec),
                    byteswap,
                ));
                Ok(())
            }
        }

        let mut pool = Pool::new();
        let data = vec![0x7Eu8; 32];
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        // Three records; the middle one (TX_SETATTR) will fail on replay.
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 512), WrState::Indirect, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            TXG,
        );
        zl.itx_assign(
            make_itx(write_rec_copied(100, 0, &data), WrState::Copied, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        let header = zl.header;
        let free_after_commit = pool.sb.free_space();
        drop(zl);

        let applied = Arc::new(Mutex::new(Vec::new()));
        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(FailSetattr {
            applied: applied.clone(),
        }));
        // Tolerated: the open succeeds even though a record's replay failed.
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();

        // EIO recorded; the walk stopped at the failing TX_SETATTR.
        assert_eq!(zl2.parse_error, Error::Io.to_errno()); // EIO
                                                           // Only the first record (TX_TRUNCATE) was applied; TX_SETATTR failed
                                                           // and the later TX_WRITE was not re-applied (the walk stopped — the C
                                                           // `goto done`).
        let ap = applied.lock().unwrap().clone();
        assert_eq!(ap.len(), 1, "the walk must stop at the failing record");
        assert_eq!((ap[0].0, ap[0].1), (TX_TRUNCATE, 1));

        // Crash-clean still ran: the header is reset, the stale LWB freed.
        assert!(zl2.header.log().is_hole());
        assert_eq!(zl2.header.zh_flags & ZIL_REPLAY_NEEDED, 0);
        assert_eq!(zl2.header.zh_replay_seq, 0);
        assert_eq!(pool.sb.free_space(), free_after_commit + BLOCK_SIZE);
    }

    /// (c3) A replay callback that **panics** mid-walk must not leave the
    /// `replay` flag stuck `true` — a stuck flag would make every later
    /// `replay()`/`reset()` call short-circuit the walk. The `ReplayGuard`
    /// clears the flag on the unwind path. (Under `no_std` panics abort, so
    /// this only matters where unwinding is enabled — the test build.)
    #[test]
    fn panicking_replay_callback_clears_flag() {
        use crate::zil::zlog::Replay;

        struct PanicReplay;
        impl Replay for PanicReplay {
            fn replay(
                &self,
                _txtype: u64,
                _lr: &[u8],
                _data: Option<&[u8]>,
                _byteswap: bool,
            ) -> oxidefs_core::OxideResult<()> {
                panic!("test: panicking replay callback");
            }
        }

        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 512), WrState::Indirect, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        let header = zl.header;
        drop(zl);

        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(PanicReplay));

        // The callback panics mid-walk; the guard must still clear the flag.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            zl2.reset(&mut pool.sb, &pool.dev)
        }));
        assert!(res.is_err(), "expected the panicking callback to propagate");
        assert!(
            !zl2.replaying(),
            "the replay flag must be cleared after a panicking callback"
        );

        // Proof it was not stuck: a good fake now actually replays (a stuck
        // `true` flag would have short-circuited `reset` and applied nothing).
        let (_fake, applied) = FakeReplay::new();
        zl2.set_replay(Box::new(_fake));
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();
        assert_eq!(
            applied.lock().unwrap().len(),
            1,
            "a non-panicking reset must actually replay, proving the flag was cleared"
        );
    }

    /// (d) `destroy_sync` rewrites the head block as a record-less noop;
    /// a crash between the destroy and the next open replays nothing.
    #[test]
    fn destroy_sync_then_crash_replays_nothing() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 512), WrState::Indirect, None),
            TXG,
        );
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        let off = zl.lwbs[0].blk.blk_dva[0].offset;

        zl.destroy_sync(&mut pool.sb, &pool.dev, TXG).unwrap();
        assert_eq!(zl.header.zh_replay_seq, 1);
        assert_eq!(zl.header.log().blk_dva[0].offset, off);
        // The durable head block is chain-only: no records, no next block.
        let chain = ZilChain::from_bytes(&pool.read(off, ZilChain::SIZE as usize));
        assert_eq!(chain.zc_nused, ZilChain::SIZE as u64);
        assert!(BlkPtr::from_raw(chain.zc_next_blk).is_hole());

        let free_before = pool.sb.free_space();
        let header = zl.header;
        drop(zl);

        let (_fake, applied) = FakeReplay::new();
        let mut zl2 = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        zl2.set_replay(Box::new(_fake));
        zl2.reset(&mut pool.sb, &pool.dev).unwrap();
        assert!(applied.lock().unwrap().is_empty());
        // The noop block (now the only stale log space) is crash-cleaned.
        assert!(zl2.header.log().is_hole());
        assert_eq!(pool.sb.free_space(), free_before + BLOCK_SIZE);
    }

    /// (e) A suspended zilog defers the commit (nothing durable); the resume
    /// drains all pending itxs in one LWB.
    #[test]
    fn suspend_blocks_commit_resume_drains() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        zl.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            TXG,
        );
        zl.suspend();

        let free_before = pool.sb.free_space();
        zl.commit(&mut pool.sb, &pool.dev, TXG, 0, false).unwrap();
        // Deferred: no LWB allocated, nothing durable.
        assert_eq!(pool.sb.free_space(), free_before);
        assert!(zl.lwbs.is_empty());
        assert!(zl.header.log().is_hole());

        // Another itx lands during the stable-log window...
        zl.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            TXG,
        );
        // ...and the resume commits both, in order, to one block.
        zl.resume(&mut pool.sb, &pool.dev, TXG).unwrap();
        assert_eq!(zl.suspend, 0);
        assert_eq!(zl.lwbs.len(), 1);
        assert_eq!(zl.lwbs[0].itxs.len(), 2);
        assert_eq!(zl.lwbs[0].itxs[0].seq(), 1);
        assert_eq!(zl.lwbs[0].itxs[1].seq(), 2);
        assert!(!zl.header.log().is_hole());
    }
}
