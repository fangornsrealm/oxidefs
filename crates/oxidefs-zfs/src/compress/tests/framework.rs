// SPDX-License-Identifier: MIT OR Apache-2.0
//! Option-surface tests (enum values, `from_u8`, the implemented set).

use super::*;

#[test]
fn compress_enum_values_match_c() {
    assert_eq!(ZioCompress::Inherit.as_u8(), 0);
    assert_eq!(ZioCompress::On.as_u8(), 1);
    assert_eq!(ZioCompress::Off.as_u8(), 2);
    assert_eq!(ZioCompress::Lzjb.as_u8(), 3);
    assert_eq!(ZioCompress::Empty.as_u8(), 4);
    // gzip-1..gzip-9 == 5..=13
    assert_eq!(ZioCompress::Gzip1.as_u8(), 5);
    assert_eq!(ZioCompress::Gzip10.as_u8(), 13);
    assert_eq!(ZioCompress::Zle.as_u8(), 14);
    assert_eq!(ZioCompress::Lz4.as_u8(), 15);
    assert_eq!(ZioCompress::Zstd.as_u8(), 16);
    assert_eq!(ZioCompress::Functions.as_u8(), 17);
}

#[test]
fn compress_from_u8_roundtrip_and_reject() {
    for v in 0..17u8 {
        let c = ZioCompress::from_u8(v).expect("in-range value must be known");
        assert_eq!(c.as_u8(), v);
    }
    assert!(ZioCompress::from_u8(17).is_none());
    assert!(ZioCompress::from_u8(255).is_none());
}

#[test]
fn compression_implemented_set() {
    assert!(ZioCompress::Off.is_implemented());
    assert!(ZioCompress::Lz4.is_implemented());
    // zle + lzjb are pure-Rust (no `std`) and are implemented in every
    // build, including `no_std`.
    assert!(ZioCompress::Zle.is_implemented(), "zle must be implemented");
    assert!(
        ZioCompress::Lzjb.is_implemented(),
        "lzjb must be implemented"
    );
    // `zstd` is implemented only under the opt-in, std-only `zstd` feature;
    // in the `no_std` / default build it stays recognized-and-rejected.
    #[cfg(feature = "zstd")]
    assert!(
        ZioCompress::Zstd.is_implemented(),
        "zstd must be implemented when the `zstd` feature is enabled"
    );
    // `gzip` is a pure-Rust port (no `std` dependency), like zle + lzjb,
    // so all nine levels are implemented in every build, including
    // `no_std`.
    let gzip_variants = [
        ZioCompress::Gzip1,
        ZioCompress::Gzip2,
        ZioCompress::Gzip3,
        ZioCompress::Gzip4,
        ZioCompress::Gzip5,
        ZioCompress::Gzip6,
        ZioCompress::Gzip8,
        ZioCompress::Gzip9,
        ZioCompress::Gzip10,
    ];
    for v in gzip_variants {
        assert!(v.is_implemented(), "{} must be implemented", v.name());
    }
    // `empty` is a recognized-but-rejected special case in every build.
    assert!(
        !ZioCompress::Empty.is_implemented(),
        "empty must stay recognized-and-rejected"
    );
    #[cfg(not(feature = "zstd"))]
    assert!(
        !ZioCompress::Zstd.is_implemented(),
        "zstd must be rejected (feature off)"
    );
    assert!(!ZioCompress::Off.needs_transform());
    assert!(ZioCompress::Lz4.needs_transform());
}
