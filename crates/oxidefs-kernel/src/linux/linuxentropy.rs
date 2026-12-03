//! Linux entropy source.
//!
//! | Mode      | Source                                          |
//! |-----------|-------------------------------------------------|
//! | userspace | `StdEntropy` (`getrandom(2)` / `/dev/urandom`, the `random` feature) — same class as C's `random_get_pseudo_bytes`; falls back to `SplitMixEntropy` when the `random` feature is off |
//! | in-kernel | `get_random_bytes(buf, len)` (the SPL's own `random_get_pseudo_bytes` on Linux) |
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
//! the pool's `checksum_salt` / GUIDs.

use crate::random::{EntropyError, EntropySource, SplitMixEntropy};

/// Linux entropy source.
///
/// * **Userspace** — `StdEntropy` when the `random` feature is on
///   (the real `getrandom(2)` syscall, the same class as C's
///   `random_get_pseudo_bytes`); `SplitMixEntropy` (the deterministic
///   fixture) when it is off.
/// * **In-kernel** — `get_random_bytes` (the exact kernel RNG the C ZFS
///   port uses).
#[cfg_attr(feature = "no_std", allow(dead_code))]
#[derive(Debug)]
pub struct LinuxEntropySource {
    /// The userspace fallback (always present; the only path in userspace
    /// when the `random` feature is off).
    //
    // Dead in a `linux + random` userspace build (where `StdEntropy` is
    // used) and in a `no_std` build (where `get_random_bytes` is used);
    // live in a `linux` userspace build without the `random` feature.
    #[cfg_attr(all(feature = "random", not(feature = "no_std")), allow(dead_code))]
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
        #[cfg(feature = "no_std")]
        {
            // C reference: `random_get_pseudo_bytes(p, s)` =
            // `get_random_bytes(p, s)` on Linux.  The kernel always
            // succeeds (the CRNG is always available); a non-zero
            // return is mapped to `EntropyError::Io` for uniformity
            // with the trait contract.
            let r = unsafe { super::ffi::get_random_bytes(buf.as_mut_ptr(), buf.len()) };
            if r != 0 {
                return Err(EntropyError::Io);
            }
            Ok(())
        }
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
    }

    fn name(&self) -> &'static str {
        #[cfg(feature = "no_std")]
        {
            "get_random_bytes"
        }
        #[cfg(all(not(feature = "no_std"), feature = "random"))]
        {
            "getrandom"
        }
        #[cfg(all(not(feature = "no_std"), not(feature = "random")))]
        {
            "splitmix64 (userspace)"
        }
    }
}
