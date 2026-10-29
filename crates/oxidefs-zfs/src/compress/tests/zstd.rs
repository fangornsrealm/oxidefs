// SPDX-License-Identifier: MIT OR Apache-2.0
//! zstd tests (all gated on the opt-in `zstd` feature).

#[cfg(feature = "zstd")]
use super::*;
#[cfg(feature = "zstd")]
use alloc::vec;

#[test]
#[cfg(feature = "zstd")]
fn zstd_roundtrip_is_byte_identical() {
    // The parity gate: decompressed data must be byte-for-byte identical
    // to the original (the compressed frame bytes need not match OpenZFS).
    for len in [64usize, 4096, 65536] {
        let mut data = vec![0u8; len];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 16) as u8;
        }
        let block = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
        let decoded = zstd_decompress(&block, data.len()).expect("valid block decodes");
        assert_eq!(decoded, data, "decompressed data must be byte-identical");
    }
    // Tiny payloads: the C writer bounds the frame by `s_len - 8`, so a
    // frame that does not fit makes the block **stored uncompressed**
    // (`None` here). If the codec manages to fit one anyway, it must
    // still round-trip — pin both C-compatible outcomes.
    for len in [1usize, 2, 3] {
        let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
        match zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT) {
            None => {} // C parity: store uncompressed.
            Some(block) => {
                let decoded = zstd_decompress(&block, len).expect("decodes");
                assert_eq!(decoded, data);
            }
        }
    }
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_roundtrip_random_data() {
    // Pseudo-random (incompressible) data: the frame does not fit in the
    // C `s_len - 8` bound, so the C writer stores the block **uncompressed**
    // (`None`). If the codec ever does produce a fitting frame, it must
    // still round-trip byte-for-byte — pin both C-compatible outcomes.
    let mut data = vec![0u8; 4096];
    let mut state: u64 = 0x243f_6a88_85a3_08d3;
    for b in data.iter_mut() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *b = (state >> 33) as u8;
    }
    match zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT) {
        None => {} // C parity: incompressible → store uncompressed.
        Some(block) => {
            let decoded = zstd_decompress(&block, data.len()).expect("decodes");
            assert_eq!(decoded, data);
        }
    }
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_compress_has_the_openzfs_8_byte_header() {
    // The on-disk form is **not** a raw ZSTD frame: it is
    // `[c_len: BE32][raw_version_level: BE32][magicless frame]`.
    use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;

    let data = b"hello hello hello hello hello hello";
    let block = zstd_compress(data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
    assert!(
        block.len() > ZSTD_HDR_LEN,
        "block must hold the header plus a frame"
    );
    // `c_len` excludes the 8-byte header and is exactly the frame length.
    let c_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
    assert_eq!(c_len as usize, block.len() - ZSTD_HDR_LEN);
    // `raw_version_level` = enum level in the top byte, 24-bit version
    // below (current writer layout, `zfs_set_hdrlevel`/`_set_hdrversion`).
    let raw = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
    let level = ZIO_ZSTD_LEVEL_DEFAULT;
    assert_eq!(
        raw,
        ((level as u32) << 24) | (ZSTD_VERSION_NUMBER & 0x00FF_FFFF),
        "header must store the enum level + ZSTD version"
    );
    // The frame itself must be **magicless** — no ZSTD magic at offset 8
    // (the magic is what a raw-frame writer would emit at offset 0).
    let magic = u32::from_le_bytes([block[8], block[9], block[10], block[11]]);
    assert_ne!(magic, 0xFD2F_B528, "frame must be magicless");
    // And our own reader must decode the header back to the same
    // (level, version).
    let (c, l, v) = zstd_header(&block).expect("header parses");
    assert_eq!(c, c_len);
    assert_eq!(l, level);
    assert_eq!(v, ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_empty_is_none() {
    assert!(zstd_compress(b"", ZIO_ZSTD_LEVEL_DEFAULT).is_none());
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_compress_rejects_invalid_levels() {
    // `zstd_enum_to_level` is the single valid-level gate (C: invalid
    // level → compress skips, decompress fails). Invalid enum values:
    // INHERIT (0), the gaps (20, 100), RESERVE (101), FAST (102),
    // AUTO (251), and 124..=255.
    // 64 KiB of a period-7 pattern: compresses with savings at every
    // valid level (even the extreme FAST levels), so `Some` is the
    // unambiguous valid-level outcome here.
    let data: Vec<u8> = (0..65536u32).map(|i| (i % 7) as u8).collect();
    for level in [0u8, 20, 100, 101, 102, 124, 251, 255] {
        assert!(
            zstd_compress(&data, level).is_none(),
            "level {level} is invalid; compression must be skipped"
        );
    }
    // Valid: 1..=19 and FAST_1..=FAST_1000 (103..=123).
    for level in [1u8, 3, 9, 19, 103, 121, 122, 123] {
        assert!(
            zstd_compress(&data, level).is_some(),
            "level {level} is valid; compression must succeed"
        );
    }
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_rejects_corrupt_block() {
    let data: Vec<u8> = (0..256u16).map(|i| (i % 7) as u8).collect();
    let good = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
    // A block too short to hold the 8-byte header.
    assert!(zstd_decompress(&good[..7], data.len()).is_err());
    assert!(zstd_decompress(&[], data.len()).is_err());
    // Garbage is not a valid zstd block.
    assert!(zstd_decompress(&[0u8; 16], data.len()).is_err());
    // `c_len` running past the end of the block (C: `c_len + 8 > s_len`).
    let mut bad = good.clone();
    bad[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(zstd_decompress(&bad, data.len()).is_err());
    // A truncated frame (c_len intact, bytes chopped off).
    assert!(zstd_decompress(&good[..8 + 4], data.len()).is_err());
    // An invalid level in the header (C: "a strong indicator of data
    // corruption") — e.g. RESERVE (101) and AUTO (251).
    let mut bad_level = good.clone();
    let lvl = u32::from_be_bytes([bad_level[4], bad_level[5], bad_level[6], bad_level[7]]);
    for bad in [101u8, 251, 200] {
        bad_level[4..8]
            .copy_from_slice(&(((bad as u32) << 24) | (lvl & 0x00FF_FFFF)).to_be_bytes());
        assert!(
            zstd_decompress(&bad_level, data.len()).is_err(),
            "invalid level {bad} in header must fail"
        );
    }
    // A wrong expected (logical) length: the frame must expand to exactly
    // `out_len`.
    assert!(zstd_decompress(&good, data.len() + 1).is_err());
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_trailing_bytes_after_frame_are_tolerated() {
    // The C reader reads exactly `c_len` frame bytes; padding after the
    // frame (e.g. block-alignment slack) is **tolerated**.
    let data: Vec<u8> = (0..256u16).map(|i| (i % 7) as u8).collect();
    let good = zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT).expect("compressible");
    let mut padded = good.clone();
    padded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let decoded = zstd_decompress(&padded, data.len()).expect("padding is tolerated");
    assert_eq!(decoded, data);
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_legacy_header_variants_decode_identically() {
    // `zfs_get_hdrmeta` handles all four zero-byte positions of the
    // historical bitfield layouts. Pin the decode of the two layouts
    // actually observed in the wild (both decode to level 3, ZSTD
    // version 1.4.5 = 0x0028A5):
    //   - current writer: on-disk [03, 00, 28, A5] (zero at bit 16);
    //   - big-endian legacy: on-disk [00, 28, A5, 03] (zero at bit 24).
    assert_eq!(
        zstd_get_hdrmeta(0x0300_28A5),
        (3, 0x0028A5),
        "current layout must decode to (3, 0x28A5)"
    );
    assert_eq!(
        zstd_get_hdrmeta(0x0028_A503),
        (3, 0x0028A5),
        "big-endian legacy layout must decode to (3, 0x28A5)"
    );
    // And the two unobserved positions (the C `default`-adjacent cases):
    // golden vectors pinning the exact C formulas for shifts 0 and 1
    // (the zero byte is at bit 0 / bit 8 respectively; the decode is
    // per the C `case 0` / `case 1` arms, checked against the C oracle
    // in the integration test).
    assert_eq!(zstd_get_hdrmeta(0x0929_1B00), (9, 0x001B_29)); // shift 0
    assert_eq!(zstd_get_hdrmeta(0x0129_0009), (9, 0x0029_01)); // shift 1
                                                               // No zero byte at all → (0, 0), as in the C `default` arm.
    assert_eq!(zstd_get_hdrmeta(0xFFFF_FFFF), (0, 0));

    // End-to-end: a block written by the current writer, with its header
    // swapped to the big-endian legacy layout, must still decode (this is
    // what a big-endian kernel's blocks look like to our reader).
    let data: Vec<u8> = (0..256u16).map(|i| (i % 11) as u8).collect();
    let block = zstd_compress(&data, 3).expect("compressible");
    let mut legacy = block.clone();
    legacy[4..8].copy_from_slice(&0x0028_A503u32.to_be_bytes());
    let (c, l, v) = zstd_header(&legacy).expect("header parses");
    assert_eq!((c, l, v), (c, 3, 0x0028A5));
    let decoded = zstd_decompress(&legacy, data.len()).expect("legacy block decodes");
    assert_eq!(decoded, data);
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_enum_to_level_table_matches_c() {
    // The exact `zstd_levels[]` mapping of `module/zstd/zfs_zstd.c`.
    // 1..=19: identity.
    for level in 1..=19u8 {
        assert_eq!(zstd_enum_to_level(level), Some(level as i16));
    }
    // 103..=123: the FAST_N levels → negative libzstd levels, in table
    // order (FAST_1..10 → -1..-10, then the -20..-100 steps, -500, -1000).
    let fast = [
        (103u8, -1i16),
        (104, -2),
        (105, -3),
        (106, -4),
        (107, -5),
        (108, -6),
        (109, -7),
        (110, -8),
        (111, -9),
        (112, -10),
        (113, -20),
        (114, -30),
        (115, -40),
        (116, -50),
        (117, -60),
        (118, -70),
        (119, -80),
        (120, -90),
        (121, -100),
        (122, -500),
        (123, -1000),
    ];
    for (level, expected) in fast {
        assert_eq!(zstd_enum_to_level(level), Some(expected));
    }
    // Everything else is invalid (C: `zstd_enum_to_level` returns error).
    let invalid: Vec<u8> = (0..=255u8)
        .filter(|&l| !((1..=19).contains(&l) || (103..=123).contains(&l)))
        .collect();
    assert!(
        !invalid.is_empty(),
        "sanity: the invalid range is non-empty"
    );
    for level in invalid {
        assert_eq!(
            zstd_enum_to_level(level),
            None,
            "level {level} must be invalid"
        );
    }
}

#[test]
#[cfg(feature = "zstd")]
fn zstd_level_variants_roundtrip() {
    // Different levels (including a FAST level) produce different (valid)
    // frames but identical decompressed data; the header must store the
    // **enum** level, which the reader decodes back.
    let data: Vec<u8> = (0..8192u16).map(|i| (i % 31) as u8).collect();
    for level in [1u8, ZIO_ZSTD_LEVEL_DEFAULT, 9, 19, 103] {
        let block = zstd_compress(&data, level).expect("compressible at any level");
        let (_, l, _) = zstd_header(&block).expect("header parses");
        assert_eq!(l, level, "header must store the enum level");
        let decoded = zstd_decompress(&block, data.len()).expect("decodes at any level");
        assert_eq!(decoded, data, "level {level} must round-trip exactly");
    }
}

// ── zstd property tests (opt-in, std-only `zstd` feature) ───────

#[cfg(feature = "zstd")]
mod zstd_proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Property gate: random payloads 1..=64 KiB encode → decode to
        /// the identical bytes, and the header always decodes to a valid
        /// (level, version). (Capped at 64 KiB so the default 256
        /// proptest cases stay fast with the pure-Rust level-3 codec.)
        #[test]
        fn zstd_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
            use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;

            // SplitMix64 — cheap deterministic pseudo-random payload.
            let mut data = vec![0u8; len];
            let mut state = seed | 1;
            for b in data.iter_mut() {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                *b = z as u8;
            }
            let level = ZIO_ZSTD_LEVEL_DEFAULT;
            // C parity: a frame that does not fit in `s_len - 8` (small or
            // incompressible payload) → stored uncompressed. Either
            // outcome is valid; only the compressed path has further to
            // prove.
            if let Some(block) = zstd_compress(&data, level) {
                let (c, l, v) = zstd_header(&block).expect("header parses");
                prop_assert_eq!(l, level);
                prop_assert_eq!(v, ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
                prop_assert_eq!(c as usize, block.len() - ZSTD_HDR_LEN);
                prop_assert!(zstd_enum_to_level(l).is_some());
                let decoded = zstd_decompress(&block, data.len()).expect("decodes");
                prop_assert_eq!(decoded, data);
            }
        }
    }
}
