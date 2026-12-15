//! K7-3 — the scrub repair step: per-leg physical read + checksum
//! verification, and the repair write of the good leg's **physical** bytes
//! to the bad leg (plan §2.3).
//!
//! ## The C reference (pinned)
//!
//! - `dsl_scan_scrub_cb` (`dsl_scan.c` :4833): for each visited block the
//!   scan issues a raw physical read per leg (`ZIO_FLAG_RAW |
//!   ZIO_FLAG_SCRUB | ZIO_FLAG_SCAN_THREAD | ZIO_FLAG_CANFAIL`).
//! - the mirror hook (`vdev_mirror_io_start`): the first leg that verifies
//!   serves the data; a failing leg is re-served from the next, and the
//!   good leg's bytes are written back to the failed leg with
//!   `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL` — a **physical** write (no
//!   re-compress), bypassing the DMU/ARC write path on purpose.
//! - the fold (this codebase's K7-2/K7-3 spec, plan §1/§2.3): a clean block
//!   counts as examined; a repaired block as **error + repaired**
//!   (`errors += 1`, `processed += psize`, once per block — not per leg);
//!   an unrecoverable one (no good leg) as **error only**.
//!
//! ## Checksum-only verification (the `ZIO_FLAG_RAW` semantics)
//!
//! A leg read pushes **only** the [`ZioTransform::Checksum`] transform (not
//! the compress transform) and runs it in `Revert`: the digest is computed
//! over the entire **physical** (as-stored, possibly compressed) byte
//! buffer and compared against the block pointer's digest. A match means
//! the leg's copy is good — and the buffer **retains the physical bytes**
//! (no decompression), which is exactly the byte stream a repair write must
//! copy to the bad leg. Verification of a corrupted leg fails with
//! [`ZioError::BadChecksum`].
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the byte buffers, `core` otherwise.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Txg, Zbookmark};
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::Arc;

use crate::io::api::{zio_read_phys, zio_write_phys};
use crate::io::blkptr::BlkPtr;
use crate::io::error::ZioError;
use crate::io::types::{ZioFlags, ZioPriority};
use crate::io::zio::ZioTransform;
use crate::io::ZioBuf;
use crate::spa::{DraidExecutor, LegExecutor, RaidzExecutor};
use crate::vdev::Dtl;

use super::scan::DslScan;

/// The per-block outcome of the scrub step (the C
/// `dsl_scan_scrub_cb` / `dsl_scan_scrub_done` fold, plan §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrubBlockOutcome {
    /// Hole / embedded — no I/O issued (C `count_block_issued` /
    /// `count_block_skipped` skip embedded block pointers; the data is
    /// verified inside its containing block).
    Skipped,
    /// Every leg verified — no repair I/O (C `dsl_scan_scrub_cb` clean path:
    /// `scn_examined += asize`).
    Clean,
    /// One or more legs failed verification and were rewritten from a good
    /// leg (C `vdev_mirror_io_start` repair; `scn_processed += psize`; the
    /// K7 fold also counts the error).
    Repaired,
    /// No leg produced a valid block, or the repair write failed — an error
    /// was recorded (C `dsl_scan_scrub_done`; `scn_errors += 1`). The scan
    /// continues; the pool may fault.
    Unrecoverable,
}

/// Read one leg's copy of the block and verify it against the block
/// pointer's digest (C `dsl_scan_scrub_cb`'s per-leg `arc_read` with
/// `ZIO_FLAG_RAW` + the checksum transform's `Revert` path).
///
/// `Ok(bytes)` — the leg's copy verifies: a good copy; `bytes` is the
/// block's **physical** (as-stored) data — the exact stream a repair write
/// must copy to a bad leg. `Err(_)` — the leg failed (a checksum mismatch
/// — [`ZioError::BadChecksum`] — or a device error).
fn leg_read_verify(
    leg: &Arc<dyn BlockIo>,
    base: u64,
    txg: Txg,
    offset: u64,
    psize: u64,
    bp: &BlkPtr,
) -> Result<Vec<u8>, ZioError> {
    let executor = LegExecutor::new(Arc::clone(leg), base);
    let zio = zio_read_phys(txg, ZioPriority::Scrub, offset, psize);
    zio.set_bp(*bp);
    // Checksum-only (not compress): verify the as-stored bytes, retain the
    // physical stream for the repair copy (the `ZIO_FLAG_RAW` semantics).
    zio.push_transform(ZioTransform::Checksum);
    match zio.execute(&executor) {
        ZioError::Ok => Ok(zio.data_slice()),
        e => Err(e),
    }
}

/// The per-block scrub step (plan §2.3): read + verify every leg, repair
/// the bad legs from a good one's physical bytes, and fold the outcome into
/// `scan` (the K7-2 repair seams).
pub fn scrub_block(
    legs: &[Arc<dyn BlockIo>],
    base: u64,
    txg: Txg,
    bm: Zbookmark,
    bp: &BlkPtr,
    scan: &mut DslScan,
) -> ScrubBlockOutcome {
    // Holes and embedded blocks are scanned inside their containing block
    // (C skips them here — no I/O of their own).
    if bp.is_hole() || bp.is_embedded() {
        scan.visit(bm, 0, true);
        return ScrubBlockOutcome::Skipped;
    }

    let offset = bp.blk_dva[0].offset;
    let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // Read + verify each leg independently (the mirror hook's per-leg
    // view): the first good leg serves the repair bytes; every failing leg
    // is collected for the rewrite.
    let mut good: Option<Vec<u8>> = None;
    let mut bad: Vec<usize> = Vec::new();
    for (i, leg) in legs.iter().enumerate() {
        match leg_read_verify(leg, base, txg, offset, psize, bp) {
            Ok(bytes) if good.is_none() => good = Some(bytes),
            Ok(_) => {}
            Err(_) => bad.push(i),
        }
    }

    // No good leg: the block is unrecoverable (C `dsl_scan_scrub_done`
    // error fold — the scan survives; the pool may fault).
    let Some(good_bytes) = good else {
        scan.record_error();
        scan.visit(bm, psize, false);
        return ScrubBlockOutcome::Unrecoverable;
    };

    // Every leg verified: a clean block (C `dsl_scan_scrub_cb` — examined,
    // zero repair I/O).
    if bad.is_empty() {
        scan.visit(bm, psize, false);
        return ScrubBlockOutcome::Clean;
    }

    // Rewrite each bad leg from the good leg's physical bytes (C
    // `vdev_mirror_io_start` repair: `ZIO_FLAG_IO_REPAIR |
    // ZIO_FLAG_SELF_HEAL` — a raw physical write, deliberately no
    // re-compress, bypassing the DMU/ARC write path).
    let mut repaired = 0usize;
    for &i in &bad {
        let w = zio_write_phys(txg, ZioPriority::Scrub, offset, psize);
        w.set_bp(*bp);
        w.set_data(&good_bytes);
        w.set_flags(
            w.flags()
                .union(ZioFlags::IO_REPAIR)
                .union(ZioFlags::SELF_HEAL)
                .union(ZioFlags::SCRUB),
        );
        let executor = LegExecutor::new(Arc::clone(&legs[i]), base);
        if w.execute(&executor).is_ok() {
            repaired += 1;
        }
    }

    // The K7 fold (plan §2.3, once per block — not per leg): a repaired
    // block counts as error + repaired; a failed repair as error only.
    scan.record_error();
    if repaired > 0 {
        scan.record_processed(psize);
    }
    scan.visit(bm, psize, false);
    if repaired > 0 {
        ScrubBlockOutcome::Repaired
    } else {
        ScrubBlockOutcome::Unrecoverable
    }
}

/// Scrub a block list (the C `dsl_scan_recurse` traversal's per-block step):
/// for every `(bookmark, block pointer)` pair, read + verify each leg and
/// repair the bad ones, folding the outcome into `scan` per block.
///
/// Returns the per-block outcomes in input order (the K7-3 acceptance
/// surface).
#[must_use]
pub fn scrub_blocks(
    legs: &[Arc<dyn BlockIo>],
    base: u64,
    txg: Txg,
    blocks: &[(Zbookmark, BlkPtr)],
    scan: &mut DslScan,
) -> Vec<ScrubBlockOutcome> {
    blocks
        .iter()
        .map(|(bm, bp)| scrub_block(legs, base, txg, *bm, bp, scan))
        .collect()
}

/// The per-block scrub step for a **RAID-Z** top (C `dsl_scan_scrub_cb` on a
/// raidz vdev + `vdev_raidz_io_done_verified`'s self-heal): the block is a
/// striped row, so the whole row is fresh-read and the assembled block
/// checksummed against the block pointer's digest; on failure the suspect
/// column combination is found by combrec and the reconstructed columns are
/// written back to the bad legs (the repair write — C
/// `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL`).
///
/// Returns the outcome plus the `devidx` list of the legs that carried the
/// bad copy (the caller folds them into the leaf vdev's checksum stats —
/// C `vdev_handle_error`'s `vs_checksum` increment; empty for a clean or
/// unrecoverable block).
pub fn scrub_block_raidz(
    exec: &RaidzExecutor,
    txg: Txg,
    bm: Zbookmark,
    bp: &BlkPtr,
    scan: &mut DslScan,
) -> (ScrubBlockOutcome, Vec<usize>) {
    // Holes and embedded blocks are scanned inside their containing block
    // (C skips them here — no I/O of their own).
    if bp.is_hole() || bp.is_embedded() {
        scan.visit(bm, 0, true);
        return (ScrubBlockOutcome::Skipped, Vec::new());
    }

    let offset = bp.blk_dva[0].offset;
    let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // The checksum gate (K7-3's `ZIO_FLAG_RAW` semantics): install the
    // candidate's physical (as-stored) bytes and re-verify against the
    // block pointer's digest.
    let zio = zio_read_phys(txg, ZioPriority::Scrub, offset, psize);
    zio.set_bp(*bp);
    let gate = |buf: &[u8]| {
        zio.set_data_buf(ZioBuf::from_vec(buf.to_vec()));
        zio.verify_checksum_only().is_ok()
    };

    match exec.scrub_repair(offset, psize, &gate) {
        Ok(bad) if bad.is_empty() => {
            // Every column verified — a clean block (C `dsl_scan_scrub_cb`
            // clean path: examined, zero repair I/O).
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Clean, Vec::new())
        }
        Ok(bad) => {
            // The K7 fold (once per block): a repaired block counts as
            // error + repaired.
            scan.record_error();
            scan.record_processed(psize);
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Repaired, bad)
        }
        Err(_) => {
            // No combination verified, or a device failure: an error was
            // recorded; the scan survives (C `dsl_scan_scrub_done`).
            scan.record_error();
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Unrecoverable, Vec::new())
        }
    }
}

/// The per-block scrub step for a **DRAID** top (C `dsl_scan_scrub_cb` on a
/// draid vdev + `vdev_draid_io_done_verified`'s self-heal — the standard
/// RAID-Z row machinery applied per draid group): the block is one or two
/// group rows, so every row is fresh-read and the assembled block
/// checksummed against the block pointer's digest; on failure the suspect
/// column combination is found by combrec per row and the reconstructed
/// columns are written back to the bad legs (the repair write — C
/// `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL`).
///
/// Returns the outcome plus the `devidx` list of the legs that carried the
/// bad copy (the caller folds them into the leaf vdev's checksum stats —
/// C `vdev_handle_error`'s `vs_checksum` increment; empty for a clean or
/// unrecoverable block).
pub fn scrub_block_draid(
    exec: &DraidExecutor,
    txg: Txg,
    bm: Zbookmark,
    bp: &BlkPtr,
    scan: &mut DslScan,
) -> (ScrubBlockOutcome, Vec<usize>) {
    // Holes and embedded blocks are scanned inside their containing block
    // (C skips them here — no I/O of their own).
    if bp.is_hole() || bp.is_embedded() {
        scan.visit(bm, 0, true);
        return (ScrubBlockOutcome::Skipped, Vec::new());
    }

    let offset = bp.blk_dva[0].offset;
    let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // The checksum gate (K7-3's `ZIO_FLAG_RAW` semantics): install the
    // candidate's physical (as-stored) bytes and re-verify against the
    // block pointer's digest.
    let zio = zio_read_phys(txg, ZioPriority::Scrub, offset, psize);
    zio.set_bp(*bp);
    let gate = |buf: &[u8]| {
        zio.set_data_buf(ZioBuf::from_vec(buf.to_vec()));
        zio.verify_checksum_only().is_ok()
    };

    match exec.scrub_repair(offset, psize, &gate) {
        Ok(bad) if bad.is_empty() => {
            // Every column verified — a clean block (C `dsl_scan_scrub_cb`
            // clean path: examined, zero repair I/O).
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Clean, Vec::new())
        }
        Ok(bad) => {
            // The K7 fold (once per block): a repaired block counts as
            // error + repaired.
            scan.record_error();
            scan.record_processed(psize);
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Repaired, bad)
        }
        Err(_) => {
            // No combination verified, or a device failure: an error was
            // recorded; the scan survives (C `dsl_scan_scrub_done`).
            scan.record_error();
            scan.visit(bm, psize, false);
            (ScrubBlockOutcome::Unrecoverable, Vec::new())
        }
    }
}

/// Resilver one block from a good (source) leg to a not-yet-participating
/// (destination) leg (K7-5, the single→mirror attach): read + verify the
/// source leg's copy, then write those **physical** bytes to the destination
/// leg.
///
/// This is the same raw physical copy K7-3's scrub repair does
/// ([`leg_read_verify`] + a `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL` write),
/// but driven with the resilver semantics: the source is a known-good leg
/// (the mirror serves from it) and the destination is the fresh leg being
/// brought up (C `vdev_mirror`'s `ZIO_FLAG_RESILVER` rebuild).
///
/// `Err` if the source leg failed verification (no good bytes to copy) or
/// the write to the destination leg failed.
fn resilver_block(
    source: &Arc<dyn BlockIo>,
    dest: &Arc<dyn BlockIo>,
    base: u64,
    txg: Txg,
    offset: u64,
    psize: u64,
    bp: &BlkPtr,
) -> Result<(), ZioError> {
    // The source leg is good (the mirror serves from it): read + verify to
    // obtain the physical bytes to copy (K7-3's `leg_read_verify`).
    let good = leg_read_verify(source, base, txg, offset, psize, bp)?;

    // A raw physical write to the destination leg (no re-compress) — the
    // resilver rebuild (C `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL |
    // ZIO_FLAG_RESILVER`).
    let w = zio_write_phys(txg, ZioPriority::Rebuild, offset, psize);
    w.set_bp(*bp);
    w.set_data(&good);
    w.set_flags(
        w.flags()
            .union(ZioFlags::IO_REPAIR)
            .union(ZioFlags::SELF_HEAL)
            .union(ZioFlags::RESILVER),
    );
    let executor = LegExecutor::new(Arc::clone(dest), base);
    match w.execute(&executor) {
        ZioError::Ok => Ok(()),
        e => Err(e),
    }
}

/// Resilver a block list from a good (source) leg to a fresh (destination)
/// leg (K7-5): for every `(bookmark, block pointer)` pair whose range the
/// destination's DTL still marks un-resilvered, copy the source's physical
/// bytes over. Holes and embedded blocks carry no data of their own (C
/// `dsl_scan_scrub_cb` skips them — no I/O), so they are left to the
/// caller's full-range clear (a fresh leg's DTL starts as one `[0, asize)`
/// range and is emptied when the resilver completes).
///
/// `dtl` is the destination leg's dirty-txg list; a block is skipped when its
/// `[offset, offset+psize)` range is already clear (a prior partial resilver
/// — C `dsl_scan_need_resilver`). Returns the number of blocks copied.
pub fn resilver_blocks(
    source: &Arc<dyn BlockIo>,
    dest: &Arc<dyn BlockIo>,
    base: u64,
    txg: Txg,
    blocks: &[(Zbookmark, BlkPtr)],
    dtl: &mut Dtl,
) -> Result<usize, ZioError> {
    let mut count = 0usize;
    for (_bm, bp) in blocks {
        // Holes and embedded blocks: no I/O of their own (C
        // `dsl_scan_scrub_cb` skip) — their data lives in the containing
        // block, so a fresh leg is trivially in sync here.
        if bp.is_hole() || bp.is_embedded() {
            continue;
        }
        let offset = bp.blk_dva[0].offset;
        let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
        // The destination already has this range (a prior partial resilver):
        // skip the copy (C `dsl_scan_need_resilver`).
        if !dtl.need_resilver(offset, offset + psize) {
            continue;
        }
        resilver_block(source, dest, base, txg, offset, psize, bp)?;
        dtl.clear_range(offset, offset + psize);
        count += 1;
    }
    Ok(count)
}

/// Resilver the **entire** data region from a good (source) leg to a fresh
/// (destination) leg (K7-5, the single→mirror attach): a raw physical copy
/// of every byte in the data region (from `base` to `base + data_size`), in
/// chunks. This is the full resilver (C `zpool attach`'s rebuild) — the new
/// leg becomes a **complete** replica of the pool's data region, including
/// the C MOS root (`objset_phys_t`) and the meta-dnode's dnode-array blocks
/// (which the MOS bptree walk in [`resilver_blocks`] does not cover).
///
/// The copy is a raw physical byte stream (no re-compress, no checksum
/// verification of the source — the source is a known-good leg), chunked so
/// a large device never allocates its whole data region at once.
///
/// Returns the number of bytes copied.
pub fn resilver_full_region(
    source: &Arc<dyn BlockIo>,
    dest: &Arc<dyn BlockIo>,
    base: u64,
    data_size: u64,
) -> Result<u64, ZioError> {
    const CHUNK: u64 = 256 * 1024; // 256 KiB bulk-I/O chunk
    let mut copied = 0u64;
    let mut offset = 0u64;
    let mut buf = vec![0u8; CHUNK as usize];
    while offset < data_size {
        let len = core::cmp::min(CHUNK, data_size - offset) as usize;
        let abs_offset = base + offset;
        source
            .read(abs_offset, &mut buf[..len])
            .map_err(ZioError::from_blockio_error)?;
        dest.write(abs_offset, &buf[..len])
            .map_err(ZioError::from_blockio_error)?;
        offset += len as u64;
        copied += len as u64;
    }
    dest.flush().map_err(ZioError::from_blockio_error)?;
    Ok(copied)
}

/// Copy one bounded slice of the data region from a good (source) leg to a
/// fresh (destination) leg (K7-2 / K7-5, the per-txg RESILVER slice): the
/// `len` bytes of `[offset, offset + len)` (relative to the data region; the
/// device offset is `base + offset`), read from `source` and written raw to
/// `dest`. Bounded by the caller's quantum so the scan advances **one slice
/// per `Spa::sync`** (C `dsl_scan_setup_check`'s per-txg hook) — the
/// `replacing` window is therefore observable across syncs, and a crash
/// mid-resilver resumes from the stored offset rather than re-running the
/// whole copy. Chunks at the same 256 KiB bulk-I/O bound as
/// [`resilver_full_region`] so a large device never allocates its whole data
/// region at once.
///
/// Returns the number of bytes copied.
pub fn resilver_copy_slice(
    source: &Arc<dyn BlockIo>,
    dest: &Arc<dyn BlockIo>,
    base: u64,
    offset: u64,
    len: u64,
) -> Result<u64, ZioError> {
    const CHUNK: u64 = 256 * 1024; // 256 KiB bulk-I/O chunk
    if len == 0 {
        return Ok(0);
    }
    let mut copied = 0u64;
    let mut off = 0u64;
    let mut buf = vec![0u8; CHUNK as usize];
    while off < len {
        let l = core::cmp::min(CHUNK, len - off) as usize;
        let abs = base + offset + off;
        source
            .read(abs, &mut buf[..l])
            .map_err(ZioError::from_blockio_error)?;
        dest.write(abs, &buf[..l])
            .map_err(ZioError::from_blockio_error)?;
        off += l as u64;
        copied += l as u64;
    }
    dest.flush().map_err(ZioError::from_blockio_error)?;
    Ok(copied)
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::fletcher4_compute;
    use oxidefs_kernel::blockio::{BlockIo, BlockIoError};

    /// An in-memory leaf (a full device).
    struct MemDev {
        buf: std::sync::Mutex<Vec<u8>>,
    }

    impl MemDev {
        fn new(size: u64) -> Self {
            Self {
                buf: std::sync::Mutex::new(vec![0u8; size as usize]),
            }
        }
        fn bytes(&self, offset: u64, len: usize) -> Vec<u8> {
            let data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + len].to_vec()
        }
        fn put(&self, offset: u64, bytes: &[u8]) {
            let mut data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl BlockIo for MemDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A leg that fails every data transfer (a faulted disk).
    struct FailDev;

    impl BlockIo for FailDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A leg whose reads fail (a read-faulty disk) but which still accepts
    /// writes — the mirror re-serves from the other leg, and the repair
    /// write lands (C `vdev_mirror_io_start` repair path).
    struct ReadFailDev;

    impl BlockIo for ReadFailDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    // Two independent legs that share nothing: `Arc` keeps a live handle for
    // the assertions below while `from_concrete` wraps each into the
    // object-safe leg (a `MemDev` is not `Clone` — a derived `Clone` would
    // copy the buffer).
    fn legs(a: &Arc<MemDev>, b: &Arc<MemDev>) -> [Arc<dyn BlockIo>; 2] {
        [
            Arc::from_concrete(Arc::clone(a)),
            Arc::from_concrete(Arc::clone(b)),
        ]
    }

    const BASE: u64 = crate::vdev::VDEV_LABEL_START_SIZE;
    const SIZE: u64 = 4096;
    const OFF: u64 = 1 << 20; // a data-region pool offset
    const TXG: Txg = Txg::from_u64(1);

    /// A fletcher4 block pointer at `OFF` of `SIZE` (the MVP write path's
    /// shape — `dmu/dnode.rs` `write_regular`).
    fn fletcher4_bp() -> BlkPtr {
        let data = vec![0xA5u8; SIZE as usize];
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = crate::io::blkptr::Dva {
            asize: SIZE,
            vdev: 0,
            offset: OFF,
            gang: false,
        };
        bp.lsize = SIZE;
        bp.psize = SIZE;
        bp.checksum = crate::chksum::ZioChecksum::Fletcher4.as_u8();
        bp.compress = crate::compress::ZioCompress::Off.as_u8();
        bp.cksum = fletcher4_compute(&data);
        bp
    }

    fn bm() -> Zbookmark {
        Zbookmark::from_parts(1, 2, 0, 0)
    }

    #[test]
    fn clean_mirror_is_examined_with_zero_repair() {
        // Both legs carry the good bytes.
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let good = vec![0xA5u8; SIZE as usize];
        a.put(BASE + OFF, &good);
        b.put(BASE + OFF, &good);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(&legs(&a, &b), BASE, TXG, bm(), &fletcher4_bp(), &mut scan);

        assert_eq!(out, ScrubBlockOutcome::Clean);
        assert_eq!(scan.examined(), SIZE);
        assert_eq!(scan.skipped(), 0);
        assert_eq!(scan.processed(), 0);
        assert_eq!(scan.errors(), 0);
    }

    #[test]
    fn corrupt_one_leg_repairs_it_from_the_good_leg() {
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let good = vec![0xA5u8; SIZE as usize];
        a.put(BASE + OFF, &good);
        b.put(BASE + OFF, &good);
        // Corrupt leg b (a known pattern).
        b.put(BASE + OFF, &[0xFFu8; 8]);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(&legs(&a, &b), BASE, TXG, bm(), &fletcher4_bp(), &mut scan);

        // The plan's fold: error + repaired, once per block.
        assert_eq!(out, ScrubBlockOutcome::Repaired);
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), SIZE);
        assert_eq!(scan.examined(), SIZE);
        // The bad leg is byte-identical to the good leg again — and the
        // good leg is untouched.
        assert_eq!(a.bytes(BASE + OFF, SIZE as usize), good);
        assert_eq!(b.bytes(BASE + OFF, SIZE as usize), good);
    }

    #[test]
    fn both_legs_bad_is_unrecoverable_error_only() {
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        a.put(BASE + OFF, &[0x11u8; 16]);
        b.put(BASE + OFF, &[0x22u8; 16]);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(&legs(&a, &b), BASE, TXG, bm(), &fletcher4_bp(), &mut scan);

        assert_eq!(out, ScrubBlockOutcome::Unrecoverable);
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), 0);
        assert_eq!(scan.examined(), SIZE);
    }

    #[test]
    fn device_failure_on_one_leg_is_repaired_like_a_bad_checksum() {
        // Leg a is a read-faulty disk (device error on read, not checksum);
        // leg b is good — the mirror hook re-serves from b and repairs a.
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let good = vec![0xA5u8; SIZE as usize];
        b.put(BASE + OFF, &good);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(
            &[
                Arc::from_concrete(Arc::new(ReadFailDev)),
                Arc::from_concrete(Arc::clone(&b)),
            ],
            BASE,
            TXG,
            bm(),
            &fletcher4_bp(),
            &mut scan,
        );

        assert_eq!(out, ScrubBlockOutcome::Repaired);
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), SIZE);
        assert_eq!(b.bytes(BASE + OFF, SIZE as usize), good);
    }

    #[test]
    fn read_fault_with_a_failed_repair_write_is_unrecoverable() {
        // Leg a fails both reads and the repair write — the good leg's bytes
        // never land, so the block is unrecoverable (error, no processed).
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        b.put(BASE + OFF, &vec![0xA5u8; SIZE as usize]);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(
            &[
                Arc::from_concrete(Arc::new(FailDev)),
                Arc::from_concrete(Arc::clone(&b)),
            ],
            BASE,
            TXG,
            bm(),
            &fletcher4_bp(),
            &mut scan,
        );

        assert_eq!(out, ScrubBlockOutcome::Unrecoverable);
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), 0);
        assert_eq!(scan.examined(), SIZE);
    }

    #[test]
    fn all_legs_faulted_is_unrecoverable() {
        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(
            &[
                Arc::from_concrete(Arc::new(FailDev)),
                Arc::from_concrete(Arc::new(FailDev)),
            ],
            BASE,
            TXG,
            bm(),
            &fletcher4_bp(),
            &mut scan,
        );
        assert_eq!(out, ScrubBlockOutcome::Unrecoverable);
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), 0);
    }

    #[test]
    fn hole_and_embedded_are_skipped_without_io() {
        let hole_bp = BlkPtr::ZERO; // a hole
        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(
            &[Arc::from_concrete(Arc::new(MemDev::new(BASE + OFF + SIZE)))],
            BASE,
            TXG,
            bm(),
            &hole_bp,
            &mut scan,
        );
        assert_eq!(out, ScrubBlockOutcome::Skipped);
        assert_eq!(scan.skipped(), 0); // visit(bm, 0, true) — zero bytes
        assert_eq!(scan.examined(), 0);
        assert_eq!(scan.errors(), 0);

        // An embedded block (checksum carried inline) is likewise skipped.
        let mut emb_bp = BlkPtr::ZERO;
        emb_bp.embedded = true;
        emb_bp.lsize = SIZE;
        let mut scan2 = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out2 = scrub_block(
            &[Arc::from_concrete(Arc::new(MemDev::new(BASE + OFF + SIZE)))],
            BASE,
            TXG,
            bm(),
            &emb_bp,
            &mut scan2,
        );
        assert_eq!(out2, ScrubBlockOutcome::Skipped);
        assert_eq!(scan2.errors(), 0);
    }

    #[test]
    fn scrub_blocks_folds_every_block_once() {
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let good = vec![0xA5u8; SIZE as usize];
        a.put(BASE + OFF, &good);
        b.put(BASE + OFF, &good);
        b.put(BASE + OFF, &[0xEEu8; 4]); // one bad leg on this block

        let blocks: [(Zbookmark, BlkPtr); 2] = [
            (bm(), fletcher4_bp()),
            (Zbookmark::from_parts(1, 2, 0, 1), BlkPtr::ZERO), // a hole
        ];
        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_blocks(&legs(&a, &b), BASE, TXG, &blocks, &mut scan);

        assert_eq!(
            out,
            vec![ScrubBlockOutcome::Repaired, ScrubBlockOutcome::Skipped]
        );
        assert_eq!(scan.errors(), 1);
        assert_eq!(scan.processed(), SIZE);
        assert_eq!(scan.examined(), SIZE);
        assert_eq!(scan.skipped(), 0);
    }

    #[test]
    fn repair_is_byte_exact_over_the_whole_block() {
        // A non-uniform payload, corrupted mid-block: the repair must
        // restore every byte, not just the corrupted run.
        let mut data = Vec::with_capacity(SIZE as usize);
        for i in 0..SIZE as usize {
            data.push((i & 0xFF) as u8);
        }
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        a.put(BASE + OFF, &data);
        b.put(BASE + OFF, &data);
        b.put(BASE + OFF + 1000, &[0x00u8; 64]);

        let mut bp = fletcher4_bp();
        bp.cksum = fletcher4_compute(&data);

        let mut scan = DslScan::new(crate::dsl::scan::POOL_SCAN_SCRUB, 0);
        let out = scrub_block(&legs(&a, &b), BASE, TXG, bm(), &bp, &mut scan);
        assert_eq!(out, ScrubBlockOutcome::Repaired);
        assert_eq!(b.bytes(BASE + OFF, SIZE as usize), data);
        assert_eq!(a.bytes(BASE + OFF, SIZE as usize), data);
    }

    #[test]
    fn resilver_copies_the_good_leg_byte_exact_to_the_fresh_leg() {
        // A non-uniform payload on the good (source) leg; the fresh (dest) leg
        // is empty. The resilver must copy every byte to the fresh leg and
        // clear the DTL's range for the block.
        let mut data = Vec::with_capacity(SIZE as usize);
        for i in 0..SIZE as usize {
            data.push((i & 0xFF) as u8);
        }
        let src_mem = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let dst_mem = Arc::new(MemDev::new(BASE + OFF + SIZE));
        src_mem.put(BASE + OFF, &data);
        let source = Arc::from_concrete(Arc::clone(&src_mem));
        let dest = Arc::from_concrete(Arc::clone(&dst_mem));

        let mut bp = fletcher4_bp();
        bp.cksum = fletcher4_compute(&data);

        // The fresh leg starts as "fully un-resilvered" (one `[0, size)` range).
        let mut dtl = Dtl::new();
        dtl.full_range(OFF + SIZE);
        assert!(
            dtl.need_resilver(OFF, OFF + SIZE),
            "the block needs resilvering"
        );

        let copied = resilver_blocks(&source, &dest, BASE, TXG, &[(bm(), bp)], &mut dtl).unwrap();

        assert_eq!(copied, 1, "one block was copied");
        assert_eq!(
            dst_mem.bytes(BASE + OFF, SIZE as usize),
            data,
            "the fresh leg is byte-exact"
        );
        assert_eq!(
            src_mem.bytes(BASE + OFF, SIZE as usize),
            data,
            "the good leg is untouched"
        );
        assert!(
            !dtl.need_resilver(OFF, OFF + SIZE),
            "the block's range is clear after the resilver"
        );
    }
}
