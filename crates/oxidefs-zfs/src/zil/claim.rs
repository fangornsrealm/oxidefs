//! Layer 6 — ZIL claim engine (the K5 clone seam) + free engines.
//!
//! The port of the `zil.c` claim surface: `zil_claim` /
//! `zil_claim_log_block` / `zil_claim_write` (block-seq claim, PLAN §4.4),
//! `zil_claim_clone_range` (a documented no-op until clone-range records
//! exist — the K5 ZVOL feature), and the free engines `zil_free_log_block`
//! / `zil_free_write` / `zil_free_clone_range` / `zil_free_log_record`,
//! plus the chain-integrity walk.
//!
//! MVP semantics: when a clone dataset is created, the origin's un-synced
//! LWB blocks (everything still on its `zl_lwb_list` — `sync`/`clean`
//! already freed the synced ones) are re-registered under the clone's
//! `zh_claim_txg`, so the clone's replay / sync / clean take ownership of
//! their pool space. The `ZIL_CLAIM_LR_SEQ_VALID` record-seq refinement is
//! deferred (the `zh_claim_lr_seq` header field is kept for ABI).

use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

use crate::dmu::space::DmuSuperblock;
use crate::io::blkptr::BlkPtr;
use crate::io::zio::ZioExecutor;
use crate::zil::abi::{LrCloneRange, LrWrite, TX_CLONE_RANGE, TX_WRITE};
use crate::zil::replay::read_log_block;
use crate::zil::zlog::{Lwb, Zilog};

impl Zilog {
    // -- claim (K5 clone) --------------------------------------------------

    /// `zil_claim_log_block(zl, lwb)` — re-register one origin LWB on this
    /// (clone) zilog's list, stamped with the claim txg.
    ///
    /// The itxs are **not** claimed: the clone re-applies the records from
    /// the block at its own open (replay), which is exactly why the block's
    /// space must survive the origin's clean.
    pub fn claim_log_block(&mut self, origin_lwb: &Lwb, claim_txg: u64) {
        self.header.zh_claim_txg = core::cmp::max(self.header.zh_claim_txg, claim_txg);
        let mut lwb = Lwb::new(
            origin_lwb.blk,
            origin_lwb.flags,
            origin_lwb.min_sz,
            origin_lwb.sz,
            claim_txg,
        );
        lwb.max_txg = origin_lwb.max_txg;
        self.lwbs.push(lwb);
    }

    /// `zil_claim_write(zl, lrw)` — take ownership of a `WR_INDIRECT`
    /// write's data block (the C `zio_claim` seam): the block is recorded
    /// for this zilog's `crash_clean`, so its space outlives the origin's
    /// reclaim.
    pub fn claim_write(&mut self, lrw: &LrWrite, claim_txg: u64) {
        let bp = BlkPtr::from_raw(lrw.lr_blkptr);
        if bp.is_hole() {
            return;
        }
        self.header.zh_claim_txg = core::cmp::max(self.header.zh_claim_txg, claim_txg);
        self.crash_lwbs
            .push(Lwb::new(bp, 0, 0, bp.blk_dva[0].asize, claim_txg));
    }

    /// `zil_claim_clone_range(zl, lr)` — a no-op until clone-range records
    /// exist (PLAN §4.4: the K5 ZVOL feature is deferred; the signature is
    /// kept so the clone-path dispatch is already in place).
    pub fn claim_clone_range(&mut self, _lr: &LrCloneRange) {}

    /// `zil_claim(origin, clone, claim_txg)` — the clone-creation entry
    /// point (C `zil_claim(dp, ds, tx)`): every LWB the origin still holds
    /// (un-synced, by construction — `sync`/`clean` freed the synced ones)
    /// is re-registered on the clone.
    pub fn claim(origin: &Zilog, clone: &mut Zilog, claim_txg: u64) {
        for lwb in origin.lwbs.iter() {
            clone.claim_log_block(lwb, claim_txg);
        }
    }

    // -- free engines -------------------------------------------------------

    /// `zil_free_log_block(zl, lwb)` — release an LWB block's pool space and
    /// drop it from this zilog's list (matched by block pointer).
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: the block's region not allocated
    /// (a double-free, or an out-of-model top vdev — the K7-4 limit).
    pub fn free_log_block(&mut self, sb: &mut DmuSuperblock, lwb: &Lwb) -> OxideResult<()> {
        let off = lwb.blk.blk_dva[0].offset;
        let vdev = lwb.blk.blk_dva[0].vdev;
        if off != 0 {
            sb.free_block(vdev, off, lwb.sz)?;
        }
        self.lwbs.retain(|l| l.blk != lwb.blk);
        Ok(())
    }

    /// `zil_free_write(zl, lrw)` — release the data block of a
    /// `WR_INDIRECT` write record.
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: the block's region not allocated
    /// (a double-free, or an out-of-model top vdev — the K7-4 limit).
    pub fn free_write(&mut self, sb: &mut DmuSuperblock, lrw: &LrWrite) -> OxideResult<()> {
        let bp = BlkPtr::from_raw(lrw.lr_blkptr);
        if bp.is_hole() {
            return Ok(());
        }
        let off = bp.blk_dva[0].offset;
        let vdev = bp.blk_dva[0].vdev;
        if off != 0 {
            sb.free_block(vdev, off, bp.blk_dva[0].asize)?;
        }
        self.crash_lwbs.retain(|l| {
            l.blk.blk_dva[0].offset != off || l.blk.blk_dva[0].asize != bp.blk_dva[0].asize
        });
        Ok(())
    }

    /// `zil_free_clone_range(zl, lr)` — a no-op (clone-range records are not
    /// yet in scope, see [`Self::claim_clone_range`]).
    pub fn free_clone_range(&mut self, _lr: &LrCloneRange) {}

    /// `zil_free_log_record(zl, txtype, lr)` — release the auxiliary space a
    /// record carries (the record itself lives in its LWB block): the
    /// `WR_INDIRECT` data block for `TX_WRITE`, the clone-range blocks for
    /// `TX_CLONE_RANGE`.
    ///
    /// # Errors
    ///
    /// As [`Self::free_write`]: the record's data block's region not
    /// allocated (a double-free, or an out-of-model top vdev — the K7-4
    /// limit).
    pub fn free_log_record(
        &mut self,
        sb: &mut DmuSuperblock,
        txtype: u64,
        lr: &[u8],
    ) -> OxideResult<()> {
        match txtype {
            // A corrupt / short `lr` can't be parsed (`LrWrite::from_bytes`
            // asserts the record length). Skipping it leaks only the record's
            // auxiliary block (never a panic) — the record is unrecoverable.
            TX_WRITE if lr.len() >= LrWrite::SIZE => {
                let lrw = LrWrite::from_bytes(lr);
                self.free_write(sb, &lrw)?;
            }
            TX_CLONE_RANGE if lr.len() >= LrCloneRange::SIZE => {
                let lr = LrCloneRange::from_bytes(lr);
                self.free_clone_range(&lr);
            }
            _ => {}
        }
        Ok(())
    }

    // -- chain integrity -----------------------------------------------------

    /// `zil_check_log_chain(zl)` — walk the `zh_log` chain head → tail,
    /// validating every block (chain magic, `zc_nused` bounds) and rejecting
    /// a loop; returns the block count.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — an invalid block or a loop in the chain;
    /// - the mapped ZIO error on a read failure.
    pub fn check_log_chain(&self, executor: &impl ZioExecutor) -> OxideResult<u64> {
        let mut cur = self.header.log();
        let mut count = 0u64;
        let mut seen: Vec<u64> = Vec::new();
        let block_size = super::commit::lwb_size(self);
        while !cur.is_hole() {
            let off = cur.blk_dva[0].offset;
            if seen.contains(&off) {
                return Err(Error::Corrupt);
            }
            seen.push(off);
            let lb = read_log_block(executor, cur, block_size)?;
            count += 1;
            cur = BlkPtr::from_raw(lb.chain.zc_next_blk);
        }
        Ok(count)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use oxidefs_core::Error;

    use crate::zil::abi::{LrWrite, WrState, ZilChain};
    use crate::zil::testutil::*;
    use crate::zil::zlog::Zilog;

    /// Clone-creation: every LWB the origin still holds (un-synced) is
    /// re-registered on the clone under the claim txg — the clone owns the
    /// pool space from here on.
    #[test]
    fn claim_re_registers_origin_lwbs() {
        let mut pool = Pool::new();
        let mut origin = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        origin.itx_assign(
            make_itx(truncate_rec(100, 0, 100), WrState::Indirect, None),
            TXG,
        );
        origin
            .commit(&mut pool.sb, &pool.dev, TXG, 0, false)
            .unwrap();
        assert_eq!(origin.lwbs.len(), 1);
        let off = origin.lwbs[0].blk.blk_dva[0].offset;

        let mut clone = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        Zilog::claim(&origin, &mut clone, 7);

        assert_eq!(clone.lwbs.len(), 1);
        assert_eq!(clone.lwbs[0].blk.blk_dva[0].offset, off);
        assert_eq!(clone.lwbs[0].alloc_txg, 7);
        assert_eq!(clone.lwbs[0].max_txg, TXG);
        // The itxs are not claimed — the clone re-applies the records via
        // its own replay.
        assert!(clone.lwbs[0].itxs.is_empty());
        assert_eq!(clone.header.zh_claim_txg, 7);
    }

    /// `claim_write` takes ownership of a `WR_INDIRECT` data block (it is
    /// tracked for `crash_clean`), and a hole block pointer is ignored.
    #[test]
    fn claim_write_owns_data_block() {
        let mut pool = Pool::new();
        let payload = vec![0x33u8; 512];
        let bp = pool.write_block(payload.len() as u64, &payload);
        let mut lrw = LrWrite::from_bytes(&write_rec(100, 0, payload.len() as u64));
        lrw.lr_blkptr = bp.to_raw();

        let mut clone = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        clone.claim_write(&lrw, 7);
        assert_eq!(clone.header.zh_claim_txg, 7);
        assert_eq!(clone.crash_lwbs.len(), 1);

        // The clone's crash-clean reclaims the data block's space.
        let free_before = pool.sb.free_space();
        clone.crash_clean(&mut pool.sb).unwrap();
        assert!(clone.crash_lwbs.is_empty());
        assert_eq!(pool.sb.free_space(), free_before + 512);

        // A hole block pointer is a no-op.
        let lrw_hole = LrWrite::from_bytes(&write_rec(100, 0, 64));
        clone.claim_write(&lrw_hole, 8);
        assert!(clone.crash_lwbs.is_empty());
        assert_eq!(clone.header.zh_claim_txg, 7);
    }

    /// `check_log_chain` counts the chained blocks; a loop is `Error::Corrupt`.
    #[test]
    fn check_log_chain_count_and_loop() {
        let mut pool = Pool::new();
        let mut zl = Zilog::new(OBJSET_ID, BLOCK_SIZE);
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

        assert_eq!(zl.check_log_chain(&pool.dev).unwrap(), 2);

        // Corrupt the oldest block into a self-loop: the walk must reject
        // it rather than spin.
        let off = zl.lwbs[0].blk.blk_dva[0].offset;
        let mut chain = ZilChain::from_bytes(&pool.read(off, ZilChain::SIZE as usize));
        chain.zc_next_blk = zl.lwbs[0].blk.to_raw();
        {
            let mem = pool.dev.memory();
            let mut guard = mem.lock();
            guard[off as usize..off as usize + ZilChain::SIZE as usize]
                .copy_from_slice(&chain.to_bytes());
        }
        let err = zl.check_log_chain(&pool.dev).unwrap_err();
        assert!(matches!(err, Error::Corrupt));
    }

    /// (f) The K5 snapshot/clone seam as a whole (S01 → S02 → S03), driven
    /// through the real commit/clean engine + a real superblock:
    /// the stable-log window keeps the origin's state consistent while a
    /// snapshot is created (S01); the clone claims the origin's un-synced
    /// blocks, taking ownership of their pool space (S02); and the origin's
    /// destroy leaves the first block readable as a record-less noop so a
    /// crash between the destroy and the next open replays nothing (S03).
    /// This is the ZIL-layer gate for K5 S01/S02: it composes the three
    /// seams rather than testing each in isolation.
    #[test]
    fn snapshot_path_suspend_claim_destroy() {
        let mut pool = Pool::new();
        let mut origin = Zilog::new(OBJSET_ID, BLOCK_SIZE);

        // S01 — snapshot creation freezes the log: the pending itx is held
        // out of the commit path until the resume drains it (nothing durable
        // while suspended).
        origin.itx_assign(
            make_itx(truncate_rec(100, 0, 512), WrState::Indirect, None),
            TXG,
        );
        origin.suspend();
        let free_before = pool.sb.free_space();
        origin
            .commit(&mut pool.sb, &pool.dev, TXG, 0, false)
            .unwrap();
        assert!(origin.lwbs.is_empty(), "the suspend defers the commit");
        assert_eq!(pool.sb.free_space(), free_before, "nothing durable");
        origin.itx_assign(
            make_itx(setattr_rec(100, 1, 0o644), WrState::Indirect, None),
            TXG,
        );
        origin.resume(&mut pool.sb, &pool.dev, TXG).unwrap();
        assert_eq!(origin.lwbs.len(), 1);
        assert_eq!(origin.lwbs[0].itxs.len(), 2, "the resume drains both");
        let off = origin.lwbs[0].blk.blk_dva[0].offset;

        // S02 — the clone claims the origin's un-synced block: the clone owns
        // its pool space from here on (the itxs are re-applied via the
        // clone's own replay, not carried over).
        let mut clone = Zilog::new(OBJSET_ID, BLOCK_SIZE);
        Zilog::claim(&origin, &mut clone, 7);
        assert_eq!(clone.lwbs.len(), 1);
        assert_eq!(clone.lwbs[0].blk.blk_dva[0].offset, off);
        assert_eq!(clone.header.zh_claim_txg, 7);
        assert!(clone.lwbs[0].itxs.is_empty());

        // S03 — the origin is torn down with its first block still readable:
        // the chain terminates in a record-less noop, so a crash between the
        // destroy and the next open replays nothing.
        origin.destroy_sync(&mut pool.sb, &pool.dev, TXG).unwrap();
        assert_eq!(origin.lwbs.len(), 1);
        assert!(origin.lwbs[0].itxs.is_empty());
        let header = origin.header;
        drop(origin);
        let (_fake, applied) = FakeReplay::new();
        let mut reopened = Zilog::with_header(OBJSET_ID, BLOCK_SIZE, header);
        reopened.set_replay(Box::new(_fake));
        reopened.reset(&mut pool.sb, &pool.dev).unwrap();
        assert!(applied.lock().unwrap().is_empty());
        assert!(reopened.header.log().is_hole());
    }
}
