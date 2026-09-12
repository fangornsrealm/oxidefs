//! Pure-Rust **Edon-R 512** port (the salted "edonr" ZFS checksum).
//!
//! Faithful `no_std` port of the OpenZFS reference:
//! `module/icp/algs/edonr/edonr.c` (the compression core) together with the
//! ZFS salt handling from `module/zfs/edonr_zfs.c`:
//!
//! ```text
//! salt_block[0..64]   = EdonRHash(salt, 256)              // H(salt)
//! salt_block[64..128] = EdonRHash(salt_block, 512)        // H(H(salt))
//! ctx = EdonRInit(); EdonRUpdate(ctx, salt_block, 1024)   // MAC key
//! EdonRUpdate(ctx, data, data.len()*8)
//! digest = EdonRFinal(ctx);  return digest[0..32]
//! ```
//!
//! The reference is **little-endian native** (the `_ZFS_BIG_ENDIAN` branch is
//! never taken on our targets), so each block is read as 16 little-endian
//! 64-bit words, exactly like the C `#else` path of `Q512`.
//!
//! No `std`/`alloc` is used: block words are staged into a fixed `[u64; 32]`
//! buffer (the largest the last-part can hold), keeping the port `no_std`.

/// Edon-R 512 digest size in bytes (64 = `EdonR512_DIGEST_SIZE`).
const DIGEST_SIZE: usize = 64;
/// Edon-R 512 block size in bytes (128 = `EdonR512_BLOCK_SIZE`).
const BLOCK_SIZE: usize = 128;
/// Edon-R 512 block size in bits (1024 = `EdonR512_BLOCK_BITSIZE`).
const BLOCK_BITSIZE: u64 = 1024;
/// Number of 64-bit words in one block (16).
const BLOCK_WORDS: usize = 16;
/// Number of 64-bit words in the last-part (BLOCK_SIZE*2 bytes / 8 = 32).
const LAST_PART_WORDS: usize = 32;

/// The Edon-R 512 double-chaining state (the `EdonRState` / `p512` union in C).
#[derive(Clone, Copy)]
struct EdonRState {
    bits_processed: u64,
    unprocessed_bits: i32,
    /// The 16-word "double pipe" (`DoublePipe[16]`).
    pipe: [u64; 16],
    /// The 256-byte last-part buffer (`LastPart[2 * BLOCK_SIZE]`).
    last_part: [u8; 256],
}

impl EdonRState {
    const fn new() -> Self {
        Self {
            bits_processed: 0,
            unprocessed_bits: 0,
            pipe: [0u64; 16],
            last_part: [0u8; 256],
        }
    }
}

/// Edon-R 512 initial double-chaining pipe (`i512p2[16]`).
const I512P2: [u64; 16] = [
    0x8081828384858687,
    0x88898a8b8c8d8e8f,
    0x9091929394959697,
    0x98999a9b9c9d9e9f,
    0xa0a1a2a3a4a5a6a7,
    0xa8a9aaabacadaeaf,
    0xb0b1b2b3b4b5b6b7,
    0xb8b9babbbcbdbebf,
    0xc0c1c2c3c4c5c6c7,
    0xc8c9cacbcccdcecf,
    0xd0d1d2d3d4d5d6d7,
    0xd8d9dadbdcdddedf,
    0xe0e1e2e3e4e5e6e7,
    0xe8e9eaebecedeeef,
    0xf0f1f2f3f4f5f6f7,
    0xf8f9fafbfcfdfeff,
];

#[inline]
const fn rotl64(x: u64, n: u32) -> u64 {
    (x << n) | (x >> (64 - n))
}

/// `LS1_512` quasigroup e-transformation (the C macro, little-endian native).
#[inline]
fn ls1_512(x0: u64, x1: u64, x2: u64, x3: u64, x4: u64, x5: u64, x6: u64, x7: u64) -> [u64; 8] {
    let z1 = x0.wrapping_add(x4);
    let z2 = x1.wrapping_add(x7);
    let z5 = z1.wrapping_add(z2);
    let s0 = 0xaaaaaaaaaaaaaaaau64.wrapping_add(z5).wrapping_add(x2);
    let s1 = rotl64(z5.wrapping_add(x3), 5);
    let s2 = rotl64(z5.wrapping_add(x6), 15);
    let z3 = x2.wrapping_add(x3);
    let z1z3x5 = z1.wrapping_add(z3).wrapping_add(x5);
    let z4 = x5.wrapping_add(x6);
    let z2z4x0 = z2.wrapping_add(z4).wrapping_add(x0);
    let z6 = z3.wrapping_add(z4);
    let s5 = rotl64(z1z3x5, 40);
    let s6 = rotl64(z2z4x0, 50);
    let s3 = rotl64(z6.wrapping_add(x7), 22);
    let s4 = rotl64(z6.wrapping_add(x1), 31);
    let s7 = rotl64(z6.wrapping_add(x4), 59);
    [s0, s1, s2, s3, s4, s5, s6, s7]
}

/// `LS2_512` quasigroup e-transformation (the C macro, little-endian native).
#[inline]
fn ls2_512(y0: u64, y1: u64, y2: u64, y3: u64, y4: u64, y5: u64, y6: u64, y7: u64) -> [u64; 8] {
    let z1 = y0.wrapping_add(y1);
    let z2 = y2.wrapping_add(y5);
    let z6 = z1.wrapping_add(z2);
    let t0 = (!0xaaaaaaaaaaaaaaaau64).wrapping_add(z6).wrapping_add(y7);
    let t2 = rotl64(z6.wrapping_add(y3), 19);
    let z3 = y3.wrapping_add(y4);
    let z5 = z1.wrapping_add(z3);
    let t1 = rotl64(z5.wrapping_add(y6), 10);
    let t4 = rotl64(z5.wrapping_add(y5), 36);
    let z4 = y6.wrapping_add(y7);
    let z8 = z3.wrapping_add(z4);
    let t3 = rotl64(z8.wrapping_add(y2), 29);
    let t7 = rotl64(z8.wrapping_add(y0), 55);
    let z7 = z2.wrapping_add(z4);
    let t5 = rotl64(z7.wrapping_add(y4), 44);
    let t6 = rotl64(z7.wrapping_add(y1), 48);
    [t0, t1, t2, t3, t4, t5, t6, t7]
}

/// `QEF_512` quasigroup f-transformation (the C macro).
#[inline]
fn qef_512(s: [u64; 8], t: [u64; 8]) -> [u64; 8] {
    let z1 = s[0] ^ s[4];
    let z5 = t[0] ^ t[1];
    let z8 = t[6] ^ t[7];
    let r0 = (z1 ^ s[1]).wrapping_add(z5 ^ t[5]);
    let r1 = (z1 ^ s[7]).wrapping_add(t[2] ^ z8);
    let z3 = s[2] ^ s[3];
    let r7 = (z3 ^ s[5]).wrapping_add(t[4] ^ z8);
    let z7 = t[3] ^ t[4];
    let r3 = (z3 ^ s[4]).wrapping_add(t[0] ^ z7);
    let z4 = s[5] ^ s[6];
    let r5 = (s[3] ^ z4).wrapping_add(z7 ^ t[6]);
    let z6 = t[2] ^ t[5];
    let r6 = (s[2] ^ z4).wrapping_add(z6 ^ t[7]);
    let z2 = s[1] ^ s[7];
    let r4 = (s[0] ^ z2).wrapping_add(t[1] ^ z6);
    let r2 = (z2 ^ s[6]).wrapping_add(z5 ^ t[3]);
    [r0, r1, r2, r3, r4, r5, r6, r7]
}

/// `Q512` — compress `bitlen` bits from the `words` array (little-endian
/// 64-bit words) into the double pipe `p`, returning the number of bits
/// processed. Direct port of the little-endian `Q512` in `edonr.c`.
fn q512(bitlen: u64, data: &[u8], p: &mut [u64; 16]) -> u64 {
    let mut processed = 0u64;
    let mut base = 0usize;
    while (bitlen - processed) >= BLOCK_BITSIZE {
        // The 16 little-endian words of this block (read from the byte buffer).
        // `base` is the block index in **words**; the byte offset of word `$i`
        // within the block stream is therefore `(base + $i) * 8`.
        macro_rules! w {
            ($i:expr) => {
                u64::from_le_bytes([
                    data[(base + $i) * 8],
                    data[(base + $i) * 8 + 1],
                    data[(base + $i) * 8 + 2],
                    data[(base + $i) * 8 + 3],
                    data[(base + $i) * 8 + 4],
                    data[(base + $i) * 8 + 5],
                    data[(base + $i) * 8 + 6],
                    data[(base + $i) * 8 + 7],
                ])
            };
        }
        let d0 = w!(0);
        let d1 = w!(1);
        let d2 = w!(2);
        let d3 = w!(3);
        let d4 = w!(4);
        let d5 = w!(5);
        let d6 = w!(6);
        let d7 = w!(7);
        let d8 = w!(8);
        let d9 = w!(9);
        let d10 = w!(10);
        let d11 = w!(11);
        let d12 = w!(12);
        let d13 = w!(13);
        let d14 = w!(14);
        let d15 = w!(15);

        let mut p0 = [0u64; 8];
        let mut q0 = [0u64; 8];

        // First row of quasigroup e-transformations.
        let s = ls1_512(d15, d14, d13, d12, d11, d10, d9, d8);
        let t = ls2_512(d0, d1, d2, d3, d4, d5, d6, d7);
        p0 = qef_512(s, t);

        let s = ls1_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        let t = ls2_512(d8, d9, d10, d11, d12, d13, d14, d15);
        q0 = qef_512(s, t);

        // Second row of quasigroup e-transformations.
        let s = ls1_512(p[8], p[9], p[10], p[11], p[12], p[13], p[14], p[15]);
        let t = ls2_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        p0 = qef_512(s, t);

        let s = ls1_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        let t = ls2_512(q0[0], q0[1], q0[2], q0[3], q0[4], q0[5], q0[6], q0[7]);
        q0 = qef_512(s, t);

        // Third row of quasigroup e-transformations.
        let s = ls1_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        let t = ls2_512(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
        p0 = qef_512(s, t);

        let s = ls1_512(q0[0], q0[1], q0[2], q0[3], q0[4], q0[5], q0[6], q0[7]);
        let t = ls2_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        q0 = qef_512(s, t);

        // Fourth row of quasigroup e-transformations.
        let s = ls1_512(d7, d6, d5, d4, d3, d2, d1, d0);
        let t = ls2_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        p0 = qef_512(s, t);

        let s = ls1_512(p0[0], p0[1], p0[2], p0[3], p0[4], p0[5], p0[6], p0[7]);
        let t = ls2_512(q0[0], q0[1], q0[2], q0[3], q0[4], q0[5], q0[6], q0[7]);
        q0 = qef_512(s, t);

        // Edon-R tweak on the original SHA-3 Edon-R submission.
        p[0] ^= d8 ^ p0[0];
        p[1] ^= d9 ^ p0[1];
        p[2] ^= d10 ^ p0[2];
        p[3] ^= d11 ^ p0[3];
        p[4] ^= d12 ^ p0[4];
        p[5] ^= d13 ^ p0[5];
        p[6] ^= d14 ^ p0[6];
        p[7] ^= d15 ^ p0[7];
        p[8] ^= d0 ^ q0[0];
        p[9] ^= d1 ^ q0[1];
        p[10] ^= d2 ^ q0[2];
        p[11] ^= d3 ^ q0[3];
        p[12] ^= d4 ^ q0[4];
        p[13] ^= d5 ^ q0[5];
        p[14] ^= d6 ^ q0[6];
        p[15] ^= d7 ^ q0[7];

        processed += BLOCK_BITSIZE;
        base += BLOCK_WORDS;
    }
    processed
}

/// `EdonRInit` — initialise the state (zero counters, seed the pipe).
fn edonr_init(state: &mut EdonRState) {
    state.bits_processed = 0;
    state.unprocessed_bits = 0;
    state.pipe = I512P2;
    state.last_part = [0u8; 256];
}

/// Stage the first `n_bytes` of a little-endian byte buffer into a `[u64; N]`
/// word buffer (padded with zero words). `N` must be >= `n_bytes / 8`.
fn stage_words<'a>(bytes: &'a [u8], n_bytes: usize, out: &mut [u64; LAST_PART_WORDS]) {
    let mut i = 0;
    while i + 8 <= n_bytes && i < bytes.len() {
        out[i / 8] = u64::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        i += 8;
    }
    let full = (n_bytes / 8).min(LAST_PART_WORDS);
    let mut j = full;
    while j < LAST_PART_WORDS {
        out[j] = 0;
        j += 1;
    }
}

/// `EdonRUpdate` — feed `databitlen` bits of `data` into the state.
///
/// Direct port of the little-endian path in `edonr.c`.
fn edonr_update(state: &mut EdonRState, data: &[u8], databitlen_in: u64) {
    let mut databitlen = databitlen_in;
    let mut data_bytes: &[u8] = data;

    if state.unprocessed_bits > 0 {
        // LastBytes = databitlen / 8
        let last_bytes = (databitlen >> 3) as usize;
        let off = (state.unprocessed_bits >> 3) as usize;
        state.last_part[off..off + last_bytes].copy_from_slice(&data_bytes[..last_bytes]);
        state.unprocessed_bits += databitlen as i32;
        databitlen = state.unprocessed_bits as u64;

        // Q512 over the whole last-part (databitlen bits).
        let bits = q512(databitlen, &state.last_part, &mut state.pipe);
        state.bits_processed += bits;
        databitlen -= bits;
        state.unprocessed_bits = databitlen as i32;
        if databitlen > 0 {
            let rem_bytes = ceil_bytes(databitlen);
            // Remaining bytes sit after the consumed region.
            let src = (bits >> 6) as usize;
            state.last_part.copy_within(src..src + rem_bytes, 0);
        }
        return;
    }

    // Fresh update: process directly from the input bytes.
    let bits = q512(databitlen, data_bytes, &mut state.pipe);
    state.bits_processed += bits;
    databitlen -= bits;
    state.unprocessed_bits = databitlen as i32;
    if databitlen > 0 {
        let rem_bytes = ceil_bytes(databitlen);
        let src = (bits >> 6) as usize;
        state.last_part[..rem_bytes].copy_from_slice(&data_bytes[src..src + rem_bytes]);
    }
}

/// `EdonRFinal` — finalise and produce the 64-byte digest (little-endian).
fn edonr_final(state: &mut EdonRState) -> [u8; DIGEST_SIZE] {
    let num_bits = state.bits_processed + state.unprocessed_bits as u64;
    let last_byte = (state.unprocessed_bits >> 3) as usize;
    let pad_one_position = (7 - (state.unprocessed_bits & 0x07)) as usize;
    // Zero the bits below the pad position, then set the single "1" bit at
    // the pad position (SHA-3/Keccak-style padding, matching the C reference).
    let mask = if pad_one_position + 1 >= 8 {
        0u8
    } else {
        0xffu8 << (pad_one_position + 1)
    };
    state.last_part[last_byte] = (state.last_part[last_byte] & mask) ^ (0x01u8 << pad_one_position);

    if state.unprocessed_bits < 960 {
        // Zero the tail of the final block so no stale bytes leak into the
        // digest (C: `memset(LastPart+LastByte+1, 0, BLOCK_SIZE-LastByte-9)`).
        let end = BLOCK_SIZE - 8; // last zeroed index is `end - 1` (before word 15)
        for i in (last_byte + 1)..end {
            state.last_part[i] = 0;
        }
        // Set the length word (word 15) and compress one block.
        state.last_part[120..128].copy_from_slice(&num_bits.to_le_bytes());
        let bits = q512((BLOCK_SIZE as u64) * 8, &state.last_part, &mut state.pipe);
        state.bits_processed += bits;
    } else {
        // Zero the tail of the final block (C: `memset(LastPart+LastByte+1, 0,
        // BLOCK_SIZE*2-LastByte-9)`).
        let end = BLOCK_SIZE * 2 - 8; // last zeroed index is `end - 1` (before word 31)
        for i in (last_byte + 1)..end {
            state.last_part[i] = 0;
        }
        // Set the length word (word 31) and compress two blocks.
        state.last_part[248..256].copy_from_slice(&num_bits.to_le_bytes());
        let bits = q512((BLOCK_SIZE as u64) * 16, &state.last_part, &mut state.pipe);
        state.bits_processed += bits;
    }

    // digest = DoublePipe[8..16] (64 bytes, little-endian).
    let mut digest = [0u8; DIGEST_SIZE];
    for i in 0..8 {
        digest[i * 8..i * 8 + 8].copy_from_slice(&state.pipe[8 + i].to_le_bytes());
    }
    digest
}

/// `EdonRHash` — one-shot hash (Init + Update + Final).
pub fn edonr_hash(data: &[u8], databitlen: u64) -> [u8; DIGEST_SIZE] {
    let mut state = EdonRState::new();
    edonr_init(&mut state);
    edonr_update(&mut state, data, databitlen);
    edonr_final(&mut state)
}

/// Ceil(databitlen / 8) as the C `LastBytes` macro computes it.
fn ceil_bytes(databitlen: u64) -> usize {
    // ((~(((-(databitlen as i32)) >> 3) & 0x03ff)) + 1) & 0x03ff
    let neg = -(databitlen as i32);
    ((!(neg >> 3) & 0x03ff) + 1) as usize & 0x03ff
}

#[cfg(test)]
pub struct HsaltDebug {
    pub num_bits: u64,
    pub last_byte: usize,
    pub pad: usize,
    pub block: [u8; 128],
    pub pipe_pre: [u64; 16],
    pub pipe_post: [u64; 16],
    pub digest: [u8; 64],
}

#[cfg(test)]
pub fn hsalt_debug(salt: &[u8; 32]) -> HsaltDebug {
    let mut st = EdonRState::new();
    edonr_init(&mut st);
    edonr_update(&mut st, salt, 256);
    let num_bits = st.bits_processed + st.unprocessed_bits as u64;
    let last_byte = (st.unprocessed_bits >> 3) as usize;
    let pad = (7 - (st.unprocessed_bits & 0x07)) as usize;
    // Apply the Final block construction manually (idempotent) to capture it.
    let mask = if pad + 1 >= 8 {
        0u8
    } else {
        0xffu8 << (pad + 1)
    };
    st.last_part[last_byte] = (st.last_part[last_byte] & mask) ^ (0x01u8 << pad);
    for i in (last_byte + 1)..(BLOCK_SIZE - 8) {
        st.last_part[i] = 0;
    }
    st.last_part[120..128].copy_from_slice(&num_bits.to_le_bytes());
    let block = st.last_part[..128].try_into().unwrap();
    let pipe_pre = st.pipe;
    let _ = q512(1024, &st.last_part, &mut st.pipe);
    let pipe_post = st.pipe;
    // Digest from a clean run (the value the tests actually use).
    let digest = edonr_hash(salt, 256);
    HsaltDebug {
        num_bits,
        last_byte,
        pad,
        block,
        pipe_pre,
        pipe_post,
        digest,
    }
}

#[cfg(test)]
pub struct Mac127Debug {
    pub unprocessed: i32,
    pub num_bits: u64,
    pub last_byte: usize,
    pub pad: usize,
    pub dblblk: [u8; 256],
    pub pipe_pre: [u64; 16],
    pub pipe_post: [u64; 16],
    pub digest: [u8; 32],
}

#[cfg(test)]
pub fn mac127_debug(salt: &[u8; 32], data127: &[u8]) -> Mac127Debug {
    let h_salt = edonr_hash(salt, 256);
    let mut sb = [0u8; 128];
    sb[..64].copy_from_slice(&h_salt);
    let h_h_salt = edonr_hash(&sb[..64], 512);
    sb[64..128].copy_from_slice(&h_h_salt);
    let mut st = EdonRState::new();
    edonr_init(&mut st);
    edonr_update(&mut st, &sb, 1024);
    edonr_update(&mut st, data127, (data127.len() as u64) * 8);
    let unprocessed = st.unprocessed_bits;
    let num_bits = st.bits_processed + unprocessed as u64;
    let last_byte = (unprocessed >> 3) as usize;
    let pad = (7 - (unprocessed & 0x07)) as usize;
    let mask = if pad + 1 >= 8 {
        0u8
    } else {
        0xffu8 << (pad + 1)
    };
    st.last_part[last_byte] = (st.last_part[last_byte] & mask) ^ (0x01u8 << pad);
    for i in (last_byte + 1)..(BLOCK_SIZE * 2 - 8) {
        st.last_part[i] = 0;
    }
    st.last_part[248..256].copy_from_slice(&num_bits.to_le_bytes());
    let dblblk = st.last_part;
    let pipe_pre = st.pipe;
    let _ = q512(2048, &st.last_part, &mut st.pipe);
    let pipe_post = st.pipe;
    let digest = edonr_compute(salt, data127);
    Mac127Debug {
        unprocessed,
        num_bits,
        last_byte,
        pad,
        dblblk,
        pipe_pre,
        pipe_post,
        digest,
    }
}

#[cfg(test)]
pub struct Q512Blocks {
    pub both: [u64; 16],
    pub block1: [u64; 16],
    pub block2: [u64; 16],
    pub block2pre: [u64; 16],
}

#[cfg(test)]
pub fn q512_blocks_debug(data127: &[u8]) -> Q512Blocks {
    let mut blk = [0u8; 256];
    blk[..127].copy_from_slice(&data127[..127]);
    blk[127] = 0x80;
    blk[248..256].copy_from_slice(&2040u64.to_le_bytes());
    let p: [u64; 16] = [
        0xeb031caca5ea231e,
        0x8fc4ca36df863068,
        0xe57341d1e589075b,
        0xa4bf9f3a3423f9d9,
        0x332dd6d16a6d1f56,
        0x1abb0fe586017de4,
        0xe398bc02473f2e0a,
        0xae0c94e60175e51f,
        0xbdf5ecdb46ac8105,
        0xface68bbe5ab85ec,
        0x11bd635a05ecb0cd,
        0x2befa295818c24bf,
        0x5ac632c4eeeafa47,
        0xb6c4e76e72575891,
        0x2896904478ccfb75,
        0x7d8956a7e5fbc9c6,
    ];
    let mut both = p;
    let _ = q512(2048, &blk, &mut both);
    let mut block1 = p;
    let _ = q512(1024, &blk, &mut block1);
    let mut block2 = block1;
    let _ = q512(1024, &blk[128..], &mut block2);
    let mut block2pre = p;
    let _ = q512(1024, &blk[128..], &mut block2pre);
    Q512Blocks {
        both,
        block1,
        block2,
        block2pre,
    }
}

/// Compute the **edonr** ZFS checksum: salted Edon-R 512, first 32 bytes.
///
/// `salt` is the pool's 32-byte `zio_cksum_salt_t`; `data` is the block.
/// Byte-for-byte identical to the OpenZFS C reference (`module/zfs/edonr_zfs.c`
/// + `module/icp/algs/edonr/edonr.c`).
#[must_use]
pub fn edonr_compute(salt: &[u8; 32], data: &[u8]) -> [u8; 32] {
    // salt_block[0..64]   = H(salt)
    let h_salt = edonr_hash(salt, (salt.len() as u64) * 8);
    let mut salt_block = [0u8; 128];
    salt_block[..64].copy_from_slice(&h_salt);
    // salt_block[64..128] = H(H(salt))   (EDONR_MODE = 512 bits = 64 bytes)
    let h_h_salt = edonr_hash(&salt_block[..64], 512);
    salt_block[64..128].copy_from_slice(&h_h_salt);

    // Feed the salt block as the MAC key, then the data, then finalise.
    let mut state = EdonRState::new();
    edonr_init(&mut state);
    edonr_update(&mut state, &salt_block, (salt_block.len() as u64) * 8);
    edonr_update(&mut state, data, (data.len() as u64) * 8);
    let digest = edonr_final(&mut state);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}
