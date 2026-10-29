// SPDX-License-Identifier: MIT OR Apache-2.0
//! zle tests.

use super::*;
use alloc::vec;
use super::common::hex;

#[test]
fn zle_multichunk_decodes_correctly() {
    // Hardcoded block: [4 zeros, literal 1, then 14 x (3 zeros, literal X)
    // for X = 2..15] -> exactly 4 + 1 + 14 x 4 = 61 output bytes. This
    // pins the multi-chunk literal/zero interleave (the `src` advance in
    // the literal branch).
    let block = [
        0x43, 0x00, 0x01, 0x42, 0x00, 0x02, 0x42, 0x00, 0x03, 0x42, 0x00, 0x04, 0x42, 0x00,
        0x05, 0x42, 0x00, 0x06, 0x42, 0x00, 0x07, 0x42, 0x00, 0x08, 0x42, 0x00, 0x09, 0x42,
        0x00, 0x0a, 0x42, 0x00, 0x0b, 0x42, 0x00, 0x0c, 0x42, 0x00, 0x0d, 0x42, 0x00, 0x0e,
        0x42, 0x00, 0x0f,
    ];
    let decoded = zle_decompress(&block, 61).expect("valid block decodes");
    let mut expected = Vec::new();
    expected.extend_from_slice(&[0u8; 4]); // 4 zeros
    expected.push(1); // literal 1
    for x in 2..16 {
        expected.extend_from_slice(&[0u8; 3]);
        expected.push(x as u8);
    }
    assert_eq!(decoded, expected);
}

#[test]
fn zle_roundtrip_zero_heavy() {
    // ZLE is a zero-run eliminator; a block that is mostly zeroes
    // (typical sparse data) must round-trip exactly and shrink.
    let mut data = vec![0u8; 4096];
    for i in 0..1024 {
        data[i * 4] = (i % 251) as u8; // scattered non-zero bytes
    }
    let block = zle_compress(&data).expect("zero-heavy data compresses");
    let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
    assert_eq!(decoded, data);
}

#[test]
fn zle_roundtrip_literal_heavy() {
    // A block with runs of non-zero bytes (literal runs) must also
    // round-trip exactly.
    let mut data = vec![0u8; 1024];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i % 5) + 1) as u8; // 1,2,3,4,5 repeating (no zero pairs)
    }
    let block = zle_compress(&data);
    if let Some(block) = block {
        let decoded = zle_decompress(&block, data.len()).expect("valid block decodes");
        assert_eq!(decoded, data);
    }
}

#[test]
fn zle_empty_is_none() {
    assert!(zle_compress(b"").is_none());
}

#[test]
fn zle_exact_bytes_pin() {
    // Pin the exact on-disk bytes for a known input (n = 64):
    //   100 zero bytes → zero run: b = 100 - 1 + 64 = 163 (0xA3), no payload
    //   4 literal      → b = 4 - 1 = 3 (0x03), payload "abcd"
    // expected block: [0xA3, 0x03, 'a', 'b', 'c', 'd']
    //
    // (The input must be large enough that C's literal-chunk capacity
    // guard `d_end - dst < n` does not fire: with `d_len = s_len -
    // (s_len >> 3)`, a 12-byte input would leave only 9 bytes of room
    // after the zero-run chunk and OpenZFS would store it uncompressed —
    // `zle_compress` returns `None` there, faithful to
    // `return (src == s_end ? ... : s_len)`.)
    let mut data = vec![0u8; 100];
    data.extend_from_slice(b"abcd");
    let block = zle_compress(&data).expect("small compressible data fits");
    assert_eq!(block, [0xA3, 0x03, b'a', b'b', b'c', b'd']);
    // And it decodes back to exactly the original.
    assert_eq!(zle_decompress(&block, data.len()).unwrap(), data);
}

#[test]
fn zle_matches_c_oracle() {
    // Golden vectors pinned from `tests/oracle/zle_golden.c` (a 1:1 port
    // of `zfs_zle_compress_buf` / `zfs_zle_decompress_buf`,
    // `module/zfs/zle.c`, threshold `n = 64`), regenerated with
    // `make golden`.
    //
    // Parity claim (90-register §3.3): **byte-for-byte**. ZLE is fully
    // deterministic (no Lempel table, no level tuning), so the Rust
    // `zle_compress` output must equal the C oracle's compressed bytes
    // exactly, and each C block must decode back to the exact input.
    //
    // Canonical inputs (the oracle's `build_payload` formulas, mirrored
    // here so the two stay in sync via the golden file):
    //   zeros_abcd      = 100 zeroes + "abcd"
    //   zero_boundary   = 63 zeroes, 0x01, 64 zeroes
    //   fourk_zeroheavy = 4096 bytes, byte n = (n/4) % 251 if 4 | n
    fn zle_input(name: &str) -> Option<Vec<u8>> {
        match name {
            "zeros_abcd" => {
                let mut v = vec![0u8; 100];
                v.extend_from_slice(b"abcd");
                Some(v)
            }
            "zero_boundary" => {
                let mut v = vec![0u8; 63];
                v.push(0x01);
                v.extend(std::iter::repeat(0u8).take(64));
                Some(v)
            }
            "fourk_zeroheavy" => Some(
                (0..4096u32)
                    .map(|n| if n % 4 == 0 { ((n / 4) % 251) as u8 } else { 0 })
                    .collect(),
            ),
            _ => None,
        }
    }

    let text = core::str::from_utf8(include_bytes!("../../../../../tests/oracle/golden/zle.txt"))
        .expect("zle golden is UTF-8");
    let mut vectors = 0;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut name = "";
        let mut slen = 0usize;
        let mut compressed: Option<Vec<u8>> = None;
        for tok in line.split_whitespace() {
            let (k, v) = tok.split_once('=').expect("key=value token");
            match k {
                "name" => name = v,
                "slen" => slen = v.parse().expect("numeric slen"),
                "compressed" => compressed = Some(hex(v)),
                "stored" => panic!("zle vector `{name}` is stored=1; it must compress"),
                _ => {}
            }
        }
        let compressed = compressed.expect("zle vector has compressed bytes");
        let input = zle_input(name).expect("canonical zle input");
        assert_eq!(input.len(), slen, "zle {name}: slen");

        let block = zle_compress(&input).expect("zle compresses the canonical input");
        assert_eq!(
            block, compressed,
            "zle {name}: compressed bytes must match the C oracle byte-for-byte"
        );
        assert_eq!(
            zle_decompress(&compressed, input.len()).expect("C block decodes"),
            input,
            "zle {name}: C block must decode to the exact input"
        );
        vectors += 1;
    }
    assert!(vectors >= 3, "zle golden has the three canonical vectors");
}

#[test]
fn zle_rejects_corrupt_block() {
    // A zero run that would overflow the logical size.
    // b = 255 → 255 - 1 + 1 = 255 zero bytes; out_len of 10 is far too
    // small, so the stream must be rejected.
    assert!(zle_decompress(&[255u8], 10).is_err());
    // A literal run that runs past the block.
    assert!(zle_decompress(&[0x05u8, b'a', b'b'], 3).is_err());
    // A stream that does not fill exactly out_len.
    assert!(zle_decompress(&[0x02u8, b'a', b'b', b'c'], 5).is_err());
}
