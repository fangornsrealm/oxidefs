//! # Checksum: the ZFS checksum option surface + fletcher2 / fletcher4 /
//! # sha256 / sha512
//!
//! This module ports `module/zfs/zio_checksum.c` (the option surface) and
//! `module/zfs/zfs_chksum.c` / `module/zcommon/zfs_fletcher.c` (the algorithm),
//! plus `module/zfs/sha2_zfs.c` (sha256 / sha512 via the `sha2` `no_std`
//! crate, rule #10).
//!
//! ## The option surface
//!
//! [`ZioChecksum`] carries the **full** `zio_checksum` enum from
//! `include/sys/zio.h`, with the exact C values (these appear in `blkptr_t`
//! and kstat surfaces — they are data, not Rust idioms). Per the layer rules,
//! the *full* surface is known and recognized, but only a subset implements a
//! transform: **fletcher2, fletcher4, sha256, sha512, label, gang_header,
//! zilog, zilog2 and noparity are implemented** (T1); the salted trio
//! (skein / edonr / blake3) is **implemented as keyed MACs** — their digests
//! take the pool's 32-byte salt (`spa_cksum_salt`) as an argument, which the
//! ARC / ZIO data path threads in at compute time — and is never silently
//! misread.
//!
//! ### The 16-bit option surface (`ZIO_CHECKSUM_VERIFY`)
//!
//! The on-disk `blkprop` checksum field is **8 bits** (`BP_GET_CHECKSUM` =
//! `BF64_GET(blk_prop, 40, 8)`, `include/sys/spa.h` L438), so a block-pointer
//! byte only ever carries a function value (`0..[ZioChecksum::FUNCTIONS]`);
//! [`ZioChecksum::from_u8`] decodes that byte strictly. The **option** value
//! (the `dedup` property / `os_dedup_checksum` selection,
//! `module/zfs/dmu_objset.c` `dedup_changed_cb`) is a **16-bit** surface:
//! the low 8 bits select the function (`ZIO_CHECKSUM_MASK`,
//! `include/sys/zio.h` L122) and bit 8 (`ZIO_CHECKSUM_VERIFY`, L123) requests
//! dedup verification. [`ZioChecksum::from_option_u16`] decodes that 16-bit
//! option into a [`ChecksumOption`] — a bug-fix for the case where C would
//! *verify* a `FUNCTION | VERIFY` option but a naive strict decode would
//! reject it.
//!
//! ## fletcher2 (implemented)
//!
//! The OpenZFS scalar reference (`fletcher_2_incremental_native`,
//! `module/zcommon/zfs_fletcher.c` L238-302) is a **two-lane parallel
//! checksum over little-endian 64-bit words** — *not* the first two stages of
//! fletcher4 (a common misreading): for each pair of u64 words `(w0, w1)`
//! (`a0 = a1 = b0 = b1 = 0` initially),
//!
//! ```text
//! a0 += w0
//! a1 += w1
//! b0 += a0
//! b1 += a1
//! digest = { a0, a1, b0, b1 }   (`ZIO_SET_CHECKSUM(zcp, a0, a1, b0, b1)`)
//! ```
//!
//! Known vectors (from `tests/unit/test_fletcher.c`):
//! - one pair `{1, 2}`           → `{1, 2, 1, 2}`
//! - two pairs `{1, 2, 3, 4}`    → `{4, 6, 5, 8}`
//! - empty                       → all zero
//!
//! Tail word: the C loop steps the pointer two words at a time and would
//! read one word past the buffer for an odd word count (benign in kernel
//! page-backed buffers). The Rust port (and the C oracle) let a trailing
//! unpaired word update **lane 0 only** — well-defined, equivalent to
//! zero-padding. Real ZIL records are padded to `ZIL_MIN_BLKSZ` (512 bytes
//! → an even word count), so on real data the guard never fires.
//!
//! ## fletcher4 (implemented)
//!
//! The OpenZFS scalar reference (`fletcher_4_scalar_native`) uses four 64-bit
//! accumulators and processes the input as little-endian 32-bit words:
//!
//! ```text
//! a = b = c = d = 0
//! for each little-endian u32 word w (over size/4 words; trailing <4 bytes ignored):
//!     a += w
//!     b += a
//!     c += b
//!     d += c
//! digest = { a, b, c, d }
//! ```
//!
//! Known vectors (from `tests/unit/test_fletcher.c`):
//! - single word `0x01020304`  → all four words `0x01020304`
//! - words `{1, 2}`            → `{3, 4, 5, 6}`
//! - empty                     → all zero
//!
//! `zilog` (5) is fletcher-2 with the **embedded** transport (the digest
//! rides in the `zio_eck_t` trailer); `zilog2` (9) is fletcher-4 the same
//! way; `label` / `gang_header` (3 / 4) are sha256 + embedded + metadata;
//! `noparity` (10) is a no-op (`abd_checksum_off`) — the digest stays zero
//! and verification always succeeds. See [`ZioChecksum::is_embedded`].
//!
//! ## sha256 / sha512 (implemented)
//!
//! `ZIO_CHECKSUM_SHA256` is SHA-256; `ZIO_CHECKSUM_SHA512` is **SHA-512/256**
//! (`SHA2Init(SHA512_256, …)` in `module/zfs/sha2_zfs.c`) — a 256-bit digest
//! that fits the 32-byte `ZioCksum`. Both digests are stored in canonical
//! (e.g. `sha256sum`) byte order: the C code writes `BE_64(word)` per
//! 64-bit word, which on a little-endian host reproduces exactly the standard
//! big-endian digest byte sequence, so the Rust digests can be stored
//! directly (no reordering).

use core::fmt;

pub mod salted_blake3;
pub mod salted_edonr;
pub mod salted_skein;

/// Golden-vector test data, auto-generated from the OpenZFS C reference
/// (`module/icp/algs/{edonr,skein,blake3}`). Used only by the tests that prove
/// the Rust ports are byte-for-byte identical to the C versions.
#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod golden_vectors;

// ─────────────────────────────────────────────────────────────────────
// ZioCksum — the 256-bit (32-byte) digest container
// ─────────────────────────────────────────────────────────────────────

/// A 256-bit checksum digest — the on-disk `zio_cksum_t` (32 bytes).
///
/// The OpenZFS type is `typedef struct zio_cksum { uint8_t zc_word[32]; }`
/// (a.k.a. `uint64_t zc_word[4]`). Different algorithms use the 32 bytes
/// differently; fletcher4 stores four 64-bit accumulator words.
///
/// This type is a plain byte container: it is `#[repr(transparent)]` over a
/// `[u8; 32]` so it has a stable 32-byte layout and is trivially `Send + Sync`
/// (all integer data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct ZioCksum([u8; ZIO_CKSUM_BYTES]);

/// Size of a [`ZioCksum`] in bytes (matches C `sizeof(zio_cksum_t)`).
pub const ZIO_CKSUM_BYTES: usize = 32;

impl ZioCksum {
    /// The all-zero digest (the checksum of an empty input, and the
    /// "invalid / uninitialised" sentinel).
    pub const ZERO: Self = Self([0u8; ZIO_CKSUM_BYTES]);

    /// Construct a digest from four 64-bit accumulator words (the fletcher4
    /// layout), each stored little-endian.
    #[must_use]
    pub const fn from_words(w: [u64; 4]) -> Self {
        let mut bytes = [0u8; ZIO_CKSUM_BYTES];
        let mut i = 0;
        while i < 4 {
            let le = w[i].to_le_bytes();
            bytes[i * 8] = le[0];
            bytes[i * 8 + 1] = le[1];
            bytes[i * 8 + 2] = le[2];
            bytes[i * 8 + 3] = le[3];
            bytes[i * 8 + 4] = le[4];
            bytes[i * 8 + 5] = le[5];
            bytes[i * 8 + 6] = le[6];
            bytes[i * 8 + 7] = le[7];
            i += 1;
        }
        Self(bytes)
    }

    /// Read the digest as four 64-bit little-endian words (the fletcher4
    /// layout).
    #[must_use]
    pub const fn as_words(self) -> [u64; 4] {
        let b = self.0;
        [
            u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            u64::from_le_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            u64::from_le_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]),
        ]
    }

    /// The raw 32 bytes, little-endian per word.
    #[must_use]
    pub const fn as_bytes(self) -> [u8; ZIO_CKSUM_BYTES] {
        self.0
    }

    /// Construct a digest from its raw 32 bytes.
    #[must_use]
    pub const fn from_bytes(b: [u8; ZIO_CKSUM_BYTES]) -> Self {
        Self(b)
    }

    /// Returns `true` if this is the all-zero digest.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        let mut i = 0;
        let mut all = true;
        while i < ZIO_CKSUM_BYTES {
            if self.0[i] != 0 {
                all = false;
            }
            i += 1;
        }
        all
    }

    /// Byte-swap each of the four 64-bit words (`BSWAP_64` per word).
    ///
    /// This is the port of `byteswap_uint64_array` applied to a
    /// `zio_cksum_t`, and of the per-word `BSWAP_64` in
    /// `abd_checksum_sha512_byteswap` (`module/zfs/sha2_zfs.c`).
    /// It is an involution: `z.bswap().bswap() == z`.
    #[must_use]
    pub fn bswap(self) -> Self {
        let w = self.as_words();
        Self::from_words([
            w[0].swap_bytes(),
            w[1].swap_bytes(),
            w[2].swap_bytes(),
            w[3].swap_bytes(),
        ])
    }
}

impl fmt::Display for ZioCksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        for i in (0..ZIO_CKSUM_BYTES).step_by(2) {
            write!(f, "{:02x}{:02x}", b[i], b[i + 1])?;
        }
        Ok(())
    }
}

impl PartialEq<[u8; ZIO_CKSUM_BYTES]> for ZioCksum {
    fn eq(&self, other: &[u8; ZIO_CKSUM_BYTES]) -> bool {
        self.0 == *other
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioChecksum — the option surface (exact C values)
// ─────────────────────────────────────────────────────────────────────

/// The `zio_checksum` option (`include/sys/zio.h`).
///
/// The values are ABI (they appear in `blkptr_t`) and are pinned by the ABI
/// test. The *full* surface is recognized; fletcher4 / sha256 / sha512 /
/// skein / edonr / blake3 implement a transform — the rest are rejected on
/// the I/O path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioChecksum {
    /// Inherit the checksum from the parent (resolution marker).
    Inherit = 0,
    /// Checksum "on" (resolved to [`ZIO_CHECKSUM_ON_VALUE`]).
    On = 1,
    /// Checksum "off" (no checksum / identity).
    Off = 2,
    /// **A label / non-data checksum (implemented — sha256 + embedded**
    /// transport; legacy zpool labels).
    Label = 3,
    /// **Gang header checksum (implemented — sha256 + embedded transport**;
    /// legacy gang I/O headers).
    GangHeader = 4,
    /// **ZIL (ZFS intent log) checksum (implemented — fletcher-2 digest with
    /// the embedded (`zio_eck_t` trailer) transport**.
    Zilog = 5,
    /// **Fletcher-2 (implemented — two-lane u64 parallel checksum**;
    /// `module/zcommon/zfs_fletcher.c` L238-302).
    Fletcher2 = 6,
    /// **Fletcher-4 — the pool-default checksum (implemented).**
    Fletcher4 = 7,
    /// **SHA-256 (implemented — `sha2` `no_std` crate, rule #10).**
    Sha256 = 8,
    /// **Zilog-2 (implemented — fletcher-4 digest with the embedded**
    /// (`zio_eck_t` trailer) transport).
    Zilog2 = 9,
    /// **No parity (implemented — no-op digest:** compute → zero,
    /// verify → always succeeds, mirroring C `abd_checksum_off`).
    NoParity = 10,
    /// **SHA-512/256 (implemented — `sha2` `no_std` crate, rule #10).**
    /// OpenZFS `ZIO_CHECKSUM_SHA512` is the 256-bit SHA-512/256 digest
    /// (`SHA512_256` in `module/zfs/sha2_zfs.c`), not plain SHA-512.
    Sha512 = 11,
    /// **Skein (implemented — salted port of `module/icp/algs/skein`).**
    Skein = 12,
    /// **EdonR (implemented — salted port of `module/icp/algs/edonr`).**
    Edonr = 13,
    /// **Blake3 (implemented — salted port of `module/icp/algs/blake3`).**
    Blake3 = 14,
    /// Sentinel: the number of real checksum values (not selectable).
    Functions = 15,
}

/// `ZIO_CHECKSUM_ON_VALUE` — what `ZioChecksum::On` / a pool default resolves
/// to.
pub const ZIO_CHECKSUM_ON_VALUE: ZioChecksum = ZioChecksum::Fletcher4;

/// `ZIO_CHECKSUM_MASK` (`include/sys/zio.h` L122): the low 8 bits of the
/// **16-bit checksum option** value select the checksum function.
pub const ZIO_CHECKSUM_MASK: u16 = 0x00ff;

/// `ZIO_CHECKSUM_VERIFY` (`include/sys/zio.h` L123, `(1U << 8)`): bit 8 of
/// the 16-bit option value requests dedup verification.
pub const ZIO_CHECKSUM_VERIFY: u16 = 1 << 8;

/// A decoded 16-bit checksum option ([`ZIO_CHECKSUM_MASK`] +
/// [`ZIO_CHECKSUM_VERIFY`]): the checksum function plus the dedup-verify
/// request bit.
///
/// The on-disk `blkprop` checksum field is only **8 bits**
/// (`BP_GET_CHECKSUM` = `BF64_GET(blk_prop, 40, 8)`, `include/sys/spa.h`
/// L438), so the VERIFY bit can never appear in a block-pointer byte — the
/// strict [`ZioChecksum::from_u8`] decode of that byte is unchanged. The
/// VERIFY bit appears only in the 16-bit *option* value (the `dedup`
/// property / `os_dedup_checksum` selection, `module/zfs/dmu_objset.c`
/// `dedup_changed_cb` L238-239):
///
/// ```c
/// os->os_dedup_checksum = checksum & ZIO_CHECKSUM_MASK;
/// os->os_dedup_verify   = !!(checksum & ZIO_CHECKSUM_VERIFY);
/// ```
///
/// Decode that 16-bit option with [`ZioChecksum::from_option_u16`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChecksumOption {
    /// The checksum function (the low 8 bits of the option value).
    pub checksum: ZioChecksum,
    /// Whether the `ZIO_CHECKSUM_VERIFY` bit (bit 8) is set.
    pub verify: bool,
}

impl ZioChecksum {
    /// The number of real checksum values (the C `ZIO_CHECKSUM_FUNCTIONS`).
    pub const FUNCTIONS: u8 = ZioChecksum::Functions as u8;

    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value.
    ///
    /// Returns `None` for values at or above the `FUNCTIONS` sentinel (i.e.
    /// values that are not a real checksum).
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        if v >= Self::FUNCTIONS {
            return None;
        }
        Some(match v {
            0 => ZioChecksum::Inherit,
            1 => ZioChecksum::On,
            2 => ZioChecksum::Off,
            3 => ZioChecksum::Label,
            4 => ZioChecksum::GangHeader,
            5 => ZioChecksum::Zilog,
            6 => ZioChecksum::Fletcher2,
            7 => ZioChecksum::Fletcher4,
            8 => ZioChecksum::Sha256,
            9 => ZioChecksum::Zilog2,
            10 => ZioChecksum::NoParity,
            11 => ZioChecksum::Sha512,
            12 => ZioChecksum::Skein,
            13 => ZioChecksum::Edonr,
            14 => ZioChecksum::Blake3,
            _ => return None,
        })
    }

    /// Decode a **16-bit checksum option** value into its function and the
    /// `ZIO_CHECKSUM_VERIFY` bit.
    ///
    /// Mirrors the C split in `dedup_changed_cb` (`module/zfs/dmu_objset.c`
    /// L238-239):
    ///
    /// ```c
    /// os->os_dedup_checksum = checksum & ZIO_CHECKSUM_MASK;
    /// os->os_dedup_verify   = !!(checksum & ZIO_CHECKSUM_VERIFY);
    /// ```
    ///
    /// The low 8 bits select the function (decoded strictly via
    /// [`Self::from_u8`], so `>= [`Self::FUNCTIONS`]` is rejected); bit 8 is
    /// the `ZIO_CHECKSUM_VERIFY` flag; any bit above bit 8 is **reserved**
    /// and rejected.
    ///
    /// This is distinct from [`Self::from_u8`], which decodes the 8-bit
    /// on-disk `blkprop` byte and therefore can never carry the VERIFY bit
    /// (the field is `BF64_GET(blk_prop, 40, 8)`, `include/sys/spa.h` L438).
    ///
    /// This is a *pure decode*: it does **not** apply the C `select`
    /// resolution (`ON` → `ZIO_CHECKSUM_ON_VALUE`; the `dedup` default → the
    /// spa dedup checksum — `module/zfs/zio_checksum.c`
    /// `zio_checksum_select` / `zio_checksum_dedup_select`). That resolution
    /// is a higher-layer concern (it needs the spa / parent context) and is
    /// not part of the ABI decode.
    ///
    /// ```
    /// use oxidefs_zfs::chksum::{ChecksumOption, ZioChecksum, ZIO_CHECKSUM_VERIFY};
    /// // fletcher4 (7) with the VERIFY bit (0x100) set → 0x107.
    /// let opt = ZioChecksum::from_option_u16(0x107).unwrap();
    /// assert_eq!(opt, ChecksumOption { checksum: ZioChecksum::Fletcher4, verify: true });
    /// // The plain value decodes with verify cleared.
    /// assert_eq!(ZioChecksum::from_option_u16(7).unwrap(),
    ///            ChecksumOption { checksum: ZioChecksum::Fletcher4, verify: false });
    /// // `ON | VERIFY` (0x101) decodes to `On` + verify (no `On`→fletcher4
    /// // resolution here — that is the C `select` layer's job).
    /// assert_eq!(ZioChecksum::from_option_u16(0x101).unwrap(),
    ///            ChecksumOption { checksum: ZioChecksum::On, verify: true });
    /// ```
    #[must_use]
    pub const fn from_option_u16(v: u16) -> Option<ChecksumOption> {
        if (v & !(ZIO_CHECKSUM_MASK | ZIO_CHECKSUM_VERIFY)) != 0 {
            // Bits 9-15 are reserved — reject the whole value.
            return None;
        }
        match Self::from_u8(v as u8) {
            Some(checksum) => Some(ChecksumOption {
                checksum,
                verify: (v & ZIO_CHECKSUM_VERIFY) != 0,
            }),
            None => None,
        }
    }

    /// Returns `true` if this value is a *known* checksum (a value the enum
    /// recognizes), as opposed to an out-of-range value.
    #[must_use]
    pub fn is_known(v: u8) -> bool {
        v < Self::FUNCTIONS
    }

    ///
    /// Returns `true` if a transform for this checksum is **implemented**.
    ///
    /// - `fletcher2` — the two-lane u64 checksum (ZIL records, `zilog`).
    /// - `fletcher4` — the pool-default, scalar reference (always).
    /// - `sha256` / `sha512` — the `sha2` `no_std` crate (rule #10).
    /// - `label` / `gang_header` — sha256 + embedded transport (legacy).
    /// - `zilog` / `zilog2` — fletcher-2 / fletcher-4 with the embedded
    ///   (`zio_eck_t` trailer) transport ([`ZioChecksum::is_embedded`]).
    /// - `noparity` — a no-op (compute → zero, verify → always succeeds,
    ///   mirroring C `abd_checksum_off`), selectable and inert.
    /// - `skein` / `edonr` / `blake3` — the salted (keyed) checksums, ported
    ///   from the OpenZFS C references (`module/icp/algs/{skein,edonr,blake3}`)
    ///   and byte-for-byte verified against them (rule #10, §9 R4); their
    ///   keyed digests are computed with the pool's 32-byte salt, which the
    ///   ARC / ZIO data path threads in at compute time
    ///   (`Zio::cksum_salt`, C `spa_cksum_salt`).
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        matches!(
            self,
            ZioChecksum::Fletcher2
                | ZioChecksum::Fletcher4
                | ZioChecksum::Sha256
                | ZioChecksum::Sha512
                | ZioChecksum::Label
                | ZioChecksum::GangHeader
                | ZioChecksum::Zilog
                | ZioChecksum::Zilog2
                | ZioChecksum::NoParity
                | ZioChecksum::Skein
                | ZioChecksum::Edonr
                | ZioChecksum::Blake3
        )
    }

    /// Returns `true` if this checksum carries the digest in the embedded
    /// `zio_eck_t` trailer (`ZEC_MAGIC` + 32-byte digest) rather than (only)
    /// the `blkptr_t` checksum field.
    ///
    /// Mirrors the C `ZCHECKSUM_FLAG_EMBEDDED` flag (`1 << 2`,
    /// `include/sys/zio_checksum.h`) set on the `zio_checksum_table` entries
    /// for `zilog`, `zilog2`, `label` and `gang_header`
    /// (`module/zfs/zio_checksum.c` L174-205). The ZIO pipeline uses this to
    /// select the trailer write/verify path (see
    /// [`crate::io::Zio::checksum_transform`]).
    #[must_use]
    pub const fn is_embedded(self) -> bool {
        matches!(
            self,
            ZioChecksum::Label | ZioChecksum::GangHeader | ZioChecksum::Zilog | ZioChecksum::Zilog2
        )
    }

    /// Resolve an OpenZFS `checksum` property value (the user-facing name —
    /// the `zfs set checksum=<name>` / `zpool create -O checksum=<name>`
    /// value) to a concrete [`ZioChecksum`]. Mirrors
    /// [`crate::compress::ZioCompress::from_name`].
    ///
    /// Only the **data-plane** user-selectable algorithms resolve (the ones
    /// `arc_cksum_compute`/`verify` implement and C `zio_checksum_select`
    /// accepts for a dataset). `inherit` / `on` (resolution markers), the
    /// internal ZIL / label / gang-header / noparity checksums (C `zfs set`
    /// rejects these as dataset options — the allowed set is
    /// `on|off|fletcher2|fletcher4|sha256|sha512|skein|edonr|blake3`), and
    /// `off` resolve to their own value (explicit `off` = no checksum).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let c = name
            .trim()
            .to_ascii_lowercase();
        match c.as_str() {
            "inherit" => Some(Self::Inherit),
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            "fletcher2" => Some(Self::Fletcher2),
            "fletcher4" => Some(Self::Fletcher4),
            "sha256" => Some(Self::Sha256),
            "sha512" => Some(Self::Sha512),
            "skein" => Some(Self::Skein),
            "edonr" => Some(Self::Edonr),
            "blake3" => Some(Self::Blake3),
            _ => None,
        }
    }

    /// The OpenZFS name for this checksum (the `zio_checksum_strings` table).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioChecksum::Inherit => "inherit",
            ZioChecksum::On => "on",
            ZioChecksum::Off => "off",
            ZioChecksum::Label => "label",
            ZioChecksum::GangHeader => "gang_header",
            ZioChecksum::Zilog => "zilog",
            ZioChecksum::Fletcher2 => "fletcher2",
            ZioChecksum::Fletcher4 => "fletcher4",
            ZioChecksum::Sha256 => "sha256",
            ZioChecksum::Zilog2 => "zilog2",
            ZioChecksum::NoParity => "noparity",
            ZioChecksum::Sha512 => "sha512",
            ZioChecksum::Skein => "skein",
            ZioChecksum::Edonr => "edonr",
            ZioChecksum::Blake3 => "blake3",
            ZioChecksum::Functions => "functions",
        }
    }
}

impl fmt::Display for ZioChecksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ────────────────────────────────────────────────────────────────
// fletcher2 / fletcher4 (implemented)
// ────────────────────────────────────────────────────────────────

/// Compute the **fletcher2** checksum over `data`.
///
/// Port of `fletcher_2_incremental_native` (`module/zcommon/zfs_fletcher.c`
/// L238-302): a two-lane parallel checksum over little-endian **64-bit**
/// words, for each pair `(w0, w1)`: `a0 += w0; a1 += w1; b0 += a0;
/// b1 += a1;`, digest = `{a0, a1, b0, b1}`. This is *not* the first two
/// stages of fletcher4 (which folds 32-bit words).
///
/// Tail word: the C loop steps the pointer two words at a time and would
/// read one word past the buffer for an odd word count (benign in kernel
/// page-backed buffers). Here a trailing unpaired word updates **lane 0
/// only** (equivalent to zero-padding), so the digest is well-defined.
/// Real ZIL records are padded to `ZIL_MIN_BLKSZ` (512 bytes → an even
/// word count), so on real data the guard never fires and the Rust and C
/// results agree.
///
/// ```
/// use oxidefs_zfs::chksum::fletcher2_compute;
/// let mut buf = Vec::new();
/// buf.extend_from_slice(&1u64.to_le_bytes());
/// buf.extend_from_slice(&2u64.to_le_bytes());
/// assert_eq!(fletcher2_compute(&buf).as_words(), [1, 2, 1, 2]);
/// ```
#[must_use]
pub fn fletcher2_compute(data: &[u8]) -> ZioCksum {
    let mut a0: u64 = 0;
    let mut a1: u64 = 0;
    let mut b0: u64 = 0;
    let mut b1: u64 = 0;

    let n_words = data.len() / 8;
    let mut i = 0;
    while i + 1 < n_words {
        let base = i * 8;
        let w0 = u64::from_le_bytes(data[base..base + 8].try_into().unwrap());
        let w1 = u64::from_le_bytes(data[base + 8..base + 16].try_into().unwrap());
        a0 = a0.wrapping_add(w0);
        a1 = a1.wrapping_add(w1);
        b0 = b0.wrapping_add(a0);
        b1 = b1.wrapping_add(a1);
        i += 2;
    }
    if i < n_words {
        // Trailing unpaired word: lane 0 only (the C reference would read
        // one word past the buffer here; see the docs above).
        let w0 = u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
        a0 = a0.wrapping_add(w0);
        b0 = b0.wrapping_add(a0);
    }

    ZioCksum::from_words([a0, a1, b0, b1])
}

/// Verify `data` against a previously computed fletcher2 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`. This is a
/// deterministic test: a single-bit flip in `data` changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn fletcher2_verify(data: &[u8], zc: ZioCksum) -> bool {
    fletcher2_compute(data) == zc
}

/// Accumulate the **fletcher4** checksum over `data` into the incremental
/// state `state` = `(a, b, c, d)`.
///
/// Port of `fletcher_4_scalar_native` (`module/zcommon/zfs_fletcher.c`
/// L318): the same little-endian 32-bit word loop as [`fletcher4_compute`]
/// (`a += w; b += a; c += b; d += c;`, trailing partial word ignored), but
/// continuing an existing four-word state.  C uses this to checksum the
/// `zfs send` stream incrementally — record header, checksum tail, payload —
/// without buffering the whole stream.  With a zero initial state the
/// resulting state equals [`fletcher4_compute`].
pub fn fletcher4_accumulate(state: &mut [u64; 4], data: &[u8]) {
    let n_words = data.len() / 4;
    let mut i = 0;
    while i < n_words {
        let base = i * 4;
        let w =
            u32::from_le_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]) as u64;

        state[0] = state[0].wrapping_add(w);
        state[1] = state[1].wrapping_add(state[0]);
        state[2] = state[2].wrapping_add(state[1]);
        state[3] = state[3].wrapping_add(state[2]);
        i += 1;
    }
}

/// Compute the **fletcher4** checksum over `data`.
///
/// Port of `fletcher_4_scalar_native` (`module/zcommon/zfs_fletcher.c`):
/// four 64-bit accumulators, processing little-endian 32-bit words over
/// `data.len() / 4` words (a trailing partial word is ignored).
///
/// Implemented as [`fletcher4_accumulate`] over a zero initial state.
///
/// ```
/// use oxidefs_zfs::chksum::fletcher4_compute;
/// let zc = fletcher4_compute(&[0x04, 0x03, 0x02, 0x01]);
/// assert_eq!(zc.as_words(), [0x01020304, 0x01020304, 0x01020304, 0x01020304]);
/// ```
#[must_use]
pub fn fletcher4_compute(data: &[u8]) -> ZioCksum {
    let mut state = [0u64; 4];
    fletcher4_accumulate(&mut state, data);
    ZioCksum::from_words(state)
}

/// Verify `data` against a previously computed fletcher4 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`. This is a
/// deterministic test: a single-bit flip in `data` changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn fletcher4_verify(data: &[u8], zc: ZioCksum) -> bool {
    fletcher4_compute(data) == zc
}

/// Compute the SHA-256 checksum of `data` (OpenZFS `ZIO_CHECKSUM_SHA256`).
///
/// Port of `abd_checksum_sha256` (`module/zfs/sha2_zfs.c`) via the `sha2`
/// `no_std` crate (rule #10).
///
/// Word-order convention (byte-verified against a C-built pool): the
/// stored 32 bytes are the standard SHA-256 digest with each 8-byte word
/// byte-reversed. In C, `SHA2Final()` (`module/zfs/sha2_zfs.c`) fills
/// `tmp.zc_word` reading the digest bytes in host order, then the function
/// applies `BE_64()` per word to restore the standard digest word values,
/// and this fork writes blkptr checksum words raw (native order) — the net
/// on-disk form is the per-word byte-reversed standard digest (the C
/// comment's "preserve on-disk compatibility" note). `ZioCksum` keeps its
/// raw bytes canonical, so we return the standard digest with each 64-bit
/// word byte-swapped. (On a little-endian host the stored bytes are *not*
/// the `sha256sum` byte sequence — that was a false assumption; C parity is
/// the oracle.)
///
/// ```
/// use oxidefs_zfs::chksum::{sha256_compute, ZioCksum};
/// // SHA-256 of "abc" (standard test vector, `sha256sum`),
/// // word-byte-swapped (each 8-byte group reversed):
/// //   ba7816bf 8f01cfea 414140de 5dae2223
/// //   b00361a3 96177a9c b410ff61 f20015ad
/// let zc = sha256_compute(b"abc");
/// assert_eq!(
///     zc.as_bytes(),
///     [
///         0xea, 0xcf, 0x01, 0x8f, 0xbf, 0x16, 0x78, 0xba, 0x23, 0x22, 0xae,
///         0x5d, 0xde, 0x40, 0x41, 0x41, 0x9c, 0x7a, 0x17, 0x96, 0xa3, 0x61,
///         0x03, 0xb0, 0xad, 0x15, 0x00, 0xf2, 0x61, 0xff, 0x10, 0xb4,
///     ]
/// );
/// ```
#[must_use]
pub fn sha256_compute(data: &[u8]) -> ZioCksum {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    let digest: [u8; ZIO_CKSUM_BYTES] = hasher.finalize().into();
    ZioCksum::from_bytes(digest).bswap()
}

/// Verify `data` against a previously computed sha256 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`; a single-bit flip
/// in `data` changes the digest and returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn sha256_verify(data: &[u8], zc: ZioCksum) -> bool {
    sha256_compute(data) == zc
}

/// Compute the SHA-512/256 checksum of `data` (OpenZFS
/// `ZIO_CHECKSUM_SHA512`).
///
/// Port of `abd_checksum_sha512_native` (`module/zfs/sha2_zfs.c`), which uses
/// `SHA2Init(SHA512_256, …)`: the **256-bit** SHA-512/256 digest (not plain
/// SHA-512 — its 512-bit output would not fit the 32-byte `ZioCksum`), via
/// the `sha2` `no_std` crate (rule #10).
///
/// Word-order convention — **deliberately different from sha256** (verified
/// against a C-built pool): `abd_checksum_sha512_native` applies the kernel
/// `SHA2Final()` output to `zcp` *directly* — no per-word `BE_64()` fixup
/// (unlike `abd_checksum_sha256`). Since `SHA2Final()` fills the words in
/// host order and this fork stores blkptr checksums raw, the on-disk bytes
/// are the standard SHA-512/256 digest byte sequence **as-is** — the
/// crate's digest bytes can be stored directly, no `bswap()`.
/// (The `*_byteswap` variant, used for big-endian-originated blocks,
/// *is* the per-word byte-swapped form: see `sha512_compute_byteswap`.)
#[must_use]
pub fn sha512_compute(data: &[u8]) -> ZioCksum {
    use sha2::Digest;
    let mut hasher = sha2::Sha512_256::new();
    hasher.update(data);
    let digest: [u8; ZIO_CKSUM_BYTES] = hasher.finalize().into();
    ZioCksum::from_bytes(digest)
}

/// Verify `data` against a previously computed sha512 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`; a single-bit flip
/// in `data` changes the digest and returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn sha512_verify(data: &[u8], zc: ZioCksum) -> bool {
    sha512_compute(data) == zc
}

// ─────────────────────────────────────────────────────────────────────
// Big-endian (byte-order) conversion path — R7
//
// OpenZFS tags each block pointer with a byte-order bit (`BP_GET_BYTEORDER`,
// `include/sys/spa.h` L476) recording whether the block was written on a
// little-endian host (code `1`, `ZFS_HOST_BYTEORDER` on an LE host) or a
// big-endian host (code `0`). `BP_SHOULD_BYTESWAP` (`spa.h` L636) is true on a
// little-endian host when the bit is `0`. When true, the checksum is
// computed with the **byteswap** variant (`ci_func[1]` in
// `module/zfs/zio_checksum.c`) instead of the native one — and any
// `zio_cksum_t` carried alongside (e.g. the `zio_eck_t` trailer) has its
// 64-bit words byte-swapped.
//
// These functions are the little-endian-host forms of those variants. They
// operate on the *host* byte buffer exactly as stored; the equivalence that
// makes them interop-correct is (for fletcher4 / sha512):
//
//     variant_byteswap(host_bytes) == variant_native(byte-reversed stored)
//
// so a digest computed here over a big-endian-originated block matches the
// one a big-endian host computed natively over the same bytes.
// ─────────────────────────────────────────────────────────────────────

/// Compute the **fletcher2 byteswap** checksum over `data`.
///
/// Port of `fletcher_2_incremental_byteswap` (`module/zcommon/zfs_fletcher.c`
/// L274-302): identical to [`fletcher2_compute`] except each 64-bit word is
/// added as `BSWAP_64(w)`. On a little-endian host that reads the words as
/// big-endian (i.e. `u64::from_be_bytes` words instead of
/// `u64::from_le_bytes`). The tail-word guard of [`fletcher2_compute`]
/// applies identically.
///
/// ```
/// use oxidefs_zfs::chksum::fletcher2_compute_byteswap;
/// // Bytes [01 02 03 04 05 06 07 08]: native (little-endian) reads the
/// // word as 0x0807060504030201; the byteswap variant reads the same
/// // bytes as a big-endian word, 0x0102030405060708.
/// let zc = fletcher2_compute_byteswap(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
/// assert_eq!(zc.as_words(), [0x0102030405060708, 0, 0x0102030405060708, 0]);
/// ```
#[must_use]
pub fn fletcher2_compute_byteswap(data: &[u8]) -> ZioCksum {
    let mut a0: u64 = 0;
    let mut a1: u64 = 0;
    let mut b0: u64 = 0;
    let mut b1: u64 = 0;

    let n_words = data.len() / 8;
    let mut i = 0;
    while i + 1 < n_words {
        let base = i * 8;
        let w0 = u64::from_be_bytes(data[base..base + 8].try_into().unwrap());
        let w1 = u64::from_be_bytes(data[base + 8..base + 16].try_into().unwrap());
        a0 = a0.wrapping_add(w0);
        a1 = a1.wrapping_add(w1);
        b0 = b0.wrapping_add(a0);
        b1 = b1.wrapping_add(a1);
        i += 2;
    }
    if i < n_words {
        // Trailing unpaired word: lane 0 only (see [`fletcher2_compute`]).
        let w0 = u64::from_be_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
        a0 = a0.wrapping_add(w0);
        b0 = b0.wrapping_add(a0);
    }

    ZioCksum::from_words([a0, a1, b0, b1])
}

/// Verify `data` against a fletcher2 byteswap digest `zc`.
///
/// Returns `true` if the recomputed byteswap checksum equals `zc`.
#[must_use]
pub fn fletcher2_verify_byteswap(data: &[u8], zc: ZioCksum) -> bool {
    fletcher2_compute_byteswap(data) == zc
}

/// Compute the **fletcher4 byteswap** checksum over `data`.
///
/// Port of `fletcher_4_scalar_byteswap` (`module/zcommon/zfs_fletcher.c`
/// L344): identical to [`fletcher4_compute`] except each 32-bit word is added
/// as `BSWAP_32(w)`. On a little-endian host that reads the words as
/// big-endian — i.e. this equals the native fletcher4 over the same bytes
/// with each 4-byte group reversed (`u32::from_be_bytes` words instead of
/// `u32::from_le_bytes`). A trailing partial word is ignored, as in the
/// native form.
///
/// ```
/// use oxidefs_zfs::chksum::{fletcher4_compute, fletcher4_compute_byteswap};
/// // Bytes `[01 02 03 04]`: native (little-endian) reads the word as
/// // 0x04030201; the byteswap variant reads the same bytes as a
/// // big-endian word, 0x01020304.
/// let native = fletcher4_compute(&[0x01, 0x02, 0x03, 0x04]);
/// let swapped = fletcher4_compute_byteswap(&[0x01, 0x02, 0x03, 0x04]);
/// assert_eq!(native.as_words(), [0x04030201; 4]);
/// assert_eq!(swapped.as_words(), [0x01020304; 4]);
/// ```
#[must_use]
pub fn fletcher4_compute_byteswap(data: &[u8]) -> ZioCksum {
    let mut a: u64 = 0;
    let mut b: u64 = 0;
    let mut c: u64 = 0;
    let mut d: u64 = 0;

    let n_words = data.len() / 4;
    let mut i = 0;
    while i < n_words {
        let base = i * 4;
        let w =
            u32::from_be_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]) as u64;

        a = a.wrapping_add(w);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
        i += 1;
    }

    ZioCksum::from_words([a, b, c, d])
}

/// Verify `data` against a fletcher4 byteswap digest `zc`.
///
/// Returns `true` if the recomputed byteswap checksum equals `zc`.
#[must_use]
pub fn fletcher4_verify_byteswap(data: &[u8], zc: ZioCksum) -> bool {
    fletcher4_compute_byteswap(data) == zc
}

/// Compute the **SHA-512/256 byteswap** checksum of `data`.
///
/// Port of `abd_checksum_sha512_byteswap` (`module/zfs/sha2_zfs.c` L96):
/// compute the native SHA-512/256 digest, then byte-swap each of the four
/// 64-bit words (`BSWAP_64`). Equivalently, [`sha512_compute`] followed by
/// [`ZioCksum::bswap`].
///
/// Note that SHA-256 needs **no** byteswap variant: OpenZFS registers the
/// *same* function in both table slots (`module/zfs/sha2_zfs.c` L47-79 force
/// the digest into canonical big-endian word order), so [`sha256_compute`]
/// serves both native and swapped blocks.
#[must_use]
pub fn sha512_compute_byteswap(data: &[u8]) -> ZioCksum {
    sha512_compute(data).bswap()
}

/// Verify `data` against a sha512 byteswap digest `zc`.
///
/// Returns `true` if the recomputed byteswap checksum equals `zc`.
#[must_use]
pub fn sha512_verify_byteswap(data: &[u8], zc: ZioCksum) -> bool {
    sha512_compute_byteswap(data) == zc
}

/// Byte-swap an array of 64-bit words in place (`BSWAP_64` per word).
///
/// Port of `byteswap_uint64_array` (`module/zfs/dmu.c` L2948), used by OpenZFS
/// to re-interpret a `zio_cksum_t` under a different byte order. The length
/// is measured in words, so `buf` must be 8-byte aligned (it is: a slice of
/// `u64`). This is an involution.
///
pub fn byteswap_uint64_array(buf: &mut [u64]) {
    for w in buf.iter_mut() {
        *w = w.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Salted (keyed) checksums — skein / edonr / blake3 (R4, rule #10)
//
// These are MACs: they take both the pool's secret 32-byte salt
// (`zio_cksum_salt_t`, `spa_cksum_salt` in the SPA layer) and the data.
// `salt` is the 32-byte `zcs_bytes`. Each function is a thin wrapper over the
// pure-Rust port in the `salted_*` submodules, returning the shared 32-byte
// [`ZioCksum`] so the ZFS surface stays algorithm-agnostic.
//
// NOTE: there is **no** `fletcher4a` in OpenZFS. The only fletcher-family
// checksums are `fletcher2` / `fletcher4` (`include/sys/zio.h`); the
// `fletcher4` SIMD variants (`zfs_fletcher_avx512.c`, `…_sse.c`, …) all
// produce the *same* digest as the scalar reference, so there is nothing
// extra to implement. See the `fletcher4a_is_not_a_distinct_checksum` test.
// ─────────────────────────────────────────────────────────────────────

/// Compute the **edonr** ZFS checksum (salted Edon-R 512, first 32 bytes).
///
/// Port of `abd_checksum_edonr_tmpl_init` + `abd_checksum_edonr_native`
/// (`module/zfs/edonr_zfs.c`), over the pure-Rust Edon-R in
/// [`salted_edonr`]. `salt` is the pool's 32-byte `zio_cksum_salt_t`.
///
/// Byte-for-byte identical to the OpenZFS C reference (see
/// `edonr_matches_c_oracle`).
#[must_use]
pub fn edonr_compute(salt: &[u8; 32], data: &[u8]) -> ZioCksum {
    ZioCksum::from_bytes(salted_edonr::edonr_compute(salt, data))
}

/// Verify `data` against a previously computed **edonr** digest `zc`.
///
/// Returns `true` if the recomputed (salted) checksum equals `zc`; a
/// single-bit flip in `data` (or a different salt) changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn edonr_verify(salt: &[u8; 32], data: &[u8], zc: ZioCksum) -> bool {
    edonr_compute(salt, data) == zc
}

/// Compute the **skein** ZFS checksum (Skein-512/256 MAC over `data`, keyed
/// by `salt`).
///
/// Port of `abd_checksum_skein_tmpl_init` + `abd_checksum_skein_native`
/// (`module/zfs/skein_zfs.c`), over the pure-Rust Skein-512 in [`salted_skein`].
///
/// Byte-for-byte identical to the OpenZFS C reference (see
/// `skein_matches_c_oracle`).
#[must_use]
pub fn skein_compute(salt: &[u8; 32], data: &[u8]) -> ZioCksum {
    ZioCksum::from_bytes(salted_skein::skein_compute(salt, data))
}

/// Verify `data` against a previously computed **skein** digest `zc`.
///
/// Returns `true` if the recomputed (salted) checksum equals `zc`; a
/// single-bit flip in `data` (or a different salt) changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn skein_verify(salt: &[u8; 32], data: &[u8], zc: ZioCksum) -> bool {
    skein_compute(salt, data) == zc
}

/// Compute the **blake3** ZFS checksum (BLAKE3 keyed by `salt`, 32-byte
/// output).
///
/// Port of `abd_checksum_blake3_tmpl_init` + `abd_checksum_blake3_native`
/// (`module/zfs/blake3_zfs.c`), over the pure-Rust BLAKE3 in
/// [`salted_blake3`].
///
/// Byte-for-byte identical to the OpenZFS C reference (see
/// `blake3_matches_c_oracle`).
#[must_use]
pub fn blake3_compute(salt: &[u8; 32], data: &[u8]) -> ZioCksum {
    ZioCksum::from_bytes(salted_blake3::blake3_compute(salt, data))
}

/// Verify `data` against a previously computed **blake3** digest `zc`.
///
/// Returns `true` if the recomputed (salted) checksum equals `zc`; a
/// single-bit flip in `data` (or a different salt) changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn blake3_verify(salt: &[u8; 32], data: &[u8], zc: ZioCksum) -> bool {
    blake3_compute(salt, data) == zc
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// Build a byte slice from a sequence of 32-bit little-endian words.
    fn words(ks: &[u32]) -> Vec<u8> {
        let mut v = Vec::new();
        for k in ks {
            v.extend_from_slice(&k.to_le_bytes());
        }
        v
    }

    #[test]
    fn fletcher4_known_vector_single_word() {
        // One word 0x01020304 → all four accumulators equal that word.
        let zc = fletcher4_compute(&[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(
            zc.as_words(),
            [0x01020304, 0x01020304, 0x01020304, 0x01020304]
        );
    }

    #[test]
    fn fletcher4_known_vector_two_words() {
        // words {1, 2} → {3, 4, 5, 6}.
        let zc = fletcher4_compute(&words(&[1, 2]));
        assert_eq!(zc.as_words(), [3, 4, 5, 6]);
    }

    #[test]
    fn fletcher4_empty_is_zero() {
        assert_eq!(fletcher4_compute(&[]), ZioCksum::ZERO);
        assert_eq!(fletcher4_compute(&[0, 0, 0, 0]), ZioCksum::ZERO);
    }

    #[test]
    fn fletcher4_trailing_partial_word_ignored() {
        // A 5th byte is ignored (only whole 32-bit words are processed).
        let base = fletcher4_compute(&words(&[1, 2]));
        let with_extra = fletcher4_compute(&{
            let mut v = words(&[1, 2]);
            v.push(0xAA);
            v
        });
        assert_eq!(base, with_extra);
    }

    #[test]
    fn fletcher4_verify_roundtrip_and_bitflip() {
        let data = words(&[0xDEAD_BEEF, 0x1234_5678, 0xCAFEBABE]);
        let zc = fletcher4_compute(&data);
        assert!(fletcher4_verify(&data, zc));

        // Flip a single bit → deterministic failure.
        let mut bad = data.clone();
        bad[3] ^= 0x01;
        assert!(
            !fletcher4_verify(&bad, zc),
            "single-bit flip must be detected"
        );

        // Every single-bit flip in the first word is detected.
        for i in 0..4u8 {
            for bit in 0..8u8 {
                let mut b = data.clone();
                b[i as usize] ^= 1 << bit;
                assert!(
                    !fletcher4_verify(&b, zc),
                    "bit {bit} in byte {i} not detected"
                );
            }
        }
    }

    #[test]
    fn fletcher4_accumulate_zero_state_equals_compute() {
        for len in 0..=13usize {
            let data: Vec<u8> = (0..len as u32).map(|i| (i * 7 + 3) as u8).collect();
            let mut state = [0u64; 4];
            fletcher4_accumulate(&mut state, &data);
            assert_eq!(
                ZioCksum::from_words(state),
                fletcher4_compute(&data),
                "zero-state accumulate must equal compute (len {len})"
            );
        }
    }

    #[test]
    fn fletcher4_accumulate_concatenation() {
        // C invariant the stream codec relies on: extending state over `a`
        // then over `b` equals one extension over `a‖b`.
        let a = words(&[0x1111_1111, 0x2222_2222, 0x3333_3333]);
        let b = words(&[0x4444_4444, 0x5555_5555]);
        let mut ab = a.clone();
        ab.extend_from_slice(&b);

        let mut state = [0u64; 4];
        fletcher4_accumulate(&mut state, &a);
        fletcher4_accumulate(&mut state, &b);
        assert_eq!(
            ZioCksum::from_words(state),
            fletcher4_compute(&ab),
            "accumulate(a) then accumulate(b) must equal compute(a‖b)"
        );
    }

    /// Build a byte slice from a sequence of 64-bit little-endian words.
    fn words64(ks: &[u64]) -> Vec<u8> {
        let mut v = Vec::new();
        for k in ks {
            v.extend_from_slice(&k.to_le_bytes());
        }
        v
    }

    #[test]
    fn fletcher2_known_vectors() {
        // Vectors from `tests/unit/test_fletcher.c` (C `test_fletcher2_known`):
        // one pair {x, y} yields {x, y, x, y}.
        let zc = fletcher2_compute(&words64(&[1, 2]));
        assert_eq!(zc.as_words(), [1, 2, 1, 2]);

        // two pairs {w, x, y, z} yield {w+y, x+z, 2w+y, 2x+z}.
        let zc = fletcher2_compute(&words64(&[1, 2, 3, 4]));
        assert_eq!(zc.as_words(), [4, 6, 5, 8]);
    }

    #[test]
    fn fletcher2_empty_is_zero() {
        assert_eq!(fletcher2_compute(&[]), ZioCksum::ZERO);
        assert_eq!(fletcher2_compute(&[0u8; 8]), ZioCksum::ZERO);
        assert_eq!(fletcher2_compute(&[0u8; 16]), ZioCksum::ZERO);
    }

    #[test]
    fn fletcher2_trailing_partial_word_ignored() {
        // Only whole 64-bit words are processed: 8B == 15B (1 word + 7 extra
        // bytes) and 16B == 23B (2 words + 7 extra bytes).
        let a = words64(&[0xDEAD_BEEF_CAFE_BABE]);
        let mut b = a.clone();
        b.extend_from_slice(&[0xAA; 7]);
        assert_eq!(fletcher2_compute(&a), fletcher2_compute(&b));

        let c = words64(&[1, 2, 3, 4]);
        let mut d = c.clone();
        d.extend_from_slice(&[0xBB; 7]);
        assert_eq!(fletcher2_compute(&c), fletcher2_compute(&d));
    }

    #[test]
    fn fletcher2_verify_roundtrip_and_bitflip() {
        let data = words64(&[0xDEAD_BEEF_CAFE_BABE, 0x0123_4567_89AB_CDEF, 5]);
        let zc = fletcher2_compute(&data);
        assert!(fletcher2_verify(&data, zc));

        // A single-bit flip in any word must be detected: the word's delta
        // is non-zero, so both its lane's `a` and `b` move.
        for i in 0..16usize {
            for bit in 0..8u8 {
                let mut b = data.clone();
                b[i] ^= 1 << bit;
                assert!(
                    !fletcher2_verify(&b, zc),
                    "bit {bit} in byte {i} not detected"
                );
            }
        }

        // An adjacent double-bit flip (two bits in one word) must also be
        // detected.
        for i in 0..16usize {
            for b1 in 0..7u8 {
                let mut bad = data.clone();
                bad[i] ^= (1 << b1) | (1 << (b1 + 1));
                assert!(
                    !fletcher2_verify(&bad, zc),
                    "adjacent bits {b1}/{} in byte {i} not detected",
                    b1 + 1
                );
            }
        }
    }

    #[test]
    fn fletcher2_lane_semantics() {
        // Lane structure: over words [e0, o0, e1, o1, …] lane 0 folds the
        // even-indexed words and lane 1 the odd-indexed ones, each with its
        // own (a, b) recurrence — the digest words are {a0, a1, b0, b1}.
        let zc = fletcher2_compute(&words64(&[10, 1, 20, 2]));
        // a0 = 10+20 = 30; a1 = 1+2 = 3; b0 = 30+10 = 40; b1 = 3+1 = 4.
        assert_eq!(zc.as_words(), [30, 3, 40, 4]);

        // All-odd lane empty (words [e0, 0, e1, 0]): lane 1 is zero.
        let zc = fletcher2_compute(&words64(&[7, 0, 9, 0]));
        assert_eq!(zc.as_words(), [16, 0, 23, 0]);

        // Lane-swap symmetry: swapping even/odd word positions swaps the
        // digest pairs ({a0, a1, b0, b1} → {a1, a0, b1, b0}).
        let ab = fletcher2_compute(&words64(&[11, 5, 13, 7, 17, 3]));
        let ba = fletcher2_compute(&words64(&[5, 11, 7, 13, 3, 17]));
        let a = ab.as_words();
        let b = ba.as_words();
        assert_eq!((a[0], a[1], a[2], a[3]), (b[1], b[0], b[3], b[2]));

        // A single word (odd word count): the tail-word guard updates lane 0
        // only — the digest is {w, 0, w, 0} (the C reference would read one
        // word past the buffer for the missing lane-1 partner).
        let zc = fletcher2_compute(&words64(&[0xA5A5_A5A5_A5A5_A5A5]));
        assert_eq!(
            zc.as_words(),
            [0xA5A5_A5A5_A5A5_A5A5, 0, 0xA5A5_A5A5_A5A5_A5A5, 0]
        );
    }

    /// Proves the Rust **fletcher2** port is byte-for-byte identical to the
    /// OpenZFS C reference for the golden-vector inputs (prefixes of the
    /// shared deterministic input, incl. the trailing-partial-word cases),
    /// in both the native and the byteswap variant.
    #[test]
    fn fletcher2_matches_c_oracle() {
        use super::golden_vectors as g;
        let input: Vec<u8> = (0..g::FLETCHER2_INPUT_LEN as u32)
            .map(g::fletcher2_input_byte)
            .collect();
        for v in g::FLETCHER2_VECTORS {
            assert_eq!(
                fletcher2_compute(&input[..v.len]).as_bytes(),
                v.native,
                "fletcher2 native mismatch at len={}",
                v.len
            );
            assert_eq!(
                fletcher2_compute_byteswap(&input[..v.len]).as_bytes(),
                v.byteswap,
                "fletcher2 byteswap mismatch at len={}",
                v.len
            );
        }
    }

    /// Proves the Rust **fletcher4** port is byte-for-byte identical to the
    /// OpenZFS C reference for the golden-vector inputs (prefixes of the
    /// shared deterministic input, incl. the trailing-partial-word cases),
    /// in both the native and the byteswap variant. Pinned from
    /// `tests/oracle/fletcher4_golden.c` (a 1:1 port of
    /// `fletcher_4_scalar_native` / `fletcher_4_scalar_byteswap`,
    /// `module/zcommon/zfs_fletcher.c`); regenerate with `make golden`.
    #[test]
    fn fletcher4_matches_c_oracle() {
        use super::golden_vectors as g;
        let input: Vec<u8> = (0..g::FLETCHER2_INPUT_LEN as u32)
            .map(g::fletcher2_input_byte)
            .collect();
        for v in g::FLETCHER4_VECTORS {
            assert_eq!(
                fletcher4_compute(&input[..v.len]).as_bytes(),
                v.native,
                "fletcher4 native mismatch at len={}",
                v.len
            );
            assert_eq!(
                fletcher4_compute_byteswap(&input[..v.len]).as_bytes(),
                v.byteswap,
                "fletcher4 byteswap mismatch at len={}",
                v.len
            );
        }
    }

    #[test]
    fn zio_cksum_layout_is_32_bytes() {
        assert_eq!(core::mem::size_of::<ZioCksum>(), 32);
        let zc = ZioCksum::from_words([1, 2, 3, 4]);
        let bytes = zc.as_bytes();
        assert_eq!(bytes.len(), 32);
        // Little-endian word 0 = 0x01.
        assert_eq!(&bytes[0..4], &[0x01, 0x00, 0x00, 0x00]);
        assert_eq!(bytes[4..8], [0, 0, 0, 0]);
        assert_eq!(ZioCksum::from_bytes(bytes), zc);
    }

    #[test]
    fn checksum_enum_values_match_c() {
        assert_eq!(ZioChecksum::Inherit.as_u8(), 0);
        assert_eq!(ZioChecksum::On.as_u8(), 1);
        assert_eq!(ZioChecksum::Off.as_u8(), 2);
        assert_eq!(ZioChecksum::Label.as_u8(), 3);
        assert_eq!(ZioChecksum::GangHeader.as_u8(), 4);
        assert_eq!(ZioChecksum::Zilog.as_u8(), 5);
        assert_eq!(ZioChecksum::Fletcher2.as_u8(), 6);
        assert_eq!(ZioChecksum::Fletcher4.as_u8(), 7);
        assert_eq!(ZioChecksum::Sha256.as_u8(), 8);
        assert_eq!(ZioChecksum::Zilog2.as_u8(), 9);
        assert_eq!(ZioChecksum::NoParity.as_u8(), 10);
        assert_eq!(ZioChecksum::Sha512.as_u8(), 11);
        assert_eq!(ZioChecksum::Skein.as_u8(), 12);
        assert_eq!(ZioChecksum::Edonr.as_u8(), 13);
        assert_eq!(ZioChecksum::Blake3.as_u8(), 14);
        assert_eq!(ZioChecksum::Functions.as_u8(), 15);
        assert_eq!(ZIO_CHECKSUM_ON_VALUE, ZioChecksum::Fletcher4);
    }

    #[test]
    fn checksum_from_u8_roundtrip_and_reject() {
        for v in 0..15u8 {
            let c = ZioChecksum::from_u8(v).expect("in-range value must be known");
            assert_eq!(c.as_u8(), v);
        }
        assert!(
            ZioChecksum::from_u8(15).is_none(),
            "Functions is a sentinel"
        );
        assert!(ZioChecksum::from_u8(16).is_none());
        assert!(ZioChecksum::from_u8(255).is_none());
    }

    #[test]
    fn checksum_option_u16_pinned_decodes() {
        // `FUNCTION | VERIFY` option values decode to the function + verify.
        // fletcher4 (7) | 0x100 = 0x107 → (Fletcher4, verify).
        assert_eq!(
            ZioChecksum::from_option_u16(0x107),
            Some(ChecksumOption {
                checksum: ZioChecksum::Fletcher4,
                verify: true
            })
        );
        // sha256 (8) | 0x100 = 0x108 → (Sha256, verify).
        assert_eq!(
            ZioChecksum::from_option_u16(0x108),
            Some(ChecksumOption {
                checksum: ZioChecksum::Sha256,
                verify: true
            })
        );
        // ON | VERIFY (0x101) decodes to `On` + verify — a pure decode, with no
        // On→fletcher4 resolution (that is the C `select` layer's job).
        assert_eq!(
            ZioChecksum::from_option_u16(0x101),
            Some(ChecksumOption {
                checksum: ZioChecksum::On,
                verify: true
            })
        );
        // Plain (un-verified) values decode with verify cleared.
        assert_eq!(
            ZioChecksum::from_option_u16(0),
            Some(ChecksumOption {
                checksum: ZioChecksum::Inherit,
                verify: false
            })
        );
        assert_eq!(
            ZioChecksum::from_option_u16(7),
            Some(ChecksumOption {
                checksum: ZioChecksum::Fletcher4,
                verify: false
            })
        );
        // ZIO_CHECKSUM_VERIFY is exactly bit 8; MASK is the low 8 bits.
        assert_eq!(ZIO_CHECKSUM_VERIFY, 1 << 8);
        assert_eq!(ZIO_CHECKSUM_MASK, 0x00ff);
    }

    #[test]
    fn checksum_option_u16_exhaustive_functions_both_ways() {
        // Every real function value (0..15) decodes with verify = false…
        for v in 0..15u8 {
            let expect = ZioChecksum::from_u8(v).expect("in-range");
            assert_eq!(
                ZioChecksum::from_option_u16(v as u16),
                Some(ChecksumOption {
                    checksum: expect,
                    verify: false
                }),
                "plain value {v}"
            );
        }
        // …and the same set decodes with verify = true when bit 8 is set.
        for v in 0..15u8 {
            let expect = ZioChecksum::from_u8(v).expect("in-range");
            let opt = v as u16 | ZIO_CHECKSUM_VERIFY;
            assert_eq!(
                ZioChecksum::from_option_u16(opt),
                Some(ChecksumOption {
                    checksum: expect,
                    verify: true
                }),
                "verify value {opt:#x}"
            );
        }
    }

    #[test]
    fn checksum_option_u16_rejects_reserved_bits_and_sentinels() {
        // `Functions` (15) is not a real checksum → rejected, with or
        // without the VERIFY bit.
        assert!(ZioChecksum::from_option_u16(15).is_none());
        assert!(ZioChecksum::from_option_u16(15 | ZIO_CHECKSUM_VERIFY).is_none());
        // A value above `Functions` in the low byte → rejected.
        assert!(ZioChecksum::from_option_u16(16).is_none());
        // Any reserved bit (9-15) set → rejected.
        assert!(ZioChecksum::from_option_u16(1 << 9).is_none());
        assert!(ZioChecksum::from_option_u16(0x107 | (1 << 10)).is_none());
        assert!(ZioChecksum::from_option_u16(0xFFFF).is_none());
        // `from_u8` (the 8-bit blkprop byte) remains strict: it rejects
        // everything >= FUNCTIONS and never sees the VERIFY bit.
        for v in 15..=255u8 {
            assert!(
                ZioChecksum::from_u8(v).is_none(),
                "from_u8({v}) must be None"
            );
        }
    }

    #[test]
    fn checksum_implemented_set() {
        // Implemented: the pool default, the two-lane fletcher2 (ZIL), the
        // embedded-transport aliases (zilog / zilog2 / label / gang_header),
        // noparity (the C no-op), the two unsalted SHA-2, and the three
        // salted checksums (R4).
        assert!(ZioChecksum::Fletcher2.is_implemented());
        assert!(ZioChecksum::Fletcher4.is_implemented());
        assert!(ZioChecksum::Sha256.is_implemented());
        assert!(ZioChecksum::Sha512.is_implemented());
        assert!(ZioChecksum::Label.is_implemented());
        assert!(ZioChecksum::GangHeader.is_implemented());
        assert!(ZioChecksum::Zilog.is_implemented());
        assert!(ZioChecksum::Zilog2.is_implemented());
        assert!(ZioChecksum::NoParity.is_implemented());
        assert!(ZioChecksum::Skein.is_implemented());
        assert!(ZioChecksum::Edonr.is_implemented());
        assert!(ZioChecksum::Blake3.is_implemented());
        // Not implemented (recognized, rejected with OpenZFS behaviour).
        for v in [ZioChecksum::Inherit, ZioChecksum::On, ZioChecksum::Off] {
            assert!(!v.is_implemented(), "{} must be rejected", v.name());
        }

        // The embedded transport (`ZCHECKSUM_FLAG_EMBEDDED`) is exactly the
        // zilog / zilog2 / label / gang_header set.
        for v in [
            ZioChecksum::Label,
            ZioChecksum::GangHeader,
            ZioChecksum::Zilog,
            ZioChecksum::Zilog2,
        ] {
            assert!(v.is_embedded(), "{} must be embedded", v.name());
        }
        for v in [
            ZioChecksum::Inherit,
            ZioChecksum::On,
            ZioChecksum::Off,
            ZioChecksum::Fletcher2,
            ZioChecksum::Fletcher4,
            ZioChecksum::Sha256,
            ZioChecksum::Sha512,
            ZioChecksum::NoParity,
            ZioChecksum::Skein,
            ZioChecksum::Edonr,
            ZioChecksum::Blake3,
        ] {
            assert!(!v.is_embedded(), "{} must not be embedded", v.name());
        }
    }

    /// `fletcher4a` is not a real OpenZFS checksum — the fletcher family is
    /// only `fletcher2` / `fletcher4` (`include/sys/zio.h`). The `fletcher4`
    /// SIMD variants all produce the *same* digest as the scalar reference, so
    /// the "optional checksum" `fletcher4a` reduces to the already-implemented
    /// `fletcher4` (whose known-vector tests prove parity with the C
    /// `fletcher_4_scalar_native`). This test documents that and pins the
    /// scalar fletcher4 digest so an (identical) SIMD variant would agree.
    #[test]
    fn fletcher4a_is_not_a_distinct_checksum() {
        // No `fletcher4a` enum value exists (the surface matches C exactly).
        // The raw value 7 is `fletcher4` (implemented), and there is no
        // separate value for a "fletcher4a" SIMD algorithm.
        assert_eq!(ZioChecksum::from_u8(7), Some(ZioChecksum::Fletcher4));
        assert!(ZioChecksum::Fletcher4.is_implemented());
        // The scalar digest the SIMD variants must reproduce.
        let zc = fletcher4_compute(&[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(
            zc.as_words(),
            [0x01020304, 0x01020304, 0x01020304, 0x01020304]
        );
    }

    /// Proves the Rust **edonr** port is byte-for-byte identical to the OpenZFS
    /// C reference for the golden-vector inputs (a 32-byte salt over prefixes
    /// of a 4 KiB pseudo-random input, including the multi-block cases).
    #[test]
    fn edonr_matches_c_oracle() {
        use super::golden_vectors as g;
        for v in g::GOLDEN_VECTORS {
            let got = edonr_compute(&g::GOLDEN_SALT, &g::GOLDEN_INPUT[..v.len]);
            assert_eq!(got.as_bytes(), v.edonr, "edonr mismatch at len={}", v.len);
        }
    }

    /// Proves the Rust **skein** port is byte-for-byte identical to the OpenZFS
    /// C reference for the golden-vector inputs.
    #[test]
    fn skein_matches_c_oracle() {
        use super::golden_vectors as g;
        for v in g::GOLDEN_VECTORS {
            let got = skein_compute(&g::GOLDEN_SALT, &g::GOLDEN_INPUT[..v.len]);
            assert_eq!(got.as_bytes(), v.skein, "skein mismatch at len={}", v.len);
        }
    }

    /// Proves the Rust **blake3** port is byte-for-byte identical to the
    /// OpenZFS C reference for the golden-vector inputs.
    #[test]
    fn blake3_matches_c_oracle() {
        use super::golden_vectors as g;
        for v in g::GOLDEN_VECTORS {
            let got = blake3_compute(&g::GOLDEN_SALT, &g::GOLDEN_INPUT[..v.len]);
            assert_eq!(got.as_bytes(), v.blake3, "blake3 mismatch at len={}", v.len);
        }
    }

    /// Deterministic round-trip + single-bit-flip + salt-sensitivity for each
    /// salted checksum (the "verify" half of the parity contract).
    #[test]
    fn salted_roundtrip_bitflip_and_salt() {
        use super::golden_vectors as g;
        let data: Vec<u8> = g::GOLDEN_INPUT[..2048].to_vec();

        // A single-bit flip in the data must be detected, and a different salt
        // must yield a different digest — for each of the three salted checksums.
        let mut bad = data.clone();
        bad[123] ^= 0x02;
        let mut alt = g::GOLDEN_SALT;
        alt[0] ^= 0xFF;

        // edonr
        let zc = edonr_compute(&g::GOLDEN_SALT, &data);
        assert!(!zc.is_zero());
        assert!(
            edonr_verify(&g::GOLDEN_SALT, &data, zc),
            "edonr round-trip failed"
        );
        assert!(
            !edonr_verify(&g::GOLDEN_SALT, &bad, zc),
            "edonr bit flip not detected"
        );
        assert_ne!(
            edonr_compute(&alt, &data),
            zc,
            "edonr salt must change digest"
        );

        // skein
        let zc = skein_compute(&g::GOLDEN_SALT, &data);
        assert!(!zc.is_zero());
        assert!(
            skein_verify(&g::GOLDEN_SALT, &data, zc),
            "skein round-trip failed"
        );
        assert!(
            !skein_verify(&g::GOLDEN_SALT, &bad, zc),
            "skein bit flip not detected"
        );
        assert_ne!(
            skein_compute(&alt, &data),
            zc,
            "skein salt must change digest"
        );

        // blake3
        let zc = blake3_compute(&g::GOLDEN_SALT, &data);
        assert!(!zc.is_zero());
        assert!(
            blake3_verify(&g::GOLDEN_SALT, &data, zc),
            "blake3 round-trip failed"
        );
        assert!(
            !blake3_verify(&g::GOLDEN_SALT, &bad, zc),
            "blake3 bit flip not detected"
        );
        assert_ne!(
            blake3_compute(&alt, &data),
            zc,
            "blake3 salt must change digest"
        );
    }

    #[test]
    fn sha256_known_vectors() {
        // Standard (FIPS 180 / sha256sum) vectors, with the C word-order
        // convention applied: each 64-bit digest word byte-swapped
        // (`sha2_zfs.c` `SHA2Final` host order + `BE_64`), i.e.
        // `ZioCksum::from_bytes(standard).bswap()`.
        let empty = sha256_compute(b"");
        let standard_empty = ZioCksum::from_bytes([
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55,
        ]);
        assert_eq!(empty, standard_empty.bswap());
        let abc = sha256_compute(b"abc");
        let standard_abc = ZioCksum::from_bytes([
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ]);
        assert_eq!(abc, standard_abc.bswap());
        // Spot-check the byte-swapped shape of the first and last words
        // (each 8-byte word reversed, e.g. W0 `ba 78 16 bf 8f 01 cf ea`
        // → `ea cf 01 8f bf 16 78 ba`).
        assert_eq!(abc.as_bytes()[..4], [0xea, 0xcf, 0x01, 0x8f]);
        assert_eq!(abc.as_bytes()[28..], [0x61, 0xff, 0x10, 0xb4]);
    }

    #[test]
    fn sha512_is_sha512_256() {
        // NIST SHA-512/256 vectors: the on-disk bytes are the standard
        // digest byte sequence as-is (`abd_checksum_sha512_native` has no
        // `BE_64` fixup, unlike sha256).
        let empty = sha512_compute(b"");
        assert_eq!(
            empty.as_bytes(),
            [
                0xc6, 0x72, 0xb8, 0xd1, 0xef, 0x56, 0xed, 0x28, 0xab, 0x87, 0xc3, 0x62, 0x2c, 0x51,
                0x14, 0x06, 0x9b, 0xdd, 0x3a, 0xd7, 0xb8, 0xf9, 0x73, 0x74, 0x98, 0xd0, 0xc0, 0x1e,
                0xce, 0xf0, 0x96, 0x7a,
            ]
        );
        let abc = sha512_compute(b"abc");
        assert_eq!(
            abc.as_bytes(),
            [
                0x53, 0x04, 0x8e, 0x26, 0x81, 0x94, 0x1e, 0xf9, 0x9b, 0x2e, 0x29, 0xb7, 0x6b, 0x4c,
                0x7d, 0xab, 0xe4, 0xc2, 0xd0, 0xc6, 0x34, 0xfc, 0x6d, 0x46, 0xe0, 0xe2, 0xf1, 0x31,
                0x07, 0xe7, 0xaf, 0x23,
            ]
        );
    }

    #[test]
    fn sha256_verify_roundtrip_and_bitflip() {
        let data: Vec<u8> = (0..256u16).map(|i| (i * 7) as u8).collect();
        let zc = sha256_compute(&data);
        assert!(!zc.is_zero());
        assert!(sha256_verify(&data, zc));

        // Flip a single bit → deterministic failure.
        let mut bad = data.clone();
        bad[17] ^= 0x40;
        assert!(!sha256_verify(&bad, zc), "single-bit flip must be detected");
    }

    #[test]
    fn sha512_verify_roundtrip_and_bitflip() {
        let data: Vec<u8> = (0..256u16).map(|i| (i ^ (i >> 8)) as u8).collect();
        let zc = sha512_compute(&data);
        assert!(!zc.is_zero());
        assert!(sha512_verify(&data, zc));

        // Flip a single bit → deterministic failure.
        let mut bad = data.clone();
        bad[200] ^= 0x02;
        assert!(!sha512_verify(&bad, zc), "single-bit flip must be detected");
    }

    #[test]
    fn checksum_names() {
        assert_eq!(ZioChecksum::Fletcher4.name(), "fletcher4");
        assert_eq!(ZioChecksum::Sha256.name(), "sha256");
        assert_eq!(ZioChecksum::Inherit.name(), "inherit");
    }

    // ── R7 — byte-order (big-endian) conversion path ─────────────────

    /// Reverse a buffer's bytes within each 4-byte group (the transform that
    /// maps a little-endian word stream to the big-endian word stream).
    fn reverse_4_groups(b: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(b.len());
        for chunk in b.chunks(4) {
            out.extend(chunk.iter().rev());
        }
        out
    }

    #[test]
    fn fletcher4_byteswap_known_vector() {
        // Bytes `[01 02 03 04]`: native (little-endian word) reads 0x04030201;
        // the byteswap variant reads the same bytes as a big-endian word, 0x01020304.
        assert_eq!(
            fletcher4_compute(&[0x01, 0x02, 0x03, 0x04]).as_words(),
            [0x04030201; 4]
        );
        assert_eq!(
            fletcher4_compute_byteswap(&[0x01, 0x02, 0x03, 0x04]).as_words(),
            [0x01020304; 4]
        );
        assert!(fletcher4_verify_byteswap(
            &[0x01, 0x02, 0x03, 0x04],
            fletcher4_compute_byteswap(&[0x01, 0x02, 0x03, 0x04])
        ));
    }

    #[test]
    fn fletcher4_byteswap_differs_from_native_on_asymmetric_data() {
        // On a non-palindromic word the two digests must differ (otherwise
        // the byte-order bit would be meaningless).
        let data = words(&[0xDEAD_BEEF, 0x1234_5678, 0xCAFEBABE]);
        assert_ne!(fletcher4_compute(&data), fletcher4_compute_byteswap(&data));
    }

    #[test]
    fn fletcher4_byteswap_cross_impl_invariant() {
        // Core interop invariant: the byteswap variant over the host bytes
        // equals the native fletcher4 over the same bytes with each 4-byte
        // group reversed (i.e. native over big-endian word order).
        let data = words(&[
            0x0102_0304,
            0xDEAD_BEEF,
            0x1234_5678,
            0xCAFEBABE,
            0x00FF_00FF,
        ]);
        let swapped = fletcher4_compute_byteswap(&data);
        let native_over_reversed = fletcher4_compute(&reverse_4_groups(&data));
        assert_eq!(swapped, native_over_reversed);
    }

    #[test]
    fn fletcher4_byteswap_verify_bitflip() {
        let data = words(&[0xDEAD_BEEF, 0x1234_5678]);
        let zc = fletcher4_compute_byteswap(&data);
        assert!(fletcher4_verify_byteswap(&data, zc));
        let mut bad = data.clone();
        bad[2] ^= 0x40;
        assert!(
            !fletcher4_verify_byteswap(&bad, zc),
            "single-bit flip must be detected"
        );
    }

    /// Reverse a buffer's bytes within each 8-byte group (the transform that
    /// maps a little-endian u64 word stream to the big-endian word stream).
    fn reverse_8_groups(b: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(b.len());
        for chunk in b.chunks(8) {
            out.extend(chunk.iter().rev());
        }
        out
    }

    #[test]
    fn fletcher2_byteswap_known_vector() {
        // Bytes [01 02 03 04 05 06 07 08]: native (little-endian word) reads
        // 0x0807060504030201; the byteswap variant reads the same bytes as a
        // big-endian word, 0x0102030405060708. A single word updates lane 0
        // only ({w, 0, w, 0}).
        assert_eq!(
            fletcher2_compute(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]).as_words(),
            [0x0807_0605_0403_0201, 0, 0x0807_0605_0403_0201, 0]
        );
        assert_eq!(
            fletcher2_compute_byteswap(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08])
                .as_words(),
            [0x0102_0304_0506_0708, 0, 0x0102_0304_0506_0708, 0]
        );
        assert!(fletcher2_verify_byteswap(
            &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
            fletcher2_compute_byteswap(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08])
        ));
    }

    #[test]
    fn fletcher2_byteswap_equals_native_over_word_swapped() {
        // Core interop invariant: the byteswap variant over the host bytes
        // equals the native fletcher2 over the same bytes with each 8-byte
        // group reversed (i.e. native over big-endian word order).
        let data = words64(&[
            0x0102_0304_0506_0708,
            0xDEAD_BEEF_CAFE_BABE,
            0x0123_4567_89AB_CDEF,
            5,
        ]);
        let swapped = fletcher2_compute_byteswap(&data);
        let native_over_reversed = fletcher2_compute(&reverse_8_groups(&data));
        assert_eq!(swapped, native_over_reversed);
        // And the digests differ on non-palindromic data (otherwise the
        // byte-order bit would be meaningless).
        assert_ne!(fletcher2_compute(&data), fletcher2_compute_byteswap(&data));
    }

    #[test]
    fn fletcher2_byteswap_verify_bitflip() {
        let data = words64(&[0xDEAD_BEEF_CAFE_BABE, 0x1234_5678_9ABC_DEF0]);
        let zc = fletcher2_compute_byteswap(&data);
        assert!(fletcher2_verify_byteswap(&data, zc));
        let mut bad = data.clone();
        bad[2] ^= 0x40;
        assert!(
            !fletcher2_verify_byteswap(&bad, zc),
            "single-bit flip must be detected"
        );
    }

    #[test]
    fn sha512_byteswap_equals_word_swapped_native() {
        // The byteswap variant is exactly the native digest with its four
        // 64-bit words byte-swapped (BSWAP_64).
        let data: Vec<u8> = (0..256u16).map(|i| (i ^ (i >> 8)) as u8).collect();
        let native = sha512_compute(&data);
        assert_eq!(sha512_compute_byteswap(&data), native.bswap());
        assert_ne!(
            sha512_compute_byteswap(&data),
            native,
            "digest is non-palindromic"
        );
        assert!(sha512_verify_byteswap(
            &data,
            sha512_compute_byteswap(&data)
        ));
        assert!(
            !sha512_verify_byteswap(&data, native),
            "byteswap digest differs from native"
        );
    }

    #[test]
    fn cksum_bswap_is_involution() {
        let zc = fletcher4_compute(&words(&[1, 2, 3, 4, 5]));
        assert_eq!(zc.bswap().bswap(), zc);
        // Each word is independently byte-swapped.
        let w = [0x0102_0304_0506_0708u64, 0, 0x8000_0000_0000_0000, 7];
        let z = ZioCksum::from_words(w);
        assert_eq!(
            z.bswap().as_words(),
            [
                0x0807_0605_0403_0201,
                0,
                0x0000_0000_0000_0080,
                0x0700_0000_0000_0000,
            ]
        );
    }

    #[test]
    fn byteswap_uint64_array_involution() {
        let mut buf = [1u64, 0x0102_0304_0506_0708, 0xFF];
        let orig = buf;
        byteswap_uint64_array(&mut buf);
        // Each word is independently byte-swapped.
        assert_eq!(
            buf,
            [
                0x0100_0000_0000_0000,
                0x0807_0605_0403_0201,
                0xFF00_0000_0000_0000
            ]
        );
        byteswap_uint64_array(&mut buf);
        assert_eq!(buf, orig, "byte-swap is an involution");
    }
}
