//! # Compression: the option surface + lz4 + zle + lzjb + zstd + gzip
//!
//! This module ports the `zio_compress` option surface from
//! `include/sys/zio_compress.h`. Per the layer rules (rules #6, #8):
//!
//! - The **full option surface** is known and recognized (every enum value is
//!   representable and decodable from the raw C value).
//! - **lz4 is implemented** (rule #10, the OpenZFS pool default) behind the
//!   transform slot, via the `lz4_flex` `no_std` crate.
//! - **zle and lzjb are implemented** (rule #10) as self-contained pure-Rust
//!   ports of `module/zfs/zle.c` and `module/zfs/lzjb.c`. They have **no**
//!   `std` dependency, so they are implemented in every build, including
//!   `no_std` (like lz4).
//! - **zstd is implemented** (rule #10) behind the same transform slot, via
//!   the `oxidefs-zstd` crate — a pure-Rust, **`no_std` + `alloc`** port of
//!   the C libzstd compressor and decompressor — **unconditionally** (works
//!   in every build, including `no_std`; see below).
//! - **gzip is implemented** (rule #10) behind the same transform slot, as a
//!   self-contained pure-Rust port of `module/zfs/gzip.c`: an in-crate
//!   DEFLATE codec (lazy LZ77 + fixed Huffman blocks, with a stored-block
//!   fallback) wrapped in the zlib frame (2-byte header + adler-32). It has
//!   **no** `std` dependency, so it is implemented in every build, including
//!   `no_std` (like zle and lzjb).
//! - **`empty` (and the unrecognized values) stay rejected.** A block naming
//!   `empty` is **rejected** with OpenZFS-identical behaviour — never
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
//! `zfs_zstd_compress_impl` / `zfs_zstd_decompress_level_buf`
//! (`module/zstd/zfs_zstd.c`) store a compressed block as:
//!
//! ```text
//! [ c_len: u32 BE ][ raw_version_level: u32 BE ][ magicless ZSTD frame ]
//! ```
//!
//! - `c_len` is the frame length **excluding** the 8-byte header; the
//!   decompressor reads exactly `c_len` frame bytes (padding after the frame
//!   is tolerated, as in the C).
//! - `raw_version_level` packs the zstd level enum value (8 bits,
//!   `enum zio_zstd_levels`) and the 24-bit ZSTD library version. It was
//!   historically a C bitfield with no portable byte order, so the reader
//!   (`zfs_get_hdrmeta`) disambiguates the on-disk layout by the position
//!   of the first zero byte — all four positions are handled.
//! - The frame is a `ZSTD_f_zstd1_magicless` frame (no 4-byte magic) with
//!   the frame checksum and content-size fields disabled (both are ZFS's
//!   job, not the frame's).
//!
//! **Parity note (zstd):** the compressed *bytes* are **not** required to
//! be byte-for-byte identical to OpenZFS's C zstd — different zstd versions
//! (e.g. 1.5.7 vs 1.6.x) and different implementations (this pure-Rust port
//! vs C libzstd) legitimately produce different frames for the same input.
//! What is guaranteed — and what the tests pin (including a C-oracle
//! round-trip in **both** directions against system libzstd) — is the
//! **on-disk block format** (so OpenZFS can decompress our blocks and
//! vice-versa) and **byte-for-byte identity of the decompressed data**.
//!
//! ## The on-disk zle / lzjb / gzip formats
//!
//! - **zle** (`zfs_zle_compress_buf`, `module/zfs/zle.c`): a zero-run
//!   eliminator. Each chunk is a length byte `b` + payload — when `b < 64`,
//!   the next `b + 1` bytes are literals; when `b >= 64`, it encodes `b - 63`
//!   zero bytes with no payload. Fully deterministic, so the on-disk bytes
//!   match OpenZFS exactly (n = 64).
//! - **lzjb** (`zfs_lzjb_compress_buf`, `module/zfs/lzjb.c`): a back-reference
//!   codec. Groups of eight tokens, each group prefixed by a copy-map byte;
//!   a token is a literal byte or a two-byte copy (match length `3..=66`,
//!   offset `1..=1023`). Deterministic (the lempel table is seeded "unseen",
//!   as the C code zero-initializes it), so identical blocks deduplicate.
//!   Parity is the on-disk token format + decompressed-data identity — the
//!   compressed bytes need not match C lzjb byte-for-byte.
//! - **gzip** (`zfs_gzip_compress_buf`, `module/zfs/gzip.c`): a **zlib-format**
//!   stream (2-byte header + DEFLATE + adler-32) — the zlib `compress2` /
//!   `uncompress` output, *not* an RFC-1952 gzip member. The level is the
//!   `ci_level` column (`gzip-1..9` → levels `1..9`). This is a self-contained
//!   pure-Rust port of the C wrapper: an in-crate DEFLATE codec (lazy
//!   LZ77 + fixed Huffman blocks, with a stored-block fallback, plus a full
//!   RFC-1951 inflate) wrapped in the zlib frame (header + adler-32). The
//!   C QAT hardware-accelerator path is an optimization, not part of the
//!   format, and is out of scope — the software zlib fallback is what is
//!   ported. Parity is the standard zlib frame format + decompressed-data
//!   identity (the decode direction is pinned against C-zlib reference
//!   vectors).
//!
//! ## The `zstd` codec (`no_std`-safe, unconditional)
//!
//! The `zstd` codec lives in the in-tree `oxidefs-zstd` crate — a
//! pure-Rust port of the C libzstd compressor and decompressor built on
//! `core` + `alloc` only, with **no** `std` linkage (the §5 "does it use std
//! anyway?" guard passes). It is wired in **unconditionally** (the crate is
//! a mandatory dependency, like `sha2` / `lz4_flex`), so zstd is available
//! in **every** build, including the kernel (`no_std`) one. The historical
//! opt-in `zstd` Cargo feature was a leftover from when the codec was not
//! `no_std`-compliant; it is gone. (`gzip` is likewise unconditional: its
//! pure-Rust port links nothing beyond `core` + `alloc`.)

use core::fmt;

use alloc::vec::Vec;

use crate::io::error::ZioError;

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
    /// gzip level 1 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip1 = 5,
    /// gzip level 2 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip2 = 6,
    /// gzip level 3 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip3 = 7,
    /// gzip level 4 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip4 = 8,
    /// gzip level 5 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip5 = 9,
    /// gzip level 6 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip6 = 10,
    /// gzip level 7 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip8 = 11,
    /// gzip level 8 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip9 = 12,
    /// gzip level 9 (implemented — pure-Rust port of `module/zfs/gzip.c`).
    Gzip10 = 13,
    /// ZLE (known; not implemented — rejected).
    Zle = 14,
    /// **LZ4 (implemented — `lz4_flex` `no_std` crate, rule #10; the OpenZFS
    /// pool default).**
    Lz4 = 15,
    /// **Zstandard (implemented — `oxidefs-zstd` `no_std` crate, rule #10;
    /// unconditional, works in every build including `no_std`).**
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

    /// Construct from an OpenZFS compression **name** (the inverse of
    /// [`Self::name`]): the C `zfs_prop` `compress_table` string form
    /// (`off`, `lz4`, `zle`, `lzjb`, `gzip-1`…`gzip-9`, `zstd`, …).
    ///
    /// The plain names only — the level-suffixed rows (`gzip`, `zstd-N`,
    /// `zstd-fast…`) are the C table's extended spellings and are not
    /// accepted here (the gate's modeled set is the plain names plus
    /// `off`/`lz4`). Returns `None` for any unrecognized name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "inherit" => Some(ZioCompress::Inherit),
            "on" => Some(ZioCompress::On),
            "off" => Some(ZioCompress::Off),
            "lzjb" => Some(ZioCompress::Lzjb),
            "empty" => Some(ZioCompress::Empty),
            "gzip-1" => Some(ZioCompress::Gzip1),
            "gzip-2" => Some(ZioCompress::Gzip2),
            "gzip-3" => Some(ZioCompress::Gzip3),
            "gzip-4" => Some(ZioCompress::Gzip4),
            "gzip-5" => Some(ZioCompress::Gzip5),
            "gzip-6" => Some(ZioCompress::Gzip6),
            "gzip-7" => Some(ZioCompress::Gzip8),
            "gzip-8" => Some(ZioCompress::Gzip9),
            "gzip-9" => Some(ZioCompress::Gzip10),
            "zle" => Some(ZioCompress::Zle),
            "lz4" => Some(ZioCompress::Lz4),
            "zstd" => Some(ZioCompress::Zstd),
            _ => None,
        }
    }

    /// Returns `true` if this compression option requires a transform (i.e.
    /// it is not the no-op `Off`).
    #[must_use]
    pub const fn needs_transform(self) -> bool {
        !matches!(self, ZioCompress::Off)
    }

    /// Returns `true` if a transform for this compression option is
    /// **implemented** in this crate (rule #10): `Off` is a no-op; `Lz4` is
    /// backed by the `lz4_flex` `no_std` crate; `Zle`, `Lzjb`, and the nine
    /// `Gzip*` levels are self-contained pure-Rust ports (no `std` dependency,
    /// so they are implemented in every build, including `no_std`); `Zstd`
    /// is backed by the `oxidefs-zstd` `no_std` crate and is likewise
    /// unconditional. Every other value is recognized but rejected,
    /// never silently misread.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        match self {
            ZioCompress::Off
            | ZioCompress::Lz4
            | ZioCompress::Zle
            | ZioCompress::Lzjb
            | ZioCompress::Gzip1
            | ZioCompress::Gzip2
            | ZioCompress::Gzip3
            | ZioCompress::Gzip4
            | ZioCompress::Gzip5
            | ZioCompress::Gzip6
            | ZioCompress::Gzip8
            | ZioCompress::Gzip9
            | ZioCompress::Gzip10 => true,
            ZioCompress::Zstd => true,
            _ => false,
        }
    }

    /// The zlib compression level (`1..=9`) this option requests, for the
    /// `Gzip*` options (the `ci_level` column of the `zio_compress` table in
    /// `module/zfs/zio_compress.c`: `gzip-1`..`gzip-9` → levels `1`..`9`).
    ///
    /// Returns `None` for every non-gzip option.
    #[must_use]
    pub const fn gzip_level(self) -> Option<u8> {
        Some(match self {
            ZioCompress::Gzip1 => 1,
            ZioCompress::Gzip2 => 2,
            ZioCompress::Gzip3 => 3,
            ZioCompress::Gzip4 => 4,
            ZioCompress::Gzip5 => 5,
            ZioCompress::Gzip6 => 6,
            ZioCompress::Gzip8 => 7,
            ZioCompress::Gzip9 => 8,
            ZioCompress::Gzip10 => 9,
            _ => return None,
        })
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
// zio_decompress_data — the C-level decompression entry (zio_compress.c)
// ─────────────────────────────────────────────────────────────────────

/// `zio_decompress_data` — decompress the stored block under the algorithm
/// `compress`, returning the decompressed (logical) data.
///
/// `block` is the on-disk form of `lsize` bytes of logical data. This is the
/// Rust home of `module/zfs/zio_compress.c` `zio_decompress_data`, the C
/// stage function the ZIO read pipeline (`zio_decompress`, `zio.c` L555) and
/// the compress transform's `Revert` arm both dispatch through.
///
/// Error parity with the C table (`zio_compress_table`): the `inherit` /
/// `on` / `uncompressed` / `empty` rows carry a NULL decompressor (C returns
/// `EINVAL`) and a corrupt frame returns `EIO` — this port squashes both to
/// [`ZioError::Io`] (this layer's error class has no `EINVAL`; the C stage
/// records `SET_ERROR(EIO)` for both). `zstd` is decompressed
/// unconditionally (rule #10; the codec is `no_std` + `alloc`, so it is
/// present in every build).
#[must_use]
pub fn zio_decompress_data(
    compress: ZioCompress,
    block: &[u8],
    lsize: usize,
) -> Result<Vec<u8>, ZioError> {
    match compress {
        // C table rows with a NULL decompressor → `EINVAL` → `EIO`.
        ZioCompress::Inherit
        | ZioCompress::On
        | ZioCompress::Off
        | ZioCompress::Empty
        | ZioCompress::Functions => Err(ZioError::Io),
        ZioCompress::Lz4 => lz4_decompress(block, lsize).map_err(|_| ZioError::Io),
        ZioCompress::Zle => zle_decompress(block, lsize).map_err(|_| ZioError::Io),
        ZioCompress::Lzjb => lzjb_decompress(block, lsize).map_err(|_| ZioError::Io),
        ZioCompress::Gzip1
        | ZioCompress::Gzip2
        | ZioCompress::Gzip3
        | ZioCompress::Gzip4
        | ZioCompress::Gzip5
        | ZioCompress::Gzip6
        | ZioCompress::Gzip8
        | ZioCompress::Gzip9
        | ZioCompress::Gzip10 => gzip_decompress(block, lsize).map_err(|_| ZioError::Io),
        // `zstd`: unconditional (the codec lives in the `no_std` + `alloc`
        // `oxidefs-zstd` crate, so it is present in every build).
        ZioCompress::Zstd => zstd_decompress(block, lsize).map_err(|_| ZioError::Io),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Codec area modules (split out of this file; re-exported below so the public
// API keeps resolving at `crate::compress::*`)
// ─────────────────────────────────────────────────────────────────────────────

mod gzip;
mod lz4;
mod lzjb;
mod zle;
mod zstd;

pub use gzip::*;
pub use lz4::*;
pub use lzjb::*;
pub use zle::*;
pub use zstd::*;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests;

// ─────────────────────────────────────────────────────────────────────
// no_std zstd tests (43-plan T4c gate: the `no_std` + `zstd` build must
// round-trip encode → decode and decode the header). The `mod tests` above
// is `std`-only (proptest and friends), so these plain-`core` tests are the
// zstd coverage in the kernel-style build. Run with:
//   `cargo test -p oxidefs-zfs --features no_std,zstd`
// ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "no_std"))]
mod no_std_tests {
    use super::*;
    use alloc::vec;

    /// The T4c gate: in the `no_std` build the zstd encoder + decoder must
    /// round-trip (decompressed data byte-identical) and the on-disk header
    /// must decode to the intended (level, version).
    #[test]
    fn zstd_no_std_roundtrip_is_byte_identical() {
        use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;

        for len in [64usize, 4096, 65536] {
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i % 16) as u8;
            }
            let block = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
            // The 8-byte OpenZFS header decodes to the intended level and
            // the pinned ZSTD version.
            let (c_len, level, version) = zstd_header(&block).expect("header parses");
            assert_eq!(
                level, ZIO_ZSTD_LEVEL_DEFAULT,
                "header stores the enum level"
            );
            assert_eq!(version, ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
            assert_eq!(c_len as usize, block.len() - ZSTD_HDR_LEN);
            let decoded = zstd_decompress(&block, data.len()).expect("valid block decodes");
            assert_eq!(decoded, data, "decompressed data must be byte-identical");
        }
    }

    /// Levels (incl. a FAST level) round-trip in the `no_std` build and the
    /// header stores the **enum** level each time.
    #[test]
    fn zstd_no_std_level_variants_roundtrip() {
        let data: Vec<u8> = (0..8192u16).map(|i| (i % 31) as u8).collect();
        for level in [1u8, ZIO_ZSTD_LEVEL_DEFAULT, 19, 103] {
            let block = zstd_compress(&data, level).expect("compressible at any level");
            let (_, l, _) = zstd_header(&block).expect("header parses");
            assert_eq!(l, level, "header must store the enum level");
            let decoded = zstd_decompress(&block, data.len()).expect("decodes at any level");
            assert_eq!(decoded, data, "level {level} must round-trip exactly");
        }
    }

    /// The `no_std` build keeps the same corruption gates as the std build:
    /// invalid level, `c_len` overrun, truncated frame, wrong length.
    #[test]
    fn zstd_no_std_rejects_corrupt_blocks() {
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 7) as u8).collect();
        let block = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
        // Invalid level byte (C: fails — corruption indicator).
        let mut bad_level = block.clone();
        bad_level[4] = 200;
        assert!(zstd_decompress(&bad_level, data.len()).is_err());
        // `c_len` off by one past the actual frame (padding guard).
        let mut bad_clen = block.clone();
        let c_len = u32::from_be_bytes([bad_clen[0], bad_clen[1], bad_clen[2], bad_clen[3]]);
        bad_clen[3] = (bad_clen[3] + 1) & 0xFF; // least-significant byte
        let new_clen = u32::from_be_bytes([bad_clen[0], bad_clen[1], bad_clen[2], bad_clen[3]]);
        assert_eq!(new_clen, c_len.wrapping_add(1));
        assert!(zstd_decompress(&bad_clen, data.len()).is_err());
        // Truncated frame.
        assert!(zstd_decompress(&block[..block.len() - 4], data.len()).is_err());
        // Wrong expected (logical) length.
        assert!(zstd_decompress(&block, data.len() + 1).is_err());
        // A block shorter than the header.
        assert!(zstd_decompress(&block[..4], data.len()).is_err());
    }
}
