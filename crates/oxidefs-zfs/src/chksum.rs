//! # Checksum: the ZFS checksum option surface + fletcher4 / sha256 / sha512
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
//! the *full* surface is known and recognized, but **only fletcher4, sha256
//! and sha512 are implemented**: any other checksum is recognized and
//! **rejected** (never silently misread).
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
/// test. The *full* surface is recognized; fletcher4 / sha256 / sha512
/// implement a transform — the rest are rejected on the I/O path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioChecksum {
    /// Inherit the checksum from the parent (resolution marker).
    Inherit = 0,
    /// Checksum "on" (resolved to [`ZIO_CHECKSUM_ON_VALUE`]).
    On = 1,
    /// Checksum "off" (no checksum / identity).
    Off = 2,
    /// A label / non-data checksum.
    Label = 3,
    /// Gang header checksum.
    GangHeader = 4,
    /// ZIL (ZFS intent log) checksum.
    Zilog = 5,
    /// Fletcher-2 (known; not implemented — rejected).
    Fletcher2 = 6,
    /// **Fletcher-4 — the pool-default checksum (implemented).**
    Fletcher4 = 7,
    /// **SHA-256 (implemented — `sha2` `no_std` crate, rule #10).**
    Sha256 = 8,
    /// Zilog-2 (known; not implemented — rejected).
    Zilog2 = 9,
    /// No parity (known; not implemented — rejected).
    NoParity = 10,
    /// **SHA-512/256 (implemented — `sha2` `no_std` crate, rule #10).**
    /// OpenZFS `ZIO_CHECKSUM_SHA512` is the 256-bit SHA-512/256 digest
    /// (`SHA512_256` in `module/zfs/sha2_zfs.c`), not plain SHA-512.
    Sha512 = 11,
    /// Skein (known; not implemented — rejected).
    Skein = 12,
    /// EdonR (known; not implemented — rejected).
    Edonr = 13,
    /// Blake3 (known; not implemented — rejected).
    Blake3 = 14,
    /// Sentinel: the number of real checksum values (not selectable).
    Functions = 15,
}

/// `ZIO_CHECKSUM_ON_VALUE` — what `ZioChecksum::On` / a pool default resolves
/// to.
pub const ZIO_CHECKSUM_ON_VALUE: ZioChecksum = ZioChecksum::Fletcher4;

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

    /// Returns `true` if this value is a *known* checksum (a value the enum
    /// recognizes), as opposed to an out-of-range value.
    #[must_use]
    pub fn is_known(v: u8) -> bool {
        v < Self::FUNCTIONS
    }

    ///
    /// Returns `true` if a transform for this checksum is **implemented**
    /// (fletcher4 always; sha256 / sha512 via the `sha2` `no_std` crate,
    /// rule #10). A `no_std` crate-backed implementation (skein / edonr /
    /// blake3) would flip the corresponding value to `true`.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        matches!(
            self,
            ZioChecksum::Fletcher4 | ZioChecksum::Sha256 | ZioChecksum::Sha512
        )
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

// ─────────────────────────────────────────────────────────────────────
// fletcher4 (implemented)
// ─────────────────────────────────────────────────────────────────────

/// Compute the **fletcher4** checksum over `data`.
///
/// Port of `fletcher_4_scalar_native` (`module/zcommon/zfs_fletcher.c`): four
/// 64-bit accumulators, processing little-endian 32-bit words over
/// `data.len() / 4` words (a trailing partial word is ignored).
///
/// ```
/// use oxidefs_zfs::chksum::fletcher4_compute;
/// let zc = fletcher4_compute(&[0x04, 0x03, 0x02, 0x01]);
/// assert_eq!(zc.as_words(), [0x01020304, 0x01020304, 0x01020304, 0x01020304]);
/// ```
#[must_use]
pub fn fletcher4_compute(data: &[u8]) -> ZioCksum {
    let mut a: u64 = 0;
    let mut b: u64 = 0;
    let mut c: u64 = 0;
    let mut d: u64 = 0;

    let n_words = data.len() / 4;
    let mut i = 0;
    while i < n_words {
        let base = i * 4;
        let w =
            u32::from_le_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]) as u64;

        a = a.wrapping_add(w);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
        i += 1;
    }

    ZioCksum::from_words([a, b, c, d])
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
/// `no_std` crate (rule #10). The digest is stored in canonical byte order —
/// the C code's `BE_64(word)` per word reproduces exactly the standard
/// (e.g. `sha256sum`) byte sequence on a little-endian host, so the crate's
/// digest bytes can be stored directly.
///
/// ```
/// use oxidefs_zfs::chksum::sha256_compute;
/// // SHA-256 of "abc" (standard test vector).
/// let zc = sha256_compute(b"abc");
/// assert_eq!(
///     zc.as_bytes(),
///     [
///         0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40,
///         0xde, 0x5d, 0xae, 0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17,
///         0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
///     ]
/// );
/// ```
#[must_use]
pub fn sha256_compute(data: &[u8]) -> ZioCksum {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    let digest: [u8; ZIO_CKSUM_BYTES] = hasher.finalize().into();
    ZioCksum::from_bytes(digest)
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
/// the `sha2` `no_std` crate (rule #10), stored in canonical byte order.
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
    fn checksum_implemented_set() {
        assert!(ZioChecksum::Fletcher4.is_implemented());
        assert!(ZioChecksum::Sha256.is_implemented());
        assert!(ZioChecksum::Sha512.is_implemented());
        for v in [
            ZioChecksum::Inherit,
            ZioChecksum::On,
            ZioChecksum::Off,
            ZioChecksum::Label,
            ZioChecksum::GangHeader,
            ZioChecksum::Zilog,
            ZioChecksum::Fletcher2,
            ZioChecksum::Zilog2,
            ZioChecksum::NoParity,
            ZioChecksum::Skein,
            ZioChecksum::Edonr,
            ZioChecksum::Blake3,
        ] {
            assert!(!v.is_implemented(), "{} must be rejected", v.name());
        }
    }

    #[test]
    fn sha256_known_vectors() {
        // Standard (FIPS 180 / sha256sum) vectors — the on-disk bytes must
        // equal the canonical digest byte order (parity with `sha256sum`).
        let empty = sha256_compute(b"");
        assert_eq!(
            empty.as_bytes(),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ]
        );
        let abc = sha256_compute(b"abc");
        assert_eq!(abc.as_bytes()[..4], [0xba, 0x78, 0x16, 0xbf]);
        assert_eq!(abc.as_bytes()[28..], [0xf2, 0x00, 0x15, 0xad]);
    }

    #[test]
    fn sha512_is_sha512_256() {
        // NIST SHA-512/256 vector: SHA-512/256("") and SHA-512/256("abc")
        // (the C reference uses `SHA2Init(SHA512_256, …)`, *not* plain
        // SHA-512, whose 512-bit output would not fit `ZioCksum`).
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
}
