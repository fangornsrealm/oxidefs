//! Layer 6 — ZIL: the on-disk intent-log record formats and constants.
//!
//! This module is the byte-for-byte Rust mirror of the OpenZFS C
//! `include/sys/zil.h` intent-log record definitions (rule #4 / #5, the dual
//! representation): the log-block trailer chain (`zil_chain_t`), the common
//! log-record header (`lr_t`), and every `lr_*` record the ZPL / ZVOL replay
//! surface consumes. The `ZilHeader` (`zil_header_t`) itself already lives in
//! [`crate::dmu::phys::ZilHeader`] (it is the dnode-bonus record) and is
//! reused here — **not** redefined.
//!
//! Every structure is `#[repr(C)]` with the exact C field order, so its layout
//! is pinned against OpenZFS by the golden-offset tests at the bottom of the
//! file (method #1 of `PLAN_binary_compatibility.md`): `size_of` and
//! `offset_of!` assertions that fail the build if a field order or width drifts.
//!
//! The **flexible-array** members of the C records (the trailing `uint8_t
//! lr_data[]` / `blkptr_t lr_bps[]`) are *not* part of the Rust struct — Rust
//! has no flexible array members. The fixed prefix is mirrored exactly; the
//! flexible tail is carried separately by the commit / replay engines (see
//! [`super::commit`] / [`super::replay`]).

use crate::io::blkptr::BlkPtrRaw;
use crate::io::eck::ZioEckRaw;

// ─────────────────────────────────────────────────────────────────────
// Constants (include/sys/zil.h, include/sys/zil_impl.h)
// ─────────────────────────────────────────────────────────────────────

/// `ZIL_MIN_BLKSZ` — the minimum log-block size (4096).
pub const ZIL_MIN_BLKSZ: u64 = 4096;

/// `ZIL_REPLAY_NEEDED` — `zh_flags`: the log needs replay on next open.
pub const ZIL_REPLAY_NEEDED: u64 = 0x1;

/// `ZIL_CLAIM_LR_SEQ_VALID` — `zh_flags`: `zh_claim_lr_seq` is meaningful.
pub const ZIL_CLAIM_LR_SEQ_VALID: u64 = 0x2;

/// The words of a log-block checksum (`ZIL_ZC_*`): the 256-bit
/// `zio_cksum_t` of a log block carries the chain GUID, the objset id, and the
/// block sequence number.
pub const ZIL_ZC_GUID_0: usize = 0;
pub const ZIL_ZC_GUID_1: usize = 1;
pub const ZIL_ZC_OBJSET: usize = 2;
pub const ZIL_ZC_SEQ: usize = 3;

// -- transaction types (include/sys/zil.h) -----------------------------

/// `TX_COMMIT` — commit marker (no on-disk state).
pub const TX_COMMIT: u64 = 0;
/// `TX_CREATE` — create file.
pub const TX_CREATE: u64 = 1;
/// `TX_MKDIR` — make directory.
pub const TX_MKDIR: u64 = 2;
/// `TX_MKXATTR` — make XATTR directory.
pub const TX_MKXATTR: u64 = 3;
/// `TX_SYMLINK` — create symbolic link to a file.
pub const TX_SYMLINK: u64 = 4;
/// `TX_REMOVE` — remove file.
pub const TX_REMOVE: u64 = 5;
/// `TX_RMDIR` — remove directory.
pub const TX_RMDIR: u64 = 6;
/// `TX_LINK` — create hard link to a file.
pub const TX_LINK: u64 = 7;
/// `TX_RENAME` — rename a file.
pub const TX_RENAME: u64 = 8;
/// `TX_WRITE` — file write.
pub const TX_WRITE: u64 = 9;
/// `TX_TRUNCATE` — truncate a file.
pub const TX_TRUNCATE: u64 = 10;
/// `TX_SETATTR` — set file attributes.
pub const TX_SETATTR: u64 = 11;
/// `TX_ACL_V0` — set old formatted ACL.
pub const TX_ACL_V0: u64 = 12;
/// `TX_ACL` — set ACL.
pub const TX_ACL: u64 = 13;
/// `TX_CREATE_ACL` — create with ACL.
pub const TX_CREATE_ACL: u64 = 14;
/// `TX_CREATE_ATTR` — create + attrs.
pub const TX_CREATE_ATTR: u64 = 15;
/// `TX_CREATE_ACL_ATTR` — create with ACL + attrs.
pub const TX_CREATE_ACL_ATTR: u64 = 16;
/// `TX_MKDIR_ACL` — mkdir with ACL.
pub const TX_MKDIR_ACL: u64 = 17;
/// `TX_MKDIR_ATTR` — mkdir with attr.
pub const TX_MKDIR_ATTR: u64 = 18;
/// `TX_MKDIR_ACL_ATTR` — mkdir with ACL + attrs.
pub const TX_MKDIR_ACL_ATTR: u64 = 19;
/// `TX_WRITE2` — dmu_sync EALREADY write.
pub const TX_WRITE2: u64 = 20;
/// `TX_SETSAXATTR` — set sa xattrs on file.
pub const TX_SETSAXATTR: u64 = 21;
/// `TX_RENAME_EXCHANGE` — atomic swap via renameat2.
pub const TX_RENAME_EXCHANGE: u64 = 22;
/// `TX_RENAME_WHITEOUT` — atomic whiteout via renameat2.
pub const TX_RENAME_WHITEOUT: u64 = 23;
/// `TX_CLONE_RANGE` — clone a file range.
pub const TX_CLONE_RANGE: u64 = 24;
/// `TX_MAX_TYPE` — max transaction type (exclusive bound).
pub const TX_MAX_TYPE: u64 = 25;

/// `TX_CI` — the case-insensitive bit, set in `lrc_txtype` for CI renames.
pub const TX_CI: u64 = (1u64) << 63;

/// `TX_OOO(txtype)` — the transactions that may be logged out of order
/// (all carry `lr_foid` at the same offset, i.e. they extend `LrOoo`).
#[must_use]
pub const fn tx_ooo(txtype: u64) -> bool {
    matches!(
        txtype,
        TX_WRITE
            | TX_TRUNCATE
            | TX_SETATTR
            | TX_ACL_V0
            | TX_ACL
            | TX_WRITE2
            | TX_SETSAXATTR
            | TX_CLONE_RANGE
    )
}

// -- write states (include/sys/zil.h `itx_wr_state_t`) -----------------

/// The C `itx_wr_state_t` — how a `TX_WRITE`'s data is carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum WrState {
    /// `WR_INDIRECT` — a large write: the data is in the main pool and the log
    /// record carries the blkptr (`lr_blkptr`).
    #[default]
    Indirect,
    /// `WR_COPIED` — immediate: the data is copied into the log record.
    Copied,
    /// `WR_NEED_COPY` — immediate: the data is fetched on commit if pushed.
    NeedCopy,
}

// -- lwb states (include/sys/zil_impl.h `lwb_state_t`) -----------------

/// The C `lwb_state_t` — the log-write-block state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LwbState {
    New = 0,
    Opened = 1,
    Closed = 2,
    Ready = 3,
    Issued = 4,
    WriteDone = 5,
    FlushDone = 6,
}

// -- lwb flags (include/sys/zil_impl.h `lwb_flag_t`) -------------------

/// `LWB_FLAG_SLIM` — the log block uses the slim (ZILOG2) format.
pub const LWB_FLAG_SLIM: u32 = 1 << 0;
/// `LWB_FLAG_SLOG` — the lwb block is on a SLOG device (deferred in the MVP).
pub const LWB_FLAG_SLOG: u32 = 1 << 1;
/// `LWB_FLAG_CRASHED` — the lwb is on the crash list.
pub const LWB_FLAG_CRASHED: u32 = 1 << 2;

// ─────────────────────────────────────────────────────────────────────
// POD byte-copy helpers
// ─────────────────────────────────────────────────────────────────────

/// The fixed on-disk size of `T` (all `lr_*` / `zil_chain_t` records here are
/// `#[repr(C)]` POD).
pub const fn pod_size<T>() -> usize {
    core::mem::size_of::<T>()
}

/// Read a `#[repr(C)]` POD struct `T` from `bytes` (which must be at least
/// `size_of::<T>()` long). Mirrors the C `memcpy` of a record.
fn pod_from_bytes<T>(bytes: &[u8]) -> T {
    assert!(bytes.len() >= core::mem::size_of::<T>());
    // SAFETY: `T` is a `#[repr(C)]` plain-old-data struct (integer fields and
    // POD sub-structs only, no niche / padding invariants), so an unaligned
    // read of exactly its size is well-defined — the same pattern as
    // `DnodePhys::from_bytes`.
    unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const T) }
}

/// Serialize a `#[repr(C)]` POD struct `T` to its exact on-disk byte form.
fn pod_to_bytes<T>(t: &T) -> alloc::vec::Vec<u8> {
    let n = core::mem::size_of::<T>();
    let mut out = alloc::vec![0u8; n];
    // SAFETY: `t` is a live `T`; the copy is within both objects' bounds and
    // `T` is POD. Mirrors `DnodePhys::to_bytes`.
    unsafe {
        core::ptr::copy_nonoverlapping(t as *const T as *const u8, out.as_mut_ptr(), n);
    }
    out
}

/// Byte-swap the words of a `#[repr(C)]` block pointer (its digest bytes are
/// order-agnostic and left as-is). Local copy of the `dmu::phys` helper so the
/// ZIL layer stays self-contained.
fn byteswap_blkptr_raw(raw: BlkPtrRaw) -> BlkPtrRaw {
    BlkPtrRaw {
        blk_dva: [
            crate::io::blkptr::DvaRaw {
                word0: raw.blk_dva[0].word0.swap_bytes(),
                word1: raw.blk_dva[0].word1.swap_bytes(),
            },
            crate::io::blkptr::DvaRaw {
                word0: raw.blk_dva[1].word0.swap_bytes(),
                word1: raw.blk_dva[1].word1.swap_bytes(),
            },
            crate::io::blkptr::DvaRaw {
                word0: raw.blk_dva[2].word0.swap_bytes(),
                word1: raw.blk_dva[2].word1.swap_bytes(),
            },
        ],
        blk_prop: raw.blk_prop.swap_bytes(),
        blk_prop2: raw.blk_prop2.swap_bytes(),
        blk_pad: raw.blk_pad.swap_bytes(),
        blk_birth_word: [
            raw.blk_birth_word[0].swap_bytes(),
            raw.blk_birth_word[1].swap_bytes(),
        ],
        blk_fill: raw.blk_fill.swap_bytes(),
        blk_cksum: raw.blk_cksum,
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZilChain — the C `zil_chain_t` (184 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `zil_chain_t` — the log-block chain trailer (184 bytes): the
/// `zc_pad` word, the next block's `blkptr_t`, the used-bytes count, and the
/// embedded-checksum trailer (`zio_eck_t`) whose 256-bit digest carries the
/// chain GUID / objset / **block sequence number**.
///
/// In the **slim** (ZILOG2, `ZIO_CHECKSUM_ZILOG2`) format this structure sits
/// at the **start** of the block and `zc_nused` counts it; in the **legacy**
/// (ZILOG) format it sits at the **end** and `zc_nused` counts only the
/// records. Both placements are supported by the read path for OpenZFS
/// interop; the write path emits the slim form (the modern default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZilChain {
    /// `zc_pad` — reserved (zeroed on write).
    pub zc_pad: u64,
    /// `zc_next_blk` — the next block in the chain (a hole ends the chain).
    pub zc_next_blk: BlkPtrRaw,
    /// `zc_nused` — bytes of the log block in use.
    pub zc_nused: u64,
    /// `zc_eck` — the block trailer; its digest is the chain sequence number.
    pub zc_eck: ZioEckRaw,
}

impl ZilChain {
    /// `sizeof(zil_chain_t)` in bytes (8 + 128 + 8 + 40).
    pub const SIZE: usize = 8 + 128 + 8 + 40;

    /// A zeroed chain (a hole next-block, zero sequence).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            zc_pad: 0,
            zc_next_blk: BlkPtrRaw::ZERO,
            zc_nused: 0,
            zc_eck: ZioEckRaw {
                zec_magic: 0,
                zec_cksum: [0u8; 32],
            },
        }
    }

    /// The block sequence number carried in `zc_eck` word `ZIL_ZC_SEQ`.
    #[must_use]
    pub fn seq(&self) -> u64 {
        crate::chksum::ZioCksum::from_bytes(self.zc_eck.zec_cksum).as_words()[ZIL_ZC_SEQ]
    }

    /// Set the block sequence number in `zc_eck` word `ZIL_ZC_SEQ`.
    pub fn set_seq(&mut self, seq: u64) {
        let mut w = crate::chksum::ZioCksum::from_bytes(self.zc_eck.zec_cksum).as_words();
        w[ZIL_ZC_SEQ] = seq;
        self.zc_eck.zec_cksum = crate::chksum::ZioCksum::from_words(w).as_bytes();
    }

    /// The checksum words (GUID0, GUID1, objset, seq) carried by `zc_eck`.
    #[must_use]
    pub fn words(&self) -> [u64; 4] {
        crate::chksum::ZioCksum::from_bytes(self.zc_eck.zec_cksum).as_words()
    }

    /// Set the checksum words (GUID0, GUID1, objset, seq) of `zc_eck`.
    pub fn set_words(&mut self, w: [u64; 4]) {
        self.zc_eck.zec_cksum = crate::chksum::ZioCksum::from_words(w).as_bytes();
    }

    /// Serialize to the exact 184 on-disk bytes.
    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    /// Reconstruct from ≥ 184 on-disk bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (C `zil_chain_byteswap`).
    pub fn byteswap(&mut self) {
        self.zc_pad = self.zc_pad.swap_bytes();
        self.zc_next_blk = byteswap_blkptr_raw(self.zc_next_blk);
        self.zc_nused = self.zc_nused.swap_bytes();
        self.zc_eck.zec_magic = self.zc_eck.zec_magic.swap_bytes();
        self.zc_eck.zec_cksum = crate::chksum::ZioCksum::from_bytes(self.zc_eck.zec_cksum)
            .bswap()
            .as_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Lr — the C `lr_t` common log-record header (32 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_t` — the common header of every intent-log record (32 bytes):
/// the transaction type, the record length, the txg, and the record sequence
/// number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Lr {
    /// `lrc_txtype` — the intent-log transaction type (`TX_*`).
    pub lrc_txtype: u64,
    /// `lrc_reclen` — the full record length (this header + the payload).
    pub lrc_reclen: u64,
    /// `lrc_txg` — the dmu transaction group number.
    pub lrc_txg: u64,
    /// `lrc_seq` — the global record sequence number (strictly increasing).
    pub lrc_seq: u64,
}

impl Lr {
    /// `sizeof(lr_t)` in bytes.
    pub const SIZE: usize = 32;

    /// A zeroed record header.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            lrc_txtype: 0,
            lrc_reclen: 0,
            lrc_txg: 0,
            lrc_seq: 0,
        }
    }

    /// Serialize to the exact 32 on-disk bytes.
    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    /// Reconstruct from ≥ 32 on-disk bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the four words (C `byteswap_uint64_array` over the header).
    pub fn byteswap(&mut self) {
        self.lrc_txtype = self.lrc_txtype.swap_bytes();
        self.lrc_reclen = self.lrc_reclen.swap_bytes();
        self.lrc_txg = self.lrc_txg.swap_bytes();
        self.lrc_seq = self.lrc_seq.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrOoo — the C `lr_ooo_t` (40 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_ooo_t` — the common start of all out-of-order record types
/// (`TX_OOO`): the `lr_t` header plus the file object id at a fixed offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrOoo {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the object id.
    pub lr_foid: u64,
}

impl LrOoo {
    /// `sizeof(lr_ooo_t)` in bytes.
    pub const SIZE: usize = 40;
}

// ─────────────────────────────────────────────────────────────────────
// LrWrite — the C `lr_write_t` fixed prefix (192 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_write_t` fixed prefix (192 bytes). The flexible `lr_data[]`
/// (the write payload for a copied write) follows these 192 bytes on disk and
/// is carried separately by the commit / replay engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrWrite {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the file object to write.
    pub lr_foid: u64,
    /// `lr_offset` — the offset to write to.
    pub lr_offset: u64,
    /// `lr_length` — the user data length to write.
    pub lr_length: u64,
    /// `lr_blkoff` — no longer used (kept for ABI).
    pub lr_blkoff: u64,
    /// `lr_blkptr` — the spa block pointer for replay (WR_INDIRECT).
    pub lr_blkptr: BlkPtrRaw,
}

impl LrWrite {
    /// `sizeof(lr_write_t)` fixed prefix, in bytes (32 + 4·8 + 128).
    pub const SIZE: usize = 32 + 32 + 128;

    /// Serialize the fixed prefix to its exact on-disk bytes.
    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    /// Reconstruct the fixed prefix from ≥ 192 on-disk bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (C `byteswap_uint64_array` over the
    /// fixed prefix; the blkptr's digest bytes are left as-is).
    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_offset = self.lr_offset.swap_bytes();
        self.lr_length = self.lr_length.swap_bytes();
        self.lr_blkoff = self.lr_blkoff.swap_bytes();
        self.lr_blkptr = byteswap_blkptr_raw(self.lr_blkptr);
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrTruncate — the C `lr_truncate_t` (56 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_truncate_t` (56 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrTruncate {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the object id of the file to truncate.
    pub lr_foid: u64,
    /// `lr_offset` — the offset to truncate from.
    pub lr_offset: u64,
    /// `lr_length` — the length to truncate.
    pub lr_length: u64,
}

impl LrTruncate {
    /// `sizeof(lr_truncate_t)` in bytes.
    pub const SIZE: usize = 56;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_offset = self.lr_offset.swap_bytes();
        self.lr_length = self.lr_length.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrSetattr — the C `lr_setattr_t` fixed prefix (112 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_setattr_t` fixed prefix (112 bytes). An optional trailing
/// `lr_attr_t` (xvattr) may follow on disk; it is carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrSetattr {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the file object to change attributes on.
    pub lr_foid: u64,
    /// `lr_mask` — the mask of attributes to set.
    pub lr_mask: u64,
    /// `lr_mode` — the mode to set.
    pub lr_mode: u64,
    /// `lr_uid` — the uid to set.
    pub lr_uid: u64,
    /// `lr_gid` — the gid to set.
    pub lr_gid: u64,
    /// `lr_size` — the size to set.
    pub lr_size: u64,
    /// `lr_atime[2]` — the access time.
    pub lr_atime: [u64; 2],
    /// `lr_mtime[2]` — the modification time.
    pub lr_mtime: [u64; 2],
}

impl LrSetattr {
    /// `sizeof(lr_setattr_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 112;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_mask = self.lr_mask.swap_bytes();
        self.lr_mode = self.lr_mode.swap_bytes();
        self.lr_uid = self.lr_uid.swap_bytes();
        self.lr_gid = self.lr_gid.swap_bytes();
        self.lr_size = self.lr_size.swap_bytes();
        for w in self.lr_atime.iter_mut() {
            *w = w.swap_bytes();
        }
        for w in self.lr_mtime.iter_mut() {
            *w = w.swap_bytes();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrAttr / LrAttrEnd — the C `lr_attr_t` / `lr_attr_end_t`
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_attr_t` fixed prefix (8 bytes): the xvattr mask-array size and the
/// first bitmap element. The remainder of the bitmap plus the `lr_attr_end_t`
/// fields follow on disk and are carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrAttr {
    /// `lr_attr_masksize` — the number of elements in the bitmap array.
    pub lr_attr_masksize: u32,
    /// `lr_attr_bitmap` — the first entry of the bitmap array.
    pub lr_attr_bitmap: u32,
}

impl LrAttr {
    /// `sizeof(lr_attr_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 8;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }
}

/// The C `lr_attr_end_t` (56 bytes) — the trailing fixed portion of an
/// `lr_attr_t` record: all attributes, the create time, and the scanstamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrAttrEnd {
    /// `lr_attr_attrs` — all of the attributes.
    pub lr_attr_attrs: u64,
    /// `lr_attr_crtime[2]` — the create time.
    pub lr_attr_crtime: [u64; 2],
    /// `lr_attr_scanstamp[32]` — the scanstamp.
    pub lr_attr_scanstamp: [u8; 32],
}

impl LrAttrEnd {
    /// `sizeof(lr_attr_end_t)` in bytes.
    pub const SIZE: usize = 56;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.lr_attr_attrs = self.lr_attr_attrs.swap_bytes();
        for w in self.lr_attr_crtime.iter_mut() {
            *w = w.swap_bytes();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrCreate — the C `_lr_create_t` fixed prefix (104 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `_lr_create_t` / `lr_create_t` fixed prefix (104 bytes). The flexible
/// `lr_data[]` (the name, then the symlink target / xvattr payload) follows on
/// disk and is carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrCreate {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_doid` — the object id of the directory.
    pub lr_doid: u64,
    /// `lr_foid` — the object id of the created file object.
    pub lr_foid: u64,
    /// `lr_mode` — the mode of the object.
    pub lr_mode: u64,
    /// `lr_uid` — the uid of the object.
    pub lr_uid: u64,
    /// `lr_gid` — the gid of the object.
    pub lr_gid: u64,
    /// `lr_gen` — the generation (txg of creation).
    pub lr_gen: u64,
    /// `lr_crtime[2]` — the creation time.
    pub lr_crtime: [u64; 2],
    /// `lr_rdev` — the rdev of the object to create.
    pub lr_rdev: u64,
}

impl LrCreate {
    /// `sizeof(_lr_create_t)` in bytes.
    pub const SIZE: usize = 104;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_doid = self.lr_doid.swap_bytes();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_mode = self.lr_mode.swap_bytes();
        self.lr_uid = self.lr_uid.swap_bytes();
        self.lr_gid = self.lr_gid.swap_bytes();
        self.lr_gen = self.lr_gen.swap_bytes();
        for w in self.lr_crtime.iter_mut() {
            *w = w.swap_bytes();
        }
        self.lr_rdev = self.lr_rdev.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrAclCreate — the C `lr_acl_create_t` fixed prefix (144 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_acl_create_t` fixed prefix (144 bytes): the `_lr_create_t` prefix
/// plus the ACL / FUID metadata. The flexible `lr_data[]` (the ACEs, then the
/// FUIDs, then the name) follows on disk and is carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrAclCreate {
    /// `lr_create` — the common create portion.
    pub lr_create: LrCreate,
    /// `lr_aclcnt` — the number of ACEs in the ACL.
    pub lr_aclcnt: u64,
    /// `lr_domcnt` — the number of unique domains.
    pub lr_domcnt: u64,
    /// `lr_fuidcnt` — the number of real fuids.
    pub lr_fuidcnt: u64,
    /// `lr_acl_bytes` — the number of bytes in the ACL.
    pub lr_acl_bytes: u64,
    /// `lr_acl_flags` — the ACL flags.
    pub lr_acl_flags: u64,
}

impl LrAclCreate {
    /// `sizeof(lr_acl_create_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 144;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.lr_create.byteswap();
        self.lr_aclcnt = self.lr_aclcnt.swap_bytes();
        self.lr_domcnt = self.lr_domcnt.swap_bytes();
        self.lr_fuidcnt = self.lr_fuidcnt.swap_bytes();
        self.lr_acl_bytes = self.lr_acl_bytes.swap_bytes();
        self.lr_acl_flags = self.lr_acl_flags.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrRemove — the C `lr_remove_t` fixed prefix (40 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_remove_t` fixed prefix (40 bytes). The name follows on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrRemove {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_doid` — the object id of the directory.
    pub lr_doid: u64,
}

impl LrRemove {
    /// `sizeof(lr_remove_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 40;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_doid = self.lr_doid.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrLink — the C `lr_link_t` fixed prefix (48 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_link_t` fixed prefix (48 bytes). The link name follows on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrLink {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_doid` — the object id of the directory.
    pub lr_doid: u64,
    /// `lr_link_obj` — the object id of the link.
    pub lr_link_obj: u64,
}

impl LrLink {
    /// `sizeof(lr_link_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 48;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_doid = self.lr_doid.swap_bytes();
        self.lr_link_obj = self.lr_link_obj.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrRename — the C `_lr_rename_t` / `lr_rename_t` fixed prefix (48 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `_lr_rename_t` / `lr_rename_t` fixed prefix (48 bytes). The two names
/// (source, destination) follow on disk and are carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrRename {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_sdoid` — the object id of the source directory.
    pub lr_sdoid: u64,
    /// `lr_tdoid` — the object id of the target directory.
    pub lr_tdoid: u64,
}

impl LrRename {
    /// `sizeof(_lr_rename_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 48;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_sdoid = self.lr_sdoid.swap_bytes();
        self.lr_tdoid = self.lr_tdoid.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrRenameWhiteout — the C `lr_rename_whiteout_t` fixed prefix (112 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_rename_whiteout_t` fixed prefix (112 bytes): the rename prefix
/// plus the whiteout-file metadata. The two names follow on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrRenameWhiteout {
    /// `lr_rename` — the common rename portion.
    pub lr_rename: LrRename,
    /// `lr_wfoid` — the object id of the new whiteout file.
    pub lr_wfoid: u64,
    /// `lr_wmode` — the mode of the object.
    pub lr_wmode: u64,
    /// `lr_wuid` — the uid of the whiteout.
    pub lr_wuid: u64,
    /// `lr_wgid` — the gid of the whiteout.
    pub lr_wgid: u64,
    /// `lr_wgen` — the generation (txg of creation).
    pub lr_wgen: u64,
    /// `lr_wcrtime[2]` — the creation time.
    pub lr_wcrtime: [u64; 2],
    /// `lr_wrdev` — always `makedev(0, 0)`.
    pub lr_wrdev: u64,
}

impl LrRenameWhiteout {
    /// `sizeof(lr_rename_whiteout_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 112;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.lr_rename.byteswap();
        self.lr_wfoid = self.lr_wfoid.swap_bytes();
        self.lr_wmode = self.lr_wmode.swap_bytes();
        self.lr_wuid = self.lr_wuid.swap_bytes();
        self.lr_wgid = self.lr_wgid.swap_bytes();
        self.lr_wgen = self.lr_wgen.swap_bytes();
        for w in self.lr_wcrtime.iter_mut() {
            *w = w.swap_bytes();
        }
        self.lr_wrdev = self.lr_wrdev.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrSetsaxattr — the C `lr_setsaxattr_t` fixed prefix (48 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_setsaxattr_t` fixed prefix (48 bytes). The xattr name and value
/// follow on disk and are carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrSetsaxattr {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the file object to change attributes on.
    pub lr_foid: u64,
    /// `lr_size` — the xattr value size.
    pub lr_size: u64,
}

impl LrSetsaxattr {
    /// `sizeof(lr_setsaxattr_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 48;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_size = self.lr_size.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrAclV0 — the C `lr_acl_v0_t` fixed prefix (48 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_acl_v0_t` fixed prefix (48 bytes). The ACEs follow on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrAclV0 {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the object id of the file.
    pub lr_foid: u64,
    /// `lr_aclcnt` — the number of acl entries.
    pub lr_aclcnt: u64,
}

impl LrAclV0 {
    /// `sizeof(lr_acl_v0_t)` fixed prefix, in bytes (32 + 8 + 8).
    pub const SIZE: usize = 48;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_aclcnt = self.lr_aclcnt.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrAcl — the C `lr_acl_t` fixed prefix (80 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_acl_t` fixed prefix (80 bytes). The ACEs follow on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrAcl {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the object id of the file.
    pub lr_foid: u64,
    /// `lr_aclcnt` — the number of ACEs in the ACL.
    pub lr_aclcnt: u64,
    /// `lr_domcnt` — the number of unique domains.
    pub lr_domcnt: u64,
    /// `lr_fuidcnt` — the number of real fuids.
    pub lr_fuidcnt: u64,
    /// `lr_acl_bytes` — the number of bytes in the ACL.
    pub lr_acl_bytes: u64,
    /// `lr_acl_flags` — the ACL flags.
    pub lr_acl_flags: u64,
}

impl LrAcl {
    /// `sizeof(lr_acl_t)` fixed prefix, in bytes.
    pub const SIZE: usize = 80;

    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_aclcnt = self.lr_aclcnt.swap_bytes();
        self.lr_domcnt = self.lr_domcnt.swap_bytes();
        self.lr_fuidcnt = self.lr_fuidcnt.swap_bytes();
        self.lr_acl_bytes = self.lr_acl_bytes.swap_bytes();
        self.lr_acl_flags = self.lr_acl_flags.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// LrCloneRange — the C `lr_clone_range_t` fixed prefix (80 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `lr_clone_range_t` fixed prefix (72 bytes). The `lr_nbps` block
/// pointers follow on disk and are carried separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct LrCloneRange {
    /// `lr_common` — the common portion.
    pub common: Lr,
    /// `lr_foid` — the file object to clone into.
    pub lr_foid: u64,
    /// `lr_offset` — the offset to clone to.
    pub lr_offset: u64,
    /// `lr_length` — the length of the blocks to clone.
    pub lr_length: u64,
    /// `lr_blksz` — the file's block size.
    pub lr_blksz: u64,
    /// `lr_nbps` — the number of block pointers.
    pub lr_nbps: u64,
}

impl LrCloneRange {
    /// `sizeof(lr_clone_range_t)` fixed prefix, in bytes (32 + 5·8).
    pub const SIZE: usize = 72;

    /// Serialize the fixed prefix to its exact on-disk bytes.
    #[must_use]
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        pod_to_bytes(self)
    }

    /// Reconstruct the fixed prefix from ≥ 72 on-disk bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (C `byteswap_uint64_array`).
    pub fn byteswap(&mut self) {
        self.common.byteswap();
        self.lr_foid = self.lr_foid.swap_bytes();
        self.lr_offset = self.lr_offset.swap_bytes();
        self.lr_length = self.lr_length.swap_bytes();
        self.lr_blksz = self.lr_blksz.swap_bytes();
        self.lr_nbps = self.lr_nbps.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests — ABI golden offsets (method #1) + round-trip
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    // `size_of` pins the total width; `offset_of!` pins each field's position
    // against the C reference — a regression in either fails the build.

    #[test]
    fn zil_chain_golden() {
        assert_eq!(core::mem::size_of::<ZilChain>(), 184);
        assert_eq!(ZilChain::SIZE, 184);
        assert_eq!(core::mem::offset_of!(ZilChain, zc_pad), 0);
        assert_eq!(core::mem::offset_of!(ZilChain, zc_next_blk), 8);
        assert_eq!(core::mem::offset_of!(ZilChain, zc_nused), 8 + 128);
        assert_eq!(core::mem::offset_of!(ZilChain, zc_eck), 8 + 128 + 8);
    }

    #[test]
    fn lr_golden() {
        assert_eq!(core::mem::size_of::<Lr>(), 32);
        assert_eq!(Lr::SIZE, 32);
        assert_eq!(core::mem::offset_of!(Lr, lrc_txtype), 0);
        assert_eq!(core::mem::offset_of!(Lr, lrc_reclen), 8);
        assert_eq!(core::mem::offset_of!(Lr, lrc_txg), 16);
        assert_eq!(core::mem::offset_of!(Lr, lrc_seq), 24);
    }

    #[test]
    fn lr_ooo_golden() {
        assert_eq!(core::mem::size_of::<LrOoo>(), 40);
        assert_eq!(core::mem::offset_of!(LrOoo, lr_foid), 32);
    }

    #[test]
    fn lr_write_golden() {
        assert_eq!(core::mem::size_of::<LrWrite>(), 192);
        assert_eq!(LrWrite::SIZE, 192);
        assert_eq!(core::mem::offset_of!(LrWrite, common), 0);
        assert_eq!(core::mem::offset_of!(LrWrite, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrWrite, lr_offset), 40);
        assert_eq!(core::mem::offset_of!(LrWrite, lr_length), 48);
        assert_eq!(core::mem::offset_of!(LrWrite, lr_blkoff), 56);
        assert_eq!(core::mem::offset_of!(LrWrite, lr_blkptr), 64);
    }

    #[test]
    fn lr_truncate_golden() {
        assert_eq!(core::mem::size_of::<LrTruncate>(), 56);
        assert_eq!(LrTruncate::SIZE, 56);
        assert_eq!(core::mem::offset_of!(LrTruncate, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrTruncate, lr_offset), 40);
        assert_eq!(core::mem::offset_of!(LrTruncate, lr_length), 48);
    }

    #[test]
    fn lr_setattr_golden() {
        assert_eq!(core::mem::size_of::<LrSetattr>(), 112);
        assert_eq!(LrSetattr::SIZE, 112);
        assert_eq!(core::mem::offset_of!(LrSetattr, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrSetattr, lr_mask), 40);
        assert_eq!(core::mem::offset_of!(LrSetattr, lr_atime), 80);
        assert_eq!(core::mem::offset_of!(LrSetattr, lr_mtime), 96);
    }

    #[test]
    fn lr_attr_golden() {
        assert_eq!(core::mem::size_of::<LrAttr>(), 8);
        assert_eq!(core::mem::size_of::<LrAttrEnd>(), 56);
        assert_eq!(core::mem::offset_of!(LrAttrEnd, lr_attr_crtime), 8);
        assert_eq!(core::mem::offset_of!(LrAttrEnd, lr_attr_scanstamp), 24);
    }

    #[test]
    fn lr_create_golden() {
        assert_eq!(core::mem::size_of::<LrCreate>(), 104);
        assert_eq!(LrCreate::SIZE, 104);
        assert_eq!(core::mem::offset_of!(LrCreate, lr_doid), 32);
        assert_eq!(core::mem::offset_of!(LrCreate, lr_foid), 40);
        assert_eq!(core::mem::offset_of!(LrCreate, lr_crtime), 80);
        assert_eq!(core::mem::offset_of!(LrCreate, lr_rdev), 96);
    }

    #[test]
    fn tx_ooo_matches_c() {
        assert!(tx_ooo(TX_WRITE));
        assert!(tx_ooo(TX_TRUNCATE));
        assert!(tx_ooo(TX_SETATTR));
        assert!(tx_ooo(TX_WRITE2));
        assert!(tx_ooo(TX_CLONE_RANGE));
        assert!(!tx_ooo(TX_CREATE));
        assert!(!tx_ooo(TX_RENAME));
        assert!(!tx_ooo(TX_COMMIT));
    }

    #[test]
    fn lr_write_roundtrip() {
        let rec = LrWrite {
            common: Lr {
                lrc_txtype: TX_WRITE,
                lrc_reclen: 192,
                lrc_txg: 7,
                lrc_seq: 42,
            },
            lr_foid: 101,
            lr_offset: 0x4000,
            lr_length: 512,
            lr_blkoff: 0,
            lr_blkptr: BlkPtrRaw::ZERO,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), 192);
        let back = LrWrite::from_bytes(&bytes);
        assert_eq!(back, rec);
    }

    #[test]
    fn chain_seq_roundtrip() {
        let mut c = ZilChain::zeroed();
        c.set_words([0xAAAA, 0xBBBB, 0x1234, 1]);
        assert_eq!(c.seq(), 1);
        c.set_seq(9);
        let w = c.words();
        assert_eq!(w[0], 0xAAAA);
        assert_eq!(w[2], 0x1234);
        assert_eq!(w[3], 9);
        let bytes = c.to_bytes();
        let back = ZilChain::from_bytes(&bytes);
        assert_eq!(back, c);
    }

    // ── P0.1 golden offsets: the 9 records previously without goldens ──

    #[test]
    fn lr_remove_golden() {
        assert_eq!(core::mem::size_of::<LrRemove>(), 40);
        assert_eq!(LrRemove::SIZE, 40);
        assert_eq!(core::mem::offset_of!(LrRemove, common), 0);
        assert_eq!(core::mem::offset_of!(LrRemove, lr_doid), 32);
    }

    #[test]
    fn lr_link_golden() {
        assert_eq!(core::mem::size_of::<LrLink>(), 48);
        assert_eq!(LrLink::SIZE, 48);
        assert_eq!(core::mem::offset_of!(LrLink, common), 0);
        assert_eq!(core::mem::offset_of!(LrLink, lr_doid), 32);
        assert_eq!(core::mem::offset_of!(LrLink, lr_link_obj), 40);
    }

    #[test]
    fn lr_rename_golden() {
        assert_eq!(core::mem::size_of::<LrRename>(), 48);
        assert_eq!(LrRename::SIZE, 48);
        assert_eq!(core::mem::offset_of!(LrRename, common), 0);
        assert_eq!(core::mem::offset_of!(LrRename, lr_sdoid), 32);
        assert_eq!(core::mem::offset_of!(LrRename, lr_tdoid), 40);
    }

    #[test]
    fn lr_rename_whiteout_golden() {
        assert_eq!(core::mem::size_of::<LrRenameWhiteout>(), 112);
        assert_eq!(LrRenameWhiteout::SIZE, 112);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_rename), 0);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wfoid), 48);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wmode), 56);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wuid), 64);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wgid), 72);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wgen), 80);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wcrtime), 88);
        assert_eq!(core::mem::offset_of!(LrRenameWhiteout, lr_wrdev), 104);
    }

    #[test]
    fn lr_setsaxattr_golden() {
        assert_eq!(core::mem::size_of::<LrSetsaxattr>(), 48);
        assert_eq!(LrSetsaxattr::SIZE, 48);
        assert_eq!(core::mem::offset_of!(LrSetsaxattr, common), 0);
        assert_eq!(core::mem::offset_of!(LrSetsaxattr, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrSetsaxattr, lr_size), 40);
    }

    #[test]
    fn lr_acl_v0_golden() {
        assert_eq!(core::mem::size_of::<LrAclV0>(), 48);
        assert_eq!(LrAclV0::SIZE, 48);
        assert_eq!(core::mem::offset_of!(LrAclV0, common), 0);
        assert_eq!(core::mem::offset_of!(LrAclV0, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrAclV0, lr_aclcnt), 40);
    }

    #[test]
    fn lr_acl_golden() {
        assert_eq!(core::mem::size_of::<LrAcl>(), 80);
        assert_eq!(LrAcl::SIZE, 80);
        assert_eq!(core::mem::offset_of!(LrAcl, common), 0);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_aclcnt), 40);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_domcnt), 48);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_fuidcnt), 56);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_acl_bytes), 64);
        assert_eq!(core::mem::offset_of!(LrAcl, lr_acl_flags), 72);
    }

    #[test]
    fn lr_acl_create_golden() {
        assert_eq!(core::mem::size_of::<LrAclCreate>(), 144);
        assert_eq!(LrAclCreate::SIZE, 144);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_create), 0);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_aclcnt), 104);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_domcnt), 112);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_fuidcnt), 120);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_acl_bytes), 128);
        assert_eq!(core::mem::offset_of!(LrAclCreate, lr_acl_flags), 136);
    }

    #[test]
    fn lr_clone_range_golden() {
        assert_eq!(core::mem::size_of::<LrCloneRange>(), 72);
        assert_eq!(LrCloneRange::SIZE, 72);
        assert_eq!(core::mem::offset_of!(LrCloneRange, common), 0);
        assert_eq!(core::mem::offset_of!(LrCloneRange, lr_foid), 32);
        assert_eq!(core::mem::offset_of!(LrCloneRange, lr_offset), 40);
        assert_eq!(core::mem::offset_of!(LrCloneRange, lr_length), 48);
        assert_eq!(core::mem::offset_of!(LrCloneRange, lr_blksz), 56);
        assert_eq!(core::mem::offset_of!(LrCloneRange, lr_nbps), 64);
    }

    // ── Round-trip (to_bytes / from_bytes) + byteswap involution ──

    /// A non-palindromic common header so byteswap is observable on it too.
    fn lr_common(txtype: u64, reclen: u64) -> Lr {
        Lr {
            lrc_txtype: txtype,
            lrc_reclen: reclen,
            lrc_txg: 0x0102030405060708,
            lrc_seq: 0x090A0B0C0D0E0F10,
        }
    }

    #[test]
    fn lr_remove_roundtrip() {
        let rec = LrRemove {
            common: lr_common(TX_REMOVE, 40),
            lr_doid: 0xAABBCCDDEEFF0011,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrRemove::SIZE);
        assert_eq!(LrRemove::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_remove_byteswap() {
        let rec = LrRemove {
            common: lr_common(TX_REMOVE, 40),
            lr_doid: 0xAABBCCDDEEFF0011,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_link_roundtrip() {
        let rec = LrLink {
            common: lr_common(TX_LINK, 48),
            lr_doid: 0x1111111122222222,
            lr_link_obj: 0x3333333344444444,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrLink::SIZE);
        assert_eq!(LrLink::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_link_byteswap() {
        let rec = LrLink {
            common: lr_common(TX_LINK, 48),
            lr_doid: 0x1111111122222222,
            lr_link_obj: 0x3333333344444444,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_rename_roundtrip() {
        let rec = LrRename {
            common: lr_common(TX_RENAME, 48),
            lr_sdoid: 0x5555555566666666,
            lr_tdoid: 0x7777777788888888,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrRename::SIZE);
        assert_eq!(LrRename::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_rename_byteswap() {
        let rec = LrRename {
            common: lr_common(TX_RENAME, 48),
            lr_sdoid: 0x5555555566666666,
            lr_tdoid: 0x7777777788888888,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_rename_whiteout_roundtrip() {
        let rec = LrRenameWhiteout {
            lr_rename: LrRename {
                common: lr_common(TX_RENAME_WHITEOUT, 112),
                lr_sdoid: 0x1122334455667788,
                lr_tdoid: 0x99AABBCCDDEEFF00,
            },
            lr_wfoid: 0x0F0E0D0C0B0A0908,
            lr_wmode: 0o100644,
            lr_wuid: 0x1212121212121212,
            lr_wgid: 0x3434343434343434,
            lr_wgen: 0x5656565656565656,
            lr_wcrtime: [0x7878787878787878, 0x9A9A9A9A9A9A9A9A],
            lr_wrdev: 0,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrRenameWhiteout::SIZE);
        assert_eq!(LrRenameWhiteout::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_rename_whiteout_byteswap() {
        let rec = LrRenameWhiteout {
            lr_rename: LrRename {
                common: lr_common(TX_RENAME_WHITEOUT, 112),
                lr_sdoid: 0x1122334455667788,
                lr_tdoid: 0x99AABBCCDDEEFF00,
            },
            lr_wfoid: 0x0F0E0D0C0B0A0908,
            lr_wmode: 0o100644,
            lr_wuid: 0x1212121212121212,
            lr_wgid: 0x3434343434343434,
            lr_wgen: 0x5656565656565656,
            lr_wcrtime: [0x7878787878787878, 0x9A9A9A9A9A9A9A9A],
            lr_wrdev: 0,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_setsaxattr_roundtrip() {
        let rec = LrSetsaxattr {
            common: lr_common(TX_SETSAXATTR, 48),
            lr_foid: 0xA1A2A3A4A5A6A7A8,
            lr_size: 0xB1B2B3B4B5B6B7B8,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrSetsaxattr::SIZE);
        assert_eq!(LrSetsaxattr::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_setsaxattr_byteswap() {
        let rec = LrSetsaxattr {
            common: lr_common(TX_SETSAXATTR, 48),
            lr_foid: 0xA1A2A3A4A5A6A7A8,
            lr_size: 0xB1B2B3B4B5B6B7B8,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_acl_v0_roundtrip() {
        let rec = LrAclV0 {
            common: lr_common(TX_ACL_V0, 48),
            lr_foid: 0xC1C2C3C4C5C6C7C8,
            lr_aclcnt: 0xD1D2D3D4D5D6D7D8,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrAclV0::SIZE);
        assert_eq!(LrAclV0::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_acl_v0_byteswap() {
        let rec = LrAclV0 {
            common: lr_common(TX_ACL_V0, 48),
            lr_foid: 0xC1C2C3C4C5C6C7C8,
            lr_aclcnt: 0xD1D2D3D4D5D6D7D8,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_acl_roundtrip() {
        let rec = LrAcl {
            common: lr_common(TX_ACL, 80),
            lr_foid: 0xE1E2E3E4E5E6E7E8,
            lr_aclcnt: 4,
            lr_domcnt: 2,
            lr_fuidcnt: 3,
            lr_acl_bytes: 96,
            lr_acl_flags: 0xF1F2F3F4F5F6F7F8,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrAcl::SIZE);
        assert_eq!(LrAcl::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_acl_byteswap() {
        let rec = LrAcl {
            common: lr_common(TX_ACL, 80),
            lr_foid: 0xE1E2E3E4E5E6E7E8,
            lr_aclcnt: 4,
            lr_domcnt: 2,
            lr_fuidcnt: 3,
            lr_acl_bytes: 96,
            lr_acl_flags: 0xF1F2F3F4F5F6F7F8,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_acl_create_roundtrip() {
        let rec = LrAclCreate {
            lr_create: LrCreate {
                common: lr_common(TX_CREATE_ACL, 144),
                lr_doid: 0x1111111122222222,
                lr_foid: 0x3333333344444444,
                lr_mode: 0o100644,
                lr_uid: 0x5555555566666666,
                lr_gid: 0x7777777788888888,
                lr_gen: 0x99999999AAAABBBB,
                lr_crtime: [0xCCCCCCCDDDDDEEEE, 0xFFFFFFFF00000000],
                lr_rdev: 0x1122334455667788,
            },
            lr_aclcnt: 4,
            lr_domcnt: 2,
            lr_fuidcnt: 3,
            lr_acl_bytes: 96,
            lr_acl_flags: 0x123456789ABCDEF0,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrAclCreate::SIZE);
        assert_eq!(LrAclCreate::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_acl_create_byteswap() {
        let rec = LrAclCreate {
            lr_create: LrCreate {
                common: lr_common(TX_CREATE_ACL, 144),
                lr_doid: 0x1111111122222222,
                lr_foid: 0x3333333344444444,
                lr_mode: 0o100644,
                lr_uid: 0x5555555566666666,
                lr_gid: 0x7777777788888888,
                lr_gen: 0x99999999AAAABBBB,
                lr_crtime: [0xCCCCCCCDDDDDEEEE, 0xFFFFFFFF00000000],
                lr_rdev: 0x1122334455667788,
            },
            lr_aclcnt: 4,
            lr_domcnt: 2,
            lr_fuidcnt: 3,
            lr_acl_bytes: 96,
            lr_acl_flags: 0x123456789ABCDEF0,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }

    #[test]
    fn lr_clone_range_roundtrip() {
        let rec = LrCloneRange {
            common: lr_common(TX_CLONE_RANGE, 72),
            lr_foid: 0x0102030405060708,
            lr_offset: 0x1000,
            lr_length: 0x20000,
            lr_blksz: 0x8000,
            lr_nbps: 3,
        };
        let bytes = rec.to_bytes();
        assert_eq!(bytes.len(), LrCloneRange::SIZE);
        assert_eq!(LrCloneRange::from_bytes(&bytes), rec);
    }

    #[test]
    fn lr_clone_range_byteswap() {
        let rec = LrCloneRange {
            common: lr_common(TX_CLONE_RANGE, 72),
            lr_foid: 0x0102030405060708,
            lr_offset: 0x1000,
            lr_length: 0x20000,
            lr_blksz: 0x8000,
            lr_nbps: 3,
        };
        let mut sw = rec;
        sw.byteswap();
        assert_ne!(sw, rec);
        sw.byteswap();
        assert_eq!(sw, rec);
    }
}
