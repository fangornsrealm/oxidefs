// SPDX-License-Identifier: CDDL-1.0
//! Pure-Rust **BLAKE3** port (the salted "blake3" ZFS checksum, a keyed
//! BLAKE3 with 32-byte output).
//!
//! Faithful `no_std` port of the OpenZFS reference, using the **generic**
//! (portable, degree-4) implementation — the byte-exact reference that
//! `blake3_get_ops()` selects first:
//!
//! - `module/icp/algs/blake3/blake3.c` — the tree / chunk-state logic
//!   (`hasher_init_base`, `hasher_merge_cv_stack`, `hasher_push_cv`,
//!   `Blake3_InitKeyed`, `Blake3_Update`, `Blake3_Final`,
//!   `blake3_compress_subtree_wide`, `compress_subtree_to_parent_node`, …).
//! - `module/icp/algs/blake3/blake3_generic.c` — the compress core
//!   (`g`, `round_fn`, `compress_pre`, `compress_in_place`, `compress_xof`,
//!   `hash_one`, `hash_many`).
//! - `module/icp/algs/blake3/blake3_impl.h` — `BLAKE3_IV`,
//!   `BLAKE3_MSG_SCHEDULE`, the word/byte helpers, `round_down_to_power_of_2`,
//!   `popcnt`.
//!
//! The ZFS salt handling (`module/zfs/blake3_zfs.c`) is:
//!
//! ```text
//! Blake3_InitKeyed(ctx, salt)     // 32-byte key
//! Blake3_Update(ctx, data, len)
//! Blake3_Final(ctx, out)          // 32-byte digest
//! ```
//!
//! BLAKE3 is **little-endian**; all word loads/stores are plain LE.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// BLAKE3 constants (from `sys/blake3.h`).
const KEY_LEN: usize = 32;
const OUT_LEN: usize = 32;
const MAX_DEPTH: usize = 54;
const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;
const MAX_SIMD_DEGREE: usize = 4; // generic impl degree

/// Internal flags (the `enum blake3_flags` in `blake3.c`).
const CHUNK_START: u8 = 1 << 0;
const CHUNK_END: u8 = 1 << 1;
const PARENT: u8 = 1 << 2;
const ROOT: u8 = 1 << 3;
const KEYED_HASH: u8 = 1 << 4;

/// BLAKE3 IV (`BLAKE3_IV[8]`).
const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];

/// BLAKE3 message schedule (`BLAKE3_MSG_SCHEDULE[7][16]`).
const MSG_SCHEDULE: [[u8; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];

#[inline]
const fn rotr32(x: u32, n: u32) -> u32 {
    (x >> n) | (x << (32 - n))
}

#[inline]
fn load32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

#[inline]
fn store32(dst: &mut [u8], w: u32) {
    dst[..4].copy_from_slice(&w.to_le_bytes());
}

/// `g` — the BLAKE3 column/row mixing primitive (`blake3_generic.c`).
#[inline]
fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(x);
    state[d] = rotr32(state[d] ^ state[a], 16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = rotr32(state[b] ^ state[c], 12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(y);
    state[d] = rotr32(state[d] ^ state[a], 8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = rotr32(state[b] ^ state[c], 7);
}

/// `round_fn` — one BLAKE3 round (`blake3_generic.c`).
#[inline]
fn round_fn(state: &mut [u32; 16], msg: &[u32; 16], round: usize) {
    let schedule = &MSG_SCHEDULE[round];
    g(
        state,
        0,
        4,
        8,
        12,
        msg[schedule[0] as usize],
        msg[schedule[1] as usize],
    );
    g(
        state,
        1,
        5,
        9,
        13,
        msg[schedule[2] as usize],
        msg[schedule[3] as usize],
    );
    g(
        state,
        2,
        6,
        10,
        14,
        msg[schedule[4] as usize],
        msg[schedule[5] as usize],
    );
    g(
        state,
        3,
        7,
        11,
        15,
        msg[schedule[6] as usize],
        msg[schedule[7] as usize],
    );
    g(
        state,
        0,
        5,
        10,
        15,
        msg[schedule[8] as usize],
        msg[schedule[9] as usize],
    );
    g(
        state,
        1,
        6,
        11,
        12,
        msg[schedule[10] as usize],
        msg[schedule[11] as usize],
    );
    g(
        state,
        2,
        7,
        8,
        13,
        msg[schedule[12] as usize],
        msg[schedule[13] as usize],
    );
    g(
        state,
        3,
        4,
        9,
        14,
        msg[schedule[14] as usize],
        msg[schedule[15] as usize],
    );
}

/// `compress_pre` — set up the 16-word state and run 7 rounds
/// (`blake3_generic.c`).
fn compress_pre(
    state: &mut [u32; 16],
    cv: &[u32; 8],
    block: &[u8],
    block_len: u8,
    counter: u64,
    flags: u8,
) {
    let mut block_words = [0u32; 16];
    for i in 0..16 {
        block_words[i] = load32(&block[i * 4..i * 4 + 4]);
    }
    for i in 0..8 {
        state[i] = cv[i];
    }
    state[8] = IV[0];
    state[9] = IV[1];
    state[10] = IV[2];
    state[11] = IV[3];
    state[12] = counter as u32;
    state[13] = (counter >> 32) as u32;
    state[14] = block_len as u32;
    state[15] = flags as u32;
    for r in 0..7 {
        round_fn(state, &block_words, r);
    }
}

/// `blake3_compress_in_place_generic` — compress one block into the CV
/// (`blake3_generic.c`).
fn compress_in_place(cv: &mut [u32; 8], block: &[u8], block_len: u8, counter: u64, flags: u8) {
    let mut state = [0u32; 16];
    compress_pre(&mut state, cv, block, block_len, counter, flags);
    cv[0] = state[0] ^ state[8];
    cv[1] = state[1] ^ state[9];
    cv[2] = state[2] ^ state[10];
    cv[3] = state[3] ^ state[11];
    cv[4] = state[4] ^ state[12];
    cv[5] = state[5] ^ state[13];
    cv[6] = state[6] ^ state[14];
    cv[7] = state[7] ^ state[15];
}

/// `blake3_compress_xof_generic` — compress and produce a 64-byte (16-word)
/// XOF output (`blake3_generic.c`). Used for the root output.
fn compress_xof(
    cv: &[u32; 8],
    block: &[u8],
    block_len: u8,
    counter: u64,
    flags: u8,
    out: &mut [u8; 64],
) {
    let mut state = [0u32; 16];
    compress_pre(&mut state, cv, block, block_len, counter, flags);
    store32(&mut out[0..4], state[0] ^ state[8]);
    store32(&mut out[1 * 4..(1 + 1) * 4], state[1] ^ state[9]);
    store32(&mut out[2 * 4..(2 + 1) * 4], state[2] ^ state[10]);
    store32(&mut out[3 * 4..(3 + 1) * 4], state[3] ^ state[11]);
    store32(&mut out[4 * 4..(4 + 1) * 4], state[4] ^ state[12]);
    store32(&mut out[5 * 4..(5 + 1) * 4], state[5] ^ state[13]);
    store32(&mut out[6 * 4..(6 + 1) * 4], state[6] ^ state[14]);
    store32(&mut out[7 * 4..(7 + 1) * 4], state[7] ^ state[15]);
    store32(&mut out[8 * 4..(8 + 1) * 4], state[8] ^ cv[0]);
    store32(&mut out[9 * 4..(9 + 1) * 4], state[9] ^ cv[1]);
    store32(&mut out[10 * 4..(10 + 1) * 4], state[10] ^ cv[2]);
    store32(&mut out[11 * 4..(11 + 1) * 4], state[11] ^ cv[3]);
    store32(&mut out[12 * 4..(12 + 1) * 4], state[12] ^ cv[4]);
    store32(&mut out[13 * 4..(13 + 1) * 4], state[13] ^ cv[5]);
    store32(&mut out[14 * 4..(14 + 1) * 4], state[14] ^ cv[6]);
    store32(&mut out[15 * 4..(15 + 1) * 4], state[15] ^ cv[7]);
}

/// `highest_one` — index of the highest set bit (`blake3_impl.h`).
fn highest_one(x: u64) -> u32 {
    (64 - x.leading_zeros()) - 1
}

/// `popcnt` — count the number of 1 bits (`blake3_impl.h`).
fn popcnt(x: u64) -> u32 {
    x.count_ones()
}

/// `round_down_to_power_of_2` — largest power of 2 <= x (1 when x == 0)
/// (`blake3_impl.h`).
fn round_down_to_power_of_2(x: u64) -> u64 {
    1u64 << highest_one(x | 1)
}

/// `load_key_words` — little-endian 32-bit words of the key
/// (`blake3_impl.h`).
fn load_key_words(key: &[u8; KEY_LEN]) -> [u32; 8] {
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = load32(&key[i * 4..i * 4 + 4]);
    }
    out
}

/// `store_cv_words` — store 8 little-endian 32-bit words to 32 bytes
/// (`blake3_impl.h`).
fn store_cv_words(bytes_out: &mut [u8; 32], cv_words: &[u32; 8]) {
    for i in 0..8 {
        store32(&mut bytes_out[i * 4..i * 4 + 4], cv_words[i]);
    }
}

/// `blake3_chunk_state_t` (from `sys/blake3.h`).
#[derive(Clone, Copy)]
struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    buf: [u8; BLOCK_LEN],
    buf_len: u8,
    blocks_compressed: u8,
    flags: u8,
}

/// `BLAKE3_CTX` (from `sys/blake3.h`).
///
/// `cv_stack` is heap-boxed (M3 kernel-stack budget): the 55-CV array is
/// 1,760 B; as a `[u8; N]` field it rides on the stack of every frame that
/// materializes a `Blake3Ctx` (even `Box::new(ctx)` — the literal is built
/// in a stack temporary first). A `Box<[u8]>` allocates straight on the
/// heap, leaving the struct ~160 B. All `cv_stack` uses are index / slice /
/// `copy_from_slice` through `&mut Blake3Ctx`, which the box supports
/// unchanged.
#[derive(Clone)]
struct Blake3Ctx {
    key: [u32; 8],
    chunk: ChunkState,
    cv_stack_len: u8,
    cv_stack: Box<[u8]>,
}

/// `output_t` (internal, from `blake3.c`).
#[derive(Clone, Copy)]
struct Output {
    input_cv: [u32; 8],
    counter: u64,
    block: [u8; BLOCK_LEN],
    block_len: u8,
    flags: u8,
}

/// `chunk_state_init` (`blake3.c`).
fn chunk_state_init(ctx: &mut ChunkState, key: &[u32; 8], flags: u8) {
    ctx.cv = *key;
    ctx.chunk_counter = 0;
    ctx.buf = [0u8; BLOCK_LEN];
    ctx.buf_len = 0;
    ctx.blocks_compressed = 0;
    ctx.flags = flags;
}

/// `chunk_state_reset` (`blake3.c`).
fn chunk_state_reset(ctx: &mut ChunkState, key: &[u32; 8], chunk_counter: u64) {
    ctx.cv = *key;
    ctx.chunk_counter = chunk_counter;
    ctx.blocks_compressed = 0;
    ctx.buf = [0u8; BLOCK_LEN];
    ctx.buf_len = 0;
}

/// `chunk_state_len` (`blake3.c`).
fn chunk_state_len(ctx: &ChunkState) -> usize {
    BLOCK_LEN * (ctx.blocks_compressed as usize) + (ctx.buf_len as usize)
}

/// `chunk_state_fill_buf` (`blake3.c`).
fn chunk_state_fill_buf(ctx: &mut ChunkState, input: &[u8], input_len: usize) -> usize {
    let mut take = BLOCK_LEN - (ctx.buf_len as usize);
    if take > input_len {
        take = input_len;
    }
    ctx.buf[ctx.buf_len as usize..ctx.buf_len as usize + take].copy_from_slice(&input[..take]);
    ctx.buf_len += take as u8;
    take
}

/// `chunk_state_maybe_start_flag` (`blake3.c`).
fn chunk_state_maybe_start_flag(ctx: &ChunkState) -> u8 {
    if ctx.blocks_compressed == 0 {
        CHUNK_START
    } else {
        0
    }
}

/// `make_output` (`blake3.c`).
fn make_output(
    input_cv: &[u32; 8],
    block: &[u8; BLOCK_LEN],
    block_len: u8,
    counter: u64,
    flags: u8,
) -> Output {
    let mut block_copy = [0u8; BLOCK_LEN];
    block_copy.copy_from_slice(block);
    Output {
        input_cv: *input_cv,
        counter,
        block: block_copy,
        block_len,
        flags,
    }
}

/// `output_chaining_value` (`blake3.c`) — compress an output into a CV.
fn output_chaining_value(ctx_out: &Output, cv: &mut [u8; 32]) {
    let mut cv_words = ctx_out.input_cv;
    compress_in_place(
        &mut cv_words,
        &ctx_out.block,
        ctx_out.block_len,
        ctx_out.counter,
        ctx_out.flags,
    );
    store_cv_words(cv, &cv_words);
}

/// `output_root_bytes` (`blake3.c`) — produce the final (XOF) output.
fn output_root_bytes(ctx_out: &Output, seek: u64, out: &mut [u8], out_len: usize) {
    let mut output_block_counter = seek / 64;
    let mut offset_within_block = (seek % 64) as usize;
    let mut wide_buf = [0u8; 64];
    let mut out_pos = 0usize;
    let mut remaining = out_len;
    while remaining > 0 {
        compress_xof(
            &ctx_out.input_cv,
            &ctx_out.block,
            ctx_out.block_len,
            output_block_counter,
            ctx_out.flags | ROOT,
            &mut wide_buf,
        );
        let available_bytes = 64 - offset_within_block;
        let memcpy_len = remaining.min(available_bytes);
        out[out_pos..out_pos + memcpy_len]
            .copy_from_slice(&wide_buf[offset_within_block..offset_within_block + memcpy_len]);
        out_pos += memcpy_len;
        remaining -= memcpy_len;
        output_block_counter += 1;
        offset_within_block = 0;
    }
}

/// `chunk_state_update` (`blake3.c`).
fn chunk_state_update(ctx: &mut ChunkState, input: &[u8], mut input_len: usize) {
    let mut input = input;
    if ctx.buf_len > 0 {
        let take = chunk_state_fill_buf(ctx, input, input_len);
        input = &input[take..];
        input_len -= take;
        if input_len > 0 {
            let flags = ctx.flags | chunk_state_maybe_start_flag(ctx);
            compress_in_place(
                &mut ctx.cv,
                &ctx.buf,
                BLOCK_LEN as u8,
                ctx.chunk_counter,
                flags,
            );
            ctx.blocks_compressed += 1;
            ctx.buf_len = 0;
            ctx.buf = [0u8; BLOCK_LEN];
        }
    }
    while input_len > BLOCK_LEN {
        let flags = ctx.flags | chunk_state_maybe_start_flag(ctx);
        compress_in_place(
            &mut ctx.cv,
            &input[..BLOCK_LEN],
            BLOCK_LEN as u8,
            ctx.chunk_counter,
            flags,
        );
        ctx.blocks_compressed += 1;
        input = &input[BLOCK_LEN..];
        input_len -= BLOCK_LEN;
    }
    chunk_state_fill_buf(ctx, input, input_len);
}

/// `chunk_state_output` (`blake3.c`).
fn chunk_state_output(ctx: &ChunkState) -> Output {
    let block_flags = ctx.flags | chunk_state_maybe_start_flag(ctx) | CHUNK_END;
    make_output(
        &ctx.cv,
        &ctx.buf,
        ctx.buf_len,
        ctx.chunk_counter,
        block_flags,
    )
}

/// `parent_output` (`blake3.c`).
fn parent_output(block: &[u8; BLOCK_LEN], key: &[u32; 8], flags: u8) -> Output {
    make_output(key, block, BLOCK_LEN as u8, 0, flags | PARENT)
}

/// `left_len` (`blake3.c`).
fn left_len(content_len: usize) -> usize {
    let full_chunks = (content_len - 1) / CHUNK_LEN;
    (round_down_to_power_of_2(full_chunks as u64) as usize) * CHUNK_LEN
}

/// `hash_one_generic` (`blake3_generic.c`) — hash `blocks` blocks of one
/// chunk.
fn hash_one(
    input: &[u8],
    blocks: usize,
    key: &[u32; 8],
    counter: u64,
    flags: u8,
    flags_start: u8,
    flags_end: u8,
    out: &mut [u8; 32],
) {
    let mut cv = *key;
    let mut block_flags = flags | flags_start;
    let mut pos = 0usize;
    let mut b = blocks;
    while b > 0 {
        if b == 1 {
            block_flags |= flags_end;
        }
        compress_in_place(
            &mut cv,
            &input[pos..pos + BLOCK_LEN],
            BLOCK_LEN as u8,
            counter,
            block_flags,
        );
        pos += BLOCK_LEN;
        b -= 1;
        block_flags = flags;
    }
    store_cv_words(out, &cv);
}

/// `blake3_hash_many_generic` (`blake3_generic.c`) — hash `num_inputs` chunks
/// (each `blocks` blocks) sequentially.
fn hash_many(
    inputs: &[&[u8]],
    blocks: usize,
    key: &[u32; 8],
    counter: u64,
    increment_counter: bool,
    flags: u8,
    flags_start: u8,
    flags_end: u8,
    out: &mut [u8],
) {
    let mut pos = 0usize;
    for (i, input) in inputs.iter().enumerate() {
        let mut c = counter;
        if increment_counter {
            c = counter + i as u64;
        }
        let chunk_out = &mut out[pos * OUT_LEN..(pos + 1) * OUT_LEN];
        let mut out_buf = [0u8; 32];
        hash_one(
            input,
            blocks,
            key,
            c,
            flags,
            flags_start,
            flags_end,
            &mut out_buf,
        );
        chunk_out.copy_from_slice(&out_buf);
        pos += 1;
    }
}

/// `compress_chunks_parallel` (`blake3.c`) — hash whole chunks, writing their
/// CVs; returns the number of chunks hashed.
fn compress_chunks_parallel(
    input: &[u8],
    input_len: usize,
    key: &[u32; 8],
    chunk_counter: u64,
    flags: u8,
    out: &mut [u8],
) -> usize {
    let mut chunks: Vec<&[u8]> = Vec::new();
    let mut input_position = 0usize;
    while input_len - input_position >= CHUNK_LEN {
        chunks.push(&input[input_position..input_position + CHUNK_LEN]);
        input_position += CHUNK_LEN;
        let _ = &mut chunks;
    }
    let chunks_array_len = chunks.len();
    hash_many(
        &chunks,
        CHUNK_LEN / BLOCK_LEN,
        key,
        chunk_counter,
        true,
        flags,
        CHUNK_START,
        CHUNK_END,
        &mut out[..chunks_array_len * OUT_LEN],
    );
    // Hash the remaining partial chunk, if there is one.
    if input_len > input_position {
        let counter = chunk_counter + chunks_array_len as u64;
        let mut chunk_state = ChunkState {
            cv: [0u32; 8],
            chunk_counter: 0,
            buf: [0u8; BLOCK_LEN],
            buf_len: 0,
            blocks_compressed: 0,
            flags: 0,
        };
        chunk_state_init(&mut chunk_state, key, flags);
        chunk_state.chunk_counter = counter;
        chunk_state_update(
            &mut chunk_state,
            &input[input_position..],
            input_len - input_position,
        );
        let output = chunk_state_output(&chunk_state);
        let mut chunk_cv = [0u8; 32];
        output_chaining_value(&output, &mut chunk_cv);
        let off = chunks_array_len * OUT_LEN;
        out[off..off + OUT_LEN].copy_from_slice(&chunk_cv);
        return chunks_array_len + 1;
    } else {
        return chunks_array_len;
    }
}

/// `compress_parents_parallel` (`blake3.c`) — merge pairs of CVs into parent
/// CVs; returns the number of parents (plus a leftover child if odd).
fn compress_parents_parallel(
    child_cvs: &[u8],
    num_cvs: usize,
    key: &[u32; 8],
    flags: u8,
    out: &mut [u8],
) -> usize {
    let mut parents: Vec<([u8; 32], [u8; 32])> = Vec::new();
    let mut parents_array_len = 0usize;
    while num_cvs - (2 * parents_array_len) >= 2 {
        let left =
            &child_cvs[2 * parents_array_len * OUT_LEN..2 * parents_array_len * OUT_LEN + 32];
        let right = &child_cvs
            [(2 * parents_array_len + 1) * OUT_LEN..(2 * parents_array_len + 1) * OUT_LEN + 32];
        let mut pair = [0u8; 64];
        pair[..32].copy_from_slice(left);
        pair[32..].copy_from_slice(right);
        parents.push((left.try_into().unwrap(), right.try_into().unwrap()));
        let _ = pair;
        parents_array_len += 1;
    }
    // Build each parent (left || right, 64 bytes) into owned buffers,
    // then hash them (1 block each).
    let mut owned: Vec<Vec<u8>> = Vec::new();
    for (l, r) in &parents {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(l);
        buf.extend_from_slice(r);
        owned.push(buf);
    }
    let refs: Vec<&[u8]> = owned.iter().map(|v| v.as_slice()).collect();
    hash_many(
        &refs,
        1,
        key,
        0,
        false,
        flags | PARENT,
        0,
        0,
        &mut out[..parents_array_len * OUT_LEN],
    );
    // If there's an odd child left over, it becomes an output.
    if num_cvs > 2 * parents_array_len {
        let off = parents_array_len * OUT_LEN;
        let src = 2 * parents_array_len * OUT_LEN;
        out[off..off + OUT_LEN].copy_from_slice(&child_cvs[src..src + OUT_LEN]);
        return parents_array_len + 1;
    } else {
        return parents_array_len;
    }
}

/// `blake3_compress_subtree_wide` (`blake3.c`) — hash a subtree into an array
/// of CVs; returns the number of CVs.
fn blake3_compress_subtree_wide(
    input: &[u8],
    input_len: usize,
    key: &[u32; 8],
    chunk_counter: u64,
    flags: u8,
    out: &mut [u8],
) -> usize {
    if input_len <= MAX_SIMD_DEGREE * CHUNK_LEN {
        return compress_chunks_parallel(input, input_len, key, chunk_counter, flags, out);
    }
    let left_input_len = left_len(input_len);
    let right_input_len = input_len - left_input_len;
    let right_input = &input[left_input_len..];
    let right_chunk_counter = chunk_counter + (left_input_len / CHUNK_LEN) as u64;

    // Size the shared child-CV buffer like the C reference
    // (`cv_array[2 * MAX_SIMD_DEGREE_OR_2 * BLAKE3_OUT_LEN]`): each recursive
    // half needs room for up to `MAX_SIMD_DEGREE` CVs. `compress_chunks_parallel`
    // emits `input_len / CHUNK_LEN` of them, and the guard above caps that at
    // `MAX_SIMD_DEGREE`. A 2-CV buffer (the old `degree = 2`) overruns as soon
    // as a half spans >2 chunks (e.g. 4096 B = 4 chunks), panicking on the
    // write. Each half is given its own contiguous half of the shared buffer.
    let degree = MAX_SIMD_DEGREE;
    let mut cv_array_buf: Vec<u8> = vec![0u8; 2 * degree * OUT_LEN];

    let left_n = blake3_compress_subtree_wide(
        input,
        left_input_len,
        key,
        chunk_counter,
        flags,
        &mut cv_array_buf[..degree * OUT_LEN],
    );
    let right_n = blake3_compress_subtree_wide(
        right_input,
        right_input_len,
        key,
        right_chunk_counter,
        flags,
        &mut cv_array_buf[degree * OUT_LEN..2 * degree * OUT_LEN],
    );

    if left_n == 1 {
        out[..2 * OUT_LEN].copy_from_slice(&cv_array_buf[..2 * OUT_LEN]);
        return 2;
    }

    let num_cvs = left_n + right_n;
    // Merge into a single buffer for compress_parents_parallel.
    let merged: Vec<u8> = cv_array_buf[..num_cvs * OUT_LEN].to_vec();
    let mut parent_out: Vec<u8> = vec![0u8; (num_cvs / 2 + 1) * OUT_LEN];
    let n = compress_parents_parallel(
        &merged,
        num_cvs,
        key,
        flags,
        &mut parent_out[..(num_cvs / 2 + 1) * OUT_LEN],
    );
    out[..n * OUT_LEN].copy_from_slice(&parent_out[..n * OUT_LEN]);
    n
}

/// `compress_subtree_to_parent_node` (`blake3.c`) — hash a subtree and condense
/// to exactly 2 CVs.
fn compress_subtree_to_parent_node(
    input: &[u8],
    input_len: usize,
    key: &[u32; 8],
    chunk_counter: u64,
    flags: u8,
    out: &mut [u8; 2 * OUT_LEN],
) {
    // cv_array holds up to MAX_SIMD_DEGREE CVs (4 * 32 = 128 bytes).
    let mut cv_array: Vec<u8> = vec![0u8; MAX_SIMD_DEGREE * OUT_LEN];
    let num_cvs = blake3_compress_subtree_wide(
        input,
        input_len,
        key,
        chunk_counter,
        flags,
        &mut cv_array[..MAX_SIMD_DEGREE * OUT_LEN],
    );
    // out_array holds up to (num_cvs/2 + 1) CVs; num_cvs <= MAX_SIMD_DEGREE,
    // so (MAX_SIMD_DEGREE/2 + 1) * OUT_LEN = 3 * 32 = 96 bytes.
    let mut out_array: Vec<u8> = vec![0u8; (MAX_SIMD_DEGREE / 2 + 1) * OUT_LEN];
    let mut cur = num_cvs;
    let mut cur_buf: Vec<u8> = cv_array[..cur * OUT_LEN].to_vec();
    while cur > 2 {
        let n = compress_parents_parallel(
            &cur_buf,
            cur,
            key,
            flags,
            &mut out_array[..(cur / 2 + 1) * OUT_LEN],
        );
        cur_buf = out_array[..n * OUT_LEN].to_vec();
        cur = n;
    }
    out[..2 * OUT_LEN].copy_from_slice(&cur_buf[..2 * OUT_LEN]);
}

/// `hasher_merge_cv_stack` (`blake3.c`).
fn hasher_merge_cv_stack(ctx: &mut Blake3Ctx, total_len: u64) {
    let post_merge_stack_len = popcnt(total_len) as usize;
    while ctx.cv_stack_len as usize > post_merge_stack_len {
        let parent_node = &mut ctx.cv_stack[(ctx.cv_stack_len as usize - 2) * OUT_LEN
            ..(ctx.cv_stack_len as usize - 2) * OUT_LEN + 64];
        let block = {
            let mut b = [0u8; BLOCK_LEN];
            b.copy_from_slice(parent_node);
            b
        };
        let output = parent_output(&block, &ctx.key, ctx.chunk.flags);
        let mut new_cv = [0u8; 32];
        output_chaining_value(&output, &mut new_cv);
        let parent_node = &mut ctx.cv_stack[(ctx.cv_stack_len as usize - 2) * OUT_LEN
            ..(ctx.cv_stack_len as usize - 2) * OUT_LEN + 32];
        parent_node.copy_from_slice(&new_cv);
        ctx.cv_stack_len -= 1;
    }
}

/// `hasher_push_cv` (`blake3.c`).
fn hasher_push_cv(ctx: &mut Blake3Ctx, new_cv: &[u8], chunk_counter: u64) {
    hasher_merge_cv_stack(ctx, chunk_counter);
    let off = ctx.cv_stack_len as usize * OUT_LEN;
    ctx.cv_stack[off..off + 32].copy_from_slice(new_cv);
    ctx.cv_stack_len += 1;
}

/// `hasher_init_base` (`blake3.c`).
fn hasher_init_base(ctx: &mut Blake3Ctx, key: &[u32; 8], flags: u8) {
    ctx.key = *key;
    chunk_state_init(&mut ctx.chunk, key, flags);
    ctx.cv_stack_len = 0;
}

/// `Blake3_InitKeyed` (`blake3.c`).
fn blake3_init_keyed(ctx: &mut Blake3Ctx, key: &[u8; KEY_LEN]) {
    let key_words = load_key_words(key);
    hasher_init_base(ctx, &key_words, KEYED_HASH);
}

/// `Blake3_Update2` (`blake3.c`) — the core update logic.
fn blake3_update2(ctx: &mut Blake3Ctx, input: &[u8], mut input_len: usize) {
    if input_len == 0 {
        return;
    }
    let mut input_bytes: &[u8] = input;

    // Finish the current chunk first, if it has any partial bytes.
    if chunk_state_len(&ctx.chunk) > 0 {
        let mut take = CHUNK_LEN - chunk_state_len(&ctx.chunk);
        if take > input_len {
            take = input_len;
        }
        chunk_state_update(&mut ctx.chunk, input_bytes, take);
        input_bytes = &input_bytes[take..];
        input_len -= take;
        if input_len > 0 {
            let output = chunk_state_output(&ctx.chunk);
            let mut chunk_cv = [0u8; 32];
            output_chaining_value(&output, &mut chunk_cv);
            let cc = ctx.chunk.chunk_counter;
            hasher_push_cv(ctx, &chunk_cv, cc);
            chunk_state_reset(&mut ctx.chunk, &ctx.key, cc + 1);
        } else {
            return;
        }
    }

    // Hash the largest whole subtree we can, in a loop.
    while input_len > CHUNK_LEN {
        let mut subtree_len = round_down_to_power_of_2(input_len as u64) as usize;
        let count_so_far = ctx.chunk.chunk_counter * CHUNK_LEN as u64;
        while (((subtree_len - 1) as u64) & count_so_far) != 0 {
            subtree_len /= 2;
        }
        let subtree_chunks = subtree_len / CHUNK_LEN;
        if subtree_len <= CHUNK_LEN {
            let mut chunk_state = ChunkState {
                cv: [0u32; 8],
                chunk_counter: 0,
                buf: [0u8; BLOCK_LEN],
                buf_len: 0,
                blocks_compressed: 0,
                flags: 0,
            };
            chunk_state_init(&mut chunk_state, &ctx.key, ctx.chunk.flags);
            chunk_state.chunk_counter = ctx.chunk.chunk_counter;
            chunk_state_update(&mut chunk_state, input_bytes, subtree_len);
            let output = chunk_state_output(&chunk_state);
            let mut cv = [0u8; 32];
            output_chaining_value(&output, &mut cv);
            hasher_push_cv(ctx, &cv, chunk_state.chunk_counter);
        } else {
            let mut cv_pair = [0u8; 2 * OUT_LEN];
            compress_subtree_to_parent_node(
                input_bytes,
                subtree_len,
                &ctx.key,
                ctx.chunk.chunk_counter,
                ctx.chunk.flags,
                &mut cv_pair,
            );
            let cc = ctx.chunk.chunk_counter;
            hasher_push_cv(ctx, &cv_pair[..OUT_LEN], cc);
            hasher_push_cv(
                ctx,
                &cv_pair[OUT_LEN..2 * OUT_LEN],
                cc + (subtree_chunks / 2) as u64,
            );
        }
        ctx.chunk.chunk_counter += subtree_chunks as u64;
        input_bytes = &input_bytes[subtree_len..];
        input_len -= subtree_len;
    }

    // Add any remaining input to the chunk state and do a final merge.
    if input_len > 0 {
        chunk_state_update(&mut ctx.chunk, input_bytes, input_len);
        hasher_merge_cv_stack(ctx, ctx.chunk.chunk_counter);
    }
}

/// `Blake3_Update` (`blake3.c`) — feed data in 64 KiB blocks.
fn blake3_update(ctx: &mut Blake3Ctx, data: &[u8]) {
    let block_max = 1024 * 64;
    let mut done = 0usize;
    while done < data.len() {
        let block = (data.len() - done).min(block_max);
        blake3_update2(ctx, &data[done..done + block], block);
        done += block;
    }
}

/// `Blake3_FinalSeek` (`blake3.c`) — finalize and produce `out_len` bytes.
fn blake3_final_seek(ctx: &Blake3Ctx, seek: u64, out: &mut [u8], out_len: usize) {
    if out_len == 0 {
        return;
    }
    if ctx.cv_stack_len == 0 {
        let output = chunk_state_output(&ctx.chunk);
        output_root_bytes(&output, seek, out, out_len);
        return;
    }
    let mut output;
    let mut cvs_remaining;
    if chunk_state_len(&ctx.chunk) > 0 {
        cvs_remaining = ctx.cv_stack_len as usize;
        output = chunk_state_output(&ctx.chunk);
    } else {
        cvs_remaining = ctx.cv_stack_len as usize - 2;
        let block_off = cvs_remaining * 32;
        let block = {
            let mut b = [0u8; BLOCK_LEN];
            b[..32].copy_from_slice(&ctx.cv_stack[block_off..block_off + 32]);
            b[32..64].copy_from_slice(&ctx.cv_stack[block_off + 32..block_off + 64]);
            b
        };
        output = parent_output(&block, &ctx.key, ctx.chunk.flags);
    }
    while cvs_remaining > 0 {
        cvs_remaining -= 1;
        let mut parent_block = [0u8; BLOCK_LEN];
        parent_block[..32]
            .copy_from_slice(&ctx.cv_stack[cvs_remaining * 32..cvs_remaining * 32 + 32]);
        let mut new_cv = [0u8; 32];
        output_chaining_value(&output, &mut new_cv);
        parent_block[32..64].copy_from_slice(&new_cv);
        output = parent_output(&parent_block, &ctx.key, ctx.chunk.flags);
    }
    output_root_bytes(&output, seek, out, out_len);
}

/// Compute the **blake3** ZFS checksum: keyed BLAKE3, 32-byte output.
///
/// `salt` is the pool's 32-byte `zio_cksum_salt_t`; `data` is the block.
/// Byte-for-byte identical to the OpenZFS C reference
/// (`module/zfs/blake3_zfs.c` + `module/icp/algs/blake3/*`).
#[must_use]
pub fn blake3_compute(salt: &[u8; 32], data: &[u8]) -> [u8; 32] {
    // Heap-boxed (M3 kernel-stack budget): `Blake3Ctx` carries a 1,760 B
    // `cv_stack` — a by-value local in this frame would cost the whole pool
    // open / dispatch worst path ~2 KiB of stack (all helpers below already
    // take `&mut Blake3Ctx`, so the box is invisible to them). The CV array
    // itself allocates straight on the heap (`vec!` zero-fills the heap
    // buffer — no stack temporary).
    let mut ctx = Box::new(Blake3Ctx {
        key: [0u32; 8],
        chunk: ChunkState {
            cv: [0u32; 8],
            chunk_counter: 0,
            buf: [0u8; BLOCK_LEN],
            buf_len: 0,
            blocks_compressed: 0,
            flags: 0,
        },
        cv_stack_len: 0,
        cv_stack: vec![0u8; (MAX_DEPTH + 1) * OUT_LEN].into_boxed_slice(),
    });
    blake3_init_keyed(&mut ctx, salt);
    blake3_update(&mut ctx, data);
    let mut out = [0u8; 32];
    blake3_final_seek(&ctx, 0, &mut out, 32);
    out
}
