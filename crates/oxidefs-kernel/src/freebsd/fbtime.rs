//! FreeBSD time source.
//!
//! | Mode     | Monotonic             | Wall clock          |
//! |----------|-----------------------|---------------------|
//! | userspace| `std::time::Instant`  | `std::time::SystemTime` |
//! | in-kernel| `nanouptime()` (C)    | `getnanotime()` (C)   |
//!
//! C reference (ZFS SPL): `include/os/freebsd/spl/sys/time.h`:
//! `gethrtime()` → `nanouptime(&ts)`; `gethrestime(ts)` → `getnanotime(ts)`.

use crate::time::TimeSource;
use core::fmt;

#[cfg(feature = "no_std")]
use super::ffi;

/// FreeBSD time source.
///
/// Userspace: `std::time::Instant` for monotonic, `std::time::SystemTime`
/// for wall-clock.
///
/// In-kernel: `nanouptime()` for monotonic (ns since boot), `getnanotime()`
/// for wall-clock (ns since Unix epoch).
pub struct FreeBsdTime {
    /// Monotonic origin (userspace only).
    #[cfg(not(feature = "no_std"))]
    origin: std::time::Instant,
}

impl FreeBsdTime {
    /// Create a new FreeBSD time source.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(feature = "no_std"))]
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for FreeBsdTime {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FreeBsdTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FreeBsdTime").finish()
    }
}

impl TimeSource for FreeBsdTime {
    fn monotonic_ns(&self) -> u64 {
        #[cfg(not(feature = "no_std"))]
        {
            let nanos = self.origin.elapsed().as_nanos();
            nanos.min(u64::MAX as u128) as u64
        }
        #[cfg(feature = "no_std")]
        {
            // C reference: `gethrtime()` → `nanouptime(&ts)` →
            // `(ts.tv_sec * NANOSEC) + ts.tv_nsec`.
            let mut ts = ffi::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `nanouptime` is a FreeBSD kernel function that
            // fills a `struct timespec` with the monotonic clock.
            unsafe {
                ffi::nanouptime(&mut ts);
            }
            (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64)
        }
    }

    fn wallclock_ns(&self) -> u64 {
        #[cfg(not(feature = "no_std"))]
        {
            use std::time::{SystemTime, UNIX_EPOCH};
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| {
                    let nanos = d.as_nanos();
                    nanos.min(u64::MAX as u128) as u64
                })
                .unwrap_or(0)
        }
        #[cfg(feature = "no_std")]
        {
            // C reference: `gethrestime(ts)` → `getnanotime(&ts)` →
            // `(ts.tv_sec * NANOSEC) + ts.tv_nsec`.
            let mut ts = ffi::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `getnanotime` is a FreeBSD kernel function that
            // fills a `struct timespec` with the wall-clock time.
            unsafe {
                ffi::getnanotime(&mut ts);
            }
            (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64)
        }
    }

    fn name(&self) -> &'static str {
        "freebsd"
    }
}
