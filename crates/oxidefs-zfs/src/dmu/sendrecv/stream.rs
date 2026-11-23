//! # The `zfs send` / `zfs receive` stream codec
//!
//! Wire contract of C `module/zfs/dmu_send.c::dump_record` (sender) and
//! `module/zfs/dmu_recv.c::receive_read_payload_and_next_header` /
//! `dmu_recv_begin` (receiver), OpenZFS 2.4.4.  A stream is a sequence of
//!
//! ```text
//! [BEGIN header][BEGIN payload?][record header][payload]...[END header]
//! ```
//!
//! where each record is a 312-byte `dmu_replay_record_t`
//! ([`DmuReplayRecord`]) followed immediately by `drr_payloadlen` payload
//! bytes.
//!
//! ## The cumulative checksum (C `dsc_zc` / `drc_cksum`)
//!
//! One running fletcher-4 state (`[u64; 4]`, `fletcher_4_scalar_native`
//! semantics) covers the whole stream.  For every record except
//! `DRR_BEGIN`, the **current state after the first 280 header bytes** is
//! stored in the union tail (record-absolute offset
//! [`DmuReplayRecord::CHECKSUM_ABS_OFFSET`]); the state is then extended
//! over those 32 stored bytes, the header is written, and finally the
//! payload is extended and written.  A receiver verifies the stored tail
//! against its own running state — **skipping all-zero tails** (streams
//! written by pre-2.0 senders) — and extends over the tail bytes.
//!
//! `DRR_BEGIN` is special in both directions: the sender never stores a
//! tail (the receiver never verifies one — the tail aliases the last 32
//! bytes of `drr_toname`, C `dmu_recv_begin` folds the whole 312 bytes
//! into the state without a check).  `DRR_END` additionally carries
//! `drr_end.drr_checksum` (the start of the union), which must equal the
//! state **before** the END header (C `drc_prev_cksum` check → `ECKSUM`);
//! the END header itself is still tail-verified like any other record.
//!
//! ## Sequence rules (C 2.4.4)
//!
//! * The first record must be `DRR_BEGIN` with `DMU_BACKUP_MAGIC` and a
//!   non-compound header type (C `dmu_recv_begin_check` → `EINVAL`).
//! * Any later `DRR_BEGIN` is rejected (C
//!   `receive_read_payload_and_next_header` → `EINVAL`).
//! * `drr_type >= DRR_NUMTYPES` is rejected (C `receive_read_record`
//!   `default:` → `EINVAL`).
//! * A record after `DRR_END` is a protocol violation (this codec models
//!   exactly one BEGIN..END group per stream).
//!
//! ## no_std
//!
//! `no_std`-clean: only `alloc::vec` and the [`FdIo`] trait.  The
//! in-memory test backends (`MemFdIo`, `Limiting`) are std-only.

use alloc::vec::Vec;

use oxidefs_core::cabi::{
    dmu_get_stream_hdrtype, drr_object_payload_size, drr_spill_payload_size,
    drr_write_payload_size, DmuReplayRecord, DrrBegin, DrrEnd, DrrFree, DrrFreeobjects, DrrObject,
    DrrObjectRange, DrrRedact, DrrSpill, DrrWrite, DrrWriteByref, DrrWriteEmbedded, ZioCksum,
    DMU_BACKUP_MAGIC, DMU_COMPOUNDSTREAM, DRR_BEGIN, DRR_END, DRR_FREE, DRR_FREEOBJECTS,
    DRR_NUMTYPES, DRR_OBJECT, DRR_OBJECT_RANGE, DRR_REDACT, DRR_SPILL, DRR_WRITE, DRR_WRITE_BYREF,
    DRR_WRITE_EMBEDDED,
};
use oxidefs_kernel::fdio::{FdIo, FdIoError};

use crate::chksum::fletcher4_accumulate;

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from the send/receive stream codec.
///
/// The variants mirror the C receive paths: short read →
/// [`TruncatedStream`], `ECKSUM` → [`ChecksumMismatch`], `EINVAL` →
/// [`UnknownRecordType`] / [`InvalidRecordSequence`], and transport
/// failures → [`Io`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// A backend I/O failure (canceled, would-block, invalid fd, ...).
    Io(FdIoError),
    /// The stream ended in the middle of a record (partial header or
    /// payload) — C's short `receive_read`.
    TruncatedStream,
    /// A stored cumulative checksum does not match the running state —
    /// C's `ECKSUM`.
    ChecksumMismatch,
    /// `drr_type` is not a known record type — C's `EINVAL`
    /// (`receive_read_record` `default:`).
    UnknownRecordType(u32),
    /// A sequence violation: the first record is not `DRR_BEGIN`, a second
    /// `DRR_BEGIN`, a record after `DRR_END`, a bad BEGIN magic, or a
    /// compound stream — C's `EINVAL`.
    InvalidRecordSequence,
}

impl core::fmt::Display for StreamError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "stream I/O error: {e}"),
            Self::TruncatedStream => write!(f, "stream ended in the middle of a record"),
            Self::ChecksumMismatch => write!(f, "stream checksum mismatch"),
            Self::UnknownRecordType(t) => write!(f, "unknown record type {t}"),
            Self::InvalidRecordSequence => write!(f, "invalid record sequence"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Phase machine (receive side)
// ─────────────────────────────────────────────────────────────────────

/// The BEGIN..END phase of the stream being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Before the first record; the next must be `DRR_BEGIN`.
    Start,
    /// Between `DRR_BEGIN` and `DRR_END`.
    Body,
    /// After `DRR_END`; only a clean EOF may follow.
    Ended,
}

/// A zeroed `dmu_replay_record_t` (the struct does not derive `Default`).
fn zero_record() -> DmuReplayRecord {
    DmuReplayRecord {
        drr_type: 0,
        drr_payloadlen: 0,
        drr_u: [0u8; DmuReplayRecord::UNION_SIZE],
    }
}

// ─────────────────────────────────────────────────────────────────────
// Writer (send side)
// ─────────────────────────────────────────────────────────────────────

/// `zfs send`-side codec: writes records (header + payload) to `fd`,
/// maintaining the cumulative fletcher-4 state exactly like C
/// `dmu_send_cookie_t.dsc_zc`.
///
/// The writer is a **pure codec** — it enforces no sequence policy (the
/// send port drives BEGIN..END); `write_record` applies the checksum
/// rules to whatever record it is given.
pub struct StreamWriter<Io: FdIo> {
    io: Io,
    fd: u64,
    /// Running fletcher-4 state (C `dsc_zc`), four u64 words.
    state: [u64; 4],
}

impl<Io: FdIo> StreamWriter<Io> {
    /// Construct the writer over `fd` of `io` (zero initial state, like C
    /// `fletcher_4_scalar_init`).
    #[must_use]
    pub fn new(io: Io, fd: u64) -> Self {
        Self {
            io,
            fd,
            state: [0u64; 4],
        }
    }

    /// Consume the writer, returning the I/O backend.
    #[must_use]
    pub fn into_inner(self) -> Io {
        self.io
    }

    /// Write one record (header + payload), applying the cumulative
    /// checksum exactly as C `dump_record`:
    ///
    /// 1. extend the state over the first 280 header bytes;
    /// 2. store that state in the union tail — **except `DRR_BEGIN`,
    ///    whose tail stays zero** (the caller must leave it zero — C
    ///    asserts it);
    /// 3. extend the state over the 32 tail bytes;
    /// 4. write the 312-byte header;
    /// 5. extend the state over the payload and write it (skipped for
    ///    empty payloads, as in C).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_record(
        &mut self,
        record: &mut DmuReplayRecord,
        payload: &[u8],
    ) -> Result<(), StreamError> {
        // (1) over the 280-byte head, before the checksum is stored.
        let head = record.as_bytes();
        fletcher4_accumulate(
            &mut self.state,
            &head[..DmuReplayRecord::CHECKSUM_ABS_OFFSET],
        );

        // (2) store the checksum — or leave the zero tail for BEGIN.
        if record.drr_type == DRR_BEGIN {
            debug_assert!(
                record.as_drr_checksum().is_zero(),
                "DRR_BEGIN's union tail must be zero (C dump_record)"
            );
        } else {
            debug_assert!(
                record.as_drr_checksum().is_zero(),
                "the checksum must be unset before write_record (C dump_record asserts zero)"
            );
            record.set_checksum(&ZioCksum {
                zc_word: self.state,
            });
        }

        // (3) + (4): fold in the tail bytes, then write the header.
        let hdr = record.as_bytes();
        fletcher4_accumulate(
            &mut self.state,
            &hdr[DmuReplayRecord::CHECKSUM_ABS_OFFSET..],
        );
        self.io.write_all(self.fd, &hdr).map_err(StreamError::Io)?;

        // (5): extend over the payload, then write it.
        if !payload.is_empty() {
            fletcher4_accumulate(&mut self.state, payload);
            self.io
                .write_all(self.fd, payload)
                .map_err(StreamError::Io)?;
        }
        Ok(())
    }

    /// `DRR_BEGIN` — first record of a raw send stream (C `dump_begin`).
    ///
    /// `payload` is the optional `nvlist` record payload (C `drr_payloadlen`;
    /// a `zfs send -t` resume stream carries the `resume_object` /
    /// `resume_offset` nvlist here — C `setup_resume_points` + the packed
    /// `drr->drr_payloadlen = payload_len` in `dump_record`). An empty slice
    /// leaves the record payload-less (the fresh / incremental send case, and
    /// the codec's BEGIN checksum-tail zero invariant still holds).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_begin(&mut self, b: &DrrBegin, payload: &[u8]) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_begin(b);
        // The reader derives the BEGIN's payload from `drr_payloadlen` (C
        // `drr->drr_payloadlen = payload_len` in `dump_record`); an empty
        // payload leaves it zero (the fresh / incremental send case).
        rec.drr_payloadlen = payload.len() as u32;
        self.write_record(&mut rec, payload)
    }

    /// `DRR_END` — final record of a raw send stream (zero payload).
    ///
    /// `e.drr_checksum` is **overwritten** with the writer's current
    /// state — C `dmu_send_finish` sets `drr_end.drr_checksum =
    /// dsc.dsc_zc` (everything before the END header) before the record
    /// is dumped.
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_end(&mut self, e: &DrrEnd) -> Result<(), StreamError> {
        let mut end = *e;
        end.drr_checksum = ZioCksum {
            zc_word: self.state,
        };
        let mut rec = zero_record();
        rec.set_drr_end(&end);
        self.write_record(&mut rec, &[])
    }

    /// `DRR_OBJECT` with its bonus payload (C `DRR_OBJECT_PAYLOAD_SIZE`:
    /// `drr_raw_bonuslen` when nonzero, else `drr_bonuslen` rounded up to
    /// 8).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_object(&mut self, o: &DrrObject, bonus: &[u8]) -> Result<(), StreamError> {
        let size = drr_object_payload_size(o);
        debug_assert_eq!(
            size as usize,
            bonus.len(),
            "bonus length must match drr_object_payload_size"
        );
        let mut rec = zero_record();
        rec.set_drr_object(o);
        rec.drr_payloadlen = size as u32;
        self.write_record(&mut rec, bonus)
    }

    /// `DRR_FREEOBJECTS` (zero payload).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_freeobjects(&mut self, f: &DrrFreeobjects) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_freeobjects(f);
        self.write_record(&mut rec, &[])
    }

    /// `DRR_WRITE` with its block payload (C `DRR_WRITE_PAYLOAD_SIZE`:
    /// compressed size when compressed, else logical size).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_write(&mut self, w: &DrrWrite, data: &[u8]) -> Result<(), StreamError> {
        let size = drr_write_payload_size(w);
        debug_assert_eq!(
            size as usize,
            data.len(),
            "payload length must match drr_write_payload_size"
        );
        let mut rec = zero_record();
        rec.set_drr_write(w);
        rec.drr_payloadlen = size as u32;
        self.write_record(&mut rec, data)
    }

    /// `DRR_FREE` (zero payload).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_free(&mut self, f: &DrrFree) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_free(f);
        self.write_record(&mut rec, &[])
    }

    /// `DRR_WRITE_BYREF` (zero payload).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_write_byref(&mut self, w: &DrrWriteByref) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_write_byref(w);
        self.write_record(&mut rec, &[])
    }

    /// `DRR_SPILL` with its spill-block payload (C
    /// `DRR_SPILL_PAYLOAD_SIZE`: compressed size when nonzero, else
    /// length).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_spill(&mut self, s: &DrrSpill, data: &[u8]) -> Result<(), StreamError> {
        let size = drr_spill_payload_size(s);
        debug_assert_eq!(
            size as usize,
            data.len(),
            "payload length must match drr_spill_payload_size"
        );
        let mut rec = zero_record();
        rec.set_drr_spill(s);
        rec.drr_payloadlen = size as u32;
        self.write_record(&mut rec, data)
    }

    /// `DRR_WRITE_EMBEDDED` with its (possibly compressed) payload — C
    /// `dump_write_embedded` sends `P2ROUNDUP(drr_psize, 8)` bytes,
    /// zero-padded.
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_write_embedded(
        &mut self,
        e: &DrrWriteEmbedded,
        data: &[u8],
    ) -> Result<(), StreamError> {
        // C: P2ROUNDUP(drrwe->drr_psize, 8).
        let size = ((e.drr_psize as u64) + 7) & !7;
        debug_assert_eq!(
            size as usize,
            data.len(),
            "payload length must be P2ROUNDUP(drr_psize, 8)"
        );
        let mut rec = zero_record();
        rec.set_drr_write_embedded(e);
        rec.drr_payloadlen = size as u32;
        self.write_record(&mut rec, data)
    }

    /// `DRR_OBJECT_RANGE` (zero payload).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_object_range(&mut self, o: &DrrObjectRange) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_object_range(o);
        self.write_record(&mut rec, &[])
    }

    /// `DRR_REDACT` (zero payload).
    ///
    /// # Errors
    ///
    /// [`StreamError::Io`] on a backend failure.
    pub fn write_redact(&mut self, r: &DrrRedact) -> Result<(), StreamError> {
        let mut rec = zero_record();
        rec.set_drr_redact(r);
        self.write_record(&mut rec, &[])
    }
}

// ─────────────────────────────────────────────────────────────────────
// Reader (receive side)
// ─────────────────────────────────────────────────────────────────────

/// A record read from the stream: the parsed 312-byte header plus its
/// payload bytes (empty for the record types C reads with a zero-length
/// payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecvRecord {
    /// The record header (interpret `header.drr_u` via `as_drr_*`).
    pub header: DmuReplayRecord,
    /// The payload bytes that followed the header.
    pub payload: Vec<u8>,
}

/// The wire length of `header`'s payload (C `receive_read_record`):
/// derived from the record **type**, never from `drr_payloadlen` — the C
/// sender (`dmu_send.c` `dump_record`) does not set `drr_payloadlen` for
/// any non-BEGIN record at all (only `dmu_send_begin` writes it, and only
/// for a non-empty BEGIN nvlist), so trusting it for anything else reads
/// zero bytes and silently desyncs the whole stream (every later header
/// is parsed out of payload bytes).
///
/// `None` marks a record this C build's `receive_read_record` rejects via
/// its `default:` → EINVAL (`DRR_WRITE_BYREF` was removed upstream).
fn record_payload_size(header: &DmuReplayRecord) -> Option<u64> {
    match header.drr_type {
        // C `dmu_recv_begin`: `payloadlen = drr_begin->drr_payloadlen`.
        DRR_BEGIN => Some(header.drr_payloadlen as u64),
        DRR_OBJECT => Some(drr_object_payload_size(&header.as_drr_object())),
        DRR_WRITE => Some(drr_write_payload_size(&header.as_drr_write())),
        DRR_SPILL => Some(drr_spill_payload_size(&header.as_drr_spill())),
        // C `receive_read_record` reads `P2ROUNDUP(drr_psize, 8)` bytes.
        DRR_WRITE_EMBEDDED => {
            let e = header.as_drr_write_embedded();
            Some(((e.drr_psize as u64) + 7) & !7)
        }
        // C `receive_read_record` passes a zero-length payload.
        DRR_FREEOBJECTS | DRR_FREE | DRR_END | DRR_OBJECT_RANGE | DRR_REDACT => Some(0),
        // `DRR_WRITE_BYREF` (and anything the phase check above missed):
        // C has no case for it → EINVAL.
        DRR_WRITE_BYREF | _ => None,
    }
}

/// `zfs receive`-side codec: reads records from `fd`, verifying the
/// cumulative checksum and the BEGIN..END sequence exactly like C
/// `dmu_recv_begin` / `receive_read_payload_and_next_header`.
///
/// `next_record()` returns `Ok(None)` on a **clean EOF after
/// `DRR_END`** — the only legal termination.
pub struct StreamReader<Io: FdIo> {
    io: Io,
    fd: u64,
    /// Running fletcher-4 state (C `drc_cksum`).
    state: [u64; 4],
    phase: Phase,
}

impl<Io: FdIo> StreamReader<Io> {
    /// Construct the reader over `fd` of `io` (zero initial state, like a
    /// fresh C `dmu_recv_cookie_t`).
    #[must_use]
    pub fn new(io: Io, fd: u64) -> Self {
        Self {
            io,
            fd,
            state: [0u64; 4],
            phase: Phase::Start,
        }
    }

    /// Consume the reader, returning the I/O backend.
    #[must_use]
    pub fn into_inner(self) -> Io {
        self.io
    }

    /// Read the next record (header + payload), verifying:
    ///
    /// * the sequence phase (BEGIN first, no second BEGIN, nothing after
    ///   END, BEGIN magic, non-compound);
    /// * the record type (`< DRR_NUMTYPES`);
    /// * the stored union-tail checksum against the running state
    ///   (all-zero tails — pre-2.0 streams — skip the check, as does
    ///   `DRR_BEGIN`'s tail, which aliases `drr_toname`);
    /// * for `DRR_END`, that `drr_end.drr_checksum` equals the state
    ///   before the END header (C `drc_prev_cksum`).
    ///
    /// The payload is read in full before the record is returned (C
    /// stores it on the record argument).
    ///
    /// # Errors
    ///
    /// * [`StreamError::Io`] — a backend failure;
    /// * [`StreamError::TruncatedStream`] — EOF before a full header or
    ///   payload (or before `DRR_END` at all);
    /// * [`StreamError::UnknownRecordType(t)]` — `drr_type >=
    ///   DRR_NUMTYPES`;
    /// * [`StreamError::ChecksumMismatch`] — a stored checksum does not
    ///   match (C `ECKSUM`);
    /// * [`StreamError::InvalidRecordSequence`] — a sequence violation
    ///   (C `EINVAL`).
    pub fn next_record(&mut self) -> Result<Option<RecvRecord>, StreamError> {
        // C `drc_prev_cksum`: the state *before* this record's header —
        // what `drr_end.drr_checksum` must equal for `DRR_END`.
        let prev_cksum = self.state;

        if self.phase == Phase::Ended {
            // A record after `DRR_END` violates the one-BEGIN..END-group
            // contract; only a clean EOF is legal here.
            let mut peek = [0u8; 1];
            let n = self.io.read(self.fd, &mut peek).map_err(StreamError::Io)?;
            if n == 0 {
                return Ok(None);
            }
            return Err(StreamError::InvalidRecordSequence);
        }

        // Read the 312-byte header (C `receive_read` of the header).
        let mut hdr = [0u8; DmuReplayRecord::SIZE];
        let n = self
            .io
            .read_exact(self.fd, &mut hdr)
            .map_err(StreamError::Io)?;
        if n < DmuReplayRecord::SIZE {
            // EOF or a partial header: the stream ended before
            // `DRR_END` (C `receive_read` short-read error).
            return Err(StreamError::TruncatedStream);
        }

        let header = DmuReplayRecord::from_bytes(&hdr);

        // Sequence checks (C `dmu_recv_begin` / `dmu_recv_begin_check` /
        // `receive_read_payload_and_next_header`).
        match self.phase {
            Phase::Start => {
                if header.drr_type != DRR_BEGIN {
                    return Err(StreamError::InvalidRecordSequence);
                }
                let b = header.as_drr_begin();
                if b.drr_magic != DMU_BACKUP_MAGIC {
                    return Err(StreamError::InvalidRecordSequence);
                }
                if dmu_get_stream_hdrtype(b.drr_versioninfo) == DMU_COMPOUNDSTREAM {
                    return Err(StreamError::InvalidRecordSequence);
                }
                self.phase = Phase::Body;
            }
            Phase::Body => {
                if header.drr_type >= DRR_NUMTYPES {
                    return Err(StreamError::UnknownRecordType(header.drr_type));
                }
                // C: "drr_type == DRR_BEGIN → EINVAL" (a second BEGIN).
                if header.drr_type == DRR_BEGIN {
                    return Err(StreamError::InvalidRecordSequence);
                }
            }
            Phase::Ended => {
                // A record arriving after the stream has ended is a malformed
                // record sequence (truncated / corrupt stream); C returns
                // EINVAL. Return the error instead of panicking — a panic in
                // kernel context is a kernel oops.
                return Err(StreamError::InvalidRecordSequence);
            }
        }

        // Cumulative checksum (C `receive_read_payload_and_next_header`):
        // extend over the 280-byte head; if the stored tail is non-zero it
        // must equal the running state (all-zero tail → skip, as in C —
        // and `DRR_BEGIN` is never verified, its tail aliasing
        // `drr_toname`); then fold the tail's 32 bytes into the state.
        fletcher4_accumulate(
            &mut self.state,
            &hdr[..DmuReplayRecord::CHECKSUM_ABS_OFFSET],
        );
        let stored = header.as_drr_checksum();
        if header.drr_type != DRR_BEGIN && !stored.is_zero() && stored.zc_word != self.state {
            return Err(StreamError::ChecksumMismatch);
        }
        fletcher4_accumulate(
            &mut self.state,
            &hdr[DmuReplayRecord::CHECKSUM_ABS_OFFSET..],
        );

        // The payload (C `receive_read_record`): sized from the record
        // type. `drr_payloadlen` is only valid for `DRR_BEGIN` — the C
        // sender leaves it zero for every other record, and a wrong size
        // here desyncs the entire stream.
        let payload_len = match record_payload_size(&header) {
            Some(n) => n as usize,
            // C `receive_read_record` `default:` → EINVAL (e.g. a
            // `DRR_WRITE_BYREF`, removed upstream).
            None => return Err(StreamError::InvalidRecordSequence),
        };
        let payload = if payload_len == 0 {
            Vec::new()
        } else {
            let mut payload: Vec<u8> = Vec::new();
            payload.resize(payload_len, 0);
            let n = self
                .io
                .read_exact(self.fd, &mut payload)
                .map_err(StreamError::Io)?;
            if n < payload_len {
                // EOF in the middle of the payload.
                return Err(StreamError::TruncatedStream);
            }
            fletcher4_accumulate(&mut self.state, &payload);
            payload
        };

        // `DRR_END`: `drr_end.drr_checksum` must equal the state before
        // the END header (C `drc_prev_cksum` check → `ECKSUM`).
        if header.drr_type == DRR_END {
            let e = header.as_drr_end();
            if e.drr_checksum.zc_word != prev_cksum {
                return Err(StreamError::ChecksumMismatch);
            }
            self.phase = Phase::Ended;
        }

        Ok(Some(RecvRecord { header, payload }))
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_core::cabi::{DdtKey, DRR_OBJECT, DRR_WRITE, MAXNAMELEN};
    use oxidefs_kernel::fdio::{Limiting, MemFdIo};

    const FD: u64 = 7;

    /// A BEGIN record: magic, plain (non-compound) header type, a short
    /// dataset name.
    fn test_begin() -> DrrBegin {
        let mut drr_toname = [0i8; MAXNAMELEN];
        for (i, c) in b"tank/stream".iter().enumerate() {
            drr_toname[i] = *c as i8;
        }
        DrrBegin {
            drr_magic: DMU_BACKUP_MAGIC,
            drr_versioninfo: 0,
            drr_creation_time: 0,
            drr_type: 0,
            drr_flags: 0,
            drr_toguid: 1,
            drr_fromguid: 0,
            drr_toname,
        }
    }

    fn test_object() -> DrrObject {
        DrrObject {
            drr_object: 10,
            drr_type: 0,
            drr_bonustype: 0,
            drr_blksz: 4096,
            drr_bonuslen: 16,
            drr_checksumtype: 7,
            drr_compress: 0,
            drr_dn_slots: 7,
            drr_flags: 0,
            drr_raw_bonuslen: 0,
            drr_toguid: 1,
            drr_indblkshift: 0,
            drr_nlevels: 0,
            drr_nblkptr: 0,
            drr_pad: [0u8; 5],
            drr_maxblkid: 0,
        }
    }

    fn test_write() -> DrrWrite {
        DrrWrite {
            drr_object: 10,
            drr_type: 0,
            drr_pad: 0,
            drr_offset: 0,
            drr_logical_size: 8,
            drr_toguid: 1,
            drr_checksumtype: 7,
            drr_flags: 0,
            drr_compressiontype: 0,
            drr_pad2: [0u8; 5],
            drr_key: DdtKey {
                ddk_cksum: ZioCksum::zero(),
                ddk_prop: 0,
            },
            drr_compressed_size: 0,
            drr_salt: [0u8; 8],
            drr_iv: [0u8; 12],
            drr_mac: [0u8; 16],
        }
    }

    fn test_freeobjects() -> DrrFreeobjects {
        DrrFreeobjects {
            drr_firstobj: 100,
            drr_numobjs: 10,
            drr_toguid: 1,
        }
    }

    fn test_end() -> DrrEnd {
        DrrEnd {
            drr_checksum: ZioCksum::zero(),
            drr_toguid: 1,
        }
    }

    /// The standard test stream: BEGIN, OBJECT (16 B bonus), WRITE (8 B),
    /// END.
    fn build_wire() -> Vec<u8> {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        w.write_begin(&test_begin(), &[]).expect("BEGIN");
        w.write_object(&test_object(), &[0xABu8; 16])
            .expect("OBJECT");
        w.write_write(&test_write(), &[1, 2, 3, 4, 5, 6, 7, 8])
            .expect("WRITE");
        w.write_end(&test_end()).expect("END");
        w.into_inner().written(FD)
    }

    /// Read a complete `BEGIN, OBJECT, WRITE, END` stream from `rio`.
    fn read_all(rio: MemFdIo) -> Vec<RecvRecord> {
        let mut r = StreamReader::new(rio, FD);
        let mut recs = Vec::new();
        while let Some(rec) = r.next_record().expect("valid stream") {
            recs.push(rec);
        }
        assert_eq!(r.next_record(), Ok(None), "clean EOF after END");
        recs
    }

    fn assert_standard_stream(recs: &[RecvRecord]) {
        assert_eq!(recs.len(), 4, "BEGIN, OBJECT, WRITE, END");
        assert_eq!(recs[0].header.drr_type, DRR_BEGIN);
        assert_eq!(recs[0].header.as_drr_begin(), test_begin());
        assert!(recs[0].payload.is_empty());
        assert_eq!(recs[1].header.drr_type, DRR_OBJECT);
        assert_eq!(recs[1].header.as_drr_object(), test_object());
        assert_eq!(recs[1].header.drr_payloadlen, 16);
        assert_eq!(recs[1].payload, vec![0xABu8; 16]);
        assert_eq!(recs[2].header.drr_type, DRR_WRITE);
        assert_eq!(recs[2].header.as_drr_write(), test_write());
        assert_eq!(recs[2].header.drr_payloadlen, 8);
        assert_eq!(recs[2].payload, vec![1u8, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(recs[3].header.drr_type, DRR_END);
        assert!(recs[3].payload.is_empty());
    }

    // ── happy paths ──

    #[test]
    fn full_roundtrip() {
        let rio = MemFdIo::new();
        rio.register(FD, build_wire());
        assert_standard_stream(&read_all(rio));
    }

    #[test]
    fn byte_at_a_time() {
        // `Limiting` caps each primitive read at 1 byte: forces the
        // exact-read/write loops to run the full stream.
        let rio = MemFdIo::new();
        rio.register(FD, build_wire());
        let lim = Limiting { inner: rio, cap: 1 };
        let mut r = StreamReader::new(lim, FD);
        let mut recs = Vec::new();
        while let Some(rec) = r.next_record().expect("valid stream") {
            recs.push(rec);
        }
        assert_eq!(r.next_record(), Ok(None), "clean EOF after END");
        assert_standard_stream(&recs);
    }

    /// C invariant: each non-BEGIN record's stored tail is the
    /// fletcher-4 of **everything before the tail**, and
    /// `drr_end.drr_checksum` is the fletcher-4 of everything before the
    /// END header.
    #[test]
    fn cumulative_checksum_property() {
        use crate::chksum::fletcher4_compute;

        let wire = build_wire();
        let mut off = 0usize;
        let mut i = 0u32;
        while off + DmuReplayRecord::SIZE <= wire.len() {
            let rec = DmuReplayRecord::from_bytes(
                wire[off..off + DmuReplayRecord::SIZE].try_into().unwrap(),
            );
            if rec.drr_type != DRR_BEGIN {
                let expect = fletcher4_compute(&wire[..off + DmuReplayRecord::CHECKSUM_ABS_OFFSET]);
                assert_eq!(
                    rec.as_drr_checksum().zc_word,
                    expect.as_words(),
                    "record {i} tail must cover everything before it"
                );
            }
            if rec.drr_type == DRR_END {
                let expect = fletcher4_compute(&wire[..off]);
                assert_eq!(
                    rec.as_drr_end().drr_checksum.zc_word,
                    expect.as_words(),
                    "drr_end.drr_checksum must cover everything before the END header"
                );
            }
            off += DmuReplayRecord::SIZE + rec.drr_payloadlen as usize;
            i += 1;
        }
        assert_eq!(off, wire.len(), "wire must be exactly the records");
    }

    #[test]
    fn begin_tail_is_all_zero() {
        let wire = build_wire();
        let rec = DmuReplayRecord::from_bytes(wire[..DmuReplayRecord::SIZE].try_into().unwrap());
        assert_eq!(rec.drr_type, DRR_BEGIN);
        assert!(
            rec.as_drr_checksum().is_zero(),
            "DRR_BEGIN's union tail must be all zero (C dump_record)"
        );
    }

    #[test]
    fn end_checksum_is_set_from_state() {
        // `write_end` overwrites `drr_end.drr_checksum` with the state
        // after the last payload (C `dmu_send_finish`).
        use crate::chksum::fletcher4_compute;

        let wire = build_wire();
        let end_off = wire.len() - DmuReplayRecord::SIZE;
        let rec = DmuReplayRecord::from_bytes(wire[end_off..].try_into().unwrap());
        assert_eq!(
            rec.as_drr_end().drr_checksum.zc_word,
            fletcher4_compute(&wire[..end_off]).as_words()
        );
    }

    // ── C parity: `drr_payloadlen` is zero for non-BEGIN records ──

    /// Zero `drr_payloadlen` (header offset 4) at the given header
    /// offsets, then recompute the stored checksum tails — the C sender
    /// (`dmu_send.c` `dump_record`) never sets the field for non-BEGIN
    /// records, and a fresh full send's BEGIN has an empty nvlist. The
    /// field lies in the leading 280 bytes that every later record's tail
    /// covers, so zero-then-recompute (in stream order) reproduces the C
    /// forward pass exactly.
    fn zero_payloadlen(wire: &mut [u8], header_offsets: &[usize]) {
        use crate::chksum::fletcher4_compute;

        for &off in header_offsets {
            wire[off + 4..off + 8].copy_from_slice(&[0u8; 4]);
        }

        let store = |wire: &mut [u8], pos: usize, words: [u64; 4]| {
            for i in 0..4usize {
                wire[pos + i * 8..pos + i * 8 + 8].copy_from_slice(&words[i].to_ne_bytes());
            }
        };

        for &off in header_offsets {
            if wire[off] as u32 == DRR_END {
                // `drr_end.drr_checksum`: everything before the END header.
                let ck = fletcher4_compute(&wire[..off]);
                store(wire, off + 8, ck.as_words());
            }
            if wire[off] as u32 != DRR_BEGIN {
                // The stored tail: everything before the tail itself.
                let tail = fletcher4_compute(&wire[..off + DmuReplayRecord::CHECKSUM_ABS_OFFSET]);
                store(
                    wire,
                    off + DmuReplayRecord::CHECKSUM_ABS_OFFSET,
                    tail.as_words(),
                );
            }
        }
    }

    #[test]
    fn c_sender_leaves_payloadlen_zero() {
        // The C sender leaves `drr_payloadlen == 0` on every record:
        // the reader must size each payload from the record type (C
        // `receive_read_record`), or it desyncs the stream at the first
        // `DRR_WRITE`.
        let mut wire = build_wire(); // BEGIN, OBJECT (16 B), WRITE (8 B), END
        zero_payloadlen(
            &mut wire,
            &[
                0usize,                         // BEGIN
                DmuReplayRecord::SIZE,          // OBJECT
                2 * DmuReplayRecord::SIZE + 16, // WRITE
                3 * DmuReplayRecord::SIZE + 24, // END
            ],
        );
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let recs = read_all(rio);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[1].header.drr_payloadlen, 0, "wire carries zero");
        assert_eq!(
            recs[1].payload,
            vec![0xABu8; 16],
            "OBJECT bonus sized from the record type"
        );
        assert_eq!(recs[2].header.drr_payloadlen, 0, "wire carries zero");
        assert_eq!(
            recs[2].payload,
            vec![1u8, 2, 3, 4, 5, 6, 7, 8],
            "WRITE data sized from the record type"
        );
    }

    #[test]
    fn c_sender_x01_sa_bonus_and_write() {
        // The X01 shape: a C ZPL znode (bonustype `DMU_OT_SA`, bonuslen
        // 176) followed by its data write (lsize 1024) — the records
        // that failed with `invalid argument` while payloads were sized
        // from `drr_payloadlen`.
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut o = test_object();
        o.drr_bonustype = 44; // DMU_OT_SA
        o.drr_bonuslen = 176;
        let bonus: Vec<u8> = (0..176u16).map(|i| (i % 251) as u8).collect();
        let mut wrec = test_write();
        wrec.drr_logical_size = 1024;
        let data: Vec<u8> = (0..1024u16).map(|i| (i % 251) as u8).collect();
        let mut w = StreamWriter::new(io, FD);
        w.write_begin(&test_begin(), &[]).expect("BEGIN");
        w.write_object(&o, &bonus).expect("OBJECT");
        w.write_write(&wrec, &data).expect("WRITE");
        w.write_end(&test_end()).expect("END");
        let mut wire = w.into_inner().written(FD);
        zero_payloadlen(
            &mut wire,
            &[
                0usize,                                                         // BEGIN
                DmuReplayRecord::SIZE,                                          // OBJECT
                DmuReplayRecord::SIZE + 176 + DmuReplayRecord::SIZE,            // WRITE
                DmuReplayRecord::SIZE + 176 + 2 * DmuReplayRecord::SIZE + 1024, // END
            ],
        );
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let recs = read_all(rio);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[1].header.as_drr_object(), o);
        assert_eq!(recs[1].payload, bonus, "176-byte SA bonus intact");
        assert_eq!(recs[2].header.as_drr_write(), wrec);
        assert_eq!(recs[2].payload, data, "1024-byte write intact");
        // `read_all` also consumed through `DRR_END` — verifying the END
        // checksum against the running state folded over the correctly
        // sized payloads — and then saw a clean EOF.
    }

    // ── checksum failures ──

    #[test]
    fn corrupted_tail_is_mismatch() {
        let mut wire = build_wire();
        // The OBJECT record's stored tail: 312 (BEGIN) + 280.
        wire[312 + DmuReplayRecord::CHECKSUM_ABS_OFFSET] ^= 0xFF;
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN reads fine");
        assert_eq!(r.next_record(), Err(StreamError::ChecksumMismatch));
    }

    #[test]
    fn corrupted_payload_is_mismatch() {
        let mut wire = build_wire();
        // The WRITE payload: 2*312 + 16 (OBJECT bonus) + 312 (WRITE head).
        let write_payload = 2 * DmuReplayRecord::SIZE + 16 + DmuReplayRecord::SIZE;
        wire[write_payload] ^= 0xFF;
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        r.next_record().expect("OBJECT");
        r.next_record()
            .expect("WRITE (the payload itself is returned as-is)");
        // The shifted state now fails the END record's stored tail.
        assert_eq!(r.next_record(), Err(StreamError::ChecksumMismatch));
    }

    #[test]
    fn bad_end_checksum_is_mismatch() {
        // Corrupt `drr_end.drr_checksum` (union head, absolute offset
        // 8), then **recompute the stored tail** so the generic tail
        // check passes — isolating C's `drc_prev_cksum` check.
        use crate::chksum::fletcher4_compute;

        let mut wire = build_wire();
        let end_off = wire.len() - DmuReplayRecord::SIZE;
        wire[end_off + 8] ^= 0xFF;
        let tail = fletcher4_compute(&wire[..end_off + DmuReplayRecord::CHECKSUM_ABS_OFFSET]);
        let words = tail.as_words();
        let mut bytes = [0u8; 32];
        for i in 0..4usize {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&words[i].to_ne_bytes());
        }
        wire[end_off + DmuReplayRecord::CHECKSUM_ABS_OFFSET..end_off + DmuReplayRecord::SIZE]
            .copy_from_slice(&bytes);

        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        r.next_record()
            .expect("OBJECT (tail check passes — tail recomputed)");
        r.next_record().expect("WRITE");
        assert_eq!(r.next_record(), Err(StreamError::ChecksumMismatch));
    }

    // ── truncation ──

    #[test]
    fn eof_mid_header_is_truncated() {
        let wire = build_wire();
        // The WRITE header starts at 2*312 + 16; cut 100 bytes into it.
        let rio = MemFdIo::new();
        rio.register(FD, wire[..2 * DmuReplayRecord::SIZE + 16 + 100].to_vec());
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        r.next_record().expect("OBJECT");
        assert_eq!(r.next_record(), Err(StreamError::TruncatedStream));
    }

    #[test]
    fn eof_mid_payload_is_truncated() {
        let wire = build_wire();
        // The OBJECT payload spans 312+312 .. 312+312+16; cut it at 5.
        let rio = MemFdIo::new();
        rio.register(FD, wire[..2 * DmuReplayRecord::SIZE + 5].to_vec());
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        assert_eq!(r.next_record(), Err(StreamError::TruncatedStream));
    }

    #[test]
    fn eof_before_end_is_truncated() {
        // A clean EOF with no END record at all.
        let wire = build_wire();
        let rio = MemFdIo::new();
        rio.register(FD, wire[..2 * DmuReplayRecord::SIZE + 16].to_vec());
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        r.next_record().expect("OBJECT");
        assert_eq!(r.next_record(), Err(StreamError::TruncatedStream));
    }

    // ── sequence violations ──

    #[test]
    fn first_record_must_be_begin() {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        w.write_object(&test_object(), &[0xABu8; 16])
            .expect("codec allows it");
        let rio = MemFdIo::new();
        rio.register(FD, w.into_inner().written(FD));
        let mut r = StreamReader::new(rio, FD);
        assert_eq!(r.next_record(), Err(StreamError::InvalidRecordSequence));
    }

    #[test]
    fn second_begin_is_rejected() {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        w.write_begin(&test_begin(), &[]).expect("first BEGIN");
        w.write_begin(&test_begin(), &[]).expect("codec allows it");
        let rio = MemFdIo::new();
        rio.register(FD, w.into_inner().written(FD));
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("first BEGIN reads fine");
        assert_eq!(r.next_record(), Err(StreamError::InvalidRecordSequence));
    }

    #[test]
    fn record_after_end_is_rejected() {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        w.write_begin(&test_begin(), &[]).expect("BEGIN");
        w.write_end(&test_end()).expect("END");
        w.write_freeobjects(&test_freeobjects())
            .expect("codec allows it");
        let rio = MemFdIo::new();
        rio.register(FD, w.into_inner().written(FD));
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        r.next_record().expect("END");
        assert_eq!(r.next_record(), Err(StreamError::InvalidRecordSequence));
    }

    #[test]
    fn bad_begin_magic_is_rejected() {
        let mut wire = build_wire();
        // drr_magic is the first union field: record-absolute offset 8.
        wire[8..16].copy_from_slice(&0u64.to_le_bytes()); // drr_magic == 0
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        assert_eq!(r.next_record(), Err(StreamError::InvalidRecordSequence));
    }

    #[test]
    fn compound_stream_is_rejected() {
        let mut wire = build_wire();
        // drr_versioninfo (record-absolute offset 16): low 2 bits =
        // DMU_COMPOUNDSTREAM (C `dmu_recv_begin_check` → `EINVAL`).
        wire[16..24].copy_from_slice(&DMU_COMPOUNDSTREAM.to_le_bytes());
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        assert_eq!(r.next_record(), Err(StreamError::InvalidRecordSequence));
    }

    #[test]
    fn unknown_record_type() {
        // A hand-crafted record with an unknown type (the reader rejects
        // the type before any checksum processing, so zero tail is fine).
        let wire = {
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let mut w = StreamWriter::new(io, FD);
            w.write_begin(&test_begin(), &[]).expect("BEGIN");
            let mut wire = w.into_inner().written(FD);
            let mut rec = [0u8; DmuReplayRecord::SIZE];
            rec[..4].copy_from_slice(&99u32.to_le_bytes());
            wire.extend_from_slice(&rec);
            wire
        };
        let rio = MemFdIo::new();
        rio.register(FD, wire);
        let mut r = StreamReader::new(rio, FD);
        r.next_record().expect("BEGIN");
        assert_eq!(r.next_record(), Err(StreamError::UnknownRecordType(99)));
    }

    #[test]
    fn error_display_smoke() {
        assert_eq!(
            StreamError::Io(FdIoError::Canceled).to_string(),
            "stream I/O error: operation canceled"
        );
        assert_eq!(
            StreamError::UnknownRecordType(99).to_string(),
            "unknown record type 99"
        );
        assert!(!StreamError::TruncatedStream.to_string().is_empty());
        assert!(!StreamError::ChecksumMismatch.to_string().is_empty());
        assert!(!StreamError::InvalidRecordSequence.to_string().is_empty());
    }
}
