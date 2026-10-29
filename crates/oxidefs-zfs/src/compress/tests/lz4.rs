// SPDX-License-Identifier: MIT OR Apache-2.0
//! lz4 tests.

use super::*;
use alloc::vec;

#[test]
fn lz4_compress_prefix_format() {
    let data = b"hello hello hello hello hello hello";
    let block = lz4_compress(data).expect("repetitive data compresses");
    let payload_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]) as usize;
    assert_eq!(block.len(), LZ4_PREFIX_LEN + payload_len);
    assert!(payload_len < data.len(), "repetitive data must shrink");
}

#[test]
fn lz4_roundtrip() {
    for len in [1usize, 2, 3, 4096, 65536] {
        let mut data = vec![0u8; len];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let block = lz4_compress(&data).expect("compressible data compresses");
        let decoded = lz4_decompress(&block, data.len()).expect("valid block decodes");
        assert_eq!(decoded, data);
    }
}

#[test]
fn lz4_empty_is_none() {
    assert!(lz4_compress(b"").is_none());
}

#[test]
fn lz4_rejects_corrupt_block() {
    let data = b"some compressible compressible data here";
    let mut block = lz4_compress(data).expect("compressible");
    // A size prefix that outruns the actual block.
    block[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(lz4_decompress(&block, data.len()).is_err());
    // A block too short to hold the prefix.
    assert!(lz4_decompress(&block[..2], data.len()).is_err());
    // A wrong expected (logical) length: the payload must expand to
    // exactly `out_len`.
    let good = lz4_compress(data).expect("compressible");
    assert!(lz4_decompress(&good, data.len() + 1).is_err());
}

#[test]
fn lz4_stored_size_compressed_block_rounds_up() {
    // A highly compressible 4 KiB block: the stored size is a multiple of
    // the 512 alloc unit, below the logical size, and the padded block
    // decodes back to the original logical bytes (the C round-trip).
    let mut data = vec![0u8; 4096];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i % 7) as u8;
    }
    let stored = lz4_stored_size(&data).expect("4 KiB compressible block stores LZ4");
    assert!(
        stored < data.len(),
        "the stored size must be below the logical size"
    );
    assert!(stored >= 512, "the stored size is at least the min alloc");
    assert_eq!(
        stored % 512,
        0,
        "the stored size is a whole number of alloc units"
    );
    // The caller writes the `lz4_compress` output padded to `stored`; that
    // padded block decodes to the original logical bytes.
    let mut block = lz4_compress(&data).expect("compressible");
    block.resize(stored, 0);
    let decoded = lz4_decompress(&block, data.len()).expect("padded block decodes");
    assert_eq!(decoded, data);
}

#[test]
fn lz4_stored_size_incompressible_is_none() {
    // Incompressible data cannot reach the 12.5% savings, so the block is
    // stored uncompressed (C `psize >= lsize` → `OFF`). A splitmix64
    // stream is high-entropy enough that LZ4 cannot reach the threshold.
    let data: Vec<u8> = (0..4096u64)
        .map(|i| {
            let mut z = i.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) as u8
        })
        .collect();
    assert!(
        lz4_stored_size(&data).is_none(),
        "incompressible data stores OFF"
    );
}

#[test]
fn lz4_stored_size_min_alloc_block_is_none() {
    // A 512-byte block that does compress still rounds up to the min
    // alloc (512) == the logical size, so C stores it uncompressed (OFF).
    assert!(lz4_stored_size(&[0u8; 512]).is_none());
    assert!(lz4_stored_size(&[1u8; 512]).is_none());
}
