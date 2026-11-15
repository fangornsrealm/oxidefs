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

    /// `BPE_SET_LSIZE` / `BPE_SET_PSIZE` (C `include/sys/spa.h`): set the
    /// embedded logical / physical size in **bytes** — lsize in bits 0–24,
    /// psize in bits 25–31, each with the `−1` bias (a 0 size stays field 0);
    /// every other `blk_prop` bit is preserved.
    pub fn bpe_set_sizes(&mut self, lsize: u64, psize: u64) {
        let l = if lsize == 0 { 0 } else { lsize - 1 };
        let p = if psize == 0 { 0 } else { psize - 1 };
        self.blk_prop =
            (self.blk_prop & 0xFFFF_FFFF_0000_0000) | (l & 0x01FF_FFFF) | ((p & 0x7F) << 25);
    }

    /// The inverse of [`Self::bpe_payload`] (C `encode_embedded_bp
    /// _compressed`, `module/zfs/blkptr.c`): pack a byte array (up to
    /// [`BPE_PAYLOAD_SIZE`]) into the 14 payload words — little-endian, in
    /// order, skipping word 6 (`blk_prop`) and word 10 (`blk_birth_word[1]`).
    ///
    /// Words past the payload are left untouched: the caller starts from a
    /// zeroed [`BlkPtrRaw`], as C starts from `memset(bp, 0, sizeof (*bp))`.
    ///
    /// # Panics
    ///
    /// Panics if `payload.len() > BPE_PAYLOAD_SIZE` (the C `ASSERT3U`).
    pub fn bpe_set_payload(&mut self, payload: &[u8]) {
        assert!(
            payload.len() <= BPE_PAYLOAD_SIZE,
            "embedded payload of {} bytes exceeds {}",
            payload.len(),
            BPE_PAYLOAD_SIZE
        );
        let mut word = 0u64;
        let mut word_idx = 0usize;
        for (i, &b) in payload.iter().enumerate() {
            word |= (b as u64) << ((i % 8) * 8);
            if i % 8 == 7 {
                self.store_payload_word(word_idx, word);
                word_idx += 1;
                word = 0;
            }
        }
        // Write the last partial word (C: `if (bp64 < bp + 1) *bp64 = w`).
        if payload.len() % 8 != 0 {
            self.store_payload_word(word_idx, word);
        }
    }

    /// Store payload word `i` (0..14) into the backing field — the inverse
    /// of the word order in [`Self::bpe_payload`].
    fn store_payload_word(&mut self, i: usize, word: u64) {
        match i {
            0..=5 => {
                if i % 2 == 0 {
                    self.blk_dva[i / 2].word0 = word;
                } else {
                    self.blk_dva[i / 2].word1 = word;
                }
            }
            6 => self.blk_prop2 = word,
            7 => self.blk_pad = word,
            8 => self.blk_birth_word[0] = word,
            9 => self.blk_fill = word,
            _ => {
                let off = (i - 10) * 8;
                self.blk_cksum[off..off + 8].copy_from_slice(&word.to_le_bytes());
            }
        }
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
    /// The `dva_t` bits the safe view does **not** reconstruct — per DVA:
    /// byte 0 = word0 bits 24–31, byte 1 = word0 bits 56–63 (undefined in the
    /// DVA format), byte 2 = word1 bits 55–62 (discarded by the `offset << 9`
    /// shift when the word carries payload, not a real offset).
    ///
    /// Zero for every regular block (the C `dva_t` never sets them), but
    /// **payload** for an embedded block pointer, whose DVA words carry the
    /// inline data: carried so that `from_raw` / `to_raw` round-trips an
    /// embedded blkptr byte-exactly (`decode_embedded_bp_compressed` sees
    /// the exact compressed bytes).
    pub dva_reserved: [u64; 3],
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
        dva_reserved: [0; 3],
    };

    // -- bit-field helpers (BF64_GET / BF64_GET_SB) --------------------

    const fn bf64_get(x: u64, low: u32, len: u32) -> u64 {
        (x >> low) & ((1u64 << len) - 1)
    }

    /// The `dva_t` bits the safe view does not reconstruct — word0 bits 24–31
    /// and 56–63 (undefined in the DVA format), plus word1 bits 55–62 (lost by
    /// the `offset << 9` shift when the word carries payload, not a real
    /// offset). Packed as byte 0 = word0 bits 24–31, byte 1 = word0 bits
    /// 56–63, byte 2 = word1 bits 55–62.
    const fn dva_reserved_bits(dva: DvaRaw) -> u64 {
        ((dva.word0 >> 24) & 0xFF)
            | (((dva.word0 >> 56) & 0xFF) << 8)
            | (((dva.word1 >> 55) & 0xFF) << 16)
    }

    /// Restore the DVA bits the safe view does not reconstruct (an embedded
    /// bp's payload).
    const fn apply_reserved(dva: DvaRaw, res: u64) -> DvaRaw {
        DvaRaw {
            word0: dva.word0 | ((res & 0xFF) << 24) | (((res >> 8) & 0xFF) << 56),
            word1: dva.word1 | (((res >> 16) & 0xFF) << 55),
        }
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
    ///
    /// This decodes the **8-bit** on-disk `blkprop` checksum byte
    /// (`BP_GET_CHECKSUM` = `BF64_GET(blk_prop, 40, 8)`,
    /// `include/sys/spa.h` L438) strictly — values `>=
    /// [`ZioChecksum::FUNCTIONS`] decode to `None`. The
    /// `ZIO_CHECKSUM_VERIFY` bit (bit 8) can **never** appear here: it lives
    /// only in the 16-bit *option* value, which is decoded by
    /// [`ZioChecksum::from_option_u16`], not this 8-bit byte.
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

    /// The raw `blk_dva[2]` words (the third device vector). For an encrypted
    /// block this slot is *not* an address — OpenZFS repurposes it to carry
    /// the per-block encryption salt (`dva_word[0]`) and the low 8 bytes of
    /// the IV (`dva_word[1]`) (`zio_crypt_encode_params_bp`). The safe view
    /// misreads it as `asize`/`vdev`/`offset`/`gang`, but the `dva_reserved`
    /// bits make the `from_raw` / `to_raw` round-trip byte-exact, so
    /// reconstructing the raw words recovers the salt / IV-low exactly.
    const fn raw_dva2(self) -> DvaRaw {
        Self::apply_reserved(self.blk_dva[2].to_raw(), self.dva_reserved[2])
    }

    /// The per-block encryption **salt** (8 bytes) — `blk_dva[2].dva_word[0]`
    /// (C `zio_crypt_decode_params_bp`), byte-swapped when the block was
    /// written on the opposite endianness (`BP_SHOULD_BYTESWAP`).
    ///
    /// The HKDF `info` for the per-block data-key derivation
    /// (`hkdf_sha512(master, NULL, salt, key_len)`).
    #[must_use]
    pub fn crypt_salt(self) -> [u8; 8] {
        let mut salt = self.raw_dva2().word0.to_le_bytes();
        if self.should_byteswap() {
            salt.reverse();
        }
        salt
    }

    /// The per-block encryption **IV** (12 bytes) — the low 8 bytes from
    /// `blk_dva[2].dva_word[1]` and the high 4 bytes from
    /// `BF64_GET(blk_fill, 32, 32)` (C `zio_crypt_decode_params_bp` /
    /// `BP_GET_IV2`), each word byte-swapped when `BP_SHOULD_BYTESWAP`.
    #[must_use]
    pub fn crypt_iv(self) -> [u8; 12] {
        let raw2 = self.raw_dva2();
        let mut lo = raw2.word1;
        let mut hi = (self.fill >> 32) as u32;
        if self.should_byteswap() {
            lo = lo.swap_bytes();
            hi = hi.swap_bytes();
        }
        let mut iv = [0u8; 12];
        iv[0..8].copy_from_slice(&lo.to_le_bytes());
        iv[8..12].copy_from_slice(&hi.to_le_bytes());
        iv
    }

    /// The per-block encryption **MAC** (16 bytes) — `blk_cksum.zc_word[2]`
    /// + `zc_word[3]` (C `zio_crypt_decode_mac_bp`), each word byte-swapped
    /// when `BP_SHOULD_BYTESWAP`. (The cipher itself verifies the tag against
    /// the buffer's trailing 16 bytes; this copy is what the checksum XORs
    /// with and what the DNODE / objset blocks authenticate.)
    #[must_use]
    pub fn crypt_mac(self) -> [u8; 16] {
        let w = self.cksum.as_words();
        let mut mac_lo = w[2];
        let mut mac_hi = w[3];
        if self.should_byteswap() {
            mac_lo = mac_lo.swap_bytes();
            mac_hi = mac_hi.swap_bytes();
        }
        let mut mac = [0u8; 16];
        mac[0..8].copy_from_slice(&mac_lo.to_le_bytes());
        mac[8..16].copy_from_slice(&mac_hi.to_le_bytes());
        mac
    }

    /// Store the per-block encryption **salt / IV / MAC** in the blkptr
    /// (`zio_crypt_encode_params_bp` + `zio_crypt_encode_mac_bp`): salt →
    /// `blk_dva[2].dva_word[0]`, IV-low → `dva_word[1]`, IV-high →
    /// `BF64_GET(blk_fill, 32, 32)`, MAC → `blk_cksum.zc_word[2..4]` — each
    /// byte-swapped when the block's byte order requires it. The write path
    /// calls this *after* deriving the key and encrypting, so the blkptr
    /// persists the exact parameters the reader needs to reconstruct them.
    pub fn set_crypt_params(&mut self, salt: [u8; 8], iv: [u8; 12], mac: [u8; 16]) {
        let mut salt_val = u64::from_le_bytes(salt);
        let mut iv_lo = u64::from_le_bytes(iv[0..8].try_into().unwrap());
        let mut iv_hi = u32::from_le_bytes(iv[8..12].try_into().unwrap());
        let mut mac_lo = u64::from_le_bytes(mac[0..8].try_into().unwrap());
        let mut mac_hi = u64::from_le_bytes(mac[8..16].try_into().unwrap());
        if self.should_byteswap() {
            salt_val = salt_val.swap_bytes();
            iv_lo = iv_lo.swap_bytes();
            iv_hi = iv_hi.swap_bytes();
            mac_lo = mac_lo.swap_bytes();
            mac_hi = mac_hi.swap_bytes();
        }
        let raw2 = DvaRaw {
            word0: salt_val,
            word1: iv_lo,
        };
        self.blk_dva[2] = Dva::from_raw(raw2);
        self.dva_reserved[2] = Self::dva_reserved_bits(raw2);
        self.fill = (self.fill & 0xFFFF_FFFF) | ((iv_hi as u64) << 32);
        let mut w = self.cksum.as_words();
        w[2] = mac_lo;
        w[3] = mac_hi;
        self.cksum = ZioCksum::from_words(w);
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
            dva_reserved: [
                Self::dva_reserved_bits(raw.blk_dva[0]),
                Self::dva_reserved_bits(raw.blk_dva[1]),
                Self::dva_reserved_bits(raw.blk_dva[2]),
            ],
        }
    }

    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> BlkPtrRaw {
        let mut p = 0u64;
        // `BP_SET_LSIZE`/`BP_SET_PSIZE` carry bias+1:  field = (real >> 9) - 1.
        // A hole / sub-minimum size (0, or 1–511 bytes) saturates to field 0
        // rather than underflowing, keeping an all-zero `blk_prop` for
        // `BlkPtr::ZERO` (same convention as `DdtKey::encode` in `ddt.rs`).
        let lsize = (self.lsize >> SPA_MINBLOCKSHIFT).saturating_sub(1);
        let psize = (self.psize >> SPA_MINBLOCKSHIFT).saturating_sub(1);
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
                // An embedded bp's DVA words carry payload: restore the word0
                // bits the DVA format does not define (zero for regular bps).
                Self::apply_reserved(self.blk_dva[0].to_raw(), self.dva_reserved[0]),
                Self::apply_reserved(self.blk_dva[1].to_raw(), self.dva_reserved[1]),
                Self::apply_reserved(self.blk_dva[2].to_raw(), self.dva_reserved[2]),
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
            dva_reserved: [0; 3], // a regular bp's DVA word0 undefined bits are 0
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
        // A blkptr naming an *unknown* checksum byte (200) is preserved
        // byte-for-byte and decodes to `None` (rejected on the I/O path,
        // never misread). After T1, all 12 known algorithms are
        // implemented — including fletcher2 / zilog / zilog2 / noparity.
        let bp = BlkPtr {
            checksum: 200,
            ..BlkPtr::ZERO
        };
        let raw = bp.to_raw();
        let back = BlkPtr::from_raw(raw);
        // The checksum field is the point of this test; compare it (not the
        // whole struct) since this is a `ZERO`-based (hole) pointer whose
        // `lsize`/`psize` encode to the field-0 sentinel that decodes to 512.
        assert_eq!(back.checksum, bp.checksum);
        assert_eq!(back.checksum_typed(), None);
        // A *known* checksum decodes to its variant and is accepted.
        let fp = BlkPtr {
            checksum: ZioChecksum::Fletcher2.as_u8(),
            ..BlkPtr::ZERO
        };
        let back = BlkPtr::from_raw(fp.to_raw());
        assert_eq!(back.checksum_typed(), Some(ZioChecksum::Fletcher2));
        assert!(ZioChecksum::Fletcher2.is_implemented());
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
    fn to_raw_saturates_sub_minblock_sizes() {
        // A non-zero lsize/psize below `SPA_MINBLOCKSIZE` (e.g. a 1-byte tail
        // block) must saturate to field 0 rather than underflowing
        // `(size >> SPA_MINBLOCKSHIFT) - 1`.
        let bp = BlkPtr {
            lsize: 1,
            psize: 511,
            ..BlkPtr::ZERO
        };
        let raw = bp.to_raw();
        assert_eq!(
            raw.blk_prop & 0xFFFF,
            0,
            "sub-512B lsize saturates to field 0"
        );
        assert_eq!(
            (raw.blk_prop >> 16) & 0xFFFF,
            0,
            "sub-512B psize saturates to field 0"
        );
        // `from_raw` decodes field 0 as `SPA_MINBLOCKSIZE` — the usual sub-
        // minimum boundary; the on-disk field (0) is what matters here.
        assert_eq!(BlkPtr::from_raw(raw).lsize, 512);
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
        // The actual Klaras obj-34 (MOS root child map) embedded blkptr, read
        // off the live vdev (zdb -dddd reports `EMBEDDED et=0 200L/5eP`):
        // LSIZE 512 (the microzap block), PSIZE 94 (LZ4: BE 0x5A = 90 payload
        // + 4 prefix), compress LZ4 (15). `BF64_GET_SB` carries a `+1` bias,
        // so the stored low word is 0xBA0001FF (LSIZE bits 0x1FF, PSIZE 0x5D).
        let klaras = BlkPtrRaw {
            blk_prop: 0x800d008fba0001ff,
            ..BlkPtrRaw::ZERO
        };
        assert_eq!(klaras.bpe_lsize(), 512);
        assert_eq!(klaras.bpe_psize(), 94);
        assert_eq!(klaras.bpe_compress(), 15);
    }

    #[test]
    fn embedded_setters_roundtrip_through_the_getters() {
        // The encode half of C `encode_embedded_bp_compressed`: zero the
        // blkptr, set the raw-byte sizes, pack the compressed bytes into the
        // payload words. The getters must read them back exactly.
        let mut raw = BlkPtrRaw::ZERO;
        let compressed = vec![0xA5u8; 94]; // 4B BE length + 90B lz4 (live obj-34 shape)
        raw.bpe_set_sizes(512, 94);
        raw.bpe_set_payload(&compressed);
        assert_eq!(raw.bpe_lsize(), 512, "BPE_GET_LSIZE (bits 0–24, +1 bias)");
        assert_eq!(raw.bpe_psize(), 94, "BPE_GET_PSIZE (bits 25–31, +1 bias)");

        // The payload unpacks back to the original bytes, in order.
        let payload = raw.bpe_payload();
        assert_eq!(&payload[..94], compressed.as_slice());
        assert!(
            payload[94..].iter().all(|&b| b == 0),
            "words past the payload stay zeroed"
        );

        // The non-payload words are untouched by the pack: `blk_prop` (the
        // sizes themselves) and `blk_birth_word[1]` (the logical birth) must
        // not appear in the payload stream.
        raw.blk_birth_word[1] = 42;
        let payload = raw.bpe_payload();
        assert!(!payload.windows(8).any(|w| w == 42u64.to_le_bytes()));
    }

    #[test]
    fn safe_view_roundtrips_an_embedded_payload_byte_exactly() {
        // Regression guard for `dva_reserved`. The safe view decodes the DVA
        // words (which carry *payload* for an embedded bp) into `asize` /
        // `vdev` / `offset` / `gang`; two paths are lossy for arbitrary
        // payload bytes and are restored via `dva_reserved`:
        //   - word0 bits 24–31 and 56–63 (undefined in the DVA format);
        //   - word1 bits 55–62 (discarded by the `offset << 9` shift, which
        //     overflows a `u64` when the word is payload, not a real offset).
        // A 512-byte constant block compresses to a 17-byte payload whose
        // word1 is `0x5a5a5a5a5a60e7ff` (byte 7 = `0x5a`), exercising exactly
        // the word1 overflow; the round-trip must come back byte-identical.
        let data = vec![0x5Au8; 512];
        let compressed = crate::compress::lz4_compress(&data).unwrap();
        let mut raw = BlkPtrRaw::ZERO;
        raw.bpe_set_sizes(512, compressed.len() as u64);
        raw.blk_prop |= (15u64 << 32) | (1u64 << 39) | (1u64 << 63); // lz4, embedded, LE
        raw.blk_prop |= 13u64 << 48; // type
        raw.blk_birth_word[1] = 7; // logical birth (a non-payload word)
        raw.bpe_set_payload(&compressed);

        // The safe view round-trips the raw form byte-identically …
        let back = BlkPtr::from_raw(raw).to_raw();
        assert_eq!(
            back, raw,
            "embedded blkptr must round-trip byte-identically"
        );

        // … and the payload unpacks back to the exact compressed bytes (so
        // `decode_embedded_bp_compressed` + `lz4_decompress` recover the data).
        let payload = back.bpe_payload();
        assert_eq!(
            &payload[..compressed.len()],
            compressed.as_slice(),
            "the inline payload survives the safe view"
        );

        // And the whole point: the payload decompresses to the original data.
        let plen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
        let decoded = crate::compress::lz4_decompress(&payload[..plen + 4], 512).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn bpe_set_sizes_preserves_the_other_prop_bits() {
        // `BPE_SET_LSIZE/PSIZE` must touch only the size bits (0–31) — the
        // embedded/type/level/byteorder bits C sets around it survive.
        let mut raw = BlkPtrRaw::ZERO;
        raw.blk_prop = 1u64 << 39 | (15u64 << 32) | (13u64 << 48) | 1u64 << 63; // embedded, lz4, type 13, LE byteorder
        raw.bpe_set_sizes(512, 94);
        let p = raw.blk_prop;
        assert_eq!(p & (1 << 39), 1 << 39, "embedded bit preserved");
        assert_eq!((p >> 32) & 0x7F, 15, "compress preserved");
        assert_eq!((p >> 48) & 0xFF, 13, "type preserved");
        assert_eq!(p >> 63, 1, "byteorder preserved");
        assert_eq!(raw.bpe_lsize(), 512);
        assert_eq!(raw.bpe_psize(), 94);
        // And the safe view round-trips the prop byte-identically (lsize
        // bits 0–15 + psize bits 16–31 leave bits 16–24 clear, so the normal
        // layout's encoding cannot corrupt the BPE fields).
        let bp = BlkPtr::from_raw(raw);
        assert_eq!(bp.to_raw().blk_prop, raw.blk_prop);
    }
}
