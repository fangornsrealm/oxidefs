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
//!   the C libzstd compressor and decompressor — behind the opt-in `zstd`
//!   feature (works in every build, including `no_std`; see below). When the
//!   feature is off, `zstd` stays recognized-and-rejected.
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
//! ## The `zstd` feature (`no_std`-safe backend)
//!
//! The `zstd` codec lives in the in-tree `oxidefs-zstd` crate — a
//! pure-Rust port of the C libzstd compressor and decompressor built on
//! `core` + `alloc` only, with **no** `std` linkage (the §5 "does it use std
//! anyway?" guard passes). It is wired behind the opt-in `zstd` feature as a
//! pure compile gate (the crate itself is a mandatory dependency, like
//! `sha2` / `lz4_flex`), so the feature can be enabled in **every** build,
//! including the kernel (`no_std`) one — zstd is no longer std-only. The
//! std build (unit tests) enables it with `cargo test --features zstd`; the
//! kernel build enables it together with `no_std`. (`gzip` needs no such
//! feature: its pure-Rust port links nothing beyond `core` + `alloc`.)

use core::fmt;

use alloc::vec;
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
    /// **Zstandard (implemented — `oxidefs-zstd` `no_std` crate behind the
    /// opt-in `zstd` feature, rule #10; works in every build including
    /// `no_std`; recognized-and-rejected when the feature is off).**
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
    /// **implemented** in this crate (rule #10): `Off` is a no-op; `Lz4` is
    /// backed by the `lz4_flex` `no_std` crate; `Zle`, `Lzjb`, and the nine
    /// `Gzip*` levels are self-contained pure-Rust ports (no `std` dependency,
    /// so they are implemented in every build, including `no_std`); `Zstd`
    /// is backed by the `oxidefs-zstd` `no_std` crate and is implemented
    /// whenever the opt-in `zstd` feature is enabled — in every build,
    /// including `no_std`. Every other value is recognized but rejected,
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
            #[cfg(feature = "zstd")]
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
/// records `SET_ERROR(EIO)` for both). `zstd` is decompressed only when the
/// opt-in `zstd` feature is enabled (rule #10: recognized-and-rejected
/// otherwise, never misread).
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
        // `zstd`: only with the feature on (the codec lives in the
        // `oxidefs-zstd` crate behind the `zstd` feature).
        #[cfg(feature = "zstd")]
        ZioCompress::Zstd => zstd_decompress(block, lsize).map_err(|_| ZioError::Io),
        #[cfg(not(feature = "zstd"))]
        ZioCompress::Zstd => Err(ZioError::Io),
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

/// `spa_min_alloc` / `spa_gcd_alloc` for a single file vdev with
/// `ashift == 9` (512-byte sector) — the allocation unit C rounds a stored
/// compressed block up to (`zio_roundup_alloc_size`, C
/// `module/zfs/zio.c:1784`). For a single file vdev the min and gcd alloc
/// units are both the vdev ashift size, so both are 512.
pub const LZ4_MIN_ALLOC: usize = 512;

/// Compute the on-disk stored size for an LZ4 block (and whether to compress
/// at all), exactly mirroring the C `zio_write_compress` decision
/// (`module/zfs/zio.c:1983-2039`) and `zio_get_compression_max_size`
/// (`zio.c:1792`):
///
/// 1. `d_len` = `s_len - (s_len >> 3)` (at least 12.5% saved), floored to a
///    multiple of the alloc unit, or [`BPE_PAYLOAD_SIZE`] when below the min
///    alloc (C `zio.c:1798-1807`).
/// 2. `c_len` = [`lz4_compress`]'s output length
///    (`[BE32 payload_len][payload]`, C `zfs_lz4_compress_buf`). If
///    `c_len > d_len`, C stores uncompressed (`zio_compress_data` → `s_len`
///    → `psize >= lsize` → `OFF`).
/// 3. Otherwise the stored size is `zio_roundup_alloc_size(c_len)`
///    (`zio.c:1784`): `roundup(c_len, alloc)` above the min alloc, else the
///    min alloc; its tail is zeroed (C `abd_zero_off`). If `rounded >= lsize`,
///    C stores uncompressed (`OFF`).
///
/// Returns `Some(stored_size)` when the block is stored LZ4 (the caller writes
/// the [`lz4_compress`] output padded with zeros to `stored_size`), or `None`
/// when it must be stored uncompressed (`ZIO_COMPRESS_OFF`).
#[must_use]
pub fn lz4_stored_size(data: &[u8]) -> Option<usize> {
    let lsize = data.len();
    if lsize == 0 {
        return None;
    }
    let min_alloc = LZ4_MIN_ALLOC;
    // zio_get_compression_max_size (zio.c:1792).
    let mut d_len = lsize - (lsize >> 3);
    d_len -= d_len % min_alloc;
    if d_len < min_alloc {
        d_len = crate::io::blkptr::BPE_PAYLOAD_SIZE;
    }
    // zio_compress_data (zio.c:1991): compressor refused → store uncompressed.
    let block = lz4_compress(data)?;
    if block.len() > d_len {
        // c_len > d_len → zio_compress_data returns s_len (>= lsize → OFF).
        return None;
    }
    // zio_roundup_alloc_size (zio.c:1784): round up to the alloc unit, or the
    // min alloc when below it; zero the tail (C `abd_zero_off`).
    let c_len = block.len();
    let rounded = if c_len > min_alloc {
        (c_len + min_alloc - 1) / min_alloc * min_alloc
    } else {
        min_alloc
    };
    if rounded >= lsize {
        return None;
    }
    Some(rounded)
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

/// `ZIO_ZSTD_LEVEL_DEFAULT` (`include/sys/zio_compress.h`) — `3`
/// (`ZIO_ZSTD_LEVEL_3`), the level `compression=zstd` selects when no
/// `zstd-N` level is specified. The level is a *write-time* property (it is
/// stored in the on-disk header for L2ARC compatibility, see
/// `zfs_zstd_compress_impl`); a real pool passes the dataset's `zstd-N`
/// level here.
#[cfg(feature = "zstd")]
pub const ZIO_ZSTD_LEVEL_DEFAULT: u8 = 3;

/// The length of the on-disk zstd header, in bytes
/// (`sizeof (zfs_zstdhdr_t)` in `zfs_zstd_compress_impl`).
#[cfg(feature = "zstd")]
pub const ZSTD_HDR_LEN: usize = 8;

/// Errors from [`zstd_decompress`] — a corrupt on-disk zstd block
/// (OpenZFS `zfs_zstd_decompress_buf` → `EIO`).
#[cfg(feature = "zstd")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZstdError {
    /// The block is not a valid OpenZFS zstd block (bad header, invalid
    /// level, oversize frame length) or it does not expand to exactly the
    /// expected logical size.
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

/// `zstd_enum_to_level` (`module/zstd/zfs_zstd.c`) — map the ZFS zstd level
/// enum (`enum zio_zstd_levels`) to the libzstd compression level (`int16_t`).
///
/// Only `1..=19` (identity) and `103..=123` (the `FAST_N` levels → negative
/// libzstd "fast" levels, in `zstd_levels[]` table order) are valid. Every
/// other value — `INHERIT` (0), `20..=100`, `RESERVE` (101), `FAST` (102),
/// `AUTO` (251), `124..=255` — is **invalid**: the C treats an invalid level
/// as "a strong indicator of data corruption" on the decompress path (fails
/// the block) and simply skips compression on the compress path (returns the
/// source length, i.e. "store uncompressed").
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_enum_to_level(level: u8) -> Option<i16> {
    match level {
        1..=19 => Some(level as i16),
        // `ZIO_ZSTD_LEVEL_FAST_1..=ZIO_ZSTD_LEVEL_FAST_1000` (103..=123):
        // negative libzstd levels, in the `zstd_levels[]` table order.
        103 => Some(-1),
        104 => Some(-2),
        105 => Some(-3),
        106 => Some(-4),
        107 => Some(-5),
        108 => Some(-6),
        109 => Some(-7),
        110 => Some(-8),
        111 => Some(-9),
        112 => Some(-10),
        113 => Some(-20),
        114 => Some(-30),
        115 => Some(-40),
        116 => Some(-50),
        117 => Some(-60),
        118 => Some(-70),
        119 => Some(-80),
        120 => Some(-90),
        121 => Some(-100),
        122 => Some(-500),
        123 => Some(-1000),
        _ => None,
    }
}

/// `zfs_get_hdrmeta` (`include/sys/zstd/zstd.h`) — decode the
/// `raw_version_level` header word (BE-decoded, as it sits on disk) into the
/// zstd level enum value (8 bits) and the 24-bit ZSTD library version.
///
/// Historically this field was a C bitfield (`uint32_t version: 24;
/// uint8_t level`), whose in-memory byte order is **not** portable; the
/// layout that ends up on disk depends on the endianness and the compiler's
/// bitfield packing of the writing kernel. The version's high byte
/// (`Vhigh`) is always 0 for real versions, so the position of the first
/// zero byte disambiguates the layout: `shift` is the bit-offset (0, 8, 16,
/// or 24) of that byte, and each of the four cases below is the exact C
/// handler. (A word with **no** zero byte decodes to `(0, 0)`, as in the C
/// `default` arm.)
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_get_hdrmeta(raw: u32) -> (u8, u32) {
    let mut shift = 4;
    for s in 0..4 {
        if (raw >> (8 * s)) & 0xFF == 0 {
            shift = s;
            break;
        }
    }
    match shift {
        0 => {
            let level = (raw >> 24) as u8;
            let version = (raw.swap_bytes() >> 8) & 0x00FF_FFFF;
            (level, version)
        }
        1 => {
            let level = raw as u8;
            let version = raw.swap_bytes() & 0x00FF_FFFF;
            (level, version)
        }
        2 => {
            // The current writer layout: `raw = level << 24 | version`.
            let level = (raw >> 24) as u8;
            let version = raw & 0x00FF_FFFF;
            (level, version)
        }
        3 => {
            // The big-endian legacy layout: on-disk
            // `[Vhigh, Vmid, Vlow, level]`.
            let level = raw as u8;
            let version = (raw >> 8) & 0x00FF_FFFF;
            (level, version)
        }
        // No zero byte found: the C falls through to (0, 0).
        _ => (0, 0),
    }
}

/// Parse the 8-byte on-disk zstd header into
/// `(compressed-frame length, level, version)`.
///
/// `None` if `block` is shorter than the header. The `level` is the
/// `enum zio_zstd_levels` value (validate it with [`zstd_enum_to_level`]);
/// the `version` is the 24-bit ZSTD library version (ignored by the C
/// reader — "as soon as any incompatibility occurs, it has to be handled
/// accordingly").
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_header(block: &[u8]) -> Option<(u32, u8, u32)> {
    if block.len() < ZSTD_HDR_LEN {
        return None;
    }
    let c_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
    let raw = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
    let (level, version) = zstd_get_hdrmeta(raw);
    Some((c_len, level, version))
}

/// Compress `data` with zstd into OpenZFS's on-disk zstd block form
/// (`zfs_zstd_compress_impl`, `module/zstd/zfs_zstd.c`), using the zstd
/// level enum value `level` (`enum zio_zstd_levels`, e.g.
/// [`ZIO_ZSTD_LEVEL_DEFAULT`]).
///
/// The result is exactly:
///
/// ```text
/// [ c_len: u32 BE ][ raw_version_level: u32 BE ][ magicless ZSTD frame ]
/// ```
///
/// - `c_len` is the frame length **excluding** the 8-byte header.
/// - `raw_version_level = (level << 24) | (ZSTD_VERSION_NUMBER & 0xFFFFFF)`
///   (so on disk the bytes are `[level, Vhigh, Vmid, Vlow]`) — the *enum*
///   level is stored, not the libzstd level, so future enum changes stay
///   compatible (per the C comment).
/// - The frame is a `ZSTD_f_zstd1_magicless` frame (no 4-byte magic) with
///   the frame checksum and content-size fields disabled (both are ZFS's
///   job, not the frame's) — the `ZSTD_CCtx` is configured exactly as the C
///   writer configures it.
///
/// The *compressed bytes* are not guaranteed to match OpenZFS's C zstd
/// byte-for-byte (different zstd implementation / version); see the
/// module-level parity note. Returns `None` if `level` is not a valid
/// `enum zio_zstd_levels` value ([`zstd_enum_to_level`] fails — `INHERIT` /
/// `RESERVE` / `FAST` / `AUTO` etc. are invalid), if `data` is empty or too
/// small, if the frame does not fit in `data.len() - 8` bytes (no savings —
/// the C writer then bails with `ZSTD_error_dstSize_tooSmall` and the block
/// is stored **uncompressed**), or if the compressor refuses; in every case
/// the caller stores the data uncompressed (mirroring the C `return s_len`
/// path).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_compress(data: &[u8], level: u8) -> Option<Vec<u8>> {
    use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;
    use oxidefs_zstd::{
        ZSTD_CCtx_setFormat, ZSTD_CCtx_setParameter, ZSTD_cParameter, ZSTD_compress2,
        ZSTD_createCCtx, ZSTD_format_e, ZSTD_isError,
    };

    // Skip compression if the level is invalid (C: `zstd_enum_to_level`
    // fails → `return s_len`, i.e. "store uncompressed").
    let zstd_level = zstd_enum_to_level(level)?;
    if data.is_empty() {
        return None;
    }

    let mut cctx = ZSTD_createCCtx()?;
    ZSTD_CCtx_setParameter(
        &mut cctx,
        ZSTD_cParameter::ZSTD_c_compressionLevel,
        zstd_level as i32,
    );
    // "Magicless" frame — the 4 magic bytes are replaced by the ZFS header.
    ZSTD_CCtx_setFormat(&mut cctx, ZSTD_format_e::ZSTD_f_zstd1_magicless);
    // Checksum + content size are ZFS's job, not the frame's.
    ZSTD_CCtx_setParameter(&mut cctx, ZSTD_cParameter::ZSTD_c_checksumFlag, 0);
    ZSTD_CCtx_setParameter(&mut cctx, ZSTD_cParameter::ZSTD_c_contentSizeFlag, 0);

    // C contract: `d_len >= sizeof(hdr)` and `d_len <= s_len`, with the frame
    // written into `d_len - 8` bytes — so the frame space is at most
    // `s_len - 8`. A frame that does not fit makes the C writer bail out
    // (`ZSTD_error_dstSize_tooSmall` → `return s_len`): the block is stored
    // **uncompressed**. Mirror that bound exactly (parity), and return
    // `None` on the same inputs (empty data / too small / no savings).
    if data.len() <= ZSTD_HDR_LEN {
        return None;
    }
    let mut frame = vec![0u8; data.len() - ZSTD_HDR_LEN];
    let written = ZSTD_compress2(&mut cctx, &mut frame, data);
    if ZSTD_isError(written) {
        return None;
    }
    frame.truncate(written);

    let raw_version_level = ((level as u32) << 24) | (ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
    let mut block = Vec::with_capacity(ZSTD_HDR_LEN + frame.len());
    block.extend_from_slice(&(written as u32).to_be_bytes());
    block.extend_from_slice(&raw_version_level.to_be_bytes());
    block.extend_from_slice(&frame);
    Some(block)
}

/// Decompress an OpenZFS on-disk zstd block into exactly `out_len` bytes
/// (the logical block size), mirroring `zfs_zstd_decompress_level_buf`
/// (`module/zstd/zfs_zstd.c`) via the `oxidefs-zstd` crate (rule #10):
///
/// 1. the block must hold the 8-byte header;
/// 2. the header's level must be a valid `enum zio_zstd_levels` value — an
///    invalid one is "a strong indicator of data corruption" in the C;
/// 3. the encoded frame length must not run past the block end (`c_len + 8
///    > s_len` is a corrupt header in the C; a block *longer* than header +
///    frame — padding — is tolerated, as in the C);
/// 4. the magicless frame (bytes `8..8+c_len`) must expand to **exactly**
///    `out_len` bytes.
///
/// The decompressed output is byte-for-byte identical to the original data
/// (guaranteed by the ZSTD spec and pinned by the tests). Any violation is
/// a corrupt block ([`ZstdError::Corrupt`] → `EIO` on the I/O path).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, ZstdError> {
    use oxidefs_zstd::ZSTD_MAGICNUMBER;
    use oxidefs_zstd::{ZSTD_decompress, ZSTD_isError};

    let (c_len, level, _version) = zstd_header(block).ok_or(ZstdError::Corrupt)?;
    // An invalid level is a strong indicator of corruption (C: the
    // `zstd_enum_to_level` gate in `zfs_zstd_decompress_level_buf`).
    zstd_enum_to_level(level).ok_or(ZstdError::Corrupt)?;
    if (c_len as usize).saturating_add(ZSTD_HDR_LEN) > block.len() {
        return Err(ZstdError::Corrupt);
    }

    // The frame is `ZSTD_f_zstd1_magicless`: prepending the ZSTD magic
    // number yields the same frame as a standard zstd1 stream, which the
    // one-shot decoder consumes (the C equivalent is
    // `ZSTD_d_format = ZSTD_f_zstd1_magicless`).
    let mut src = Vec::with_capacity(4 + c_len as usize);
    src.extend_from_slice(&ZSTD_MAGICNUMBER.to_le_bytes());
    src.extend_from_slice(&block[ZSTD_HDR_LEN..ZSTD_HDR_LEN + c_len as usize]);

    let mut out = vec![0u8; out_len];
    let decoded = unsafe { ZSTD_decompress(&mut out, &src) };
    if ZSTD_isError(decoded) || decoded != out_len {
        return Err(ZstdError::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// zle (implemented, rule #10 — pure-Rust port of `module/zfs/zle.c`)
// ─────────────────────────────────────────────────────────────────────────────

/// The ZLE threshold `n` (`ci_level` = 64 in the `zio_compress` table,
/// `module/zfs/zio_compress.c`): a length byte `b` selects a literal run when
/// `b < n` and a zero run when `b >= n`.
pub const ZLE_LEVEL: u32 = 64;

/// Errors from [`zle_decompress`] — a corrupt on-disk zle block
/// (OpenZFS `zfs_zle_decompress_buf` → `EIO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZleError {
    /// A literal run runs past the block, a zero run overflows the logical
    /// size, or the stream does not expand to exactly the expected size.
    Corrupt,
}

impl fmt::Display for ZleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZleError::Corrupt => f.write_str("corrupt zle block"),
        }
    }
}

/// Compress `data` with ZLE into the on-disk zle block form (OpenZFS
/// `ZIO_COMPRESS_ZLE`), mirroring `zfs_zle_compress_buf` (`module/zfs/zle.c`).
///
/// ZLE eliminates runs of zeroes: each chunk is a length byte `b` followed by
/// the payload — when `b < [`ZLE_LEVEL`]`, the next `b + 1` bytes are literal
/// values; when `b >= [`ZLE_LEVEL`]`, it represents `b - n + 1` zero bytes with
/// no payload. The port is byte-for-byte deterministic, so identical blocks
/// always compress to the identical on-disk form (and deduplicate), matching
/// the C implementation for the same `n`.
///
/// As in the C code, the compressor is given a bounded destination of
/// `s_len - (s_len >> 3)` bytes (`zio_get_compression_max_size`, the 12.5%
/// rule); if the compressed data would not fit it gives up and the caller is
/// signalled to store the block uncompressed. Returns `None` when `data` is
/// empty or when it cannot be compressed within that bound.
#[must_use]
pub fn zle_compress(data: &[u8]) -> Option<Vec<u8>> {
    let s_len = data.len();
    if s_len == 0 {
        return None;
    }
    // `zio_get_compression_max_size`: minimum 12.5% must be saved. ZLE uses this
    // bound directly as its output capacity (`d_len`) and returns the source
    // length if the compressed form would not fit.
    let d_len = s_len - (s_len >> 3);
    let n = ZLE_LEVEL as usize;
    let mut out = vec![0u8; d_len.max(1)];
    let mut dst = 0;
    let mut src = 0usize;

    // The C loop runs while `src < s_end && dst < d_end - 1`. We replicate the
    // `dst < d_len - 1` guard as a bound so we never index `out` out of range.
    while src < s_len {
        // `dst < d_end - 1`: leave room for the length byte.
        if dst >= d_len.saturating_sub(1) {
            return None;
        }
        let first = src;
        out[dst] = 0;
        dst += 1;
        if data[src] == 0 {
            // Zero run: up to `256 - n` zeros per chunk.
            let last = (src + (256 - n)).min(s_len);
            while src < last && data[src] == 0 {
                src += 1;
            }
            // `*len = (src - first) - 1 + n`
            let len = (src - first) - 1 + n;
            out[dst - 1] = len as u8;
        } else {
            // Literal run: up to `n` bytes, stopping before a zero pair.
            let last = (src + n).min(s_len);
            // `if (d_end - dst < n) break;`
            if d_len - dst < n {
                return None;
            }
            let mut copied = 0usize;
            while src < last - 1 && (data[src] | data[src + 1]) != 0 {
                out[dst + copied] = data[src];
                src += 1;
                copied += 1;
            }
            if src < s_len && data[src] != 0 {
                out[dst + copied] = data[src];
                src += 1;
                copied += 1;
            }
            // `*len = (src - first) - 1`
            let len = (src - first) - 1;
            out[dst - 1] = len as u8;
            dst += copied;
        }
    }
    let len = dst;
    if len > d_len {
        return None;
    }
    out.truncate(len);
    Some(out)
}

/// Decompress an on-disk zle block into exactly `out_len` bytes (the logical
/// block size), mirroring `zfs_zle_decompress_buf` (`module/zfs/zle.c`).
///
/// Each chunk begins with a length byte `b`: when `b < [`ZLE_LEVEL`]`, the
/// next `b + 1` bytes are copied literally; when `b >= [`ZLE_LEVEL`]`, it
/// contributes `b - n + 1` zero bytes. The stream must expand to **exactly**
/// `out_len` bytes; anything else (a run that overflows, or a size mismatch)
/// is a corrupt block ([`ZleError::Corrupt`] → `EIO` on the I/O path).
#[must_use]
pub fn zle_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, ZleError> {
    let n = ZLE_LEVEL as usize;
    let mut out = vec![0u8; out_len];
    let mut src = 0usize;
    let mut dst = 0usize;
    while src < block.len() && dst < out_len {
        let b = block[src] as usize;
        src += 1;
        let len = 1 + b;
        if len <= n {
            // `len` literal bytes follow.
            if src + len > block.len() || dst + len > out_len {
                return Err(ZleError::Corrupt);
            }
            for k in 0..len {
                out[dst + k] = block[src + k];
            }
            dst += len;
            src += len;
        } else {
            // `len - n` zero bytes.
            let z = len - n;
            if dst + z > out_len {
                return Err(ZleError::Corrupt);
            }
            dst += z;
        }
    }
    if dst != out_len {
        return Err(ZleError::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// lzjb (implemented, rule #10 — pure-Rust port of `module/zfs/lzjb.c`)
// ─────────────────────────────────────────────────────────────────────────────

/// `MATCH_BITS` (`module/zfs/lzjb.c`): bits of the offset held in the match
/// token.
const LZJB_MATCH_BITS: u32 = 6;
/// `MATCH_MIN`: minimum match length (bytes).
const LZJB_MATCH_MIN: usize = 3;
/// `MATCH_MAX`: `(1 << MATCH_BITS) + (MATCH_MIN - 1)` = 66 (max match length).
const LZJB_MATCH_MAX: usize = (1 << LZJB_MATCH_BITS) + (LZJB_MATCH_MIN - 1);
/// `OFFSET_MASK`: `(1 << (16 - MATCH_BITS)) - 1` = 1023 (back-reference window).
const LZJB_OFFSET_MASK: usize = (1 << (16 - LZJB_MATCH_BITS)) - 1;
/// `LEMPEL_SIZE`: 1024-entry hash table of last-seen positions.
const LZJB_LEMPEL_SIZE: usize = 1024;

/// Errors from [`lzjb_decompress`] — a corrupt on-disk lzjb block
/// (OpenZFS `zfs_lzjb_decompress_buf` → `EIO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzjbError {
    /// The stream is malformed: an invalid back-reference offset, a read past
    /// the block, or it does not expand to exactly the expected logical size.
    Corrupt,
}

impl fmt::Display for LzjbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LzjbError::Corrupt => f.write_str("corrupt lzjb block"),
        }
    }
}

/// Compress `data` with LZJB ("Jabberback") into the on-disk lzjb block form
/// (OpenZFS `ZIO_COMPRESS_LZJB`), mirroring `zfs_lzjb_compress_buf`
/// (`module/zfs/lzjb.c`).
///
/// The stream is a sequence of **groups of eight tokens**; each group begins
/// with a one-byte copy map (bit `i`, LSB first, set ⟺ token `i` is a copy).
/// A literal token is its single byte; a copy token is two bytes encoding a
/// back-reference: match length `3..=66` and offset `1..=1023`. The port uses
/// the same deterministic 1024-entry last-seen hash table (seeded to
/// "unseen", as the C code zero-initializes the lempel), so identical blocks
/// always compress to the identical on-disk form (dedupable).
///
/// As in the C code, the compressor is bounded to a destination of
/// `s_len - (s_len >> 3)` bytes and gives up (store-uncompressed signal) if a
/// full group would not fit. Returns `None` when `data` is empty or the
/// result does not fit the bound.
#[must_use]
pub fn lzjb_compress(data: &[u8]) -> Option<Vec<u8>> {
    let s_len = data.len();
    if s_len == 0 {
        return None;
    }
    // `zio_get_compression_max_size`: 12.5% bound, used as the output capacity.
    let d_len = s_len - (s_len >> 3);
    if d_len < 17 {
        // Even the first group (copy map + 8 copy tokens) would not fit; the C
        // code would immediately bail with `s_len` (store uncompressed).
        return None;
    }
    let mut out = vec![0u8; d_len];
    let mut dst = 0usize;
    let mut src = 0usize;
    // 1024-entry last-seen index table; `usize::MAX` = "unseen" (the C code
    // seeds it with `kmem_zalloc`, i.e. all-zero pointers).
    let mut lempel: [usize; LZJB_LEMPEL_SIZE] = [usize::MAX; LZJB_LEMPEL_SIZE];
    let mut copymask: usize = 1 << 7; // NBBY - 1 = 7 (the MSB)
    let mut copymap_idx: usize = 0;

    while src < s_len {
        // The C code advances the copy mask on *every* token, starting a new
        // copy-map byte when it overflows (`if ((copymask <<= 1) == (1 << NBBY))`).
        copymask <<= 1;
        if copymask == (1 << 8) {
            if dst >= d_len - 1 - 2 * 8 {
                // `if (dst >= d_start + d_len - 1 - 2 * NBBY) return s_len;`
                return None;
            }
            copymask = 1;
            copymap_idx = dst;
            out[dst] = 0;
            dst += 1;
        }
        // Near the end: not enough room for a full match → emit a literal.
        // (C's unsigned wraparound makes this condition never true when
        // `s_len < MATCH_MAX`; `saturating_sub` reproduces that.)
        if src > s_len.saturating_sub(LZJB_MATCH_MAX) {
            out[dst] = data[src];
            dst += 1;
            src += 1;
            continue;
        }
        // Deterministic 3-byte hash (identical to the C code).
        let hash = ((data[src] as usize) << 16)
            | ((data[src + 1] as usize) << 8)
            | (data[src + 2] as usize);
        let hash = hash + (hash >> 9) + (hash >> 5);
        let slot = hash & (LZJB_LEMPEL_SIZE - 1);
        let prev = lempel[slot];
        lempel[slot] = src;
        if prev != usize::MAX {
            // Back-reference offset: the C code uses the raw pointer, masked to
            // 10 bits; with an aligned block buffer this is exactly
            // `(src - prev) & OFFSET_MASK`. Only the low 10 bits matter.
            let offset = (src - prev) & LZJB_OFFSET_MASK;
            let cpy = src - offset;
            if offset != 0
                && cpy < src
                && cpy + 3 <= s_len
                && data[src] == data[cpy]
                && data[src + 1] == data[cpy + 1]
                && data[src + 2] == data[cpy + 2]
            {
                out[copymap_idx] |= copymask as u8;
                let mut mlen = LZJB_MATCH_MIN;
                // The C code happily reads up to `MATCH_MAX - 1` bytes past the
                // logical end of the block (the page is larger); cap the match
                // at the available bytes so the reads stay in range here.
                // (`cpy < src`, so `cpy + mlen < src + mlen <= s_len`.)
                let avail = s_len - src;
                while mlen < LZJB_MATCH_MAX && mlen < avail && data[src + mlen] == data[cpy + mlen]
                {
                    mlen += 1;
                }
                out[dst] =
                    (((mlen - LZJB_MATCH_MIN) << (8 - LZJB_MATCH_BITS)) | (offset >> 8)) as u8;
                out[dst + 1] = (offset & 0xFF) as u8;
                dst += 2;
                src += mlen;
            } else {
                out[dst] = data[src];
                dst += 1;
                src += 1;
            }
        } else {
            out[dst] = data[src];
            dst += 1;
            src += 1;
        }
    }
    let len = dst;
    if len > d_len {
        return None;
    }
    out.truncate(len);
    Some(out)
}

/// Decompress an on-disk lzjb block into exactly `out_len` bytes (the logical
/// block size), mirroring `zfs_lzjb_decompress_buf` (`module/zfs/lzjb.c`).
///
/// Groups of eight tokens are decoded from a copy-map byte; each token is a
/// literal byte or a two-byte copy (match length `3..=66`, back-reference
/// offset `1..=1023`, copied byte-for-byte so it may overlap itself). The
/// stream must fill **exactly** `out_len` bytes and never reference a position
/// before the output start or read past the block; anything else is a corrupt
/// block ([`LzjbError::Corrupt`] → `EIO` on the I/O path).
#[must_use]
pub fn lzjb_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, LzjbError> {
    let mut out = vec![0u8; out_len];
    let mut src = 0usize;
    let mut dst = 0usize;
    let mut copymask: usize = 1 << 7;
    let mut copymap: u8 = 0;

    while dst < out_len {
        // The C code advances the copy mask on *every* token, reading a new
        // copy-map byte when it overflows (`if ((copymask <<= 1) == (1 << NBBY))`).
        copymask <<= 1;
        if copymask == (1 << 8) {
            copymask = 1;
            if src >= block.len() {
                return Err(LzjbError::Corrupt);
            }
            copymap = block[src];
            src += 1;
        }
        if copymap & (copymask as u8) != 0 {
            // A copy token (two bytes).
            if src + 2 > block.len() {
                return Err(LzjbError::Corrupt);
            }
            let mlen = ((block[src] >> (8 - LZJB_MATCH_BITS)) as usize) + LZJB_MATCH_MIN;
            let offset =
                ((((block[src] as u16) << 8) | block[src + 1] as u16) as usize) & LZJB_OFFSET_MASK;
            src += 2;
            if offset > dst {
                // `if ((cpy = dst - offset) < d_start) return -1;`
                // (C accepts `offset == 0`: `cpy == dst` passes the check and
                // the copy is a self-copy.)
                return Err(LzjbError::Corrupt);
            }
            let cpy = dst - offset;
            let mut cpy = cpy;
            for _ in 0..mlen {
                if dst >= out_len {
                    break;
                }
                out[dst] = out[cpy];
                dst += 1;
                cpy += 1;
            }
        } else {
            // A literal token (one byte).
            if src >= block.len() {
                return Err(LzjbError::Corrupt);
            }
            if dst >= out_len {
                break;
            }
            out[dst] = block[src];
            dst += 1;
            src += 1;
        }
    }
    if dst != out_len {
        return Err(LzjbError::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// gzip (pure-Rust port of `module/zfs/gzip.c`, rule #10)
//
// A self-contained zlib (RFC-1950) wrapper over an in-crate DEFLATE
// (RFC-1951) codec: lazy LZ77 + fixed Huffman blocks (with a per-block
// stored fallback) on the encode path, and a full inflate (stored, fixed and
// dynamic Huffman) on the decode path. `core` + `alloc` only, so it is
// available in every build, including `no_std`.
// ─────────────────────────────────────────────────────────────────────────────

/// Errors from [`gzip_decompress`] — a corrupt on-disk gzip block
/// (OpenZFS `zfs_gzip_decompress_buf` → `EIO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GzipError {
    /// The block is not a valid zlib-format stream, or it does not expand to
    /// exactly the expected logical size.
    Corrupt,
}

impl fmt::Display for GzipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GzipError::Corrupt => f.write_str("corrupt gzip block"),
        }
    }
}

/// Compress `data` with gzip (zlib format) into the on-disk gzip block form
/// (OpenZFS `ZIO_COMPRESS_GZIP_*`), using compression `level` (`1..=9`).
///
/// The result is a **zlib-format** stream — the `zlib::compress2` output
/// (`zfs_gzip_compress_buf`, `module/zfs/gzip.c`; the kernel path is
/// `z_compress_level`, a copy of `compress2`): a 2-byte zlib header, the
/// DEFLATE data, and a 4-byte adler-32 trailer. This is the standard zlib
/// format, so it is OpenZFS-interoperable. The *compressed bytes* are not
/// guaranteed to match OpenZFS's C zlib byte-for-byte (different
/// implementation / level tuning); the parity gate is the standard zlib frame
/// format + decompressed-data identity.
///
/// Levels `1..=9` all use the same lazy-LZ77 + fixed-Huffman strategy (the
/// level is a write-time tuning knob, not part of the on-disk contract);
/// level `0` emits stored (uncompressed) blocks only.
///
/// Returns `None` if `data` is empty; the caller then stores the data
/// uncompressed (mirroring the C `bufsiz == 0` / error path).
#[must_use]
pub fn gzip_compress(data: &[u8], level: u8) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(data.len() + 8);
    out.push(0x78);
    out.push(0x01);
    if level == 0 {
        deflate_stored(data, &mut out);
    } else {
        deflate_lazy(data, &mut out);
    }
    let sum = adler32(data);
    out.extend_from_slice(&sum.to_be_bytes());
    Some(out)
}

/// Decompress an on-disk gzip block (a zlib-format stream) into exactly
/// `out_len` bytes (the logical block size).
///
/// Mirrors `zfs_gzip_decompress_buf` (`module/zfs/gzip.c`): the zlib stream
/// (2-byte header + DEFLATE + adler-32) must expand to **exactly** `out_len`
/// bytes and be a complete, checksum-valid stream; anything else is a corrupt
/// block ([`GzipError::Corrupt`] → `EIO` on the I/O path). The decompressed
/// output is byte-for-byte identical to the original data (guaranteed by the
/// adler-32 and the exact-size check, and pinned by the tests).
#[must_use]
pub fn gzip_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, GzipError> {
    if out_len == 0 || block.len() < 2 {
        return Err(GzipError::Corrupt);
    }
    let cmf = block[0] as u32;
    let flg = block[1] as u32;
    // RFC-1950: CM must be 8 (DEFLATE); window size ≤ 32 KiB; the 2-byte
    // header's checksum `(CMF * 256 + FLG) % 31` must be 0.
    if cmf & 0x0F != 8 || (cmf >> 4) > 8 || ((cmf << 8) + flg) % 31 != 0 {
        return Err(GzipError::Corrupt);
    }
    // Preset dictionaries (FDICT, bit 6) are not supported (zlib rejects
    // them too).
    if flg & 0x40 != 0 {
        return Err(GzipError::Corrupt);
    }
    // Skip the optional 2-byte header CRC (FHCRC, bit 5).
    let mut pos = 2usize;
    if flg & 0x20 != 0 {
        pos += 2;
    }

    // Expansion cap (allocation / DoS guard). A *valid* DEFLATE stream of P
    // bytes expands to at most 1032*P bytes: the worst case is a
    // dynamic-Huffman block of length-258 matches, each encoded in 2 bits
    // (a 1-bit length code + a 1-bit distance code, zero extra bits), i.e.
    // 258 bytes of output per 0.25 byte of input = 1032:1 — the bound the
    // zlib project states for DEFLATE. Stored bytes and literals expand
    // < 1:1, block headers and the 2-byte zlib header + 4-byte adler-32
    // expand not at all, so the whole stream expands to at most
    // 1032 * block.len(). A declared `out_len` beyond that cannot be the
    // result of decompressing `block`: it is corrupt input. Reject it
    // instead of allocating it (C would `zfs_alloc(packed_len)` and OOM on
    // the same input — here the contract is a clean `Corrupt`, never a
    // capacity-overflow panic). The `+ 64` slack covers the header/adler
    // slack in the 1032*P bound without ever accepting an invalid stream.
    if out_len as u128 > block.len() as u128 * 1032 + 64 {
        return Err(GzipError::Corrupt);
    }

    let mut out = vec![0u8; out_len];
    let mut written = 0usize;
    let mut bits = BitReader::new(&block[pos..]);

    // Fixed-Huffman code sizes (RFC-1951 §3.2.6), shared by the decode loop.
    // The fixed table has **288** entries: the phantom symbols 286/287 carry
    // length 8 and occupy code slots, which pushes the 9-bit literals (144..
    // 255) to the base-400 codes that C `zlib`/OpenZFS emit. (Omitting them
    // would shift those 112 codes to base 396 and misdecode every byte 144+.
    let mut lit_sizes = [0u8; 288];
    for i in 0..144 {
        lit_sizes[i] = 8;
    }
    for i in 144..256 {
        lit_sizes[i] = 9;
    }
    // Fixed length codes: 256..=279 (24 codes) are 7-bit and 280..=287 (8
    // codes) are 8-bit — the RFC-1951 §3.2.6 canonical fixed table (and what
    // C `zlib`/OpenZFS emit), which is why the literal/distance bases line up
    // with the encoder's `48+v` / `400+(v-144)` codes.
    for i in 256..280 {
        lit_sizes[i] = 7;
    }
    for i in 280..288 {
        lit_sizes[i] = 8;
    }
    let dist_sizes = [5u8; 30];
    let mut fixed_lit = HuffmanTable::new();
    fixed_lit.build(&lit_sizes[..], 288);
    let mut fixed_dist = HuffmanTable::new();
    fixed_dist.build(&dist_sizes[..], 30);

    loop {
        let bfinal = bits.next_bit().ok_or(GzipError::Corrupt)?;
        let btype = bits.bits(2).ok_or(GzipError::Corrupt)?;

        let (lit, dist) = match btype {
            0b00 => {
                // Stored block: byte-align, then LEN + NLEN (~LEN) + raw bytes.
                bits.align_to_byte();
                let len = u16::from_le_bytes([
                    bits.take_byte().ok_or(GzipError::Corrupt)?,
                    bits.take_byte().ok_or(GzipError::Corrupt)?,
                ]) as usize;
                let nlen = u16::from_le_bytes([
                    bits.take_byte().ok_or(GzipError::Corrupt)?,
                    bits.take_byte().ok_or(GzipError::Corrupt)?,
                ]) as usize;
                if len.wrapping_add(nlen) != 0xFFFF {
                    return Err(GzipError::Corrupt);
                }
                if len > out.len() - written {
                    return Err(GzipError::Corrupt);
                }
                let raw = bits
                    .data
                    .get(bits.byte_pos()..bits.byte_pos() + len)
                    .ok_or(GzipError::Corrupt)?;
                out[written..written + len].copy_from_slice(raw);
                written += len;
                bits.skip(len);
                if bfinal == 1 {
                    break;
                }
                continue;
            }
            0b01 => {
                // Fixed Huffman.
                (fixed_lit.clone(), fixed_dist.clone())
            }
            0b10 => {
                // Dynamic Huffman: read HLIT / HDIST / HCLEN, then the
                // code-length alphabet, then the code lengths (with the
                // 16/17/18 RLE codes).
                let n_lit = bits.bits(5).ok_or(GzipError::Corrupt)? as usize + 257;
                let n_dist = bits.bits(5).ok_or(GzipError::Corrupt)? as usize + 1;
                let n_cl = bits.bits(4).ok_or(GzipError::Corrupt)? as usize + 4;
                if n_lit > 286 || n_dist > 30 {
                    return Err(GzipError::Corrupt);
                }
                let mut cl_sizes = [0u8; 19];
                for i in 0..n_cl {
                    cl_sizes[CLCD_ORDER[i]] = bits.bits(3).ok_or(GzipError::Corrupt)? as u8;
                }
                let mut cl = HuffmanTable::new();
                cl.build(&cl_sizes[..], 19);
                if !cl.valid() {
                    return Err(GzipError::Corrupt);
                }
                let lens = read_code_lengths(&mut bits, &cl, n_lit, n_dist)?;
                let mut l = HuffmanTable::new();
                l.build(&lens[..n_lit], n_lit);
                if l.counts_total() == 0 || !l.valid() {
                    return Err(GzipError::Corrupt);
                }
                let mut d = HuffmanTable::new();
                d.build(&lens[n_lit..], n_dist);
                if !d.valid() {
                    return Err(GzipError::Corrupt);
                }
                (l, d)
            }
            _ => return Err(GzipError::Corrupt),
        };

        // Decode symbols until the end-of-block marker.
        loop {
            let sym = lit.decode(&mut bits).ok_or(GzipError::Corrupt)?;
            if sym < 256 {
                if written >= out.len() {
                    return Err(GzipError::Corrupt);
                }
                out[written] = sym as u8;
                written += 1;
            } else if sym == 256 {
                break;
            } else {
                let lcode = (sym - 257) as usize;
                if lcode >= 29 {
                    return Err(GzipError::Corrupt);
                }
                let mlen = LEN_BASE[lcode] as usize
                    + bits
                        .bits(LEN_EXTRA[lcode] as u32)
                        .ok_or(GzipError::Corrupt)? as usize;
                let dcode = dist.decode(&mut bits).ok_or(GzipError::Corrupt)? as usize;
                if dcode >= 30 {
                    return Err(GzipError::Corrupt);
                }
                let mdist = DIST_BASE[dcode] as usize
                    + bits
                        .bits(dist_extra(dcode) as u32)
                        .ok_or(GzipError::Corrupt)? as usize;
                if mdist > written || mlen > out.len() - written {
                    return Err(GzipError::Corrupt);
                }
                for i in 0..mlen {
                    out[written + i] = out[written + i - mdist];
                }
                written += mlen;
            }
        }

        if bfinal == 1 {
            break;
        }
    }

    if written != out_len {
        return Err(GzipError::Corrupt);
    }
    // The 4-byte adler-32 of the uncompressed data (zlib-compatible leniency:
    // any trailing bytes after it are tolerated).
    let tail = bits
        .data
        .get(bits.byte_pos()..bits.byte_pos() + 4)
        .ok_or(GzipError::Corrupt)?;
    let stored = u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]);
    if stored != adler32(&out) {
        return Err(GzipError::Corrupt);
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// zlib wrapper: adler-32
// ─────────────────────────────────────────────────────────────────────────────

/// Compute the adler-32 checksum (RFC-1950) over `data`.
///
/// Accumulated in 64-bit with the 5552-byte chunked `mod 65521` reduction so
/// the 16-bit lanes never overflow (the standard zlib bound).
#[must_use]
fn adler32(data: &[u8]) -> u32 {
    const MOD: u64 = 65521;
    const CHUNK: usize = 5552;
    let mut a: u64 = 1;
    let mut b: u64 = 0;
    let mut i = 0;
    while i < data.len() {
        let n = core::cmp::min(CHUNK, data.len() - i);
        for byte in &data[i..i + n] {
            a += *byte as u64;
            b += a;
        }
        a %= MOD;
        b %= MOD;
        i += n;
    }
    ((b << 16) | a) as u32
}

// ─────────────────────────────────────────────────────────────────────────────
// Bit readers / writers (LSB-first, RFC-1951 §3.1.1)
// ─────────────────────────────────────────────────────────────────────────────

/// An LSB-first bit reader over a slice (deflate stores bits in bytes
/// little-endian, i.e. the first bit of a block is the low bit of the next
/// byte).
struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    buf: u32,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            buf: 0,
            nbits: 0,
        }
    }

    #[must_use]
    fn next_bit(&mut self) -> Option<u32> {
        if self.nbits == 0 {
            let byte = *self.data.get(self.byte_pos)?;
            self.byte_pos += 1;
            self.buf = byte as u32;
            self.nbits = 8;
        }
        self.nbits -= 1;
        let bit = self.buf & 1;
        self.buf >>= 1;
        Some(bit)
    }

    /// Read `n` bits, LSB-first (bit 0 is the first bit read).
    #[must_use]
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            v |= self.next_bit()? << i;
        }
        Some(v)
    }

    /// Discard any remaining bits in the current byte (byte-align).
    fn align_to_byte(&mut self) {
        self.nbits = 0;
        self.buf = 0;
    }

    /// Read one whole byte (only valid after [`Self::align_to_byte`]).
    #[must_use]
    fn take_byte(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.byte_pos)?;
        self.byte_pos += 1;
        Some(byte)
    }

    /// Skip `n` whole bytes (only valid when byte-aligned).
    fn skip(&mut self, n: usize) {
        self.byte_pos = self.byte_pos.saturating_add(n);
    }

    #[must_use]
    fn byte_pos(&self) -> usize {
        self.byte_pos
    }
}

/// An LSB-first bit writer (for the deflate encoder).
struct BitWriter {
    out: Vec<u8>,
    buf: u32,
    nbits: u32,
}

impl BitWriter {
    const fn new() -> Self {
        Self {
            out: Vec::new(),
            buf: 0,
            nbits: 0,
        }
    }

    /// Append `n` low bits of `v`, LSB-first, flushing complete bytes.
    fn put(&mut self, v: u32, n: u32) {
        if n == 0 {
            return;
        }
        self.buf |= v << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.out.push((self.buf & 0xFF) as u8);
            self.buf >>= 8;
            self.nbits -= 8;
        }
    }

    /// Append a canonical Huffman code `code` of `len` bits. DEFLATE stores
    /// codes most-significant-bit first (RFC-1951 §3.1.1), but the bit writer
    /// emits low bits first, so the canonical code is bit-reversed before it is
    /// written. (The decoder's canonical decode reconstructs the same code from
    /// the same bit order.)
    fn put_code(&mut self, code: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.put(reverse_bits(code, len), len);
    }

    /// Byte-align: if bits are pending, flush them as a zero-padded byte
    /// (e.g. the 3-bit stored-block header + 5 pad bits = one full byte).
    fn align_to_byte(&mut self) {
        self.finish();
    }

    /// Finish: flush any pending bits as a final (zero-padded) byte.
    fn finish(&mut self) {
        if self.nbits > 0 {
            self.out.push((self.buf & 0xFF) as u8);
            self.nbits = 0;
            self.buf = 0;
        }
    }
}

/// Reverse the low `len` bits of `n` (bit 0 ↔ bit `len-1`, …).
///
/// DEFLATE transmits canonical codes most-significant-bit first, but
/// [`BitWriter::put`] emits low bits first, so an encoder reverses a code's
/// bits before writing it; a decoder reconstructs the code from the same order
/// (its canonical decode reads the first bit as the code's high bit).
fn reverse_bits(n: u32, len: u32) -> u32 {
    let mut r = 0u32;
    for i in 0..len {
        r = (r << 1) | (n >> i) & 1;
    }
    r
}

// ─────────────────────────────────────────────────────────────────────────────
// Encode: length/distance tables (RFC-1951 §3.2.5)
// ─────────────────────────────────────────────────────────────────────────────

/// Base match length for each of the 29 length codes (index 0 ↔ code 257).
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

/// Extra bits for each of the 29 length codes.
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Base match distance for each of the 30 distance codes.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

/// Extra bits for distance code `d` (0 for `d < 2`, else `d / 2 - 1`).
const fn dist_extra(d: usize) -> u8 {
    if d < 2 {
        0
    } else {
        (d / 2 - 1) as u8
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Encode: stored + fixed-Huffman block emission
// ─────────────────────────────────────────────────────────────────────────────

/// Emit a stored (uncompressed) block: BFINAL, BTYPE=00, 5 pad bits, LEN, NLEN
/// (~LEN), then the raw bytes (RFC-1951 §3.2.3). The decoder discards the
/// pad bits (it byte-aligns after reading the 3-bit header), so this is valid
/// mid-stream, with the raw data appending at a byte boundary.
fn emit_stored_block(w: &mut BitWriter, data: &[u8], bfinal: u32) {
    w.put(bfinal, 1);
    w.put(0b00, 2);
    w.align_to_byte();
    let len = data.len() as u32;
    debug_assert!(len <= 0xFFFF);
    w.put(len, 16);
    w.put(len ^ 0xFFFF, 16);
    // Byte-aligned now, so the raw bytes append directly to the stream.
    w.out.extend_from_slice(data);
}

/// Compress `data` entirely as stored blocks (zlib level 0): chunks of ≤ 65535
/// bytes (the stored-block length limit).
fn deflate_stored(data: &[u8], out: &mut Vec<u8>) {
    let chunk: usize = 0xFFFF;
    let mut offset = 0;
    // One bitstream across all chunks (each stored chunk ends on a byte
    // boundary, so the next chunk's 3-bit header starts a new byte).
    let mut w = BitWriter::new();
    while offset < data.len() {
        let end = core::cmp::min(offset + chunk, data.len());
        let slice = &data[offset..end];
        let is_last = end == data.len();
        emit_stored_block(&mut w, slice, if is_last { 1 } else { 0 });
        offset = end;
    }
    w.finish();
    out.extend_from_slice(&w.out);
}

/// A single DEFLATE token: either a literal byte or a (match, distance) pair.
#[derive(Clone, Copy)]
struct Token {
    kind: u8, // 0 = literal, 1 = match
    a: u16,   // literal byte, or match length (3..=258)
    b: u16,   // 0 for literals, or match distance (1..=32768)
}

/// Find the index `s` such that `LEN_BASE[s] <= len < LEN_BASE[s + 1]`.
fn len_symbol(len: usize) -> usize {
    let mut s = 0usize;
    while s + 1 < LEN_BASE.len() && len >= LEN_BASE[s + 1] as usize {
        s += 1;
    }
    s
}

/// Find the index `d` such that
/// `DIST_BASE[d] <= dist <= DIST_BASE[d] + (1 << dist_extra(d)) - 1`.
fn dist_symbol(dist: usize) -> usize {
    let mut d = 0usize;
    while d + 1 < DIST_BASE.len() && dist > DIST_BASE[d] as usize + (1usize << dist_extra(d)) - 1 {
        d += 1;
    }
    d
}

/// Estimate the fixed-Huffman bit cost of a token list (RFC-1951 §3.2.6 code
/// lengths: literals 8/9, length 7, distance 5, plus the per-code extras).
#[must_use]
fn fixed_bit_cost(tokens: &[Token]) -> u64 {
    let mut bits = 0u64;
    for t in tokens {
        if t.kind == 0 {
            bits += if t.a < 144 { 8 } else { 9 };
        } else {
            // Length code: 7 bits for symbols 257..=279 (ls < 23), 8 bits for
            // 280..=285 (ls >= 23), per the fixed-Huffman code table.
            let ls = len_symbol(t.a as usize);
            bits += if ls < 23 { 7 } else { 8 }
                + LEN_EXTRA[ls] as u64
                + 5
                + dist_extra(dist_symbol(t.b as usize)) as u64;
        }
    }
    bits
}

/// Emit a fixed-Huffman block for `tokens` (or fall back to a stored block for
/// the same raw `chunk` when the fixed encoding is not smaller) into the
/// shared stream `w` (no end-of-stream padding; the caller finishes it).
fn emit_fixed_or_stored(w: &mut BitWriter, chunk: &[u8], tokens: &[Token], bfinal: u32) {
    // Stored-block cost: 5 header bytes + the raw bytes. Fixed cost: the
    // 3-bit header + the token bits. Prefer fixed when it is strictly better.
    let fixed_bits = 3 + fixed_bit_cost(tokens);
    let stored_bits = 5 * 8 + (chunk.len() as u64) * 8;
    if fixed_bits > stored_bits {
        emit_stored_block(w, chunk, bfinal);
        return;
    }
    w.put(bfinal, 1);
    w.put(0b01, 2);
    for t in tokens {
        if t.kind == 0 {
            // Literal: 0..143 → 8-bit code 0x30+v; 144..255 → 9-bit 0x190+(v-144).
            if t.a < 144 {
                w.put_code(0x30 + t.a as u32, 8);
            } else {
                w.put_code(0x190 + (t.a - 144) as u32, 9);
            }
        } else {
            // Match: the length code (canonical code + length) + length
            // extras; then the distance code (5 bits) + distance extras.
            let ls = len_symbol(t.a as usize);
            // Fixed length codes: 257..=279 → 7-bit codes 1..=23 (ls < 23);
            // 280..=285 → 8-bit codes 192..=197 (ls >= 23).
            let (lcode, llen): (u32, u32) = if ls < 23 {
                (1 + ls as u32, 7)
            } else {
                (192 + (ls - 23) as u32, 8)
            };
            w.put_code(lcode, llen);
            w.put(t.a as u32 - LEN_BASE[ls] as u32, LEN_EXTRA[ls] as u32);
            let ds = dist_symbol(t.b as usize);
            w.put_code(ds as u32, 5);
            w.put(t.b as u32 - DIST_BASE[ds] as u32, dist_extra(ds) as u32);
        }
    }
    // End-of-block (code 256): 7 zero bits.
    w.put_code(0, 7);
}

// ─────────────────────────────────────────────────────────────────────────────
// Encode: lazy LZ77 match finder
// ─────────────────────────────────────────────────────────────────────────────

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MAX_DIST: u32 = 32768;
const HASH_BITS: usize = 15;
const HASH_BUCKETS: usize = 1 << HASH_BITS;
const HASH_SLOTS: usize = 8;

/// The match-finder state for a single ≤ 65535-byte chunk: `HASH_BUCKETS`
/// buckets of `HASH_SLOTS` most-recent-first positions (u16, chunk-relative;
/// `0xFFFF` = empty).
struct HashTable {
    buckets: Vec<[u16; HASH_SLOTS]>,
    fill: Vec<u8>,
}

impl HashTable {
    fn new() -> Self {
        Self {
            buckets: vec![[0xFFFFu16; HASH_SLOTS]; HASH_BUCKETS],
            fill: vec![0u8; HASH_BUCKETS],
        }
    }

    fn hash3(data: &[u8], p: usize) -> usize {
        // A 3-byte key folded into `HASH_BITS` bits.
        let k0 = data[p] as u32;
        let k1 = data[p + 1] as u32;
        let k2 = data[p + 2] as u32;
        let h = (k0 << 10) ^ (k1 << 5) ^ k2 ^ (k0 << 1) ^ k1;
        (h & ((1 << HASH_BITS) - 1)) as usize
    }

    fn insert(&mut self, data: &[u8], p: usize) {
        if p + MIN_MATCH > data.len() {
            return;
        }
        let b = Self::hash3(data, p);
        let f = self.fill[b] as usize;
        self.buckets[b][f] = p as u16;
        self.fill[b] = ((f + 1) & (HASH_SLOTS - 1)) as u8;
    }

    /// Find the longest match at `start` (≤ `MAX_MATCH`, bounded by the chunk
    /// end), with distance in `1..=MAX_DIST`. Returns `(length, candidate
    /// position)` for the best match (ties: the most recent candidate), or
    /// `None` if there is no match of at least `MIN_MATCH`.
    fn find(&self, data: &[u8], start: usize) -> Option<(usize, usize)> {
        if start + MIN_MATCH > data.len() {
            return None;
        }
        let b = Self::hash3(data, start);
        let mut best = 0usize;
        let mut best_cand = 0usize;
        for &slot in self.buckets[b].iter() {
            if slot == 0xFFFF {
                continue;
            }
            let cand = slot as usize;
            if cand >= start {
                continue;
            }
            let dist = start - cand;
            if dist > MAX_DIST as usize {
                continue;
            }
            let mut len = 0usize;
            let max = core::cmp::min(MAX_MATCH, data.len() - start);
            while len < max && data[cand + len] == data[start + len] {
                len += 1;
            }
            if len > best || (len == best && cand > best_cand) {
                best = len;
                best_cand = cand;
            }
        }
        if best >= MIN_MATCH {
            Some((best, best_cand))
        } else {
            None
        }
    }
}

/// Compress `data` with lazy LZ77 (1-step lookahead, "longer wins") into
/// fixed-Huffman blocks (≤ 65535-byte chunks, with a per-block stored
/// fallback). The level is accepted but the strategy is identical for
/// `1..=9` (the level is a write-time tuning knob, not part of the format).
fn deflate_lazy(data: &[u8], out: &mut Vec<u8>) {
    let chunk: usize = 0xFFFF;
    let mut offset = 0usize;
    // One bitstream across all chunks: blocks are bit-continuous (zero
    // padding is only valid at the end of the stream), so the last code of
    // one chunk is immediately followed by the next chunk's 3-bit header.
    let mut w = BitWriter::new();
    while offset < data.len() {
        let end = core::cmp::min(offset + chunk, data.len());
        let slice = &data[offset..end];
        let n = slice.len();
        let is_last = end == data.len();
        let bfinal = if is_last { 1 } else { 0 };

        let mut table = HashTable::new();
        let mut tokens: Vec<Token> = Vec::with_capacity(core::cmp::min(n, 8192));
        let mut next = 0usize;
        // A deferred (pending) match: (position, length, candidate). At most
        // one, always at `next - 1`.
        let mut pending: Option<(usize, usize, usize)> = None;

        while next < n {
            // Find a match at `next` before inserting `next` (so we never
            // match against ourselves).
            let cur = table.find(slice, next);
            table.insert(slice, next);

            match pending {
                None => match cur {
                    None => {
                        tokens.push(Token {
                            kind: 0,
                            a: slice[next] as u16,
                            b: 0,
                        });
                        next += 1;
                    }
                    Some((clen, ccand)) => {
                        pending = Some((next, clen, ccand));
                        next += 1;
                    }
                },
                Some((ppos, plen, pcand)) => match cur {
                    Some((clen, ccand)) if clen > plen => {
                        // A strictly longer match starts at `next`: emit the
                        // deferred position as a literal and defer the longer
                        // match instead.
                        tokens.push(Token {
                            kind: 0,
                            a: slice[ppos] as u16,
                            b: 0,
                        });
                        pending = Some((next, clen, ccand));
                        next += 1;
                    }
                    _ => {
                        // Emit the deferred match; it covers
                        // `ppos..ppos + plen` (always including `next == ppos
                        // + 1`).
                        tokens.push(Token {
                            kind: 1,
                            a: plen as u16,
                            b: (ppos - pcand) as u16,
                        });
                        let target = core::cmp::min(ppos + plen, n);
                        // Insert the skipped-over positions so later matches
                        // can reference them (no-op when the match ended at
                        // `next`).
                        for pos in (next + 1)..target {
                            table.insert(slice, pos);
                        }
                        next = target;
                        pending = None;
                    }
                },
            }
        }

        emit_fixed_or_stored(&mut w, slice, &tokens, bfinal);
        offset = end;
    }
    w.finish();
    out.extend_from_slice(&w.out);
}

// ─────────────────────────────────────────────────────────────────────────────
// Decode: canonical Huffman tables (RFC-1951 §3.2.2)
// ─────────────────────────────────────────────────────────────────────────────

/// The code-length-alphabet order for dynamic blocks (RFC-1951 §3.2.7).
const CLCD_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// A canonical Huffman decoding table (counts per length + canonical symbol
/// order), decoded bit-by-bit (puff-style). The symbol array holds the 288
/// symbols of the fixed literal/length table (largest possible);
/// distance (≤ 30) and code-length (19) tables are smaller.
#[derive(Clone)]
struct HuffmanTable {
    counts: [u16; 16],
    symbols: [u16; 288],
    nsymbols: usize,
}

impl HuffmanTable {
    const fn new() -> Self {
        Self {
            counts: [0u16; 16],
            symbols: [0u16; 288],
            nsymbols: 0,
        }
    }

    /// Build from `n` code lengths (each `0..=15`). Panics on malformed
    /// lengths (internal invariant; the decode path validates separately).
    fn build(&mut self, code_lengths: &[u8], n: usize) {
        self.counts = [0u16; 16];
        for i in 0..n {
            let cl = code_lengths[i] as usize;
            debug_assert!(cl <= 15);
            self.counts[cl] += 1;
        }
        // Canonical symbol order: by (length, then symbol index).
        let mut index = 0usize;
        for len in 1..=15 {
            for i in 0..n {
                if (code_lengths[i] as usize) == len {
                    self.symbols[index] = i as u16;
                    index += 1;
                }
            }
        }
        self.nsymbols = index;
    }

    /// Total number of assigned codes (0 for an empty table).
    #[must_use]
    fn counts_total(&self) -> usize {
        let mut t = 0usize;
        for l in 1..=15 {
            t += self.counts[l] as usize;
        }
        t
    }

    /// `true` if the code lengths form a valid (not over-subscribed) canonical
    /// code set (Kraft sum ≤ 1). An empty set is valid here — the caller
    /// rejects an empty literal table at the stream level.
    #[must_use]
    fn valid(&self) -> bool {
        // Kraft sum ≤ 1: fold `left = left * 2 - counts[len]` down from
        // length 1..=15; the result is `2^15 - sum(counts[len] * 2^(15-len))`.
        let mut left: i32 = 1;
        for len in 1..=15 {
            left = left * 2 - self.counts[len as usize] as i32;
        }
        left >= 0
    }

    /// Decode one canonical Huffman code, consuming its bits (puff's
    /// `construct` loop). `None` if the code is not representable (truncated
    /// stream or over-subscribed/empty table).
    fn decode(&self, bits: &mut BitReader<'_>) -> Option<u16> {
        if self.nsymbols == 0 {
            return None;
        }
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for len in 1..=15u32 {
            code |= bits.next_bit()?;
            let count = self.counts[len as usize] as u32;
            if code - first < count {
                return Some(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Decode: dynamic-Huffman code-length RLE (RFC-1951 §3.2.7)
// ─────────────────────────────────────────────────────────────────────────────

/// Read `n_lit + n_dist` code lengths from the stream using the
/// code-length alphabet `cl` and its RLE codes 16/17/18.
fn read_code_lengths(
    bits: &mut BitReader<'_>,
    cl: &HuffmanTable,
    n_lit: usize,
    n_dist: usize,
) -> Result<Vec<u8>, GzipError> {
    let total = n_lit + n_dist;
    let mut lens: Vec<u8> = Vec::with_capacity(total);
    let mut prev: Option<u8> = None;
    while lens.len() < total {
        let sym = cl.decode(bits).ok_or(GzipError::Corrupt)?;
        match sym {
            0..=15 => {
                lens.push(sym as u8);
                prev = Some(sym as u8);
            }
            16 => {
                let p = prev.ok_or(GzipError::Corrupt)?;
                let rep = 3 + bits.bits(2).ok_or(GzipError::Corrupt)? as usize;
                for _ in 0..rep {
                    if lens.len() >= total {
                        return Err(GzipError::Corrupt);
                    }
                    lens.push(p);
                }
            }
            17 => {
                let rep = 3 + bits.bits(3).ok_or(GzipError::Corrupt)? as usize;
                for _ in 0..rep {
                    if lens.len() >= total {
                        return Err(GzipError::Corrupt);
                    }
                    lens.push(0);
                }
                prev = None;
            }
            18 => {
                let rep = 11 + bits.bits(7).ok_or(GzipError::Corrupt)? as usize;
                for _ in 0..rep {
                    if lens.len() >= total {
                        return Err(GzipError::Corrupt);
                    }
                    lens.push(0);
                }
                prev = None;
            }
            _ => return Err(GzipError::Corrupt),
        }
    }
    Ok(lens)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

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
        // zle + lzjb are pure-Rust (no `std`) and are implemented in every
        // build, including `no_std`.
        assert!(ZioCompress::Zle.is_implemented(), "zle must be implemented");
        assert!(
            ZioCompress::Lzjb.is_implemented(),
            "lzjb must be implemented"
        );
        // `zstd` is implemented only under the opt-in, std-only `zstd` feature;
        // in the `no_std` / default build it stays recognized-and-rejected.
        #[cfg(feature = "zstd")]
        assert!(
            ZioCompress::Zstd.is_implemented(),
            "zstd must be implemented when the `zstd` feature is enabled"
        );
        // `gzip` is a pure-Rust port (no `std` dependency), like zle + lzjb,
        // so all nine levels are implemented in every build, including
        // `no_std`.
        let gzip_variants = [
            ZioCompress::Gzip1,
            ZioCompress::Gzip2,
            ZioCompress::Gzip3,
            ZioCompress::Gzip4,
            ZioCompress::Gzip5,
            ZioCompress::Gzip6,
            ZioCompress::Gzip8,
            ZioCompress::Gzip9,
            ZioCompress::Gzip10,
        ];
        for v in gzip_variants {
            assert!(v.is_implemented(), "{} must be implemented", v.name());
        }
        // `empty` is a recognized-but-rejected special case in every build.
        assert!(
            !ZioCompress::Empty.is_implemented(),
            "empty must stay recognized-and-rejected"
        );
        #[cfg(not(feature = "zstd"))]
        assert!(
            !ZioCompress::Zstd.is_implemented(),
            "zstd must be rejected (feature off)"
        );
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

    #[test]
    fn lz4_stored_size_compressed_block_rounds_up() {
        // A highly compressible 4 KiB block: the stored size is a multiple of
        // the 512 alloc unit, below the logical size, and the padded block
        // decodes back to the original logical bytes (the C round-trip).
        let mut data = vec![0u8; 4096];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 7) as u8;
        }
        let stored = lz4_stored_size(&data).expect("4 KiB compressible block stores LZ4");
        assert!(
            stored < data.len(),
            "the stored size must be below the logical size"
        );
        assert!(stored >= 512, "the stored size is at least the min alloc");
        assert_eq!(
            stored % 512,
            0,
            "the stored size is a whole number of alloc units"
        );
        // The caller writes the `lz4_compress` output padded to `stored`; that
        // padded block decodes to the original logical bytes.
        let mut block = lz4_compress(&data).expect("compressible");
        block.resize(stored, 0);
        let decoded = lz4_decompress(&block, data.len()).expect("padded block decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn lz4_stored_size_incompressible_is_none() {
        // Incompressible data cannot reach the 12.5% savings, so the block is
        // stored uncompressed (C `psize >= lsize` → `OFF`). A splitmix64
        // stream is high-entropy enough that LZ4 cannot reach the threshold.
        let data: Vec<u8> = (0..4096u64)
            .map(|i| {
                let mut z = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                (z ^ (z >> 31)) as u8
            })
            .collect();
        assert!(
            lz4_stored_size(&data).is_none(),
            "incompressible data stores OFF"
        );
    }

    #[test]
    fn lz4_stored_size_min_alloc_block_is_none() {
        // A 512-byte block that does compress still rounds up to the min
        // alloc (512) == the logical size, so C stores it uncompressed (OFF).
        assert!(lz4_stored_size(&[0u8; 512]).is_none());
        assert!(lz4_stored_size(&[1u8; 512]).is_none());
    }

    // ── zstd (opt-in, std-only `zstd` feature) ─────────────────────

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_roundtrip_is_byte_identical() {
        // The parity gate: decompressed data must be byte-for-byte identical
        // to the original (the compressed frame bytes need not match OpenZFS).
        for len in [64usize, 4096, 65536] {
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i % 16) as u8;
            }
            let block = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
            let decoded = zstd_decompress(&block, data.len()).expect("valid block decodes");
            assert_eq!(decoded, data, "decompressed data must be byte-identical");
        }
        // Tiny payloads: the C writer bounds the frame by `s_len - 8`, so a
        // frame that does not fit makes the block **stored uncompressed**
        // (`None` here). If the codec manages to fit one anyway, it must
        // still round-trip — pin both C-compatible outcomes.
        for len in [1usize, 2, 3] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            match zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT) {
                None => {} // C parity: store uncompressed.
                Some(block) => {
                    let decoded = zstd_decompress(&block, len).expect("decodes");
                    assert_eq!(decoded, data);
                }
            }
        }
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_roundtrip_random_data() {
        // Pseudo-random (incompressible) data: the frame does not fit in the
        // C `s_len - 8` bound, so the C writer stores the block **uncompressed**
        // (`None`). If the codec ever does produce a fitting frame, it must
        // still round-trip byte-for-byte — pin both C-compatible outcomes.
        let mut data = vec![0u8; 4096];
        let mut state: u64 = 0x243f_6a88_85a3_08d3;
        for b in data.iter_mut() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        match zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT) {
            None => {} // C parity: incompressible → store uncompressed.
            Some(block) => {
                let decoded = zstd_decompress(&block, data.len()).expect("decodes");
                assert_eq!(decoded, data);
            }
        }
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_compress_has_the_openzfs_8_byte_header() {
        // The on-disk form is **not** a raw ZSTD frame: it is
        // `[c_len: BE32][raw_version_level: BE32][magicless frame]`.
        use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;

        let data = b"hello hello hello hello hello hello";
        let block = zstd_compress(data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
        assert!(
            block.len() > ZSTD_HDR_LEN,
            "block must hold the header plus a frame"
        );
        // `c_len` excludes the 8-byte header and is exactly the frame length.
        let c_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
        assert_eq!(c_len as usize, block.len() - ZSTD_HDR_LEN);
        // `raw_version_level` = enum level in the top byte, 24-bit version
        // below (current writer layout, `zfs_set_hdrlevel`/`_set_hdrversion`).
        let raw = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
        let level = ZIO_ZSTD_LEVEL_DEFAULT;
        assert_eq!(
            raw,
            ((level as u32) << 24) | (ZSTD_VERSION_NUMBER & 0x00FF_FFFF),
            "header must store the enum level + ZSTD version"
        );
        // The frame itself must be **magicless** — no ZSTD magic at offset 8
        // (the magic is what a raw-frame writer would emit at offset 0).
        let magic = u32::from_le_bytes([block[8], block[9], block[10], block[11]]);
        assert_ne!(magic, 0xFD2F_B528, "frame must be magicless");
        // And our own reader must decode the header back to the same
        // (level, version).
        let (c, l, v) = zstd_header(&block).expect("header parses");
        assert_eq!(c, c_len);
        assert_eq!(l, level);
        assert_eq!(v, ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_empty_is_none() {
        assert!(zstd_compress(b"", ZIO_ZSTD_LEVEL_DEFAULT).is_none());
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_compress_rejects_invalid_levels() {
        // `zstd_enum_to_level` is the single valid-level gate (C: invalid
        // level → compress skips, decompress fails). Invalid enum values:
        // INHERIT (0), the gaps (20, 100), RESERVE (101), FAST (102),
        // AUTO (251), and 124..=255.
        // 64 KiB of a period-7 pattern: compresses with savings at every
        // valid level (even the extreme FAST levels), so `Some` is the
        // unambiguous valid-level outcome here.
        let data: Vec<u8> = (0..65536u32).map(|i| (i % 7) as u8).collect();
        for level in [0u8, 20, 100, 101, 102, 124, 251, 255] {
            assert!(
                zstd_compress(&data, level).is_none(),
                "level {level} is invalid; compression must be skipped"
            );
        }
        // Valid: 1..=19 and FAST_1..=FAST_1000 (103..=123).
        for level in [1u8, 3, 9, 19, 103, 121, 122, 123] {
            assert!(
                zstd_compress(&data, level).is_some(),
                "level {level} is valid; compression must succeed"
            );
        }
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_rejects_corrupt_block() {
        let data: Vec<u8> = (0..256u16).map(|i| (i % 7) as u8).collect();
        let good = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
        // A block too short to hold the 8-byte header.
        assert!(zstd_decompress(&good[..7], data.len()).is_err());
        assert!(zstd_decompress(&[], data.len()).is_err());
        // Garbage is not a valid zstd block.
        assert!(zstd_decompress(&[0u8; 16], data.len()).is_err());
        // `c_len` running past the end of the block (C: `c_len + 8 > s_len`).
        let mut bad = good.clone();
        bad[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(zstd_decompress(&bad, data.len()).is_err());
        // A truncated frame (c_len intact, bytes chopped off).
        assert!(zstd_decompress(&good[..8 + 4], data.len()).is_err());
        // An invalid level in the header (C: "a strong indicator of data
        // corruption") — e.g. RESERVE (101) and AUTO (251).
        let mut bad_level = good.clone();
        let lvl = u32::from_be_bytes([bad_level[4], bad_level[5], bad_level[6], bad_level[7]]);
        for bad in [101u8, 251, 200] {
            bad_level[4..8]
                .copy_from_slice(&(((bad as u32) << 24) | (lvl & 0x00FF_FFFF)).to_be_bytes());
            assert!(
                zstd_decompress(&bad_level, data.len()).is_err(),
                "invalid level {bad} in header must fail"
            );
        }
        // A wrong expected (logical) length: the frame must expand to exactly
        // `out_len`.
        assert!(zstd_decompress(&good, data.len() + 1).is_err());
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_trailing_bytes_after_frame_are_tolerated() {
        // The C reader reads exactly `c_len` frame bytes; padding after the
        // frame (e.g. block-alignment slack) is **tolerated**.
        let data: Vec<u8> = (0..256u16).map(|i| (i % 7) as u8).collect();
        let good = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
        let mut padded = good.clone();
        padded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let decoded = zstd_decompress(&padded, data.len()).expect("padding is tolerated");
        assert_eq!(decoded, data);
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_legacy_header_variants_decode_identically() {
        // `zfs_get_hdrmeta` handles all four zero-byte positions of the
        // historical bitfield layouts. Pin the decode of the two layouts
        // actually observed in the wild (both decode to level 3, ZSTD
        // version 1.4.5 = 0x0028A5):
        //   - current writer: on-disk [03, 00, 28, A5] (zero at bit 16);
        //   - big-endian legacy: on-disk [00, 28, A5, 03] (zero at bit 24).
        assert_eq!(
            zstd_get_hdrmeta(0x0300_28A5),
            (3, 0x0028A5),
            "current layout must decode to (3, 0x28A5)"
        );
        assert_eq!(
            zstd_get_hdrmeta(0x0028_A503),
            (3, 0x0028A5),
            "big-endian legacy layout must decode to (3, 0x28A5)"
        );
        // And the two unobserved positions (the C `default`-adjacent cases):
        // golden vectors pinning the exact C formulas for shifts 0 and 1
        // (the zero byte is at bit 0 / bit 8 respectively; the decode is
        // per the C `case 0` / `case 1` arms, checked against the C oracle
        // in the integration test).
        assert_eq!(zstd_get_hdrmeta(0x0929_1B00), (9, 0x001B_29)); // shift 0
        assert_eq!(zstd_get_hdrmeta(0x0129_0009), (9, 0x0029_01)); // shift 1
                                                                   // No zero byte at all → (0, 0), as in the C `default` arm.
        assert_eq!(zstd_get_hdrmeta(0xFFFF_FFFF), (0, 0));

        // End-to-end: a block written by the current writer, with its header
        // swapped to the big-endian legacy layout, must still decode (this is
        // what a big-endian kernel's blocks look like to our reader).
        let data: Vec<u8> = (0..256u16).map(|i| (i % 11) as u8).collect();
        let block = zstd_compress(&data, 3).expect("compressible");
        let mut legacy = block.clone();
        legacy[4..8].copy_from_slice(&0x0028_A503u32.to_be_bytes());
        let (c, l, v) = zstd_header(&legacy).expect("header parses");
        assert_eq!((c, l, v), (c, 3, 0x0028A5));
        let decoded = zstd_decompress(&legacy, data.len()).expect("legacy block decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_enum_to_level_table_matches_c() {
        // The exact `zstd_levels[]` mapping of `module/zstd/zfs_zstd.c`.
        // 1..=19: identity.
        for level in 1..=19u8 {
            assert_eq!(zstd_enum_to_level(level), Some(level as i16));
        }
        // 103..=123: the FAST_N levels → negative libzstd levels, in table
        // order (FAST_1..10 → -1..-10, then the -20..-100 steps, -500, -1000).
        let fast = [
            (103u8, -1i16),
            (104, -2),
            (105, -3),
            (106, -4),
            (107, -5),
            (108, -6),
            (109, -7),
            (110, -8),
            (111, -9),
            (112, -10),
            (113, -20),
            (114, -30),
            (115, -40),
            (116, -50),
            (117, -60),
            (118, -70),
            (119, -80),
            (120, -90),
            (121, -100),
            (122, -500),
            (123, -1000),
        ];
        for (level, expected) in fast {
            assert_eq!(zstd_enum_to_level(level), Some(expected));
        }
        // Everything else is invalid (C: `zstd_enum_to_level` returns error).
        let invalid: Vec<u8> = (0..=255u8)
            .filter(|&l| !((1..=19).contains(&l) || (103..=123).contains(&l)))
            .collect();
        assert!(
            !invalid.is_empty(),
            "sanity: the invalid range is non-empty"
        );
        for level in invalid {
            assert_eq!(
                zstd_enum_to_level(level),
                None,
                "level {level} must be invalid"
            );
        }
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_level_variants_roundtrip() {
        // Different levels (including a FAST level) produce different (valid)
        // frames but identical decompressed data; the header must store the
        // **enum** level, which the reader decodes back.
        let data: Vec<u8> = (0..8192u16).map(|i| (i % 31) as u8).collect();
        for level in [1u8, ZIO_ZSTD_LEVEL_DEFAULT, 9, 19, 103] {
            let block = zstd_compress(&data, level).expect("compressible at any level");
            let (_, l, _) = zstd_header(&block).expect("header parses");
            assert_eq!(l, level, "header must store the enum level");
            let decoded = zstd_decompress(&block, data.len()).expect("decodes at any level");
            assert_eq!(decoded, data, "level {level} must round-trip exactly");
        }
    }

    // ── zstd property tests (opt-in, std-only `zstd` feature) ───────

    #[cfg(feature = "zstd")]
    mod zstd_proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Property gate: random payloads 1..=64 KiB encode → decode to
            /// the identical bytes, and the header always decodes to a valid
            /// (level, version). (Capped at 64 KiB so the default 256
            /// proptest cases stay fast with the pure-Rust level-3 codec.)
            #[test]
            fn zstd_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
                use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;

                // SplitMix64 — cheap deterministic pseudo-random payload.
                let mut data = vec![0u8; len];
                let mut state = seed | 1;
                for b in data.iter_mut() {
                    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut z = state;
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    z ^= z >> 31;
                    *b = z as u8;
                }
                let level = ZIO_ZSTD_LEVEL_DEFAULT;
                // C parity: a frame that does not fit in `s_len - 8` (small or
                // incompressible payload) → stored uncompressed. Either
                // outcome is valid; only the compressed path has further to
                // prove.
                if let Some(block) = zstd_compress(&data, level) {
                    let (c, l, v) = zstd_header(&block).expect("header parses");
                    prop_assert_eq!(l, level);
                    prop_assert_eq!(v, ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
                    prop_assert_eq!(c as usize, block.len() - ZSTD_HDR_LEN);
                    prop_assert!(zstd_enum_to_level(l).is_some());
                    let decoded = zstd_decompress(&block, data.len()).expect("decodes");
                    prop_assert_eq!(decoded, data);
                }
            }
        }
    }

    // ── zle / lz4 / lzjb / gzip property tests (std-only proptest) ────

    mod compress_proptests {
        use super::*;
        use proptest::prelude::*;

        // SplitMix64 — cheap deterministic pseudo-random stream.
        fn stream(seed: u64, len: usize) -> Vec<u8> {
            let mut out = vec![0u8; len];
            let mut state = seed | 1;
            for b in out.iter_mut() {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                *b = z as u8;
            }
            out
        }

        proptest! {
            /// Property gate (90-register §3.3/§3.5/§3.8): random *or*
            /// zero-heavy payloads of 1..=64 KiB encode → decode to the
            /// identical bytes. `None` is the C-parity store-uncompressed
            /// signal (the 12.5% bound) and is a valid outcome. Capped at
            /// 64 KiB so the default 256 proptest cases stay fast; the
            /// C-oracle golden vectors pin the exact on-disk block bytes
            /// (this gate proves decode-identity).
            #[test]
            fn zle_roundtrip_proptest(kind in 0usize..=1, len in 1usize..=64 * 1024, seed in any::<u64>()) {
                let data = if kind == 0 {
                    stream(seed, len)
                } else {
                    // Zero-heavy (the ZLE sweet spot): a non-zero every 4th byte.
                    let s = stream(seed, (len + 3) / 4);
                    let mut d = vec![0u8; len];
                    for (i, b) in d.iter_mut().enumerate() {
                        if i % 4 == 0 {
                            *b = s[i / 4];
                        }
                    }
                    d
                };
                // As in C: data that cannot compress within `s_len -
                // (s_len >> 3)` is stored uncompressed — only the compressed
                // path has further to prove.
                if let Some(block) = zle_compress(&data) {
                    let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
                    prop_assert_eq!(decoded, data);
                }
            }

            #[test]
            fn lz4_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
                let data = stream(seed, len);
                let block = lz4_compress(&data).expect("non-empty data encodes");
                let decoded = lz4_decompress(&block, data.len()).expect("valid block decodes");
                prop_assert_eq!(decoded, data);
            }

            #[test]
            fn lzjb_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
                let data = stream(seed, len);
                // As in C: data that cannot compress within `s_len -
                // (s_len >> 3)` is stored uncompressed — only the compressed
                // path has further to prove.
                if let Some(block) = lzjb_compress(&data) {
                    let decoded = lzjb_decompress(&block, data.len()).expect("valid block decodes");
                    prop_assert_eq!(decoded, data);
                }
            }

            #[test]
            fn gzip_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
                let data = stream(seed, len);
                // Levels 1..=9 share one strategy (the level is a write-time
                // tuning knob, not part of the on-disk contract); 9 is the
                // highest. Level 0 (stored blocks) is pinned separately by
                // `gzip_level0_stored_roundtrip`.
                let block = gzip_compress(&data, 9).expect("non-empty data encodes");
                let decoded = gzip_decompress(&block, data.len()).expect("valid block decodes");
                prop_assert_eq!(decoded, data);
            }
        }
    }

    // ── zle (pure-Rust, no_std-friendly, always implemented) ─────────

    #[test]
    fn zle_multichunk_decodes_correctly() {
        // Hardcoded block: [4 zeros, literal 1, then 14 x (3 zeros, literal X)
        // for X = 2..15] -> exactly 4 + 1 + 14 x 4 = 61 output bytes. This
        // pins the multi-chunk literal/zero interleave (the `src` advance in
        // the literal branch).
        let block = [
            0x43, 0x00, 0x01, 0x42, 0x00, 0x02, 0x42, 0x00, 0x03, 0x42, 0x00, 0x04, 0x42, 0x00,
            0x05, 0x42, 0x00, 0x06, 0x42, 0x00, 0x07, 0x42, 0x00, 0x08, 0x42, 0x00, 0x09, 0x42,
            0x00, 0x0a, 0x42, 0x00, 0x0b, 0x42, 0x00, 0x0c, 0x42, 0x00, 0x0d, 0x42, 0x00, 0x0e,
            0x42, 0x00, 0x0f,
        ];
        let decoded = zle_decompress(&block, 61).expect("valid block decodes");
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0u8; 4]); // 4 zeros
        expected.push(1); // literal 1
        for x in 2..16 {
            expected.extend_from_slice(&[0u8; 3]);
            expected.push(x as u8);
        }
        assert_eq!(decoded, expected);
    }

    #[test]
    fn zle_roundtrip_zero_heavy() {
        // ZLE is a zero-run eliminator; a block that is mostly zeroes
        // (typical sparse data) must round-trip exactly and shrink.
        let mut data = vec![0u8; 4096];
        for i in 0..1024 {
            data[i * 4] = (i % 251) as u8; // scattered non-zero bytes
        }
        let block = zle_compress(&data).expect("zero-heavy data compresses");
        let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn zle_roundtrip_literal_heavy() {
        // A block with runs of non-zero bytes (literal runs) must also
        // round-trip exactly.
        let mut data = vec![0u8; 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i % 5) + 1) as u8; // 1,2,3,4,5 repeating (no zero pairs)
        }
        let block = zle_compress(&data);
        if let Some(block) = block {
            let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn zle_empty_is_none() {
        assert!(zle_compress(b"").is_none());
    }

    #[test]
    fn zle_exact_bytes_pin() {
        // Pin the exact on-disk bytes for a known input (n = 64):
        //   100 zero bytes → zero run: b = 100 - 1 + 64 = 163 (0xA3), no payload
        //   4 literal      → b = 4 - 1 = 3 (0x03), payload "abcd"
        // expected block: [0xA3, 0x03, 'a', 'b', 'c', 'd']
        //
        // (The input must be large enough that C's literal-chunk capacity
        // guard `d_end - dst < n` does not fire: with `d_len = s_len -
        // (s_len >> 3)`, a 12-byte input would leave only 9 bytes of room
        // after the zero-run chunk and OpenZFS would store it uncompressed —
        // `zle_compress` returns `None` there, faithful to
        // `return (src == s_end ? ... : s_len)`.)
        let mut data = vec![0u8; 100];
        data.extend_from_slice(b"abcd");
        let block = zle_compress(&data).expect("small compressible data fits");
        assert_eq!(block, [0xA3, 0x03, b'a', b'b', b'c', b'd']);
        // And it decodes back to exactly the original.
        assert_eq!(zle_decompress(&block, data.len()).unwrap(), data);
    }

    #[test]
    fn zle_matches_c_oracle() {
        // Golden vectors pinned from `tests/oracle/zle_golden.c` (a 1:1 port
        // of `zfs_zle_compress_buf` / `zfs_zle_decompress_buf`,
        // `module/zfs/zle.c`, threshold `n = 64`), regenerated with
        // `make golden`.
        //
        // Parity claim (90-register §3.3): **byte-for-byte**. ZLE is fully
        // deterministic (no Lempel table, no level tuning), so the Rust
        // `zle_compress` output must equal the C oracle's compressed bytes
        // exactly, and each C block must decode back to the exact input.
        //
        // Canonical inputs (the oracle's `build_payload` formulas, mirrored
        // here so the two stay in sync via the golden file):
        //   zeros_abcd      = 100 zeroes + "abcd"
        //   zero_boundary   = 63 zeroes, 0x01, 64 zeroes
        //   fourk_zeroheavy = 4096 bytes, byte n = (n/4) % 251 if 4 | n
        fn zle_input(name: &str) -> Option<Vec<u8>> {
            match name {
                "zeros_abcd" => {
                    let mut v = vec![0u8; 100];
                    v.extend_from_slice(b"abcd");
                    Some(v)
                }
                "zero_boundary" => {
                    let mut v = vec![0u8; 63];
                    v.push(0x01);
                    v.extend(std::iter::repeat(0u8).take(64));
                    Some(v)
                }
                "fourk_zeroheavy" => Some(
                    (0..4096u32)
                        .map(|n| if n % 4 == 0 { ((n / 4) % 251) as u8 } else { 0 })
                        .collect(),
                ),
                _ => None,
            }
        }

        let text = core::str::from_utf8(include_bytes!("../../../tests/oracle/golden/zle.txt"))
            .expect("zle golden is UTF-8");
        let mut vectors = 0;
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let mut name = "";
            let mut slen = 0usize;
            let mut compressed: Option<Vec<u8>> = None;
            for tok in line.split_whitespace() {
                let (k, v) = tok.split_once('=').expect("key=value token");
                match k {
                    "name" => name = v,
                    "slen" => slen = v.parse().expect("numeric slen"),
                    "compressed" => compressed = Some(hex(v)),
                    "stored" => panic!("zle vector `{name}` is stored=1; it must compress"),
                    _ => {}
                }
            }
            let compressed = compressed.expect("zle vector has compressed bytes");
            let input = zle_input(name).expect("canonical zle input");
            assert_eq!(input.len(), slen, "zle {name}: slen");

            let block = zle_compress(&input).expect("zle compresses the canonical input");
            assert_eq!(
                block, compressed,
                "zle {name}: compressed bytes must match the C oracle byte-for-byte"
            );
            assert_eq!(
                zle_decompress(&compressed, input.len()).expect("C block decodes"),
                input,
                "zle {name}: C block must decode to the exact input"
            );
            vectors += 1;
        }
        assert!(vectors >= 3, "zle golden has the three canonical vectors");
    }

    #[test]
    fn zle_rejects_corrupt_block() {
        // A zero run that would overflow the logical size.
        // b = 255 → 255 - 1 + 1 = 255 zero bytes; out_len of 10 is far too
        // small, so the stream must be rejected.
        assert!(zle_decompress(&[255u8], 10).is_err());
        // A literal run that runs past the block.
        assert!(zle_decompress(&[0x05u8, b'a', b'b'], 3).is_err());
        // A stream that does not fill exactly out_len.
        assert!(zle_decompress(&[0x02u8, b'a', b'b', b'c'], 5).is_err());
    }

    // ── lzjb (pure-Rust, no_std-friendly, always implemented) ────────

    #[test]
    fn lzjb_roundtrip_repetitive() {
        // LZJB is a back-reference codec; highly repetitive data (long runs of
        // a short pattern) produces many copies and must round-trip exactly
        // and shrink well below the 12.5% bound.
        let unit = b"oxidefs compression block pattern ";
        let mut data = Vec::new();
        while data.len() < 4096 {
            data.extend_from_slice(unit);
        }
        data.truncate(4096);
        let block = lzjb_compress(&data).expect("repetitive data compresses");
        assert!(
            block.len() <= data.len() - (data.len() >> 3),
            "repetitive data must save >= 12.5%"
        );
        let decoded = lzjb_decompress(&block, data.len()).expect("valid block decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn lzjb_roundtrip_is_deterministic() {
        // Identical blocks must compress to the identical on-disk form (the
        // dedup invariant the C code's lempel zero-init exists to guarantee).
        let unit = b"abcabcabcabc";
        let mut data = Vec::new();
        while data.len() < 2048 {
            data.extend_from_slice(unit);
        }
        data.truncate(2048);
        let a = lzjb_compress(&data).expect("compressible");
        let b = lzjb_compress(&data).expect("compressible");
        assert_eq!(a, b, "lzjb must be byte-deterministic");
    }

    #[test]
    fn lzjb_empty_is_none() {
        assert!(lzjb_compress(b"").is_none());
    }

    #[test]
    fn lzjb_rejects_corrupt_block() {
        // Tokens are numbered from bit 0 (LSB first), so a copy in the first
        // slot means bit 0 of the copy map is set.
        // A copy token that reads past the block (needs 2 bytes for the copy,
        // but only 1 is present after the copy map).
        let block = [0b0000_0001u8, 0x1Fu8];
        assert!(lzjb_decompress(&block, 1).is_err());
        // A copy referencing a position before the output start:
        // offset 53 > dst 0 → `cpy = dst - offset < d_start`.
        let block = [0b0000_0001u8, 0x00u8, 0x35u8];
        assert!(lzjb_decompress(&block, 1).is_err());
        // Garbage that cannot fill the logical size.
        assert!(lzjb_decompress(&[0u8; 4], 64).is_err());
    }

    #[test]
    fn lzjb_accepts_offset_zero_self_copy() {
        // C accepts `offset == 0`: `cpy = dst - 0 == dst` passes the
        // `cpy < d_start` check, and the copy copies each byte onto itself
        // (a no-op). Pin that faithful behaviour.
        let block = [0b0000_0001u8, 0x00u8, 0x00u8];
        let decoded = lzjb_decompress(&block, 1).expect("C accepts offset 0");
        assert_eq!(decoded, [0u8]);
    }

    #[test]
    fn lzjb_matches_c_oracle() {
        // Golden vectors pinned from `tests/oracle/lzjb_golden.c` (a 1:1
        // port of `zfs_lzjb_compress_buf` / `zfs_lzjb_decompress_buf`,
        // `module/zfs/lzjb.c`), regenerated with `make golden`.
        //
        // Parity claim (90-register §3.4): **format + decompressed-data
        // identity**, NOT compressed-byte equality. The on-disk token
        // stream (copy-map groups of eight tokens, 6-bit match lengths
        // 3..=66, 10-bit offsets) is the interop contract — the C oracle's
        // compressed bytes must decode with the pure-Rust `lzjb_decompress`
        // to exactly the input (the direction that must interop).
        // Lempel-table seeding / match extension can differ by one token
        // between a faithful port and the kernel build without changing the
        // decoded data, so the compressed bytes are deliberately not
        // asserted equal (cf. the parity note at the top of this module).
        //
        // Canonical inputs (the oracle's `build_payload` formulas, mirrored
        // here so the two stay in sync via the golden file):
        //   repetitive_4k = "oxidefs compression block pattern " tiled to 4096
        //   abcabc_2k     = "abcabc" tiled to 2048
        fn lzjb_input(name: &str) -> Option<Vec<u8>> {
            match name {
                "repetitive_4k" => {
                    let unit = b"oxidefs compression block pattern ";
                    let mut v = Vec::with_capacity(4096);
                    while v.len() < 4096 {
                        v.extend_from_slice(unit);
                    }
                    v.truncate(4096);
                    Some(v)
                }
                "abcabc_2k" => {
                    let unit = b"abcabc";
                    let mut v = Vec::with_capacity(2048);
                    while v.len() < 2048 {
                        v.extend_from_slice(unit);
                    }
                    v.truncate(2048);
                    Some(v)
                }
                _ => None,
            }
        }

        let text = core::str::from_utf8(include_bytes!("../../../tests/oracle/golden/lzjb.txt"))
            .expect("lzjb golden is UTF-8");
        let mut vectors = 0;
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let mut name = "";
            let mut slen = 0usize;
            let mut clen = 0usize;
            let mut compressed: Option<Vec<u8>> = None;
            for tok in line.split_whitespace() {
                let (k, v) = tok.split_once('=').expect("key=value token");
                match k {
                    "name" => name = v,
                    "slen" => slen = v.parse().expect("numeric slen"),
                    "clen" => clen = v.parse().expect("numeric clen"),
                    "compressed" => compressed = Some(hex(v)),
                    "stored" => panic!("lzjb vector `{name}` is stored=1; it must compress"),
                    _ => {}
                }
            }
            let compressed = compressed.expect("lzjb vector has compressed bytes");
            let input = lzjb_input(name).expect("canonical lzjb input");
            assert_eq!(input.len(), slen, "lzjb {name}: slen");
            assert_eq!(compressed.len(), clen, "lzjb {name}: clen");
            // The oracle only emits a vector when the block fit the
            // `zio_get_compression_max_size` bound (12.5% saved).
            assert!(
                clen <= slen - (slen >> 3),
                "lzjb {name}: clen within the 12.5% bound"
            );

            // Decode-identity (the interop contract): the C block decodes
            // with the Rust decoder to exactly the input.
            assert_eq!(
                lzjb_decompress(&compressed, input.len()).expect("C block decodes"),
                input,
                "lzjb {name}: C block must decode to the exact input"
            );
            // And the Rust encoder's own block round-trips (the encoder
            // side of the format contract).
            let block = lzjb_compress(&input).expect("lzjb compresses the canonical input");
            assert!(
                block.len() <= slen - (slen >> 3),
                "lzjb {name}: within the bound"
            );
            assert_eq!(
                lzjb_decompress(&block, input.len()).expect("our block decodes"),
                input,
                "lzjb {name}: our block must decode to the exact input"
            );
            vectors += 1;
        }
        assert!(vectors >= 2, "lzjb golden has the two canonical vectors");
    }

    // ── gzip (pure-Rust port of `module/zfs/gzip.c`; unconditional, no_std-safe,
    //    no `flate2`) ──

    fn hex(bytes: &str) -> Vec<u8> {
        (0..bytes.len() / 2)
            .map(|i| u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    // Reference vectors: outputs of C zlib (OpenZFS's `compress2`), decoded
    // here — pinning the DEFLATE decoder against a reference implementation.
    // The golden file `tests/oracle/golden/gzip.txt` (regenerated by
    // `make golden` from `tests/oracle/gzip_golden.c`) carries the same
    // `hello6` / `a10` / `fox765` vectors; `gzip_matches_c_oracle` below
    // consumes it.
    #[test]
    fn gzip_decodes_c_zlib_stored_vector() {
        // `b"aaaaaaaaaa"` — a stored (uncompressed) block, the historical
        // vector from an older zlib whose encoder chose the stored block
        // type. Decode-only axis: the block-type choice is *not* part of
        // the format, so the Rust encoder is not required to reproduce it
        // (the `a10` golden in the file is this zlib's own `compress2`
        // output); the decoder must accept the stored form.
        let data = b"aaaaaaaaaa";
        let block = hex("7801010a00f5ff6161616161616161616114e103cb");
        let decoded = gzip_decompress(&block, data.len()).expect("stored block decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn gzip_matches_c_oracle() {
        // Golden vectors pinned from `tests/oracle/gzip_golden.c` (zlib
        // `compress2` / `uncompress` at level 6 — OpenZFS's
        // `zfs_gzip_compress_buf` / `zfs_gzip_decompress_buf`,
        // `module/zfs/gzip.c`), regenerated with `make golden`.
        //
        // Parity claim (90-register §3.5): **format + decompressed-data
        // identity**, NOT compressed-byte equality. The on-disk block is a
        // **zlib-format (RFC-1950)** stream — 2-byte header, DEFLATE
        // (RFC-1951), adler-32 trailer — and the C zlib's output must
        // decode with the pure-Rust `gzip_decompress` to exactly the input
        // (the interop direction). C zlib's dynamic Huffman and the Rust
        // codec's fixed Huffman / stored fallback are different encoders
        // of the same standard (e.g. the `a10` block-type choice is
        // zlib-version dependent), so the compressed bytes are not asserted
        // equal (cf. the parity note at the top of this module).
        //
        // Canonical inputs (the oracle's `build_payload` formulas, mirrored
        // here so the two stay in sync via the golden file):
        //   hello6 = "hello hello hello hello hello hello"
        //   a10    = "aaaaaaaaaa"
        //   fox765 = 17 x "the quick brown fox jumps over the lazy dog. "
        fn gzip_input(name: &str) -> Option<Vec<u8>> {
            match name {
                "hello6" => Some(b"hello hello hello hello hello hello".to_vec()),
                "a10" => Some(b"aaaaaaaaaa".to_vec()),
                "fox765" => {
                    let unit = b"the quick brown fox jumps over the lazy dog. ";
                    let mut v = Vec::with_capacity(765);
                    for _ in 0..17 {
                        v.extend_from_slice(unit);
                    }
                    v.truncate(765);
                    Some(v)
                }
                _ => None,
            }
        }

        let text = core::str::from_utf8(include_bytes!("../../../tests/oracle/golden/gzip.txt"))
            .expect("gzip golden is UTF-8");
        let mut vectors = 0;
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let mut name = "";
            let mut level = 0u8;
            let mut slen = 0usize;
            let mut compressed: Option<Vec<u8>> = None;
            for tok in line.split_whitespace() {
                let (k, v) = tok.split_once('=').expect("key=value token");
                match k {
                    "name" => name = v,
                    "level" => level = v.parse().expect("numeric level"),
                    "slen" => slen = v.parse().expect("numeric slen"),
                    "compressed" => compressed = Some(hex(v)),
                    _ => {}
                }
            }
            let compressed = compressed.expect("gzip vector has compressed bytes");
            let input = gzip_input(name).expect("canonical gzip input");
            assert_eq!(input.len(), slen, "gzip {name}: slen");
            assert_eq!(
                level, 6,
                "gzip {name}: the oracle level is gzip-6 (ci_level)"
            );
            // RFC-1950: the 2-byte zlib header (CMF 0x78 for the default
            // 32K window).
            assert_eq!(compressed[0], 0x78, "gzip {name}: zlib header");

            // Decode-identity (the interop contract): the C zlib stream
            // decodes with the Rust decoder to exactly the input.
            assert_eq!(
                gzip_decompress(&compressed, input.len()).expect("C zlib stream decodes"),
                input,
                "gzip {name}: C stream must decode to the exact input"
            );
            // And the Rust encoder's own stream round-trips at the same
            // level (the encoder side of the format contract).
            let block = gzip_compress(&input, level).expect("gzip compresses the canonical input");
            assert_eq!(
                gzip_decompress(&block, input.len()).expect("our block decodes"),
                input,
                "gzip {name}: our block must decode to the exact input"
            );
            vectors += 1;
        }
        assert!(vectors >= 3, "gzip golden has the three canonical vectors");
    }

    #[test]
    fn gzip_level0_stored_roundtrip() {
        // Level 0 emits stored blocks only: after the 2-byte zlib header the
        // first DEFLATE byte is BFINAL=1/BTYPE=00 (`0x01`), followed by
        // LEN/NLEN and the raw data.
        let data: Vec<u8> = (0..4096u16).map(|i| (i & 0xFF) as u8).collect();
        let block = gzip_compress(&data, 0).expect("compressible");
        assert_eq!(&block[2..7], [0x01, 0x00, 0x10, 0xFF, 0xEF]);
        assert_eq!(&block[7..7 + data.len()], &data[..]);
        let decoded = gzip_decompress(&block, data.len()).expect("stored round-trip");
        assert_eq!(decoded, data);
    }

    #[test]
    fn gzip_rejects_bad_adler() {
        let data = b"some compressible compressible data here";
        let mut block = gzip_compress(data, 6).expect("compressible");
        // Flip a trailer byte: the adler-32 no longer matches.
        *block.last_mut().expect("trailer present") ^= 0xFF;
        assert!(gzip_decompress(&block, data.len()).is_err());
    }

    #[test]
    fn gzip_rejects_bad_fcheck() {
        // `78 00`: the FCHECK checksum is wrong (`(0x78 << 8) % 31 != 0`).
        let mut block = hex("7800");
        block.extend_from_slice(&hex("cb48cdc9c957c8c0470200eb550d19"));
        assert!(gzip_decompress(&block, 34).is_err());
    }

    #[test]
    fn gzip_rejects_fdict() {
        // FDICT (FLG bit 6) set: a preset-dictionary stream, which is
        // unsupported. FLG = 0x40 | 0x1E, and (0x78 << 8 | 0x5E) % 31 == 0,
        // so the header checksum passes and the FDICT bit is what rejects it.
        let mut block = hex("785e");
        block.extend_from_slice(&hex("cb48cdc9c957c8c0470200eb550d19"));
        assert!(gzip_decompress(&block, 34).is_err());
    }

    #[test]
    fn gzip_accepts_fhcrc_header() {
        // FHCRC (FLG bit 5) set: a 2-byte header CRC follows the zlib header
        // and is skipped; the stream then decodes normally. Rebuilds the
        // reference dynamic vector with header `78 20` + a 2-byte CRC.
        let data = b"hello hello hello hello hello hello";
        let block = hex("78200000cb48cdc9c957c8c0470200eb550d19");
        let decoded = gzip_decompress(&block, data.len()).expect("FHCRC stream decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn gzip_compress_is_deterministic() {
        // The codec is fully deterministic: same input + level → same bytes.
        let data: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
        for level in [0, 1, 6, 9] {
            let a = gzip_compress(&data, level).expect("compressible");
            let b = gzip_compress(&data, level).expect("compressible");
            assert_eq!(a, b, "level {level} must be deterministic");
        }
    }

    #[test]
    fn gzip_roundtrip_multichunk_300kib() {
        // 300 KiB > 65535: both the stored and lazy-LZ77 paths must chunk
        // across multiple DEFLATE blocks and still round-trip exactly.
        let data: Vec<u8> = (0..300 * 1024).map(|i| (i % 97) as u8).collect();
        for level in [0, 6] {
            let block = gzip_compress(&data, level).expect("compressible");
            let decoded = gzip_decompress(&block, data.len()).expect("valid stream decodes");
            assert_eq!(decoded, data, "level {level} must round-trip exactly");
        }
    }

    #[test]
    fn gzip_roundtrip_is_byte_identical() {
        // The parity gate: decompressed data must be byte-for-byte identical
        // to the original (the compressed zlib frame bytes need not match
        // OpenZFS's C zlib).
        for len in [1usize, 2, 3, 128, 4096, 65536] {
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i % 251) as u8;
            }
            let block = gzip_compress(&data, 6).expect("compressible");
            let decoded = gzip_decompress(&block, data.len()).expect("valid stream decodes");
            assert_eq!(decoded, data, "decompressed data must be byte-identical");
        }
    }

    #[test]
    fn gzip_roundtrip_random_data() {
        // Low-redundancy data: must still round-trip exactly, even when it
        // does not compress below its original size.
        let mut data = vec![0u8; 4096];
        let mut state: u64 = 0x243f_6a88_85a3_08d3;
        for b in data.iter_mut() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        let block = gzip_compress(&data, 9).expect("compressible");
        let decoded = gzip_decompress(&block, data.len()).expect("valid stream decodes");
        assert_eq!(decoded, data);
    }

    #[test]
    fn gzip_compress_is_a_zlib_stream() {
        // The on-disk form is a zlib-format stream: the first byte's low 4 bits
        // are the CM (deflate = 8) and the 2-byte header satisfies the
        // `(CMF * 256 + FLG) % 31 == 0` check — so OpenZFS's `uncompress`
        // (and any zlib decoder) recognizes it.
        let data = b"hello hello hello hello hello hello";
        let block = gzip_compress(data, 6).expect("compressible");
        assert!(block.len() >= 2, "stream must hold the zlib header");
        let cmf = block[0];
        let flg = block[1];
        assert_eq!(cmf & 0x0F, 8, "CM must be deflate (8)");
        assert_eq!(
            (((cmf as u16) << 8) | flg as u16) % 31,
            0,
            "zlib header check must pass"
        );
    }

    #[test]
    fn gzip_empty_is_none() {
        assert!(gzip_compress(b"", 6).is_none());
    }

    #[test]
    fn gzip_rejects_corrupt_block() {
        let data = b"some compressible compressible data here";
        let good = gzip_compress(data, 6).expect("compressible");
        // A truncated stream is not a valid zlib block.
        assert!(gzip_decompress(&good[..4], data.len()).is_err());
        // Garbage is not a valid zlib block.
        assert!(gzip_decompress(&[0u8; 16], data.len()).is_err());
        // A wrong expected (logical) length: the stream must expand to exactly
        // `out_len`.
        assert!(gzip_decompress(&good, data.len() + 1).is_err());
    }

    #[test]
    fn gzip_level_variants_roundtrip() {
        // Different levels produce different (valid) zlib streams but identical
        // decompressed data — the level is a write-time tuning knob, not part
        // of the on-disk contract.
        let data: Vec<u8> = (0..8192u16).map(|i| (i % 31) as u8).collect();
        for level in [1, 6, 9] {
            let block = gzip_compress(&data, level).expect("compressible at any level");
            let decoded = gzip_decompress(&block, data.len()).expect("decodes at any level");
            assert_eq!(decoded, data, "level {level} must round-trip exactly");
        }
    }

    #[test]
    fn gzip_variant_level_mapping() {
        // The `ci_level` mapping: gzip-1..6 → levels 1..6, gzip-7..9 → 7..9.
        assert_eq!(ZioCompress::Gzip1.gzip_level(), Some(1));
        assert_eq!(ZioCompress::Gzip6.gzip_level(), Some(6));
        assert_eq!(ZioCompress::Gzip8.gzip_level(), Some(7));
        assert_eq!(ZioCompress::Gzip9.gzip_level(), Some(8));
        assert_eq!(ZioCompress::Gzip10.gzip_level(), Some(9));
        assert_eq!(ZioCompress::Zle.gzip_level(), None);
        assert_eq!(ZioCompress::Lz4.gzip_level(), None);
    }
}

// ─────────────────────────────────────────────────────────────────────
// no_std zstd tests (43-plan T4c gate: the `no_std` + `zstd` build must
// round-trip encode → decode and decode the header). The `mod tests` above
// is `std`-only (proptest and friends), so these plain-`core` tests are the
// zstd coverage in the kernel-style build. Run with:
//   `cargo test -p oxidefs-zfs --features no_std,zstd`
// ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "no_std", feature = "zstd"))]
mod no_std_tests {
    use super::*;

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
