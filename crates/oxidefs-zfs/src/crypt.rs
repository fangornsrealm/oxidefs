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
//! - **AES-CCM (128/192/256) is recognized but rejected.** OpenZFS CCM uses a
//!   12-byte nonce (`ZIO_DATA_IV_LEN`), but the `aes-ccm` `no_std` crate is
//!   fixed to a **13-byte** nonce — not byte-compatible (rule #4), so it is
//!   never wired.
//! - **Key derivation** (HKDF-SHA512, HMAC-SHA512) is provided via the
//!   `hkdf` + `hmac` + `sha2` `no_std` crates, mirroring OpenZFS
//!   `hkdf_sha512` / `SUN_CKM_SHA512_HMAC`.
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

use alloc::vec;
use alloc::vec::Vec;

use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha512;

/// AES-192-GCM — the `aes-gcm` **generic** cipher over `aes::Aes192`
/// (24-byte key), `U12` nonce, `U16` tag: interface-identical to the
/// `Aes128Gcm` / `Aes256Gcm` aliases (which are just
/// `AesGcm<Aes128/Aes256, U12>`). `no_std`-safe.
pub type Aes192Gcm = AesGcm<aes::Aes192, aes::cipher::consts::U12>;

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
    /// `ZC_TYPE_CCM` — AES-CCM (recognized but not wired — nonce parity).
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
    /// AES-128-CCM (known; not implemented — rejected, nonce parity).
    Aes128Ccm = 3,
    /// AES-192-CCM (known; not implemented — rejected, nonce parity).
    Aes192Ccm = 4,
    /// AES-256-CCM (known; not implemented — rejected, nonce parity).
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
    /// (rule #10): `Off` is a no-op, and AES-128/192/256-GCM are backed by
    /// the `aes-gcm` `no_std` crate. AES-CCM (nonce-length parity) is
    /// recognized but rejected; `Inherit` / `On` resolve via
    /// [`ZIO_CRYPT_ON_VALUE`] before dispatch, so they are not "implemented"
    /// on their own.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        matches!(
            self,
            ZioCrypt::Off | ZioCrypt::Aes128Gcm | ZioCrypt::Aes192Gcm | ZioCrypt::Aes256Gcm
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

    /// Returns `true` if this is an AES-CCM option (recognized, not wired).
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
    /// The requested cipher is not wired (AES-CCM, or a non-cipher option).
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

// ─────────────────────────────────────────────────────────────────────
// AES-GCM (implemented, rule #10)
// ─────────────────────────────────────────────────────────────────────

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
        ZioCrypt::Aes128Gcm => {
            let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes128Gcm>::from_slice(iv);
            cipher
                .encrypt(
                    nonce,
                    Payload {
                        msg: plaintext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::Crypto)
        }
        ZioCrypt::Aes256Gcm => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes256Gcm>::from_slice(iv);
            cipher
                .encrypt(
                    nonce,
                    Payload {
                        msg: plaintext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::Crypto)
        }
        ZioCrypt::Aes192Gcm => {
            let cipher = Aes192Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes192Gcm>::from_slice(iv);
            cipher
                .encrypt(
                    nonce,
                    Payload {
                        msg: plaintext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::Crypto)
        }
        // All CCM variants: recognized, not wired (nonce-length parity).
        _ => Err(CryptoError::UnsupportedCipher),
    }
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
        ZioCrypt::Aes128Gcm => {
            let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes128Gcm>::from_slice(iv);
            cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: ciphertext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::InvalidTag)
        }
        ZioCrypt::Aes256Gcm => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes256Gcm>::from_slice(iv);
            cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: ciphertext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::InvalidTag)
        }
        ZioCrypt::Aes192Gcm => {
            let cipher = Aes192Gcm::new_from_slice(key).map_err(|_| CryptoError::BadKey)?;
            let nonce = Nonce::<Aes192Gcm>::from_slice(iv);
            cipher
                .decrypt(
                    nonce,
                    Payload {
                        msg: ciphertext,
                        aad,
                    },
                )
                .map_err(|_| CryptoError::InvalidTag)
        }
        // All CCM variants: recognized, not wired (see above).
        _ => Err(CryptoError::UnsupportedCipher),
    }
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
// Per-ZIO crypto context (the key / IV / AAD attached to a transform)
// ─────────────────────────────────────────────────────────────────────

/// The per-ZIO crypto context: the requested cipher, the (data) key, the
/// per-block IV, and the associated data (the `blkptr_auth_buf_t`).
///
/// This is the "attached key/IV/AAD context" the [`crate::io::ZioTransform::Encrypt`]
/// slot operates on. In a full stack the key comes from the keyring /
/// `dsl_crypt` layer (future); at this layer it is set explicitly on the ZIO
/// so the transform slot can encrypt / decrypt.
#[derive(Debug, Clone)]
pub struct CryptoContext {
    /// The requested cipher (may be `On` / `Inherit`, resolved by the
    /// transform).
    pub crypt: ZioCrypt,
    /// The data key (16 / 24 / 32 bytes for AES-128 / 192 / 256).
    pub key: Vec<u8>,
    /// The per-block IV ([`ZIO_DATA_IV_LEN`] bytes).
    pub iv: [u8; ZIO_DATA_IV_LEN],
    /// The associated data (the 32-byte `blkptr_auth_buf_t`).
    pub aad: Vec<u8>,
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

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
        assert!(ZioCrypt::Aes128Gcm.is_implemented());
        assert!(ZioCrypt::Aes192Gcm.is_implemented());
        assert!(ZioCrypt::Aes256Gcm.is_implemented());
        // CCM is recognized but rejected (nonce-length parity);
        // On/Inherit are resolution markers, not implementations.
        for c in [
            ZioCrypt::Inherit,
            ZioCrypt::On,
            ZioCrypt::Aes128Ccm,
            ZioCrypt::Aes192Ccm,
            ZioCrypt::Aes256Ccm,
        ] {
            assert!(
                !c.is_implemented(),
                "{} must not be directly implemented",
                c.name()
            );
        }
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
        // Golden vector pinned from the C oracle `tests/oracle/aes192_gcm_golden.c`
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
        // CCM is parity-blocked, never wired.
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
}
