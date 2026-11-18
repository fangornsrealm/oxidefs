// SPDX-License-Identifier: MIT OR Apache-2.0
//! zle codec (pure-Rust port of `module/zfs/zle.c`, rule #10).

use super::*;
use alloc::vec;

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
