//! # Compression: the option surface (known, not implemented)
//!
//! This module ports the `zio_compress` option surface from
//! `include/sys/zio_compress.h`. Per the layer rules (rules #6, #8):
//!
//! - The **full option surface** is known and recognized (every enum value is
//!   representable and decodable from the raw C value).
//! - **No compression transform is implemented now.** The slot is present in
//!   the transform pipeline and a compressed block (any algorithm other than
//!   "off") is **rejected** with OpenZFS-identical behaviour — never
//!   silently misread.
//!
//! The `ZioCompress` values are ABI (they appear in `blkptr_t` /
//! `dsl_dataset_t`) and are pinned by the ABI test.

use core::fmt;

/// The `zio_compress` option (`include/sys/zio_compress.h`), exact C values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioCompress {
    /// Inherit the compression from the parent (resolution marker).
    Inherit = 0,
    /// Compression "on" (resolved to the pool's default algorithm).
    On = 1,
    /// Compression "off" (no compression / identity) — the only value with no
    /// transform.
    Off = 2,
    /// lzjb (known; not implemented — rejected).
    Lzjb = 3,
    /// Empty (known; not implemented — rejected).
    Empty = 4,
    /// gzip level 1 (known; not implemented — rejected).
    Gzip1 = 5,
    /// gzip level 2 (known; not implemented — rejected).
    Gzip2 = 6,
    /// gzip level 3 (known; not implemented — rejected).
    Gzip3 = 7,
    /// gzip level 4 (known; not implemented — rejected).
    Gzip4 = 8,
    /// gzip level 5 (known; not implemented — rejected).
    Gzip5 = 9,
    /// gzip level 6 (known; not implemented — rejected).
    Gzip6 = 10,
    /// gzip level 7 (known; not implemented — rejected).
    Gzip8 = 11,
    /// gzip level 8 (known; not implemented — rejected).
    Gzip9 = 12,
    /// gzip level 9 (known; not implemented — rejected).
    Gzip10 = 13,
    /// ZLE (known; not implemented — rejected).
    Zle = 14,
    /// LZ4 (known; not implemented — rejected).
    Lz4 = 15,
    /// Zstandard (known; not implemented — rejected).
    Zstd = 16,
    /// Sentinel: the number of real compression values (not selectable).
    Functions = 17,
}

impl ZioCompress {
    /// The number of real compression values (the C `ZIO_COMPRESS_FUNCTIONS`).
    pub const FUNCTIONS: u8 = ZioCompress::Functions as u8;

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
            0 => ZioCompress::Inherit,
            1 => ZioCompress::On,
            2 => ZioCompress::Off,
            3 => ZioCompress::Lzjb,
            4 => ZioCompress::Empty,
            5 => ZioCompress::Gzip1,
            6 => ZioCompress::Gzip2,
            7 => ZioCompress::Gzip3,
            8 => ZioCompress::Gzip4,
            9 => ZioCompress::Gzip5,
            10 => ZioCompress::Gzip6,
            11 => ZioCompress::Gzip8,
            12 => ZioCompress::Gzip9,
            13 => ZioCompress::Gzip10,
            14 => ZioCompress::Zle,
            15 => ZioCompress::Lz4,
            16 => ZioCompress::Zstd,
            _ => return None,
        })
    }

    /// Returns `true` if this value is a *known* compression option.
    #[must_use]
    pub fn is_known(v: u8) -> bool {
        v < Self::FUNCTIONS
    }

    /// Returns `true` if this option requires an actual compression
    /// transform (i.e. it is not "off" / identity). All such options are
    /// currently **rejected** on the I/O path (none implemented).
    #[must_use]
    pub const fn needs_transform(self) -> bool {
        !matches!(self, ZioCompress::Off)
    }

    /// Returns `true` if a transform for this compression is **implemented**.
    ///
    /// Nothing is implemented yet, so this is always `false` (rule #8). A
    /// `no_std` crate-backed implementation (lz4 / zle / zstd) would flip the
    /// corresponding value to `true`.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        match self {
            ZioCompress::Off => true,
            _ => false,
        }
    }

    /// The OpenZFS name for this compression option.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioCompress::Inherit => "inherit",
            ZioCompress::On => "on",
            ZioCompress::Off => "off",
            ZioCompress::Lzjb => "lzjb",
            ZioCompress::Empty => "empty",
            ZioCompress::Gzip1 => "gzip-1",
            ZioCompress::Gzip2 => "gzip-2",
            ZioCompress::Gzip3 => "gzip-3",
            ZioCompress::Gzip4 => "gzip-4",
            ZioCompress::Gzip5 => "gzip-5",
            ZioCompress::Gzip6 => "gzip-6",
            ZioCompress::Gzip8 => "gzip-7",
            ZioCompress::Gzip9 => "gzip-8",
            ZioCompress::Gzip10 => "gzip-9",
            ZioCompress::Zle => "zle",
            ZioCompress::Lz4 => "lz4",
            ZioCompress::Zstd => "zstd",
            ZioCompress::Functions => "functions",
        }
    }
}

impl fmt::Display for ZioCompress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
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
    fn no_compression_is_implemented() {
        assert!(ZioCompress::Off.is_implemented());
        for v in [
            ZioCompress::Lzjb,
            ZioCompress::Empty,
            ZioCompress::Gzip1,
            ZioCompress::Zle,
            ZioCompress::Lz4,
            ZioCompress::Zstd,
        ] {
            assert!(!v.is_implemented(), "{} must be rejected", v.name());
            assert!(v.needs_transform(), "{} must need a transform", v.name());
        }
        assert!(!ZioCompress::Off.needs_transform());
    }
}
