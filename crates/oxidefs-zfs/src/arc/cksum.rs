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
    blake3_compute, edonr_compute, fletcher2_compute, fletcher2_compute_byteswap,
    fletcher4_compute, fletcher4_compute_byteswap, sha256_compute, sha512_compute,
    sha512_compute_byteswap, skein_compute, ZioChecksum, ZioCksum, ZIO_CHECKSUM_ON_VALUE,
};
use crate::io::ZioError;

/// Returns `true` if `c` is a checksum the ARC computes and verifies for
/// data blocks (C: `bp_check_sum != ZIO_CHECKSUM_OFF` and not a label /
/// gang / zilog special value).
///
/// `On` / `Inherit` resolve to the pool default ([`ZIO_CHECKSUM_ON_VALUE`],
/// fletcher4). `Off` and the label / gang / zilog special values are
/// **not** computed here — recognized, never misread (the caller must
/// reject them rather than silently skip the verification). The salted
/// trio (skein / edonr / blake3) *is* computed here: their keyed digests
/// take the pool's 32-byte salt as an argument ([`arc_cksum_compute`]).
/// `NoParity` is accepted
/// (the `abd_checksum_off` no-op: zero digest, inert verify).
#[must_use]
pub const fn arc_cksum_needed(c: ZioChecksum) -> bool {
    matches!(
        c,
        ZioChecksum::Inherit
            | ZioChecksum::On
            | ZioChecksum::Fletcher2
            | ZioChecksum::Fletcher4
            | ZioChecksum::Sha256
            | ZioChecksum::Sha512
            | ZioChecksum::Skein
            | ZioChecksum::Edonr
            | ZioChecksum::Blake3
            | ZioChecksum::NoParity
    )
}

/// Resolve a requested checksum to a concrete, implemented algorithm
/// (`On` / `Inherit` → the pool default fletcher4).
///
/// Returns `None` for `Off` and for values the MVP does not compute (the
/// label / gang / zilog special values). The salted trio resolves to
/// itself — its keyed digest is computed with the pool salt passed to
/// [`arc_cksum_compute`] / [`arc_cksum_verify`].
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
/// - fletcher2 / fletcher4 / sha256 / sha512 → the `crate::chksum` free
///   functions, in the native or byte-swapped (big-endian) variant selected
///   by `byteswap` (sha256 has no byteswap variant — its on-disk form is
///   fixed, see [`crate::chksum::sha256_compute`]);
/// - skein / edonr / blake3 → the salted (keyed) digests over `data` keyed
///   by the pool's 32-byte `salt` (C `spa_cksum_salt`), the byteswap
///   variant being the per-word `BSWAP_64` of the native digest;
/// - `NoParity` → the all-zero digest (`abd_checksum_off`);
/// - any other value → `ZioError::Io` (recognized, never misread).
#[must_use]
pub fn arc_cksum_compute(
    data: &[u8],
    c: ZioChecksum,
    byteswap: bool,
    salt: &[u8; 32],
) -> Result<ZioCksum, ZioError> {
    match arc_cksum_resolve(c) {
        Some(alg) => Ok(compute(alg, byteswap, data, salt)),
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
/// `Off` has nothing to verify → `Ok(())`. `NoParity` (`abd_checksum_off`)
/// is likewise inert — any digest passes (C registers the no-op function in
/// both table slots). A checksum the MVP does not compute (the label /
/// gang / zilog special values) → `ZioError::Io` (the caller must not fall
/// back to an unchecked accept). The salted trio verify against digests
/// keyed by the pool's 32-byte `salt`.
#[must_use]
pub fn arc_cksum_verify(
    data: &[u8],
    c: ZioChecksum,
    byteswap: bool,
    expected: ZioCksum,
    salt: &[u8; 32],
) -> Result<(), ZioError> {
    if c == ZioChecksum::NoParity {
        return Ok(());
    }
    match arc_cksum_resolve(c) {
        Some(alg) => {
            if compute(alg, byteswap, data, salt) == expected {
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
fn compute(alg: ZioChecksum, byteswap: bool, data: &[u8], salt: &[u8; 32]) -> ZioCksum {
    match (alg, byteswap) {
        (ZioChecksum::Fletcher2, false) => fletcher2_compute(data),
        (ZioChecksum::Fletcher2, true) => fletcher2_compute_byteswap(data),
        (ZioChecksum::Fletcher4, false) => fletcher4_compute(data),
        (ZioChecksum::Fletcher4, true) => fletcher4_compute_byteswap(data),
        // sha256 registers the same function in both table slots in OpenZFS
        // (`zio_checksum.c`; the on-disk form is fixed, no byteswap variant).
        (ZioChecksum::Sha256, _) => sha256_compute(data),
        (ZioChecksum::Sha512, false) => sha512_compute(data),
        (ZioChecksum::Sha512, true) => sha512_compute_byteswap(data),
        // The salted (keyed) checksums: the native digest keyed by the pool
        // salt, the byteswap variant its per-word `BSWAP_64` (C
        // `*_checksum_{skein,edonr,blake3}_byteswap`: "internally
        // endian-insensitive").
        (ZioChecksum::Skein, false) => skein_compute(salt, data),
        (ZioChecksum::Skein, true) => skein_compute(salt, data).bswap(),
        (ZioChecksum::Edonr, false) => edonr_compute(salt, data),
        (ZioChecksum::Edonr, true) => edonr_compute(salt, data).bswap(),
        (ZioChecksum::Blake3, false) => blake3_compute(salt, data),
        (ZioChecksum::Blake3, true) => blake3_compute(salt, data).bswap(),
        // `NoParity` (`abd_checksum_off`) computes the zero digest.
        (ZioChecksum::NoParity, _) => ZioCksum::ZERO,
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

    /// The pool checksum salt for the salted-trio tests (C `spa_cksum_salt`;
    /// any 32 bytes do — the digests are keyed MACs).
    const SALT: [u8; 32] = [0; 32];

    fn sample() -> Vec<u8> {
        (0..512u16).map(|i| ((i * 7) % 251) as u8).collect()
    }

    #[test]
    fn compute_verify_fletcher4() {
        let data = sample();
        let zc = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false, &SALT).unwrap();
        assert!(!zc.is_zero());
        assert_eq!(zc, crate::chksum::fletcher4_compute(&data));
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, false, zc, &SALT),
            Ok(())
        );
    }

    #[test]
    fn single_bit_flip_is_bad_checksum() {
        let data = sample();
        let zc = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false, &SALT).unwrap();
        let mut bad = data;
        bad[7] ^= 0x01; // one bit
        assert_eq!(
            arc_cksum_verify(&bad, ZioChecksum::Fletcher4, false, zc, &SALT),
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
            let zc = arc_cksum_compute(&data, c, false, &SALT).unwrap();
            assert_eq!(zc, crate::chksum::fletcher4_compute(&data));
            assert_eq!(arc_cksum_verify(&data, c, false, zc, &SALT), Ok(()));
        }
    }

    #[test]
    fn off_verifies_as_ok_and_computes_zero() {
        let data = sample();
        assert!(!arc_cksum_needed(ZioChecksum::Off));
        assert_eq!(
            arc_cksum_compute(&data, ZioChecksum::Off, false, &SALT),
            Ok(ZioCksum::ZERO)
        );
        // `Off` has nothing to verify — even a mismatched digest is not a
        // failure (there was never a checksum to begin with).
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Off, false, ZioCksum::ZERO, &SALT),
            Ok(())
        );
    }

    #[test]
    fn special_checksums_are_rejected() {
        // The label / gang / zilog special values are recognized but not
        // computed on the data path (their digests live in the embedded
        // `zio_eck_t` trailer, handled by the ZIO transform pipeline, not
        // this surface) — rejected here, never misread.
        let data = sample();
        for c in [
            ZioChecksum::Label,
            ZioChecksum::GangHeader,
            ZioChecksum::Zilog,
            ZioChecksum::Zilog2,
        ] {
            assert!(!arc_cksum_needed(c));
            assert_eq!(arc_cksum_compute(&data, c, false, &SALT), Err(ZioError::Io));
            assert_eq!(
                arc_cksum_verify(&data, c, false, ZioCksum::ZERO, &SALT),
                Err(ZioError::Io)
            );
        }
    }

    #[test]
    fn salted_checksums_roundtrip_and_salt_sensitive() {
        // The salted trio (skein / edonr / blake3): keyed MACs — same data,
        // same salt → same digest; a different salt → a different digest
        // (and a verify failure), a single-bit flip → a different digest.
        let data = sample();
        let salt_a = [0u8; 32];
        let mut salt_b = [0u8; 32];
        salt_b[0] = 1;
        type Salted = fn(&[u8; 32], &[u8]) -> ZioCksum;
        for (c, compute) in [
            (ZioChecksum::Skein, crate::chksum::skein_compute as Salted),
            (ZioChecksum::Edonr, crate::chksum::edonr_compute as Salted),
            (ZioChecksum::Blake3, crate::chksum::blake3_compute as Salted),
        ] {
            let native = compute(&salt_a, &data);
            let swapped = native.bswap();
            assert_ne!(native, swapped);
            assert!(arc_cksum_needed(c));
            assert_eq!(arc_cksum_compute(&data, c, false, &salt_a), Ok(native));
            assert_eq!(arc_cksum_compute(&data, c, true, &salt_a), Ok(swapped));
            assert_eq!(arc_cksum_verify(&data, c, false, native, &salt_a), Ok(()));
            assert_eq!(arc_cksum_verify(&data, c, true, swapped, &salt_a), Ok(()));
            // A different salt → a different digest (keyed MAC) → verify fails.
            let other = compute(&salt_b, &data);
            assert_ne!(other, native);
            assert_eq!(
                arc_cksum_verify(&data, c, false, native, &salt_b),
                Err(ZioError::BadChecksum)
            );
            // A single-bit flip is detected.
            let mut bad = data.clone();
            bad[7] ^= 0x01;
            assert_eq!(
                arc_cksum_verify(&bad, c, false, native, &salt_a),
                Err(ZioError::BadChecksum)
            );
        }
    }

    #[test]
    fn fletcher2_roundtrip_and_bitflip() {
        let data = sample();
        let zc = arc_cksum_compute(&data, ZioChecksum::Fletcher2, false, &SALT).unwrap();
        assert_eq!(zc, crate::chksum::fletcher2_compute(&data));
        assert!(!zc.is_zero());
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher2, false, zc, &SALT),
            Ok(())
        );
        // byteswap variant: computes/verifies in the big-endian-word form.
        let zc_bs = arc_cksum_compute(&data, ZioChecksum::Fletcher2, true, &SALT).unwrap();
        assert_eq!(zc_bs, crate::chksum::fletcher2_compute_byteswap(&data));
        assert_ne!(zc, zc_bs);
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher2, true, zc_bs, &SALT),
            Ok(())
        );
        // A single-bit flip must be detected.
        let mut bad = data.clone();
        bad[7] ^= 0x01;
        assert_eq!(
            arc_cksum_verify(&bad, ZioChecksum::Fletcher2, false, zc, &SALT),
            Err(ZioError::BadChecksum)
        );
        // Cross-checking with the wrong variant fails.
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher2, true, zc, &SALT),
            Err(ZioError::BadChecksum)
        );
    }

    #[test]
    fn noparity_inert() {
        let data = sample();
        assert!(arc_cksum_needed(ZioChecksum::NoParity));
        // compute → the zero digest; verify → inert (any digest passes).
        assert_eq!(
            arc_cksum_compute(&data, ZioChecksum::NoParity, false, &SALT),
            Ok(ZioCksum::ZERO)
        );
        let garbage = ZioCksum::from_words([0xDEAD, 0xBEEF, 0xCAFE, 0xBABE]);
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::NoParity, false, garbage, &SALT),
            Ok(())
        );
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::NoParity, true, garbage, &SALT),
            Ok(())
        );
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
            assert_eq!(arc_cksum_compute(&data, c, false, &SALT), Ok(zc));
            assert_eq!(arc_cksum_compute(&data, c, true, &SALT), Ok(zc_bs));
            assert_eq!(arc_cksum_verify(&data, c, false, zc, &SALT), Ok(()));
            assert_eq!(arc_cksum_verify(&data, c, true, zc_bs, &SALT), Ok(()));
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
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, false, native, &SALT),
            Ok(())
        );
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, true, swapped, &SALT),
            Ok(())
        );
        // Cross-checking with the wrong variant fails.
        assert_eq!(
            arc_cksum_verify(&data, ZioChecksum::Fletcher4, true, native, &SALT),
            Err(ZioError::BadChecksum)
        );
    }

    #[test]
    fn is_equal() {
        let data = sample();
        let a = arc_cksum_compute(&data, ZioChecksum::Fletcher4, false, &SALT).unwrap();
        assert!(arc_cksum_is_equal(a, a));
        assert!(!arc_cksum_is_equal(a, ZioCksum::ZERO));
    }
}
