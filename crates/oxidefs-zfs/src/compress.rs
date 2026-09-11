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
//!   the `zstd-pure-rs` crate — an **opt-in, std-only** `zstd` feature (see
//!   below). When the feature is off, `zstd` stays recognized-and-rejected.
//! - **gzip is implemented** (rule #10) behind the same transform slot, via
//!   the flate2 `rust_backend` (miniz_oxide) — an **opt-in, std-only** `gzip`
//!   feature. When the feature is off, `gzip` stays recognized-and-rejected.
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
//!   `ci_level` column (`gzip-1..9` → levels `1..9`). Parity is the standard
//!   zlib frame format + decompressed-data identity.
//!
//! ## The `zstd` / `gzip` features (std-only backends)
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
    /// **implemented** in this crate (rule #10): `Off` is a no-op; `Lz4` is
    /// backed by the `lz4_flex` `no_std` crate; `Zle` and `Lzjb` are
    /// self-contained pure-Rust ports (no `std` dependency, so they are
    /// implemented in every build, including `no_std`); `Zstd` is implemented
    /// only when the opt-in `zstd` feature is enabled (the `zstd-pure-rs`
    /// backend is std-only and never enters the `no_std` build); and the nine
    /// `Gzip*` levels are implemented only when the opt-in `gzip` feature is
    /// enabled (flate2's `rust_backend` is std-only and never enters the
    /// `no_std` build). Every other value is recognized but rejected, never
    /// silently misread.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        match self {
            ZioCompress::Off | ZioCompress::Lz4 | ZioCompress::Zle | ZioCompress::Lzjb => true,
            #[cfg(feature = "zstd")]
            ZioCompress::Zstd => true,
            #[cfg(feature = "gzip")]
            ZioCompress::Gzip1
            | ZioCompress::Gzip2
            | ZioCompress::Gzip3
            | ZioCompress::Gzip4
            | ZioCompress::Gzip5
            | ZioCompress::Gzip6
            | ZioCompress::Gzip8
            | ZioCompress::Gzip9
            | ZioCompress::Gzip10 => true,
            _ => false,
        }
    }

    /// The zlib compression level (`1..=9`) this option requests, for the
    /// `Gzip*` options (the `ci_level` column of the `zio_compress` table in
    /// `module/zfs/zio_compress.c`: `gzip-1`..`gzip-9` → levels `1`..`9`).
    ///
    /// Returns `None` for every non-gzip option. Available only when the `gzip`
    /// feature is enabled (flate2 is the backend).
    #[must_use]
    #[cfg(feature = "gzip")]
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
// gzip (implemented behind the opt-in, std-only `gzip` feature, rule #10)
// ─────────────────────────────────────────────────────────────────────────────

/// Errors from [`gzip_decompress`] — a corrupt on-disk gzip block
/// (OpenZFS `zfs_gzip_decompress_buf` → `EIO`).
#[cfg(feature = "gzip")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GzipError {
    /// The block is not a valid zlib-format stream, or it does not expand to
    /// exactly the expected logical size.
    Corrupt,
}

#[cfg(feature = "gzip")]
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
/// The result is a **zlib-format** stream — the exact `zlib::compress2`
/// output (`zfs_gzip_compress_buf`, `module/zfs/gzip.c`; the kernel path is
/// `z_compress_level`, a copy of `compress2`): a 2-byte zlib header, the
/// DEFLATE data, and a 4-byte adler-32 trailer. This is the standard zlib
/// format, so it is OpenZFS-interoperable. The *compressed bytes* are not
/// guaranteed to match OpenZFS's C zlib byte-for-byte (different
/// implementation / level tuning); the parity gate is the standard zlib frame
/// format + decompressed-data identity.
///
/// Returns `None` if `data` is empty or the compressor refuses; the caller
/// then stores the data uncompressed (mirroring the C `bufsiz == 0` / error
/// path). Available only when the `gzip` feature is enabled (flate2 is
/// std-only).
#[must_use]
#[cfg(feature = "gzip")]
pub fn gzip_compress(data: &[u8], level: u8) -> Option<Vec<u8>> {
    use flate2::{Compress, Compression, FlushCompress};

    if data.is_empty() {
        return None;
    }
    // zlib's maximum compressed-size bound, plus the 2-byte header and the
    // 4-byte adler-32 trailer (with margin).
    let cap = data.len() + (data.len() >> 5) + (data.len() >> 12) + 128;
    let mut block = vec![0u8; cap];
    let mut c = Compress::new(Compression::new(level as u32), true);
    match c.compress(data, &mut block, FlushCompress::Finish) {
        Ok(flate2::Status::Ok | flate2::Status::StreamEnd) => {
            let n = c.total_out() as usize;
            block.truncate(n);
            Some(block)
        }
        _ => None,
    }
}

/// Decompress an on-disk gzip block (a zlib-format stream) into exactly
/// `out_len` bytes (the logical block size).
///
/// Mirrors `zfs_gzip_decompress_buf` (`module/zfs/gzip.c`) via the flate2
/// `rust_backend` (rule #10): the zlib stream (2-byte header + DEFLATE +
/// adler-32) must expand to **exactly** `out_len` bytes and be a complete,
/// checksum-valid stream; anything else is a corrupt block
/// ([`GzipError::Corrupt`] → `EIO` on the I/O path). The decompressed output
/// is byte-for-byte identical to the original data (guaranteed by the adler-32
/// and the exact-size check, and pinned by the tests). Available only when the
/// `gzip` feature is enabled.
#[must_use]
#[cfg(feature = "gzip")]
pub fn gzip_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, GzipError> {
    use flate2::{Decompress, FlushDecompress, Status};

    if out_len == 0 || block.is_empty() {
        return Err(GzipError::Corrupt);
    }
    let mut out = vec![0u8; out_len];
    let mut d = Decompress::new(true);
    match d.decompress(block, &mut out, FlushDecompress::Finish) {
        Ok(status)
            if (status == Status::Ok || status == Status::StreamEnd)
                && d.total_out() as usize == out_len =>
        {
            Ok(out)
        }
        _ => Err(GzipError::Corrupt),
    }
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
        // `gzip` is implemented only under the opt-in, std-only `gzip` feature
        // (flate2 links `std`); in the `no_std` / default build it stays
        // recognized-and-rejected.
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
        #[cfg(feature = "gzip")]
        {
            for v in gzip_variants {
                assert!(v.is_implemented(), "{} must be implemented", v.name());
            }
        }
        #[cfg(not(feature = "gzip"))]
        {
            for v in gzip_variants {
                assert!(!v.is_implemented(), "{} must be rejected", v.name());
            }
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

    // ── gzip (flate2 `rust_backend`, opt-in std-only `gzip` feature) ──

    #[test]
    #[cfg(feature = "gzip")]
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
    #[cfg(feature = "gzip")]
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
    #[cfg(feature = "gzip")]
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
    #[cfg(feature = "gzip")]
    fn gzip_empty_is_none() {
        assert!(gzip_compress(b"", 6).is_none());
    }

    #[test]
    #[cfg(feature = "gzip")]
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
    #[cfg(feature = "gzip")]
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
    #[cfg(feature = "gzip")]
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
