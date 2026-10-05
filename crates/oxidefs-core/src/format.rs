//! Display formatting helpers shared by the `opool` and `ofs` CLIs.
//!
//! These replicate the exact human-readable formatting that the OpenZFS
//! `zpool` / `zfs` commands produce, so our text output is byte-for-byte
//! identical to the reference implementation.
//!
//! - [`zfs_nicenum`] — port of `zfs_nicenum_format(ZFS_NICENUM_1024)` from
//!   `lib/libzutil/zutil_nicenum.c`.
//! - [`zfs_nicenum_bytes`] — port of `zfs_nicenum_format(ZFS_NICENUM_BYTES)`
//!   (the variant `zfs list` / `zfs get` use for size properties, where
//!   sub-1024 values render with a `B` suffix: `0` → `"0B"`).

use alloc::format;
use alloc::string::String;

/// Format a byte count the way OpenZFS `zfs_nicenum()` does: base-1024 with
/// units `"" K M G T P E`, at most 5 characters, and decimal precision chosen
/// as the highest of `{2, 1, 0}` whose rendering fits in 5 characters.
///
/// Examples:
/// - `0`            → `"0"`
/// - `5`            → `"5"`
/// - `24576`        → `"24K"`   (24 × 1024, an even multiple)
/// - `212032`       → `"207K"`  (207 × 1024, an even multiple)
/// - `1879048192`   → `"1.75G"` (1.75 × 1024³)
/// - `10239`        → `"10.0K"` (9.999K → rounded at 1 decimal)
pub fn zfs_nicenum(num: u64) -> String {
    nicenum(num, "")
}

/// Format a byte count the way OpenZFS `zfs list` / `zfs get` render size
/// properties (`ZFS_NICENUM_BYTES`): identical to [`zfs_nicenum`] except the
/// base unit is `"B"`, so sub-1024 values get a `B` suffix.
///
/// Examples:
/// - `0`     → `"0B"`
/// - `512`   → `"512B"`
/// - `24576` → `"24K"`
/// - `10239` → `"10.0K"`
pub fn zfs_nicenum_bytes(num: u64) -> String {
    nicenum(num, "B")
}

/// Shared implementation of [`zfs_nicenum`] / [`zfs_nicenum_bytes`];
/// `base_unit` is the unit for values below 1024 (C `units[ZFS_NICENUM_*][0]`).
fn nicenum(num: u64, base_unit: &str) -> String {
    const UNITS: [&str; 6] = ["K", "M", "G", "T", "P", "E"];
    const MAX_INDEX: usize = 6;
    const K: u64 = 1024;

    let mut n = num;
    let mut index = 0usize;
    while n >= K && index < MAX_INDEX {
        n /= K;
        index += 1;
    }
    let unit = if index == 0 {
        base_unit
    } else {
        UNITS[index - 1]
    };

    // An even multiple of the base is always shown without decimals.
    if index == 0 || num % K.pow(index as u32) == 0 {
        return format!("{n}{unit}");
    }

    // Otherwise pick the highest precision that still fits in 5 characters.
    #[cfg(not(feature = "no_std"))]
    {
        let val = num as f64 / K.pow(index as u32) as f64;
        for prec in (0..=2).rev() {
            let s = format!("{val:.prec$}{unit}");
            if s.len() <= 5 {
                return s;
            }
        }
        // `prec == 0` always fits (a whole number + one unit ≤ 5 chars), so
        // this fallback is unreachable; kept for a deterministic return.
        return format!("{val:.0}{unit}");
    }

    // `no_std` (in-kernel): the kernel `core` has no `f64` `Display`
    // (`no_fp_fmt_parse`), so render the same fixed-point value with integer
    // arithmetic (see `nicenum_int_tail`).
    #[cfg(feature = "no_std")]
    {
        return nicenum_int_tail(num, index, unit);
    }
}

/// Integer-arithmetic rendering of the fractional [`nicenum`] tail (the
/// `no_std` path). `num` must be in `[1024^index, 1024^(index+1))` and **not**
/// an even multiple of `1024^index` (the caller handles those), and `unit` is
/// the unit for `index`.
///
/// `rem / 1024^index` has a *finite* decimal expansion (power-of-two divisor),
/// so exact rounding at each precision is reproducible without floats
/// (round-half-even, matching `core`'s float formatting). Output is identical
/// to the float path; the only divergence is for `num > 2^53`, where
/// `num as f64` already loses precision.
///
/// Only called from the `no_std` `nicenum` path, so it is dead code in std
/// builds — except in std test builds, where the regression test below
/// exercises it directly.
#[cfg_attr(not(feature = "no_std"), allow(dead_code))]
fn nicenum_int_tail(num: u64, index: usize, unit: &str) -> String {
    const K: u64 = 1024;
    let den = K.pow(index as u32);
    let (base, rem) = (num / den, num % den);
    let digits = |n: u128| {
        let mut c = 1;
        let mut x = n;
        while x >= 10 {
            x /= 10;
            c += 1;
        }
        c
    };
    for prec in (0..=2).rev() {
        let scale = 10u128.pow(prec as u32);
        // `frac` = `rem * 10^prec / den`, correctly rounded.
        let q = rem as u128 * scale * 10;
        let d_full = q / den as u128; // first `prec + 1` fractional digits
        let d = (d_full % 10) as u8; // the digit just past the cutoff
        let has_more = q % den as u128 != 0; // non-zero digits beyond `d`
        let mut frac = d_full / 10;
        if d > 5 || (d == 5 && (has_more || (base as u128 * scale + frac) % 2 == 1)) {
            frac += 1;
        }
        let total = base as u128 * scale + frac;
        let int_part = total / scale;
        let fits = if prec == 0 {
            digits(int_part) <= 4
        } else {
            digits(int_part) + 1 + prec <= 4
        };
        if !fits {
            continue;
        }
        if prec == 0 {
            return format!("{int_part}{unit}");
        }
        return format!("{int_part}.{0:01$}{unit}", total % scale, prec);
    }
    // Unreachable (`prec == 0` always fits); deterministic fallback.
    format!("{base}{unit}")
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn zero_and_small() {
        assert_eq!(zfs_nicenum(0), "0");
        assert_eq!(zfs_nicenum(1), "1");
        assert_eq!(zfs_nicenum(5), "5");
        assert_eq!(zfs_nicenum(1023), "1023");
    }

    #[test]
    fn even_multiples() {
        assert_eq!(zfs_nicenum(1024), "1K");
        assert_eq!(zfs_nicenum(24576), "24K");
        assert_eq!(zfs_nicenum(212032), "207K");
        assert_eq!(zfs_nicenum(1024 * 1024), "1M");
        assert_eq!(zfs_nicenum(1024u64.pow(3)), "1G");
    }

    #[test]
    fn fractional() {
        // 1.75 × 1024³, exact in binary.
        assert_eq!(zfs_nicenum(1879048192), "1.75G");
        // 9.999K → 10.0K (2 decimals don't fit, 1 decimal does).
        assert_eq!(zfs_nicenum(10239), "10.0K");
    }

    /// The in-kernel (`no_std`) build renders the fractional tail with integer
    /// arithmetic (`nicenum_int_tail`) because kernel `core` has no `f64`
    /// `Display`. Pin its equivalence to the float rendering above — covering
    /// the half-even rounding ties (`x.5`), the carry case (9.999 → 10.0) and
    /// the zero-padding case (7.00M) that a naive integer port gets wrong.
    #[test]
    fn no_std_int_tail_matches_float_rendering() {
        fn index_of(num: u64) -> usize {
            let mut n = num;
            let mut index = 0usize;
            while n >= 1024 && index < 6 {
                n /= 1024;
                index += 1;
            }
            index
        }
        let units = ["K", "M", "G", "T", "P", "E"];
        let check = |num: u64| {
            let index = index_of(num);
            assert!(
                index >= 1 && num % 1024u64.pow(index as u32) != 0,
                "test case must be fractional"
            );
            assert_eq!(
                nicenum_int_tail(num, index, units[index - 1]),
                nicenum(num, "B"),
                "num={num}"
            );
        };
        // Rounding ties (`.5`): half-even keeps `1012`/`1000`, rounds up `1023`.
        check(1036800); // 1012.5K
        check(1024512); // 1000.5K
        check(1048064); // 1023.5K
                        // Zero padding + carry + exact.
        check(7340033); // 7.00000095M -> 7.00M
        check(10239); // 9.999K -> 10.0K
        check(1879048192); // 1.75G exact
        check(212032); // 207.0625K -> 207K
        check(999 * 1024 + 511);
        check(1023 * 1024 + 512);
        // Broad sweep: fractional values across magnitudes, below 2^53 where
        // `num as f64` is still exact. Some sweep vectors land on an even
        // multiple of the unit (the float path then short-circuits to integer
        // rendering, already pinned by `even_multiples`); skip those.
        for e in 10u32..53u32 {
            let base = 1u64 << e;
            for s in [1u64, 7, 99, 123, 511, 1000, 4095, 65535, 100003, 409501] {
                let num = ((base as u128 + base as u128 / 2 * s as u128 / 10)
                    .min((1u128 << 53) - 1)) as u64;
                let index = index_of(num);
                if num % 1024u64.pow(index as u32) == 0 {
                    continue;
                }
                check(num);
            }
        }
    }

    #[test]
    fn live_pool_values() {
        // These are the exact values a fresh `tank` pool reports; the K0
        // parity gate depends on them matching `zfs list` / `zpool status`.
        assert_eq!(zfs_nicenum(212032), "207K"); // used
        assert_eq!(zfs_nicenum(1879048192), "1.75G"); // available
        assert_eq!(zfs_nicenum(24576), "24K"); // referenced
    }

    #[test]
    fn bytes_variant_sub_k() {
        // ZFS_NICENUM_BYTES: sub-1024 values get a `B` suffix, including 0.
        assert_eq!(zfs_nicenum_bytes(0), "0B");
        assert_eq!(zfs_nicenum_bytes(1), "1B");
        assert_eq!(zfs_nicenum_bytes(512), "512B");
        assert_eq!(zfs_nicenum_bytes(1023), "1023B");
    }

    #[test]
    fn bytes_variant_at_and_above_k_matches_nicenum() {
        assert_eq!(zfs_nicenum_bytes(1024), "1K");
        assert_eq!(zfs_nicenum_bytes(24576), "24K");
        assert_eq!(zfs_nicenum_bytes(212032), "207K");
        assert_eq!(zfs_nicenum_bytes(1024 * 1024), "1M");
        assert_eq!(zfs_nicenum_bytes(1879048192), "1.75G");
        assert_eq!(zfs_nicenum_bytes(10239), "10.0K");
    }

    #[test]
    fn near_u64_max_pins_f64_precision_loss() {
        // The `f64` conversion loses precision near `u64::MAX` (53-bit
        // mantissa), so pin the rendered output for boundary values:
        // these must stay stable even if the rounding path changes.
        // u64::MAX = 2^64-1 → rounds to 2^64 in f64 → 16.0; "16.00E" is 6
        // chars, so precision drops to 1 → "16.0E".
        assert_eq!(zfs_nicenum(u64::MAX), "16.0E");
        // 2^60-1 → rounds to 2^60 in f64 → 1024.0; "1024.00P"/"1024.0P"
        // exceed 5 characters, so precision drops to 0 → "1024P".
        assert_eq!(zfs_nicenum(1024u64.pow(6) - 1), "1024P");
    }
}
