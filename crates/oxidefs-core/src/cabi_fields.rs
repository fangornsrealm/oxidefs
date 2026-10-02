//! Stable `ZfsCmd` field-id table + the request/response **record envelope**
//! for the `ioctl(2)` C-ABI boundary.
//!
//! # Why this exists (70_PLAN §4 / §7.1)
//!
//! The only thing that crosses the user/kernel boundary is a single
//! `ioctl(fd, ZFS_IOC_*, &zc)` where `zc` is a `cabi::ZfsCmd`. The
//! user-space *record* of that call — the exact **request bytes** the kernel
//! reads and the exact **response bytes** it writes — is what makes the
//! in-kernel functionality unit-testable in user space (L1, against a
//! deterministic fake oracle) and replayable against the *real* kernel
//! module (L2, kernel as oracle).
//!
//! Two properties the record must have:
//!
//! 1. **Stable field identity.** The `(field_id, value)` scalar list in the
//!    envelope keys each scalar by a **stable id** (a [`FieldId`]), *not* by
//!    the `ZfsCmd` field pointer / offset. That means the record survives a
//!    re-ordering of `ZfsCmd` fields: the *logical* mapping is pinned here,
//!    and any physical drift is caught by the `offset_of!` asserts in
//!    `cabi.rs` (§5.4), not silently by the codec.
//! 2. **Canonical, versioned, CRC-checked encoding.** The wire form is
//!    fixed little-endian with explicit lengths and a trailing CRC-32 (IEEE,
//!    the zlib polynomial — endian-stable) over every preceding byte, so two
//!    producers emit identical bytes and any truncation/corruption is
//!    rejected at decode.
//!
//! # The two envelopes
//!
//! * [`RequestRecord`] — §4.1: `cmd_num` + `zc_name` + the request payload
//!   (`src` bytes) + the scalar in-fields, then `request_crc32`.
//! * [`ResponseRecord`] — §4.2: `cmd_num` + `errno` (the authoritative
//!   result, from `zc_cookie`) + the response payload (`dst` bytes) + the
//!   scalar out-fields, then `response_crc32`.
//!
//! The `src`/`dst` payloads are opaque byte blobs to the envelope: in the
//! MVP wire they are the JSON payloads the `dispatch_control` handlers speak;
//! against the real C kernel module they are the packed nvlist
//! (`Nvlist::pack()` / `pack_xdr()`). The envelope does not care — it is the
//! single source of truth for "which bytes cross the boundary".

use alloc::string::String;
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────
// Envelope constants
// ─────────────────────────────────────────────────────────────────────

/// Magic number that identifies a record envelope: `"OSR"` + `'R'` =
/// OxideFS Record. Pinned by 70_PLAN §4.1.
pub const RECORD_MAGIC: u32 = 0x4F_46_53_52;

/// Envelope format version (currently the only one). Bumping this is a
/// breaking change and must be paired with a migration note.
pub const RECORD_VERSION: u16 = 1;

/// `flags` bit 0: the payload blob is XDR-encoded (else native / JSON).
pub const FLAG_XDR: u16 = 0x0001;

/// Maximum `zc_name` length recorded in a [`RequestRecord`] (70_PLAN §4.1
/// pins `name_len` to a single byte, ≤ 255). Pool / dataset names are bounded
/// by `MAXNAMELEN` (256) in practice, so this never truncates a real name.
pub const MAX_RECORD_NAME_LEN: usize = 255;

// ─────────────────────────────────────────────────────────────────────
// FieldId — stable scalar identity
// ─────────────────────────────────────────────────────────────────────

/// A stable identity for a scalar field of `cabi::ZfsCmd`.
///
/// Discriminants are assigned **in `ZfsCmd` declaration order** (70_PLAN
/// §7.1) and are part of the record format: a `FieldId` never changes value
/// for a given logical field, so a re-order of the struct fields does not
/// change the recorded bytes. The *physical* offset of each field is pinned
/// separately by the `offset_of!` asserts in `cabi.rs`, which is what turns a
/// re-order (or a width change) into a compile/test failure rather than a
/// silent wire mismatch.
///
/// Fields that are `char[]` buffers (`zc_name`, `zc_value`, `zc_string`,
/// `dds_origin`, `drr_toname`, …) are **not** scalar ids: they travel as the
/// envelope `name` / payload blobs, or are covered by the offset asserts.
/// The `zc_inject_record` union is fault-injection-only (not part of the MVP
/// request/response) and is likewise excluded here; its layout is still
/// covered by the `cabi.rs` size asserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u16)]
pub enum FieldId {
    // ── top-level `ZfsCmd` scalars (declaration order) ────────────
    /// `zc_nvlist_src` — packed src nvlist buffer address.
    ZcNvlistSrc = 0,
    /// `zc_nvlist_src_size` — size of the src nvlist buffer.
    ZcNvlistSrcSize = 1,
    /// `zc_nvlist_dst` — packed dst nvlist buffer address.
    ZcNvlistDst = 2,
    /// `zc_nvlist_dst_size` — size of the dst nvlist buffer.
    ZcNvlistDstSize = 3,
    /// `zc_nvlist_dst_filled` — whether the kernel filled the dst nvlist.
    ZcNvlistDstFilled = 4,
    /// `zc_history` — history buffer address.
    ZcHistory = 5,
    /// `zc_guid` — dataset/pool GUID.
    ZcGuid = 6,
    /// `zc_nvlist_conf` — packed conf nvlist buffer address.
    ZcNvlistConf = 7,
    /// `zc_nvlist_conf_size` — size of the conf nvlist buffer.
    ZcNvlistConfSize = 8,
    /// `zc_cookie` — real errno on success; zap cursor for iteration.
    ZcCookie = 9,
    /// `zc_objset_type` — object-set type.
    ZcObjsetType = 10,
    /// `zc_perm_action` — permission action.
    ZcPermAction = 11,
    /// `zc_history_len` — history length.
    ZcHistoryLen = 12,
    /// `zc_history_offset` — history offset.
    ZcHistoryOffset = 13,
    /// `zc_obj` — object id.
    ZcObj = 14,
    /// `zc_iflags` — internal flags.
    ZcIfFlags = 15,
    /// `zc_cleanup_fd` — cleanup file descriptor.
    ZcCleanupFd = 16,
    /// `zc_simple` — simple mode flag (0/1).
    ZcSimple = 17,
    /// `zc_sendobj` — send object id.
    ZcSendobj = 18,
    /// `zc_fromobj` — from object id.
    ZcFromobj = 19,
    /// `zc_createtxg` — create TXG.
    ZcCreatetxg = 20,
    /// `zc_zoneid` — zone id.
    ZcZoneid = 21,

    // ── `zc_share` (ZfsShare) ──────────────────────────────────────
    /// `zc_share.z_exportdata`.
    ZcShareExportdata = 22,
    /// `zc_share.z_sharedata`.
    ZcShareSharedata = 23,
    /// `zc_share.z_sharetype`.
    ZcShareSharetype = 24,
    /// `zc_share.z_sharemax`.
    ZcShareSharemax = 25,

    // ── `zc_objset_stats` (DmuObjsetStats) ──────────────────────────
    /// `zc_objset_stats.dds_num_clones`.
    DdsNumClones = 26,
    /// `zc_objset_stats.dds_creation_txg`.
    DdsCreationTxg = 27,
    /// `zc_objset_stats.dds_guid`.
    DdsGuid = 28,
    /// `zc_objset_stats.dds_type`.
    DdsType = 29,
    /// `zc_objset_stats.dds_is_snapshot`.
    DdsIsSnapshot = 30,
    /// `zc_objset_stats.dds_inconsistent`.
    DdsInconsistent = 31,
    /// `zc_objset_stats.dds_redacted`.
    DdsRedacted = 32,
    /// `zc_objset_stats.dds_flags`.
    DdsFlags = 33,

    // ── `zc_begin_record` (DrrBegin) ────────────────────────────────
    /// `zc_begin_record.drr_magic`.
    DrrMagic = 34,
    /// `zc_begin_record.drr_versioninfo`.
    DrrVersioninfo = 35,
    /// `zc_begin_record.drr_creation_time`.
    DrrCreationTime = 36,
    /// `zc_begin_record.drr_type`.
    DrrType = 37,
    /// `zc_begin_record.drr_flags`.
    DrrFlags = 38,
    /// `zc_begin_record.drr_toguid`.
    DrrToguid = 39,
    /// `zc_begin_record.drr_fromguid`.
    DrrFromguid = 40,

    // ── `zc_stat` (ZfsStatC) ────────────────────────────────────────
    /// `zc_stat.zs_gen`.
    ZsGen = 41,
    /// `zc_stat.zs_mode`.
    ZsMode = 42,
    /// `zc_stat.zs_links`.
    ZsLinks = 43,
    /// `zc_stat.zs_ctime[0]`.
    ZsCtimeSec = 44,
    /// `zc_stat.zs_ctime[1]`.
    ZsCtimeNsec = 45,
}

impl FieldId {
    /// Every [`FieldId`] variant, in discriminant order.
    pub const ALL: [FieldId; 46] = [
        Self::ZcNvlistSrc,
        Self::ZcNvlistSrcSize,
        Self::ZcNvlistDst,
        Self::ZcNvlistDstSize,
        Self::ZcNvlistDstFilled,
        Self::ZcHistory,
        Self::ZcGuid,
        Self::ZcNvlistConf,
        Self::ZcNvlistConfSize,
        Self::ZcCookie,
        Self::ZcObjsetType,
        Self::ZcPermAction,
        Self::ZcHistoryLen,
        Self::ZcHistoryOffset,
        Self::ZcObj,
        Self::ZcIfFlags,
        Self::ZcCleanupFd,
        Self::ZcSimple,
        Self::ZcSendobj,
        Self::ZcFromobj,
        Self::ZcCreatetxg,
        Self::ZcZoneid,
        Self::ZcShareExportdata,
        Self::ZcShareSharedata,
        Self::ZcShareSharetype,
        Self::ZcShareSharemax,
        Self::DdsNumClones,
        Self::DdsCreationTxg,
        Self::DdsGuid,
        Self::DdsType,
        Self::DdsIsSnapshot,
        Self::DdsInconsistent,
        Self::DdsRedacted,
        Self::DdsFlags,
        Self::DrrMagic,
        Self::DrrVersioninfo,
        Self::DrrCreationTime,
        Self::DrrType,
        Self::DrrFlags,
        Self::DrrToguid,
        Self::DrrFromguid,
        Self::ZsGen,
        Self::ZsMode,
        Self::ZsLinks,
        Self::ZsCtimeSec,
        Self::ZsCtimeNsec,
    ];

    /// The stable `u16` discriminant (the `field_id` written into the
    /// record).
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Construct a [`FieldId`] from its stable `u16` discriminant.
    ///
    /// Returns `None` for any value outside the table (70_PLAN §4.1: an
    /// unknown `field_id` is a decode error, not a silent skip).
    #[must_use]
    pub const fn from_u16(v: u16) -> Option<Self> {
        // `Self::ALL` is discriminant-sorted (0..=45), so a linear const scan
        // is well-defined and avoids a `match` table in the no_std build.
        let mut i = 0usize;
        while i < Self::ALL.len() {
            if Self::ALL[i].as_u16() == v {
                return Some(Self::ALL[i]);
            }
            i += 1;
        }
        None
    }

    /// The C field name this id models (for readable diffs).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ZcNvlistSrc => "zc_nvlist_src",
            Self::ZcNvlistSrcSize => "zc_nvlist_src_size",
            Self::ZcNvlistDst => "zc_nvlist_dst",
            Self::ZcNvlistDstSize => "zc_nvlist_dst_size",
            Self::ZcNvlistDstFilled => "zc_nvlist_dst_filled",
            Self::ZcHistory => "zc_history",
            Self::ZcGuid => "zc_guid",
            Self::ZcNvlistConf => "zc_nvlist_conf",
            Self::ZcNvlistConfSize => "zc_nvlist_conf_size",
            Self::ZcCookie => "zc_cookie",
            Self::ZcObjsetType => "zc_objset_type",
            Self::ZcPermAction => "zc_perm_action",
            Self::ZcHistoryLen => "zc_history_len",
            Self::ZcHistoryOffset => "zc_history_offset",
            Self::ZcObj => "zc_obj",
            Self::ZcIfFlags => "zc_iflags",
            Self::ZcCleanupFd => "zc_cleanup_fd",
            Self::ZcSimple => "zc_simple",
            Self::ZcSendobj => "zc_sendobj",
            Self::ZcFromobj => "zc_fromobj",
            Self::ZcCreatetxg => "zc_createtxg",
            Self::ZcZoneid => "zc_zoneid",
            Self::ZcShareExportdata => "zc_share.z_exportdata",
            Self::ZcShareSharedata => "zc_share.z_sharedata",
            Self::ZcShareSharetype => "zc_share.z_sharetype",
            Self::ZcShareSharemax => "zc_share.z_sharemax",
            Self::DdsNumClones => "zc_objset_stats.dds_num_clones",
            Self::DdsCreationTxg => "zc_objset_stats.dds_creation_txg",
            Self::DdsGuid => "zc_objset_stats.dds_guid",
            Self::DdsType => "zc_objset_stats.dds_type",
            Self::DdsIsSnapshot => "zc_objset_stats.dds_is_snapshot",
            Self::DdsInconsistent => "zc_objset_stats.dds_inconsistent",
            Self::DdsRedacted => "zc_objset_stats.dds_redacted",
            Self::DdsFlags => "zc_objset_stats.dds_flags",
            Self::DrrMagic => "zc_begin_record.drr_magic",
            Self::DrrVersioninfo => "zc_begin_record.drr_versioninfo",
            Self::DrrCreationTime => "zc_begin_record.drr_creation_time",
            Self::DrrType => "zc_begin_record.drr_type",
            Self::DrrFlags => "zc_begin_record.drr_flags",
            Self::DrrToguid => "zc_begin_record.drr_toguid",
            Self::DrrFromguid => "zc_begin_record.drr_fromguid",
            Self::ZsGen => "zc_stat.zs_gen",
            Self::ZsMode => "zc_stat.zs_mode",
            Self::ZsLinks => "zc_stat.zs_links",
            Self::ZsCtimeSec => "zc_stat.zs_ctime[0]",
            Self::ZsCtimeNsec => "zc_stat.zs_ctime[1]",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Scalar (field_id, value) pair
// ─────────────────────────────────────────────────────────────────────

/// A single scalar in/out field of `ZfsCmd`, keyed by a stable [`FieldId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scalar {
    /// The stable field identity.
    pub id: FieldId,
    /// The field value (zero-extended for sub-64-bit C fields).
    pub value: u64,
}

impl Scalar {
    /// Build a scalar.
    #[must_use]
    pub const fn new(id: FieldId, value: u64) -> Self {
        Self { id, value }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors decoding a record envelope.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// The buffer is too short to contain the envelope it claims.
    TooShort,
    /// The magic number is not [`RECORD_MAGIC`].
    BadMagic,
    /// The `version` field is not [`RECORD_VERSION`].
    UnsupportedVersion,
    /// The trailing CRC-32 does not match the computed value.
    BadCrc,
    /// A `field_id` in the scalar list is not a known [`FieldId`].
    UnknownFieldId(u16),
    /// The recorded `name` length exceeds [`MAX_RECORD_NAME_LEN`].
    NameTooLong,
    /// The recorded `name` is not valid UTF-8.
    BadName,
}

impl core::fmt::Display for RecordError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooShort => write!(f, "record buffer too short"),
            Self::BadMagic => write!(f, "bad record magic (expected 0x{RECORD_MAGIC:08x})"),
            Self::UnsupportedVersion => {
                write!(f, "unsupported record version (expected {RECORD_VERSION})")
            }
            Self::BadCrc => write!(f, "record CRC-32 mismatch (truncated or corrupted)"),
            Self::UnknownFieldId(id) => write!(f, "unknown field_id {id}"),
            Self::NameTooLong => {
                write!(f, "recorded name exceeds {MAX_RECORD_NAME_LEN} bytes")
            }
            Self::BadName => write!(f, "recorded name is not valid UTF-8"),
        }
    }
}

impl core::fmt::Debug for RecordError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(self, f)
    }
}

// ─────────────────────────────────────────────────────────────────────
// CRC-32 (IEEE / zlib) — endian-stable
// ─────────────────────────────────────────────────────────────────────

/// Compute the standard CRC-32 (IEEE 802.3, reflected, polynomial
/// `0xEDB8_8320`) — the zlib `crc32` value, which is endian-stable and the
/// canonical checksum for the record envelope (70_PLAN §4.1 `request_crc32`
/// / §4.2 `response_crc32`).
///
/// Table-driven: the table is built once per call (32 u32s) and the data is
/// folded byte-by-byte. Correctness is pinned by the vector in the test
/// module against the known `"123456789"` → `0xCBF4_3926` check value.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    let mut n = 0usize;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ table[idx];
    }
    crc ^ 0xFFFF_FFFF
}

// ─────────────────────────────────────────────────────────────────────
// Little-endian reader / writer (bounds-checked)
// ─────────────────────────────────────────────────────────────────────

/// A bounds-checked little-endian writer.
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
}

/// A bounds-checked little-endian reader.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn need(&self, n: usize) -> Result<(), RecordError> {
        if self.remaining() < n {
            Err(RecordError::TooShort)
        } else {
            Ok(())
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], RecordError> {
        self.need(n)?;
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, RecordError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, RecordError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, RecordError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, RecordError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn i32(&mut self) -> Result<i32, RecordError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

// ─────────────────────────────────────────────────────────────────────
// Shared scalar-list (de)serialization
// ─────────────────────────────────────────────────────────────────────

/// Serialize a scalar list: `u32 n` followed by `n × (u16 field_id, u64
/// value)` (little-endian).
fn write_scalars(w: &mut Writer, scalars: &[Scalar]) {
    w.u32(scalars.len() as u32);
    for s in scalars {
        w.u16(s.id.as_u16());
        w.u64(s.value);
    }
}

/// Deserialize a scalar list. Returns the parsed scalars and advances the
/// reader.
fn read_scalars(r: &mut Reader<'_>) -> Result<Vec<Scalar>, RecordError> {
    let n = r.u32()? as usize;
    let mut out = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        let id = r.u16()?;
        let value = r.u64()?;
        let fid = FieldId::from_u16(id).ok_or(RecordError::UnknownFieldId(id))?;
        out.push(Scalar::new(fid, value));
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────
// RequestRecord (§4.1)
// ─────────────────────────────────────────────────────────────────────

/// The request side of the `ioctl(2)` boundary — the bytes the kernel
/// **reads** from `ZfsCmd` (70_PLAN §4.1).
///
/// Wire layout (little-endian):
/// ```text
/// u32  magic        = 0x4F465352
/// u16  version      = 1
/// u16  flags        (bit0: src is XDR, else native/JSON)
/// u32  cmd_num      (IocCmd::to_u32)
/// u8   name_len     (≤ 255)
/// u8   name[name_len]
/// u32  src_len
/// u8   src[src_len] // request payload (JSON in the MVP wire; nvlist vs C)
/// u32  n_scalars
///   (u16 field_id, u64 value) * n_scalars
/// u32  request_crc32   // over all preceding bytes
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestRecord {
    /// The ioctl command number (`IocCmd::to_u32`).
    pub cmd_num: u32,
    /// `zc_name` (NUL not included; recorded verbatim).
    pub name: String,
    /// `flags` (bit0 = XDR payload).
    pub flags: u16,
    /// The request payload bytes (`zc_nvlist_src` / the CLI JSON payload).
    pub src: Vec<u8>,
    /// The scalar in-fields, keyed by stable [`FieldId`].
    pub scalars: Vec<Scalar>,
}

impl RequestRecord {
    /// Encode this request into its canonical wire form (70_PLAN §4.1).
    ///
    /// # Errors
    ///
    /// [`RecordError::NameTooLong`] if [`Self::name`] exceeds
    /// [`MAX_RECORD_NAME_LEN`].
    pub fn encode(&self) -> Result<Vec<u8>, RecordError> {
        let name_bytes = self.name.as_bytes();
        if name_bytes.len() > MAX_RECORD_NAME_LEN {
            return Err(RecordError::NameTooLong);
        }
        let mut w = Writer::new();
        w.u32(RECORD_MAGIC);
        w.u16(RECORD_VERSION);
        w.u16(self.flags);
        w.u32(self.cmd_num);
        w.u8(name_bytes.len() as u8);
        w.bytes(name_bytes);
        w.u32(self.src.len() as u32);
        w.bytes(&self.src);
        write_scalars(&mut w, &self.scalars);
        let crc = crc32(&w.buf);
        w.u32(crc);
        Ok(w.buf)
    }

    /// Decode a request envelope produced by [`Self::encode`].
    ///
    /// # Errors
    ///
    /// Any [`RecordError`] (bad magic/version, truncation, CRC mismatch,
    /// unknown `field_id`, bad name).
    pub fn decode(buf: &[u8]) -> Result<Self, RecordError> {
        let mut r = Reader::new(buf);
        let magic = r.u32()?;
        if magic != RECORD_MAGIC {
            return Err(RecordError::BadMagic);
        }
        let version = r.u16()?;
        if version != RECORD_VERSION {
            return Err(RecordError::UnsupportedVersion);
        }
        let flags = r.u16()?;
        let cmd_num = r.u32()?;
        let name_len = r.u8()? as usize;
        if name_len > MAX_RECORD_NAME_LEN {
            return Err(RecordError::NameTooLong);
        }
        let name_bytes = r.take(name_len)?;
        let name = core::str::from_utf8(name_bytes).map_err(|_| RecordError::BadName)?;
        let src_len = r.u32()? as usize;
        let src = r.take(src_len)?.to_vec();
        let scalars = read_scalars(&mut r)?;
        let stored_crc = r.u32()?;
        // The CRC covers everything before the final 4 bytes.
        let computed = crc32(&buf[..buf.len() - 4]);
        if stored_crc != computed {
            return Err(RecordError::BadCrc);
        }
        Ok(Self {
            cmd_num,
            name: String::from(name),
            flags,
            src,
            scalars,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// ResponseRecord (§4.2)
// ─────────────────────────────────────────────────────────────────────

/// The response side of the `ioctl(2)` boundary — the bytes the kernel
/// **writes** into `ZfsCmd` (70_PLAN §4.2).
///
/// Wire layout (little-endian):
/// ```text
/// u32  magic        = 0x4F465352
/// u16  version      = 1
/// u16  flags        (bit0: dst is XDR, else native/JSON)
/// u32  cmd_num
/// i32  errno        // from zc_cookie (0 on success) — authoritative
/// u32  dst_len
/// u8   dst[dst_len] // response payload (nvlist vs C; JSON in the MVP wire)
/// u32  n_out_scalars
///   (u16 field_id, u64 value) * n_out_scalars
/// u32  response_crc32
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResponseRecord {
    /// The ioctl command number this response is for.
    pub cmd_num: u32,
    /// `flags` (bit0 = XDR payload).
    pub flags: u16,
    /// The authoritative result: `0` on success, else the positive `errno`
    /// (from `zc_cookie`).
    pub errno: i32,
    /// The response payload bytes (`zc_nvlist_dst` / the handler JSON).
    pub dst: Vec<u8>,
    /// The scalar out-fields, keyed by stable [`FieldId`].
    pub scalars: Vec<Scalar>,
}

impl ResponseRecord {
    /// Encode this response into its canonical wire form (70_PLAN §4.2).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(RECORD_MAGIC);
        w.u16(RECORD_VERSION);
        w.u16(self.flags);
        w.u32(self.cmd_num);
        w.i32(self.errno);
        w.u32(self.dst.len() as u32);
        w.bytes(&self.dst);
        write_scalars(&mut w, &self.scalars);
        let crc = crc32(&w.buf);
        w.u32(crc);
        w.buf
    }

    /// Decode a response envelope produced by [`Self::encode`].
    ///
    /// # Errors
    ///
    /// Any [`RecordError`].
    pub fn decode(buf: &[u8]) -> Result<Self, RecordError> {
        let mut r = Reader::new(buf);
        let magic = r.u32()?;
        if magic != RECORD_MAGIC {
            return Err(RecordError::BadMagic);
        }
        let version = r.u16()?;
        if version != RECORD_VERSION {
            return Err(RecordError::UnsupportedVersion);
        }
        let flags = r.u16()?;
        let cmd_num = r.u32()?;
        let errno = r.i32()?;
        let dst_len = r.u32()? as usize;
        let dst = r.take(dst_len)?.to_vec();
        let scalars = read_scalars(&mut r)?;
        let stored_crc = r.u32()?;
        let computed = crc32(&buf[..buf.len() - 4]);
        if stored_crc != computed {
            return Err(RecordError::BadCrc);
        }
        Ok(Self {
            cmd_num,
            flags,
            errno,
            dst,
            scalars,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    // ── CRC-32 ────────────────────────────────────────────────────

    #[test]
    fn crc32_check_value() {
        // The canonical IEEE/zlib check value.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    // ── FieldId table ─────────────────────────────────────────────

    #[test]
    fn field_id_all_is_dense_and_stable() {
        assert_eq!(FieldId::ALL.len(), 46);
        // Dense: id i has discriminant i.
        for (i, fid) in FieldId::ALL.iter().enumerate() {
            assert_eq!(fid.as_u16() as usize, i, "FieldId::ALL[{i}] not dense");
        }
        // Round-trip every id through from_u16.
        for fid in FieldId::ALL {
            assert_eq!(FieldId::from_u16(fid.as_u16()), Some(fid));
        }
        // Unknown ids are rejected (not skipped).
        assert_eq!(FieldId::from_u16(46), None);
        assert_eq!(FieldId::from_u16(u16::MAX), None);
    }

    #[test]
    fn field_id_names_are_unique_and_nonempty() {
        let names: Vec<&str> = FieldId::ALL.iter().map(|f| f.name()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names.len(), sorted.len(), "duplicate FieldId::name");
        for n in &names {
            assert!(!n.is_empty());
        }
    }

    // ── RequestRecord round-trip ──────────────────────────────────

    #[test]
    fn request_roundtrip() {
        let rec = RequestRecord {
            cmd_num: 0x5a17,
            name: "tank/data".to_string(),
            flags: 0,
            src: br#"{"name":"tank/data","type":"filesystem"}"#.to_vec(),
            scalars: vec![
                Scalar::new(FieldId::ZcCookie, 0),
                Scalar::new(FieldId::ZcObj, 7),
            ],
        };
        let bytes = rec.encode().unwrap();
        let back = RequestRecord::decode(&bytes).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn request_roundtrip_no_scalars_empty_src() {
        let rec = RequestRecord {
            cmd_num: 0x5a04,
            name: String::new(),
            flags: 0,
            src: Vec::new(),
            scalars: Vec::new(),
        };
        let bytes = rec.encode().unwrap();
        assert_eq!(RequestRecord::decode(&bytes).unwrap(), rec);
    }

    #[test]
    fn request_xdr_flag_roundtrips() {
        let rec = RequestRecord {
            cmd_num: 0x5a00,
            name: "tank".into(),
            flags: FLAG_XDR,
            src: vec![0, 1, 2, 3],
            scalars: Vec::new(),
        };
        let bytes = rec.encode().unwrap();
        assert_eq!(RequestRecord::decode(&bytes).unwrap(), rec);
    }

    #[test]
    fn request_rejects_bad_magic() {
        let mut bytes = RequestRecord {
            cmd_num: 1,
            name: "a".into(),
            ..Default::default()
        }
        .encode()
        .unwrap();
        bytes[0] = 0xFF; // corrupt magic
        assert_eq!(RequestRecord::decode(&bytes), Err(RecordError::BadMagic));
    }

    #[test]
    fn request_rejects_truncation() {
        let bytes = RequestRecord {
            cmd_num: 1,
            name: "a".into(),
            ..Default::default()
        }
        .encode()
        .unwrap();
        assert_eq!(
            RequestRecord::decode(&bytes[..bytes.len() - 1]),
            Err(RecordError::TooShort)
        );
    }

    #[test]
    fn request_rejects_corruption() {
        let mut bytes = RequestRecord {
            cmd_num: 1,
            name: "a".into(),
            src: vec![1, 2, 3, 4, 5],
            ..Default::default()
        }
        .encode()
        .unwrap();
        // Flip a payload byte (after the header, before the CRC).
        bytes[20] ^= 0xFF;
        assert_eq!(RequestRecord::decode(&bytes), Err(RecordError::BadCrc));
    }

    #[test]
    fn request_rejects_name_too_long() {
        let rec = RequestRecord {
            cmd_num: 1,
            name: "a".repeat(256),
            ..Default::default()
        };
        assert_eq!(rec.encode(), Err(RecordError::NameTooLong));
    }

    #[test]
    fn request_rejects_unknown_field_id() {
        // Hand-build a scalar list with an out-of-range field_id.
        let mut w = Writer::new();
        w.u32(RECORD_MAGIC);
        w.u16(RECORD_VERSION);
        w.u16(0);
        w.u32(0x5a00);
        w.u8(1);
        w.bytes(b"a");
        w.u32(0);
        w.u32(1); // n_scalars = 1
        w.u16(99); // unknown field_id
        w.u64(0);
        let crc = crc32(&w.buf);
        w.u32(crc);
        assert_eq!(
            RequestRecord::decode(&w.buf),
            Err(RecordError::UnknownFieldId(99))
        );
    }

    // ── ResponseRecord round-trip ─────────────────────────────────

    #[test]
    fn response_roundtrip() {
        let rec = ResponseRecord {
            cmd_num: 0x5a05,
            flags: 0,
            errno: 0,
            dst: br#"{"name":"tank","state":"Active"}"#.to_vec(),
            scalars: vec![
                Scalar::new(FieldId::DdsType, 1),
                Scalar::new(FieldId::ZcCookie, 0),
            ],
        };
        let bytes = rec.encode();
        assert_eq!(ResponseRecord::decode(&bytes).unwrap(), rec);
    }

    #[test]
    fn response_roundtrip_errno_negative_case() {
        let rec = ResponseRecord {
            cmd_num: 0x5a17,
            flags: 0,
            errno: 17, // EEXIST
            dst: Vec::new(),
            scalars: Vec::new(),
        };
        let bytes = rec.encode();
        assert_eq!(ResponseRecord::decode(&bytes).unwrap(), rec);
    }

    #[test]
    fn response_rejects_corruption() {
        let mut bytes = ResponseRecord {
            cmd_num: 1,
            errno: 5,
            dst: vec![9, 9, 9],
            ..Default::default()
        }
        .encode();
        // Corrupt a *content* byte (dst), not a length field: a length
        // change would surface as `TooShort`, which is equally caught but
        // would hide the CRC path this test is pinning.
        bytes[21] ^= 0x01;
        assert_eq!(ResponseRecord::decode(&bytes), Err(RecordError::BadCrc));
    }

    #[test]
    fn response_rejects_length_corruption() {
        let mut bytes = ResponseRecord {
            cmd_num: 1,
            errno: 5,
            dst: vec![9, 9, 9],
            ..Default::default()
        }
        .encode();
        // Byte 18 is inside the `dst_len` u32 (bytes 16–19): inflating the
        // claimed length must be reported as truncation.
        bytes[18] ^= 0x01;
        assert_eq!(ResponseRecord::decode(&bytes), Err(RecordError::TooShort));
    }

    // ── Canonicality (two producers → identical bytes) ─────────────

    #[test]
    fn request_canonical_bytes() {
        let a = RequestRecord {
            cmd_num: 0x5a05,
            name: "tank".into(),
            flags: 0,
            src: b"{}".to_vec(),
            scalars: vec![Scalar::new(FieldId::ZcCookie, 0)],
        };
        let b = RequestRecord {
            cmd_num: 0x5a05,
            name: "tank".into(),
            flags: 0,
            src: b"{}".to_vec(),
            scalars: vec![Scalar::new(FieldId::ZcCookie, 0)],
        };
        assert_eq!(a.encode().unwrap(), b.encode().unwrap());
        // And the byte vector is stable across decode→re-encode.
        let bytes = a.encode().unwrap();
        assert_eq!(
            RequestRecord::decode(&bytes).unwrap().encode().unwrap(),
            bytes
        );
    }

    #[test]
    fn response_canonical_bytes() {
        let rec = ResponseRecord {
            cmd_num: 0x5a05,
            errno: 0,
            dst: b"{}".to_vec(),
            ..Default::default()
        };
        let bytes = rec.encode();
        assert_eq!(ResponseRecord::decode(&bytes).unwrap().encode(), bytes);
    }
}
