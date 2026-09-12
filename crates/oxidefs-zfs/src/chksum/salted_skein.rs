//! Pure-Rust **Skein-512** port (the salted "skein" ZFS checksum, a
//! Skein-512/256 MAC keyed by the pool salt).
//!
//! Faithful `no_std` port of the OpenZFS reference:
//! `module/icp/algs/skein/skein.c` (InitExt / Update / Final),
//! `module/icp/algs/skein/skein_block.c` (`Skein_512_Process_Block`),
//! `module/icp/algs/skein/skein_iv.c` (the `SKEIN_512_IV_256` precomputed IV),
//! plus the `skein_impl.h` / `skein_port.h` tweak/type definitions.
//!
//! The ZFS salt handling (`module/zfs/skein_zfs.c`) is:
//!
//! ```text
//! Skein_512_InitExt(ctx, 256, 0, salt, 32)   // 256-bit hash, no tree, salt key
//! Skein_512_Update(ctx, data, len)
//! Skein_512_Final(ctx, out)                   // 32-byte digest
//! ```
//!
//! Skein is **natively little-endian**; on our (little-endian) targets
//! `SKEIN_NEED_SWAP == 0`, so `Skein_Swap64` is the identity and
//! `Get64/Put64_LSB_First` are plain copies (the C `#else` path).

/// Number of 64-bit state words for Skein-512 (8).
const STATE_WORDS: usize = 8;
/// Number of bytes in a Skein-512 block (64 = 8 words).
const BLOCK_BYTES: usize = 64;
/// Total Skein-512 rounds (72).
const ROUNDS_TOTAL: usize = 72;
/// Rounds per 8-round "section" (72 / 8 = 9).
const RCNT: usize = ROUNDS_TOTAL / 8;

/// `SKEIN_MK_64(hi32, lo32)`.
const fn mk64(hi: u32, lo: u32) -> u64 {
    (lo as u64) | ((hi as u64) << 32)
}

/// `SKEIN_SCHEMA_VER = SKEIN_MK_64(1, 0x33414853)`.
const SCHEMA_VER: u64 = mk64(1, 0x33414853);
/// `SKEIN_KS_PARITY = SKEIN_MK_64(0x1BD11BDA, 0xA9FC1A22)`.
const KS_PARITY: u64 = mk64(0x1BD11BDA, 0xA9FC1A22);
/// `SKEIN_CFG_STR_LEN = 32` (bytes).
const CFG_STR_LEN: usize = 32;

/// Tweak word T[1] block-type / flag bits.
const T1_FLAG_FIRST: u64 = 1u64 << 62;
const T1_FLAG_FINAL: u64 = 1u64 << 63;
const T1_BLK_TYPE_KEY: u64 = 0u64 << 56;
const T1_BLK_TYPE_CFG: u64 = 4u64 << 56;
const T1_BLK_TYPE_MSG: u64 = 48u64 << 56;
const T1_BLK_TYPE_OUT: u64 = 63u64 << 56;
const T1_BLK_TYPE_CFG_FINAL: u64 = T1_BLK_TYPE_CFG | T1_FLAG_FINAL;
const T1_BLK_TYPE_OUT_FINAL: u64 = T1_BLK_TYPE_OUT | T1_FLAG_FINAL;

/// The precomputed Skein-512 IV for a 256-bit hash (`SKEIN_512_IV_256`).
const IV_512_256: [u64; 8] = [
    mk64(0xCCD044A1, 0x2FDB3E13),
    mk64(0xE8359030, 0x1A79A9EB),
    mk64(0x55AEA061, 0x4F816E6F),
    mk64(0x2A2767A4, 0xAE9B94DB),
    mk64(0xEC06025E, 0x74DD7683),
    mk64(0xE7A436CD, 0xC4746251),
    mk64(0xC36FBAF9, 0x393AD185),
    mk64(0x3EEDBA18, 0x33EDFC13),
];

/// Skein-512 round rotation constants (`R_512_*` in `skein_impl.h`).
const R_512_0: [u32; 4] = [46, 36, 19, 37];
const R_512_1: [u32; 4] = [33, 27, 14, 42];
const R_512_2: [u32; 4] = [17, 49, 36, 39];
const R_512_3: [u32; 4] = [44, 9, 54, 56];
const R_512_4: [u32; 4] = [39, 30, 34, 24];
const R_512_5: [u32; 4] = [13, 50, 10, 17];
const R_512_6: [u32; 4] = [25, 29, 39, 43];
const R_512_7: [u32; 4] = [8, 35, 56, 22];

/// The Skein-512 context (`Skein_512_Ctxt_t`).
#[derive(Clone, Copy)]
struct Skein512 {
    /// `h.hashBitLen` — output hash bit count.
    hash_bit_len: u64,
    /// `h.bCnt` — current byte count in buffer `b[]`.
    b_cnt: u64,
    /// `h.T[0]` / `h.T[1]` — tweak words (T0 = byte count, T1 = flags/type).
    t0: u64,
    t1: u64,
    /// `X[8]` — chaining variables.
    x: [u64; 8],
    /// `b[64]` — partial-block buffer.
    b: [u8; 64],
}

#[inline]
const fn rotl64(x: u64, n: u32) -> u64 {
    (x << n) | (x >> (64 - n))
}

/// `Skein_Get64_LSB_First` (little-endian → plain LE load).
#[inline]
fn get64(bytes: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        bytes[i * 8], bytes[i * 8 + 1], bytes[i * 8 + 2], bytes[i * 8 + 3],
        bytes[i * 8 + 4], bytes[i * 8 + 5], bytes[i * 8 + 6], bytes[i * 8 + 7],
    ])
}

/// `Skein_Put64_LSB_First` (little-endian → plain LE store), `n` bytes.
#[inline]
fn put64(dst: &mut [u8], src: &[u64], n: usize) {
    for i in 0..(n / 8).min(src.len()) {
        dst[i * 8..i * 8 + 8].copy_from_slice(&src[i].to_le_bytes());
    }
}

/// `Skein_Start_New_Type` — set T0=0, T1 = FIRST | type, bCnt=0.
#[inline]
fn start_new_type(ctx: &mut Skein512, t1: u64) {
    ctx.t0 = 0;
    ctx.t1 = T1_FLAG_FIRST | t1;
    ctx.b_cnt = 0;
}

/// `Skein_512_Process_Block` — process one 512-bit block (the fully-unrolled
/// `SKEIN_UNROLL_512 == 0` reference, `skein_block.c`).
///
/// `byte_cnt_add` is the number of message bytes this block represents (used
/// to update `T[0]`, the byte counter).
fn process_block(ctx: &mut Skein512, blk: &[u8], byte_cnt_add: u64) {
    // Precompute the key schedule (the 8 chaining words + parity).
    let ks: [u64; 9] = {
        let mut k = [0u64; 9];
        for i in 0..8 {
            k[i] = ctx.x[i];
        }
        k[8] = k[0] ^ k[1] ^ k[2] ^ k[3] ^ k[4] ^ k[5] ^ k[6] ^ k[7] ^ KS_PARITY;
        k
    };
    // Tweak: T[2] = T[0] ^ T[1]; byte counter is advanced first.
    let mut t0 = ctx.t0.wrapping_add(byte_cnt_add);
    let t1 = ctx.t1;
    let ts: [u64; 3] = [t0, t1, t0 ^ t1];

    // Little-endian load of the 8 block words.
    let mut w = [0u64; 8];
    for i in 0..8 {
        w[i] = get64(blk, i);
    }

    // First full key injection.
    let mut x0 = w[0].wrapping_add(ks[0]);
    let mut x1 = w[1].wrapping_add(ks[1]);
    let mut x2 = w[2].wrapping_add(ks[2]);
    let mut x3 = w[3].wrapping_add(ks[3]);
    let mut x4 = w[4].wrapping_add(ks[4]);
    let mut x5 = w[5].wrapping_add(ks[5]).wrapping_add(ts[0]);
    let mut x6 = w[6].wrapping_add(ks[6]).wrapping_add(ts[1]);
    let mut x7 = w[7].wrapping_add(ks[7]);

    macro_rules! round512 {
        ($p0:expr, $p1:expr, $p2:expr, $p3:expr, $p4:expr, $p5:expr, $p6:expr, $p7:expr, $rot:expr) => {
            let a = $p0; let b = $p1; let c = $p2; let d = $p3;
            let e = $p4; let f = $p5; let g = $p6; let h = $p7;
            let (r0, r1, r2, r3) = ($rot[0], $rot[1], $rot[2], $rot[3]);
            let a1 = a.wrapping_add(b); let b1 = rotl64(b, r0) ^ a1;
            let c1 = c.wrapping_add(d); let d1 = rotl64(d, r1) ^ c1;
            let e1 = e.wrapping_add(f); let f1 = rotl64(f, r2) ^ e1;
            let g1 = g.wrapping_add(h); let h1 = rotl64(h, r3) ^ g1;
            $p0 = a1; $p1 = b1; $p2 = c1; $p3 = d1; $p4 = e1; $p5 = f1; $p6 = g1; $p7 = h1;
        };
    }
    macro_rules! inject {
        ($r:expr) => {
            let r = $r;
            x0 = x0.wrapping_add(ks[(r + 1) % 9]);
            x1 = x1.wrapping_add(ks[(r + 2) % 9]);
            x2 = x2.wrapping_add(ks[(r + 3) % 9]);
            x3 = x3.wrapping_add(ks[(r + 4) % 9]);
            x4 = x4.wrapping_add(ks[(r + 5) % 9]);
            x5 = x5.wrapping_add(ks[(r + 6) % 9]).wrapping_add(ts[(r + 1) % 3]);
            x6 = x6.wrapping_add(ks[(r + 7) % 9]).wrapping_add(ts[(r + 2) % 3]);
            x7 = x7.wrapping_add(ks[(r + 8) % 9]).wrapping_add(r as u64 + 1);
        };
    }
    macro_rules! eight_rounds {
        ($r:expr) => {
            round512!(x0, x1, x2, x3, x4, x5, x6, x7, R_512_0);
            round512!(x2, x1, x4, x7, x6, x5, x0, x3, R_512_1);
            round512!(x4, x1, x6, x3, x0, x5, x2, x7, R_512_2);
            round512!(x6, x1, x0, x7, x2, x5, x4, x3, R_512_3);
            inject!(2 * $r);
            round512!(x0, x1, x2, x3, x4, x5, x6, x7, R_512_4);
            round512!(x2, x1, x4, x7, x6, x5, x0, x3, R_512_5);
            round512!(x4, x1, x6, x3, x0, x5, x2, x7, R_512_6);
            round512!(x6, x1, x0, x7, x2, x5, x4, x3, R_512_7);
            inject!(2 * $r + 1);
        };
    }

    for r in 0..RCNT {
        eight_rounds!(r);
    }

    // Final "feedforward" xor, update chaining vars.
    ctx.x[0] = x0 ^ w[0];
    ctx.x[1] = x1 ^ w[1];
    ctx.x[2] = x2 ^ w[2];
    ctx.x[3] = x3 ^ w[3];
    ctx.x[4] = x4 ^ w[4];
    ctx.x[5] = x5 ^ w[5];
    ctx.x[6] = x6 ^ w[6];
    ctx.x[7] = x7 ^ w[7];
    // Clear the FIRST flag after the first block.
    ctx.t0 = t0;
    ctx.t1 = t1 & !T1_FLAG_FIRST;
}

/// `Skein_512_Final_Pad` — pad the final block, process it, output state
/// (used by InitExt to derive the key IV).
fn final_pad(ctx: &mut Skein512) -> [u8; 64] {
    ctx.t1 |= T1_FLAG_FINAL;
    if (ctx.b_cnt as usize) < BLOCK_BYTES {
        for i in (ctx.b_cnt as usize)..BLOCK_BYTES {
            ctx.b[i] = 0;
        }
    }
    let b = ctx.b;
    process_block(ctx, &b, ctx.b_cnt);
    let mut out = [0u8; 64];
    put64(&mut out, &ctx.x, 64);
    out
}

/// `Skein_512_Update` — process the input bytes (skein.c).
fn update(ctx: &mut Skein512, msg: &[u8], mut msg_byte_cnt: usize) {
    let mut msg = msg;
    // Process full blocks, if any.
    if msg_byte_cnt + ctx.b_cnt as usize > BLOCK_BYTES {
        if ctx.b_cnt > 0 {
            let n = BLOCK_BYTES - ctx.b_cnt as usize;
            if n > 0 {
                ctx.b[ctx.b_cnt as usize..ctx.b_cnt as usize + n].copy_from_slice(&msg[..n]);
                msg_byte_cnt -= n;
                msg = &msg[n..];
                ctx.b_cnt += n as u64;
            }
            let b = ctx.b;
            process_block(ctx, &b, BLOCK_BYTES as u64);
            ctx.b_cnt = 0;
        }
        if msg_byte_cnt > BLOCK_BYTES {
            let n = (msg_byte_cnt - 1) / BLOCK_BYTES;
            for _ in 0..n {
                process_block(ctx, msg, BLOCK_BYTES as u64);
                msg = &msg[BLOCK_BYTES..];
            }
            msg_byte_cnt -= n * BLOCK_BYTES;
        }
        ctx.b_cnt = 0;
    }
    // Copy any remaining source message data bytes into b[].
    if msg_byte_cnt > 0 {
        ctx.b[ctx.b_cnt as usize..ctx.b_cnt as usize + msg_byte_cnt].copy_from_slice(&msg[..msg_byte_cnt]);
        ctx.b_cnt += msg_byte_cnt as u64;
    }
}

/// `Skein_512_Final` — finalize and output the hash (skein.c).
fn skein_final(ctx: &mut Skein512, hash_val: &mut [u8]) {
    ctx.t1 |= T1_FLAG_FINAL;
    if (ctx.b_cnt as usize) < BLOCK_BYTES {
        for i in (ctx.b_cnt as usize)..BLOCK_BYTES {
            ctx.b[i] = 0;
        }
    }
    let b = ctx.b;
    process_block(ctx, &b, ctx.b_cnt);

    let byte_cnt = (ctx.hash_bit_len + 7) >> 3;

    // Run Threefish in "counter mode" to generate output.
    let mut b = [0u8; 64];
    let x_saved = ctx.x;
    let mut i: u64 = 0;
    while (i * BLOCK_BYTES as u64) < byte_cnt {
        // Build the counter block (i as a little-endian u64).
        let mut cb = [0u8; 64];
        cb[..8].copy_from_slice(&i.to_le_bytes());
        b = cb;
        start_new_type(ctx, T1_BLK_TYPE_OUT_FINAL);
        process_block(ctx, &b, 8);
        let n = (byte_cnt - i * BLOCK_BYTES as u64).min(BLOCK_BYTES as u64) as usize;
        let off = (i * BLOCK_BYTES as u64) as usize;
        let mut out = [0u8; 64];
        put64(&mut out, &ctx.x, n);
        hash_val[off..off + n].copy_from_slice(&out[..n]);
        ctx.x = x_saved;
        i += 1;
    }
}

/// `Skein_512_InitExt` — init for a MAC (skein.c). `key` is the salt.
fn init_ext(ctx: &mut Skein512, hash_bit_len: u64, tree_info: u64, key: &[u8]) {
    // Reset.
    ctx.hash_bit_len = 0;
    ctx.b_cnt = 0;
    ctx.t0 = 0;
    ctx.t1 = 0;
    ctx.x = [0u64; 8];
    ctx.b = [0u8; 64];

    // Compute the initial chaining values ctx->X[] based on the key.
    if key.is_empty() {
        ctx.x = [0u64; 8];
    } else {
        // Do a mini-Init right here: hash the key with a 512-bit output.
        ctx.hash_bit_len = 512;
        start_new_type(ctx, T1_BLK_TYPE_KEY);
        ctx.x = [0u64; 8];
        update(ctx, key, key.len());
        // Put result into a cfg buffer, copy over into ctx->X[].
        let key_bytes = final_pad(ctx);
        for i in 0..8 {
            ctx.x[i] = get64(&key_bytes, i);
        }
    }

    // Build/process the config block, type == CONFIG | FINAL.
    ctx.hash_bit_len = hash_bit_len;
    start_new_type(ctx, T1_BLK_TYPE_CFG_FINAL);

    let mut cfg = [0u8; 64];
    // cfg.w[0] = SCHEMA_VER; cfg.w[1] = hashBitLen; cfg.w[2] = treeInfo;
    cfg[0..8].copy_from_slice(&SCHEMA_VER.to_le_bytes());
    cfg[8..16].copy_from_slice(&hash_bit_len.to_le_bytes());
    cfg[16..24].copy_from_slice(&tree_info.to_le_bytes());
    process_block(ctx, &cfg, CFG_STR_LEN as u64);

    // Set up to process the data message portion.
    ctx.b_cnt = 0;
    start_new_type(ctx, T1_BLK_TYPE_MSG);
}

/// Compute the **skein** ZFS checksum: Skein-512/256 MAC keyed by `salt`.
///
/// `salt` is the pool's 32-byte `zio_cksum_salt_t`; `data` is the block.
/// Byte-for-byte identical to the OpenZFS C reference (`module/zfs/skein_zfs.c`
/// + `module/icp/algs/skein/*`).
#[must_use]
pub fn skein_compute(salt: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut ctx = Skein512 {
        hash_bit_len: 0,
        b_cnt: 0,
        t0: 0,
        t1: 0,
        x: [0u64; 8],
        b: [0u8; 64],
    };
    init_ext(&mut ctx, 256, 0, salt);
    update(&mut ctx, data, data.len());
    let mut out = [0u8; 32];
    skein_final(&mut ctx, &mut out);
    out
}
