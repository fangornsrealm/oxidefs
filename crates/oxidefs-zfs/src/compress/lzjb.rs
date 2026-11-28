// SPDX-License-Identifier: MIT OR Apache-2.0
//! lzjb codec (pure-Rust port of `module/zfs/lzjb.c`, rule #10).

use super::*;
use alloc::vec;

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
    // seeds it with `kmem_zalloc`, i.e. all-zero pointers). Heap-allocated:
    // a 1024 × usize (8 KiB) stack array blew the 16 KiB kernel task-stack
    // budget (the C table is a kmalloc'd block); the index-only access
    // pattern makes the `Vec` source-compatible and behavior-identical.
    let mut lempel: Vec<usize> = vec![usize::MAX; LZJB_LEMPEL_SIZE];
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
