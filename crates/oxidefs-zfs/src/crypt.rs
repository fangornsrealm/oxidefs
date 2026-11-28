//! # Encryption: the option surface + AES-GCM
//!
//! This module ports the `enum zio_encrypt` option surface from
//! `include/sys/fs/zfs.h` and the crypto constants from
//! `include/sys/zio_crypt.h`. Per the layer rules (rules #6, #8, #10):
//!
//! - The **full option surface** is known and recognized (every `enum
//!   zio_encrypt` value is representable and decodable from the raw C value).
//! - **AES-128/192/256-GCM is implemented** (rule #10) behind the transform
//!   slot, via the `aes-gcm` `no_std` crate. OpenZFS runs AES-GCM with a
//!   **12-byte IV** and a **16-byte postfix MAC**, which matches the `aes-gcm`
//!   ciphers (`U12` nonce, `U16` tag) exactly — byte-compatible in both
//!   directions (rule #4). AES-192 uses the `aes-gcm` *generic* `AesGcm`
//!   struct with `aes::Aes192` (24-byte key) — the `Aes128Gcm` / `Aes256Gcm`
//!   aliases are merely `AesGcm<Aes128/Aes256, U12>`.
//! - **AES-CCM (128/192/256) is implemented** (rule #10) as an in-crate
//!   NIST SP 800-38C / RFC 3610 block-structure core over the `aes` crate's
//!   AES block ciphers (the `aes-ccm` `no_std` crate is fixed to a 13-byte
//!   nonce and does not match OpenZFS's 12-byte nonce, rule #4). OpenZFS
//!   runs CCM with a **12-byte nonce** (`q = 3`), a 32-byte AAD and a
//!   **16-byte postfix MAC** — the same on-disk layout as GCM. The core is
//!   byte-pinned against the RFC 3610 §8 published vector; the no-AAD axis
//!   is cross-checked against OpenSSL EVP CCM (`tests/oracle/ccm_golden.c`
//!   — this local OpenSSL build's EVP-CCM *AAD* path silently drops the
//!   AAD, so it is never used as an oracle for AAD-bound vectors).
//! - **Key derivation** (HKDF-SHA512, HMAC-SHA512) is provided via the
//!   `hkdf` + `hmac` + `sha2` `no_std` crates, mirroring OpenZFS
//!   `hkdf_sha512` / `SUN_CKM_SHA512_HMAC`.
//! - **Key wrapping** ([`wrap_key`] / [`unwrap_key`]) ports OpenZFS
//!   `zio_crypt_key_wrap` / `zio_crypt_key_unwrap` (`module/zfs/zio_crypt.c`):
//!   the master + HMAC key data encrypted under the wrapping key with a
//!   12-byte IV, a 16-byte postfix MAC, and the
//!   `LE_64(guid) ‖ [LE_64(crypt) ‖] LE_64(version)` AAD. Pinned against
//!   `tests/oracle/hkdf_keywrap_golden.c` (90-register §3.7).
//!
//! ## On-disk cipher layout (AES-GCM)
//!
//! `zio_do_crypt_uio` (`module/os/linux/zfs/zio_crypt.c`) runs AES-GCM with:
//!
//! - **IV**   = `ZIO_DATA_IV_LEN` = 12 bytes (the per-block random IV, or the
//!   HMAC-SHA512-derived IV/salt for dedup blocks);
//! - **AAD**  = the `blkptr_auth_buf_t` (`blk_prop` portable mask + the
//!   16-byte `blk_cksum` MAC + 8 reserved bytes = 32 bytes);
//! - **MAC**  = `ZIO_DATA_MAC_LEN` = 16 bytes, appended as the **last** iovec
//!   of the cipher (postfix).
//!
//! The on-disk cipher is therefore `ciphertext || mac`. Decrypt verifies the
//! tag; a mismatch maps to `E_BADCKSUM` (OpenZFS `CRYPTO_INVALID_MAC` →
//! `ECKSUM`).

use core::fmt;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use aes::cipher::{
    consts::{U1, U16},
    inout::InOut,
    Block, BlockBackend, BlockClosure, BlockEncrypt, BlockSizeUser, KeyInit, ParBlocksSizeUser,
};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha512;

/// AES-192-GCM — the `aes-gcm` **generic** cipher over `aes::Aes192`
/// (24-byte key), `U12` nonce, `U16` tag: interface-identical to the
/// `Aes128Gcm` / `Aes256Gcm` aliases (which are just
/// `AesGcm<Aes128/Aes256, U12>`). `no_std`-safe.
// ─────────────────────────────────────────────────────────────────────
// Constants (`include/sys/zio_crypt.h`, `include/sys/fs/zfs.h`)
// ─────────────────────────────────────────────────────────────────────

/// `ZIO_DATA_IV_LEN` — the per-block IV length, in bytes (12).
pub const ZIO_DATA_IV_LEN: usize = 12;
/// `ZIO_DATA_SALT_LEN` — the HKDF salt length, in bytes (8).
pub const ZIO_DATA_SALT_LEN: usize = 8;
/// `ZIO_DATA_MAC_LEN` — the AES-GCM/CCM authentication tag length, in bytes (16).
pub const ZIO_DATA_MAC_LEN: usize = 16;
/// `MASTER_KEY_MAX_LEN` — the master key buffer length, in bytes (32).
pub const MASTER_KEY_MAX_LEN: usize = 32;
/// `SHA512_HMAC_KEYLEN` — the HMAC key length, in bytes (64).
pub const SHA512_HMAC_KEYLEN: usize = 64;
/// `WRAPPING_KEY_LEN` — the key-wrapping key length, in bytes (32).
pub const WRAPPING_KEY_LEN: usize = 32;
/// `WRAPPING_IV_LEN` — the key-wrapping IV length, in bytes.
pub const WRAPPING_IV_LEN: usize = ZIO_DATA_IV_LEN;
/// `WRAPPING_MAC_LEN` — the key-wrapping MAC length, in bytes.
pub const WRAPPING_MAC_LEN: usize = ZIO_DATA_MAC_LEN;
/// `ZIO_CRYPT_KEY_CURRENT_VERSION` — the on-disk key format version.
pub const ZIO_CRYPT_KEY_CURRENT_VERSION: u64 = 1;

/// `zio_crypt_type_t` (`include/sys/zio_crypt.h`) — the cipher *mode*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioCryptType {
    /// `ZC_TYPE_NONE` — no cipher (inherit / on / off).
    None = 0,
    /// `ZC_TYPE_CCM` — AES-CCM (implemented, in-crate SP 800-38C core).
    Ccm = 1,
    /// `ZC_TYPE_GCM` — AES-GCM (implemented).
    Gcm = 2,
}

impl ZioCryptType {
    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value.
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => ZioCryptType::None,
            1 => ZioCryptType::Ccm,
            2 => ZioCryptType::Gcm,
            _ => return None,
        })
    }

    /// The OpenZFS name for this cipher type.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioCryptType::None => "none",
            ZioCryptType::Ccm => "ccm",
            ZioCryptType::Gcm => "gcm",
        }
    }
}

/// `enum zio_encrypt` (`include/sys/fs/zfs.h`), exact C values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioCrypt {
    /// Inherit the encryption from the parent (resolution marker).
    Inherit = 0,
    /// Encryption "on" (resolved to [`ZIO_CRYPT_ON_VALUE`]).
    On = 1,
    /// Encryption "off" (no encryption / identity).
    Off = 2,
    /// **AES-128-CCM (implemented — in-crate SP 800-38C core over `aes`,
    /// rule #10).**
    Aes128Ccm = 3,
    /// **AES-192-CCM (implemented — in-crate SP 800-38C core over `aes`,
    /// rule #10).**
    Aes192Ccm = 4,
    /// **AES-256-CCM (implemented — in-crate SP 800-38C core over `aes`,
    /// rule #10).**
    Aes256Ccm = 5,
    /// **AES-128-GCM (implemented — `aes-gcm` `no_std` crate, rule #10).**
    Aes128Gcm = 6,
    /// **AES-192-GCM (implemented — `aes-gcm` `no_std` crate, rule #10;**
    /// `AesGcm<aes::Aes192, U12>`, 24-byte key).
    Aes192Gcm = 7,
    /// **AES-256-GCM (implemented — `aes-gcm` `no_std` crate, rule #10; the
    /// pool default).**
    Aes256Gcm = 8,
    /// Sentinel: the number of real encryption values (not selectable).
    Functions = 9,
}

impl ZioCrypt {
    /// The number of real encryption values (the C `ZIO_CRYPT_FUNCTIONS`).
    pub const FUNCTIONS: u8 = ZioCrypt::Functions as u8;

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
            0 => ZioCrypt::Inherit,
            1 => ZioCrypt::On,
            2 => ZioCrypt::Off,
            3 => ZioCrypt::Aes128Ccm,
            4 => ZioCrypt::Aes192Ccm,
            5 => ZioCrypt::Aes256Ccm,
            6 => ZioCrypt::Aes128Gcm,
            7 => ZioCrypt::Aes192Gcm,
            8 => ZioCrypt::Aes256Gcm,
            _ => return None,
        })
    }

    /// Returns `true` if this value is a *known* encryption option.
    #[must_use]
    pub fn is_known(v: u8) -> bool {
        v < Self::FUNCTIONS
    }

    /// Returns `true` if a transform for this option is **implemented**
    /// (rule #10): `Off` is a no-op, AES-128/192/256-GCM are backed by the
    /// `aes-gcm` `no_std` crate, and AES-128/192/256-CCM by the in-crate
    /// SP 800-38C core. `Inherit` / `On` resolve via [`ZIO_CRYPT_ON_VALUE`]
    /// before dispatch, so they are not "implemented" on their own.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        matches!(
            self,
            ZioCrypt::Off
                | ZioCrypt::Aes128Ccm
                | ZioCrypt::Aes192Ccm
                | ZioCrypt::Aes256Ccm
                | ZioCrypt::Aes128Gcm
                | ZioCrypt::Aes192Gcm
                | ZioCrypt::Aes256Gcm
        )
    }

    /// Returns `true` if this is an AES-GCM option.
    #[must_use]
    pub const fn is_gcm(self) -> bool {
        matches!(
            self,
            ZioCrypt::Aes128Gcm | ZioCrypt::Aes192Gcm | ZioCrypt::Aes256Gcm
        )
    }

    /// Returns `true` if this is an AES-CCM option.
    #[must_use]
    pub const fn is_ccm(self) -> bool {
        matches!(
            self,
            ZioCrypt::Aes128Ccm | ZioCrypt::Aes192Ccm | ZioCrypt::Aes256Ccm
        )
    }

    /// The cipher mode (`zio_crypt_type_t`) for this option.
    #[must_use]
    pub const fn crypt_type(self) -> ZioCryptType {
        match self {
            ZioCrypt::Inherit | ZioCrypt::On | ZioCrypt::Off | ZioCrypt::Functions => {
                ZioCryptType::None
            }
            ZioCrypt::Aes128Ccm | ZioCrypt::Aes192Ccm | ZioCrypt::Aes256Ccm => ZioCryptType::Ccm,
            ZioCrypt::Aes128Gcm | ZioCrypt::Aes192Gcm | ZioCrypt::Aes256Gcm => ZioCryptType::Gcm,
        }
    }

    /// The cipher key length in bytes (`ci_keylen` in `zio_crypt_table`);
    /// `0` for the non-cipher options (`Inherit` / `On` / `Off`).
    #[must_use]
    pub const fn key_len(self) -> usize {
        match self {
            ZioCrypt::Inherit | ZioCrypt::On | ZioCrypt::Off | ZioCrypt::Functions => 0,
            ZioCrypt::Aes128Ccm | ZioCrypt::Aes128Gcm => 16,
            ZioCrypt::Aes192Ccm | ZioCrypt::Aes192Gcm => 24,
            ZioCrypt::Aes256Ccm | ZioCrypt::Aes256Gcm => 32,
        }
    }

    /// Construct from the OpenZFS name (`zio_crypt_table[...].ci_name`).
    ///
    /// `None` for anything outside the option surface (including the
    /// `functions` sentinel).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "inherit" => ZioCrypt::Inherit,
            "on" => ZioCrypt::On,
            "off" => ZioCrypt::Off,
            "aes-128-ccm" => ZioCrypt::Aes128Ccm,
            "aes-192-ccm" => ZioCrypt::Aes192Ccm,
            "aes-256-ccm" => ZioCrypt::Aes256Ccm,
            "aes-128-gcm" => ZioCrypt::Aes128Gcm,
            "aes-192-gcm" => ZioCrypt::Aes192Gcm,
            "aes-256-gcm" => ZioCrypt::Aes256Gcm,
            _ => return None,
        })
    }

    /// The OpenZFS name for this encryption option
    /// (`zio_crypt_table[...].ci_name`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioCrypt::Inherit => "inherit",
            ZioCrypt::On => "on",
            ZioCrypt::Off => "off",
            ZioCrypt::Aes128Ccm => "aes-128-ccm",
            ZioCrypt::Aes192Ccm => "aes-192-ccm",
            ZioCrypt::Aes256Ccm => "aes-256-ccm",
            ZioCrypt::Aes128Gcm => "aes-128-gcm",
            ZioCrypt::Aes192Gcm => "aes-192-gcm",
            ZioCrypt::Aes256Gcm => "aes-256-gcm",
            ZioCrypt::Functions => "functions",
        }
    }
}

/// `ZIO_CRYPT_ON_VALUE` (`include/sys/fs/zfs.h`) — what `ZioCrypt::On` / a
/// pool default resolves to.
pub const ZIO_CRYPT_ON_VALUE: ZioCrypt = ZioCrypt::Aes256Gcm;
/// `ZIO_CRYPT_DEFAULT` (`include/sys/fs/zfs.h`) — the pool default
/// (off / unencrypted).
pub const ZIO_CRYPT_DEFAULT: ZioCrypt = ZioCrypt::Off;

impl fmt::Display for ZioCrypt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from the crypto primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// The key length is not the length required by the cipher.
    BadKey,
    /// The IV length is not [`ZIO_DATA_IV_LEN`].
    BadIv,
    /// The HKDF salt length is not [`ZIO_DATA_SALT_LEN`].
    BadSalt,
    /// The requested cipher is not valid for this entry point (a non-cipher
    /// option, or a CCM option handed to a GCM entry point / and vice
    /// versa).
    UnsupportedCipher,
    /// A key-derivation / cipher step failed (expand/encode error).
    Crypto,
    /// The authentication tag did not verify (decrypt; OpenZFS
    /// `CRYPTO_INVALID_MAC` → `E_BADCKSUM`).
    InvalidTag,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            CryptoError::BadKey => "bad key length",
            CryptoError::BadIv => "bad iv length",
            CryptoError::BadSalt => "bad salt length",
            CryptoError::UnsupportedCipher => "unsupported cipher",
            CryptoError::Crypto => "crypto failure",
            CryptoError::InvalidTag => "invalid authentication tag",
        };
        f.write_str(s)
    }
}

impl From<CryptoError> for oxidefs_core::Error {
    /// Map the crypto failure to the unified error surface: a caller
    /// argument gone wrong (key / IV / salt length, a non-cipher option) is
    /// `EINVAL`; a cipher step failure is an I/O fault (`EIO`); a
    /// tag-verification failure is the data-integrity error (C
    /// `CRYPTO_INVALID_MAC` → `E_BADCKSUM`, `EIO`-class).
    fn from(err: CryptoError) -> Self {
        match err {
            CryptoError::BadKey
            | CryptoError::BadIv
            | CryptoError::BadSalt
            | CryptoError::UnsupportedCipher => Self::InvalidArgument,
            CryptoError::Crypto => Self::Io,
            CryptoError::InvalidTag => Self::Corrupt,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// AES-256 core (hand-rolled — M3 kernel-stack budget)
//
// The `aes` crate's soft backend keeps its fixsliced key schedule **by
// value** (`FixsliceKeys256` = 960 B) and materialises it on the stack of
// the constructor — the single largest frame on the r15/r16 worst path
// (`aes_ccm_encrypt_256` → `aes256_key_schedule` → `sub_bytes`, ≈ 3.2 KB).
// This replaces only the AES-256 core: the 240 B of round keys live on the
// **heap** (60 × u32 behind a `Box<[u32]>`), so `Aes256Fast` itself is a
// 16 B fat pointer and `new` / `enc_block` have small frames. The S-box is
// a `const` (256 B in rodata, computed at compile time — zero runtime
// stack). Byte-identical to `aes::Aes256` (FIPS-197 — pinned by the
// `aes256fast_fips197_vector` test plus the NIST GCM/CCM and C-oracle
// vectors below). It implements `cipher::BlockEncrypt`, so the generic
// GCM/CCM cores accept it unchanged and only the four `_256` arms switch.
// The AES-128/192 arms keep the `aes` crate (their schedules are smaller
// and they are not on the measured worst path).
// ─────────────────────────────────────────────────────────────────────

/// GF(2^8) multiply mod the AES polynomial `0x11B` (8-step shift-XOR with
/// conditional reduction) — `const`, so the S-box can be computed at compile
/// time (zero runtime stack).
const fn gf8_mul(a: u8, b: u8) -> u8 {
    let mut p = 0u8;
    let mut x = a;
    let mut y = b;
    let mut i = 0;
    while i < 8 {
        if y & 1 == 1 {
            p ^= x;
        }
        let hi = x & 0x80;
        x <<= 1;
        if hi != 0 {
            x ^= 0x1b;
        }
        y >>= 1;
        i += 1;
    }
    p
}

/// Multiplicative inverse in GF(2^8) — `b^(254)` by const
/// square-and-multiply (FIPS-197 §5.3.1).
const fn gf_inv(b: u8) -> u8 {
    if b == 0 {
        return 0;
    }
    let mut result = 1u8;
    let mut base = b;
    let mut e = 254u32;
    while e > 0 {
        if e & 1 == 1 {
            result = gf8_mul(result, base);
        }
        base = gf8_mul(base, base);
        e >>= 1;
    }
    result
}

/// One AES S-box entry: `S[b] = affine(inverse(b))` with the FIPS-197
/// §5.3.1 affine map (`i ^ rotl1 ^ rotl2 ^ rotl3 ^ rotl4 ^ 0x63`).
const fn sbox_byte(b: u8) -> u8 {
    let i = gf_inv(b);
    i ^ i.rotate_left(1) ^ i.rotate_left(2) ^ i.rotate_left(3) ^ i.rotate_left(4) ^ 0x63
}

/// The AES S-box (FIPS-197 §5.3.1) — 256 B of rodata, computed at compile
/// time (`SBOX[0] = 0x63`, `SBOX[1] = 0x7c`; pinned by
/// `aes256fast_sbox_pin`).
const SBOX: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = sbox_byte(i as u8);
        i += 1;
    }
    t
};

/// Multiply by 2 in GF(2^8) (`xtime`, FIPS-197 §5.1.1).
#[must_use]
fn xtime(x: u8) -> u8 {
    let mut y = x << 1;
    if x & 0x80 != 0 {
        y ^= 0x1b;
    }
    y
}

/// Apply the S-box to each byte of a word (FIPS-197 `SubWord`).
#[must_use]
fn sbox_word(x: u32) -> u32 {
    u32::from_be_bytes([
        SBOX[((x >> 24) & 0xFF) as usize],
        SBOX[((x >> 16) & 0xFF) as usize],
        SBOX[((x >> 8) & 0xFF) as usize],
        SBOX[(x & 0xFF) as usize],
    ])
}

/// The AES-256 round keys: 15 rounds × 4 words, big-endian u32 (`w[0..4]`
/// is the initial round key). 240 B on the **heap** — the defining
/// property of this type.
struct Aes256Fast {
    w: Box<[u32]>,
}

impl Aes256Fast {
    /// Expand the 32-byte key into the round-key schedule (FIPS-197 §5.2,
    /// `Nk = 8`, `Nb = 4`, `Nr = 14`). A key of any other length returns
    /// `Err(())`. The schedule is built directly on the heap — there is no
    /// `[u32; 60]` stack temporary (that would re-create the very stack
    /// cost this type exists to remove).
    fn new(key: &[u8]) -> Result<Self, ()> {
        if key.len() != 32 {
            return Err(());
        }
        let mut v: Vec<u32> = Vec::with_capacity(60);
        v.resize(60, 0);
        let mut w = v.into_boxed_slice();
        for i in 0..8 {
            w[i] = u32::from_be_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        }
        const RCON: [u32; 8] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80];
        for i in 8..60 {
            let mut t = w[i - 1];
            match i % 8 {
                // `i mod Nk == 0`: RotWord + SubWord + Rcon.
                0 => t = sbox_word(t.rotate_left(8)) ^ (RCON[i / 8 - 1] << 24),
                // `Nk > 6` and `i mod Nk == 4`: SubWord only.
                4 => t = sbox_word(t),
                _ => {}
            }
            w[i] = w[i - 8] ^ t;
        }
        Ok(Self { w })
    }

    /// The AES-256 forward cipher (FIPS-197: 14 rounds). `s` is the
    /// 16-byte state in the AES byte order (byte `i` = state row `i / 4`,
    /// column `i % 4`). Locals are single-byte temporaries only — a tiny
    /// frame even when the round helpers inline.
    fn enc_block(&self, s: &mut [u8; 16]) {
        let w: &[u32] = &self.w;
        add_round_key(s, w, 0);
        for r in 1..14 {
            sub_bytes(s);
            shift_rows(s);
            mix_columns(s);
            add_round_key(s, w, 4 * r);
        }
        sub_bytes(s);
        shift_rows(s);
        add_round_key(s, w, 56);
    }
}

/// XOR the state with round key `w[base..base + 4)` (big-endian words).
fn add_round_key(s: &mut [u8; 16], w: &[u32], base: usize) {
    for i in 0..16 {
        s[i] ^= (w[base + i / 4] >> (24 - 8 * (i % 4))) as u8;
    }
}

/// S-box every state byte (in place).
fn sub_bytes(s: &mut [u8; 16]) {
    for b in s.iter_mut() {
        *b = SBOX[*b as usize];
    }
}

/// Cyclic left-rotate state rows 1–3 by 1/2/3 (row `r`, col `c` = byte
/// `r + 4c`).
fn shift_rows(s: &mut [u8; 16]) {
    // Row 1 (bytes 1, 5, 9, 13) rotl 1.
    let (a, b, c, d) = (s[1], s[5], s[9], s[13]);
    s[1] = b;
    s[5] = c;
    s[9] = d;
    s[13] = a;
    // Row 2 (bytes 2, 6, 10, 14) rotl 2.
    let (a, b, c, d) = (s[2], s[6], s[10], s[14]);
    s[2] = c;
    s[6] = d;
    s[10] = a;
    s[14] = b;
    // Row 3 (bytes 3, 7, 11, 15) rotl 3.
    let (a, b, c, d) = (s[3], s[7], s[11], s[15]);
    s[3] = d;
    s[7] = a;
    s[11] = b;
    s[15] = c;
}

/// Mix each state column over GF(2^8) (FIPS-197 §5.1.1, `2·x = xtime(x)`,
/// `3·x = xtime(x) ^ x`).
fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        let (x0, x1, x2, x3) = (xtime(a0), xtime(a1), xtime(a2), xtime(a3));
        s[i] = x0 ^ (x1 ^ a1) ^ a2 ^ a3;
        s[i + 1] = a0 ^ x1 ^ (x2 ^ a2) ^ a3;
        s[i + 2] = a0 ^ a1 ^ x2 ^ (x3 ^ a3);
        s[i + 3] = (x0 ^ a0) ^ a1 ^ a2 ^ x3;
    }
}

/// `cipher`-crate plumbing for [`Aes256Fast`]: a thin backend the generic
/// GCM/CCM cores reach through `BlockEncrypt::encrypt_block`.
struct Aes256FastBackend<'a>(&'a Aes256Fast);

impl BlockSizeUser for Aes256Fast {
    type BlockSize = U16;
}

impl BlockSizeUser for Aes256FastBackend<'_> {
    type BlockSize = U16;
}

impl ParBlocksSizeUser for Aes256FastBackend<'_> {
    type ParBlocksSize = U1;
}

impl BlockBackend for Aes256FastBackend<'_> {
    fn proc_block(&mut self, mut block: InOut<'_, '_, Block<Self>>) {
        let mut b: [u8; 16] = (*block.get_in()).into();
        self.0.enc_block(&mut b);
        *block.get_out() = b.into();
    }
}

impl BlockEncrypt for Aes256Fast {
    fn encrypt_with_backend(&self, f: impl BlockClosure<BlockSize = U16>) {
        let mut backend = Aes256FastBackend(self);
        f.call(&mut backend);
    }
}

// ─────────────────────────────────────────────────────────────────────
// AES-GCM (implemented, rule #10)
//
// Hand-rolled over the `aes` crate's **reference** block cipher
// (`BlockEncrypt::encrypt_block(&self, …)`), mirroring the in-crate CCM core
// below. This is an M3 kernel-stack-budget change: the `aes-gcm` crate's
// `Aead::encrypt`/`decrypt` take the ~992 B `Aes*Gcm` cipher **by value**
// (consuming `self`), so every call materialises a stack copy of the cipher
// (verified: two ~992 B `memcpy`s in the r11 disassembly — the irreducible
// floor for the `aes-gcm` API). Passing the AES core by **reference** here
// removes that copy: the only per-variant stack cost left is the fixsliced
// key schedule itself (`FixsliceKeys256` = 960 B), which is irreducible
// without a hand-rolled AES core. GCM is byte-identical to the `aes-gcm`
// crate (NIST SP 800-38D) — pinned by the NIST CAVS + SP 800-38D vectors and
// the `tests/oracle/aes_gcm_golden.c` C-oracle goldens, all 16-byte MAC.
// ─────────────────────────────────────────────────────────────────────

/// One AES block encryption (the `E` of the SP 800-38D GCM structure) —
/// the GCM analog of the CCM [`ccm_enc_block`]. GCM uses only the **encrypt**
/// direction: the hash key `H = E_K(0^16)`, the `J0` counter, and the CTR
/// keystream. `cipher` is taken by reference (never copied) — the whole point
/// of the hand-rolled core.
fn gcm_enc_block<B: BlockEncrypt<BlockSize = U16>>(cipher: &B, blk: &[u8; 16]) -> [u8; 16] {
    let mut b = Block::<B>::from(*blk);
    cipher.encrypt_block(&mut b);
    b.into()
}

/// GHASH GF(2^128) block multiply, NIST SP 800-38D §5.1: bit 0 is the MSB
/// of the first (most significant) byte and the reduction constant is
/// `R = 0xE1` (so a carry-out of the low bit XORs `0xE1` into the top byte).
/// Bit-by-bit over 16 bytes (fast enough for ZFS block sizes; `no_std`/alloc
/// clean, no `u128` reliance).
fn gf_mul(x: &[u8; 16], y: &[u8; 16]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut v = *y;
    for i in 0..128usize {
        if (x[i / 8] >> (7 - (i % 8))) & 1 != 0 {
            for k in 0..16 {
                z[k] ^= v[k];
            }
        }
        let carry = v[15] & 1;
        for k in (1..16).rev() {
            v[k] = (v[k] >> 1) | ((v[k - 1] & 1) << 7);
        }
        v[0] >>= 1;
        if carry != 0 {
            v[0] ^= 0xe1;
        }
    }
    z
}

/// `Y = GHASH_H(blocks)`: folds each 16-byte block with `Y = (Y ^ block) * H`.
/// `blocks` is the concatenation `[pad(AAD) ‖ pad(CT) ‖ len(AAD)‖len(CT)]`,
/// always a multiple of 16 bytes.
fn ghash(h: &[u8; 16], blocks: &[u8]) -> [u8; 16] {
    let mut y = [0u8; 16];
    for chunk in blocks.chunks(16) {
        let mut blk = [0u8; 16];
        blk[..chunk.len()].copy_from_slice(chunk);
        for (a, b) in y.iter_mut().zip(&blk) {
            *a ^= *b;
        }
        y = gf_mul(&y, h);
    }
    y
}

/// The GCM CTR keystream XOR: `out = data ^ (E_K(J0+1) ‖ E_K(J0+2) ‖ …)`,
/// where the 32-bit counter in the last 4 bytes starts at **2** (`J0 = IV ‖
/// 0x00000001`, so the first data block is `J0 + 1` = counter 2). Used for both
/// encrypt (data = PT) and decrypt (data = CT) — the keystream is key/IV-bound
/// only, so the same blocks mask in both directions.
#[must_use]
fn gcm_ctr_xor<B: BlockEncrypt<BlockSize = U16>>(cipher: &B, iv: &[u8], data: &[u8]) -> Vec<u8> {
    let mut ctr = [0u8; 16];
    ctr[..12].copy_from_slice(iv);
    let mut count: u32 = 2;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        ctr[12..16].copy_from_slice(&count.to_be_bytes());
        let ks = gcm_enc_block(cipher, &ctr);
        for (d, k) in chunk.iter().zip(&ks) {
            out.push(*d ^ *k);
        }
        count = count.wrapping_add(1);
    }
    out
}

/// The AES-GCM core (NIST SP 800-38D), over the `aes` crate's reference block
/// cipher — the GCM counterpart of the CCM [`ccm_core`]. Produces the 16-byte
/// authentication tag and the masked data (ciphertext on encrypt, plaintext on
/// decrypt).
///
/// `iv` must be [`ZIO_DATA_IV_LEN`] (12) bytes (the 96-bit GCM IV, the only
/// length OpenZFS uses); `aad` the `blkptr_auth_buf_t` (32 bytes); `data` the
/// plaintext (encrypt) or ciphertext (decrypt). Only the **encrypt** block
/// function is used (GCM never inverts the block cipher). The tag is
/// `E_K(J0) ^ GHASH_H(pad(AAD) ‖ pad(CT) ‖ len)`.
#[must_use]
fn gcm_core<B: BlockEncrypt<BlockSize = U16>>(
    cipher: &B,
    iv: &[u8],
    aad: &[u8],
    data: &[u8],
    encrypt: bool,
) -> ([u8; 16], Vec<u8>) {
    // H = E_K(0^16); J0 = IV ‖ 0x00000001 (96-bit IV case).
    let zero = [0u8; 16];
    let h = gcm_enc_block(cipher, &zero);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(iv);
    j0[15] = 1;
    let s1 = gcm_enc_block(cipher, &j0);

    // CTR keystream XOR — the masked data.
    let masked = gcm_ctr_xor(cipher, iv, data);
    // GCM authenticates the **ciphertext**: on encrypt that is `masked`, on
    // decrypt it is the input `data`.
    let ct: &[u8] = if encrypt { masked.as_slice() } else { data };

    // GHASH input: pad(AAD) ‖ pad(CT) ‖ (len(AAD)·8 as 8 BE) ‖ (len(CT)·8 as 8 BE).
    let mut gdata = Vec::with_capacity(aad.len() + ct.len() + 16);
    gdata.extend_from_slice(aad);
    gdata.resize(gdata.len() + (16 - aad.len() % 16) % 16, 0);
    gdata.extend_from_slice(ct);
    gdata.resize(gdata.len() + (16 - ct.len() % 16) % 16, 0);
    gdata.extend_from_slice(&((aad.len() as u64) * 8).to_be_bytes());
    gdata.extend_from_slice(&((ct.len() as u64) * 8).to_be_bytes());
    let y = ghash(&h, &gdata);

    // tag = E_K(J0) ^ GHASH (byte-wise XOR of the two 16-byte blocks).
    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = s1[i] ^ y[i];
    }
    (tag, masked)
}

/// `#[inline(never)]` per-variant GCM cores (M3 kernel-stack budget): the
/// `aes` soft backend's fixsliced key schedule is large by value
/// (`FixsliceKeys256` = 960 B), and inlining all three cipher variants into
/// one function would make its frame the ~4 KiB union of their stack needs.
/// Keeping each variant in its own function bounds any single frame to one
/// variant's cost; the kernel pays only the executed variant. The cipher is
/// passed **by reference** to [`gcm_core`] (never copied) — the stack cost is
/// the one fixsliced schedule plus small GCM temporaries.
///
/// Encrypt `plaintext` with the variant's AES core in GCM mode and return the
/// on-disk `ciphertext || mac` (16-byte postfix tag). A mis-sized key returns
/// [`CryptoError::BadKey`].

/// Encrypt `plaintext` with AES-GCM (an OpenZFS `ZIO_CRYPT_AES_*_GCM`
/// option), returning the on-disk cipher `ciphertext || mac` — the exact
/// layout `zio_do_crypt_uio` produces (`cipherdata.cd_length = datalen +
/// maclen`, MAC postfix).
///
/// `iv` must be [`ZIO_DATA_IV_LEN`] (12) bytes and `aad` the
/// `blkptr_auth_buf_t` (32 bytes) associated data.
///
/// Returns [`CryptoError::UnsupportedCipher`] for a CCM or non-cipher
/// option (parity-blocked) and [`CryptoError::BadKey`] /
/// [`CryptoError::BadIv`] for a mis-sized key / IV.
pub fn aes_gcm_encrypt(
    crypt: ZioCrypt,
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    match crypt {
        ZioCrypt::Aes128Gcm => aes_gcm_encrypt_128(key, iv, aad, plaintext),
        ZioCrypt::Aes256Gcm => aes_gcm_encrypt_256(key, iv, aad, plaintext),
        ZioCrypt::Aes192Gcm => aes_gcm_encrypt_192(key, iv, aad, plaintext),
        // CCM variants + non-cipher options: wrong entry point — AES-CCM is
        // implemented (see [`aes_ccm_encrypt`]); it is not a GCM cipher.
        _ => Err(CryptoError::UnsupportedCipher),
    }
}

/// `#[inline(never)]` per-variant GCM-encrypt helpers (M3 kernel-stack
/// budget): the `aes` soft backend's fixsliced key schedules are large by
/// value (`FixsliceKeys256` = 960 B), and inlining all three cipher variants
/// into one function makes its stack frame the ~4 KiB union of their stack
/// needs. Keeping each variant in its own function bounds any single frame
/// to one variant's cost; the kernel pays only the executed variant.
#[inline(never)]
fn aes_gcm_encrypt_128(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match aes::Aes128::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, ct) = gcm_core(&cipher, iv, aad, plaintext, true);
    let mut out = Vec::with_capacity(ct.len() + 16);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Per-variant GCM-encrypt helper — see [`aes_gcm_encrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_gcm_encrypt_192(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match aes::Aes192::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, ct) = gcm_core(&cipher, iv, aad, plaintext, true);
    let mut out = Vec::with_capacity(ct.len() + 16);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Per-variant GCM-encrypt helper — see [`aes_gcm_encrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_gcm_encrypt_256(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match Aes256Fast::new(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, ct) = gcm_core(&cipher, iv, aad, plaintext, true);
    let mut out = Vec::with_capacity(ct.len() + 16);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Decrypt an on-disk cipher `ciphertext || mac` (an OpenZFS
/// `ZIO_CRYPT_AES_*_GCM` block) back to `plaintext`, verifying the 16-byte
/// postfix tag against `aad`.
///
/// A tag mismatch returns [`CryptoError::InvalidTag`] (→ `E_BADCKSUM`); a
/// mis-sized key / IV returns [`CryptoError::BadKey`] /
/// [`CryptoError::BadIv`].
pub fn aes_gcm_decrypt(
    crypt: ZioCrypt,
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    match crypt {
        ZioCrypt::Aes128Gcm => aes_gcm_decrypt_128(key, iv, aad, ciphertext),
        ZioCrypt::Aes256Gcm => aes_gcm_decrypt_256(key, iv, aad, ciphertext),
        ZioCrypt::Aes192Gcm => aes_gcm_decrypt_192(key, iv, aad, ciphertext),
        // All CCM variants: handled by [`aes_ccm_encrypt`] / [`aes_ccm_decrypt`].
        _ => Err(CryptoError::UnsupportedCipher),
    }
}

/// `#[inline(never)]` per-variant GCM-decrypt helpers (M3 kernel-stack
/// budget): the `aes` soft backend's fixsliced key schedules are large by
/// value (`FixsliceKeys256` = 960 B), and inlining all three cipher variants
/// into one function makes its stack frame the ~4 KiB union of their stack
/// needs. Keeping each variant in its own function bounds any single frame
/// to one variant's cost; the kernel pays only the executed variant.
#[inline(never)]
fn aes_gcm_decrypt_128(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    let (ct, mac) = ciphertext.split_at(ciphertext.len() - ZIO_DATA_MAC_LEN);
    let cipher = match aes::Aes128::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, pt) = gcm_core(&cipher, iv, aad, ct, false);
    if tag.as_slice() != mac {
        return Err(CryptoError::InvalidTag);
    }
    Ok(pt)
}

/// Per-variant GCM-decrypt helper — see [`aes_gcm_decrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_gcm_decrypt_192(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    let (ct, mac) = ciphertext.split_at(ciphertext.len() - ZIO_DATA_MAC_LEN);
    let cipher = match aes::Aes192::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, pt) = gcm_core(&cipher, iv, aad, ct, false);
    if tag.as_slice() != mac {
        return Err(CryptoError::InvalidTag);
    }
    Ok(pt)
}

/// Per-variant GCM-decrypt helper — see [`aes_gcm_decrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_gcm_decrypt_256(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    let (ct, mac) = ciphertext.split_at(ciphertext.len() - ZIO_DATA_MAC_LEN);
    let cipher = match Aes256Fast::new(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let (tag, pt) = gcm_core(&cipher, iv, aad, ct, false);
    if tag.as_slice() != mac {
        return Err(CryptoError::InvalidTag);
    }
    Ok(pt)
}

// ─────────────────────────────────────────────────────────────────────
// AES-CCM (implemented, rule #10)
// ─────────────────────────────────────────────────────────────────────

/// The B0 flag byte of a CCM message (NIST SP 800-38C §4.2):
/// `A' = (AAD present) << 6`, `B' = ((t - 2) / 2) << 3`, `C' = q - 1`.
///
/// `pub(crate)` so the tests can pin the exact bytes — `0x7A` for the
/// OpenZFS parameter set (AAD, `t = 16`, `q = 3`) and `0x59` for the
/// RFC 3610 §8 vector (AAD, `t = 8`, `q = 2`): a wrong flag byte changes
/// the MAC and breaks decrypt.
#[must_use]
pub(crate) fn ccm_b0_flags(has_aad: bool, mac_len: usize, q: usize) -> u8 {
    debug_assert!(
        (4..=16).contains(&mac_len) && mac_len % 2 == 0,
        "CCM MAC length"
    );
    debug_assert!((1..=8).contains(&q), "CCM q = 15 - nonce_len");
    (u8::from(has_aad) << 6) | ((((mac_len - 2) / 2) as u8) << 3) | (q - 1) as u8
}

/// One AES-CCM encryption step (the `E` of the SP 800-38C block structure).
fn ccm_enc_block<B: BlockEncrypt<BlockSize = U16>>(cipher: &B, blk: &[u8; 16]) -> [u8; 16] {
    let mut b = Block::<B>::from(*blk);
    cipher.encrypt_block(&mut b);
    b.into()
}

/// The CCM keystream (`E(cb1) || E(cb2) || ...`, `m_len` bytes), where
/// `cb = [q - 1][nonce][counter as q BE bytes]` with counters starting at 1.
///
/// It depends only on the key and nonce (not the message), so the same
/// keystream XORs over the plaintext on encrypt and the ciphertext on
/// decrypt.
#[must_use]
fn ccm_keystream<B: BlockEncrypt<BlockSize = U16>>(
    cipher: &B,
    nonce: &[u8],
    m_len: usize,
) -> Vec<u8> {
    debug_assert!((7..=13).contains(&nonce.len()), "CCM nonce length");
    let q = 15 - nonce.len();
    let mut cb = [0u8; 16];
    cb[0] = (q - 1) as u8;
    cb[1..1 + nonce.len()].copy_from_slice(nonce);
    let mut ks = Vec::with_capacity(m_len);
    for _ in 0..(m_len + 15) / 16 {
        for byte in cb[16 - q..].iter_mut().rev() {
            *byte = byte.wrapping_add(1);
            if *byte != 0 {
                break;
            }
        }
        ks.extend_from_slice(&ccm_enc_block(cipher, &cb));
    }
    ks
}

/// The CCM MAC (`tag = (E(cb0) ^ S)[:mac_len]`) over the **plaintext**:
///
/// ```text
/// B0  = [flags][nonce][|m| as q BE bytes]
/// S   = E(B0)
/// S   = CBC-MAC over [2B BE aad len][AAD]  (if AAD present)
/// S   = CBC-MAC over m                     (last block zero-padded)
/// ```
///
/// Decrypt must call this over the *recovered* plaintext, never the
/// ciphertext (the MAC authenticates the plaintext).
#[must_use]
fn ccm_mac<B: BlockEncrypt<BlockSize = U16>>(
    cipher: &B,
    nonce: &[u8],
    aad: &[u8],
    m: &[u8],
    mac_len: usize,
) -> Vec<u8> {
    debug_assert!((7..=13).contains(&nonce.len()), "CCM nonce length");
    debug_assert!(
        (4..=16).contains(&mac_len) && mac_len % 2 == 0,
        "CCM MAC length"
    );

    let q = 15 - nonce.len();

    // B0: flags, nonce, |m| as q BE bytes.
    let mut b0 = [0u8; 16];
    b0[0] = ccm_b0_flags(!aad.is_empty(), mac_len, q);
    b0[1..1 + nonce.len()].copy_from_slice(nonce);
    let len = m.len().to_be_bytes();
    b0[16 - q..16].copy_from_slice(&len[8 - q..]);
    let mut s = ccm_enc_block(cipher, &b0);

    // AAD data blocks: the **first** block carries the 2-byte AAD length
    // prefix (the AAD starts at block offset 2), continuation blocks carry
    // 16 AAD bytes each; the last block is zero-padded.
    if !aad.is_empty() {
        let n = aad.len();
        let mut pos = 0usize;
        while pos < n {
            let first = pos == 0;
            let take = (if first { 14 } else { 16 }).min(n - pos);
            let mut blk = [0u8; 16];
            if first {
                blk[0] = (n >> 8) as u8;
                blk[1] = (n & 0xff) as u8;
                blk[2..2 + take].copy_from_slice(&aad[..take]);
            } else {
                blk[..take].copy_from_slice(&aad[pos..pos + take]);
            }
            for (a, b) in blk.iter_mut().zip(&s) {
                *a ^= *b;
            }
            s = ccm_enc_block(cipher, &blk);
            pos += take;
        }
    }

    // P data blocks: CBC-MAC over m, last partial block zero-padded.
    let mut pos = 0usize;
    while pos < m.len() {
        let take = 16usize.min(m.len() - pos);
        let mut blk = [0u8; 16];
        blk[..take].copy_from_slice(&m[pos..pos + take]);
        for (a, b) in blk.iter_mut().zip(&s) {
            *a ^= *b;
        }
        s = ccm_enc_block(cipher, &blk);
        pos += take;
    }

    // tag = (E(cb, 0) ^ S)[:mac_len].
    let mut cb = [0u8; 16];
    cb[0] = (q - 1) as u8;
    cb[1..1 + nonce.len()].copy_from_slice(nonce);
    let mut t = ccm_enc_block(cipher, &cb);
    for (a, b) in t.iter_mut().zip(&s) {
        *a ^= *b;
    }
    t[..mac_len].to_vec()
}

/// The AES-CCM core (NIST SP 800-38C / RFC 3610, block structure identical
/// to OpenZFS `module/icp/algs/modes/ccm.c`): the MAC over `m` plus the
/// keystream — `ct = m ^ keystream`, `cipher = ct || tag`.
///
/// Only the AES **encrypt** block function is used (CCM never inverts).
/// `nonce` must be 7..=13 bytes, `mac_len` an even 4..=16, and the AAD must
/// fit the 2-byte length form (< 2^16 - 2^8 — OpenZFS AADs are 32 bytes).
#[must_use]
fn ccm_core<B: BlockEncrypt<BlockSize = U16>>(
    cipher: &B,
    nonce: &[u8],
    aad: &[u8],
    m: &[u8],
    mac_len: usize,
) -> (Vec<u8>, Vec<u8>) {
    (
        ccm_mac(cipher, nonce, aad, m, mac_len),
        ccm_keystream(cipher, nonce, m.len()),
    )
}

/// Encrypt `plaintext` with AES-CCM (an OpenZFS `ZIO_CRYPT_AES_*_CCM`
/// option), returning the on-disk cipher `ciphertext || mac` — the exact
/// layout `zio_do_crypt_uio` produces (`cipherdata.cd_length = datalen +
/// maclen`, MAC postfix).
///
/// `iv` must be [`ZIO_DATA_IV_LEN`] (12) bytes (the CCM nonce, `q = 3`) and
/// `aad` the `blkptr_auth_buf_t` (32 bytes) associated data.
///
/// Returns [`CryptoError::UnsupportedCipher`] for a GCM or non-cipher
/// option (CCM must go through this entry point, never
/// [`aes_gcm_encrypt`]) and [`CryptoError::BadKey`] /
/// [`CryptoError::BadIv`] for a mis-sized key / IV.
pub fn aes_ccm_encrypt(
    crypt: ZioCrypt,
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    match crypt {
        ZioCrypt::Aes128Ccm => aes_ccm_encrypt_128(key, iv, aad, plaintext),
        ZioCrypt::Aes192Ccm => aes_ccm_encrypt_192(key, iv, aad, plaintext),
        ZioCrypt::Aes256Ccm => aes_ccm_encrypt_256(key, iv, aad, plaintext),
        // GCM and non-cipher options are rejected here (and vice versa in
        // the GCM entry points).
        _ => Err(CryptoError::UnsupportedCipher),
    }
}

/// `#[inline(never)]` per-variant CCM-encrypt helpers (M3 kernel-stack
/// budget): the `aes` soft backend's fixsliced key schedules are large by
/// value (`FixsliceKeys256` = 960 B), and inlining all three cipher variants
/// into one function makes its stack frame the ~4 KiB union of their stack
/// needs. Keeping each variant in its own function bounds any single frame
/// to one variant's cost; the kernel pays only the executed variant.
#[inline(never)]
fn aes_ccm_encrypt_128(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match aes::Aes128::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    ccm_encrypt_core(&cipher, iv, aad, plaintext)
}

/// Per-variant CCM-encrypt helper — see [`aes_ccm_encrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_ccm_encrypt_192(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match aes::Aes192::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    ccm_encrypt_core(&cipher, iv, aad, plaintext)
}

/// Per-variant CCM-encrypt helper — see [`aes_ccm_encrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_ccm_encrypt_256(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = match Aes256Fast::new(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    ccm_encrypt_core(&cipher, iv, aad, plaintext)
}

/// The shared AES-CCM encrypt core (variant-agnostic): MAC + keystream,
/// then `ct = m ^ ks`, `cipher = ct || tag`.
#[must_use]
fn ccm_encrypt_core<B: BlockEncrypt<BlockSize = U16>>(
    cipher: &B,
    iv: &[u8],
    aad: &[u8],
    m: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let (tag, ks) = ccm_core(cipher, iv, aad, m, ZIO_DATA_MAC_LEN);
    let mut cipher = Vec::with_capacity(m.len() + tag.len());
    for (p, k) in m.iter().zip(ks) {
        cipher.push(p ^ k);
    }
    cipher.extend_from_slice(&tag);
    Ok(cipher)
}

/// Decrypt an on-disk cipher `ciphertext || mac` (an OpenZFS
/// `ZIO_CRYPT_AES_*_CCM` block) back to `plaintext`, verifying the
/// [`ZIO_DATA_MAC_LEN`]-byte postfix tag against `aad`.
///
/// The tag comparison is constant-time (XOR-accumulate; no `subtle`
/// dependency). A tag mismatch returns [`CryptoError::InvalidTag`] (→
/// `E_BADCKSUM`); a mis-sized key / IV returns
/// [`CryptoError::BadKey`] / [`CryptoError::BadIv`].
pub fn aes_ccm_decrypt(
    crypt: ZioCrypt,
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    if !crypt.is_ccm() {
        return Err(CryptoError::UnsupportedCipher);
    }
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    match crypt {
        ZioCrypt::Aes128Ccm => aes_ccm_decrypt_128(key, iv, aad, ciphertext),
        ZioCrypt::Aes192Ccm => aes_ccm_decrypt_192(key, iv, aad, ciphertext),
        ZioCrypt::Aes256Ccm => aes_ccm_decrypt_256(key, iv, aad, ciphertext),
        // Defensively unreachable (the `is_ccm()` guard above admits only the
        // three CCM variants): return an error instead of panicking, because
        // in kernel context a panic is a kernel oops.
        _ => Err(CryptoError::UnsupportedCipher),
    }
}

/// `#[inline(never)]` per-variant CCM-decrypt helpers (M3 kernel-stack
/// budget): the `aes` soft backend's fixsliced key schedules are large by
/// value (`FixsliceKeys256` = 960 B), and inlining all three cipher variants
/// into one function makes its stack frame the ~4 KiB union of their stack
/// needs. Keeping each variant in its own function bounds any single frame
/// to one variant's cost; the kernel pays only the executed variant.
#[inline(never)]
fn aes_ccm_decrypt_128(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let ct_len = ciphertext.len() - ZIO_DATA_MAC_LEN;
    let (ct, mac) = ciphertext.split_at(ct_len);
    let cipher = match aes::Aes128::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let ks = ccm_keystream(&cipher, iv, ct_len);
    let plain = xor_slices(ct, &ks);
    // The MAC authenticates the **plaintext** — verify it over the recovered
    // bytes, not the ciphertext.
    let tag = ccm_mac(&cipher, iv, aad, &plain, ZIO_DATA_MAC_LEN);
    let mut diff = 0u8;
    for (a, b) in mac.iter().zip(&tag) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(CryptoError::InvalidTag);
    }
    Ok(plain)
}

/// Per-variant CCM-decrypt helper — see [`aes_ccm_decrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_ccm_decrypt_192(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let ct_len = ciphertext.len() - ZIO_DATA_MAC_LEN;
    let (ct, mac) = ciphertext.split_at(ct_len);
    let cipher = match aes::Aes192::new_from_slice(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let ks = ccm_keystream(&cipher, iv, ct_len);
    let plain = xor_slices(ct, &ks);
    // The MAC authenticates the **plaintext** — verify it over the recovered
    // bytes, not the ciphertext.
    let tag = ccm_mac(&cipher, iv, aad, &plain, ZIO_DATA_MAC_LEN);
    let mut diff = 0u8;
    for (a, b) in mac.iter().zip(&tag) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(CryptoError::InvalidTag);
    }
    Ok(plain)
}

/// Per-variant CCM-decrypt helper — see [`aes_ccm_decrypt_128`] for why
/// these are `#[inline(never)]` (M3 kernel-stack budget).
#[inline(never)]
fn aes_ccm_decrypt_256(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let ct_len = ciphertext.len() - ZIO_DATA_MAC_LEN;
    let (ct, mac) = ciphertext.split_at(ct_len);
    let cipher = match Aes256Fast::new(key) {
        Ok(c) => c,
        Err(_) => return Err(CryptoError::BadKey),
    };
    let ks = ccm_keystream(&cipher, iv, ct_len);
    let plain = xor_slices(ct, &ks);
    // The MAC authenticates the **plaintext** — verify it over the recovered
    // bytes, not the ciphertext.
    let tag = ccm_mac(&cipher, iv, aad, &plain, ZIO_DATA_MAC_LEN);
    let mut diff = 0u8;
    for (a, b) in mac.iter().zip(&tag) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(CryptoError::InvalidTag);
    }
    Ok(plain)
}

/// XOR a ciphertext over a keystream of the same length.
#[must_use]
fn xor_slices(ct: &[u8], ks: &[u8]) -> Vec<u8> {
    ct.iter().zip(ks).map(|(c, k)| c ^ k).collect()
}

// ─────────────────────────────────────────────────────────────────────
// Key derivation (HKDF-SHA512) + HMAC-SHA512
// ─────────────────────────────────────────────────────────────────────

/// HKDF-SHA512 (RFC 5869, extract + expand) — the OpenZFS `hkdf_sha512`
/// primitive (`module/zfs/hkdf.c`) with `SUN_CKM_SHA512_HMAC`.
///
/// `salt` is the extract salt (`None` for no salt, as in OpenZFS's data-key
/// derivation); `info` is the expand context; `okm_len` the desired output
/// length.
#[must_use]
pub fn hkdf_sha512(
    ikm: &[u8],
    salt: Option<&[u8]>,
    info: &[u8],
    okm_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    let mut okm = vec![0u8; okm_len];
    Hkdf::<Sha512>::new(salt, ikm)
        .expand(info, &mut okm)
        .map_err(|_| CryptoError::Crypto)?;
    Ok(okm)
}

/// Derive the current **data key** from a master key + 8-byte salt, exactly
/// as OpenZFS `zio_crypt_key_init` / `zio_crypt_key_change_salt` do:
/// `hkdf_sha512(master, NULL, salt, key_len)` (no extract salt, the 8-byte
/// salt as the expand `info`).
///
/// `master_key` must be a real key (`16` / `24` / `32` bytes) and `salt`
/// exactly [`ZIO_DATA_SALT_LEN`] bytes.
#[must_use]
pub fn derive_data_key(
    master_key: &[u8],
    salt: &[u8],
    key_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    if salt.len() != ZIO_DATA_SALT_LEN {
        return Err(CryptoError::BadSalt);
    }
    hkdf_sha512(master_key, None, salt, key_len)
}

/// HMAC-SHA512 — the OpenZFS `SUN_CKM_SHA512_HMAC` primitive, used for the
/// dedup IV/salt (`zio_crypt_generate_iv_salt_dedup`) and the portable /
/// local object MACs (`zio_crypt_do_objset_hmacs`).
///
/// Returns the full 64-byte digest (OpenZFS truncates to the first `n` bytes
/// where needed).
#[must_use]
pub fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; SHA512_HMAC_KEYLEN] {
    let mut mac =
        <Hmac<Sha512> as Mac>::new_from_slice(key).expect("HMAC-SHA512 accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

// ─────────────────────────────────────────────────────────────────────
// Key wrapping (master + HMAC key data under the wrapping key)
// ─────────────────────────────────────────────────────────────────────

/// The key-wrapping AAD for the given key-format version, exactly as
/// OpenZFS `zio_crypt_key_wrap` / `zio_crypt_key_unwrap` build it
/// (`module/zfs/zio_crypt.c`):
///
/// * version 0 (legacy format):            `LE_64(guid)` (8 bytes);
/// * version [`ZIO_CRYPT_KEY_CURRENT_VERSION`]: `LE_64(guid) ‖ LE_64(crypt) ‖ LE_64(version)`
///   (24 bytes).
#[must_use]
pub fn key_wrap_aad(crypt: ZioCrypt, version: u64, guid: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(24);
    aad.extend_from_slice(&guid.to_le_bytes());
    if version != 0 {
        aad.extend_from_slice(&(crypt.as_u8() as u64).to_le_bytes());
        aad.extend_from_slice(&version.to_le_bytes());
    }
    aad
}

/// The AES-256 core in CCM mode, used **only** for key wrapping. In
/// OpenZFS the wrap/unwrap op always runs on the 32-byte wrapping key
/// (`WRAPPING_KEY_LEN`) — the AES core is therefore always AES-256 — while
/// the mode (CCM vs GCM) is taken from the dataset cipher's
/// `ci_mechname` (`module/zfs/zio_crypt.c` `zio_crypt_key_wrap` →
/// `zio_encrypt_os`, where the key length, not `ci_keylen`, selects the core).
/// So an `aes-128-ccm` dataset wraps its master + HMAC key with AES-256-CCM,
/// not AES-128-CCM. These are distinct from the data-block entry points
/// ([`aes_ccm_encrypt`] / [`aes_ccm_decrypt`]), whose core follows the
/// dataset cipher (a 16/24/32-byte *data* key).
fn wrap_ccm_encrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    let cipher = aes::Aes256::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
    let (tag, ks) = ccm_core(&cipher, iv, aad, plaintext, ZIO_DATA_MAC_LEN);
    let mut out = Vec::with_capacity(plaintext.len() + tag.len());
    for (p, k) in plaintext.iter().zip(ks) {
        out.push(p ^ k);
    }
    out.extend_from_slice(&tag);
    Ok(out)
}

/// The AES-256 core in CCM mode for key unwrapping (tag verified).
fn wrap_ccm_decrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    let ct_len = ciphertext.len() - ZIO_DATA_MAC_LEN;
    let (ct, mac) = ciphertext.split_at(ct_len);
    let cipher = aes::Aes256::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
    let ks = ccm_keystream(&cipher, iv, ct_len);
    let plain = xor_slices(ct, &ks);
    let tag = ccm_mac(&cipher, iv, aad, &plain, ZIO_DATA_MAC_LEN);
    let mut diff = 0u8;
    for (a, b) in mac.iter().zip(&tag) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(CryptoError::InvalidTag);
    }
    Ok(plain)
}

/// The AES-256 core in GCM mode, used **only** for key wrapping (see
/// [`wrap_ccm_encrypt`]).
fn wrap_gcm_encrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    let cipher = aes::Aes256::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
    let (tag, ct) = gcm_core(&cipher, iv, aad, plaintext, true);
    let mut out = Vec::with_capacity(ct.len() + tag.len());
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// The AES-256 core in GCM mode for key unwrapping (tag verified).
fn wrap_gcm_decrypt(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if iv.len() != ZIO_DATA_IV_LEN {
        return Err(CryptoError::BadIv);
    }
    if ciphertext.len() < ZIO_DATA_MAC_LEN {
        return Err(CryptoError::InvalidTag);
    }
    let (ct, mac) = ciphertext.split_at(ciphertext.len() - ZIO_DATA_MAC_LEN);
    let cipher = aes::Aes256::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
    let (tag, pt) = gcm_core(&cipher, iv, aad, ct, false);
    if tag.as_slice() != mac {
        return Err(CryptoError::InvalidTag);
    }
    Ok(pt)
}

/// Wrap a dataset's master + HMAC key data under the wrapping key — the
/// port of OpenZFS `zio_crypt_key_wrap` (`module/zfs/zio_crypt.c`):
/// encrypts `master_keydata(ci_keylen) ‖ hmac_keydata(SHA512_HMAC_KEYLEN)`
/// under the wrapping key with the *dataset's* cipher **mode** (CCM/GCM),
/// the 12-byte `WRAPPING_IV_LEN` IV, the 16-byte postfix `WRAPPING_MAC_LEN`
/// MAC, and the [`key_wrap_aad`] associated data.
///
/// `wrap_key` must be 32 bytes (`WRAPPING_KEY_LEN`); the AES core is always
/// AES-256 (the wrapping key's length) regardless of the dataset cipher, so
/// an `aes-128-ccm` dataset wraps with AES-256-CCM. `iv` [`WRAPPING_IV_LEN`]
/// bytes; `version` 0 (legacy AAD) or [`ZIO_CRYPT_KEY_CURRENT_VERSION`].
///
/// Returns the on-disk shape `ciphertext || mac`.
pub fn wrap_key(
    wrap_key: &[u8],
    iv: &[u8],
    crypt: ZioCrypt,
    version: u64,
    guid: u64,
    master_key: &[u8],
    hmac_key: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if version != 0 && version != ZIO_CRYPT_KEY_CURRENT_VERSION {
        return Err(CryptoError::Crypto);
    }
    let mut pt = Vec::with_capacity(master_key.len() + hmac_key.len());
    pt.extend_from_slice(master_key);
    pt.extend_from_slice(hmac_key);
    let aad = key_wrap_aad(crypt, version, guid);
    match crypt.crypt_type() {
        ZioCryptType::Gcm => wrap_gcm_encrypt(wrap_key, iv, &aad, &pt),
        ZioCryptType::Ccm => wrap_ccm_encrypt(wrap_key, iv, &aad, &pt),
        ZioCryptType::None => Err(CryptoError::UnsupportedCipher),
    }
}

/// Unwrap key data produced by [`wrap_key`] — the port of OpenZFS
/// `zio_crypt_key_unwrap`: verifies the authentication tag, then splits the
/// plaintext back into `(master_keydata, hmac_keydata)`.
///
/// `wrapped` is the combined `ciphertext || mac` form; a mis-sized buffer
/// (or a tag mismatch, → [`CryptoError::InvalidTag`]) is reported.
///
/// OpenZFS additionally derives a fresh current data key and reinitialises
/// the salt here (`hkdf_sha512(master, NULL, salt, key_len)`) — that state
/// lives in the keyring layer (not yet supported; keyfile mode is future
/// work), so this returns only the two key buffers.
pub fn unwrap_key(
    wrap_key: &[u8],
    iv: &[u8],
    crypt: ZioCrypt,
    version: u64,
    guid: u64,
    wrapped: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), CryptoError> {
    if version != 0 && version != ZIO_CRYPT_KEY_CURRENT_VERSION {
        return Err(CryptoError::Crypto);
    }
    let klen = crypt.key_len();
    if klen == 0 || wrapped.len() != klen + SHA512_HMAC_KEYLEN + WRAPPING_MAC_LEN {
        return Err(CryptoError::Crypto);
    }
    let aad = key_wrap_aad(crypt, version, guid);
    // The AES core is always AES-256 (the 32-byte wrapping key); only the
    // mode (CCM/GCM) follows the dataset cipher (see `wrap_ccm_encrypt`).
    let pt = match crypt.crypt_type() {
        ZioCryptType::Gcm => wrap_gcm_decrypt(wrap_key, iv, &aad, wrapped)?,
        ZioCryptType::Ccm => wrap_ccm_decrypt(wrap_key, iv, &aad, wrapped)?,
        ZioCryptType::None => return Err(CryptoError::UnsupportedCipher),
    };
    Ok((pt[..klen].to_vec(), pt[klen..].to_vec()))
}

// ─────────────────────────────────────────────────────────────────────
// Per-ZIO crypto context (the key / IV / AAD attached to a transform)
// ─────────────────────────────────────────────────────────────────────

/// The per-ZIO crypto context for a normal (file-data) encrypted block: the
/// dataset's cipher, the **master key** (the HKDF base), and the dataset's
/// stable write salt.
///
/// The per-block material (the data key, the IV, and the MAC) is NOT here —
/// each block carries its own salt / IV in the blkptr (`BlkPtr::crypt_salt` /
/// `crypt_iv` / `crypt_mac`), and the data key is derived per block from
/// (master, that salt) exactly as OpenZFS `zio_do_crypt_data` does:
/// `hkdf_sha512(master, NULL, salt, key_len)`. The associated data (AAD) is
/// **empty** for normal blocks (C `zio_crypt_init_uios` `default:` →
/// `authbuf=NULL, auth_len=0`); only ZIL and dnode blocks carry AAD (a later
/// phase). So the transform needs only the master key + the write salt here.
#[derive(Debug, Clone)]
pub struct CryptoContext {
    /// The requested cipher (may be `On` / `Inherit`, resolved by the
    /// transform).
    pub crypt: ZioCrypt,
    /// The dataset's master key (16 / 24 / 32 bytes for AES-128 / 192 / 256)
    /// — the HKDF base for the per-block data key.
    pub master_key: Vec<u8>,
    /// The dataset's stable write salt (8 bytes) — the salt used for OX's own
    /// writes (C reuses `zk_salt`); read blocks use their blkptr's salt.
    pub stable_salt: [u8; ZIO_DATA_SALT_LEN],
}

// ─────────────────────────────────────────────────────────────────
// Dataset key bundle (wrapped master + HMAC key data)
// ─────────────────────────────────────────────────────────────────

use oxidefs_kernel::EntropySource;

/// A dataset's key bundle — the on-disk key data of an encrypted dataset
/// (OpenZFS `zio_crypt`'s master + HMAC key data, wrapped under the
/// dataset's root key):
///
/// * `crypt` — the cipher (one of the six AES-128/192/256 CCM/GCM options);
/// * `salt` — the 8-byte data-key salt (HKDF expand `info`);
/// * `wrap_iv` — the 12-byte key-wrap IV;
/// * `guid` — the dataset GUID (part of the key-wrap AAD);
/// * `version` — the key-format version ([`ZIO_CRYPT_KEY_CURRENT_VERSION`]);
/// * `wrapped` — the [`wrap_key`] output: `ciphertext(master ‖ hmac) || mac`.
///
/// The master key and HMAC key are never stored directly — only their
/// wrapping. [`DatasetKey::unlock`] recovers the master key under the root
/// key and derives the current data key exactly as OpenZFS
/// `zio_crypt_key_init` / `zio_crypt_key_unlock` do:
/// `hkdf_sha512(master, NULL, salt, key_len)`.
///
/// The bundle is persisted as the dataset's `keydata` property
/// ([`DatasetKey::encode_hex`] / [`DatasetKey::decode_hex`]) — the same
/// self-describing content C stores under the `keyformat` scheme (here:
/// `raw` key format, root key = the wrapping key itself).
#[derive(Debug, Clone)]
pub struct DatasetKey {
    /// The cipher.
    pub crypt: ZioCrypt,
    /// The 8-byte data-key salt.
    pub salt: [u8; ZIO_DATA_SALT_LEN],
    /// The 12-byte key-wrap IV.
    pub wrap_iv: [u8; WRAPPING_IV_LEN],
    /// The dataset GUID (key-wrap AAD).
    pub guid: u64,
    /// The key-format version.
    pub version: u64,
    /// The wrapped keydata (`ciphertext || mac`).
    pub wrapped: Vec<u8>,
}

impl DatasetKey {
    /// The expected wrapped-keydata length for this bundle's cipher:
    /// `master_key_len ‖ hmac_key_len + mac_len`.
    #[must_use]
    pub fn wrapped_len(&self) -> usize {
        self.crypt.key_len() + SHA512_HMAC_KEYLEN + WRAPPING_MAC_LEN
    }

    /// Generate a fresh key bundle for `crypt` under `root_key` (raw key
    /// format — the root key *is* the wrapping key and must be exactly 32
    /// bytes, [`WRAPPING_KEY_LEN`], regardless of the dataset cipher: the
    /// AES core is always AES-256, the cipher selects only the CCM/GCM mode
    /// and the master-keydata length).
    ///
    /// Draws master (`key_len`) + HMAC (64) + salt (8) + wrap IV (12) bytes
    /// and a GUID from `entropy`, then wraps the key data.
    ///
    /// # Errors
    ///
    /// [`CryptoError::UnsupportedCipher`] for a non-cipher option,
    /// [`CryptoError::BadKey`] for a mis-sized root key, or
    /// [`CryptoError::Crypto`] on an entropy-draw / wrap failure.
    pub fn generate(
        crypt: ZioCrypt,
        root_key: &[u8],
        entropy: &dyn EntropySource,
    ) -> Result<Self, CryptoError> {
        let klen = crypt.key_len();
        if klen == 0 {
            return Err(CryptoError::UnsupportedCipher);
        }
        if root_key.len() != WRAPPING_KEY_LEN {
            return Err(CryptoError::BadKey);
        }
        let master = random_bytes(entropy, klen)?;
        let hmac_key = random_bytes(entropy, SHA512_HMAC_KEYLEN)?;
        let salt = fill_bytes::<ZIO_DATA_SALT_LEN>(entropy)?;
        let wrap_iv = fill_bytes::<WRAPPING_IV_LEN>(entropy)?;
        let guid = entropy.u64().map_err(|_| CryptoError::Crypto)?;
        let version = ZIO_CRYPT_KEY_CURRENT_VERSION;
        let wrapped = wrap_key(root_key, &wrap_iv, crypt, version, guid, &master, &hmac_key)?;
        Ok(Self {
            crypt,
            salt,
            wrap_iv,
            guid,
            version,
            wrapped,
        })
    }

    /// Unlock the bundle under `root_key`: recover the master + HMAC key
    /// data (tag-verified) and return the **master key** (the HKDF base for
    /// the per-block data key derivation).
    ///
    /// `root_key` is the 32-byte wrapping key ([`WRAPPING_KEY_LEN`]) — the
    /// AES core is always AES-256, so the key size is independent of the
    /// dataset cipher.
    ///
    /// Returns `(crypt, master_key)` — the caller registers it (plus the
    /// bundle's [`Self::salt`] as the stable write salt) for
    /// [`CryptoContext`].
    ///
    /// # Errors
    ///
    /// [`CryptoError::InvalidTag`] (or another crypto error) if the root
    /// key does not verify the wrapped key data.
    pub fn unlock(&self, root_key: &[u8]) -> Result<(ZioCrypt, Vec<u8>), CryptoError> {
        let klen = self.crypt.key_len();
        if klen == 0 {
            return Err(CryptoError::UnsupportedCipher);
        }
        if root_key.len() != WRAPPING_KEY_LEN {
            return Err(CryptoError::BadKey);
        }
        // Return the **master** key (the HKDF base), not a pre-derived data
        // key: each block derives its own data key from (master, that block's
        // blkptr salt) exactly as OpenZFS `zio_do_crypt_data` does, so the
        // registry must hold the master, and `derive_data_key` runs per block.
        let (master, _hmac) = unwrap_key(
            root_key,
            &self.wrap_iv,
            self.crypt,
            self.version,
            self.guid,
            &self.wrapped,
        )?;
        if master.len() != klen {
            return Err(CryptoError::Crypto);
        }
        Ok((self.crypt, master))
    }

    /// The self-describing binary form (little-endian):
    ///
    /// ```text
    /// [ 0.. 8]  version            (u64 LE)
    /// [ 8.. 9]  crypt              (u8)
    /// [ 9..17]  salt               (8 bytes)
    /// [17..29]  wrap_iv            (12 bytes)
    /// [29..37]  guid               (u64 LE)
    /// [37..45]  wrapped.len()      (u64 LE)
    /// [45.. ]  wrapped
    /// ```
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(45 + self.wrapped.len());
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.crypt.as_u8());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.wrap_iv);
        out.extend_from_slice(&self.guid.to_le_bytes());
        out.extend_from_slice(&(self.wrapped.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.wrapped);
        out
    }

    /// Inverse of [`DatasetKey::encode`].
    ///
    /// # Errors
    ///
    /// [`CryptoError::Crypto`] for a mis-sized / unknown-cipher buffer.
    pub fn decode(buf: &[u8]) -> Result<Self, CryptoError> {
        const HEADER: usize = 8 + 1 + ZIO_DATA_SALT_LEN + WRAPPING_IV_LEN + 8 + 8;
        if buf.len() < HEADER {
            return Err(CryptoError::Crypto);
        }
        let version = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let crypt = ZioCrypt::from_u8(buf[8]).ok_or(CryptoError::Crypto)?;
        if !crypt.is_implemented() || crypt.key_len() == 0 {
            return Err(CryptoError::Crypto);
        }
        let salt = buf[9..9 + ZIO_DATA_SALT_LEN].try_into().unwrap();
        let wrap_iv = buf[9 + ZIO_DATA_SALT_LEN..9 + ZIO_DATA_SALT_LEN + WRAPPING_IV_LEN]
            .try_into()
            .unwrap();
        let guid = u64::from_le_bytes(buf[29..37].try_into().unwrap());
        let wlen = u64::from_le_bytes(buf[37..45].try_into().unwrap()) as usize;
        if buf.len() != HEADER + wlen {
            return Err(CryptoError::Crypto);
        }
        Ok(Self {
            crypt,
            salt,
            wrap_iv,
            guid,
            version,
            wrapped: buf[HEADER..].to_vec(),
        })
    }

    /// [`DatasetKey::encode`] hex-encoded — the form stored in the `keydata`
    /// dataset property.
    #[must_use]
    pub fn encode_hex(&self) -> String {
        to_hex(&self.encode())
    }

    /// Decode a `keydata` property value (hex of [`DatasetKey::encode`]).
    ///
    /// # Errors
    ///
    /// [`CryptoError::Crypto`] for non-hex input or a malformed bundle.
    pub fn decode_hex(s: &str) -> Result<Self, CryptoError> {
        Self::decode(&from_hex(s)?)
    }
}

/// `n` random bytes from the kernel entropy source (C
/// `random_get_pseudo_bytes`).
fn random_bytes(entropy: &dyn EntropySource, n: usize) -> Result<Vec<u8>, CryptoError> {
    let mut buf = vec![0u8; n];
    entropy.fill(&mut buf).map_err(|_| CryptoError::Crypto)?;
    Ok(buf)
}

/// `N` random bytes, filled straight into a fixed-size array.
fn fill_bytes<const N: usize>(entropy: &dyn EntropySource) -> Result<[u8; N], CryptoError> {
    let mut buf = [0u8; N];
    entropy.fill(&mut buf).map_err(|_| CryptoError::Crypto)?;
    Ok(buf)
}

/// Lowercase hex encode (no-alloc dependency — the `hex` crate is not in
/// the workspace).
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    s
}

/// Hex decode (lower- or upper-case). The inverse of [`Self::to_hex`]
/// (no-alloc dependency — the `hex` crate is not in the workspace).
///
/// # Errors
///
/// [`CryptoError::Crypto`] on odd length or a non-hex digit.
pub fn from_hex(s: &str) -> Result<Vec<u8>, CryptoError> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return Err(CryptoError::Crypto);
    }
    fn nibble(c: u8) -> Option<u8> {
        if c.is_ascii_digit() {
            Some(c - b'0')
        } else if (b'a'..=b'f').contains(&c) {
            Some(c - b'a' + 10)
        } else if (b'A'..=b'F').contains(&c) {
            Some(c - b'A' + 10)
        } else {
            None
        }
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for i in (0..b.len()).step_by(2) {
        out.push(
            (nibble(b[i]).ok_or(CryptoError::Crypto)? << 4)
                | nibble(b[i + 1]).ok_or(CryptoError::Crypto)?,
        );
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn crypto_error_maps_to_the_oxidefs_error() {
        use oxidefs_core::Error;
        assert_eq!(Error::from(CryptoError::BadKey), Error::InvalidArgument);
        assert_eq!(Error::from(CryptoError::BadIv), Error::InvalidArgument);
        assert_eq!(Error::from(CryptoError::BadSalt), Error::InvalidArgument);
        assert_eq!(
            Error::from(CryptoError::UnsupportedCipher),
            Error::InvalidArgument
        );
        assert_eq!(Error::from(CryptoError::Crypto), Error::Io);
        assert_eq!(Error::from(CryptoError::InvalidTag), Error::Corrupt);
    }

    #[test]
    fn crypto_enum_values_match_c() {
        assert_eq!(ZioCrypt::Inherit.as_u8(), 0);
        assert_eq!(ZioCrypt::On.as_u8(), 1);
        assert_eq!(ZioCrypt::Off.as_u8(), 2);
        assert_eq!(ZioCrypt::Aes128Ccm.as_u8(), 3);
        assert_eq!(ZioCrypt::Aes192Ccm.as_u8(), 4);
        assert_eq!(ZioCrypt::Aes256Ccm.as_u8(), 5);
        assert_eq!(ZioCrypt::Aes128Gcm.as_u8(), 6);
        assert_eq!(ZioCrypt::Aes192Gcm.as_u8(), 7);
        assert_eq!(ZioCrypt::Aes256Gcm.as_u8(), 8);
        assert_eq!(ZioCrypt::Functions.as_u8(), 9);
    }

    #[test]
    fn crypto_from_u8_roundtrip_and_reject() {
        for v in 0..9u8 {
            let c = ZioCrypt::from_u8(v).expect("in-range value must be known");
            assert_eq!(c.as_u8(), v);
        }
        assert!(ZioCrypt::from_u8(9).is_none());
        assert!(ZioCrypt::from_u8(255).is_none());
    }

    #[test]
    fn crypto_implemented_set() {
        assert!(ZioCrypt::Off.is_implemented());
        for c in [
            ZioCrypt::Aes128Ccm,
            ZioCrypt::Aes192Ccm,
            ZioCrypt::Aes256Ccm,
            ZioCrypt::Aes128Gcm,
            ZioCrypt::Aes192Gcm,
            ZioCrypt::Aes256Gcm,
        ] {
            assert!(c.is_implemented(), "{} must be implemented", c.name());
        }
        // On/Inherit are resolution markers, not implementations.
        assert!(!ZioCrypt::Inherit.is_implemented());
        assert!(!ZioCrypt::On.is_implemented());
    }

    #[test]
    fn crypto_key_lens_and_types() {
        assert_eq!(ZioCrypt::Off.crypt_type(), ZioCryptType::None);
        assert_eq!(ZioCrypt::Aes128Ccm.crypt_type(), ZioCryptType::Ccm);
        assert_eq!(ZioCrypt::Aes256Gcm.crypt_type(), ZioCryptType::Gcm);

        assert_eq!(ZioCrypt::Off.key_len(), 0);
        assert_eq!(ZioCrypt::Aes128Gcm.key_len(), 16);
        assert_eq!(ZioCrypt::Aes192Gcm.key_len(), 24);
        assert_eq!(ZioCrypt::Aes256Gcm.key_len(), 32);
        assert_eq!(ZioCrypt::Aes128Ccm.key_len(), 16);
        assert_eq!(ZioCrypt::Aes256Ccm.key_len(), 32);

        assert!(!ZioCrypt::Off.is_gcm());
        assert!(ZioCrypt::Aes256Gcm.is_gcm());
        assert!(ZioCrypt::Aes256Ccm.is_ccm());
        assert!(!ZioCrypt::Aes256Gcm.is_ccm());
    }

    #[test]
    fn crypto_names() {
        assert_eq!(ZioCrypt::Inherit.name(), "inherit");
        assert_eq!(ZioCrypt::On.name(), "on");
        assert_eq!(ZioCrypt::Off.name(), "off");
        assert_eq!(ZioCrypt::Aes128Ccm.name(), "aes-128-ccm");
        assert_eq!(ZioCrypt::Aes192Ccm.name(), "aes-192-ccm");
        assert_eq!(ZioCrypt::Aes256Ccm.name(), "aes-256-ccm");
        assert_eq!(ZioCrypt::Aes128Gcm.name(), "aes-128-gcm");
        assert_eq!(ZioCrypt::Aes192Gcm.name(), "aes-192-gcm");
        assert_eq!(ZioCrypt::Aes256Gcm.name(), "aes-256-gcm");
    }

    #[test]
    fn on_value_and_default() {
        assert_eq!(ZIO_CRYPT_ON_VALUE, ZioCrypt::Aes256Gcm);
        assert_eq!(ZIO_CRYPT_DEFAULT, ZioCrypt::Off);
        assert_eq!(ZioCryptType::from_u8(2), Some(ZioCryptType::Gcm));
        assert_eq!(ZioCryptType::from_u8(7), None);
    }

    // NIST CAVS GCM test vectors (data/gcmEncryptExtIV256.rsp), AES-256.
    #[test]
    fn gcm_nist_vector_4_aes256() {
        // gcmEncryptExtIV256.rsp, section [IVlen = 96, PTlen = 128,
        // AADlen = 0, Taglen = 128], Count = 4.
        let key: [u8; 32] = [
            0x79, 0xcd, 0x8d, 0x75, 0x0f, 0xc8, 0xea, 0x62, 0xa2, 0x71, 0x4e, 0xdc, 0xd9, 0xb3,
            0x28, 0x67, 0xc7, 0xc4, 0xda, 0x90, 0x6c, 0x56, 0xe2, 0x3a, 0x64, 0x45, 0x52, 0xf5,
            0xb8, 0x12, 0xe7, 0x5a,
        ];
        let iv = [
            0x9b, 0xbf, 0xdb, 0x81, 0x01, 0x5d, 0x2b, 0x57, 0xde, 0xad, 0x2d, 0xe5,
        ];
        let pt = [
            0xf9, 0x80, 0xad, 0x8c, 0x55, 0xeb, 0xd3, 0x1e, 0xe6, 0xf9, 0x8f, 0x44, 0xe9, 0x2b,
            0xff, 0x55,
        ];
        let expected_ct = [
            0x41, 0xa3, 0x4d, 0x1e, 0x75, 0x9c, 0x85, 0x9e, 0x91, 0xb8, 0xcf, 0x5d, 0x3d, 0xed,
            0x19, 0x70,
        ];
        let expected_tag = [
            0x68, 0xcd, 0x98, 0x40, 0x6d, 0x5b, 0x32, 0x25, 0x71, 0xe7, 0x50, 0xc3, 0x0a, 0xa4,
            0x98, 0x34,
        ];

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, b"", &pt).expect("gcm encrypt");
        assert_eq!(cipher.len(), 16 + 16);
        assert_eq!(&cipher[..16], &expected_ct[..]);
        assert_eq!(&cipher[16..], &expected_tag[..]);

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, b"", &cipher).expect("gcm decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn gcm_nist_vector_12_aes256() {
        // gcmEncryptExtIV256.rsp, section [IVlen = 96, PTlen = 128,
        // AADlen = 128, Taglen = 128], Count = 12. Non-zero IV + 16-byte AAD.
        let key = [
            0xe1, 0x8c, 0xd9, 0xb0, 0x1b, 0x59, 0xbc, 0x0d, 0xe1, 0x50, 0x2e, 0xfb, 0x74, 0xc3,
            0x64, 0x29, 0x97, 0xfe, 0x7d, 0xfb, 0x8d, 0x80, 0xc8, 0xa7, 0x3c, 0xaf, 0xfe, 0x77,
            0x26, 0x80, 0x7d, 0x33,
        ];
        let iv = [
            0xbd, 0x08, 0x7b, 0x38, 0x4c, 0x40, 0x84, 0x1b, 0x38, 0x39, 0xba, 0x02,
        ];
        let aad = [
            0xfe, 0x69, 0xf8, 0x37, 0x96, 0x1b, 0x1d, 0x83, 0xf2, 0x7f, 0xbf, 0x68, 0xe6, 0x79,
            0x1a, 0x1c,
        ];
        let pt = [
            0x62, 0xf7, 0xf3, 0xa1, 0x2b, 0x8c, 0x5f, 0x67, 0x47, 0xfc, 0xfe, 0x19, 0x2d, 0x85,
            0x0b, 0x19,
        ];
        let expected_ct = [
            0xba, 0xcf, 0xcc, 0xf6, 0x39, 0x74, 0x24, 0xe9, 0x6c, 0xaf, 0x76, 0x1e, 0x71, 0xdd,
            0x3e, 0x3a,
        ];
        let expected_tag = [
            0x9c, 0x9a, 0x5b, 0x65, 0x42, 0x0f, 0x83, 0xe7, 0x66, 0xc7, 0xc0, 0x51, 0x68, 0x0e,
            0x8e, 0x58,
        ];

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &pt).expect("gcm encrypt");
        assert_eq!(&cipher[..16], &expected_ct[..]);
        assert_eq!(&cipher[16..], &expected_tag[..]);

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &cipher).expect("gcm decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn gcm_128_192_256_roundtrip() {
        for (crypt, klen) in [
            (ZioCrypt::Aes128Gcm, 16usize),
            (ZioCrypt::Aes192Gcm, 24usize),
            (ZioCrypt::Aes256Gcm, 32usize),
        ] {
            let key = (0..klen).map(|i| i as u8).collect::<Vec<u8>>();
            let iv = [7u8; 12];
            let aad = b"associated-data";
            let pt = b"the quick brown fox jumps over the lazy dog";
            let cipher = aes_gcm_encrypt(crypt, &key, &iv, aad, pt).expect("gcm encrypt");
            assert_eq!(cipher.len(), pt.len() + ZIO_DATA_MAC_LEN);
            // ciphertext differs from plaintext (non-trivial encryption).
            assert_ne!(&cipher[..pt.len()], pt);
            let plain = aes_gcm_decrypt(crypt, &key, &iv, aad, &cipher).expect("gcm decrypt");
            assert_eq!(plain, pt);
        }
    }

    #[test]
    fn gcm_nist_vector_aes192() {
        // NIST SP 800-38D GCM test set (McGrew–Viega), AES-192 case 8:
        // all-zero key / IV / plaintext, no AAD. The vector was
        // cross-checked against two independent vetted implementations
        // (OpenSSL 3.6.4 EVP and PyCA `cryptography 50.0.1`) before
        // pinning. Proves the 24-byte-key axis of the `aes` crate against
        // the reference vectors (the `Aes128/256Gcm` paths are pinned the
        // same way by the CAVS `ExtIV256` vectors above).
        let key = [0u8; 24];
        let iv = [0u8; 12];
        let pt = [0u8; 16];
        let expected_ct = [
            0x98, 0xe7, 0x24, 0x7c, 0x07, 0xf0, 0xfe, 0x41, 0x1c, 0x26, 0x7e, 0x43, 0x84, 0xb0,
            0xf6, 0x00,
        ];
        let expected_tag = [
            0x2f, 0xf5, 0x8d, 0x80, 0x03, 0x39, 0x27, 0xab, 0x8e, 0xf4, 0xd4, 0x58, 0x75, 0x14,
            0xf0, 0xfb,
        ];

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &key, &iv, b"", &pt).expect("gcm encrypt");
        assert_eq!(cipher.len(), 16 + 16);
        assert_eq!(&cipher[..16], &expected_ct[..]);
        assert_eq!(&cipher[16..], &expected_tag[..]);

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes192Gcm, &key, &iv, b"", &cipher).expect("gcm decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn aes192_gcm_matches_c_oracle() {
        // Golden vector pinned from the C oracle `tests/oracle/aes_gcm_golden.c`
        // (OpenSSL EVP `EVP_aes_192_gcm` with the exact OpenZFS parameter set:
        // 24-byte key, 12-byte IV, 32-byte AAD, 16-byte postfix MAC — the
        // standard `CKM_AES_GCM` mechanism `module/icp/io/aes.c` issues),
        // cross-checked against an independent implementation (PyCA
        // `cryptography 50.0.1`) before pinning.
        let key: [u8; 24] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
        ];
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/aes192_gcm_512.hex");
        // `expected` = hex-decoded `ciphertext || tag` (512 + 16 bytes).
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &key, &iv, &aad, &pt).expect("gcm encrypt");
        assert_eq!(cipher, expected, "AES-192-GCM must match the C oracle");

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes192Gcm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn aes128_gcm_matches_c_oracle() {
        // Golden vector pinned from the C oracle `tests/oracle/aes_gcm_golden.c`
        // (OpenSSL EVP `EVP_aes_128_gcm` with the exact OpenZFS parameter set:
        // 16-byte key, 12-byte IV, 32-byte AAD, 16-byte postfix MAC — the
        // standard `CKM_AES_GCM` mechanism `module/icp/io/aes.c` issues),
        // regenerated by `make golden` (90-register §3.6).
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/aes128_gcm_512.hex");
        // `expected` = hex-decoded `ciphertext || tag` (512 + 16 bytes).
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes128Gcm, &key, &iv, &aad, &pt).expect("gcm encrypt");
        assert_eq!(cipher, expected, "AES-128-GCM must match the C oracle");

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes128Gcm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn aes256_gcm_matches_c_oracle() {
        // The 32-byte-key axis (the pool default), same canonical input.
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/aes256_gcm_512.hex");
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &pt).expect("gcm encrypt");
        assert_eq!(cipher, expected, "AES-256-GCM must match the C oracle");

        let plain =
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    // ── Hand-rolled AES-256 core ──────────────────────────────────────────

    #[test]
    fn aes256fast_sbox_pin() {
        // S-box sanity (FIPS-197 §5.3.1): S(0) = 0x63, S(1) = 0x7c —
        // isolates a wrong affine map / inverse before the full-cipher test.
        assert_eq!(SBOX[0], 0x63);
        assert_eq!(SBOX[1], 0x7c);
    }

    #[test]
    fn aes256fast_fips197_vector() {
        // FIPS-197 Appendix C.3 (AES-256): key `00 01 … 1f`,
        // pt `00 11 22 33 … ee ff` → ct `8e a2 b7 ca 51 67 45 bf ea fc 49 90
        // 4b 49 60 89` (`round[14].output`). Pins the hand-rolled `Aes256Fast`
        // block core byte-for-byte (the NIST GCM/CCM vectors above only
        // exercise it through the mode wrappers — the key schedule and round
        // function are independent of the mode).
        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let cipher = Aes256Fast::new(&key).expect("key length");
        let mut pt = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        cipher.enc_block(&mut pt);
        assert_eq!(
            pt,
            [
                0x8e, 0xa2, 0xb7, 0xca, 0x51, 0x67, 0x45, 0xbf, 0xea, 0xfc, 0x49, 0x90, 0x4b, 0x49,
                0x60, 0x89,
            ]
        );
    }

    #[test]
    fn aes256fast_key_length_rejected() {
        assert!(Aes256Fast::new(&[0u8; 16]).is_err());
        assert!(Aes256Fast::new(&[0u8; 24]).is_err());
        assert!(Aes256Fast::new(&[0u8; 33]).is_err());
    }

    // ── AES-CCM ────────────────────────────────────────────────────────────

    #[test]
    fn ccm_b0_flags_pinned() {
        // OpenZFS set: AAD present, t = 16, q = 3 → 0x7A.
        assert_eq!(ccm_b0_flags(true, 16, 3), 0x7A);
        // RFC 3610 §8 vector #1: AAD present, t = 8, q = 2 → 0x59.
        assert_eq!(ccm_b0_flags(true, 8, 2), 0x59);
        // No AAD, t = 16, q = 3 → 0x3A (the EVP cross-check axis).
        assert_eq!(ccm_b0_flags(false, 16, 3), 0x3A);
    }

    #[test]
    fn ccm_rfc3610_packet_vector_1() {
        // RFC 3610 §8 "Packet Vector #1" — the published byte-for-byte
        // anchor (AES-128, 13-byte nonce, 8-byte AAD, 23-byte payload,
        // 8-octet tag). Its published intermediates pin the AAD CBC-MAC
        // chain, including the 2-byte length prefix inside AAD block 0.
        let key = [
            0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd,
            0xce, 0xcf,
        ];
        let nonce = [
            0x00, 0x00, 0x00, 0x03, 0x02, 0x01, 0x00, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5,
        ];
        let aad = [0, 1, 2, 3, 4, 5, 6, 7];
        let pt = [
            0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15,
            0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        ];
        let expected_ct = [
            0x58, 0x8c, 0x97, 0x9a, 0x61, 0xc6, 0x63, 0xd2, 0xf0, 0x66, 0xd0, 0xc2, 0xc0, 0xf9,
            0x89, 0x80, 0x6d, 0x5f, 0x6b, 0x61, 0xda, 0xc3, 0x84,
        ];
        let expected_tag = [0x17, 0xe8, 0xd1, 0x2c, 0xfd, 0xf9, 0x26, 0xe0];

        let cipher = aes::Aes128::new_from_slice(&key).unwrap();
        let (tag, ks) = ccm_core(&cipher, &nonce, &aad, &pt, 8);
        assert_eq!(tag, expected_tag);
        let ct: Vec<u8> = pt.iter().zip(ks).map(|(p, k)| p ^ k).collect();
        assert_eq!(ct, expected_ct);
    }

    #[test]
    fn ccm128_matches_c_oracle() {
        // Golden vector pinned from `tests/oracle/ccm_golden.c` (CCM per
        // SP 800-38C over OpenSSL AES-ECB, the exact OpenZFS parameter set:
        // 16-byte key, 12-byte IV, 32-byte AAD, 16-byte postfix MAC — the
        // standard `CKM_AES_CCM` mechanism `module/icp/io/aes.c` issues).
        let key: Vec<u8> = (0..16u8).collect();
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm128_512.hex");
        // `expected` = hex-decoded `ciphertext || mac` (512 + 16 bytes).
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes128Ccm, &key, &iv, &aad, &pt).expect("ccm encrypt");
        assert_eq!(cipher, expected, "AES-128-CCM must match the C oracle");

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes128Ccm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm192_matches_c_oracle() {
        // The 24-byte-key axis, same OpenZFS parameter set.
        let key: Vec<u8> = (0..24u8).collect();
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm192_512.hex");
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &iv, &aad, &pt).expect("ccm encrypt");
        assert_eq!(cipher, expected, "AES-192-CCM must match the C oracle");

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm256_matches_c_oracle() {
        // The 32-byte-key axis, same OpenZFS parameter set.
        let key: Vec<u8> = (0..32u8).collect();
        let iv = [1u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm256_512.hex");
        let expected = hex_decode(expected).expect("oracle hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &key, &iv, &aad, &pt).expect("ccm encrypt");
        assert_eq!(cipher, expected, "AES-256-CCM must match the C oracle");

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes256Ccm, &key, &iv, &aad, &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm128_noadad_matches_evp_crosscheck() {
        // Pinned from the oracle's self-check 2: the q = 3 / no-AAD axis,
        // cross-checked against OpenSSL EVP CCM (an independent
        // implementation) — 12-byte nonce `01×12`, 512-byte pt `i%251`,
        // M = 16, key `i`.
        let key: Vec<u8> = (0..16u8).collect();
        let iv = [1u8; 12];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm128_noadad_512.hex");
        let expected = hex_decode(expected).expect("cross-check hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes128Ccm, &key, &iv, b"", &pt).expect("ccm encrypt");
        assert_eq!(
            cipher, expected,
            "no-AAD AES-128-CCM must match the EVP cross-check"
        );

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes128Ccm, &key, &iv, b"", &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm192_noadad_matches_evp_crosscheck() {
        let key: Vec<u8> = (0..24u8).collect();
        let iv = [1u8; 12];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm192_noadad_512.hex");
        let expected = hex_decode(expected).expect("cross-check hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &iv, b"", &pt).expect("ccm encrypt");
        assert_eq!(
            cipher, expected,
            "no-AAD AES-192-CCM must match the EVP cross-check"
        );

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, b"", &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm256_noadad_matches_evp_crosscheck() {
        let key: Vec<u8> = (0..32u8).collect();
        let iv = [1u8; 12];
        let pt: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let expected = include_bytes!("../../../tests/oracle/golden/ccm256_noadad_512.hex");
        let expected = hex_decode(expected).expect("cross-check hex is valid and 528 bytes");
        assert_eq!(expected.len(), 528);

        let cipher =
            aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &key, &iv, b"", &pt).expect("ccm encrypt");
        assert_eq!(
            cipher, expected,
            "no-AAD AES-256-CCM must match the EVP cross-check"
        );

        let plain =
            aes_ccm_decrypt(ZioCrypt::Aes256Ccm, &key, &iv, b"", &expected).expect("decrypt");
        assert_eq!(plain, pt);
    }

    #[test]
    fn ccm_mac_length_variants_roundtrip() {
        // M = 4..=16 (even): each must round-trip and produce a *different*
        // tag (the B' flag nibble encodes the MAC length).
        let cipher = aes::Aes256::new_from_slice(&[0u8; 32]).unwrap();
        let nonce = [7u8; 12];
        let aad = b"aad";
        let pt = b"mac length variants";
        let mut first_tag = None;
        for m in [4usize, 6, 8, 10, 12, 14, 16] {
            let (tag, ks) = ccm_core(&cipher, &nonce, aad, pt, m);
            assert_eq!(tag.len(), m, "tag length M={m}");
            let enc: Vec<u8> = pt.iter().zip(&ks).map(|(p, k)| p ^ k).collect();
            assert_ne!(enc, pt, "M={m} must actually encrypt");
            let dec: Vec<u8> = enc.iter().zip(ks).map(|(c, k)| c ^ k).collect();
            assert_eq!(dec, pt, "M={m} round-trip");
            match first_tag {
                Some(ref f) => assert_ne!(f, &tag, "distinct MAC lengths must differ (M={m})"),
                None => first_tag = Some(tag),
            }
        }
    }

    #[test]
    fn ccm_key_and_iv_size_gates() {
        let iv = [0u8; 12];
        let pt = b"data";
        assert_eq!(
            aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &[0u8; 16], &iv, b"aad", pt).unwrap_err(),
            CryptoError::BadKey
        );
        assert_eq!(
            aes_ccm_encrypt(ZioCrypt::Aes128Ccm, &[0u8; 32], &iv, b"aad", pt).unwrap_err(),
            CryptoError::BadKey
        );
        let key = [0u8; 24];
        assert_eq!(
            aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &[0u8; 11], b"aad", pt).unwrap_err(),
            CryptoError::BadIv
        );
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &[0u8; 13], b"aad", pt).unwrap_err(),
            CryptoError::BadIv
        );
        // Cross-wired entry points are rejected both directions.
        assert_eq!(
            aes_ccm_encrypt(ZioCrypt::Aes192Gcm, &key, &iv, b"aad", pt).unwrap_err(),
            CryptoError::UnsupportedCipher
        );
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Gcm, &key, &iv, b"aad", pt).unwrap_err(),
            CryptoError::UnsupportedCipher
        );
    }

    #[test]
    fn ccm_tag_tamper_is_invalid_tag() {
        let key = [4u8; 24];
        let iv = [9u8; 12];
        let aad = b"aad";
        let pt = b"tamper me";
        // Flip one bit in the ciphertext body → the tag must not verify.
        let mut cipher = aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &iv, aad, pt).expect("enc");
        cipher[0] ^= 0x01;
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, aad, &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
        // Flip one bit in the tag itself.
        let mut cipher = aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &iv, aad, pt).expect("enc");
        let last = cipher.len() - 1;
        cipher[last] ^= 0x80;
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, aad, &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
        // A cipher shorter than the tag is rejected, not misread.
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, aad, &[0u8; 4]).unwrap_err(),
            CryptoError::InvalidTag
        );
    }

    #[test]
    fn ccm_aad_change_is_invalid_tag() {
        let key = [4u8; 24];
        let iv = [9u8; 12];
        let pt = b"aad sensitive";
        let cipher = aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &key, &iv, b"aad-one", pt).expect("enc");
        assert_eq!(
            aes_ccm_decrypt(ZioCrypt::Aes192Ccm, &key, &iv, b"aad-two", &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
    }

    #[test]
    fn ccm_cross_cipher_key_sizes_differ() {
        // With identical (key-prefix, IV, AAD, pt) the three key sizes must
        // produce *different* ciphertexts — a copy-paste bug where all
        // aliases silently point at the same cipher would pass the
        // single-size tests but fail this.
        let iv = [0x33u8; 12];
        let aad = b"aad";
        let pt = b"cross cipher";
        let c128 = aes_ccm_encrypt(ZioCrypt::Aes128Ccm, &[0u8; 16], &iv, aad, pt).unwrap();
        let c192 = aes_ccm_encrypt(ZioCrypt::Aes192Ccm, &[0u8; 24], &iv, aad, pt).unwrap();
        let c256 = aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &[0u8; 32], &iv, aad, pt).unwrap();
        assert_ne!(c128, c192, "AES-128 vs AES-192 must differ");
        assert_ne!(c192, c256, "AES-192 vs AES-256 must differ");
        assert_ne!(c128, c256, "AES-128 vs AES-256 must differ");
    }

    #[test]
    fn ccm_and_gcm_differ_for_identical_inputs() {
        // CCM and GCM are distinct modes: identical key/IV/AAD/pt must give
        // different on-disk bytes — a mis-dispatch between the two entry
        // points would silently corrupt the block.
        let key = (0..32u8).collect::<Vec<u8>>();
        let iv = [0x11u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let gcm = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &pt).unwrap();
        let ccm = aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &key, &iv, &aad, &pt).unwrap();
        assert_ne!(gcm, ccm, "CCM and GCM must not collide");
    }

    #[test]
    fn gcm_cross_cipher_key_sizes_differ() {
        // Sanity: with identical (key-prefix, IV, AAD, pt) the three key sizes
        // must produce *different* ciphertexts — a copy-paste bug where all
        // aliases silently point at the same cipher would pass the
        // single-size tests but fail this.
        let iv = [0x33u8; 12];
        let aad = b"aad";
        let pt = b"cross cipher";
        let c128 = aes_gcm_encrypt(ZioCrypt::Aes128Gcm, &[0u8; 16], &iv, aad, pt).unwrap();
        let c192 = aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &[0u8; 24], &iv, aad, pt).unwrap();
        let c256 = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &[0u8; 32], &iv, aad, pt).unwrap();
        assert_ne!(c128, c192, "AES-128 vs AES-192 must differ");
        assert_ne!(c192, c256, "AES-192 vs AES-256 must differ");
        assert_ne!(c128, c256, "AES-128 vs AES-256 must differ");
    }

    #[test]
    fn aes192_gcm_key_and_iv_size_gates() {
        // A mis-sized key (16 / 32 bytes instead of 24) or IV must be
        // rejected, not misread.
        let iv = [0u8; 12];
        let pt = b"data";
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &[0u8; 16], &iv, b"aad", pt).unwrap_err(),
            CryptoError::BadKey
        );
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &[0u8; 32], &iv, b"aad", pt).unwrap_err(),
            CryptoError::BadKey
        );
        let key = [0u8; 24];
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &key, &[0u8; 11], b"aad", pt).unwrap_err(),
            CryptoError::BadIv
        );
        assert_eq!(
            aes_gcm_decrypt(ZioCrypt::Aes192Gcm, &key, &[0u8; 13], b"aad", pt).unwrap_err(),
            CryptoError::BadIv
        );
    }

    #[test]
    fn hkdf_derives_24_byte_key() {
        // The OpenZFS data-key derivation must produce the *cipher's* key
        // length: 24 bytes for AES-192 (16 / 32 for AES-128 / 256).
        let master = (0..32u8).collect::<Vec<u8>>();
        let salt = [0x11u8; 8];
        for (klen, name) in [
            (16usize, "aes-128"),
            (24usize, "aes-192"),
            (32usize, "aes-256"),
        ] {
            let dk = derive_data_key(&master, &salt, klen).expect("derive");
            assert_eq!(dk.len(), klen, "{} key length", name);
        }
        // A 24-byte derived key must actually drive AES-192-GCM end-to-end.
        let dk = derive_data_key(&master, &salt, 24).unwrap();
        let iv = [0x42u8; 12];
        let pt = b"hkdf 24-byte key round trip";
        let cipher = aes_gcm_encrypt(ZioCrypt::Aes192Gcm, &dk, &iv, b"aad", pt).unwrap();
        let plain = aes_gcm_decrypt(ZioCrypt::Aes192Gcm, &dk, &iv, b"aad", &cipher).unwrap();
        assert_eq!(plain, pt);
    }

    fn hex_decode(s: &[u8]) -> Option<Vec<u8>> {
        let t = core::str::from_utf8(s).ok()?.trim();
        let mut out = Vec::with_capacity(t.len() / 2);
        let b = t.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let hi = (b[i] as char).to_digit(16)?;
            let lo = (b[i + 1] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        Some(out)
    }

    #[test]
    fn gcm_tag_tamper_is_invalid_tag() {
        let key = [4u8; 32];
        let iv = [9u8; 12];
        let aad = b"aad";
        let pt = b"tamper me";
        let mut cipher = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, aad, pt).expect("enc");
        // flip one bit in the ciphertext body
        cipher[0] ^= 0x01;
        assert_eq!(
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, aad, &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
        // flip one bit in the tag
        let mut cipher = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, aad, pt).expect("enc");
        let last = cipher.len() - 1;
        cipher[last] ^= 0x80;
        assert_eq!(
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, aad, &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
    }

    #[test]
    fn gcm_aad_change_is_invalid_tag() {
        let key = [4u8; 32];
        let iv = [9u8; 12];
        let pt = b"aad sensitive";
        let cipher = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, b"aad-one", pt).expect("enc");
        assert_eq!(
            aes_gcm_decrypt(ZioCrypt::Aes256Gcm, &key, &iv, b"aad-two", &cipher).unwrap_err(),
            CryptoError::InvalidTag
        );
    }

    #[test]
    fn gcm_rejects_ccm_and_bad_sizes() {
        let key = [0u8; 16];
        let iv = [0u8; 12];
        // The GCM entry points never accept CCM options (CCM is handled by
        // `aes_ccm_*`) — and vice versa in the CCM entry points.
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes128Ccm, &key, &iv, b"", b"x").unwrap_err(),
            CryptoError::UnsupportedCipher
        );
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::On, &key, &iv, b"", b"x").unwrap_err(),
            CryptoError::UnsupportedCipher
        );
        // Wrong key length.
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, b"", b"x").unwrap_err(),
            CryptoError::BadKey
        );
        // Wrong IV length.
        assert_eq!(
            aes_gcm_encrypt(ZioCrypt::Aes128Gcm, &key, &[0u8; 11], b"", b"x").unwrap_err(),
            CryptoError::BadIv
        );
    }

    // RFC 5869 test case 1, SHA-512.
    #[test]
    fn hkdf_sha512_rfc5869_case1() {
        let ikm = [0x0bu8; 22];
        let salt = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
        ];
        let info = [0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9];
        let expected = [
            0x41, 0x08, 0x55, 0x38, 0xc7, 0x95, 0x55, 0x01, 0xe6, 0x71, 0x8b, 0x80, 0xaf, 0xcc,
            0xcb, 0x74, 0x9a, 0xf9, 0x07, 0xfc, 0xc2, 0xa0, 0x7b, 0x67, 0xe9, 0xab, 0x98, 0x41,
            0x6a, 0xd7, 0x91, 0x17, 0x27, 0x53, 0x78, 0x14, 0xee, 0xbf, 0xc9, 0x99, 0x9e, 0xa7,
        ];
        let okm = hkdf_sha512(&ikm, Some(&salt), &info, 42).expect("hkdf");
        assert_eq!(okm, expected);
    }

    #[test]
    fn hkdf_sha512_rfc5869_case2_no_salt() {
        let ikm = [
            0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18,
            0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
        ];
        let info = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29,
            0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37,
            0x38, 0x39, 0x3a, 0x3b, 0x3c,
        ];
        let expected = [
            0x1b, 0xec, 0xaa, 0xac, 0xc8, 0x2c, 0xc9, 0x79, 0xe9, 0x56, 0x85, 0x61, 0xfb, 0x41,
            0x6e, 0x92, 0x51, 0xa0, 0xb1, 0x3b, 0x8a, 0xa3, 0x1e, 0xd9, 0x70, 0x43, 0xcc, 0x80,
            0x50, 0xd0, 0x6c, 0xb9, 0xba, 0xf2, 0xa3, 0x4f, 0xd3, 0x21, 0x50, 0x27, 0x5c, 0x81,
        ];
        let okm = hkdf_sha512(&ikm, None, &info, 42).expect("hkdf");
        assert_eq!(okm, expected);
    }

    #[test]
    fn derive_data_key_matches_openzfs_call() {
        // OpenZFS: hkdf_sha512(master, NULL, salt[8], key_len).
        let master = [0xa5u8; 32];
        let salt = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let derived = derive_data_key(&master, &salt, 32).expect("derive");
        let direct = hkdf_sha512(&master, None, &salt, 32).expect("hkdf");
        assert_eq!(derived, direct);
        // The salt is the expand `info`, so a different salt changes the key.
        let salt2 = [9u8, 10, 11, 12, 13, 14, 15, 16];
        assert_ne!(
            derive_data_key(&master, &salt2, 32).expect("derive"),
            derived
        );
        // Salt length must be exactly 8.
        assert_eq!(
            derive_data_key(&master, &[1u8, 2, 3], 32).unwrap_err(),
            CryptoError::BadSalt
        );
    }

    #[test]
    fn derive_data_key_matches_c_oracle() {
        // Golden vector pinned from the C oracle
        // `tests/oracle/hkdf_keywrap_golden.c` (OpenSSL 3.x EVP_KDF HKDF,
        // the `derive=` line), regenerated by `make golden` (90-register
        // §3.7). Canonical inputs (pinned in the oracle header):
        //   master = 0xa5 x 32, salt = 01..08 (8 bytes), keylen = 32 —
        // the exact `hkdf_sha512(master, NULL, salt, key_len)` call shape
        // OpenZFS `zio_crypt_key_init` uses.
        let master = [0xa5u8; 32];
        let salt = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let derived = derive_data_key(&master, &salt, 32).expect("derive");

        let text = core::str::from_utf8(include_bytes!(
            "../../../tests/oracle/golden/hkdf_keywrap.txt"
        ))
        .expect("hkdf golden is UTF-8");
        let derive_line = text
            .lines()
            .find(|l| l.starts_with("derive="))
            .expect("derive= line present");
        let hex = &derive_line["derive=".len()..];
        assert_eq!(hex.len(), 64, "derive vector is 32 bytes");
        assert_eq!(
            derived,
            hex_decode(hex.as_bytes()).expect("valid hex"),
            "derive_data_key must match the C oracle"
        );
    }

    #[test]
    fn keywrap_matches_c_oracle() {
        // Golden vector pinned from the C oracle
        // `tests/oracle/hkdf_keywrap_golden.c` (OpenSSL EVP AES-256-GCM —
        // the exact `zio_crypt_key_wrap` AAD / plaintext layout from
        // `module/zfs/zio_crypt.c`), regenerated by `make golden`
        // (90-register §3.7). Canonical inputs (pinned in the oracle
        // header):
        //   wrap_key = 0x5a x 32 (AES-256, WRAPPING_KEY_LEN)
        //   iv       = 0x42 x 12 (WRAPPING_IV_LEN)
        //   guid     = 0x0102030405060708   crypt = 8 (AES_256_GCM)
        //   version  = 1                    master = 0xa5 x 32, hmac = 0xb7 x 64
        let wkey = [0x5au8; 32];
        let master = [0xa5u8; 32];
        let hmac = [0xb7u8; 64];

        let text = core::str::from_utf8(include_bytes!(
            "../../../tests/oracle/golden/hkdf_keywrap.txt"
        ))
        .expect("keywrap golden is UTF-8");
        let line = text
            .lines()
            .find(|l| l.starts_with("keywrap "))
            .expect("keywrap line present");
        // keywrap iv=<24hex> aad=<48hex> pt=<192hex> ct=<192hex> mac=<32hex>
        let fields: Vec<&str> = line.split_whitespace().skip(1).collect();
        assert_eq!(fields.len(), 5, "keywrap line has iv/aad/pt/ct/mac");
        let get = |i: usize| {
            let value = fields[i]
                .split_once('=')
                .expect("keywrap field is key=value")
                .1;
            hex_decode(value.as_bytes()).expect("valid hex")
        };
        let iv = get(0);
        let aad = get(1);
        let pt = get(2);
        let ct = get(3);
        let mac = get(4);
        assert_eq!(iv.len(), 12);
        assert_eq!(aad.len(), 24);
        assert_eq!(pt.len(), 96);
        assert_eq!(ct.len(), 96);
        assert_eq!(mac.len(), 16);

        // The AAD the oracle recorded is exactly `LE_64(guid) ‖ LE_64(crypt) ‖
        // LE_64(version)` — and the plaintext is `master ‖ hmac`.
        let guid = 0x0102_0304_0506_0708u64;
        let crypt = ZioCrypt::Aes256Gcm;
        let version = ZIO_CRYPT_KEY_CURRENT_VERSION;
        assert_eq!(
            aad,
            key_wrap_aad(crypt, version, guid),
            "AAD layout must be LE_64(guid) ‖ LE_64(crypt) ‖ LE_64(version)"
        );
        let expected_pt = [&master[..], &hmac[..]].concat();
        assert_eq!(pt, expected_pt, "plaintext is master ‖ hmac");

        // The Rust wrap must reproduce the oracle's ciphertext + tag, and
        // the unwrap must recover both key buffers (tag verified).
        let wrapped = wrap_key(&wkey, &iv, crypt, version, guid, &master, &hmac).expect("wrap");
        assert_eq!(
            wrapped,
            ct.iter().chain(mac.iter()).copied().collect::<Vec<u8>>(),
            "wrap_key must match the C oracle byte-for-byte"
        );
        let (m, h) = unwrap_key(&wkey, &iv, crypt, version, guid, &wrapped).expect("unwrap");
        assert_eq!(m, master);
        assert_eq!(h, hmac);
        // A wrong AAD (different guid) must fail the tag check.
        assert_eq!(
            unwrap_key(&wkey, &iv, crypt, version, guid.wrapping_add(1), &wrapped).unwrap_err(),
            CryptoError::InvalidTag
        );
    }

    #[test]
    fn wrap_key_forces_the_aes256_core() {
        // Bug (a) regression: OpenZFS always wraps the master + HMAC keydata
        // with the 32-byte wrapping key (WRAPPING_KEY_LEN) — the AES core is
        // therefore ALWAYS AES-256 — while only the mode (CCM vs GCM) is taken
        // from the dataset cipher (module/zfs/zio_crypt.c `zio_crypt_key_wrap`
        // → zio_encrypt_os, where the *key length*, not `ci_keylen`, selects
        // the core). So an `aes-128-ccm` dataset must wrap with AES-256-CCM,
        // not AES-128-CCM. Before the fix, `wrap_key(Aes128Ccm, …)` routed
        // through the AES-128 core and failed on the 32-byte wrapping key.
        let wkey = [0x5au8; 32]; // the 32-byte wrapping key (WRAPPING_KEY_LEN)
        let iv = [0x42u8; 12];
        let guid = 0x0102_0304_0506_0708u64;
        let version = ZIO_CRYPT_KEY_CURRENT_VERSION;

        // aes-128-ccm: 16-byte master keydata, 64-byte HMAC keydata.
        let master16 = [0xa5u8; 16];
        let hmac64 = [0xb7u8; 64];
        let aad = key_wrap_aad(ZioCrypt::Aes128Ccm, version, guid);
        let pt = [&master16[..], &hmac64[..]].concat();
        // The wrap must equal a direct AES-256-CCM encryption of the same
        // key/IV/AAD/plaintext (the AES-256 core is already pinned against the
        // C oracle by `ccm256_matches_c_oracle`).
        let direct_ccm =
            aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &wkey, &iv, &aad, &pt).expect("aes-256-ccm");
        let wrapped = wrap_key(
            &wkey,
            &iv,
            ZioCrypt::Aes128Ccm,
            version,
            guid,
            &master16,
            &hmac64,
        )
        .expect("aes-128-ccm wrap (must use the AES-256 core)");
        assert_eq!(
            wrapped, direct_ccm,
            "aes-128-ccm wrap must use the AES-256 core, not the AES-128 core"
        );
        // Round-trip: recover both key buffers (tag verified).
        let (m, h) =
            unwrap_key(&wkey, &iv, ZioCrypt::Aes128Ccm, version, guid, &wrapped).expect("unwrap");
        assert_eq!(m, master16);
        assert_eq!(h, hmac64);

        // aes-128-gcm: the wrap must equal a direct AES-256-GCM encryption.
        let aad_gcm = key_wrap_aad(ZioCrypt::Aes128Gcm, version, guid);
        let direct_gcm =
            aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &wkey, &iv, &aad_gcm, &pt).expect("aes-256-gcm");
        let wrapped_gcm = wrap_key(
            &wkey,
            &iv,
            ZioCrypt::Aes128Gcm,
            version,
            guid,
            &master16,
            &hmac64,
        )
        .expect("aes-128-gcm wrap (must use the AES-256 core)");
        assert_eq!(
            wrapped_gcm, direct_gcm,
            "aes-128-gcm wrap must use the AES-256 core, not the AES-128 core"
        );
        let (m, h) = unwrap_key(&wkey, &iv, ZioCrypt::Aes128Gcm, version, guid, &wrapped_gcm)
            .expect("unwrap");
        assert_eq!(m, master16);
        assert_eq!(h, hmac64);

        // aes-192-ccm: 24-byte master keydata (still the AES-256 core).
        let master24 = [0x9cu8; 24];
        let aad192 = key_wrap_aad(ZioCrypt::Aes192Ccm, version, guid);
        let pt192 = [&master24[..], &hmac64[..]].concat();
        let direct192 =
            aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &wkey, &iv, &aad192, &pt192).expect("aes-256-ccm");
        let wrapped192 = wrap_key(
            &wkey,
            &iv,
            ZioCrypt::Aes192Ccm,
            version,
            guid,
            &master24,
            &hmac64,
        )
        .expect("aes-192-ccm wrap (must use the AES-256 core)");
        assert_eq!(
            wrapped192, direct192,
            "aes-192-ccm wrap must use the AES-256 core"
        );
    }

    #[test]
    fn hmac_sha512_known_vector() {
        // RFC 4231 test case 2 input with SHA-512: key = 0xaa*20, data =
        // "Hi There" — full 64-byte HMAC-SHA512 digest.
        let key = [0xaau8; 20];
        let data = b"Hi There";
        let mac = hmac_sha512(&key, data);
        let expected = [
            0xab, 0xb0, 0x10, 0x62, 0xe7, 0x77, 0x9a, 0xf1, 0x54, 0x28, 0x12, 0xac, 0x5d, 0x80,
            0xc4, 0x4c, 0x67, 0xe4, 0xb7, 0xdf, 0x95, 0x7e, 0x90, 0x4c, 0x75, 0x5f, 0xeb, 0x79,
            0xc1, 0x84, 0xda, 0x2e, 0x63, 0xdc, 0x72, 0xe5, 0x5c, 0x7d, 0xf4, 0xc6, 0x36, 0x14,
            0xeb, 0x96, 0xf8, 0xbd, 0x6b, 0x5f, 0x9d, 0x36, 0x6a, 0xe4, 0x5b, 0xf7, 0xad, 0xd9,
            0xda, 0xd7, 0x24, 0xaf, 0x2e, 0x61, 0x0f, 0x58,
        ];
        assert_eq!(mac, expected);
    }

    // ── property tests (std-only proptest) ─────────────────────────────

    mod crypt_proptests {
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
            /// Property gate (90-register §3.6/§3.9): every implemented data
            /// cipher (AES-128/192/256 × GCM/CCM) must encrypt → decrypt a
            /// 1..=64 KiB payload to the identical bytes, with the on-disk
            /// `ciphertext || mac` layout (16-byte postfix tag). The MAC
            /// verification itself (wrong key/IV/AAD and tampered ciphertext
            /// all → `InvalidTag`) is pinned by the unit tests above; the
            /// exact block bytes against OpenSSL by the C-oracle golden
            /// vectors. Capped at 64 KiB so the default 256 proptest cases
            /// stay fast.
            #[test]
            fn crypt_roundtrip_proptest(variant in 0usize..=5, len in 1usize..=64 * 1024, seed in any::<u64>()) {
                let (crypt, klen) = match variant {
                    0 => (ZioCrypt::Aes128Gcm, 16usize),
                    1 => (ZioCrypt::Aes192Gcm, 24usize),
                    2 => (ZioCrypt::Aes256Gcm, 32usize),
                    3 => (ZioCrypt::Aes128Ccm, 16usize),
                    4 => (ZioCrypt::Aes192Ccm, 24usize),
                    _ => (ZioCrypt::Aes256Ccm, 32usize),
                };
                let key = stream(seed ^ 0xA1A1_A1A1_A1A1_A1A1, klen);
                let iv = stream(seed ^ 0xB2B2_B2B2_B2B2_B2B2, ZIO_DATA_IV_LEN);
                let aad = stream(seed ^ 0xC3C3_C3C3_C3C3_C3C3, 32);
                let pt = stream(seed, len);

                let cipher = if crypt.is_ccm() {
                    aes_ccm_encrypt(crypt, &key, &iv, &aad, &pt).expect("encrypt")
                } else {
                    aes_gcm_encrypt(crypt, &key, &iv, &aad, &pt).expect("encrypt")
                };
                prop_assert_eq!(cipher.len(), pt.len() + ZIO_DATA_MAC_LEN);
                prop_assert_ne!(&cipher[..pt.len()], &pt[..], "non-trivial encryption");

                let plain = if crypt.is_ccm() {
                    aes_ccm_decrypt(crypt, &key, &iv, &aad, &cipher).expect("decrypt")
                } else {
                    aes_gcm_decrypt(crypt, &key, &iv, &aad, &cipher).expect("decrypt")
                };
                prop_assert_eq!(plain, pt);
            }
        }
    }

    // ── from_name ──

    #[test]
    fn crypto_from_name_roundtrip_and_reject() {
        for v in 0..ZioCrypt::FUNCTIONS {
            let c = ZioCrypt::from_u8(v).unwrap();
            assert_eq!(ZioCrypt::from_name(c.name()), Some(c), "{}", c.name());
        }
        assert!(ZioCrypt::from_name("functions").is_none());
        assert!(ZioCrypt::from_name("aes-128").is_none());
        assert!(ZioCrypt::from_name("AES-256-GCM").is_none());
        assert!(ZioCrypt::from_name("").is_none());
        assert!(ZioCrypt::from_name("off").is_some());
    }

    // ── DatasetKey ──

    #[test]
    fn dataset_key_generate_unlock_roundtrip() {
        use oxidefs_kernel::SplitMixEntropy;
        for (seed, crypt) in [
            (1u64, ZioCrypt::Aes128Gcm),
            (2, ZioCrypt::Aes192Gcm),
            (3, ZioCrypt::Aes256Gcm),
            (4, ZioCrypt::Aes128Ccm),
            (5, ZioCrypt::Aes192Ccm),
            (6, ZioCrypt::Aes256Ccm),
        ] {
            let klen = crypt.key_len();
            // The root key is always the 32-byte wrapping key (WRAPPING_KEY_LEN)
            // regardless of the cipher — the AES core is always AES-256.
            let root =
                random_bytes(&SplitMixEntropy::with_seed(seed), WRAPPING_KEY_LEN).expect("root");
            let entropy = SplitMixEntropy::with_seed(seed ^ 0x50);
            let key = DatasetKey::generate(crypt, &root, &entropy).expect("generate");
            assert_eq!(key.version, ZIO_CRYPT_KEY_CURRENT_VERSION);
            assert_eq!(key.wrapped.len(), key.wrapped_len());
            let (unlock_crypt, data_key) = key.unlock(&root).expect("unlock");
            assert_eq!(unlock_crypt, crypt);
            assert_eq!(data_key.len(), klen);
            // The data key is the HKDF derivation of the master — stable for
            // a fixed bundle.
            let (_, again) = key.unlock(&root).expect("unlock again");
            assert_eq!(data_key, again);
        }
    }

    #[test]
    fn dataset_key_unlock_rejects_wrong_root_key() {
        use oxidefs_kernel::SplitMixEntropy;
        let root = random_bytes(&SplitMixEntropy::with_seed(0x5A5A), 32).expect("root");
        let wrong = random_bytes(&SplitMixEntropy::with_seed(0x9C9C), 32).expect("wrong");
        let key = DatasetKey::generate(ZioCrypt::Aes256Gcm, &root, &SplitMixEntropy::new())
            .expect("generate");
        let err = key.unlock(&wrong).expect_err("wrong root key must fail");
        assert_eq!(err, CryptoError::InvalidTag);
    }

    #[test]
    fn dataset_key_generate_rejects_bad_inputs() {
        use oxidefs_kernel::SplitMixEntropy;
        let entropy = SplitMixEntropy::new();
        assert_eq!(
            DatasetKey::generate(ZioCrypt::Off, &[0u8; 32], &entropy).unwrap_err(),
            CryptoError::UnsupportedCipher
        );
        assert_eq!(
            DatasetKey::generate(ZioCrypt::Aes256Gcm, &[0u8; 16], &entropy).unwrap_err(),
            CryptoError::BadKey
        );
        assert_eq!(
            DatasetKey::generate(ZioCrypt::Aes128Gcm, &[0u8; 16], &entropy).unwrap_err(),
            CryptoError::BadKey
        );
    }

    #[test]
    fn dataset_key_encode_decode_roundtrip_and_reject() {
        use oxidefs_kernel::SplitMixEntropy;
        let root =
            random_bytes(&SplitMixEntropy::with_seed(0x1234), WRAPPING_KEY_LEN).expect("root");
        let key = DatasetKey::generate(ZioCrypt::Aes192Gcm, &root, &SplitMixEntropy::new())
            .expect("generate");

        let enc = key.encode();
        let back = DatasetKey::decode(&enc).expect("decode");
        assert_eq!(back.crypt, key.crypt);
        assert_eq!(back.salt, key.salt);
        assert_eq!(back.wrap_iv, key.wrap_iv);
        assert_eq!(back.guid, key.guid);
        assert_eq!(back.version, key.version);
        assert_eq!(back.wrapped, key.wrapped);

        // The hex property form round-trips too, and still unlocks.
        let hex = key.encode_hex();
        let back2 = DatasetKey::decode_hex(&hex).expect("decode_hex");
        let (c, dk) = back2.unlock(&root).expect("unlock after hex");
        assert_eq!((c, dk), key.unlock(&root).expect("unlock"));

        // Malformed forms are rejected.
        assert!(DatasetKey::decode(b"short").is_err());
        assert!(DatasetKey::decode_hex("zz").is_err());
        assert!(DatasetKey::decode_hex("abc").is_err());
        let mut bad = enc.clone();
        bad[8] = 9; // Functions sentinel
        assert!(DatasetKey::decode(&bad).is_err());
    }
}
