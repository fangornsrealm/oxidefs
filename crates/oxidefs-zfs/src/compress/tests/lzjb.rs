// SPDX-License-Identifier: MIT OR Apache-2.0
//! lzjb tests.

use super::common::hex;
use super::*;

#[test]
fn lzjb_roundtrip_repetitive() {
    // LZJB is a back-reference codec; highly repetitive data (long runs of
    // a short pattern) produces many copies and must round-trip exactly
    // and shrink well below the 12.5% bound.
    let unit = b"oxidefs compression block pattern ";
    let mut data = Vec::new();
    while data.len() < 4096 {
        data.extend_from_slice(unit);
    }
    data.truncate(4096);
    let block = lzjb_compress(&data).expect("repetitive data compresses");
    assert!(
        block.len() <= data.len() - (data.len() >> 3),
        "repetitive data must save >= 12.5%"
    );
    let decoded = lzjb_decompress(&block, data.len()).expect("valid block decodes");
    assert_eq!(decoded, data);
}

#[test]
fn lzjb_roundtrip_is_deterministic() {
    // Identical blocks must compress to the identical on-disk form (the
    // dedup invariant the C code's lempel zero-init exists to guarantee).
    let unit = b"abcabcabcabc";
    let mut data = Vec::new();
    while data.len() < 2048 {
        data.extend_from_slice(unit);
    }
    data.truncate(2048);
    let a = lzjb_compress(&data).expect("compressible");
    let b = lzjb_compress(&data).expect("compressible");
    assert_eq!(a, b, "lzjb must be byte-deterministic");
}

#[test]
fn lzjb_empty_is_none() {
    assert!(lzjb_compress(b"").is_none());
}

#[test]
fn lzjb_rejects_corrupt_block() {
    // Tokens are numbered from bit 0 (LSB first), so a copy in the first
    // slot means bit 0 of the copy map is set.
    // A copy token that reads past the block (needs 2 bytes for the copy,
    // but only 1 is present after the copy map).
    let block = [0b0000_0001u8, 0x1Fu8];
    assert!(lzjb_decompress(&block, 1).is_err());
    // A copy referencing a position before the output start:
    // offset 53 > dst 0 → `cpy = dst - offset < d_start`.
    let block = [0b0000_0001u8, 0x00u8, 0x35u8];
    assert!(lzjb_decompress(&block, 1).is_err());
    // Garbage that cannot fill the logical size.
    assert!(lzjb_decompress(&[0u8; 4], 64).is_err());
}

#[test]
fn lzjb_accepts_offset_zero_self_copy() {
    // C accepts `offset == 0`: `cpy = dst - 0 == dst` passes the
    // `cpy < d_start` check, and the copy copies each byte onto itself
    // (a no-op). Pin that faithful behaviour.
    let block = [0b0000_0001u8, 0x00u8, 0x00u8];
    let decoded = lzjb_decompress(&block, 1).expect("C accepts offset 0");
    assert_eq!(decoded, [0u8]);
}

#[test]
fn lzjb_matches_c_oracle() {
    // Golden vectors pinned from `tests/oracle/lzjb_golden.c` (a 1:1
    // port of `zfs_lzjb_compress_buf` / `zfs_lzjb_decompress_buf`,
    // `module/zfs/lzjb.c`), regenerated with `make golden`.
    //
    // Parity claim (90-register §3.4): **format + decompressed-data
    // identity**, NOT compressed-byte equality. The on-disk token
    // stream (copy-map groups of eight tokens, 6-bit match lengths
    // 3..=66, 10-bit offsets) is the interop contract — the C oracle's
    // compressed bytes must decode with the pure-Rust `lzjb_decompress`
    // to exactly the input (the direction that must interop).
    // Lempel-table seeding / match extension can differ by one token
    // between a faithful port and the kernel build without changing the
    // decoded data, so the compressed bytes are deliberately not
    // asserted equal (cf. the parity note at the top of this module).
    //
    // Canonical inputs (the oracle's `build_payload` formulas, mirrored
    // here so the two stay in sync via the golden file):
    //   repetitive_4k = "oxidefs compression block pattern " tiled to 4096
    //   abcabc_2k     = "abcabc" tiled to 2048
    fn lzjb_input(name: &str) -> Option<Vec<u8>> {
        match name {
            "repetitive_4k" => {
                let unit = b"oxidefs compression block pattern ";
                let mut v = Vec::with_capacity(4096);
                while v.len() < 4096 {
                    v.extend_from_slice(unit);
                }
                v.truncate(4096);
                Some(v)
            }
            "abcabc_2k" => {
                let unit = b"abcabc";
                let mut v = Vec::with_capacity(2048);
                while v.len() < 2048 {
                    v.extend_from_slice(unit);
                }
                v.truncate(2048);
                Some(v)
            }
            _ => None,
        }
    }

    let text = core::str::from_utf8(include_bytes!(
        "../../../../../tests/oracle/golden/lzjb.txt"
    ))
    .expect("lzjb golden is UTF-8");
    let mut vectors = 0;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut name = "";
        let mut slen = 0usize;
        let mut clen = 0usize;
        let mut compressed: Option<Vec<u8>> = None;
        for tok in line.split_whitespace() {
            let (k, v) = tok.split_once('=').expect("key=value token");
            match k {
                "name" => name = v,
                "slen" => slen = v.parse().expect("numeric slen"),
                "clen" => clen = v.parse().expect("numeric clen"),
                "compressed" => compressed = Some(hex(v)),
                "stored" => panic!("lzjb vector `{name}` is stored=1; it must compress"),
                _ => {}
            }
        }
        let compressed = compressed.expect("lzjb vector has compressed bytes");
        let input = lzjb_input(name).expect("canonical lzjb input");
        assert_eq!(input.len(), slen, "lzjb {name}: slen");
        assert_eq!(compressed.len(), clen, "lzjb {name}: clen");
        // The oracle only emits a vector when the block fit the
        // `zio_get_compression_max_size` bound (12.5% saved).
        assert!(
            clen <= slen - (slen >> 3),
            "lzjb {name}: clen within the 12.5% bound"
        );

        // Decode-identity (the interop contract): the C block decodes
        // with the Rust decoder to exactly the input.
        assert_eq!(
            lzjb_decompress(&compressed, input.len()).expect("C block decodes"),
            input,
            "lzjb {name}: C block must decode to the exact input"
        );
        // And the Rust encoder's own block round-trips (the encoder
        // side of the format contract).
        let block = lzjb_compress(&input).expect("lzjb compresses the canonical input");
        assert!(
            block.len() <= slen - (slen >> 3),
            "lzjb {name}: within the bound"
        );
        assert_eq!(
            lzjb_decompress(&block, input.len()).expect("our block decodes"),
            input,
            "lzjb {name}: our block must decode to the exact input"
        );
        vectors += 1;
    }
    assert!(vectors >= 2, "lzjb golden has the two canonical vectors");
}
