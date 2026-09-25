//! Kernel time source.
//!
//! Kernel modules cannot use userspace `std::time` (no scheduler
//! available, no wall-clock syscall path).  Each OS provides its own
//! time primitives:
//!
//! | OS      | Monotonic source |
//! |---------|------------------|
//! | Linux   | `ktime_get_boottime_ns()` (C) or `core::time::Instant` (in-kernel Rust) |
//! | FreeBSD | `ktime` / `getboottime` / `timecounter_gettime` |
//!
//! This trait captures the subset of time that the OxideFS core needs:
//! a monotonic clock (for TXG commit deadlines, scrub progress,
//! timeouts) and a wall-clock (for on-disk metadata timestamps).

/// A kernel-safe time source.
///
/// Implementations must be `Send + Sync` so that multiple kernel
/// worker threads can query time concurrently.
pub trait TimeSource: Send + Sync {
    /// Monotonic time in nanoseconds since an arbitrary origin
    /// (boot time on most OSes).
    ///
    /// Used for relative measurements: TXG commit deadlines, scrub
    /// progress, timeouts, …
    fn monotonic_ns(&self) -> u64;

    /// Wall-clock time in nanoseconds since the Unix epoch
    /// (`1970-01-01T00:00:00Z`).
    ///
    /// Used for on-disk metadata (pool labels, snapshot timestamps,
    /// history records).
    fn wallclock_ns(&self) -> u64;

    /// Human-readable name of the backend (for log prefixes).
    fn name(&self) -> &'static str {
        "oxidefs-kernel"
    }
}

/// Extension: convenience conversions between `Duration` and `u64`
/// nanoseconds, with overflow saturation (kernel code must never panic
/// on overflow).
pub mod duration {
    use core::time::Duration;

    /// Convert a [`Duration`] to nanoseconds, saturating at `u64::MAX`.
    #[must_use]
    pub fn to_ns(d: Duration) -> u64 {
        d.as_secs()
            .saturating_mul(1_000_000_000)
            .saturating_add(d.subsec_nanos() as u64)
    }

    /// Convert nanoseconds back into a [`Duration`].
    #[must_use]
    pub fn from_ns(ns: u64) -> Duration {
        Duration::new(ns / 1_000_000_000, (ns % 1_000_000_000) as u32)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use core::time::Duration;

    struct FakeTime;
    impl TimeSource for FakeTime {
        fn monotonic_ns(&self) -> u64 {
            42
        }
        fn wallclock_ns(&self) -> u64 {
            1_700_000_000_000_000_000
        }
        fn name(&self) -> &'static str {
            "fake"
        }
    }

    #[test]
    fn fake_time_values() {
        let t = FakeTime;
        assert_eq!(t.monotonic_ns(), 42);
        assert_eq!(t.wallclock_ns(), 1_700_000_000_000_000_000);
    }

    #[test]
    fn duration_conversions() {
        let d = Duration::new(3, 500);
        assert_eq!(duration::to_ns(d), 3_000_000_500);
        assert_eq!(duration::from_ns(3_000_000_500), d);
    }

    #[test]
    fn duration_saturates() {
        // A very large duration should saturate, not panic.
        let huge = Duration::new(u64::MAX / 2, 0);
        let ns = duration::to_ns(huge);
        assert!(ns > 0);
    }

    #[test]
    fn duration_from_ns_zero() {
        let d = duration::from_ns(0);
        assert_eq!(d, Duration::ZERO);
    }

    #[test]
    fn time_source_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FakeTime>();
    }
}
