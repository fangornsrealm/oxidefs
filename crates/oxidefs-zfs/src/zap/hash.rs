//! The ZAP name hash (C `zap_hash`, `module/zfs/zap_impl.c:230`).
//!
//! ZAP stores entries keyed by a 64-bit hash of the name (or u64 key) stirred
//! with a per-table salt. OpenZFS reads our entries with this exact function,
//! so it is the single highest interop risk in the layer: the algorithm, the
//! polynomial, and the low-bit mask must all match the C reference byte-for-
//! byte. Pinned here with known-vector tests (the handoff's golden vectors,
//! cross-checked against an independent implementation).
//!
//! The hash is a **reflected CRC64** (ECMA-182, polynomial
//! `0xC96C5795D7870F42`, the C `ZFS_CRC64_POLY`, `include/sys/dmu.h:1178`):
//! seed `h = salt`, then for each key byte (excluding the terminating NUL)
//! `h = (h >> 8) ^ crc64_table[(h ^ byte) & 0xFF]`. The table is built once
//! (C: `module/zfs/arc.c:1327`), the standard reflected-CRC recurrence
//! `ct = (ct >> 1) ^ ((ct & 1) ? POLY : 0)`, repeated 8× per `i`.
//!
//! Finally the low `64 - hashbits` bits are masked off
//! (`h &= ~((1 << (64 - hashbits)) - 1)`), where `hashbits` is 28 by default
//! and 48 when `ZAP_FLAG_HASH64` is set (deferred — we always use 28).

use super::abi::{ZAP_FLAG_HASH64, ZAP_HASHBITS_DEFAULT};

/// `ZFS_CRC64_POLY` — the reflected CRC64/ECMA-182 polynomial.
const ZFS_CRC64_POLY: u64 = 0xC9_6C57_95D7_870F_42;

/// Build the 256-entry reflected CRC64 table **at compile time** (M3
/// blocker). The C reference builds it once in `arc.c` and keeps it in a
/// global; the values are a pure function of the polynomial, so a `const`
/// lives in `.rodata` — better than C's runtime global: no per-call 2 KiB
/// value-local in every inlined `zap_hash_*` call site on the kernel's
/// 16 KiB task stack.
const fn build_crc64_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut i: usize = 0;
    while i < 256 {
        let mut ct = i as u64;
        let mut j: u32 = 0;
        while j < 8 {
            ct = (ct >> 1) ^ ((ct & 1) as u64 * ZFS_CRC64_POLY);
            j += 1;
        }
        table[i] = ct;
        i += 1;
    }
    table
}

/// The shared 256-entry reflected CRC64/ECMA-182 table (`.rodata`).
pub(crate) const CRC64_TABLE: [u64; 256] = build_crc64_table();

/// The number of significant hash bits: 48 if `ZAP_FLAG_HASH64`, else 28.
///
/// The C `zap_hashbits(zap)` (`zap_impl.c`): `ZAP_FLAG_HASH64` → 48, else 28.
#[must_use]
pub fn zap_hashbits(flags: u64) -> u32 {
    if flags & ZAP_FLAG_HASH64 != 0 {
        48
    } else {
        ZAP_HASHBITS_DEFAULT
    }
}

/// Compute the ZAP hash of a **string** key (the C `zap_hash` for a name).
///
/// The hash covers only the bytes up to the first NUL (C: `len =
/// zn->zn_key_norm_numints - 1`, i.e. `strlen(name)` — "We previously stored
/// the terminating null on disk, but didn't hash it, so we need to continue
/// to not hash it", `zap_impl.c`). A key with embedded NULs therefore hashes
/// as its C-string prefix, which is exactly how C treats it.
/// The low `64 - hashbits` bits are cleared, so the result only depends on the
/// top `hashbits` bits.
#[must_use]
pub fn zap_hash_str(name: &[u8], salt: u64, flags: u64) -> u64 {
    let table = &CRC64_TABLE;
    let mut h = salt;
    for &b in name {
        if b == 0 {
            break; // C stops at the first NUL (strlen semantics)
        }
        h = (h >> 8) ^ table[((h ^ b as u64) & 0xFF) as usize] as u64;
    }
    let bits = zap_hashbits(flags) as u32;
    if bits == 64 {
        h
    } else {
        h & !((1u64 << (64 - bits)) - 1)
    }
}

/// Compute the ZAP hash of a **u64** key (`ZAP_FLAG_UINT64_KEY` feature ZAPs).
///
/// The C `zap_hash` for an integer key walks the key's bytes little-endian
/// (each u64 word, byte by byte), the same `h = (h>>8) ^ table[(h^b)&0xFF]`
/// step, then applies the same low-bit mask.
#[must_use]
pub fn zap_hash_u64(key: u64, salt: u64, flags: u64) -> u64 {
    let table = &CRC64_TABLE;
    let mut h = salt;
    for &b in key.to_le_bytes().iter() {
        h = (h >> 8) ^ table[((h ^ b as u64) & 0xFF) as usize] as u64;
    }
    let bits = zap_hashbits(flags) as u32;
    if bits == 64 {
        h
    } else {
        h & !((1u64 << (64 - bits)) - 1)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// The handoff's independently-verified golden vectors (raw, pre-mask).
    fn raw_str(name: &[u8], salt: u64) -> u64 {
        let table = &CRC64_TABLE;
        let mut h = salt;
        for &b in name {
            h = (h >> 8) ^ table[((h ^ b as u64) & 0xFF) as usize] as u64;
        }
        h
    }

    #[test]
    fn table_shape_and_zero_seed() {
        let t = &CRC64_TABLE;
        // t[0] is always 0 (seed 0 never diverges). The rest of the table's
        // correctness is pinned by the known-vector tests below (which are
        // sensitive to every entry that a name byte exercises).
        assert_eq!(t[0], 0);
        assert!(t.iter().any(|&x| x != 0), "table is non-trivial");
    }

    #[test]
    fn known_vectors_match_openzfs() {
        // (name, salt) → raw hash, cross-checked against an independent impl.
        assert_eq!(raw_str(b"zfs", 0x1234567890), 0xd5c2f2f1bef6a1e4);
        assert_eq!(raw_str(b"com.sun.arc", 42), 0x52864b1b9d6a3d60);
        assert_eq!(raw_str(b"", 7), 0x7);
        assert_eq!(
            raw_str(b"prop.com.example.x", 0xdeadbeefcafe1234),
            0xfa5a4ad21f90043b
        );
    }

    #[test]
    fn mask_clears_low_bits() {
        // Default (28 hash bits): the low 36 bits are cleared.
        let h = zap_hash_str(b"zfs", 0x1234567890, 0);
        assert_eq!(h, 0xd5c2f2f000000000);
        assert_eq!(h & 0x0FFFFFFFF, 0);
        // Empty name: hash == salt, masked.
        assert_eq!(zap_hash_str(b"", 7, 0), 0);
    }

    #[test]
    fn u64_key_hash_is_deterministic() {
        let salt = 0x1234567890abcdef;
        let a = zap_hash_u64(0xdeadbeefcafe1234, salt, 0);
        let b = zap_hash_u64(0xdeadbeefcafe1234, salt, 0);
        assert_eq!(a, b);
        assert_eq!(a & 0x0FFFFFFFF, 0, "28-bit mask applied");
    }

    #[test]
    fn hashbits_respects_flag() {
        assert_eq!(zap_hashbits(0), 28);
        assert_eq!(zap_hashbits(1 << 0), 48, "ZAP_FLAG_HASH64 → 48");
        assert_eq!(zap_hashbits(0) as u64, ZAP_HASHBITS_DEFAULT as u64);
    }
}
