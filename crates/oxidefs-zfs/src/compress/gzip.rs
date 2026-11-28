// SPDX-License-Identifier: MIT OR Apache-2.0
//! gzip codec (pure-Rust port of `module/zfs/gzip.c`, rule #10).

use super::*;
use alloc::boxed::Box;
use alloc::vec;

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
    // RFC-1950 / C `zlib` header gates (inflate.c `HEAD`): CM must be 8
    // (DEFLATE); the window is `CINFO + 8` bits and must be `<= 15` (i.e.
    // CINFO `<= 7`, 32 KiB max — C rejects CINFO `== 8`); and the
    // 2-byte header's checksum `(CMF * 256 + FLG) % 31` must be 0.
    if cmf & 0x0F != 8 || (cmf >> 4) > 7 || ((cmf << 8) + flg) % 31 != 0 {
        return Err(GzipError::Corrupt);
    }
    // Preset-dictionary flag (FLG bit 5, `0x20`): C `zlib` routes these
    // to the dictionary path — inflate.c `HEAD` checks `hold & 0x200`
    // *after* `DROPBITS(4)`, i.e. bit 5 of FLG — and returns
    // `Z_NEED_DICT`; OpenZFS never supplies a dictionary, so this is a
    // hard error (rule #10: recognized-and-rejected). The high bits
    // `0x40`/`0x80` are FCHECK filler / reserved — C `zlib` ignores them
    // and its own standard headers set them (`78 9C` default, `78 DA`
    // level 9): they must NOT be treated as flags (treating `0x40` as a
    // flag is exactly what refused every `compression=gzip-9` block).
    if flg & 0x20 != 0 {
        return Err(GzipError::Corrupt);
    }
    let pos = 2usize;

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
    // (M3: the 288-entry table is a `Vec`, not a value-local — see
    // `HuffmanTable` above.)
    let mut lit_sizes = vec![0u8; 288];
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
///
/// `symbols` lives on the heap (M3 blocker: a `[u16; 288]` value-local is
/// 576 B, and `gzip_decompress` carries up to eight of these in one frame —
/// 5,368 B total, past the kernel's 16 KiB task stack budget).
#[derive(Clone)]
struct HuffmanTable {
    counts: [u16; 16],
    symbols: Box<[u16]>,
    nsymbols: usize,
}

impl HuffmanTable {
    fn new() -> Self {
        Self {
            counts: [0u16; 16],
            symbols: Box::new([0u16; 288]),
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
