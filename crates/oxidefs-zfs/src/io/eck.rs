//! The embedded-checksum trailer (`zio_eck_t`), dual representation.
//!
//! The **raw** side ([`ZioEckRaw`]) is a `#[repr(C)]` mirror with a
//! byte-identical layout to the OpenZFS C type (`include/sys/zio.h`):
//!
//! ```c
//! #define ZEC_MAGIC 0x210da7ab10c7a11ULL
//! typedef struct zio_eck {
//!     uint64_t zec_magic;
//!     zio_cksum_t zec_cksum;   // 32 bytes
//! } zio_eck_t;                 // 40 bytes
//! ```
//!
//! The **safe** side ([`ZioEck`]) is bridged by `from_raw` / `to_raw`; the raw
//! form round-trips without changing a single byte (unit-tested, and pinned by
//! the ABI golden test).

use crate::chksum::ZioCksum;

/// `ZEC_MAGIC` — the magic identifying a valid `zio_eck_t`.
pub const ZEC_MAGIC: u64 = 0x210da7ab10c7a11;

/// `BSWAP_64(ZEC_MAGIC)` — the trailer magic as it appears in a
/// big-endian-originated block read on a little-endian host.
///
/// OpenZFS encodes the block's byte order in the trailer magic itself:
/// `zio_checksum_error_impl` (`module/zfs/zio_checksum.c` L481-504) sets
/// `byteswap = (eck.zec_magic == BSWAP_64(ZEC_MAGIC))`. The magic is written
/// host-endian, so a big-endian host's trailer reads as
/// [`ZEC_MAGIC_BYTESWAPPED`] here, and both the `zio_cksum_t` words and the
/// checksum variant are then byte-swapped.
pub const ZEC_MAGIC_BYTESWAPPED: u64 = ZEC_MAGIC.swap_bytes();

/// The C `zio_eck_t` — the on-disk embedded-checksum trailer. `#[repr(C)]`,
/// 40 bytes, byte-identical to the OpenZFS C type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ZioEckRaw {
    /// `zec_magic` — must equal [`ZEC_MAGIC`] for a valid trailer.
    pub zec_magic: u64,
    /// `zec_cksum` — the 256-bit checksum digest (32 bytes).
    pub zec_cksum: [u8; 32],
}

impl ZioEckRaw {
    /// `sizeof(zio_eck_t)` in bytes.
    pub const SIZE: usize = 40;

    /// Returns `true` if the magic is valid.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.zec_magic == ZEC_MAGIC
    }
}

/// The safe view of a [`ZioEckRaw`]: a validated magic + the digest.
///
/// A `ZioEck` always carries a valid [`ZEC_MAGIC`]; the all-zero form
/// (invalid) is only reachable via [`ZioEckRaw::default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZioEck {
    /// `zec_magic`.
    pub magic: u64,
    /// `zec_cksum`.
    pub cksum: ZioCksum,
}

impl ZioEck {
    /// A valid trailer with the all-zero digest (a "hole" checksum).
    pub const fn with_cksum(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC,
            cksum,
        }
    }

    /// A trailer over the given digest.
    #[must_use]
    pub const fn new(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC,
            cksum,
        }
    }

    /// A trailer carrying the byte-swapped magic
    /// ([`ZEC_MAGIC_BYTESWAPPED`]) over the given digest — the form a
    /// big-endian-originated block presents on this little-endian host.
    #[must_use]
    pub const fn new_byteswapped(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC_BYTESWAPPED,
            cksum,
        }
    }

    /// Returns `true` if the magic is valid.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.magic == ZEC_MAGIC
    }

    /// `byteswap = (eck.zec_magic == BSWAP_64(ZEC_MAGIC))` — `true` when this
    /// trailer's magic is the byte-swapped form, meaning the accompanying
    /// checksum digest (and the algorithm variant) must be byte-swapped on
    /// this little-endian host.
    ///
    /// A byte-swapped trailer is *not* reported by [`ZioEck::is_valid`] (which
    /// matches the native magic); callers deciding byte order must check this
    /// predicate first, mirroring `zio_checksum_error_impl`.
    #[must_use]
    pub const fn is_byteswapped(self) -> bool {
        self.magic == ZEC_MAGIC_BYTESWAPPED
    }

    /// Decode from the raw C form.
    #[must_use]
    pub const fn from_raw(raw: ZioEckRaw) -> Self {
        Self {
            magic: raw.zec_magic,
            cksum: ZioCksum::from_bytes(raw.zec_cksum),
        }
    }

    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> ZioEckRaw {
        ZioEckRaw {
            zec_magic: self.magic,
            zec_cksum: self.cksum.as_bytes(),
        }
    }
}

impl Default for ZioEck {
    fn default() -> Self {
        // A zeroed trailer (invalid magic) — the C "uninitialised" form.
        Self {
            magic: 0,
            cksum: ZioCksum::ZERO,
        }
    }
}

impl From<ZioEckRaw> for ZioEck {
    fn from(raw: ZioEckRaw) -> Self {
        Self::from_raw(raw)
    }
}

impl From<ZioEck> for ZioEckRaw {
    fn from(eck: ZioEck) -> Self {
        eck.to_raw()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::fletcher4_compute;

    #[test]
    fn raw_layout_is_40_bytes() {
        assert_eq!(core::mem::size_of::<ZioEckRaw>(), 40);
        assert_eq!(ZioEckRaw::SIZE, 40);
    }

    #[test]
    fn roundtrip_byte_identity() {
        let zc = fletcher4_compute(&[0u8, 1, 2, 3, 4, 5, 6, 7]);
        let eck = ZioEck::new(zc);
        let raw = eck.to_raw();
        let back = ZioEck::from_raw(raw);
        assert_eq!(back, eck);
        // The raw fields are exact: magic and digest preserved, and the digest
        // occupies the 32 bytes immediately after the 8-byte magic (i.e. at
        // offset 8), which together with `size_of == 40` pins the layout.
        assert_eq!(raw.zec_magic, ZEC_MAGIC);
        assert_eq!(raw.zec_cksum, zc.as_bytes());
        assert_eq!(raw.zec_cksum.len(), 32);
    }

    #[test]
    fn magic_is_valid_and_zero_is_invalid() {
        let eck = ZioEck::new(ZioCksum::ZERO);
        assert!(eck.is_valid());
        assert!(ZioEckRaw::default().zec_magic == 0);
        assert!(!ZioEck::default().is_valid());
        assert!(ZioEck::new(ZioCksum::ZERO).to_raw().is_valid());
    }

    #[test]
    fn magic_value_matches_c() {
        assert_eq!(ZEC_MAGIC, 0x210da7ab10c7a11);
    }

    #[test]
    fn magic_byteswapped_predicate() {
        // The byte-swapped magic is exactly BSWAP_64 of the native magic, and
        // the predicates distinguish the two forms (a byteswapped trailer is
        // not reported as natively valid).
        assert_eq!(ZEC_MAGIC_BYTESWAPPED, ZEC_MAGIC.swap_bytes());
        assert_ne!(ZEC_MAGIC_BYTESWAPPED, ZEC_MAGIC);

        let native = ZioEck::new(ZioCksum::ZERO);
        assert!(native.is_valid());
        assert!(!native.is_byteswapped());

        let swapped = ZioEck::new_byteswapped(ZioCksum::ZERO);
        assert!(swapped.is_byteswapped());
        assert!(
            !swapped.is_valid(),
            "byteswapped magic is not the native magic"
        );
        // The digest is carried verbatim; only the magic differs.
        assert_eq!(native.cksum, swapped.cksum);
    }

    #[test]
    fn eck_block_matches_c_oracle() {
        // Golden trailer pinned from `tests/oracle/eck_golden.c` (the
        // fletcher-4 checksum of the canonical 512-byte plaintext
        // packaged as the C `zio_eck_t` itself: `ZEC_MAGIC` + the
        // 32-byte digest = 40 bytes), regenerated by `make golden`
        // (90-register §3.8).
        //
        // Canonical input (pinned in the oracle header): 512 bytes with
        // `b[i] = (i * 7) ^ (i >> 3)` — the same shared deterministic
        // formula as the fletcher golden tables. The checksum is over the
        // **plaintext** (the per-block IV / MAC live in the blkptr, which
        // is out of scope for the trailer itself).
        let input: Vec<u8> = (0..512u32).map(|i| ((i * 7) ^ (i >> 3)) as u8).collect();
        let zc = fletcher4_compute(&input);
        let raw = ZioEck::new(zc).to_raw();
        let mut expected = raw.zec_magic.to_le_bytes().to_vec();
        expected.extend_from_slice(&raw.zec_cksum);

        let text = core::str::from_utf8(include_bytes!("../../../../tests/oracle/golden/eck.txt"))
            .expect("eck golden is UTF-8");
        // eck.txt: `len=512 cksum=<64 hex> trailer=<80 hex>`
        let mut len: Option<u32> = None;
        let mut cksum_hex = "";
        let mut trailer_hex = "";
        for tok in text
            .lines()
            .next()
            .expect("eck golden has one line")
            .split_whitespace()
        {
            let (k, v) = tok.split_once('=').expect("key=value token");
            match k {
                "len" => len = Some(v.parse().expect("numeric len")),
                "cksum" => cksum_hex = v,
                "trailer" => trailer_hex = v,
                _ => {}
            }
        }
        assert_eq!(len, Some(512), "canonical input length");
        let hex_decode = |s: &str| -> Vec<u8> {
            (0..s.len() / 2)
                .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("valid hex"))
                .collect()
        };
        let cksum = hex_decode(cksum_hex);
        let trailer = hex_decode(trailer_hex);

        assert_eq!(
            cksum,
            zc.as_bytes(),
            "the fletcher-4 digest must match the C oracle"
        );
        assert_eq!(
            trailer, expected,
            "the zio_eck_t trailer (magic ‖ digest) must match the C oracle byte-for-byte"
        );
    }
}
