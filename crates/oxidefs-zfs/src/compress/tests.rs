// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests for `compress`, split by codec.

use super::*;

mod common;
mod framework;
mod gzip;
mod lz4;
mod lzjb;
mod zle;
mod zstd;

// Mixed-codec property gates (kept in the facade: they span codecs).
mod compress_proptests {
    use super::*;
    use alloc::vec;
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
        /// Property gate (90-register §3.3/§3.5/§3.8): random *or*
        /// zero-heavy payloads of 1..=64 KiB encode → decode to the
        /// identical bytes. `None` is the C-parity store-uncompressed
        /// signal (the 12.5% bound) and is a valid outcome. Capped at
        /// 64 KiB so the default 256 proptest cases stay fast; the
        /// C-oracle golden vectors pin the exact on-disk block bytes
        /// (this gate proves decode-identity).
        #[test]
        fn zle_roundtrip_proptest(kind in 0usize..=1, len in 1usize..=64 * 1024, seed in any::<u64>()) {
            let data = if kind == 0 {
                stream(seed, len)
            } else {
                // Zero-heavy (the ZLE sweet spot): a non-zero every 4th byte.
                let s = stream(seed, (len + 3) / 4);
                let mut d = vec![0u8; len];
                for (i, b) in d.iter_mut().enumerate() {
                    if i % 4 == 0 {
                        *b = s[i / 4];
                    }
                }
                d
            };
            // As in C: data that cannot compress within `s_len -
            // (s_len >> 3)` is stored uncompressed — only the compressed
            // path has further to prove.
            if let Some(block) = zle_compress(&data) {
                let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
                prop_assert_eq!(decoded, data);
            }
        }

        #[test]
        fn lz4_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
            let data = stream(seed, len);
            let block = lz4_compress(&data).expect("non-empty data encodes");
            let decoded = lz4_decompress(&block, data.len()).expect("valid block decodes");
            prop_assert_eq!(decoded, data);
        }

        #[test]
        fn lzjb_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
            let data = stream(seed, len);
            // As in C: data that cannot compress within `s_len -
            // (s_len >> 3)` is stored uncompressed — only the compressed
            // path has further to prove.
            if let Some(block) = lzjb_compress(&data) {
                let decoded = lzjb_decompress(&block, data.len()).expect("valid block decodes");
                prop_assert_eq!(decoded, data);
            }
        }

        #[test]
        fn gzip_roundtrip_proptest(len in 1usize..=64 * 1024, seed in any::<u64>()) {
            let data = stream(seed, len);
            // Levels 1..=9 share one strategy (the level is a write-time
            // tuning knob, not part of the on-disk contract); 9 is the
            // highest. Level 0 (stored blocks) is pinned separately by
            // `gzip_level0_stored_roundtrip`.
            let block = gzip_compress(&data, 9).expect("non-empty data encodes");
            let decoded = gzip_decompress(&block, data.len()).expect("valid block decodes");
            prop_assert_eq!(decoded, data);
        }
    }
}
