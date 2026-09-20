//! The block pointer (`blkptr_t`) and device vector (`dva_t`), dual
//! representation.
//!
//! The **raw** side (`DvaRaw`, [`BlkPtrRaw`]) is a `#[repr(C)]` mirror with a
//! byte-identical layout to the OpenZFS C types (`include/sys/spa.h`) — this is
//! what is written to / read from storage. The **safe** side ([`Dva`],
//! [`BlkPtr`]) carries the decoded fields and is bridged by `from_raw` /
//! `to_raw`. The invariant (unit-tested) is that the raw form round-trips
//! without changing a single byte.
//!
//! # Bit-field encoding (little-endian `BF64_GET` / `BF64_GET_SB`)
//!
//! `BF64_GET(x, low, len)   = (x >> low) & ((1 << len) - 1)`
//! `BF64_GET_SB(x, low, len, shift, bias) = (((x >> low) & ((1 << len) - 1)) + bias) << shift`
//!
//! **`dva_t`** (`dva_word[2]`):
//! - `asize`  = word0 bits 0–23, `<< 9` (SPA_MINBLOCKSHIFT);
//! - `vdev`   = word0 bits 32–55;
//! - `offset` = word1 bits 0–62, `<< 9`;
//! - `gang`   = word1 bit 63.
//!
//! **`blk_prop`**:
//! - `lsize`     = bits 0–15 (`+1` bias, `<< 9`; field 0 ⇒ size 0 / hole sentinel);
//! - `psize`     = bits 16–31 (`+1` bias, `<< 9`; field 0 ⇒ size 0 / hole sentinel);
//! - `compress`  = bits 32–38;
//! - `embedded`  = bit 39;
//! - `checksum`  = bits 40–47;
//! - `type`      = bits 48–55;
//! - `level`     = bits 56–60;
//! - `crypt`     = bit 61;
//! - `dedup`     = bit 62.

use crate::chksum::{ZioChecksum, ZioCksum};
use crate::compress::ZioCompress;

// ─────────────────────────────────────────────────────────────────────
// DVA bit positions (dva_t)
// ─────────────────────────────────────────────────────────────────────

/// `SPA_MINBLOCKSHIFT` — the minimum block size shift (512 bytes).
pub const SPA_MINBLOCKSHIFT: u32 = 9;
/// `SPA_VDEVSHIFT` — the vdev-id shift within a `dva_t`.
pub const SPA_VDEVSHIFT: u32 = 9;
/// `SPA_VDEVBITS` — the number of bits reserved for the vdev id.
pub const SPA_VDEVBITS: u32 = 24;

// ─────────────────────────────────────────────────────────────────────
// Dva — the raw (C-ABI) device vector
// ─────────────────────────────────────────────────────────────────────

/// The C `dva_t` — two `uint64_t` words. `#[repr(C)]`, byte-identical to C.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DvaRaw {
    /// `dva_word[0]`: `asize` (bits 0–23, `<<9`) and `vdev` (bits 32–55).
    pub word0: u64,
    /// `dva_word[1]`: `offset` (bits 0–62, `<<9`) and `gang` (bit 63).
    pub word1: u64,
}

impl DvaRaw {
    /// A zeroed (empty) device vector.
    pub const EMPTY: Self = Self { word0: 0, word1: 0 };

    /// `DVA_IS_EMPTY` — both words are zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.word0 == 0 && self.word1 == 0
    }

    /// `asize` (allocated size), unshifted back to bytes.
    #[must_use]
    pub const fn asize(self) -> u64 {
        ((self.word0 & ((1u64 << 24) - 1)) as u64) << SPA_MINBLOCKSHIFT
    }

    /// `vdev` id.
    #[must_use]
    pub const fn vdev(self) -> u64 {
        (self.word0 >> 32) & ((1u64 << SPA_VDEVBITS) - 1)
    }

    /// `offset` within the vdev, unshifted back to bytes.
    #[must_use]
    pub const fn offset(self) -> u64 {
        (self.word1 & ((1u64 << 63) - 1)) << SPA_MINBLOCKSHIFT
    }

    /// `gang` flag.
    #[must_use]
    pub const fn gang(self) -> bool {
        self.word1 & (1u64 << 63) != 0
    }
}

// ─────────────────────────────────────────────────────────────────────
// Dva — the safe view
// ─────────────────────────────────────────────────────────────────────

/// The safe view of a `dva_t`: `asize` (bytes), `vdev`, `offset` (bytes),
/// `gang`. Round-trips byte-identically through [`DvaRaw`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dva {
    /// Allocated size in bytes (a multiple of the min block size, or 0).
    pub asize: u64,
    /// The vdev id.
    pub vdev: u64,
    /// Offset within the vdev in bytes.
    pub offset: u64,
    /// The gang flag.
    pub gang: bool,
}

impl Dva {
    /// An empty (unallocated) device vector.
    pub const EMPTY: Self = Self {
        asize: 0,
        vdev: 0,
        offset: 0,
        gang: false,
    };

    /// Decode from the raw C form.
    #[must_use]
    pub const fn from_raw(raw: DvaRaw) -> Self {
        Self {
            asize: raw.asize(),
            vdev: raw.vdev(),
            offset: raw.offset(),
            gang: raw.gang(),
        }
    }

    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> DvaRaw {
        DvaRaw {
            word0: (self.asize >> SPA_MINBLOCKSHIFT) | (self.vdev << 32),
            word1: (self.offset >> SPA_MINBLOCKSHIFT) | ((if self.gang { 1u64 } else { 0 }) << 63),
        }
    }

    /// `DVA_IS_EMPTY` — `asize` is zero (a fully-zeroed `dva_t`).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.asize == 0 && self.vdev == 0 && self.offset == 0 && !self.gang
    }
}

impl Default for Dva {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl From<DvaRaw> for Dva {
    fn from(raw: DvaRaw) -> Self {
        Self::from_raw(raw)
    }
}

impl From<Dva> for DvaRaw {
    fn from(d: Dva) -> Self {
        d.to_raw()
    }
}

// ─────────────────────────────────────────────────────────────────────
// BlkPtrRaw — the C `blkptr_t` (128 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `blkptr_t` — the on-disk block pointer. `#[repr(C)]`, byte-identical
/// to the OpenZFS C type (128 bytes).
///
/// ```text
/// dva_t blk_dva[3];
/// uint64_t blk_prop;
/// uint64_t blk_prop2;
/// uint64_t blk_pad;
/// uint64_t blk_birth_word[2];
/// uint64_t blk_fill;
/// zio_cksum_t blk_cksum;   // 32 bytes
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct BlkPtrRaw {
    /// `blk_dva[0..3]` — the device vectors (primary + two for gang/raidz).
    pub blk_dva: [DvaRaw; 3],
    /// `blk_prop` — the encoded size/compress/checksum/type/level bits.
    pub blk_prop: u64,
    /// `blk_prop2` — reserved / second property word.
    pub blk_prop2: u64,
    /// `blk_pad` — reserved padding word.
    pub blk_pad: u64,
    /// `blk_birth_word[0..2]` — birth txg (64-bit) and high-order field.
    pub blk_birth_word: [u64; 2],
    /// `blk_fill` — the block fill (e.g. for dedup / compression).
    pub blk_fill: u64,
    /// `blk_cksum` — the 256-bit checksum digest (32 bytes).
    pub blk_cksum: [u8; 32],
}

/// `BPE_PAYLOAD_SIZE` — the bytes of inline payload an embedded block pointer
/// (`SPA_FEATURE_EMBEDDED_DATA`) carries: all 16 words of the block pointer
/// EXCEPT word 6 (`blk_prop`) and word 10 (`blk_birth_word[1]`) = 14 words
/// × 8 = 112 bytes (C `BPE_NUM_WORDS` / `BPE_PAYLOAD_SIZE`, `include/sys/spa.h`).
pub const BPE_PAYLOAD_SIZE: usize = 112;

impl BlkPtrRaw {
    /// A zeroed block pointer (a hole).
    pub const ZERO: Self = Self {
        blk_dva: [DvaRaw::EMPTY; 3],
        blk_prop: 0,
        blk_prop2: 0,
        blk_pad: 0,
        blk_birth_word: [0; 2],
        blk_fill: 0,
        blk_cksum: [0u8; 32],
    };

    // -- embedded payload (SPA_FEATURE_EMBEDDED_DATA) ---------------------

    /// `BPE_GET_LSIZE` (C `include/sys/spa.h`): the embedded logical size in
    /// **bytes** — `BF64_GET_SB(blk_prop, 0, 25, 0, 1)`, i.e. bits 0–24 plus a
    /// `+1` bias (no `SPA_MINBLOCKSHIFT` shift, unlike the normal block).
    #[must_use]
    pub const fn bpe_lsize(&self) -> u64 {
        ((self.blk_prop >> 0) & ((1u64 << 25) - 1)) + 1
    }

    /// `BPE_GET_PSIZE` (C `include/sys/spa.h`): the embedded stored (physical)
    /// size in **bytes** — `BF64_GET_SB(blk_prop, 25, 7, 0, 1)`, i.e. bits
    /// 25–31 plus a `+1` bias (no `SPA_MINBLOCKSHIFT` shift).
    #[must_use]
    pub const fn bpe_psize(&self) -> u64 {
        ((self.blk_prop >> 25) & 0x7F) + 1
    }

    /// `BP_GET_COMPRESS` — the embedded compression value (bits 32–38; the
    /// same field a normal block uses, so `BP_GET_COMPRESS` applies verbatim).
    #[must_use]
    pub const fn bpe_compress(&self) -> u8 {
        ((self.blk_prop >> 32) & 0x7F) as u8
    }

    /// The inline payload (C `BPE_IS_PAYLOADWORD` / `decode_embedded_bp_
    /// compressed`): the 14 payload words of the block pointer — all 16 EXCEPT
    /// word 6 (`blk_prop`) and word 10 (`blk_birth_word[1]`) — in order,
    /// little-endian (a word's low byte is its first payload byte), 112 bytes.
    ///
    /// The block pointer's device vector (`blk_dva`) words are *not* an
    /// address here; they carry payload data (that is why an embedded block
    /// reads as if it pointed at a bogus vdev when followed as a normal bp).
    #[must_use]
    pub fn bpe_payload(&self) -> [u8; BPE_PAYLOAD_SIZE] {
        let mut out = [0u8; BPE_PAYLOAD_SIZE];
        // words 0–5: the three DVAs (`dva_word[0]`/`dva_word[1]` each).
        for i in 0..3 {
            out[i * 16..i * 16 + 8].copy_from_slice(&self.blk_dva[i].word0.to_le_bytes());
            out[i * 16 + 8..i * 16 + 16].copy_from_slice(&self.blk_dva[i].word1.to_le_bytes());
        }
        // word 7 (`blk_prop2`), word 8 (`blk_pad`), word 9 (`blk_birth_word[0]`).
        out[48..56].copy_from_slice(&self.blk_prop2.to_le_bytes());
        out[56..64].copy_from_slice(&self.blk_pad.to_le_bytes());
        out[64..72].copy_from_slice(&self.blk_birth_word[0].to_le_bytes());
        // word 10 (`blk_birth_word[1]`) is NOT a payload word — skipped.
        // word 11 (`blk_fill`).
        out[72..80].copy_from_slice(&self.blk_fill.to_le_bytes());
        // words 12–15 (`blk_cksum`, the 32-byte digest).
        out[80..112].copy_from_slice(&self.blk_cksum);
        out
    }
}

// ─────────────────────────────────────────────────────────────────────
// BlkPtr — the safe view
// ─────────────────────────────────────────────────────────────────────

/// The safe view of a [`BlkPtrRaw`]: the decoded `dva`s and the decoded
/// `blk_prop` fields.
///
/// The option-valued fields (`compress`, `checksum`, `type`, `level`) are
/// stored as **raw `u8`** so that *any* on-disk value round-trips byte-
/// identically (an out-of-range value decodes to `None` via the accessors but
/// is preserved exactly). This is what makes `from_raw(&x.to_raw()) == x` hold
/// for the full option surface, including values OpenZFS would reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlkPtr {
    /// The three device vectors.
    pub blk_dva: [Dva; 3],
    /// Logical block size, in bytes (shifted by `SPA_MINBLOCKSHIFT`).
    pub lsize: u64,
    /// Physical block size, in bytes (shifted by `SPA_MINBLOCKSHIFT`).
    pub psize: u64,
    /// `bp_compress` — the raw compression value.
    pub compress: u8,
    /// `BP_IS_EMBEDDED` — the block is embedded (checksum carried inline).
    pub embedded: bool,
    /// `bp_cksum` — the raw checksum value.
    pub checksum: u8,
    /// `bp_type` — the raw block type.
    pub type_: u8,
    /// `bp_level` — the raw indirect level.
    pub level: u8,
    /// `bp_crypt` — the encryption flag.
    pub crypt: bool,
    /// `bp_dedup` — the dedup flag.
    pub dedup: bool,
    /// `bp_byteorder` (bit 63 of `blk_prop`) — the block's byte order.
    ///
    /// OpenZFS stores the writing host's `ZFS_HOST_BYTEORDER` here (`1` on a
    /// little-endian host, `0` on a big-endian host; `include/sys/spa.h`
    /// L476/L629-636). It is exposed as a boolean **`true` = big-endian**
    /// (i.e. the on-disk bit is *clear*). On this little-endian host that is
    /// exactly the [`BlkPtr::should_byteswap`] condition: the checksum
    /// algorithm must run its big-endian (byteswap) variant and any carried
    /// `zio_cksum_t` / `zio_eck_t` words must be byte-swapped.
    pub byteorder: bool,
    /// `blk_prop2` (reserved).
    pub prop2: u64,
    /// `blk_pad` (reserved).
    pub pad: u64,
    /// `blk_birth_word` (birth txg + high field).
    pub birth_word: [u64; 2],
    /// `blk_fill`.
    pub fill: u64,
    /// `blk_cksum` — the 256-bit digest.
    pub cksum: ZioCksum,
}

impl BlkPtr {
    /// A zeroed (hole) block pointer.
    pub const ZERO: Self = Self {
        blk_dva: [Dva::EMPTY; 3],
        lsize: 0,
        psize: 0,
        compress: 0,
        embedded: false,
        checksum: 0,
        type_: 0,
        level: 0,
        crypt: false,
        dedup: false,
        byteorder: false,
        prop2: 0,
        pad: 0,
        birth_word: [0; 2],
        fill: 0,
        cksum: ZioCksum::ZERO,
    };

    // -- bit-field helpers (BF64_GET / BF64_GET_SB) --------------------

    const fn bf64_get(x: u64, low: u32, len: u32) -> u64 {
        (x >> low) & ((1u64 << len) - 1)
    }

    /// `BP_IS_EMBEDDED`.
    #[must_use]
    pub const fn is_embedded(self) -> bool {
        self.embedded
    }

    /// `BP_IS_HOLE` — not embedded and the identity (`blk_dva[0]`) is empty.
    #[must_use]
    pub const fn is_hole(self) -> bool {
        !self.embedded && self.blk_dva[0].is_empty()
    }

    /// The checksum value decoded as a known [`ZioChecksum`] (if any).
    #[must_use]
    pub const fn checksum_typed(self) -> Option<ZioChecksum> {
        ZioChecksum::from_u8(self.checksum)
    }

    /// The compression value decoded as a known [`ZioCompress`] (if any).
    #[must_use]
    pub const fn compress_typed(self) -> Option<ZioCompress> {
        ZioCompress::from_u8(self.compress)
    }

    /// `BP_SHOULD_BYTESWAP` (`include/sys/spa.h` L636): whether the checksum
    /// must be computed with the big-endian (byteswap) variant.
    ///
    /// On a little-endian host (this build, rule #9) this is true exactly
    /// when the block was written on a big-endian host — i.e. when the
    /// on-disk byte-order bit is clear (`self.byteorder`). The native
    /// (little-endian) data case (`byteorder == false`) needs no swap.
    #[must_use]
    pub const fn should_byteswap(self) -> bool {
        self.byteorder
    }

    /// `blkptr_auth_buf_t` (`include/sys/zio_crypt.h`) — the 32 bytes of
    /// associated data that bind an encrypted block to its block pointer
    /// (the GCM AAD of the [`crate::crypt::CryptoContext`]): the portable
    /// `blk_prop` word (OpenZFS `BP_PORTABLE_MASK`), the first 16 bytes of
    /// the `blk_cksum` digest, and 8 reserved zero bytes.
    ///
    /// `blk_prop` is emitted in the host little-endian byte order, matching
    /// the C struct bytes on a little-endian host (rule #9).
    #[must_use]
    pub fn auth_buf(self) -> [u8; 32] {
        let raw = self.to_raw();
        // `BP_PORTABLE_MASK`: compress (32–38) | embedded (39) | checksum
        // (40–47) | type (48–55) | level (56–60) | crypt (61) | dedup (62).
        let portable = raw.blk_prop & (((1u64 << 31) - 1) << 32);
        let mut ab = [0u8; 32];
        ab[0..8].copy_from_slice(&portable.to_le_bytes());
        ab[8..24].copy_from_slice(&raw.blk_cksum[..16]);
        ab
    }

    // -- decode / encode ------------------------------------------------

    /// Decode from the raw C form.
    #[must_use]
    pub const fn from_raw(raw: BlkPtrRaw) -> Self {
        let p = raw.blk_prop;
        Self {
            blk_dva: [
                Dva::from_raw(raw.blk_dva[0]),
                Dva::from_raw(raw.blk_dva[1]),
                Dva::from_raw(raw.blk_dva[2]),
            ],
            // `BP_GET_LSIZE`/`BP_GET_PSIZE` carry bias+1:  real = (field + 1)
            // << SPA_MINBLOCKSHIFT. (Matches the `DDK_GET_LSIZE` convention in
            // `ddt.rs` and OpenZFS `include/sys/spa.h` L412-424.)
            lsize: (Self::bf64_get(p, 0, 16) + 1) << SPA_MINBLOCKSHIFT,
            psize: (Self::bf64_get(p, 16, 16) + 1) << SPA_MINBLOCKSHIFT,
            compress: Self::bf64_get(p, 32, 7) as u8,
            embedded: p & (1 << 39) != 0,
            checksum: Self::bf64_get(p, 40, 8) as u8,
            type_: Self::bf64_get(p, 48, 8) as u8,
            level: Self::bf64_get(p, 56, 5) as u8,
            crypt: p & (1 << 61) != 0,
            dedup: p & (1 << 62) != 0,
            // `BP_GET_BYTEORDER` (bit 63): code 1 = little-endian, code 0 =
            // big-endian. We expose `true` = big-endian, i.e. bit *clear*.
            byteorder: p & (1 << 63) == 0,
            prop2: raw.blk_prop2,
            pad: raw.blk_pad,
            birth_word: raw.blk_birth_word,
            fill: raw.blk_fill,
            cksum: ZioCksum::from_bytes(raw.blk_cksum),
        }
    }

    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> BlkPtrRaw {
        let mut p = 0u64;
        // `BP_SET_LSIZE`/`BP_SET_PSIZE` carry bias+1:  field = (real >> 9) - 1.
        // A hole / sub-minimum size (0) saturates to field 0 rather than
        // underflowing, keeping an all-zero `blk_prop` for `BlkPtr::ZERO`
        // (same convention as `DdtKey::encode` in `ddt.rs`).
        let lsize = if self.lsize == 0 {
            0
        } else {
            (self.lsize >> SPA_MINBLOCKSHIFT) - 1
        };
        let psize = if self.psize == 0 {
            0
        } else {
            (self.psize >> SPA_MINBLOCKSHIFT) - 1
        };
        p |= lsize & 0xFFFF;
        p |= (psize & 0xFFFF) << 16;
        // NB: parenthesize the mask before shifting — in Rust `<<` binds tighter
        // than `&`, so `x & 0x7F << 32` would (wrongly) be `x & (0x7F << 32)`.
        p |= ((self.compress as u64) & 0x7F) << 32;
        p |= (if self.embedded { 1u64 } else { 0 }) << 39;
        p |= ((self.checksum as u64) & 0xFF) << 40;
        p |= ((self.type_ as u64) & 0xFF) << 48;
        p |= ((self.level as u64) & 0x1F) << 56;
        p |= (if self.crypt { 1u64 } else { 0 }) << 61;
        p |= (if self.dedup { 1u64 } else { 0 }) << 62;
        // `bp_byteorder` (bit 63): code 1 = little-endian (native on this LE
        // host, `byteorder == false`), code 0 = big-endian (`byteorder == true`).
        p |= if self.byteorder { 0 } else { 1u64 << 63 };

        BlkPtrRaw {
            blk_dva: [
                self.blk_dva[0].to_raw(),
                self.blk_dva[1].to_raw(),
                self.blk_dva[2].to_raw(),
            ],
            blk_prop: p,
            blk_prop2: self.prop2,
            blk_pad: self.pad,
            blk_birth_word: self.birth_word,
            blk_fill: self.fill,
            blk_cksum: self.cksum.as_bytes(),
        }
    }

    /// The identity (first) device vector.
    #[must_use]
    pub const fn identity(&self) -> Dva {
        self.blk_dva[0]
    }

    // -- gang / raidz predicates (OpenZFS `BP_*`) -------------------------
    /// `BP_IS_GANG` — the block is a **gang** (multi-DVA) block: not embedded
    /// and the identity DVA carries the gang bit. A gang block is stored
    /// across several independent legs (the multi-copy / raidz case).
    #[must_use]
    pub const fn is_gang(self) -> bool {
        !self.embedded && self.blk_dva[0].gang
    }

    /// `BP_IS_RAIDZ` — the block is raidz / draid: the primary DVA's allocated
    /// size exceeds the block's physical size (the data + parity are spread
    /// across the legs).
    ///
    /// **Assumes no block compression** (the C `BP_IS_RAIDZ` comment says so).
    #[must_use]
    pub const fn is_raidz(self) -> bool {
        self.blk_dva[0].asize > self.psize
    }

    /// `BP_GET_NDVAS` — the number of valid (non-empty) device vectors. The
    /// third DVA is excluded when the block uses the crypt slot, because in
    /// that case it holds the encrypted key / MAC rather than a data leg.
    ///
    /// Note: the C macro excludes the third DVA for `BP_IS_ENCRYPTED`, which
    /// also consults the DMU object type; this reference uses the `crypt`
    /// property bit (the practical discriminator), so encrypted and
    /// authenticated blocks behave identically here.
    #[must_use]
    pub const fn n_dvas(self) -> u32 {
        if self.embedded {
            return 0;
        }
        let dva2 = self.blk_dva[2].asize != 0;
        let third = if self.crypt { false } else { dva2 };
        (self.blk_dva[0].asize != 0) as u32 + (self.blk_dva[1].asize != 0) as u32 + third as u32
    }

    /// `BP_COUNT_GANG` — the number of gang legs (the DVAs carrying the gang
    /// bit). The third DVA is excluded when the block uses the crypt slot
    /// (see [`BlkPtr::n_dvas`]).
    #[must_use]
    pub const fn count_gang(self) -> u32 {
        if self.embedded {
            return 0;
        }
        let third = if self.crypt {
            0u32
        } else {
            self.blk_dva[2].gang as u32
        };
        self.blk_dva[0].gang as u32 + self.blk_dva[1].gang as u32 + third
    }
}

impl Default for BlkPtr {
    fn default() -> Self {
        Self::ZERO
    }
}

impl From<BlkPtrRaw> for BlkPtr {
    fn from(raw: BlkPtrRaw) -> Self {
        Self::from_raw(raw)
    }
}

impl From<BlkPtr> for BlkPtrRaw {
    fn from(bp: BlkPtr) -> Self {
        bp.to_raw()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::fletcher4_compute;

    #[test]
    fn raw_layout_sizes() {
        // zio_cksum_t == 32, dva_t == 16, blkptr_t == 128.
        assert_eq!(core::mem::size_of::<ZioCksum>(), 32);
        assert_eq!(core::mem::size_of::<DvaRaw>(), 16);
        assert_eq!(core::mem::size_of::<BlkPtrRaw>(), 128);
    }

    #[test]
    fn dva_roundtrip() {
        let d = Dva {
            asize: 16 * 1024,
            vdev: 3,
            offset: 128 * 1024,
            gang: true,
        };
        let raw = d.to_raw();
        let back = Dva::from_raw(raw);
        assert_eq!(back, d);
    }

    #[test]
    fn dva_empty() {
        let d = Dva::EMPTY;
        assert!(d.is_empty());
        let raw = d.to_raw();
        assert!(raw.is_empty());
        assert_eq!(Dva::from_raw(raw), d);
    }

    #[test]
    fn blkptr_roundtrip_full_surface() {
        // A fully-populated block pointer exercising every field, including an
        // out-of-range checksum value (15) that must still round-trip.
        let mut bp = BlkPtr {
            blk_dva: [
                Dva {
                    asize: 16384,
                    vdev: 1,
                    offset: 65536,
                    gang: false,
                },
                Dva {
                    asize: 16384,
                    vdev: 2,
                    offset: 131072,
                    gang: false,
                },
                Dva {
                    asize: 16384,
                    vdev: 3,
                    offset: 196608,
                    gang: true,
                },
            ],
            lsize: 65536,
            psize: 16384,
            compress: 15, // lz4 — recognized, out of the "implemented" set
            embedded: true,
            checksum: 7, // fletcher4
            type_: 2,
            level: 3,
            crypt: false,
            dedup: true,
            byteorder: false,
            prop2: 0xABCD,
            pad: 0,
            birth_word: [100, 0],
            fill: 7,
            cksum: ZioCksum::ZERO,
        };

        let raw = bp.to_raw();
        let back = BlkPtr::from_raw(raw);
        assert_eq!(back, bp, "blkptr must round-trip byte-identically");

        // The typed accessors recognize the values.
        assert_eq!(back.checksum_typed(), Some(ZioChecksum::Fletcher4));
        assert_eq!(back.compress_typed(), Some(ZioCompress::Lz4));
        assert!(back.is_embedded());
        assert!(!back.is_hole());
        bp.embedded = false;
        bp.blk_dva[0] = Dva::EMPTY;
        assert!(bp.is_hole());
    }

    #[test]
    fn blkptr_unknown_checksum_preserved_but_rejected() {
        // A blkptr naming a *known-but-unimplemented* checksum (fletcher2 = 6)
        // is recognized (decodes to a known value) but the transform is
        // rejected. (fletcher4/sha256/sha512/skein/edonr/blake3 are now all
        // implemented; fletcher2, zilog, zilog2 and noparity are not.)
        let bp = BlkPtr {
            checksum: ZioChecksum::Fletcher2.as_u8(),
            ..BlkPtr::ZERO
        };
        let raw = bp.to_raw();
        let back = BlkPtr::from_raw(raw);
        // The checksum field is the point of this test; compare it (not the
        // whole struct) since this is a `ZERO`-based (hole) pointer whose
        // `lsize`/`psize` encode to the field-0 sentinel that decodes to 512.
        assert_eq!(back.checksum, bp.checksum);
        assert_eq!(back.checksum_typed(), Some(ZioChecksum::Fletcher2));
        assert!(
            !back
                .checksum_typed()
                .map(|c| c.is_implemented())
                .unwrap_or(false),
            "fletcher2 must be recognized and rejected, not misread"
        );
    }

    #[test]
    fn blkptr_carries_a_fletcher4_digest() {
        // A blkptr can carry the fletcher4 digest over its (final) data.
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let zc = fletcher4_compute(&data);
        let bp = BlkPtr {
            cksum: zc,
            ..BlkPtr::ZERO
        };
        let raw = bp.to_raw();
        assert_eq!(raw.blk_cksum, zc.as_bytes());
        let back = BlkPtr::from_raw(raw);
        assert_eq!(back.cksum, zc);
    }

    #[test]
    fn size_bits_are_independently_encodable() {
        // lsize and psize are independent 16-bit shifted fields.
        let bp = BlkPtr {
            lsize: 1 << 20,
            psize: 1 << 16,
            ..BlkPtr::ZERO
        };
        let raw = bp.to_raw();
        // lsize occupies the low 16 bits: (2^20 >> 9) - 1 = 2^11 - 1 (bias +1).
        assert_eq!(raw.blk_prop & 0xFFFF, (1 << 11) - 1);
        // psize occupies bits 16–31: (2^16 >> 9) - 1 = 2^7 - 1, `<< 16`.
        assert_eq!((raw.blk_prop >> 16) & 0xFFFF, (1 << 7) - 1);
        let back = BlkPtr::from_raw(raw);
        assert_eq!(back.lsize, 1 << 20);
        assert_eq!(back.psize, 1 << 16);
    }

    #[test]
    fn blkptr_byteorder_bit63_roundtrip() {
        // `bp_byteorder` lives in bit 63 of `blk_prop`. On-disk code 1 =
        // little-endian (`byteorder == false`), code 0 = big-endian
        // (`byteorder == true`). Both must round-trip byte-identically and
        // drive `should_byteswap` correctly on this LE host.
        let le = BlkPtr {
            byteorder: false,
            ..BlkPtr::ZERO
        };
        let raw_le = le.to_raw();
        assert!(raw_le.blk_prop & (1u64 << 63) != 0, "LE block: bit 63 set");
        assert_eq!(BlkPtr::from_raw(raw_le).byteorder, le.byteorder);
        assert!(!le.should_byteswap());

        let be = BlkPtr {
            byteorder: true,
            ..BlkPtr::ZERO
        };
        let raw_be = be.to_raw();
        assert!(
            raw_be.blk_prop & (1u64 << 63) == 0,
            "BE block: bit 63 clear"
        );
        assert_eq!(BlkPtr::from_raw(raw_be).byteorder, be.byteorder);
        assert!(be.should_byteswap());
    }

    #[test]
    fn auth_buf_is_32_bytes_of_prop_cksum_pad() {
        let zc = fletcher4_compute(&[9u8; 32]);
        let bp = BlkPtr {
            checksum: ZioChecksum::Fletcher4.as_u8(),
            crypt: true,
            cksum: zc,
            ..BlkPtr::ZERO
        };
        let ab = bp.auth_buf();
        assert_eq!(ab.len(), 32);
        // Bytes 0–7: the portable `blk_prop` word (little-endian). The
        // portable bits are compress(32–38)|embedded(39)|checksum(40–47) |
        // type(48–55)|level(56–60)|crypt(61)|dedup(62); here only checksum
        // (0x7 << 40) and crypt (1 << 61) are set.
        let prop = (0x7u64 << 40) | (1u64 << 61);
        assert_eq!(&ab[0..8], &prop.to_le_bytes());
        // Bytes 8–23: the first 16 bytes of the digest.
        assert_eq!(&ab[8..24], &zc.as_bytes()[..16]);
        // Bytes 24–31: reserved padding (zero).
        assert!(ab[24..32].iter().all(|&b| b == 0));
    }

    // -- gang / raidz predicates -----------------------------------------

    #[test]
    fn gang_predicates_match_c_semantics() {
        // A 3-leg gang block, unencrypted: all three DVAs valid + ganged.
        let bp = BlkPtr {
            blk_dva: [
                Dva {
                    asize: 1 << 16,
                    vdev: 0,
                    offset: 0x1000,
                    gang: true,
                },
                Dva {
                    asize: 1 << 16,
                    vdev: 1,
                    offset: 0x2000,
                    gang: true,
                },
                Dva {
                    asize: 1 << 16,
                    vdev: 2,
                    offset: 0x3000,
                    gang: true,
                },
            ],
            lsize: 1 << 16,
            psize: 1 << 16,
            ..BlkPtr::ZERO
        };
        assert!(bp.is_gang());
        assert_eq!(bp.n_dvas(), 3);
        assert_eq!(bp.count_gang(), 3);
        // Not raidz (dva0.asize == psize).
        assert!(!bp.is_raidz());

        // A raidz block: the primary DVA's asize exceeds the block psize.
        let raidz = BlkPtr {
            blk_dva: [
                Dva {
                    asize: 2 * (1 << 16),
                    vdev: 0,
                    offset: 0,
                    gang: true,
                },
                Dva {
                    asize: 2 * (1 << 16),
                    vdev: 1,
                    offset: 0,
                    gang: true,
                },
                Dva::EMPTY,
            ],
            lsize: 1 << 16,
            psize: 1 << 16,
            ..BlkPtr::ZERO
        };
        assert!(raidz.is_gang());
        assert!(raidz.is_raidz());
        assert_eq!(raidz.count_gang(), 2);
        assert_eq!(raidz.n_dvas(), 2);
    }

    #[test]
    fn crypt_block_excludes_third_dva_from_counts() {
        // An encrypted gang block: the third DVA holds the key / MAC, so it is
        // excluded from the ndvas / gang counts even though it is valid +
        // ganged.
        let bp = BlkPtr {
            blk_dva: [
                Dva {
                    asize: 1 << 16,
                    vdev: 0,
                    offset: 0,
                    gang: true,
                },
                Dva {
                    asize: 1 << 16,
                    vdev: 1,
                    offset: 0,
                    gang: true,
                },
                Dva {
                    asize: 1 << 16,
                    vdev: 2,
                    offset: 0,
                    gang: true,
                },
            ],
            lsize: 1 << 16,
            psize: 1 << 16,
            crypt: true,
            ..BlkPtr::ZERO
        };
        assert!(bp.is_gang());
        assert_eq!(bp.n_dvas(), 2, "the encrypted third DVA is excluded");
        assert_eq!(bp.count_gang(), 2, "the encrypted third DVA is excluded");
    }

    #[test]
    fn embedded_and_hole_are_not_gang() {
        let embedded = BlkPtr {
            embedded: true,
            blk_dva: [
                Dva {
                    asize: 1 << 16,
                    vdev: 0,
                    offset: 0,
                    gang: true,
                },
                Dva::EMPTY,
                Dva::EMPTY,
            ],
            ..BlkPtr::ZERO
        };
        assert!(!embedded.is_gang());
        assert_eq!(embedded.n_dvas(), 0);
        assert_eq!(embedded.count_gang(), 0);

        let hole = BlkPtr::ZERO;
        assert!(!hole.is_gang());
        assert_eq!(hole.n_dvas(), 0);
        assert_eq!(hole.count_gang(), 0);
    }

    #[test]
    fn embedded_payload_and_sizes_match_c() {
        // `BPE_GET_LSIZE`/`PSIZE` carry a `+1` bias (raw bytes, no shift):
        // LSIZE 512 = raw bits 511, PSIZE 92 = raw bits 91.
        let raw = BlkPtrRaw {
            blk_dva: [
                DvaRaw {
                    word0: 0x11,
                    word1: 0x22,
                },
                DvaRaw {
                    word0: 0x33,
                    word1: 0x44,
                },
                DvaRaw {
                    word0: 0x55,
                    word1: 0x66,
                },
            ],
            blk_prop: 0x1FF | (0x5B << 25) | (0x0F << 32) | (1 << 39),
            blk_prop2: 0x0A_0B_0C_0D_0E_0F_10_11,
            blk_pad: 0x00_01_02_03_04_05_06_07,
            blk_birth_word: [0x10, 0x20],
            blk_fill: 0xFF,
            blk_cksum: [0u8; 32],
        };
        assert_eq!(raw.bpe_lsize(), 512, "LSIZE carries the +1 bias");
        assert_eq!(raw.bpe_psize(), 92, "PSIZE carries the +1 bias");
        assert_eq!(raw.bpe_compress(), 15, "Klaras LZ4 = zio_compress 15");

        // The 14 payload words in order, little-endian (word 6 + word 10
        // skipped): dva0.0, dva0.1, dva1.0, dva1.1, dva2.0, dva2.1, prop2,
        // pad, birth_word[0], fill, then the 32-byte checksum (words 12-15).
        let words: [u64; 10] = [
            0x11,
            0x22,
            0x33,
            0x44,
            0x55,
            0x66,
            raw.blk_prop2,
            raw.blk_pad,
            raw.blk_birth_word[0],
            raw.blk_fill,
        ];
        let payload = raw.bpe_payload();
        assert_eq!(payload.len(), BPE_PAYLOAD_SIZE);
        for (i, w) in words.iter().enumerate() {
            assert_eq!(
                &payload[i * 8..i * 8 + 8],
                w.to_le_bytes().as_slice(),
                "word {i}"
            );
        }
        assert_eq!(&payload[80..112], raw.blk_cksum.as_slice());
        // birth_word[0] (word 9) is a payload word; birth_word[1] (word 10)
        // is NOT. The blk_prop (word 6) is also excluded.
        let flat = payload.to_vec();
        assert!(flat
            .windows(8)
            .any(|w| w == raw.blk_birth_word[0].to_le_bytes()));
        assert!(!flat
            .windows(8)
            .any(|w| w == raw.blk_birth_word[1].to_le_bytes()));
    }

    #[test]
    fn embedded_decode_matches_the_klaras_obj34_blkptr() {
        // The actual Klaras obj-34 (MOS root child map) embedded blkptr:
        // LSIZE 512 (the microzap block), PSIZE 92 (LZ4: BE 0x58 = 88 payload
        // + 4 prefix), compress LZ4 (15).
        let klaras = BlkPtrRaw {
            blk_prop: 0x800d008fb60001ff,
            ..BlkPtrRaw::ZERO
        };
        assert_eq!(klaras.bpe_lsize(), 512);
        assert_eq!(klaras.bpe_psize(), 92);
        assert_eq!(klaras.bpe_compress(), 15);
    }
}
