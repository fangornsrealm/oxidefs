// SPDX-License-Identifier: MIT OR Apache-2.0
//! lz4 codec (C `zfs_lz4_compress_buf` + the `lz4_flex` `no_std` crate, rule #10).

use alloc::vec;
use super::*;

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
