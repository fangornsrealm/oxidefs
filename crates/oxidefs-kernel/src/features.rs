//! Kernel feature probes.
//!
//! Each OS kernel exposes a different set of capabilities to a module.
//! Rather than hard-coding `#[cfg(target_os = "...")]` checks throughout
//! the codebase, this trait lets callers query the active backend for
//! the features it actually provides.
//!
//! The trait is **read-only**: it reports capabilities but does not
//! perform I/O itself.  Concrete I/O goes through the `MemAllocator`,
//! `KernelLogger`, `TimeSource`, and `sync` modules.
//!
//! # Example
//!
//! ```ignore
//! use oxidefs_kernel::features::KernelFeatures;
//!
//! let feats: &dyn KernelFeatures = &svc.features;
//! if feats.has_block_io() {
//!     // Use the kernel's block I/O path for vdev reads/writes.
//! } else {
//!     // Fall back to userspace `read(2)` / `write(2)`.
//! }
//! ```

/// A read-only probe interface over the capabilities of the host OS
/// kernel (or userspace environment, when running as a FUSE daemon).
///
/// All methods are `const`-friendly and infallible.  Implementations
/// must be `Send + Sync` so that the probe can be shared across kernel
/// worker threads.
pub trait KernelFeatures: Send + Sync {
    // ── Identity ────────────────────────────────────────────────────

    /// The OS name, e.g. `"linux"`, `"freebsd"`, `"redox"`.
    fn os_name(&self) -> &'static str;

    /// A human-readable kernel or platform version string,
    /// e.g. `"6.8.0-arch1-1"` or `"14.2-RELEASE"`.
    ///
    /// Returns `"userspace"` when running outside the kernel.
    fn os_version(&self) -> &'static str;

    /// `true` when running as an in-kernel module, `false` when
    /// running as a userspace daemon (FUSE path, CLI tests, …).
    fn is_kernel(&self) -> bool;

    // ── I/O capabilities ────────────────────────────────────────────

    /// The kernel provides a block-device I/O layer that can issue
    /// read/write operations against raw disks without going through
    /// a filesystem.
    ///
    /// * **Linux** — `true` (block layer, `blkdev_issue_*`).
    /// * **FreeBSD** — `true` (GEO / `bio_*`).
    /// * **Userspace** — `false` (I/O goes through `pread`/`pwrite`).
    fn has_block_io(&self) -> bool;

    /// The kernel supports **asynchronous** I/O: an I/O operation can
    /// be issued and completed on a different thread / softirq /
    /// taskqueue.
    ///
    /// * **Linux** — `true` (bio + workqueue).
    /// * **FreeBSD** — `true` (taskqueue + `g_iodone`).
    /// * **Userspace** — `false` (single-threaded `read`/`write`).
    fn has_async_io(&self) -> bool;

    /// The kernel provides **DMA-capable** memory (i.e. memory that
    /// can be mapped into a device's address space).
    ///
    /// On most server-class hardware this is `true`; on very
    /// constrained or virtualised environments it may be `false`.
    fn has_dma(&self) -> bool;

    /// The maximum size (bytes) of a single I/O operation the kernel
    /// will process atomically.  Larger requests must be split.
    ///
    /// Defaults to 1 MiB.  Backends should override with the true
    /// limit (e.g. Linux `BIO_MAX_VECS * PAGE_SIZE`, FreeBSD
    /// `MAXBSIZE`).
    fn max_io_size(&self) -> usize {
        1_048_576 // 1 MiB
    }

    /// The minimum byte-alignment for I/O offsets and lengths.
    ///
    /// Defaults to 512 (the historic sector size).  Modern disks
    /// often require 4096 (4 KiB); backends should return the true
    /// requirement.
    fn io_alignment(&self) -> usize {
        512
    }

    // ── Cryptographic acceleration ──────────────────────────────────

    /// The kernel (or hardware) provides a native **CRC-32C**
    /// implementation (SSE-4.2 `crc32` instruction or kernel
    /// crypto API).
    ///
    /// When `false`, the software fallback in `oxidefs-core` is used.
    fn has_native_crc32c(&self) -> bool {
        false
    }

    /// The kernel provides **SHA-256** hardware acceleration
    /// (e.g. ARMv8 Crypto Extensions, x86-64 SHA-NI, or the kernel
    /// crypto framework).
    fn has_native_sha256(&self) -> bool {
        false
    }

    /// The kernel provides **AES-128/256-GCM** hardware acceleration
    /// (e.g. x86-64 AES-NI, ARMv8 Crypto Extensions).
    fn has_native_aes_gcm(&self) -> bool {
        false
    }

    // ── Synchronisation ─────────────────────────────────────────────

    /// The kernel provides **preemption-safe** spin locks that can be
    /// held while the current thread may be rescheduled.
    ///
    /// * **Linux** — `true` (`spin_lock_irqsave` / `preempt_disable`).
    /// * **FreeBSD** — `true` (`sx_slock` / `mutex` with `M_SLEEP`).
    /// * **Userspace** — `true` (std `Mutex`, cooperative).
    fn has_preempt_safe_locks(&self) -> bool {
        true
    }

    /// The kernel supports **read-copy-update** (RCU) semantics for
    /// lock-free readers.
    ///
    /// * **Linux** — `true` (`rcu_read_lock` / `rcu_read_unlock`).
    /// * **FreeBSD** — `true` (`rcu_read_lock` / `rcu_read_unlock`).
    /// * **Userspace** — `false` (no RCU; use `RwLock` instead).
    fn has_rcu(&self) -> bool {
        false
    }

    // ── Device enumeration ──────────────────────────────────────────

    /// The kernel provides an API to enumerate block devices
    /// (e.g. Linux `/sys/class/block`, FreeBSD `devctl` /
    /// `GEOM` class queries).
    fn has_device_enumeration(&self) -> bool {
        false
    }

    /// The kernel provides an API to **hot-add / hot-remove** vdevs
    /// while a pool is online.
    fn has_hotplug(&self) -> bool {
        false
    }

    // ── Diagnostics ─────────────────────────────────────────────────

    /// Return a single-line capability summary, suitable for a log
    /// message or `dmesg` line at module load time.
    ///
    /// ```text
    /// oxidefs: linux 6.8.0 (kernel) block_io=1 async_io=1 dma=1 crc32c=1 sha256=0
    /// ```
    #[must_use]
    fn summary(&self) -> alloc::string::String {
        alloc::format!(
            "oxidefs: {} {} (kernel={}) block_io={} async_io={} dma={} crc32c={} sha256={} aes_gcm={} rcu={} hotplug={}",
            self.os_name(),
            self.os_version(),
            self.is_kernel(),
            self.has_block_io(),
            self.has_async_io(),
            self.has_dma(),
            self.has_native_crc32c(),
            self.has_native_sha256(),
            self.has_native_aes_gcm(),
            self.has_rcu(),
            self.has_hotplug(),
        )
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// A minimal test-only implementation.
    struct FakeFeatures {
        kernel: bool,
        block: bool,
    }

    impl KernelFeatures for FakeFeatures {
        fn os_name(&self) -> &'static str {
            "fakeos"
        }
        fn os_version(&self) -> &'static str {
            "1.0-test"
        }
        fn is_kernel(&self) -> bool {
            self.kernel
        }
        fn has_block_io(&self) -> bool {
            self.block
        }
        fn has_async_io(&self) -> bool {
            self.block
        }
        fn has_dma(&self) -> bool {
            true
        }
        fn has_native_crc32c(&self) -> bool {
            true
        }
        fn has_native_sha256(&self) -> bool {
            true
        }
        fn max_io_size(&self) -> usize {
            4_194_304 // 4 MiB
        }
        fn io_alignment(&self) -> usize {
            4096
        }
    }

    #[test]
    fn identity() {
        let f = FakeFeatures {
            kernel: true,
            block: true,
        };
        assert_eq!(f.os_name(), "fakeos");
        assert_eq!(f.os_version(), "1.0-test");
        assert!(f.is_kernel());
    }

    #[test]
    fn io_capabilities() {
        let f = FakeFeatures {
            kernel: true,
            block: true,
        };
        assert!(f.has_block_io());
        assert!(f.has_async_io());
        assert!(f.has_dma());
        assert_eq!(f.max_io_size(), 4_194_304);
        assert_eq!(f.io_alignment(), 4096);
    }

    #[test]
    fn crypto_capabilities() {
        let f = FakeFeatures {
            kernel: false,
            block: false,
        };
        assert!(f.has_native_crc32c());
        assert!(f.has_native_sha256());
        assert!(!f.has_native_aes_gcm()); // default
    }

    #[test]
    fn defaults_are_sane() {
        let f = FakeFeatures {
            kernel: false,
            block: false,
        };
        assert!(!f.has_rcu());
        assert!(!f.has_hotplug());
        assert!(!f.has_device_enumeration());
        assert!(f.has_preempt_safe_locks());
    }

    #[test]
    fn summary_contains_key_fields() {
        let f = FakeFeatures {
            kernel: true,
            block: true,
        };
        let s = f.summary();
        assert!(s.contains("fakeos"));
        assert!(s.contains("1.0-test"));
        assert!(s.contains("kernel=true"));
        assert!(s.contains("block_io=true"));
        assert!(s.contains("crc32c=true"));
    }

    #[test]
    fn object_safe() {
        fn take(_: &dyn KernelFeatures) {}
        let f = FakeFeatures {
            kernel: false,
            block: false,
        };
        take(&f);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<FakeFeatures>();
        assert_sync::<FakeFeatures>();
        assert_send::<dyn KernelFeatures>();
        assert_sync::<dyn KernelFeatures>();
    }
}
