//! # DMU receive — the `zfs receive` full / raw / incremental driver (K6-5 / K6-6 / K6-13)
//!
//! The **receive side** of OpenZFS `module/zfs/dmu_recv.c`: it replays a
//! `zfs send` stream (`BEGIN … OBJECT_RANGE/OBJECT/FREEOBJECTS/FREE/
//! WRITE/WRITE_EMBEDDED/SPILL/REDACT … END`) into a target dataset's objects,
//! building them through the [`Objset`] write path (`create_object` / `write`
//! / `free_range` / `free_object` / `write_spill` / `write_embedded`). It is
//! the exact mirror of the [`crate::dmu::sendrecv::send::send_full`] driver
//! and, like it, operates at the **engine level** — the target is an `Objset`,
//! and each record is made durable as it is received (C `dmu_recv_*` commits a
//! `dmu_tx` per record).
//!
//! ## Scope
//!
//! The **full** and **incremental** (`-i`) paths, both the non-raw and the
//! raw (`-R`) record sets:
//!
//! * `DRR_OBJECT` → allocate the object (type / block size / bonus) + payload;
//! * `DRR_WRITE` → write the block (the level-0 slot, C `dmu_write`);
//! * `DRR_FREE` → free a byte range (a past-EOF free truncates; C
//!   `dmu_free_long_range`);
//! * `DRR_FREEOBJECTS` → free a run of objects (C `dmu_free_long_object`);
//! * `DRR_SPILL` → install the object's spill block (C `dmu_recv_spill`);
//! * `DRR_WRITE_EMBEDDED` → install an embedded block (C
//!   `dmu_recv_write_embedded`);
//! * `DRR_OBJECT_RANGE` → raw-only: declare the dnode-block range the
//!   following `DRR_OBJECT` records must fall in (C `receive_object_range`);
//! * `DRR_REDACT` → redact (invalidate) a byte range; C processes these
//!   as frees (`receive_redact` is an exact alias of `receive_free`), and
//!   so does this driver.
//!
//! The replicate (`-R` properties / clone) record handling is a later
//! milestone (K6-9) and out of scope. Incremental receive (K6-13) replays a
//! `zfs send -i` delta stream onto an existing dataset: a `DRR_OBJECT` that
//! re-declares an already-allocated object is reconciled (re-claimed when
//! its properties differ, C `dmu_object_reclaim_dnsize`), and a stale spill
//! block is removed when the delta does not carry one (C
//! `dmu_object_rm_spill`).
//!
//! ## Raw receive (K6-6) — what it means here
//!
//! In the current reference tree the raw path does **not** transmit
//! blkptrs (`DRR_WRITE_BYREF` was removed upstream and is not dispatched in
//! `receive_process_record`): a raw `DRR_WRITE` carries the block's
//! **verbatim on-disk bytes** plus its original checksum / compression /
//! encryption parameters, and C replays it with `ZIO_FLAG_RAW` ("blkptr
//! adoption" = a verbatim block write with the original `zio_prop_t`).
//! That is exactly what the engine's [`Objset::write`] does for an
//! unencrypted, uncompressed block: the payload bytes are stored verbatim.
//! So the raw slice implemented here is:
//!
//! * `DRR_OBJECT_RANGE` — validated (C `EINVAL` parity) and used to gate
//!   every raw `DRR_OBJECT`;
//! * raw `DRR_OBJECT` — C's raw bounds checks; the dnode-structure fields
//!   (`drr_indblkshift` / `drr_nlevels` / `drr_nblkptr` / `drr_maxblkid`)
//!   are validated but not stored (the engine's bptree does not expose them);
//! * raw `DRR_WRITE` / `DRR_SPILL` — the payload is written verbatim (the
//!   uncompressed, unencrypted case — an unencrypted source pool produces
//!   exactly this);
//! * `DRR_REDACT` — processed as a free (C parity).
//!
//! ## Decisions (C-parity choices recorded per plan §2.6)
//!
//! * **Protected (encrypted) raw records are rejected** with
//!   [`Error::NotSupported`]: a raw `DRR_OBJECT_RANGE` / `DRR_WRITE` /
//!   `DRR_SPILL` carrying a non-zero `drr_salt` / `drr_iv` / `drr_mac` is
//!   an encrypted source block, and this engine has no crypto.
//! * **`DRR_RAW_BYTESWAP` records are rejected** with
//!   [`Error::NotSupported`]: byteorder conversion is not implemented (an
//!   little-endian source pool never sets the flag).
//! * **Raw compressed records are rejected** with [`Error::NotSupported`]:
//!   `drr_compressiontype != 0` in a raw `DRR_WRITE` / `DRR_SPILL` would
//!   require storing the compressed bytes with the original compression
//!   state, which the engine's write path (deterministic checksum, compress
//!   off) cannot represent.
//! * **`recv_free` / `recv_redact` are lenient for an unallocated object**
//!   (a no-op) where C's `dmu_object_info != 0 → EINVAL` rejects: valid
//!   streams always allocate before freeing, so the leniency only widens
//!   acceptance of malformed streams.
//!
//! ## Version gate (C `dmu_recv_begin_check`)
//!
//! The [`StreamReader`] codec has already verified the BEGIN magic, the
//! substream type, and the cumulative checksum before the first record is
//! handed here. This driver then classifies the stream as raw or non-raw
//! (`DMU_BACKUP_FEATURE_RAW` in `drr_versioninfo`) and rejects any stream
//! whose feature flags this receiver does not understand
//! (`dmu_stream_supported`) — the C `ENOTSUP` parity.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the per-record payload (owned by the codec) and
//! the `Objset` write path. The in-memory test backend (`MemFdIo`) is std-only,
//! so the tests are gated on `not(feature = "no_std")`.

use alloc::string::String;
use alloc::vec::Vec;

use oxidefs_core::cabi::{
    dmu_get_featureflags, dmu_stream_supported, DrrFree, DrrFreeobjects, DrrObject, DrrObjectRange,
    DrrRedact, DrrSpill, DrrWrite, DrrWriteEmbedded, DMU_BACKUP_FEATURE_RAW,
    DMU_BACKUP_FEATURE_RESUMING, DMU_SUBSTREAM, DRR_END, DRR_FREE, DRR_FREEOBJECTS, DRR_OBJECT,
    DRR_OBJECT_RANGE, DRR_RAW_BYTESWAP, DRR_REDACT, DRR_SPILL, DRR_SPILL_UNMODIFIED, DRR_WRITE,
    DRR_WRITE_EMBEDDED,
};
use oxidefs_core::cabi::{dmu_get_stream_hdrtype, DmuReplayRecord};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;

use crate::arc::ArcCache;
use crate::dmu::dnode::SPA_MAXBLOCKSIZE;
use crate::dmu::objset::Objset;
use crate::dmu::phys::{DN_MAX_NBLKPTR, DN_OLD_MAX_BONUSLEN};
use crate::dmu::sendrecv::stream::{StreamError, StreamReader};
use crate::dmu::space::{MAX_NLEVELS, MIN_BLKSIZE};
use crate::io::blkptr::BPE_PAYLOAD_SIZE;
use crate::io::zio::ZioExecutor;
use crate::resume::ResumeToken;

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

/// `DNODES_PER_BLOCK` — the dnodes per dnode block (C `include/sys/dnode.h`;
/// 32 in both the 2.4.4 and the current reference layout — the value the
/// raw `DRR_OBJECT_RANGE` records must carry).
const DNODES_PER_BLOCK: u64 = 32;

/// `SPA_MAXBLOCKSHIFT` — the engine's maximum data-block size shift (the
/// engine's [`SPA_MAXBLOCKSIZE`] is 1 MiB; the C `drr_indblkshift` bound).
const SPA_MAXBLOCKSHIFT: u8 = 20;

/// `DN_SLOTS_TO_BONUSLEN(slots)` (C `include/sys/dnode.h`) — the largest
/// bonus length a dnode of `slots` slots can carry: the engine's minimum
/// dnode (`DN_OLD_MAX_BONUSLEN`, one min slot) plus one min slot (512 B)
/// per extra slot.
fn dn_slots_to_bonuslen(slots: u8) -> u64 {
    (DN_OLD_MAX_BONUSLEN as u64).saturating_add((slots.saturating_sub(1) as u64) * MIN_BLKSIZE)
}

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

/// Decode a NUL-terminated C `char` array (C `MAXNAMELEN`, e.g. the
/// `drr_toname` dataset name) into a Rust [`String`] (truncating at the first
/// NUL; tolerating a missing terminator). Lossy conversion (a dataset name is
/// always valid UTF-8 in practice).
fn cstr_to_string(bytes: &[i8]) -> String {
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let u8s: Vec<u8> = bytes[..len].iter().map(|&b| b as u8).collect();
    String::from_utf8_lossy(&u8s).into_owned()
}

/// The receive state for one record pass (C `struct receive_writer_arg`, the
/// subset the full path needs).
struct RecvCookie<'a, E: ZioExecutor> {
    os: &'a mut Objset,
    arc: &'a ArcCache,
    txg: Txg,
    executor: &'a E,
    /// `DRR_FLAG_SPILL_BLOCK` was set in the BEGIN record (C `rwa->spill`).
    spill: bool,
    /// The stream is raw (`DMU_BACKUP_FEATURE_RAW`; C `rwa->raw`).
    raw: bool,
    /// The most recent `DRR_OBJECT_RANGE` bounds (C `rwa->or_firstobj` /
    /// `rwa->or_numslots`); zero until the first range record.
    or_firstobj: u64,
    or_numslots: u64,
    /// The highest object id seen so far (C `rwa->max_object`).
    max_object: u64,
    /// The resumable-receive state being built (C `rwa->resumable` is true and
    /// `dmu_recv_begin_sync` wrote the initial state); `None` when the stream
    /// is not resumable — `Some(_)` is the receive's "resumable" gate.
    resume_state: Option<ResumeToken>,
    /// Cumulative stream payload bytes read (C `drc_bytes_read` →
    /// `rwa->bytes_read`) — the resume state's `bytes` hint.
    bytes_read: u64,
}

impl<'a, E: ZioExecutor> RecvCookie<'a, E> {
    /// `DRR_OBJECT` → `receive_object` (C `dmu_recv_progress`): validate the
    /// record, allocate the object with its type / block size / bonus (a
    /// fresh object), or reconcile an existing one (a full, incremental,
    /// or resume stream re-declaring it — C `receive_object` never rejects
    /// an existing object; `receive_handle_existing_object` frees the stale
    /// contents and re-claims the record's attributes when they differ, C
    /// `dmu_object_reclaim_dnsize`, see [`Self::reconcile_object`]), and
    /// store the checksum / compression it names.
    fn recv_object(&mut self, o: &DrrObject, bonus: &[u8]) -> OxideResult<()> {
        crate::recv_dbg!(
            "recv_object obj={} type={} bonustype={} bonuslen={} blksz={} cksum={} compress={} flags={} rawbonuslen={} raw_nblkptr={} raw_indblkshift={} raw_nlevels={} bonus_actual_len={} raw={}",
            o.drr_object, o.drr_type, o.drr_bonustype, o.drr_bonuslen, o.drr_blksz,
            o.drr_checksumtype, o.drr_compress, o.drr_flags, o.drr_raw_bonuslen,
            o.drr_nblkptr, o.drr_indblkshift, o.drr_nlevels, bonus.len(), self.raw
        );
        // Structural validation (C `receive_object`, the shared branch).
        // C bounds the block size with `P2PHASE(drro->drr_blksz,
        // SPA_MINBLOCKSIZE)` — a 512-byte *alignment* requirement, not a
        // power-of-two one — plus the min/max bounds. A power-of-two check
        // here was a C-parity divergence: the klarasystems C-shape fixture's
        // `SA_ATTR_REG` object (obj 35, `dsl/zpl_fixture`) legitimately
        // carries 1536-byte data blocks, which C receives fine.
        let dblksz = u64::from(o.drr_blksz);
        if dblksz < MIN_BLKSIZE
            || dblksz > SPA_MAXBLOCKSIZE
            || dblksz % MIN_BLKSIZE != 0
            || o.drr_checksumtype >= COMPRESS_FIELD_BOUND
            || o.drr_compress >= COMPRESS_FIELD_BOUND
        {
            crate::recv_dbg!(
                "recv_object REJECT[blksz/cksum/compress] blksz={} cksum={} compress={}",
                dblksz,
                o.drr_checksumtype,
                o.drr_compress
            );
            return Err(Error::InvalidArgument);
        }
        // A bonus payload requires a bonus type (`create_object` enforces the
        // pairing on the write path).
        if o.drr_bonuslen != 0 && o.drr_bonustype == 0 {
            crate::recv_dbg!(
                "recv_object REJECT[bonus-pairing] bonuslen={} bonustype=0",
                o.drr_bonuslen
            );
            return Err(Error::InvalidArgument);
        }
        // Bonus payload size (C `DRR_OBJECT_PAYLOAD_SIZE`):
        // `raw_bonuslen` when raw, else `P2ROUNDUP(bonuslen, 8)`.
        let expected_payload = if o.drr_raw_bonuslen != 0 {
            o.drr_raw_bonuslen as usize
        } else {
            ((o.drr_bonuslen as usize) + 7) & !7
        };
        if bonus.len() != expected_payload {
            crate::recv_dbg!(
                "recv_object REJECT[payload-size] bonus_actual={} expected={}",
                bonus.len(),
                expected_payload
            );
            return Err(Error::InvalidArgument);
        }

        if self.raw {
            // Raw branch (C `receive_object` raw checks): the object must
            // fall inside the most recent `DRR_OBJECT_RANGE`.
            if self.or_numslots == 0
                || o.drr_object < self.or_firstobj
                || o.drr_object >= self.or_firstobj + self.or_numslots
            {
                return Err(Error::InvalidArgument);
            }
            // The raw dnode-structure fields (validated; the engine's bptree
            // does not store them — see the module docs).
            if o.drr_raw_bonuslen < o.drr_bonuslen
                || o.drr_indblkshift > SPA_MAXBLOCKSHIFT
                || o.drr_nlevels > MAX_NLEVELS
                || o.drr_nblkptr > DN_MAX_NBLKPTR as u8
                || dn_slots_to_bonuslen(if o.drr_dn_slots != 0 {
                    o.drr_dn_slots
                } else {
                    1
                }) < u64::from(o.drr_raw_bonuslen)
            {
                return Err(Error::InvalidArgument);
            }
            // Raw record flags: C ignores all but the byteswap bit on raw
            // `DRR_OBJECT` records — and that bit is rejected here (no
            // byteorder conversion; module docs).
            if o.drr_flags & DRR_RAW_BYTESWAP != 0 {
                return Err(Error::NotSupported);
            }
        } else {
            // Non-raw streams carry no raw dnode fields (C: `drr_raw_bonuslen`
            // / `drr_nblkptr` / `drr_indblkshift` / `drr_nlevels` must be
            // zero), and only the spill flag may be set in `drr_flags`.
            if (o.drr_flags & !DRR_OBJECT_SPILL_MASK) != 0 {
                crate::recv_dbg!("recv_object REJECT[non-raw-flags] flags={:?}", o.drr_flags);
                return Err(Error::InvalidArgument);
            }
            if o.drr_raw_bonuslen != 0
                || o.drr_nblkptr != 0
                || o.drr_indblkshift != 0
                || o.drr_nlevels != 0
            {
                crate::recv_dbg!("recv_object REJECT[non-raw-rawfields] rawbonuslen={} nblkptr={} indblkshift={} nlevels={}", o.drr_raw_bonuslen, o.drr_nblkptr, o.drr_indblkshift, o.drr_nlevels);
                return Err(Error::InvalidArgument);
            }
            // A spill flag requires the stream to have opted in (C:
            // `rwa->spill && DRR_OBJECT_HAS_SPILL`).
            if o.drr_flags & DRR_OBJECT_SPILL_MASK != 0 && !self.spill {
                crate::recv_dbg!(
                    "recv_object REJECT[spill-not-opted] flags={:?}",
                    o.drr_flags
                );
                return Err(Error::InvalidArgument);
            }
        }

        if o.drr_object > self.max_object {
            self.max_object = o.drr_object;
        }

        if self.os.contains_object(o.drr_object) {
            crate::recv_dbg!("recv_object obj={} EXISTING -> reconcile", o.drr_object);
            self.reconcile_object(o, bonus, dblksz)?;
        } else {
            crate::recv_dbg!("recv_object obj={} FRESH -> create_object", o.drr_object);
            // A fresh object: allocate it with the received attributes
            // (C `dmu_object_claim_dnsize`).
            self.os.create_object(
                o.drr_object,
                dblksz,
                o.drr_type as u8,
                o.drr_bonustype as u8,
                bonus,
                self.txg,
                self.executor,
            )
            .map_err(|e| {
                crate::recv_dbg!(
                    "recv_object REJECT[create_object] obj={} type={} bonustype={} bonuslen={} blksz={} err={:?}",
                    o.drr_object, o.drr_type, o.drr_bonustype, o.drr_bonuslen, dblksz, e
                );
                e
            })?;
            // The object's checksum / compression algorithms (C
            // `dmu_object_set_checksum` / `_compress`).
            if let Some(dn) = self.os.dnode(o.drr_object) {
                dn.set_checksum(o.drr_checksumtype);
                dn.set_compress(o.drr_compress);
            }
        }
        // C `save_resume_state(rwa, drro->drr_object, 0, tx)` — the object
        // handler records the resume point at the object boundary (offset 0).
        if let Some(state) = &mut self.resume_state {
            state.save_resume_state(o.drr_object, 0, self.bytes_read);
        }
        Ok(())
    }

    /// Reconcile a `DRR_OBJECT` record against an already-allocated object
    /// (C `receive_object`'s incremental branch, `dmu_object_reclaim_dnsize`)
    /// — the object survives from the ancestor snapshot. When its type /
    /// block size / bonus type / bonus length all match the record, the
    /// record merely re-declares it — a no-op (the payload records follow).
    /// Otherwise the object's data is freed and the dnode's attributes are
    /// re-claimed with the received ones (C `dnode_reallocate`), and the
    /// record's checksum / compression algorithms are stored. A record
    /// without the spill flag on a spill stream also removes any stale spill
    /// block (C `dmu_object_rm_spill` — the ancestor carried one this delta
    /// does not).
    fn reconcile_object(&mut self, o: &DrrObject, bonus: &[u8], dblksz: u64) -> OxideResult<()> {
        let dn = self.os.dnode(o.drr_object).ok_or(Error::NotFound)?;
        let phys = dn.phys();
        let props_match = phys.dn_type == o.drr_type as u8
            && phys.dblksz() == dblksz
            && phys.dn_bonustype == o.drr_bonustype as u8
            && u64::from(phys.dn_bonuslen) == u64::from(o.drr_bonuslen);
        crate::recv_dbg!(
            "reconcile_object obj={} props_match={} (dn type={} dblksz={} bonustype={} bonuslen={}) vs ({} {} {} {})",
            o.drr_object, props_match, phys.dn_type, phys.dblksz(), phys.dn_bonustype, phys.dn_bonuslen,
            o.drr_type, dblksz, o.drr_bonustype, o.drr_bonuslen
        );
        if !props_match {
            // C `dmu_recv.c:2075-2076`: the reclaim keeps the spill only
            // when the stream is a spill stream **and** the record declares
            // it; otherwise the object's existing spill is killed (space
            // released, flag cleared) by the reclaim itself.
            let keep_spill = self.spill && o.drr_flags & DRR_OBJECT_SPILL_MASK != 0;
            // Free the object's data and re-allocate the dnode's attributes
            // with the received ones (C `dmu_object_reclaim_dnsize`).
            self.os.reclaim_object(
                o.drr_object,
                o.drr_type as u8,
                dblksz,
                o.drr_bonustype as u8,
                bonus,
                keep_spill,
                self.arc,
                self.txg,
                self.executor,
            )?;
            // The record's checksum / compression algorithms (C
            // `dmu_object_set_checksum` / `_compress`).
            dn.set_checksum(o.drr_checksumtype);
            dn.set_compress(o.drr_compress);
        }
        // A spill-flag-free record on a spill stream removes the stale spill
        // block (C `dmu_object_rm_spill`).
        if self.spill && o.drr_flags & DRR_OBJECT_SPILL_MASK == 0 {
            self.os
                .rm_spill(o.drr_object, self.arc, self.txg, self.executor)?;
        }
        Ok(())
    }

    /// `DRR_WRITE` → `receive_process_write_record` (C `dmu_write`): write the
    /// block at `drr_offset` into the level-0 slot. The payload is the block
    /// bytes; a non-raw stream always carries the (decompressed) logical
    /// size, while a raw stream carries the verbatim on-disk bytes (the
    /// uncompressed, unencrypted case — see the module docs).
    fn recv_write(&mut self, w: &DrrWrite, payload: &[u8]) -> OxideResult<()> {
        crate::recv_dbg!(
            "recv_write obj={} offset={} lsize={} comp_type={} comp_size={} cksum={} flags={} payload_len={} raw={}",
            w.drr_object, w.drr_offset, w.drr_logical_size, w.drr_compressiontype, w.drr_compressed_size,
            w.drr_checksumtype, w.drr_flags, payload.len(), self.raw
        );
        if w.drr_offset + w.drr_logical_size < w.drr_offset {
            crate::recv_dbg!(
                "recv_write REJECT[offset-overflow] offset={} lsize={}",
                w.drr_offset,
                w.drr_logical_size
            );
            return Err(Error::InvalidArgument);
        }
        if self.raw {
            // Raw slice (module docs): verbatim block, so the record must be
            // uncompressed, unencrypted, and exactly one logical block.
            if w.drr_flags & DRR_RAW_BYTESWAP != 0
                || w.drr_salt != [0u8; 8]
                || w.drr_iv != [0u8; 12]
                || w.drr_mac != [0u8; 16]
            {
                return Err(Error::NotSupported);
            }
            if w.drr_compressiontype != 0 {
                return Err(Error::NotSupported);
            }
            if w.drr_compressed_size != w.drr_logical_size
                || payload.len() as u64 != w.drr_logical_size
            {
                return Err(Error::InvalidArgument);
            }
        }
        let dblksz = self
            .os
            .object_blocksize(w.drr_object)
            .ok_or(Error::NotFound)
            .map_err(|e| {
                crate::recv_dbg!(
                    "recv_write REJECT[no-object] obj={} (object_blocksize -> {:?})",
                    w.drr_object,
                    e
                );
                e
            })?;
        if w.drr_offset % dblksz != 0 || w.drr_logical_size == 0 || payload.is_empty() {
            crate::recv_dbg!(
                "recv_write REJECT[align/size] obj={} offset={} lsize={} dblksz={} payload_len={}",
                w.drr_object,
                w.drr_offset,
                w.drr_logical_size,
                dblksz,
                payload.len()
            );
            return Err(Error::InvalidArgument);
        }
        if w.drr_object > self.max_object {
            self.max_object = w.drr_object;
        }
        let blkid = w.drr_offset / dblksz;
        let result = self.os.write(
            w.drr_object,
            blkid,
            payload.to_vec(),
            self.txg,
            self.arc,
            self.executor,
        );
        if let Err(e) = &result {
            crate::recv_dbg!("recv_write REJECT[os.write] obj={} offset={} blkid={} lsize={} dblksz={} payload_len={} err={:?}", w.drr_object, w.drr_offset, blkid, w.drr_logical_size, dblksz, payload.len(), e);
        }
        // C `save_resume_state(rwa, drrw->drr_object, drrw->drr_offset, tx)`.
        if result.is_ok() {
            if let Some(state) = &mut self.resume_state {
                state.save_resume_state(w.drr_object, w.drr_offset, self.bytes_read);
            }
        }
        result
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
        crate::recv_dbg!(
            "recv_freeobjects firstobj={} numobjs={} -> range [{}..{})",
            fo.drr_firstobj,
            fo.drr_numobjs,
            first,
            last
        );
        for obj in first..last.min(DMU_MAX_OBJECT) {
            if self.os.contains_object(obj) {
                crate::recv_dbg!("recv_freeobjects FREE obj={}", obj);
                self.os
                    .free_object(obj, self.txg, self.arc, self.executor)?;
            }
        }
        Ok(())
    }

    /// `DRR_SPILL` → `receive_spill` (C `dmu_recv_spill`): install the
    /// object's spill block from the record payload. The object must be
    /// allocated (C `dmu_object_info` succeeds). The raw slice is the
    /// uncompressed, unencrypted case (module docs).
    fn recv_spill(&mut self, s: &DrrSpill, payload: &[u8]) -> OxideResult<()> {
        if s.drr_length < 512 || s.drr_length > (1 << 20) {
            return Err(Error::InvalidArgument);
        }
        // A backward-compat "unmodified" spill block is ignored (C
        // `DRR_SPILL_IS_UNMODIFIED`).
        if self.spill && s.drr_flags & DRR_SPILL_UNMODIFIED != 0 {
            return Ok(());
        }
        if self.raw {
            // Raw checks (C `receive_spill` raw branch): the record must name
            // its payload size and be uncompressed / unencrypted (module docs).
            if s.drr_compressiontype != 0 {
                return Err(Error::NotSupported);
            }
            if s.drr_flags & DRR_RAW_BYTESWAP != 0
                || s.drr_salt != [0u8; 8]
                || s.drr_iv != [0u8; 12]
                || s.drr_mac != [0u8; 16]
            {
                return Err(Error::NotSupported);
            }
            if s.drr_compressed_size != s.drr_length || payload.len() as u64 != s.drr_length {
                return Err(Error::InvalidArgument);
            }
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
    /// `dmu_write_embedded`): install the embedded block from the record's
    /// fields + payload. C rejects the record outright in raw mode.
    fn recv_write_embedded(&mut self, e: &DrrWriteEmbedded, payload: &[u8]) -> OxideResult<()> {
        if self.raw {
            return Err(Error::InvalidArgument);
        }
        if e.drr_offset + e.drr_length < e.drr_offset || e.drr_psize as usize > BPE_PAYLOAD_SIZE {
            return Err(Error::InvalidArgument);
        }
        if !self.os.contains_object(e.drr_object) {
            return Err(Error::InvalidArgument);
        }
        if e.drr_object > self.max_object {
            self.max_object = e.drr_object;
        }
        let result = self.os.write_embedded(
            e.drr_object,
            e.drr_offset,
            e.drr_etype,
            e.drr_compression,
            e.drr_lsize as u64,
            e.drr_psize as u64,
            payload,
            self.arc,
            self.txg,
            self.executor,
        );
        // C `save_resume_state(rwa, drrwe->drr_object, drrwe->drr_offset, tx)`.
        if result.is_ok() {
            if let Some(state) = &mut self.resume_state {
                state.save_resume_state(e.drr_object, e.drr_offset, self.bytes_read);
            }
        }
        result
    }

    /// `DRR_OBJECT_RANGE` → `receive_object_range` (C): a raw-only record
    /// declaring the dnode-block range the following `DRR_OBJECT` records must
    /// fall in. C's arithmetic checks (the dnode block layout is fixed):
    /// exactly `DNODES_PER_BLOCK` slots, aligned to it. The record also
    /// carries the dnode block's encryption parameters — non-zero values mean
    /// an encrypted source (module docs: rejected).
    fn recv_object_range(&mut self, r: &DrrObjectRange) -> OxideResult<()> {
        if !self.raw || r.drr_numslots != DNODES_PER_BLOCK || r.drr_firstobj % DNODES_PER_BLOCK != 0
        {
            return Err(Error::InvalidArgument);
        }
        if r.drr_salt != [0u8; 8] || r.drr_iv != [0u8; 12] || r.drr_mac != [0u8; 16] {
            return Err(Error::NotSupported);
        }
        if r.drr_flags & DRR_RAW_BYTESWAP != 0 {
            return Err(Error::NotSupported);
        }
        if r.drr_firstobj > self.max_object {
            self.max_object = r.drr_firstobj;
        }
        self.or_firstobj = r.drr_firstobj;
        self.or_numslots = r.drr_numslots;
        Ok(())
    }

    /// `DRR_REDACT` → `receive_redact` (C): until large-range redaction
    /// exists, C processes these records as frees — `receive_redact` is an
    /// exact alias of `receive_free`, and so is this.
    fn recv_redact(&mut self, r: &DrrRedact) -> OxideResult<()> {
        self.recv_free(&DrrFree {
            drr_object: r.drr_object,
            drr_offset: r.drr_offset,
            drr_length: r.drr_length,
            drr_toguid: r.drr_toguid,
        })
    }
}

/// The validated `DRR_BEGIN` of a receive stream (C `dmu_recv_begin_check`
///'s classification) — the post-BEGIN state the caller needs to decide how
/// to receive, returned by [`recv_begin`] and consumed by [`recv_into`].
///
/// The split exists because the stream is **read-once**: the engine must
/// inspect the BEGIN — in particular [`RecvBegin::fromguid`] (`0` for a
/// full stream, the ancestor snapshot's guid for an incremental one) — and
/// run its C-parity target checks (does the target exist? does its newest
/// snapshot match the ancestor?) **before** the body is replayed.
#[derive(Debug, Clone)]
pub struct RecvBegin {
    /// The stream is raw (`DMU_BACKUP_FEATURE_RAW`; C `rwa->raw`).
    pub raw: bool,
    /// `DRR_FLAG_SPILL_BLOCK` was set in the BEGIN record (C `rwa->spill`).
    pub spill: bool,
    /// The stream's incremental source guid (`BEGIN.drr_fromguid`): `0` for
    /// a full send, the ancestor snapshot's guid for an incremental one (C
    /// `drc_fromguid`) — the engine classifies the stream on it before the
    /// body is replayed (a full stream into a fresh target, a delta onto an
    /// existing head). An existing object's re-declaration is reconciled for
    /// every stream kind (C `receive_object` never rejects it — see
    /// [`RecvCookie::recv_object`]).
    pub fromguid: u64,
    /// `DRR_BEGIN.drr_toguid` — the stream's target (source-dataset) GUID. A
    /// resume receive verifies the saved state's `to_guid` against this (C
    /// `dmu_recv_resume_begin_check`: `DS_FIELD_RESUME_TOGUID == drr_toguid`).
    pub toguid: u64,
    /// The stream is a resume send (`DMU_BACKUP_FEATURE_RESUMING`; C
    /// `dmu_recv_begin`'s `resuming` classification). C sets this flag on a
    /// send iff `resumeobj != 0 || resumeoff != 0` (`zfs send -t`); a fresh
    /// / incremental send does **not** carry it. When set, the receive uses
    /// the dataset's **saved** resume state (C `dmu_recv_resume_begin_sync`) —
    /// it is not re-seeded here.
    pub resuming: bool,
    /// The resume object the stream resumes from (`BEGIN` nvlist
    /// `resume_object`; C `BEGINNV_RESUME_OBJECT`), `None` when the stream
    /// is not a resume or the field is absent. Verified against the saved
    /// state by [`ResumeToken::resume_check`] before the body is replayed.
    pub resume_object: Option<u64>,
    /// The resume offset within `resume_object` (`BEGIN` nvlist
    /// `resume_offset`; C `BEGINNV_RESUME_OFFSET`), `None` when the stream
    /// is not a resume or the field is absent.
    pub resume_offset: Option<u64>,
    /// The resumable-receive state being tracked: the **seed** initial state
    /// (a fresh resumable receive — C `dmu_recv_begin_sync`) or the dataset's
    /// **saved** state (a resume receive, supplied by the engine). `None` when
    /// the stream is not resumable — advanced by `save_resume_state` as
    /// records are applied in [`recv_into`].
    pub resume_state: Option<ResumeToken>,
    /// Cumulative stream payload bytes read (the BEGIN record's payload;
    /// C `drc_bytes_read`). For a resume receive the engine seeds this with
    /// the saved state's `bytes` (C `drc_bytes_read += saved bytes`).
    pub bytes_read: u64,
}

/// Read and validate the stream's `DRR_BEGIN` record (C
/// `dmu_recv_begin_check`) and classify the stream, **without** touching
/// the target dataset: the caller (the engine) inspects the result — in
/// particular [`RecvBegin::fromguid`] — and runs its C-parity target
/// checks before [`recv_into`] replays the body (the stream is read-once,
/// so the BEGIN must be consumed before any check that may reject the
/// stream).
///
/// # Arguments
///
/// * `stream` — the codec to read the BEGIN from (positioned at the
///   stream's start).
/// * `resumable` — the receive intends to track a resumable-receive state
///   (`zfs receive -s`; C `drc_resumable`). The state is only seeded when
///   the stream also carries `DMU_BACKUP_FEATURE_RESUMING` (a resumable
///   send).
///
/// # Errors
///
/// [`Error::InvalidArgument`] for a non-substream / malformed BEGIN,
/// [`Error::NotSupported`] for a stream with unknown feature flags,
/// [`Error::Corrupt`] for a truncated / checksum-mismatched stream, and
/// the mapped I/O error on a backend failure.
pub fn recv_begin<Io: FdIo>(
    stream: &mut StreamReader<Io>,
    resumable: bool,
) -> OxideResult<RecvBegin> {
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
    // Raw streams (the `DMU_BACKUP_FEATURE_RAW` bit) are supported (K6-6);
    // they are classified, not rejected.
    let raw = featureflags & DMU_BACKUP_FEATURE_RAW != 0;
    if !dmu_stream_supported(featureflags) {
        // The sender used a feature this receiver does not understand (C
        // `dmu_recv_begin_check` → `ENOTSUP`).
        return Err(Error::NotSupported);
    }

    // A resume stream (C `DMU_BACKUP_FEATURE_RESUMING`) carries the
    // `resume_object` / `resume_offset` pair in its BEGIN nvlist payload (C
    // `setup_resume_points` + `dmu_recv_begin`'s `nvlist_unpack`); a fresh /
    // incremental send has an empty payload. C dispatches on the flag alone:
    //   * RESUMING set   → `dmu_recv_resume_begin_sync` — uses the dataset's
    //     **saved** state (the engine supplies it; not re-seeded here).
    //   * RESUMING unset → `dmu_recv_begin_sync` — seeds the state gated on
    //     `drc_resumable` (the `-s` flag) **alone**.
    // The old oxide gate (`resumable && RESUMING`) was wrong in both
    // directions: it failed to seed a fresh `-s` receive and re-seeded a
    // resume receive (clobbering the saved state).
    let resuming = featureflags & DMU_BACKUP_FEATURE_RESUMING != 0;
    let (resume_object, resume_offset) = if resuming {
        // The nvlist is hard-required by C `resume_check`: a missing key is
        // EINVAL. An absent / empty payload therefore leaves both `None` and
        // the engine's `resume_check` rejects the stream.
        if first.payload.is_empty() {
            (None, None)
        } else {
            let nvl = oxidefs_nvpair::Nvlist::unpack(&first.payload)
                .map_err(|_| Error::InvalidArgument)?;
            (nvl.get_u64("resume_object"), nvl.get_u64("resume_offset"))
        }
    } else {
        (None, None)
    };
    let resume_state = if resuming {
        // The engine fills this from the dataset's saved state (C
        // `dmu_recv_resume_begin_sync` reads `DS_FIELD_RESUME_*`).
        None
    } else if resumable {
        Some(ResumeToken::receive_begin_state(
            featureflags,
            begin.drr_toguid,
            &cstr_to_string(&begin.drr_toname),
            begin.drr_fromguid,
        ))
    } else {
        None
    };

    Ok(RecvBegin {
        raw,
        spill: (begin.drr_flags & 0x08) != 0, // DRR_FLAG_SPILL_BLOCK (1 << 3)
        fromguid: begin.drr_fromguid,
        toguid: begin.drr_toguid,
        resuming,
        resume_object,
        resume_offset,
        resume_state,
        bytes_read: first.payload.len() as u64,
    })
}

/// `zfs receive` body driver: replay the stream's records — the body after
/// the `DRR_BEGIN` [`recv_begin`] already consumed — into `os` (the C
/// `objset_t *` target), building each object through the `Objset` write
/// path. Both the non-raw and the raw (`-R`) record sets are accepted (see
/// the module docs for the raw slice and the rejected sub-cases); a
/// `DRR_OBJECT` re-declaring an existing object is reconciled for every
/// stream kind (C `receive_object` never rejects an existing object).
///
/// # Arguments
///
/// * `os` — the target dataset to receive into (the C `objset_t *`).
/// * `arc` — the ARC the block writes pass through.
/// * `txg` — the transaction group the receive commits in.
/// * `executor` — the ZIO executor backing the ARC writes.
/// * `stream` — the codec to read the records from (positioned just past
///   the `DRR_BEGIN` [`recv_begin`] consumed).
/// * `begin` — the validated BEGIN (its flags and resume state seed the
///   receive).
///
/// # Returns
///
/// A `(result, resume_state)` pair. `result` is `Ok(())` when the body
/// replayed to a clean `DRR_END`, or the mapped error (a truncated /
/// checksum-mismatched stream, a rejected record, …). `resume_state` is the
/// resumable-receive state the receive reached — the C `dmu_recv_begin_sync`
/// initial state (or the engine-supplied saved state) advanced by
/// `save_resume_state` — and is returned **even when `result` is an error**
/// (a truncated resumable receive keeps its partial state for `zfs send -t`;
/// C persists it to the dataset on truncation). `None` when the stream is
/// not resumable.
///
/// # Errors
///
/// Returns [`Error::NotSupported`] for a protected / byteswapped / compressed
/// raw record, [`Error::InvalidArgument`] for a malformed record,
/// [`Error::Corrupt`] for a truncated / checksum-mismatched stream, and the
/// mapped I/O error on a backend failure.
pub fn recv_into<Io: FdIo, E: ZioExecutor>(
    os: &mut Objset,
    arc: &ArcCache,
    txg: Txg,
    executor: &E,
    stream: &mut StreamReader<Io>,
    begin: RecvBegin,
) -> (OxideResult<()>, Option<ResumeToken>) {
    let mut cookie = RecvCookie {
        os,
        arc,
        txg,
        executor,
        spill: begin.spill,
        raw: begin.raw,
        or_firstobj: 0,
        or_numslots: 0,
        max_object: 0,
        resume_state: begin.resume_state,
        bytes_read: begin.bytes_read,
    };
    let result = recv_body(&mut cookie, stream);
    (result, cookie.resume_state)
}

/// The body loop: dispatch each record until the clean EOF after `DRR_END`
/// (`next_record` returns `Ok(None)` only in that case).
fn recv_body<Io: FdIo, E: ZioExecutor>(
    cookie: &mut RecvCookie<E>,
    stream: &mut StreamReader<Io>,
) -> OxideResult<()> {
    while let Some(rec) = stream.next_record().map_err(stream_err_to_error)? {
        dispatch(cookie, rec.header, rec.payload)?;
    }
    Ok(())
}

/// `zfs receive` driver: read and validate the stream's BEGIN (C
/// `dmu_recv_begin_check`), then replay its body into `os`. The full /
/// incremental convenience form of [`recv_begin`] + [`recv_into`] — callers
/// that need the C-parity target checks between the BEGIN and the body (the
/// engine, whose incremental checks reject before any record is applied)
/// drive those two steps themselves.
///
/// # Arguments
///
/// * `os` — the target dataset to receive into (the C `objset_t *`).
/// * `arc` — the ARC the block writes pass through.
/// * `txg` — the transaction group the receive commits in.
/// * `executor` — the ZIO executor backing the ARC writes.
/// * `stream` — the codec to read the records from.
/// * `resumable` — the receive intends to track a resumable-receive state
///   (`zfs receive -s`; C `drc_resumable`). The state is only built when the
///   stream also carries `DMU_BACKUP_FEATURE_RESUMING` (a resumable send).
///
/// # Returns
///
/// The resumable-receive state the receive reached (C `dmu_recv_begin_sync`
/// initial state advanced by `save_resume_state`), for the caller (the
/// dataset) to store — `None` when the stream is not resumable.
///
/// # Errors
///
/// As [`recv_begin`] for the BEGIN, and as [`recv_into`] for the body.
pub fn recv_full<Io: FdIo, E: ZioExecutor>(
    os: &mut Objset,
    arc: &ArcCache,
    txg: Txg,
    executor: &E,
    stream: &mut StreamReader<Io>,
    resumable: bool,
) -> OxideResult<Option<ResumeToken>> {
    let begin = recv_begin(stream, resumable)?;
    let (result, state) = recv_into(os, arc, txg, executor, stream, begin);
    result.map(|_| state)
}

/// Dispatch one body record (C `receive_process_record`'s `switch`).
fn dispatch<'a, E: ZioExecutor>(
    cookie: &mut RecvCookie<'a, E>,
    header: DmuReplayRecord,
    payload: Vec<u8>,
) -> OxideResult<()> {
    // C `receive_read_payload` folds each record's payload bytes into
    // `drc_bytes_read` as the record is read (before it is applied); the
    // resume state's `bytes` hint is that cumulative count.
    cookie.bytes_read += payload.len() as u64;
    crate::recv_dbg!(
        "dispatch type={} payloadlen={}",
        header.drr_type,
        payload.len()
    );
    match header.drr_type {
        DRR_OBJECT => cookie.recv_object(&header.as_drr_object(), &payload),
        DRR_OBJECT_RANGE => cookie.recv_object_range(&header.as_drr_object_range()),
        DRR_FREEOBJECTS => cookie.recv_freeobjects(&header.as_drr_freeobjects()),
        DRR_WRITE => cookie.recv_write(&header.as_drr_write(), &payload),
        DRR_FREE => cookie.recv_free(&header.as_drr_free()),
        DRR_SPILL => cookie.recv_spill(&header.as_drr_spill(), &payload),
        DRR_WRITE_EMBEDDED => cookie.recv_write_embedded(&header.as_drr_write_embedded(), &payload),
        DRR_REDACT => cookie.recv_redact(&header.as_drr_redact()),
        // `DRR_BEGIN` was already consumed; `DRR_END` closes the stream (the
        // codec verified its checksum and advanced to the ended phase).
        DRR_END => Ok(()),
        // `DRR_WRITE_BYREF` was removed upstream (not dispatched in the C
        // `receive_process_record` either) — a stream carrying it is invalid.
        _ => Err(Error::InvalidArgument),
    }
}

/// `DRR_OBJECT` flags the non-raw path may carry (only the spill bit).
const DRR_OBJECT_SPILL_MASK: u8 = 1 << 2;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_core::cabi::{
        dmu_set_featureflags, dmu_set_stream_hdrtype, DdtKey, DrrBegin, DrrEnd, DMU_SUBSTREAM,
    };
    use oxidefs_kernel::fdio::MemFdIo;

    use crate::dmu::dnode::ot;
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

    /// Receive `bytes` into a fresh target objset (non-resumable; the
    /// returned resume state is discarded).
    fn receive_into(bytes: Vec<u8>, arc: &ArcCache, dev: &Plain) -> OxideResult<Objset> {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        let _state = recv_full(&mut os, arc, TXG, dev, &mut r, false)?;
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

    /// C-parity regression (W5.4 X01 `zfs→oxide`): a C ZPL dataset's znode
    /// objects carry a `DMU_OT_SA` bonus type with a **non-empty** SA
    /// attribute region. C's `dnode_allocate` / `dnode_reallocate` ASSERTs
    /// accept that pairing; the receive must too. The old strict check (`SA`
    /// → empty bonus only) rejected the first znode `DRR_OBJECT` of a C
    /// `zfs send` stream with `EINVAL` — the exact X01 direction-B defect.
    #[test]
    fn receive_accepts_a_c_zpl_sa_bonus_znode() {
        let a = arc();
        let d = dev();
        // A ZPL znode: object type `ZNODE`, bonus type `SA`, a 168-byte SA
        // attribute region (the C `zzz4` root-znode `dn_bonuslen`), plus a
        // data block so the stream carries a payload record.
        let sa_region: Vec<u8> = (0..168u16).map(|i| (i % 251) as u8).collect();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(42, DBLKSZ, ot::ZNODE, ot::SA, &sa_region, TXG, &d)
            .expect("create the SA-bonus znode (the C pairing)");
        src.write(42, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("write a block");

        let bytes = capture_send(src, &a, &d, &SendBegin::default());
        let target = receive_into(bytes, &a, &d).expect("receive the C SA-bonus znode stream");

        // The received object kept its `SA` bonus type and the full 168-byte
        // region (byte-exact round-trip).
        let dn = target.dnode(42).expect("the znode object");
        assert_eq!(dn.phys().dn_bonustype, ot::SA);
        assert_eq!(dn.phys().dn_bonuslen as usize, 168);
        assert_eq!(&dn.phys().bonus()[..168], &sa_region[..]);
    }

    /// A fresh (non-resume) send received with the resumable intent (`zfs
    /// receive -s`) seeds and advances the resume state (C
    /// `dmu_recv_begin_sync` — gated on `drc_resumable` **alone**, the stream
    /// carries **no** `DMU_BACKUP_FEATURE_RESUMING`). The final state is the
    /// dataset's saved position a later `zfs send -t` would resume from.
    #[test]
    fn resumable_receive_tracks_state() {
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

        // A **fresh** send: no `DMU_BACKUP_FEATURE_RESUMING` (C sets it only
        // for a `zfs send -t` resume). Trackability comes from the `receive -s`
        // intent (`resumable=true`), not the stream.
        let begin = SendBegin {
            toguid: 87654321,
            toname: "tank/dst".to_string(),
            is_snapshot: true,
            ..SendBegin::default()
        };
        let bytes = capture_send(src, &a, &d, &begin);

        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        let state = recv_full(&mut os, &a, TXG, &d, &mut r, true)
            .expect("receive")
            .expect("a resumable stream yields a resume state");

        // The identity comes from the BEGIN record (C dmu_recv_begin_sync).
        assert_eq!(state.to_guid, Some(87654321));
        assert_eq!(state.to_name.as_deref(), Some("tank/dst"));
        assert!(state.from_guid.is_none(), "a full send has no origin");
        // The resume point is the last data record received: the sole object,
        // at its highest written offset (block 2 × dblksz).
        assert_eq!(state.object, Some(10));
        assert_eq!(state.offset, Some(DBLKSZ * 2));
        assert!(state.bytes > Some(0), "cumulative bytes read is recorded");
        // No capability flags were advertised, so none are recorded.
        assert!(!state.largeblock_ok && !state.embed_ok && !state.compress_ok && !state.raw_ok);
    }

    /// A fresh send received **without** the resumable intent (`zfs receive`
    /// without `-s`) yields no resume state — C `dmu_recv_begin_sync` seeds
    /// only when `drc_resumable` is set.
    #[test]
    fn non_resumable_receive_yields_no_state() {
        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        let bytes = capture_send(src, &a, &d, &SendBegin::default());
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        let state = recv_full(&mut os, &a, TXG, &d, &mut r, false).expect("receive");
        assert!(state.is_none(), "no resumable intent (no `-s`) → no state");
    }

    /// A resume send (the `DMU_BACKUP_FEATURE_RESUMING` bit + the BEGIN nvlist
    /// `resume_object` / `resume_offset`) is classified `resuming` by
    /// [`recv_begin`], decodes the nvlist, and does **not** seed a state — C
    /// `dmu_recv_resume_begin_sync` uses the dataset's *saved* state (which
    /// the engine supplies), so the driver-level [`recv_full`] yields `None`.
    #[test]
    fn resume_stream_is_resuming_and_does_not_seed() {
        use oxidefs_core::cabi::DMU_BACKUP_FEATURE_RESUMING;
        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        src.write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w1");

        // A `zfs send -t` resume: RESUMING bit + the resume position.
        let begin = SendBegin {
            featureflags: DMU_BACKUP_FEATURE_RESUMING,
            toguid: 87654321,
            toname: "tank/dst".to_string(),
            is_snapshot: true,
            resume_object: 10,
            resume_offset: DBLKSZ,
            ..SendBegin::default()
        };
        let bytes = capture_send(src, &a, &d, &begin);

        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        let b = recv_begin(&mut r, false).expect("recv_begin");
        assert!(b.resuming, "RESUMING bit → classified resuming");
        assert_eq!(b.resume_object, Some(10), "nvlist resume_object");
        assert_eq!(b.resume_offset, Some(DBLKSZ), "nvlist resume_offset");
        assert!(
            b.resume_state.is_none(),
            "a resume stream is not re-seeded (the engine supplies the saved state)"
        );

        // A fresh target has no saved state, so the body still applies and
        // yields no state.
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let (res, state) = recv_into(&mut os, &a, TXG, &d, &mut r, b);
        res.expect("the resume body applies onto a fresh target");
        assert!(state.is_none(), "no saved state supplied → no state out");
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
            &a,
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
    fn raw_begin_is_accepted() {
        // K6-6: the RAW feature classifies the stream — it no longer trips
        // the version gate. A raw BEGIN/END stream is a valid (empty) raw
        // receive.
        let a = arc();
        let d = dev();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_into(bytes, &a, &d).expect("a raw BEGIN/END stream is accepted");
    }

    // ─────────────────────────────────────────────────────────────────────
    // K6-6: raw receive
    // ─────────────────────────────────────────────────────────────────────

    /// A `DRR_BEGIN` record with the given feature flags (RAW included in
    /// `drr_versioninfo`).
    fn raw_begin_with(featureflags: u64) -> DrrBegin {
        let begin = SendBegin {
            featureflags,
            ..SendBegin::default()
        };
        let versioninfo =
            dmu_set_stream_hdrtype(dmu_set_featureflags(0, featureflags), DMU_SUBSTREAM);
        let mut d = begin.to_drr_begin();
        d.drr_versioninfo = versioninfo;
        d
    }

    /// A raw `DRR_BEGIN` (the `DMU_BACKUP_FEATURE_RAW` bit set).
    fn raw_begin() -> DrrBegin {
        raw_begin_with(DMU_BACKUP_FEATURE_RAW)
    }

    /// A fresh `StreamWriter` over an unregistered in-memory file.
    fn stream_writer() -> crate::dmu::sendrecv::stream::StreamWriter<MemFdIo> {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        crate::dmu::sendrecv::stream::StreamWriter::new(io, FD)
    }

    /// A zeroed `DRR_END` (the codec accepts a zero checksum state).
    fn drr_end() -> DrrEnd {
        DrrEnd {
            drr_checksum: oxidefs_core::cabi::ZioCksum::zero(),
            drr_toguid: 0,
        }
    }

    /// A raw `DRR_OBJECT` record for `obj` (one min slot, a single top-level
    /// blkptr, no bonus) with the source's checksum / compression values.
    fn raw_object(obj: u64, checksum: u8, compress: u8) -> DrrObject {
        DrrObject {
            drr_object: obj,
            drr_type: ot::PLAIN_FILE_CONTENTS as u32,
            drr_bonustype: 0,
            drr_blksz: DBLKSZ as u32,
            drr_bonuslen: 0,
            drr_checksumtype: checksum,
            drr_compress: compress,
            drr_dn_slots: 1,
            drr_flags: 0,
            drr_raw_bonuslen: 0,
            drr_toguid: 0,
            drr_indblkshift: 12,
            drr_nlevels: 1,
            drr_nblkptr: 3,
            drr_pad: [0; 5],
            drr_maxblkid: 0,
        }
    }

    /// A raw `DRR_WRITE` record: one uncompressed, unencrypted block at
    /// `off` (raw streams carry `drr_compressed_size` = psize; for an
    /// uncompressed block psize == lsize).
    fn raw_write(obj: u64, off: u64, lsize: u64) -> DrrWrite {
        DrrWrite {
            drr_object: obj,
            drr_type: ot::PLAIN_FILE_CONTENTS as u32,
            drr_pad: 0,
            drr_offset: off,
            drr_logical_size: lsize,
            drr_toguid: 0,
            drr_checksumtype: 0,
            drr_flags: 0,
            drr_compressiontype: 0,
            drr_pad2: [0; 5],
            drr_key: DdtKey::default(),
            drr_compressed_size: lsize,
            drr_salt: [0; 8],
            drr_iv: [0; 12],
            drr_mac: [0; 16],
        }
    }

    /// A `DRR_OBJECT_RANGE` record (zero crypt params).
    fn object_range(firstobj: u64, numslots: u64) -> DrrObjectRange {
        DrrObjectRange {
            drr_firstobj: firstobj,
            drr_numslots: numslots,
            drr_toguid: 0,
            drr_salt: [0; 8],
            drr_iv: [0; 12],
            drr_mac: [0; 16],
            drr_flags: 0,
            drr_pad: [0; 3],
        }
    }

    /// BEGIN(`featureflags`) + one `DRR_OBJECT_RANGE` + END; returns the
    /// driver's error (panicking if the stream is accepted).
    fn range_stream_err(featureflags: u64, r: &DrrObjectRange, a: &ArcCache, d: &Plain) -> Error {
        let mut w = stream_writer();
        w.write_begin(&raw_begin_with(featureflags), &[])
            .expect("BEGIN");
        w.write_object_range(r).expect("OBJECT_RANGE");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        match receive_into(io.written(FD), a, d) {
            Ok(_) => panic!("the OBJECT_RANGE stream must be rejected"),
            Err(e) => e,
        }
    }

    #[test]
    fn raw_roundtrip_single_object() {
        use crate::dmu::dnode::ot;

        let a = arc();
        let d = dev();
        // Source: one file object, one written block — the same shape the
        // raw stream below will describe.
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::PLAIN_FILE_CONTENTS, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        let block: Vec<u8> = (0..DBLKSZ as usize).map(|i| (i % 251) as u8).collect();
        src.write(1, 0, block.clone(), TXG, &a, &d).expect("w0");
        let src_fp = fingerprint(&mut src, &a, &d);

        // The raw stream: BEGIN(raw), OBJECT_RANGE(0..32), OBJECT(1),
        // WRITE(1, 0), a past-EOF FREE, END.
        let dnp = src.dnode(1).expect("dnode").phys();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_object_range(&object_range(0, DNODES_PER_BLOCK))
            .expect("OBJECT_RANGE");
        w.write_object(&raw_object(1, dnp.dn_checksum, dnp.dn_compress), &[])
            .expect("OBJECT");
        w.write_write(&raw_write(1, 0, DBLKSZ), &block)
            .expect("WRITE");
        w.write_free(&DrrFree {
            drr_object: 1,
            drr_offset: DBLKSZ,
            drr_length: u64::MAX,
            drr_toguid: 0,
        })
        .expect("FREE");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        // The raw receive builds the identical object set.
        let mut target = receive_into(bytes, &a, &d).expect("raw receive");
        assert_eq!(
            fingerprint(&mut target, &a, &d),
            src_fp,
            "raw receive reproduces the source"
        );
        assert_eq!(
            target.read(1, 0, TXG, &a, &d).expect("r0"),
            block,
            "raw block content preserved"
        );
        // A non-raw re-send of the target is byte-identical to a non-raw
        // send of the source.
        let src_bytes = capture_send(src, &a, &d, &SendBegin::default());
        let target_bytes = capture_send(target, &a, &d, &SendBegin::default());
        assert_eq!(src_bytes, target_bytes, "re-sends are byte-identical");
    }

    #[test]
    fn raw_object_outside_range_rejected() {
        let a = arc();
        let d = dev();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_object_range(&object_range(0, DNODES_PER_BLOCK))
            .expect("OBJECT_RANGE");
        // Object 33 is outside the declared [0, 32) range (C → EINVAL).
        w.write_object(&raw_object(33, 0, 0), &[]).expect("OBJECT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("an out-of-range raw object must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err, Error::InvalidArgument);
    }

    #[test]
    fn raw_object_range_checks() {
        let a = arc();
        let d = dev();
        // (a) `drr_numslots` must equal `DNODES_PER_BLOCK` (C → EINVAL).
        assert_eq!(
            range_stream_err(DMU_BACKUP_FEATURE_RAW, &object_range(0, 16), &a, &d),
            Error::InvalidArgument,
            "numslots must equal DNODES_PER_BLOCK"
        );
        // (b) `drr_firstobj` must be aligned to `DNODES_PER_BLOCK` (C
        // `P2PHASE` → EINVAL).
        assert_eq!(
            range_stream_err(
                DMU_BACKUP_FEATURE_RAW,
                &object_range(1, DNODES_PER_BLOCK),
                &a,
                &d
            ),
            Error::InvalidArgument,
            "firstobj must be aligned to DNODES_PER_BLOCK"
        );
        // (c) A non-raw stream cannot carry the record (C `!rwa->raw` →
        // EINVAL).
        assert_eq!(
            range_stream_err(0, &object_range(0, DNODES_PER_BLOCK), &a, &d),
            Error::InvalidArgument,
            "non-raw stream: OBJECT_RANGE is invalid"
        );
    }

    #[test]
    fn raw_redact_frees_range() {
        use crate::dmu::dnode::ot;

        let a = arc();
        let d = dev();
        // Source shape: one object, two written blocks.
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::PLAIN_FILE_CONTENTS, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        let b0: Vec<u8> = vec![0xA5u8; DBLKSZ as usize];
        let b1: Vec<u8> = vec![0x5Au8; DBLKSZ as usize];
        src.write(1, 0, b0.clone(), TXG, &a, &d).expect("w0");
        src.write(1, 1, b1.clone(), TXG, &a, &d).expect("w1");

        // BEGIN(raw), OBJECT_RANGE, OBJECT, WRITE 0, WRITE 1, REDACT
        // [4096, 8192) — C `receive_redact` processes these as frees.
        let dnp = src.dnode(1).expect("dnode").phys();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_object_range(&object_range(0, DNODES_PER_BLOCK))
            .expect("OBJECT_RANGE");
        w.write_object(&raw_object(1, dnp.dn_checksum, dnp.dn_compress), &[])
            .expect("OBJECT");
        w.write_write(&raw_write(1, 0, DBLKSZ), &b0).expect("W0");
        w.write_write(&raw_write(1, DBLKSZ, DBLKSZ), &b1)
            .expect("W1");
        w.write_redact(&DrrRedact {
            drr_object: 1,
            drr_offset: DBLKSZ,
            drr_length: DBLKSZ,
            drr_toguid: 0,
        })
        .expect("REDACT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        let mut target = receive_into(bytes, &a, &d).expect("receive");
        // Block 0 survives; block 1 was redacted (freed) to a hole.
        assert_eq!(target.read(1, 0, TXG, &a, &d).expect("r0"), b0);
        let dn = target.dnode(1).expect("dnode");
        assert!(
            dn.block(0, 1).map_or(true, |bp| bp.is_hole()),
            "block 1 redacted to a hole"
        );
    }

    #[test]
    fn raw_protected_or_byteswapped_rejected() {
        use crate::dmu::dnode::ot;

        let a = arc();
        let d = dev();
        // (a) An OBJECT_RANGE carrying the dnode block's salt → encrypted
        // source block → NotSupported (module docs).
        let mut r = object_range(0, DNODES_PER_BLOCK);
        r.drr_salt = [7u8; 8];
        assert_eq!(
            range_stream_err(DMU_BACKUP_FEATURE_RAW, &r, &a, &d),
            Error::NotSupported,
            "a non-zero salt means an encrypted source"
        );

        // (b) A raw WRITE carrying DRR_RAW_BYTESWAP → NotSupported (no
        // byteorder conversion).
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::PLAIN_FILE_CONTENTS, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        src.write(1, 0, vec![0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        let dnp = src.dnode(1).expect("dnode").phys();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_object_range(&object_range(0, DNODES_PER_BLOCK))
            .expect("OBJECT_RANGE");
        w.write_object(&raw_object(1, dnp.dn_checksum, dnp.dn_compress), &[])
            .expect("OBJECT");
        let mut wrec = raw_write(1, 0, DBLKSZ);
        wrec.drr_flags = DRR_RAW_BYTESWAP;
        w.write_write(&wrec, &[0u8; DBLKSZ as usize])
            .expect("WRITE");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("a byteswapped raw write must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err, Error::NotSupported);
    }

    #[test]
    fn raw_compressed_write_rejected() {
        use crate::dmu::dnode::ot;

        let a = arc();
        let d = dev();
        let mut src = Objset::create(VDEV, DBLKSZ).expect("create");
        src.create_object(1, DBLKSZ, ot::PLAIN_FILE_CONTENTS, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        let dnp = src.dnode(1).expect("dnode").phys();
        let mut w = stream_writer();
        w.write_begin(&raw_begin(), &[]).expect("BEGIN");
        w.write_object_range(&object_range(0, DNODES_PER_BLOCK))
            .expect("OBJECT_RANGE");
        w.write_object(&raw_object(1, dnp.dn_checksum, dnp.dn_compress), &[])
            .expect("OBJECT");
        // A compressed raw block would need verbatim compressed storage
        // (module docs: NotSupported).
        let mut wrec = raw_write(1, 0, DBLKSZ);
        wrec.drr_compressiontype = 3; // ZIO_COMPRESS_LZJB
        wrec.drr_compressed_size = 100;
        w.write_write(&wrec, &[0u8; 100]).expect("WRITE");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        let err = match receive_into(bytes, &a, &d) {
            Ok(_) => panic!("a compressed raw write must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err, Error::NotSupported);
    }

    // ─────────────────────────────────────────────────────────────────────
    // K6-13: incremental receive
    // ─────────────────────────────────────────────────────────────────────

    /// A `DRR_BEGIN` for an incremental stream (a non-zero `drr_fromguid`; `to_drr_begin` always ORs in `DRR_FLAG_SPILL_BLOCK`).
    fn inc_begin(fromguid: u64) -> DrrBegin {
        SendBegin {
            fromguid,
            ..SendBegin::default()
        }
        .to_drr_begin()
    }

    /// A non-raw `DRR_OBJECT` record for `obj` (no bonus, no spill flag; the raw dnode fields are zero, as a non-raw stream requires).
    fn plain_object(obj: u64, ot_: u8, blksz: u64, checksum: u8, compress: u8) -> DrrObject {
        DrrObject {
            drr_object: obj,
            drr_type: ot_ as u32,
            drr_bonustype: 0,
            drr_blksz: blksz as u32,
            drr_bonuslen: 0,
            drr_checksumtype: checksum,
            drr_compress: compress,
            drr_dn_slots: 0,
            drr_flags: 0,
            drr_raw_bonuslen: 0,
            drr_toguid: 0,
            drr_indblkshift: 0,
            drr_nlevels: 0,
            drr_nblkptr: 0,
            drr_pad: [0; 5],
            drr_maxblkid: 0,
        }
    }

    /// A non-raw `DRR_WRITE` record: one uncompressed block at `off`.
    fn plain_write(obj: u64, off: u64, lsize: u64) -> DrrWrite {
        DrrWrite {
            drr_object: obj,
            drr_type: ot::PLAIN_FILE_CONTENTS as u32,
            drr_pad: 0,
            drr_offset: off,
            drr_logical_size: lsize,
            drr_toguid: 0,
            drr_checksumtype: 0,
            drr_flags: 0,
            drr_compressiontype: 0,
            drr_pad2: [0; 5],
            drr_key: DdtKey::default(),
            drr_compressed_size: lsize,
            drr_salt: [0; 8],
            drr_iv: [0; 12],
            drr_mac: [0; 16],
        }
    }

    /// Receive `bytes` into an existing target `os` (the incremental path — the object may already be allocated).
    fn receive_bytes_into(
        os: &mut Objset,
        bytes: Vec<u8>,
        arc: &ArcCache,
        dev: &Plain,
    ) -> OxideResult<()> {
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        recv_full(os, arc, TXG, dev, &mut r, false)?;
        Ok(())
    }

    /// K6-13: an incremental delta re-declaring an existing object (props
    /// match → no-op) and writing a new block is applied onto the existing
    /// object (C `receive_object`'s re-claim no-op + `dmu_write`).
    #[test]
    fn incremental_delta_onto_existing_object() {
        let a = arc();
        let d = dev();
        // Target (the ancestor snapshot's dataset): object 10, three blocks.
        let mut target = Objset::create(VDEV, DBLKSZ).expect("create");
        target
            .write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        target
            .write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w1");
        target
            .write(10, 2, vec![0xC0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w2");

        // The delta: BEGIN(fromguid), OBJECT(10, same props),
        // WRITE(10, block 3), END.
        let mut w = stream_writer();
        w.write_begin(&inc_begin(42), &[]).expect("BEGIN");
        w.write_object(
            &plain_object(10, ot::PLAIN_FILE_CONTENTS, DBLKSZ, 0, 0),
            &[],
        )
        .expect("OBJECT");
        w.write_write(
            &plain_write(10, 3 * DBLKSZ, DBLKSZ),
            &[0xD0u8; DBLKSZ as usize],
        )
        .expect("WRITE");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_bytes_into(&mut target, bytes, &a, &d).expect("incremental receive");
        // The delta's block landed; the ancestor's blocks are untouched.
        assert_eq!(
            target.read(10, 3, TXG, &a, &d).expect("r3"),
            vec![0xD0u8; DBLKSZ as usize],
            "the delta's block is applied"
        );
        assert_eq!(
            target.read(10, 0, TXG, &a, &d).expect("r0"),
            vec![0xA0u8; DBLKSZ as usize],
            "an ancestor block survives"
        );
    }

    /// K6-13: an incremental delta re-declaring an object with **different**
    /// properties re-claims it: the data is freed and the dnode's attributes
    /// take the record's values (C `dmu_object_reclaim_dnsize` →
    /// `dnode_reallocate`).
    #[test]
    fn incremental_reclaim_when_props_differ() {
        let a = arc();
        let d = dev();
        // Target: object 10 at 4 KiB blocks, two written blocks.
        let mut target = Objset::create(VDEV, DBLKSZ).expect("create");
        target
            .write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        target
            .write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w1");

        // The delta re-declares object 10 at 8 KiB (props differ).
        let mut w = stream_writer();
        w.write_begin(&inc_begin(42), &[]).expect("BEGIN");
        w.write_object(
            &plain_object(10, ot::PLAIN_FILE_CONTENTS, 2 * DBLKSZ, 0, 0),
            &[],
        )
        .expect("OBJECT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_bytes_into(&mut target, bytes, &a, &d).expect("incremental receive");
        // The dnode's attributes took the record's values, and the old data
        // was freed to holes.
        let dn = target.dnode(10).expect("dnode");
        let phys = dn.phys();
        assert_eq!(phys.dblksz(), 2 * DBLKSZ, "re-claimed block size");
        assert_eq!(phys.dn_type, ot::PLAIN_FILE_CONTENTS, "re-claimed type");
        for blkid in 0..2 {
            assert!(
                dn.block(0, blkid).map_or(true, |bp| bp.is_hole()),
                "block {blkid} is a hole after the reclaim"
            );
        }
    }

    /// K6-13: a delta whose `DRR_OBJECT` carries no spill flag removes the
    /// target object's stale spill block (C `dmu_object_rm_spill`), while a
    /// props-matching record leaves the object's other attributes untouched.
    #[test]
    fn incremental_rm_spill_when_not_carried() {
        use crate::dmu::dnode::dnode_flags;
        let a = arc();
        let d = dev();
        // Target: an SA object with a spill block (the ancestor's state).
        let mut target = Objset::create(VDEV, DBLKSZ).expect("create");
        target
            .create_object(1, DBLKSZ, ot::SA, ot::NONE, &[], TXG, &d)
            .expect("create_object");
        target
            .write_spill(1, DBLKSZ, &[0x5Au8; DBLKSZ as usize], TXG, &a, &d)
            .expect("write_spill");
        assert!(
            !target.dnode(1).expect("dnode").phys().spill().is_hole(),
            "precondition: a spill block is installed"
        );

        // The delta: the same object re-declared **without** the spill flag.
        let mut w = stream_writer();
        w.write_begin(&inc_begin(42), &[]).expect("BEGIN");
        w.write_object(&plain_object(1, ot::SA, DBLKSZ, 0, 0), &[])
            .expect("OBJECT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_bytes_into(&mut target, bytes, &a, &d).expect("incremental receive");
        // The props-matching record left the attributes; the stale spill
        // block was removed.
        let phys = target.dnode(1).expect("dnode").phys();
        assert_eq!(phys.dn_type, ot::SA, "type unchanged");
        assert_eq!(phys.dblksz(), DBLKSZ, "block size unchanged");
        // The stale spill is invalidated by clearing `DNODE_FLAG_SPILL_BLKPTR`
        // (C `dnode_sync`'s spill kill frees the block and clears the flag —
        // it never zeroes the slot bytes, which a bonus-holding dnode's
        // `dn_bonuslen > 320` would still be reading).
        assert_eq!(
            phys.dn_flags & dnode_flags::SPILL_BLKPTR,
            0,
            "the spill flag is cleared"
        );
    }

    /// W5.2: a **full** stream (`fromguid == 0`) re-declaring an existing
    /// object with matching properties is reconciled, not rejected (C
    /// `receive_object` never rejects an existing object — a full stream
    /// simply re-declares the target's pre-allocated objects; the old
    /// `AlreadyExists` gate was a C-parity divergence). A props-matching
    /// record is a no-op (the payload records follow).
    #[test]
    fn full_stream_into_existing_object_matching_props_noop() {
        let a = arc();
        let d = dev();
        // Target: object 10 exists (a written block).
        let mut target = Objset::create(VDEV, DBLKSZ).expect("create");
        target
            .write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");

        // A full stream (fromguid 0) re-declaring object 10 with its
        // properties.
        let mut w = stream_writer();
        w.write_begin(&SendBegin::default().to_drr_begin(), &[])
            .expect("BEGIN");
        w.write_object(
            &plain_object(10, ot::PLAIN_FILE_CONTENTS, DBLKSZ, 0, 0),
            &[],
        )
        .expect("OBJECT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_bytes_into(&mut target, bytes, &a, &d)
            .expect("a full stream re-declaring an existing object reconciles");
        // The props-matching record was a no-op: the object survives with
        // its attributes (a real full stream's WRITE records would then
        // overwrite the data).
        let phys = target.dnode(10).expect("dnode").phys();
        assert_eq!(phys.dn_type, ot::PLAIN_FILE_CONTENTS, "type unchanged");
        assert_eq!(phys.dblksz(), DBLKSZ, "block size unchanged");
    }

    /// W5.2: a **full** stream re-declaring an existing object with a
    /// **different** block size frees the stale contents and re-claims the
    /// record's attributes (C `receive_handle_existing_object`'s
    /// `rwa->full → do_free_range` branch + `dmu_object_reclaim_dnsize`).
    #[test]
    fn full_stream_into_existing_object_reclaims_on_prop_change() {
        let a = arc();
        let d = dev();
        // Target: object 10 at 4 KiB blocks, two written blocks.
        let mut target = Objset::create(VDEV, DBLKSZ).expect("create");
        target
            .write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w0");
        target
            .write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &d)
            .expect("w1");

        // A full stream (fromguid 0) re-declaring object 10 at 8 KiB
        // (props differ).
        let mut w = stream_writer();
        w.write_begin(&SendBegin::default().to_drr_begin(), &[])
            .expect("BEGIN");
        w.write_object(
            &plain_object(10, ot::PLAIN_FILE_CONTENTS, 2 * DBLKSZ, 0, 0),
            &[],
        )
        .expect("OBJECT");
        w.write_end(&drr_end()).expect("END");
        let io = w.into_inner();
        let bytes = io.written(FD);

        receive_bytes_into(&mut target, bytes, &a, &d)
            .expect("a full stream re-declaring a changed object reconciles");
        // The dnode's attributes took the record's values, and the stale
        // data was freed to holes.
        let dn = target.dnode(10).expect("dnode");
        let phys = dn.phys();
        assert_eq!(phys.dblksz(), 2 * DBLKSZ, "re-claimed block size");
        assert_eq!(phys.dn_type, ot::PLAIN_FILE_CONTENTS, "re-claimed type");
        for blkid in 0..2 {
            assert!(
                dn.block(0, blkid).map_or(true, |bp| bp.is_hole()),
                "block {blkid} is a hole after the reclaim"
            );
        }
    }
}
