//! # Compression: the option surface + lz4 + zstd
//!
//! This module ports the `zio_compress` option surface from
//! `include/sys/zio_compress.h`. Per the layer rules (rules #6, #8):
//!
//! - The **full option surface** is known and recognized (every enum value is
//!   representable and decodable from the raw C value).
//! - **lz4 is implemented** (rule #10, the OpenZFS pool default) behind the
//!   transform slot, via the `lz4_flex` `no_std` crate.
//! - **zstd is implemented** (rule #10) behind the same transform slot, via
//!   the `zstd-pure-rs` crate — an **opt-in, std-only** `zstd` feature (see
//!   below). When the feature is off, `zstd` stays recognized-and-rejected.
//! - **The other algorithms are not implemented.** A block naming any of them
//!   is **rejected** with OpenZFS-identical behaviour — never
//!   silently misread.
//!
//! ## The on-disk lz4 format
//!
//! `zfs_lz4_compress_buf` / `zfs_lz4_decompress_buf` (`module/zfs/lz4_zfs.c`)
//! store a compressed block as:
//!
//! ```text
//! [ 4-byte big-endian payload length ][ LZ4 v1 block-format payload ]
//! ```
//!
//! The decompressor (`LZ4_uncompress_unknownOutputSize` in
//! `module/zfs/lz4.c`) is the stock LZ4 1.9.3 block decoder, so the
//! `lz4_flex` block codec (LZ4 v1 block format) is byte-compatible in both
//! directions. The payload length excludes the prefix, and the decompressed
//! size must equal the logical block size exactly.
//!
//! ## The on-disk zstd format
//!
//! `zfs_zstd_compress_buf` / `zfs_zstd_decompress_buf`
//! (`module/zfs/zstd_zfs.c`) store a compressed block as a **raw ZSTD frame**
//! — the direct `ZSTD_compress` / `ZSTD_decompress` output, with **no** length
//! prefix or extra header. The frame carries its own (optionally declared)
//! content size, and the decompressed size must equal the logical block size
//! exactly.
//!
//! **Parity note (zstd):** the compressed *bytes* are **not** required to be
//! byte-for-byte identical to OpenZFS's C zstd — different zstd versions
//! (e.g. 1.5.7 vs 1.6.x) and different implementations (this pure-Rust port
//! vs C) legitimately produce different frames for the same input. What is
//! guaranteed — and what the tests pin — is the **standard ZSTD frame format**
//! (so OpenZFS can decompress our blocks and vice-versa) and **byte-for-byte
//! identity of the decompressed data**.
//!
//! ## The `zstd` feature (std-only backend)
//!
//! `zstd-pure-rs` is **std-only**: it `compile_error!`s without its `std`
//! feature and uses `std::thread::local` / `Vec` throughout. The kernel
//! (`no_std`) build cannot link it (the §5 "does it use std anyway?" guard),
//! so every zstd item here is gated behind the `zstd` cargo feature. The std
//! build (unit tests) enables it; the `no_std` build leaves it off and keeps
//! `zstd` recognized-and-rejected.

use core::fmt;

use alloc::vec;
use alloc::vec::Vec;

/// The length of the on-disk lz4 size prefix, in bytes
/// (`sizeof (uint32_t)` in `zfs_lz4_compress_buf`).
pub const LZ4_PREFIX_LEN: usize = 4;

/// The `zio_compress` option (`include/sys/zio_compress.h`), exact C values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioCompress {
    /// Inherit the compression from the parent (resolution marker).
    Inherit = 0,
    /// Compression "on" (resolved to the pool's default algorithm).
    On = 1,
    /// Compression "off" (no compression / identity) — the only value with no
    /// transform.
    Off = 2,
    /// lzjb (known; not implemented — rejected).
    Lzjb = 3,
    /// Empty (known; not implemented — rejected).
    Empty = 4,
    /// gzip level 1 (known; not implemented — rejected).
    Gzip1 = 5,
    /// gzip level 2 (known; not implemented — rejected).
    Gzip2 = 6,
    /// gzip level 3 (known; not implemented — rejected).
    Gzip3 = 7,
    /// gzip level 4 (known; not implemented — rejected).
    Gzip4 = 8,
    /// gzip level 5 (known; not implemented — rejected).
    Gzip5 = 9,
    /// gzip level 6 (known; not implemented — rejected).
    Gzip6 = 10,
    /// gzip level 7 (known; not implemented — rejected).
    Gzip8 = 11,
    /// gzip level 8 (known; not implemented — rejected).
    Gzip9 = 12,
    /// gzip level 9 (known; not implemented — rejected).
    Gzip10 = 13,
    /// ZLE (known; not implemented — rejected).
    Zle = 14,
    /// **LZ4 (implemented — `lz4_flex` `no_std` crate, rule #10; the OpenZFS
    /// pool default).**
    Lz4 = 15,
    /// **Zstandard (implemented — `zstd-pure-rs` crate behind the opt-in,
    /// std-only `zstd` feature, rule #10; recognized-and-rejected when the
    /// feature is off, e.g. in the `no_std` build).**
    Zstd = 16,
    /// Sentinel: the number of real compression values (not selectable).
    Functions = 17,
}

impl ZioCompress {
    /// The number of real compression values (the C `ZIO_COMPRESS_FUNCTIONS`).
    pub const FUNCTIONS: u8 = ZioCompress::Functions as u8;

    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value.
    ///
    /// Returns `None` for values at or above the `FUNCTIONS` sentinel.
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        if v >= Self::FUNCTIONS {
            return None;
        }
        Some(match v {
            0 => ZioCompress::Inherit,
            1 => ZioCompress::On,
            2 => ZioCompress::Off,
            3 => ZioCompress::Lzjb,
            4 => ZioCompress::Empty,
            5 => ZioCompress::Gzip1,
            6 => ZioCompress::Gzip2,
            7 => ZioCompress::Gzip3,
            8 => ZioCompress::Gzip4,
            9 => ZioCompress::Gzip5,
            10 => ZioCompress::Gzip6,
            11 => ZioCompress::Gzip8,
            12 => ZioCompress::Gzip9,
            13 => ZioCompress::Gzip10,
            14 => ZioCompress::Zle,
            15 => ZioCompress::Lz4,
            16 => ZioCompress::Zstd,
            _ => return None,
        })
    }

    /// Returns `true` if this value is a *known* compression option.
    #[must_use]
    pub fn is_known(v: u8) -> bool {
        v < Self::FUNCTIONS
    }

    /// Returns `true` if this compression option requires a transform (i.e.
    /// it is not the no-op `Off`).
    #[must_use]
    pub const fn needs_transform(self) -> bool {
        !matches!(self, ZioCompress::Off)
    }

    /// Returns `true` if a transform for this compression option is
    /// **implemented** in this crate (rule #10): `Off` is a no-op and `Lz4`
    /// is backed by the `lz4_flex` `no_std` crate. `Zstd` is implemented
    /// only when the opt-in `zstd` feature is enabled (the `zstd-pure-rs`
    /// backend is std-only and never enters the `no_std` build). Every other
    /// value is recognized but rejected, never silently misread.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        match self {
            ZioCompress::Off | ZioCompress::Lz4 => true,
            #[cfg(feature = "zstd")]
            ZioCompress::Zstd => true,
            _ => false,
        }
    }

    /// The OpenZFS name for this compression option.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioCompress::Inherit => "inherit",
            ZioCompress::On => "on",
            ZioCompress::Off => "off",
            ZioCompress::Lzjb => "lzjb",
            ZioCompress::Empty => "empty",
            ZioCompress::Gzip1 => "gzip-1",
            ZioCompress::Gzip2 => "gzip-2",
            ZioCompress::Gzip3 => "gzip-3",
            ZioCompress::Gzip4 => "gzip-4",
            ZioCompress::Gzip5 => "gzip-5",
            ZioCompress::Gzip6 => "gzip-6",
            ZioCompress::Gzip8 => "gzip-7",
            ZioCompress::Gzip9 => "gzip-8",
            ZioCompress::Gzip10 => "gzip-9",
            ZioCompress::Zle => "zle",
            ZioCompress::Lz4 => "lz4",
            ZioCompress::Zstd => "zstd",
            ZioCompress::Functions => "functions",
        }
    }
}

impl fmt::Display for ZioCompress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// lz4 (implemented, rule #10)
// ─────────────────────────────────────────────────────────────────────

/// `ZIO_COMPRESS_LZ4_ON_VALUE` (`include/sys/zio.h`) — what compression "on"
/// resolves to when the `lz4_compress` pool feature is active.
pub const ZIO_COMPRESS_LZ4_ON_VALUE: ZioCompress = ZioCompress::Lz4;

/// Errors from [`lz4_decompress`] — a corrupt on-disk lz4 block
/// (`zfs_lz4_decompress_buf` → `EIO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lz4Error {
    /// The size prefix is invalid, the payload cannot be decompressed, or it
    /// does not expand to exactly the expected logical size.
    Corrupt,
}

impl fmt::Display for Lz4Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lz4Error::Corrupt => f.write_str("corrupt lz4 block"),
        }
    }
}

/// Compress `data` with LZ4 into the on-disk lz4 block form (OpenZFS
/// `ZIO_COMPRESS_LZ4`).
///
/// The result is the exact on-disk byte sequence (`zfs_lz4_compress_buf`,
/// `module/zfs/lz4_zfs.c`): a **4-byte big-endian payload-length** prefix
/// (excluding the prefix itself) followed by the LZ4 v1 *block-format*
/// payload produced by the `lz4_flex` `no_std` crate (rule #10).
///
/// Returns `None` if `data` is empty or the compressor refuses (matching the
/// C code's `bufsiz == 0` → store-uncompressed path); the caller then stores
/// the data uncompressed.
#[must_use]
pub fn lz4_compress(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let mut payload = vec![0u8; lz4_flex::block::get_maximum_output_size(data.len())];
    let payload_len = lz4_flex::block::compress_into(data, &mut payload).ok()?;
    payload.truncate(payload_len);
    let mut block = Vec::with_capacity(LZ4_PREFIX_LEN + payload_len);
    block.extend_from_slice(&(payload_len as u32).to_be_bytes());
    block.extend_from_slice(&payload);
    Some(block)
}

/// Decompress an on-disk lz4 block (a [`LZ4_PREFIX_LEN`]-byte big-endian
/// payload-length prefix + LZ4 v1 block payload) into exactly `out_len`
/// bytes (the logical block size).
///
/// Mirrors `zfs_lz4_decompress_buf` (`module/zfs/lz4_zfs.c`) via the
/// `lz4_flex` `no_std` crate (rule #10): the prefix must name a payload that
/// fits inside `block` (a longer on-disk block, e.g. with allocation tail
/// padding, is allowed), and the payload must expand to **exactly**
/// `out_len` bytes; anything else is a corrupt block ([`Lz4Error::Corrupt`],
/// → `EIO` on the I/O path).
#[must_use]
pub fn lz4_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, Lz4Error> {
    if block.len() < LZ4_PREFIX_LEN {
        return Err(Lz4Error::Corrupt);
    }
    let payload_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]) as usize;
    if payload_len + LZ4_PREFIX_LEN > block.len() {
        return Err(Lz4Error::Corrupt);
    }
    let payload = &block[LZ4_PREFIX_LEN..LZ4_PREFIX_LEN + payload_len];
    let mut out = vec![0u8; out_len];
    let decoded =
        lz4_flex::block::decompress_into(payload, &mut out).map_err(|_| Lz4Error::Corrupt)?;
    if decoded != out_len {
        return Err(Lz4Error::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────
// zstd (implemented behind the opt-in, std-only `zstd` feature, rule #10)
// ─────────────────────────────────────────────────────────────────────

/// `ZIO_COMPRESS_ZSTD_ON_VALUE` (`include/sys/zio.h`) — what compression "on"
/// resolves to when the `zstd_compress` pool feature is active.
#[cfg(feature = "zstd")]
pub const ZIO_COMPRESS_ZSTD_ON_VALUE: ZioCompress = ZioCompress::Zstd;

/// The default zstd compression level, matching OpenZFS's
/// `ZSTD_CLEVEL_DEFAULT` (3) — the level `compression=zstd` selects when no
/// `zstd-N` level is specified. The level is a *write-time* property (it is
/// not stored per-block in the blkptr and is irrelevant to decompression);
/// a real pool passes the dataset's `zstd-N` level here.
#[cfg(feature = "zstd")]
pub const ZSTD_DEFAULT_LEVEL: i32 = 3;

/// Errors from [`zstd_decompress`] — a corrupt on-disk zstd block
/// (OpenZFS `zfs_zstd_decompress_buf` → `EIO`).
#[cfg(feature = "zstd")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZstdError {
    /// The block is not a valid ZSTD frame, or it does not expand to exactly
    /// the expected logical size.
    Corrupt,
}

#[cfg(feature = "zstd")]
impl fmt::Display for ZstdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZstdError::Corrupt => f.write_str("corrupt zstd block"),
        }
    }
}

/// Compress `data` with zstd into the on-disk zstd block form (OpenZFS
/// `ZIO_COMPRESS_ZSTD`), using compression `level`.
///
/// The result is a **raw ZSTD frame** — the exact `ZSTD_compress` output
/// (`zfs_zstd_compress_buf`, `module/zfs/zstd_zfs.c`): no prefix, no extra
/// header. The frame carries the standard ZSTD format, so it is
/// OpenZFS-interoperable. The *compressed bytes* are not guaranteed to match
/// OpenZFS's C zstd byte-for-byte (different implementation / version); see
/// the module-level parity note.
///
/// Returns `None` if `data` is empty or the compressor refuses; the caller
/// then stores the data uncompressed (mirroring the C `bufsiz == 0` /
/// error path).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_compress(data: &[u8], level: i32) -> Option<Vec<u8>> {
    use zstd_pure_rs::prelude::{ZSTD_compress, ZSTD_compressBound, ZSTD_isError};

    if data.is_empty() {
        return None;
    }
    let bound = ZSTD_compressBound(data.len());
    if ZSTD_isError(bound) {
        return None;
    }
    let mut block = vec![0u8; bound];
    let written = ZSTD_compress(&mut block, data, level);
    if ZSTD_isError(written) {
        return None;
    }
    block.truncate(written);
    Some(block)
}

/// Decompress an on-disk zstd block (a raw ZSTD frame) into exactly
/// `out_len` bytes (the logical block size).
///
/// Mirrors `zfs_zstd_decompress_buf` (`module/zfs/zstd_zfs.c`) via the
/// `zstd-pure-rs` crate (rule #10): the frame must expand to **exactly**
/// `out_len` bytes; anything else (an invalid frame, or a size mismatch) is a
/// corrupt block ([`ZstdError::Corrupt`] → `EIO` on the I/O path). The
/// decompressed output is byte-for-byte identical to the original data
/// (guaranteed by the ZSTD spec and pinned by the tests).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, ZstdError> {
    use zstd_pure_rs::prelude::{ZSTD_decompress, ZSTD_isError};

    let mut out = vec![0u8; out_len];
    let decoded = ZSTD_decompress(&mut out, block);
    if ZSTD_isError(decoded) || decoded != out_len {
        return Err(ZstdError::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn compress_enum_values_match_c() {
        assert_eq!(ZioCompress::Inherit.as_u8(), 0);
        assert_eq!(ZioCompress::On.as_u8(), 1);
        assert_eq!(ZioCompress::Off.as_u8(), 2);
        assert_eq!(ZioCompress::Lzjb.as_u8(), 3);
        assert_eq!(ZioCompress::Empty.as_u8(), 4);
        // gzip-1..gzip-9 == 5..=13
        assert_eq!(ZioCompress::Gzip1.as_u8(), 5);
        assert_eq!(ZioCompress::Gzip10.as_u8(), 13);
        assert_eq!(ZioCompress::Zle.as_u8(), 14);
        assert_eq!(ZioCompress::Lz4.as_u8(), 15);
        assert_eq!(ZioCompress::Zstd.as_u8(), 16);
        assert_eq!(ZioCompress::Functions.as_u8(), 17);
    }

    #[test]
    fn compress_from_u8_roundtrip_and_reject() {
        for v in 0..17u8 {
            let c = ZioCompress::from_u8(v).expect("in-range value must be known");
            assert_eq!(c.as_u8(), v);
        }
        assert!(ZioCompress::from_u8(17).is_none());
        assert!(ZioCompress::from_u8(255).is_none());
    }

    #[test]
    fn compression_implemented_set() {
        assert!(ZioCompress::Off.is_implemented());
        assert!(ZioCompress::Lz4.is_implemented());
        // `zstd` is implemented only under the opt-in, std-only `zstd` feature;
        // in the `no_std` / default build it stays recognized-and-rejected.
        #[cfg(feature = "zstd")]
        assert!(
            ZioCompress::Zstd.is_implemented(),
            "zstd must be implemented when the `zstd` feature is enabled"
        );
        #[cfg(not(feature = "zstd"))]
        {
            for v in [
                ZioCompress::Lzjb,
                ZioCompress::Empty,
                ZioCompress::Gzip1,
                ZioCompress::Zle,
                ZioCompress::Zstd,
            ] {
                assert!(!v.is_implemented(), "{} must be rejected", v.name());
            }
        }
        assert!(!ZioCompress::Off.needs_transform());
        assert!(ZioCompress::Lz4.needs_transform());
    }

    #[test]
    fn lz4_compress_prefix_format() {
        let data = b"hello hello hello hello hello hello";
        let block = lz4_compress(data).expect("repetitive data compresses");
        let payload_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]) as usize;
        assert_eq!(block.len(), LZ4_PREFIX_LEN + payload_len);
        assert!(payload_len < data.len(), "repetitive data must shrink");
    }

    #[test]
    fn lz4_roundtrip() {
        for len in [1usize, 2, 3, 4096, 65536] {
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            let block = lz4_compress(&data).expect("compressible data compresses");
            let decoded = lz4_decompress(&block, data.len()).expect("valid block decodes");
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn lz4_empty_is_none() {
        assert!(lz4_compress(b"").is_none());
    }

    #[test]
    fn lz4_rejects_corrupt_block() {
        let data = b"some compressible compressible data here";
        let mut block = lz4_compress(data).expect("compressible");
        // A size prefix that outruns the actual block.
        block[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(lz4_decompress(&block, data.len()).is_err());
        // A block too short to hold the prefix.
        assert!(lz4_decompress(&block[..2], data.len()).is_err());
        // A wrong expected (logical) length: the payload must expand to
        // exactly `out_len`.
        let good = lz4_compress(data).expect("compressible");
        assert!(lz4_decompress(&good, data.len() + 1).is_err());
    }

    // ── zstd (opt-in, std-only `zstd` feature) ─────────────────────

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_roundtrip_is_byte_identical() {
        // The parity gate: decompressed data must be byte-for-byte identical
        // to the original (the compressed frame bytes need not match OpenZFS).
        for len in [1usize, 2, 3, 128, 4096, 65536] {
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            let block = zstd_compress(&data, ZSTD_DEFAULT_LEVEL).expect("compressible");
            let decoded = zstd_decompress(&block, data.len()).expect("valid frame decodes");
            assert_eq!(decoded, data, "decompressed data must be byte-identical");
        }
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_roundtrip_random_data() {
        // Pseudo-random (low-redundancy) data: must still round-trip exactly,
        // even when it does not compress below its original size.
        let mut data = vec![0u8; 4096];
        let mut state: u64 = 0x243f_6a88_85a3_08d3;
        for b in data.iter_mut() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        let block = zstd_compress(&data, ZSTD_DEFAULT_LEVEL).expect("compressible");
        let decoded = zstd_decompress(&block, data.len()).expect("valid frame decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_compress_is_a_standard_zstd_frame() {
        // The on-disk form is a raw ZSTD frame: it must begin with the ZSTD
        // magic number (little-endian `0xFD2FB528`), so OpenZFS (and any other
        // ZSTD decoder) can recognize and decompress it.
        let data = b"hello hello hello hello hello hello";
        let block = zstd_compress(data, ZSTD_DEFAULT_LEVEL).expect("compressible");
        assert!(block.len() >= 4, "frame must hold the magic number");
        let magic = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        assert_eq!(
            magic, 0xFD2F_B528,
            "zstd frame must start with the ZSTD magic"
        );
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_empty_is_none() {
        assert!(zstd_compress(b"", ZSTD_DEFAULT_LEVEL).is_none());
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_rejects_corrupt_block() {
        let data = b"some compressible compressible data here";
        let good = zstd_compress(data, ZSTD_DEFAULT_LEVEL).expect("compressible");
        // A truncated frame is not a valid ZSTD block.
        assert!(zstd_decompress(&good[..4], data.len()).is_err());
        // Garbage is not a valid ZSTD block.
        assert!(zstd_decompress(&[0u8; 16], data.len()).is_err());
        // A wrong expected (logical) length: the frame must expand to exactly
        // `out_len`.
        assert!(zstd_decompress(&good, data.len() + 1).is_err());
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_level_variants_roundtrip() {
        // Different levels produce different (valid) frames but identical
        // decompressed data — the level is a write-time tuning knob, not part
        // of the on-disk contract.
        let data: Vec<u8> = (0..8192u16).map(|i| (i % 31) as u8).collect();
        for level in [1, ZSTD_DEFAULT_LEVEL, 9, 19] {
            let block = zstd_compress(&data, level).expect("compressible at any level");
            let decoded = zstd_decompress(&block, data.len()).expect("decodes at any level");
            assert_eq!(decoded, data, "level {level} must round-trip exactly");
        }
    }
}
