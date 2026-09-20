//! The ARC's checksum surface — a thin dispatch over `crate::chksum`.
//!
//! In C terms this is `arc_cksum_compute` / `arc_cksum_verify` /
//! `arc_cksum_is_equal` (`module/zfs/arc.c`). The algorithms themselves live
//! in `crate::chksum` (one implementation, rule #10); this module only
//! resolves the option (pool default `on` / `inherit` → fletcher4) and
//! dispatches the native / byte-swapped (big-endian data) variants, mirroring
//! `Zio::compute_checksum`.
//!
//! **Invariants:** `verify(fill(x)) == Ok`; `verify(corrupt(fill(x))) ==
//! ZioError::BadChecksum`; the digest is computed over the **on-disk
//! (compressed)** bytes, not the uncompressed data — the ZIO transform
//! pipeline generates the checksum after compress on write, and verifies it
//! over the compressed block *before* decompress on read (OpenZFS
//! `zio_write_compress` → `zio_checksum_generate`, and `zio_read_bp_init` →
//! `zio_checksum_verify` → `zio_decompress`).

use crate::chksum::{
    fletcher4_compute, fletcher4_compute_byteswap, sha256_compute, sha512_compute,
    sha512_compute_byteswap, ZioChecksum, ZioCksum, ZIO_CHECKSUM_ON_VALUE,
};
use crate::io::ZioError;

/// Returns `true` if `c` is a checksum the ARC computes and verifies for
/// data blocks (C: `bp_check_sum != ZIO_CHECKSUM_OFF` and not a label /
/// gang / zilog special value).
///
/// `On` / `Inherit` resolve to the pool default ([`ZIO_CHECKSUM_ON_VALUE`],
/// fletcher4). `Off` and every special / salted / unimplemented value is
/// **not** computed here — recognized, never misread (the caller must reject
/// them rather than silently skip the verification).
#[must_use]
pub const fn arc_cksum_needed(c: ZioChecksum) -> bool {
    matches!(
        c,
        ZioChecksum::Inherit
            | ZioChecksum::On
            | ZioChecksum::Fletcher4
            | ZioChecksum::Sha256
            | ZioChecksum::Sha512
    )
}

/// Resolve a requested checksum to a concrete, implemented algorithm
/// (`On` / `Inherit` → the pool default fletcher4).
///
/// Returns `None` for `Off` and for values the MVP does not compute (the
/// label / gang / zilog special values and the salted checksums, whose keyed
/// digests need a salt outside this surface).
#[must_use]
pub const fn arc_cksum_resolve(c: ZioChecksum) -> Option<ZioChecksum> {
    match c {
        ZioChecksum::Inherit | ZioChecksum::On => Some(ZIO_CHECKSUM_ON_VALUE),
        c if arc_cksum_needed(c) => Some(c),
        _ => None,
    }
}

/// Compute the checksum `c` over `data` (C `arc_cksum_compute` + the
/// `zio_checksum_compute` dispatch).
///
/// - `Off` → the all-zero digest (nothing was checked);
/// - `On` / `Inherit` → the pool default (fletcher4);
/// - fletcher4 / sha256 / sha512 → the `crate::chksum` free functions, in the
///   native or byte-swapped (big-endian) variant selected by `byteswap`
///   (sha256 has no byteswap variant — the digest is already canonical);
/// - any other value → `ZioError::Io` (recognized, never misread).
#[must_use]
pub fn arc_cksum_compute(
    data: &[u8],
    c: ZioChecksum,
    byteswap: bool,
) -> Result<ZioCksum, ZioError> {
    match arc_cksum_resolve(c) {
        Some(alg) => Ok(compute(alg, byteswap, data)),
        None => {
            if c == ZioChecksum::Off {
                Ok(ZioCksum::ZERO)
            } else {
                Err(ZioError::Io)
            }
        }
    }
}

/// Verify `data` against the expected digest `expected` (C
/// `arc_cksum_verify`): `Ok(())` on a match, `ZioError::BadChecksum` on a
/// mismatch.
///
/// `Off` has nothing to verify → `Ok(())`. A checksum the MVP does not
/// compute → `ZioError::Io` (the caller must not fall back to an unchecked
/// accept).
#[must_use]
pub fn arc_cksum_verify(
    data: &[u8],
    c: ZioChecksum,
    byteswap: bool,
    expected: ZioCksum,
) -> Result<(), ZioError> {
    match arc_cksum_resolve(c) {
        Some(alg) => {
            if compute(alg, byteswap, data) == expected {
                Ok(())
            } else {
                Err(ZioError::BadChecksum)
            }
        }
        None => {
            if c == ZioChecksum::Off {
                Ok(())
            } else {
                Err(ZioError::Io)
            }
        }
    }
}

/// Returns `true` if two digests are identical (C `arc_cksum_is_equal`).
#[must_use]
pub fn arc_cksum_is_equal(a: ZioCksum, b: ZioCksum) -> bool {
    a == b
}

/// The concrete dispatch, mirroring `Zio::compute_checksum`.
fn compute(alg: ZioChecksum, byteswap: bool, data: &[u8]) -> ZioCksum {
    match (alg, byteswap) {
        (ZioChecksum::Fletcher4, false) => fletcher4_compute(data),
        (ZioChecksum::Fletcher4, true) => fletcher4_compute_byteswap(data),
        // sha256 registers the same function in both table slots in OpenZFS
        // (the digest is already in canonical word order) — no byteswap variant.
        (ZioChecksum::Sha256, _) => sha256_compute(data),
        (ZioChecksum::Sha512, false) => sha512_compute(data),
        (ZioChecksum::Sha512, true) => sha512_compute_byteswap(data),
        // `arc_cksum_resolve` only ever returns the implemented algorithms.
        _ => ZioCksum::ZERO,
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        (0..512u16).map(|i| ((i * 7) % 251) as u8).collect()
    }

    #[test]
    fn compute_verify_fletcher4() {
        let data = sample();
        let zc = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false).unwrap();
        assert!(!zc.is_zero());
        assert_eq!(zc, crate::chksum::fletcher4_compute(&data));
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, false, zc),
            Ok(())
        );
    }

    #[test]
    fn single_bit_flip_is_bad_checksum() {
        let data = sample();
        let zc = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false).unwrap();
        let mut bad = data;
        bad[7] ^= 0x01; // one bit
        assert_eq!(
            arc_cksum_verify(&bad, ZioChecksum::Fletcher4, false, zc),
            Err(ZioError::BadChecksum)
        );
    }

    #[test]
    fn on_and_inherit_resolve_to_pool_default() {
        let data = sample();
        for c in [
            ZioChecksum::On,
            ZioChecksum::Inherit,
            ZioChecksum::Fletcher4,
        ] {
            assert!(arc_cksum_needed(c));
            let zc = arc_cksum_compute(&data, c, false).unwrap();
            assert_eq!(zc, crate::chksum::fletcher4_compute(&data));
            assert_eq!(arc_cksum_verify(&data, c, false, zc), Ok(()));
        }
    }

    #[test]
    fn off_verifies_as_ok_and_computes_zero() {
        let data = sample();
        assert!(!arc_cksum_needed(ZioChecksum::Off));
        assert_eq!(
            arc_cksum_compute(&data, ZioChecksum::Off, false),
            Ok(ZioCksum::ZERO)
        );
        // `Off` has nothing to verify — even a mismatched digest is not a
        // failure (there was never a checksum to begin with).
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Off, false, ZioCksum::ZERO),
            Ok(())
        );
    }

    #[test]
    fn unimplemented_and_special_checksums_are_rejected() {
        let data = sample();
        for c in [
            ZioChecksum::Label,
            ZioChecksum::GangHeader,
            ZioChecksum::Zilog,
            ZioChecksum::Fletcher2,
            ZioChecksum::Skein,
            ZioChecksum::Edonr,
            ZioChecksum::Blake3,
        ] {
            assert!(!arc_cksum_needed(c));
            assert_eq!(arc_cksum_compute(&data, c, false), Err(ZioError::Io));
            assert_eq!(
                arc_cksum_verify(&data, c, false, ZioCksum::ZERO),
                Err(ZioError::Io)
            );
        }
    }

    #[test]
    fn sha256_and_sha512_roundtrip() {
        let data = sample();
        for (c, zc, zc_bs) in [
            (
                ZioChecksum::Sha256,
                crate::chksum::sha256_compute(&data),
                crate::chksum::sha256_compute(&data),
            ),
            (
                ZioChecksum::Sha512,
                crate::chksum::sha512_compute(&data),
                crate::chksum::sha512_compute_byteswap(&data),
            ),
        ] {
            assert_eq!(arc_cksum_compute(&data, c, false), Ok(zc));
            assert_eq!(arc_cksum_compute(&data, c, true), Ok(zc_bs));
            assert_eq!(arc_cksum_verify(&data, c, false, zc), Ok(()));
            assert_eq!(arc_cksum_verify(&data, c, true, zc_bs), Ok(()));
        }
    }

    #[test]
    fn byteswap_variant_differs_from_native() {
        // A non-palindromic payload: the fletcher4 byteswap digest must
        // differ from the native one (and each must verify with its own).
        let data = sample();
        let native = crate::chksum::fletcher4_compute(&data);
        let swapped = crate::chksum::fletcher4_compute_byteswap(&data);
        assert_ne!(native, swapped);
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, false, native),
            Ok(())
        );
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, true, swapped),
            Ok(())
        );
        // Cross-checking with the wrong variant fails.
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, true, native),
            Err(ZioError::BadChecksum)
        );
    }

    #[test]
    fn is_equal() {
        let data = sample();
        let a = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false).unwrap();
        assert!(arc_cksum_is_equal(a, a));
        assert!(!arc_cksum_is_equal(a, ZioCksum::ZERO));
    }
}
