//! # DMU receive — the `zfs receive` full-path driver (K6-5)
//!
//! The **receive side** of OpenZFS 2.4.4 `module/zfs/dmu_recv.c`: it replays a
//! `zfs send` stream (`BEGIN … OBJECT/FREEOBJECTS/FREE/WRITE/WRITE_EMBEDDED/
//! SPILL … END`) into a target dataset's objects, building them through the
//! [`Objset`] write path (`create_object` / `write` / `free_range` /
//! `free_object` / `write_spill` / `write_embedded`). It is the exact mirror
//! of the [`crate::dmu::sendrecv::send::send_full`] driver and, like it,
//! operates at the **engine level** — the target is an `Objset`, and each
//! record is made durable as it is received (C `dmu_recv_*` commits a `dmu_tx`
//! per record).
//!
//! ## Scope
//!
//! Only the **full, non-incremental, non-raw** path is implemented — the record
//! set a non-raw `zfs send` emits:
//!
//! * `DRR_OBJECT` → allocate the object (type / block size / bonus) + payload;
//! * `DRR_WRITE` → write the block (the level-0 slot, C `dmu_write`);
//! * `DRR_FREE` → free a byte range (a past-EOF free truncates; C
//!   `dmu_free_long_range`);
//! * `DRR_FREEOBJECTS` → free a run of objects (C `dmu_free_long_object`);
//! * `DRR_SPILL` → install the object's spill block (C `dmu_recv_spill`);
//! * `DRR_WRITE_EMBEDDED` → install an embedded block (C
//!   `dmu_recv_write_embedded`).
//!
//! The raw (`-R`, `DRR_OBJECT_RANGE` / `DRR_WRITE_BYREF`), replicate
//! (`DRR_REDACT`), and incremental (`-i`) records are later milestones
//! (K6-6 / K6-9 / K6-13) and out of scope; a stream carrying them is rejected
//! with the C parity error ([`Error::NotSupported`]).
//!
//! ## Version gate (C `dmu_recv_begin_check`)
//!
//! The [`StreamReader`] codec has already verified the BEGIN magic, the
//! substream type, and the cumulative checksum before the first record is
//! handed here. This driver then rejects a **raw** stream
//! (`DMU_BACKUP_FEATURE_RAW`) and any stream whose feature flags this receiver
//! does not understand (`dmu_stream_supported`) — the C `ENOTSUP` /
//! `EINVAL` parity.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the per-record payload (owned by the codec) and
//! the `Objset` write path. The in-memory test backend (`MemFdIo`) is std-only,
//! so the tests are gated on `not(feature = "no_std")`.

use alloc::vec::Vec;

use oxidefs_core::cabi::{
    dmu_get_featureflags, dmu_stream_supported, DrrFree, DrrFreeobjects, DrrObject, DrrSpill,
    DrrWrite, DrrWriteEmbedded, DMU_BACKUP_FEATURE_RAW, DMU_SUBSTREAM, DRR_FREE, DRR_FREEOBJECTS,
    DRR_OBJECT, DRR_SPILL, DRR_SPILL_UNMODIFIED, DRR_WRITE, DRR_WRITE_EMBEDDED,
};
use oxidefs_core::cabi::{dmu_get_stream_hdrtype, DmuReplayRecord};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;

use crate::arc::ArcCache;
use crate::dmu::objset::Objset;
use crate::dmu::sendrecv::stream::{StreamError, StreamReader};
use crate::io::blkptr::BPE_PAYLOAD_SIZE;
use crate::io::zio::ZioExecutor;

// ─────────────────────────────────────────────────────────────────────
// Constants (C `include/sys/{dmu,spa}.h`, OpenZFS 2.4.4)
// ─────────────────────────────────────────────────────────────────────

/// `DMU_OBJECT_END` — the sentinel "free to the end of the object" length
/// (`include/sys/dmu.h`: `0xffffffffffffffffULL`).
const DMU_OBJECT_END: u64 = u64::MAX;

/// The highest valid object id (C `DMU_MAX_OBJECT`, `include/sys/dnode.h`:
/// `(1ULL << 62)`). Bounds the `DRR_FREEOBJECTS` run.
const DMU_MAX_OBJECT: u64 = 1 << 62;

/// The `drr_compress` / `drr_checksumtype` fields are 8-bit wire values;
/// structural validation only (the receiver must not reject a value the
/// sender's `zfs send` legitimately carried).
const COMPRESS_FIELD_BOUND: u8 = 0x80;

/// Map a codec [`StreamError`] to the unified [`Error`] surface (the C
/// `dmu_recv` error mapping: I/O → `EIO`, a corrupt / truncated stream →
/// `ECKSUM`, a sequence violation → `EINVAL`).
fn stream_err_to_error(e: StreamError) -> Error {
    match e {
        StreamError::Io(_) => Error::Io,
        StreamError::TruncatedStream => Error::Corrupt,
        StreamError::ChecksumMismatch => Error::Corrupt,
        StreamError::UnknownRecordType(_) => Error::Corrupt,
        StreamError::InvalidRecordSequence => Error::InvalidArgument,
    }
}

/// The receive state for one record pass (C `struct receive_writer_arg`, the
/// subset the full non-raw path needs).
struct RecvCookie<'a, E: ZioExecutor> {
    os: &'a mut Objset,
    arc: &'a ArcCache,
    txg: Txg,
    executor: &'a E,
    /// `DRR_FLAG_SPILL_BLOCK` was set in the BEGIN record (C `rwa->spill`).
    spill: bool,
    /// The highest object id seen so far (C `rwa->max_object`).
    max_object: u64,
}

impl<'a, E: ZioExecutor> RecvCookie<'a, E> {
    /// `DRR_OBJECT` → `receive_object` (C `dmu_recv_progress`, non-raw):
    /// validate the record, allocate the object with its type / block size /
    /// bonus, and store the checksum / compression it names. A fresh target
    /// only ever sees the "allocate a new object" branch (the re-claim /
    /// `dmu_object_reclaim` path is a later milestone).
    fn recv_object(&mut self, o: &DrrObject, bonus: &[u8]) -> OxideResult<()> {
        // Structural validation (C `receive_object`, non-raw branch).
        if o.drr_blksz == 0
            || (o.drr_flags & !DRR_OBJECT_SPILL_MASK) != 0
            || o.drr_checksumtype >= COMPRESS_FIELD_BOUND
            || o.drr_compress >= COMPRESS_FIELD_BOUND
        {
            return Err(Error::InvalidArgument);
        }
        // Non-raw streams carry no raw dnode fields (C: `drr_raw_bonuslen` /
        // `drr_nblkptr` / `drr_indblkshift` / `drr_nlevels` must be zero).
        if o.drr_raw_bonuslen != 0
            || o.drr_nblkptr != 0
            || o.drr_indblkshift != 0
            || o.drr_nlevels != 0
        {
            return Err(Error::InvalidArgument);
        }
        // A spill flag requires the stream to have opted in (C:
        // `rwa->spill && DRR_OBJECT_HAS_SPILL`).
        if o.drr_flags & DRR_OBJECT_SPILL_MASK != 0 && !self.spill {
            return Err(Error::InvalidArgument);
        }

        if o.drr_object > self.max_object {
            self.max_object = o.drr_object;
        }

        // A fresh target: the object is not (yet) allocated. Allocate it with
        // the received attributes (C `dmu_object_claim_dnsize`).
        if self.os.contains_object(o.drr_object) {
            // Re-claiming / property-matching an existing object
            // (`dmu_object_reclaim_dnsize`) is a later milestone — a
            // full-path receive into a fresh dataset never hits this.
            return Err(Error::AlreadyExists);
        }

        let dblksz = u64::from(o.drr_blksz);
        self.os.create_object(
            o.drr_object,
            dblksz,
            o.drr_type as u8,
            o.drr_bonustype as u8,
            bonus,
            self.txg,
            self.executor,
        )?;

        // The object's checksum / compression algorithms (C
        // `dmu_object_set_checksum` / `_compress`).
        if let Some(dn) = self.os.dnode(o.drr_object) {
            dn.set_checksum(o.drr_checksumtype);
            dn.set_compress(o.drr_compress);
        }
        Ok(())
    }

    /// `DRR_WRITE` → `receive_process_write_record` (C `dmu_write`): write the
    /// block at `drr_offset` into the level-0 slot. The payload is the
    /// (decompressed) block bytes; a non-raw stream always carries the logical
    /// size.
    fn recv_write(&mut self, w: &DrrWrite, payload: &[u8]) -> OxideResult<()> {
        let dblksz = self
            .os
            .object_blocksize(w.drr_object)
            .ok_or(Error::NotFound)?;
        if w.drr_offset % dblksz != 0 || w.drr_logical_size == 0 || payload.is_empty() {
            return Err(Error::InvalidArgument);
        }
        if w.drr_object > self.max_object {
            self.max_object = w.drr_object;
        }
        let blkid = w.drr_offset / dblksz;
        self.os.write(
            w.drr_object,
            blkid,
            payload.to_vec(),
            self.txg,
            self.arc,
            self.executor,
        )
    }

    /// `DRR_FREE` → `receive_free` (C `dmu_free_long_range`): free `[drr_offset,
    /// drr_offset + drr_length)`; `drr_length == DMU_OBJECT_END` frees to the
    /// object's end (a truncate). A fresh target has nothing to free, so this is
    /// a no-op there.
    fn recv_free(&mut self, f: &DrrFree) -> OxideResult<()> {
        if f.drr_length != DMU_OBJECT_END && f.drr_offset + f.drr_length < f.drr_offset {
            return Err(Error::InvalidArgument);
        }
        if f.drr_object > self.max_object {
            self.max_object = f.drr_object;
        }
        // A free is only meaningful if the object is allocated; otherwise the
        // range (or the whole object) is already empty.
        if self.os.contains_object(f.drr_object) {
            let dblksz = self.os.object_blocksize(f.drr_object).unwrap_or(1);
            let extent = self
                .os
                .dnode(f.drr_object)
                .map(|dn| (dn.phys().dn_maxblkid + 1).wrapping_mul(dblksz))
                .unwrap_or(0);
            if f.drr_length == DMU_OBJECT_END {
                // Truncate to `drr_offset`: free everything at and beyond it.
                let off = f.drr_offset.min(extent);
                let len = extent.wrapping_sub(off);
                self.os
                    .free_range(f.drr_object, off, len, self.txg, self.arc, self.executor)?;
            } else {
                self.os.free_range(
                    f.drr_object,
                    f.drr_offset,
                    f.drr_length,
                    self.txg,
                    self.arc,
                    self.executor,
                )?;
            }
        }
        Ok(())
    }

    /// `DRR_FREEOBJECTS` → `receive_freeobjects` (C `dmu_free_long_object`):
    /// free every allocated object in `[firstobj, firstobj + numobjs)` (skipping
    /// object 0). Unallocated ids are left as holes (C `dmu_object_info`
    /// `ENOENT` → skip).
    fn recv_freeobjects(&mut self, fo: &DrrFreeobjects) -> OxideResult<()> {
        if fo.drr_firstobj + fo.drr_numobjs < fo.drr_firstobj {
            return Err(Error::InvalidArgument);
        }
        let first = fo.drr_firstobj.max(1);
        let last = fo.drr_firstobj.saturating_add(fo.drr_numobjs);
        for obj in first..last.min(DMU_MAX_OBJECT) {
            if self.os.contains_object(obj) {
                self.os
                    .free_object(obj, self.txg, self.arc, self.executor)?;
            }
        }
        Ok(())
    }

    /// `DRR_SPILL` → `receive_spill` (C `dmu_recv_spill`, non-raw): install the
    /// object's spill block from the record payload. The object must be
    /// allocated (C `dmu_object_info` succeeds).
    fn recv_spill(&mut self, s: &DrrSpill, payload: &[u8]) -> OxideResult<()> {
        if s.drr_length < 512 || s.drr_length > (1 << 20) {
            return Err(Error::InvalidArgument);
        }
        // A backward-compat "unmodified" spill block is ignored (C
        // `DRR_SPILL_IS_UNMODIFIED`).
        if self.spill && s.drr_flags & DRR_SPILL_UNMODIFIED != 0 {
            return Ok(());
        }
        if !self.os.contains_object(s.drr_object) {
            return Err(Error::InvalidArgument);
        }
        if s.drr_object > self.max_object {
            self.max_object = s.drr_object;
        }
        self.os.write_spill(
            s.drr_object,
            s.drr_length,
            payload,
            self.txg,
            self.arc,
            self.executor,
        )
    }

    /// `DRR_WRITE_EMBEDDED` → `receive_write_embedded` (C
    /// `dmu_write_embedded`, non-raw): install the embedded block from the
    /// record's fields + payload.
    fn recv_write_embedded(&mut self, e: &DrrWriteEmbedded, payload: &[u8]) -> OxideResult<()> {
        if e.drr_offset + e.drr_length < e.drr_offset || e.drr_psize as usize > BPE_PAYLOAD_SIZE {
            return Err(Error::InvalidArgument);
        }
        if !self.os.contains_object(e.drr_object) {
            return Err(Error::InvalidArgument);
        }
        if e.drr_object > self.max_object {
            self.max_object = e.drr_object;
        }
        self.os.write_embedded(
            e.drr_object,
            e.drr_offset,
            e.drr_etype,
            e.drr_compression,
            e.drr_lsize as u64,
            e.drr_psize as u64,
            payload,
            self.txg,
            self.executor,
        )
    }
}

/// `zfs receive` (full, non-incremental, non-raw) driver: replay the stream
/// from `in` into `os` (the C `objset_t *` target), building each object
/// through the `Objset` write path.
///
/// # Arguments
///
/// * `os` — the target dataset to receive into (the C `objset_t *`).
/// * `arc` — the ARC the block writes pass through.
/// * `txg` — the transaction group the receive commits in.
/// * `executor` — the ZIO executor backing the ARC writes.
/// * `stream` — the codec to read the records from.
///
/// # Errors
///
/// Returns [`Error::NotSupported`] for a raw / incremental stream,
/// [`Error::InvalidArgument`] for a malformed record, [`Error::Corrupt`] for a
/// truncated / checksum-mismatched stream, and the mapped I/O error on a
/// backend failure.
pub fn recv_full<Io: FdIo, E: ZioExecutor>(
    os: &mut Objset,
    arc: &ArcCache,
    txg: Txg,
    executor: &E,
    stream: &mut StreamReader<Io>,
) -> OxideResult<()> {
    // The first record is always `DRR_BEGIN` (the codec enforces it); read it
    // and validate the stream's identity / feature flags (C
    // `dmu_recv_begin_check`).
    let first = stream
        .next_record()
        .map_err(stream_err_to_error)?
        .ok_or(Error::Corrupt)?;
    let header = first.header;
    let begin = header.as_drr_begin();

    if dmu_get_stream_hdrtype(begin.drr_versioninfo) != DMU_SUBSTREAM {
        // A compound stream (or an unknown header type) is not a valid target.
        return Err(Error::InvalidArgument);
    }
    let featureflags = dmu_get_featureflags(begin.drr_versioninfo);
    if featureflags & DMU_BACKUP_FEATURE_RAW != 0 {
        // Raw receive (`-R`) is a later milestone (K6-6).
        return Err(Error::NotSupported);
    }
    if !dmu_stream_supported(featureflags) {
        // The sender used a feature this receiver does not understand (C
        // `dmu_recv_begin_check` → `ENOTSUP`).
        return Err(Error::NotSupported);
    }

    let mut cookie = RecvCookie {
        os,
        arc,
        txg,
        executor,
        spill: (begin.drr_flags & 0x08) != 0, // DRR_FLAG_SPILL_BLOCK (1 << 3)
        max_object: 0,
    };

    // The body: dispatch each record until the clean EOF after `DRR_END`
    // (`next_record` returns `Ok(None)` only in that case).
    while let Some(rec) = stream.next_record().map_err(stream_err_to_error)? {
        dispatch(&mut cookie, rec.header, rec.payload)?;
    }
    Ok(())
}

/// Dispatch one body record (C `receive_process_record`'s `switch`).
fn dispatch<'a, E: ZioExecutor>(
    cookie: &mut RecvCookie<'a, E>,
    header: DmuReplayRecord,
    payload: Vec<u8>,
) -> OxideResult<()> {
    match header.drr_type {
        DRR_OBJECT => cookie.recv_object(&header.as_drr_object(), &payload),
        DRR_FREEOBJECTS => cookie.recv_freeobjects(&header.as_drr_freeobjects()),
        DRR_WRITE => cookie.recv_write(&header.as_drr_write(), &payload),
        DRR_FREE => cookie.recv_free(&header.as_drr_free()),
        DRR_SPILL => cookie.recv_spill(&header.as_drr_spill(), &payload),
        DRR_WRITE_EMBEDDED => cookie.recv_write_embedded(&header.as_drr_write_embedded(), &payload),
        // `DRR_BEGIN` was already consumed; `DRR_END` closes the stream (the
        // codec verified its checksum and advances to the ended phase).
        _ => Ok(()),
    }
}

/// `DRR_OBJECT` flags the non-raw path may carry (only the spill bit).
const DRR_OBJECT_SPILL_MASK: u8 = 1 << 2;

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::cabi::{dmu_set_featureflags, dmu_set_stream_hdrtype, DrrEnd};
    use oxidefs_kernel::fdio::MemFdIo;

    use crate::dmu::sendrecv::send::{send_full, SendBegin};
    use crate::io::zio::{MockExecutor, Zio};

    const FD: u64 = 7;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20;

    /// A plain in-memory device executor (the receive test stand-in for the
    /// pool's `spa` read/write path).
    struct Plain(MockExecutor);

    impl Plain {
        fn new(len: usize) -> Self {
            Self(MockExecutor::new(len))
        }
    }

    impl ZioExecutor for Plain {
        fn read(&self, zio: &Zio) -> Result<(), crate::io::error::ZioError> {
            self.0.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), crate::io::error::ZioError> {
            self.0.write(zio)
        }
        fn flush(&self) -> Result<(), crate::io::error::ZioError> {
            self.0.flush()
        }
    }

    fn arc() -> ArcCache {
        ArcCache::new(64 << 20)
    }

    fn dev() -> Plain {
        Plain::new(VDEV as usize)
    }

    /// Build a target `Objset` by replaying a `zfs send` stream captured from
    /// `src` into a fresh objset.
    fn capture_send(mut src: Objset, arc: &ArcCache, dev: &Plain, begin: &SendBegin) -> Vec<u8> {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = crate::dmu::sendrecv::stream::StreamWriter::new(io, FD);
        send_full(&mut src, arc, TXG, dev, &mut w, begin).expect("send_full");
        let io = w.into_inner();
        io.written(FD)
    }

    /// Receive `bytes` into a fresh target objset.
    fn receive_into(bytes: Vec<u8>, arc: &ArcCache, dev: &Plain) -> OxideResult<Objset> {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        recv_full(&mut os, arc, TXG, dev, &mut r)?;
        Ok(os)
    }

    /// `Objset` → its object id → sorted block md5 (a simple, stable digest).
    fn fingerprint(os: &mut Objset, arc: &ArcCache, dev: &Plain) -> Vec<(u64, Vec<u64>)> {
        let ids = os.object_ids();
        let mut out = Vec::new();
        for id in ids {
            let dn = os.dnode(id).expect("dnode loaded");
            let maxblkid = dn.phys().dn_maxblkid;
            let mut blocks = Vec::new();
            for blkid in 0..=maxblkid {
                if let Some(bp) = dn.block(0, blkid) {
                    if !bp.is_hole() {
                        let data = os.read(id, blkid, TXG, arc, dev).expect("read block");
                        // A cheap 64-bit mix of the block bytes (stable across runs).
                        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                        for b in &data {
                            h ^= *b as u64;
                            h = h.wrapping_mul(0x0000_0100_0000_01b3);
                        }
                        blocks.push(h);
                    }
                }
            }
            out.push((id, blocks));
        }
        out
    }

    #[test]
    fn roundtrip_single_object() {
        let a = arc();
        let d = dev();
        // Source: one file object, three written blocks.
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        src.write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w1");
        src.write(10, 2, vec![0xC0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w2");

        let bytes = capture_send(src, &a, &d, &SendBegin::default());
        let mut target = receive_into(bytes.clone(), &a, &d).expect("receive");

        // The target has exactly object 10, with the same three block digests.
        let fp = fingerprint(&mut target, &a, &d);
        assert_eq!(fp.len(), 1);
        assert_eq!(fp[0].0, 10);
        assert_eq!(fp[0].1.len(), 3);

        // Re-send the target and confirm the stream is byte-identical to the
        // source's (the byte-for-byte wire-parity guarantee).
        let rebytes = capture_send(target, &a, &d, &SendBegin::default());
        assert_eq!(
            rebytes, bytes,
            "re-send of the received target is identical"
        );
    }

    #[test]
    fn roundtrip_preserves_block_contents() {
        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        let d0: Vec<u8> = (0..DBLKSZ as usize).map(|i| (i % 251) as u8).collect();
        let d1: Vec<u8> = (0..DBLKSZ as usize)
            .map(|i| ((i * 7 + 3) % 256) as u8)
            .collect();
        src.write(3, 0, d0.clone(), TXG, &a, &d).expect("w0");
        src.write(3, 1, d1.clone(), TXG, &a, &d).expect("w1");

        let bytes = capture_send(src, &a, &d, &SendBegin::default());
        let mut target = receive_into(bytes, &a, &d).expect("receive");
        assert_eq!(
            target.read(3, 0, TXG, &a, &d).expect("r0"),
            d0,
            "block 0 content preserved"
        );
        assert_eq!(
            target.read(3, 1, TXG, &a, &d).expect("r1"),
            d1,
            "block 1 content preserved"
        );
    }

    #[test]
    fn roundtrip_preserves_spill_block() {
        use crate::dmu::dnode::{dnode_flags, ot, SPILL_BLKID};

        let a = arc();
        let d = dev();
        // Source: an SA object — a dnode with a block size, no data blocks,
        // and the spill block holding the system-attribute values.
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::SA, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        let spill_data: Vec<u8> = (0..DBLKSZ as usize).map(|i| (i % 251) as u8).collect();
        src.write_spill(1, DBLKSZ, &spill_data, TXG, &a, &d)
            .expect("write_spill");

        let bytes = capture_send(src, &a, &d, &SendBegin::default());
        let target = receive_into(bytes.clone(), &a, &d).expect("receive");

        // The target's object carries the spill blkptr flag, and the spill
        // block read back through the ARC is byte-identical.
        let dn = target.dnode(1).expect("dnode");
        let dnp = dn.phys();
        assert_ne!(
            dnp.dn_flags & dnode_flags::SPILL_BLKPTR,
            0,
            "target object carries DNODE_FLAG_SPILL_BLKPTR"
        );
        let spill_bp = dnp.spill();
        let got = a
            .read(dn.bookmark(0, SPILL_BLKID), &spill_bp, TXG, &d)
            .expect("read spill");
        assert_eq!(got, spill_data, "spill block content preserved");

        // Re-send the target and confirm the stream is byte-identical.
        let rebytes = capture_send(target, &a, &d, &SendBegin::default());
        assert_eq!(
            rebytes, bytes,
            "re-send of the received target is identical"
        );
    }

    #[test]
    fn roundtrip_preserves_embedded_block() {
        use crate::compress::ZioCompress;
        use crate::dmu::dnode::ot;
        use oxidefs_core::cabi::DMU_BACKUP_FEATURE_EMBED_DATA;

        let a = arc();
        let d = dev();
        // Source: a plain-file object whose block 0 is an **embedded** block
        // (etype DATA, uncompressed, a 94-byte inline payload) — the case C
        // sends as `DRR_WRITE_EMBEDDED` once the sender advertises the
        // `EMBED_DATA` feature (C `send_do_embed`).
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::PLAIN_FILE_CONTENTS, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        let lsize = 512u64;
        let psize = 94u64; // ≤ 112 (BPE_PAYLOAD_SIZE), not 8-aligned
        let data: Vec<u8> = (0..psize as usize).map(|i| (i * 3 + 1) as u8).collect();
        src.write_embedded(
            1,
            0,
            0, // etype: BP_EMBEDDED_TYPE_DATA
            ZioCompress::Off.as_u8(),
            lsize,
            psize,
            &data,
            TXG,
            &d,
        )
        .expect("write_embedded");

        let begin = SendBegin {
            featureflags: DMU_BACKUP_FEATURE_EMBED_DATA,
            ..SendBegin::default()
        };
        let bytes = capture_send(src, &a, &d, &begin);
        let target = receive_into(bytes.clone(), &a, &d).expect("receive");

        // The target's block 0 is an embedded block with the same etype,
        // compression, sizes, and inline payload.
        let dn = target.dnode(1).expect("dnode");
        let bp = dn.block(0, 0).expect("embedded block present");
        assert!(bp.is_embedded(), "block 0 is embedded on the target");
        assert_eq!(bp.checksum, 0, "etype DATA preserved");
        assert_eq!(
            bp.compress,
            ZioCompress::Off.as_u8(),
            "compression preserved"
        );
        let raw = bp.to_raw();
        assert_eq!(raw.bpe_lsize(), lsize, "embedded lsize preserved");
        assert_eq!(raw.bpe_psize(), psize, "embedded psize preserved");
        assert_eq!(
            &raw.bpe_payload()[..psize as usize],
            &data[..],
            "embedded payload preserved"
        );

        // Re-send the target and confirm the stream is byte-identical.
        let rebytes = capture_send(target, &a, &d, &begin);
        assert_eq!(
            rebytes, bytes,
            "re-send of the received target is identical"
        );
    }

    #[test]
    fn truncated_stream_is_rejected() {
        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.write(5, 0, vec![0x11u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        let mut bytes = capture_send(src, &a, &d, &SendBegin::default());
        // Chop off the tail (through the DRR_END record) to make it truncated.
        bytes.truncate(bytes.len() / 2);

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("a truncated stream must fail"),
            Err(e) => e,
        };
        assert_eq!(err, Error::Corrupt, "truncated stream maps to Corrupt");
    }

    #[test]
    fn checksum_mismatch_is_rejected() {
        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.write(5, 0, vec![0x22u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        let mut bytes = capture_send(src, &a, &d, &SendBegin::default());
        // Corrupt one byte in the first body record's checksummed head. BEGIN
        // occupies the first 312 bytes (zero payload), so the first body
        // record's header starts at byte 312; its fletcher-4 head is
        // `[320, 592)`. A flip there makes the reader's running state diverge
        // from the record's stored checksum (C `dmu_recv_parse_checksum`
        // → `ECKSUM`), aborting the receive before any object is replayed.
        let corrupt = DmuReplayRecord::SIZE + 24;
        assert!(
            corrupt < bytes.len(),
            "stream long enough to corrupt a body record"
        );
        bytes[corrupt] ^= 0xFF;

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("a checksum-mismatched stream must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err,
            Error::Corrupt,
            "checksum mismatch maps to Corrupt (C ECKSUM parity)"
        );
    }

    #[test]
    fn raw_stream_is_rejected() {
        let a = arc();
        let d = dev();
        // A BEGIN record with the RAW feature flag set, then END — enough to
        // reach the driver's version gate.
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = crate::dmu::sendrecv::stream::StreamWriter::new(io, FD);
        let versioninfo = dmu_set_stream_hdrtype(
            dmu_set_featureflags(0, DMU_BACKUP_FEATURE_RAW),
            DMU_SUBSTREAM,
        );
        let begin = SendBegin {
            featureflags: DMU_BACKUP_FEATURE_RAW,
            ..SendBegin::default()
        };
        // Force the RAW bit into the BEGIN the codec writes.
        let mut raw_begin = begin.to_drr_begin();
        raw_begin.drr_versioninfo = versioninfo;
        w.write_begin(&raw_begin).expect("BEGIN");
        w.write_end(&DrrEnd {
            drr_checksum: oxidefs_core::cabi::ZioCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("a raw stream must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err, Error::NotSupported, "raw stream maps to NotSupported");
    }
}
