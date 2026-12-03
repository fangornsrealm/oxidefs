//! FreeBSD entropy source.
//!
//! | Mode      | Source                                          |
//! |-----------|-------------------------------------------------|
//! | userspace | `SplitMixEntropy` (deterministic, `core`-only)  |
//! | in-kernel | `arc4rand(buf, len, 0)` (C; the SPL's own `random_get_pseudo_bytes`) |
//!
//! C reference (ZFS SPL): `include/os/freebsd/spl/sys/random.h`:
//!
//! ```c
//! static inline int
//! random_get_pseudo_bytes(uint8_t *p, size_t s)
//! {
//! 	arc4rand(p, (int)s, 0);
//! 	return (0);
//! }
//! ```
//!
//! `arc4rand` is the FreeBSD kernel's embedded AES-CTR PRNG (see
//! `sys/prng.h`); it is the same source ZFS's `zio_crypt.c` uses for
//! IVs (`random_get_pseudo_bytes(iv, …)`), HKDF salts (`random_get_bytes`),
//! and the pool's `checksum_salt` / GUIDs.

use crate::random::{EntropyError, EntropySource, SplitMixEntropy};

/// FreeBSD entropy source.
///
/// * **Userspace** (`not no_std`): delegates to [`SplitMixEntropy`], the
///   same deterministic SplitMix64 stream the Linux backend uses as its
///   `no_std` fallback (kept available everywhere so both backends share
///   one test fixture).
/// * **In-kernel** (`no_std`): draws from `arc4rand` — the exact kernel
///   PRNG the C ZFS port uses (`random_get_pseudo_bytes`).
#[cfg_attr(feature = "no_std", allow(dead_code))]
#[derive(Debug)]
pub struct FreeBsdEntropySource {
    /// The deterministic fallback (always present; the only path in
    /// userspace).
    splitmix: SplitMixEntropy,
}

impl FreeBsdEntropySource {
    /// Create a new FreeBSD entropy source.
    #[must_use]
    pub fn new() -> Self {
        Self {
            splitmix: SplitMixEntropy::new(),
        }
    }
}

impl Default for FreeBsdEntropySource {
    fn default() -> Self {
        Self::new()
    }
}

impl EntropySource for FreeBsdEntropySource {
    fn fill(&self, buf: &mut [u8]) -> Result<(), EntropyError> {
        #[cfg(feature = "no_std")]
        {
            // C reference: `random_get_pseudo_bytes(p, s)` =
            // `arc4rand(p, (int)s, 0)`.  `arc4rand` returns 0 on success
            // and never fails in practice (the kernel always has a pool);
            // a non-zero return is mapped to `EntropyError::Io` for
            // uniformity with the trait contract.
            //
            // The `pool = 0` argument selects the kernel-wide pool (the
            // SPL always passes 0).
            let r = unsafe {
                super::ffi::arc4rand(buf.as_mut_ptr(), buf.len() as core::ffi::c_int, 0)
            };
            if r != 0 {
                return Err(EntropyError::Io);
            }
            Ok(())
        }
        #[cfg(not(feature = "no_std"))]
        {
            // Userspace: the same deterministic stream the Linux backend
            // uses as its `no_std` fallback (so test fixtures behave
            // identically on both OSes).
            self.splitmix.fill(buf)
        }
    }

    fn name(&self) -> &'static str {
        #[cfg(feature = "no_std")]
        {
            "arc4rand"
        }
        #[cfg(not(feature = "no_std"))]
        {
            "splitmix64 (userspace)"
        }
    }
}
