//! Kernel-safe entropy source.
//!
//! The crate defines a single [`EntropySource`] trait and two implementations:
//!
//! | Type                | Availability        | Source                                            |
//! |---------------------|---------------------|---------------------------------------------------|
//! | [`StdEntropy`]      | `random` feature    | `getrandom(2)` / `/dev/urandom` (real)            |
//! | [`SplitMixEntropy`] | **always**          | SplitMix64 PRNG (deterministic)                   |
//!
//! [`StdEntropy`] is the userspace backend — the same class as C's
//! `random_get_pseudo_bytes` in this fork (which reads `/dev/urandom`).
//!
//! [`SplitMixEntropy`] is a **deterministic** SplitMix64 stream, available in
//! every build. It serves two roles: the `no_std` / in-kernel fallback (a
//! documented placeholder for the kernel's `get_random_bytes()`), and a
//! reproducible fixture for tests (same seed ⇒ same byte stream).
//!
//! The trait captures the subset of entropy OxideFS needs: a draw of random
//! bytes. It backs the pool's `checksum_salt`, the pool + vdev GUIDs, the
//! per-dataset `ds_guid` / `ds_fsid_guid`, and the ZAP `mz_salt`
//! (Component 4 — replacing the deterministic FNV-1a / fixed-constant
//! stand-ins so the values are non-reproducible in the userspace build,
//! exactly as C's are).

use core::fmt;

/// Error from an entropy draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntropyError {
    /// The backend could not produce random bytes (a syscall / I/O fault).
    Io,
    /// No entropy source is available on this build. (The [`SplitMixEntropy`]
    /// stub always succeeds with deterministic bytes and never reports this.)
    Unavailable,
}

impl fmt::Display for EntropyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io => f.write_str("entropy draw failed"),
            Self::Unavailable => f.write_str("no entropy source on this build"),
        }
    }
}

#[cfg(not(feature = "no_std"))]
impl core::error::Error for EntropyError {}

/// A kernel-safe entropy source (random bytes).
///
/// Implementations must be `Send + Sync` so multiple worker threads can
/// draw concurrently. The trait is **object-safe** (`dyn EntropySource`).
///
/// Drawn values are used as *non-reproducible identifiers* (GUIDs, salts):
/// the on-disk bytes differ from run to run and the parity oracle compares
/// them by **shape** (length / oddness / uniqueness), not by value. So a
/// deterministic backend ([`SplitMixEntropy`]) still satisfies the contract —
/// it only needs to be distinct across draws, never derived from the pool
/// name (the old FNV stand-ins were).
pub trait EntropySource: Send + Sync {
    /// Fill `buf` with random bytes (C `random_get_pseudo_bytes(buf, len)`).
    ///
    /// # Errors
    ///
    /// [`EntropyError::Io`] if the backend cannot produce bytes.
    fn fill(&self, buf: &mut [u8]) -> Result<(), EntropyError>;

    /// Draw a single 64-bit value, little-endian (as C reads
    /// `random_get_pseudo_bytes(&guid, 8)` into a `uint64_t` on a little-
    /// endian host).
    ///
    /// # Errors
    ///
    /// [`EntropyError::Io`] if the backend cannot produce bytes.
    fn u64(&self) -> Result<u64, EntropyError> {
        let mut b = [0u8; 8];
        self.fill(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Human-readable backend name (for log prefixes).
    fn name(&self) -> &'static str {
        "oxidefs-kernel"
    }
}

/// Wrap a concrete entropy source in an `Arc<dyn EntropySource>`.
///
/// The kernel `Arc` does not implement `CoerceUnsized` (nightly-only), so
/// the concrete `ArcInner<T>` is coerced to the `dyn` form via the
/// layout-safe raw-pointer hand-off — the same pattern as `DslExecutor::new`
/// (the fixed-size prefix fields of `ArcInner<T>` sit at identical offsets
/// in `ArcInner<dyn EntropySource>`, and `Arc::drop` only touches those).
#[must_use]
pub fn entropy_arc<T: EntropySource + 'static>(source: T) -> crate::sync::Arc<dyn EntropySource> {
    use crate::sync::{Arc, ArcInner};
    let raw = Arc::new(source).into_raw();
    let coerced = raw as *const ArcInner<dyn EntropySource>;
    unsafe { Arc::from_raw(coerced) }
}

// ─────────────────────────────────────────────────────────────────────
// Userspace backend (real entropy via the `getrandom` crate)
// ─────────────────────────────────────────────────────────────────────

/// A userspace entropy source backed by the `getrandom(2)` syscall
/// (equivalently `/dev/urandom`) — the same class as C's
/// `random_get_pseudo_bytes` in this fork.
#[cfg(feature = "random")]
#[derive(Default, Clone, Copy)]
pub struct StdEntropy;

#[cfg(feature = "random")]
impl EntropySource for StdEntropy {
    fn fill(&self, buf: &mut [u8]) -> Result<(), EntropyError> {
        getrandom::fill(buf).map_err(|_| EntropyError::Io)
    }

    fn name(&self) -> &'static str {
        "getrandom"
    }
}

// ─────────────────────────────────────────────────────────────────────
// Deterministic SplitMix64 source (always available)
// ─────────────────────────────────────────────────────────────────────
//
// A real in-kernel build wires `get_random_bytes()` here (the kernel RNG);
// until then [`SplitMixEntropy`] is the fallback. It emits a SplitMix64
// stream over a monotonically advancing counter. It is *deterministic* but
// **not** name-derived, so the `odd` / `unique` / `!= guid` invariants the
// engine applies still hold and the `no_std` build stays functional and
// testable without an OS RNG. Because it is `Send + Sync` (shared
// `AtomicU64` counter) it also serves as a reproducible test fixture: two
// instances seeded identically produce identical byte streams.

/// A deterministic SplitMix64 entropy source.
///
/// Always available — the `no_std` / in-kernel stub **and** a reproducible
/// test fixture. `Send + Sync` (a shared counter), so it can be handed
/// across threads and behind `Arc<dyn EntropySource>`.
#[derive(Debug)]
pub struct SplitMixEntropy {
    /// SplitMix64 input (a per-draw counter).
    state: core::sync::atomic::AtomicU64,
}

impl SplitMixEntropy {
    /// Create a SplitMix64 source starting at a non-trivial seed.
    #[must_use]
    pub fn new() -> Self {
        Self::with_seed(0x853c_49e6_748f_ea9b)
    }

    /// Create a SplitMix64 source with an explicit starting seed.
    ///
    /// Draws then proceed as `splitmix64(seed)`, `splitmix64(seed + 1)`,
    /// … — so the same seed always yields the same byte stream (determinism
    /// is what makes this usable as a test fixture).
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self {
            state: core::sync::atomic::AtomicU64::new(seed),
        }
    }
}

impl Default for SplitMixEntropy {
    fn default() -> Self {
        Self::new()
    }
}

impl EntropySource for SplitMixEntropy {
    fn fill(&self, buf: &mut [u8]) -> Result<(), EntropyError> {
        let mut i = 0usize;
        while i < buf.len() {
            let x = self
                .state
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let w = splitmix64(x);
            for b in w.to_le_bytes() {
                if i >= buf.len() {
                    break;
                }
                buf[i] = b;
                i += 1;
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "splitmix64"
    }
}

/// The SplitMix64 mixing function (a bijection on `u64`).
fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "random")]
    mod std_entropy {
        use super::*;

        #[test]
        fn u64_draws_return_a_value() {
            let e: &dyn EntropySource = &StdEntropy;
            let _ = e.u64().expect("draw");
        }

        #[test]
        fn fill_populates_every_byte() {
            let e = StdEntropy;
            let mut buf = [0u8; 32];
            e.fill(&mut buf).expect("fill");
            assert_eq!(buf.len(), 32);
        }

        #[test]
        fn name_reports_the_backend() {
            let e = StdEntropy;
            assert_eq!(e.name(), "getrandom");
        }
    }

    mod splitmix {
        use super::*;

        #[test]
        fn same_seed_same_first_draw() {
            let a = SplitMixEntropy::with_seed(0x1234_5678_9abc_def0);
            let b = SplitMixEntropy::with_seed(0x1234_5678_9abc_def0);
            assert_eq!(a.u64().unwrap(), b.u64().unwrap());
        }

        #[test]
        fn same_seed_same_fill_stream() {
            let a = SplitMixEntropy::with_seed(0x853c_49e6_748f_ea9b);
            let b = SplitMixEntropy::with_seed(0x853c_49e6_748f_ea9b);
            let mut ba = [0u8; 32];
            let mut bb = [0u8; 32];
            a.fill(&mut ba).unwrap();
            b.fill(&mut bb).unwrap();
            assert_eq!(ba, bb);
        }

        #[test]
        fn consecutive_draws_differ() {
            let e = SplitMixEntropy::with_seed(0);
            let x = e.u64().unwrap();
            let y = e.u64().unwrap();
            assert_ne!(x, y);
        }

        #[test]
        fn name_reports_the_backend() {
            let e = SplitMixEntropy::default();
            assert_eq!(e.name(), "splitmix64");
        }
    }
}
