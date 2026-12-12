//! Linux entropy source.
//!
//! | Mode      | Source                                          |
//! |-----------|-------------------------------------------------|
//! | userspace | `StdEntropy` (`getrandom(2)` / `/dev/urandom`, the `random` feature) — same class as C's `random_get_pseudo_bytes`; falls back to `SplitMixEntropy` when the `random` feature is off |
//! | in-kernel | `SplitMixEntropy` (deterministic; the kmodule's C-shim does not export `get_random_bytes`) |
//!
//! C reference (ZFS SPL, Linux): `include/os/linux/spl/sys/random.h`:
//!
//! ```c
//! static inline int
//! random_get_pseudo_bytes(uint8_t *p, size_t s)
//! {
//! 	get_random_bytes(p, (u32)s);
//! 	return (0);
//! }
//! ```
//!
//! `get_random_bytes` is the Linux kernel's CRNG (see `include/linux/random.h`);
//! it is the same source ZFS's `zio_crypt.c` uses for IVs, HKDF salts, and
//! the pool's `checksum_salt` / GUIDs.  The OxideFS kmodule's C-shim
//! (`kernel/oxidefs-kmodule/`) does not export this symbol, so the in-kernel
//! path uses the deterministic `SplitMixEntropy` fixture — a kernel build that
//! needs a real CRNG should add a C-shim export
//! (`oxidefs_random_bytes(buf, len)` in `backend.c`) and route here.

use crate::random::{EntropyError, EntropySource, SplitMixEntropy};

/// Linux entropy source.
///
/// * **Userspace** — `StdEntropy` when the `random` feature is on
///   (the real `getrandom(2)` syscall, the same class as C's
///   `random_get_pseudo_bytes`); `SplitMixEntropy` (the deterministic
///   fixture) when it is off.
/// * **In-kernel** — `SplitMixEntropy` (deterministic; the C-shim's
///   allocator is the only kernel FFI surface this crate links against
///   — pulling in `get_random_bytes` would add a symbol the C-shim
///   does not export).
#[derive(Debug)]
pub struct LinuxEntropySource {
    /// The deterministic fallback (used in-kernel and in userspace when
    /// the `random` feature is off).
    splitmix: SplitMixEntropy,
}

impl LinuxEntropySource {
    /// Create a new Linux entropy source.
    #[must_use]
    pub fn new() -> Self {
        Self {
            splitmix: SplitMixEntropy::new(),
        }
    }
}

impl Default for LinuxEntropySource {
    fn default() -> Self {
        Self::new()
    }
}

impl EntropySource for LinuxEntropySource {
    fn fill(&self, buf: &mut [u8]) -> Result<(), EntropyError> {
        #[cfg(all(not(feature = "no_std"), feature = "random"))]
        {
            // Userspace with the `random` feature: the real `getrandom(2)`
            // syscall (the same class as C's `random_get_pseudo_bytes`).
            crate::random::StdEntropy.fill(buf)
        }
        #[cfg(all(not(feature = "no_std"), not(feature = "random")))]
        {
            // Userspace without the `random` feature: the deterministic
            // SplitMix64 fixture (same stream the FreeBSD backend uses).
            self.splitmix.fill(buf)
        }
        #[cfg(feature = "no_std")]
        {
            // In-kernel: the deterministic SplitMix64 fixture (the C-shim
            // does not export `get_random_bytes`; a kernel build must wire
            // a real `log`/RNG backend if it needs one — see
            // `oxidefs-kmodule` for the in-kernel `log` backend).
            self.splitmix.fill(buf)
        }
    }

    fn name(&self) -> &'static str {
        #[cfg(all(not(feature = "no_std"), feature = "random"))]
        {
            "getrandom"
        }
        #[cfg(all(not(feature = "no_std"), not(feature = "random")))]
        {
            "splitmix64 (userspace)"
        }
        #[cfg(feature = "no_std")]
        {
            "splitmix64 (kmod)"
        }
    }
}
