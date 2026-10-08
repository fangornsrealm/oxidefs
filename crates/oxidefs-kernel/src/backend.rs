//! The `KernelServices` facade trait.
//!
//! `KernelServices` is the single entry point that higher-level OxideFS
//! code (`oxidefs-safe`, the FUSE bridge, the future `kernel/` module)
//! uses to access every OS-specific service it needs.  It bundles the
//! individual traits — [`MemAllocator`], [`TimeSource`], [`KernelLogger`],
//! and [`KernelFeatures`] — behind one object-safe interface so that a
//! single `&dyn KernelServices` can be passed around instead of four
//! separate trait objects.
//!
//! # Design
//!
//! ```text
//!  Higher-level code
//!  ─────────────────
//!  oxidefs-safe / oxidefs-fuse / kernel module
//!        │
//!        ▼
//!  ┌──────────────────────────────────────────────────────┐
//!  │              KernelServices  (this trait)            │
//!  │                                                      │
//!  │  allocator() ──► &dyn MemAllocator                   │
//!  │  time()        ──► &dyn TimeSource                   │
//!  │  logger()      ──► &dyn KernelLogger                 │
//!  │  features()    ──► &dyn KernelFeatures               │
//!  └──────────────────────────────────────────────────────┘
//!        │
//!        ▼
//!  ┌────────────────────┐  ┌────────────────────┐
//!  │  LinuxServices     │  │  FreeBsdServices   │
//!  │  (linux backend)   │  │  (freebsd backend) │
//!  └────────────────────┘  └────────────────────┘
//! ```
//!
//! # Example
//!
//! ```ignore
//! use oxidefs_kernel::{KernelServices, Arc};
//!
//! fn main(svc: &dyn KernelServices) {
//!     // Allocate a 4 KiB kernel buffer.
//!     let layout = core::alloc::Layout::new::<[u8; 4096]>().unwrap();
//!     let ptr = svc.allocator().alloc(layout).expect("4 KiB alloc");
//!
//!     // Query the kernel clock.
//!     let now_ns = svc.time().monotonic_ns();
//!
//!     // Emit a diagnostic.
//!     svc.logger().log_info("pool tank imported");
//!
//!     // Probe a kernel feature.
//!     if svc.features().has_nvlist() {
//!         // use native nvlist path
//!     }
//!
//!     // Release.
//!     svc.allocator().dealloc(ptr, layout);
//! }
//! ```
//!
//! # Invariants
//!
//! 1. **Object-safe.**  `KernelServices` is designed to be used as
//!    `dyn KernelServices` (trait object) so that the backend can be
//!    selected at runtime (or compile time via features) without
//!    changing the type of the handle.
//! 2. **Send + Sync.**  The trait requires `Send + Sync` so that the
//!    service bundle can be shared across kernel worker threads.
//! 3. **Stable API.**  Adding a new service (e.g. a DMA buffer
//!    manager) requires adding a method with a default implementation
//!    that returns `Err(Error::NotSupported)`, so existing backends
//!    keep compiling unchanged.

use crate::blockio::BlockIo;
use crate::fdio::FdIo;
use crate::features::KernelFeatures;
use crate::log::KernelLogger;
use crate::mem::MemAllocator;
use crate::time::TimeSource;
use core::fmt;
use oxidefs_core::tunables::TunableProvider;

/// Error type for service-level failures.
///
/// Used by optional methods on [`KernelServices`] that may not be
/// supported by every backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceError {
    /// The requested service is not available on this backend.
    NotSupported,
    /// An internal error occurred inside the service.
    Internal(&'static str),
    /// The operation requires a privilege the module does not hold.
    PermissionDenied,
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => write!(f, "service not supported on this backend"),
            Self::Internal(msg) => write!(f, "internal service error: {msg}"),
            Self::PermissionDenied => write!(f, "insufficient privileges"),
        }
    }
}

/// The unified kernel-services facade.
///
/// Every OS-specific service that OxideFS needs is exposed through
/// this trait.  Concrete backends (`linux::LinuxServices`,
/// `freebsd::FreeBsdServices`, …) implement it by wrapping the
/// appropriate OS primitives.
///
/// # Lifetime
///
/// All accessor methods return references that are valid for the
/// lifetime of `&self`.  The services outlive any individual
/// transaction, so this is safe for long-lived kernel data structures.
pub trait KernelServices: Send + Sync {
    /// The memory allocator for this backend.
    fn allocator(&self) -> &dyn MemAllocator;

    /// The time source for this backend.
    fn time(&self) -> &dyn TimeSource;

    /// The kernel logger for this backend.
    fn logger(&self) -> &dyn KernelLogger;

    /// The feature-probe interface for this backend.
    fn features(&self) -> &dyn KernelFeatures;

    // ─────────────────────────────────────────────────────────────────
    // Optional services (default: NotSupported)
    // ─────────────────────────────────────────────────────────────────
    //
    // These are services that only some backends provide.  The default
    // implementation returns `ServiceError::NotSupported` so that
    // higher-level code can probe for capability before use.

    /// The file-descriptor I/O service for this backend
    /// ([`fdio::FdIo`]), used for the `ZFS_IOC_SEND` / `RECV` streaming
    /// path.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use oxidefs_kernel::fdio::FdIo;
    ///
    /// let fd_io: &dyn FdIo = svc.fd_io().expect("fd I/O service");
    /// let n = fd_io.write_all(3, b"send data").expect("write");
    /// ```
    fn fd_io(&self) -> Result<&dyn FdIo, ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// The block I/O service for this backend ([`blockio::BlockIo`]),
    /// used for vdev reads/writes.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use oxidefs_kernel::blockio::BlockIo;
    ///
    /// let block_io: &dyn BlockIo = svc.block_io().expect("block I/O service");
    /// let mut buf = [0u8; 4096];
    /// block_io.read(0, &mut buf).expect("read block 0");
    /// ```
    fn block_io(&self) -> Result<&dyn BlockIo, ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Return the DMA-capable physical address of a kernel virtual
    /// address (Linux: `virt_to_phys`; FreeBSD: `vtophys`).
    ///
    /// Used to program device DMA registers for block I/O.
    fn virt_to_phys(&self, _addr: usize) -> Result<usize, ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Return the kernel virtual address for a DMA physical address.
    ///
    /// Inverse of [`Self::virt_to_phys`].
    fn phys_to_virt(&self, _addr: usize) -> Result<usize, ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Issue a synchronous block I/O read of `len` bytes from `lba`
    /// into `buf`.
    ///
    /// Linux: `blkdev_issue_read`.  FreeBSD: `bio_read` + `bio_start`.
    fn block_read(
        &self,
        _dev: usize,
        _lba: u64,
        _buf: *mut u8,
        _len: usize,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Issue a synchronous block I/O write of `len` bytes from `buf`
    /// to `lba`.
    ///
    /// Linux: `blkdev_issue_write`.  FreeBSD: `bio_write` + `bio_start`.
    fn block_write(
        &self,
        _dev: usize,
        _lba: u64,
        _buf: *const u8,
        _len: usize,
    ) -> Result<(), ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Flush all pending writes to stable storage.
    ///
    /// Linux: `blkdev_issue_flush`.  FreeBSD: `bio_flush`.
    fn block_flush(&self, _dev: usize) -> Result<(), ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// The tunables provider for this backend.
    ///
    /// Returns a [`TunableProvider`] that the engine uses to read and write
    /// tunable values.  The default implementation returns
    /// [`ServiceError::NotSupported`] so existing backends keep compiling
    /// unchanged.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use oxidefs_kernel::KernelServices;
    /// use oxidefs_core::tunables::{TunableId, TunableValue};
    ///
    /// let provider = svc.tunables().expect("tunables service");
    /// let arc_max = provider.get(TunableId::ArcMax);
    /// ```
    fn tunables(&self) -> Result<&dyn TunableProvider, ServiceError> {
        Err(ServiceError::NotSupported)
    }

    /// Human-readable name of the backend (for log prefixes and
    /// diagnostics).
    fn name(&self) -> &'static str {
        "oxidefs-kernel"
    }
}

/// A convenience type alias for a shared, thread-safe handle to the
/// active backend.
pub type ServicesHandle = crate::Arc<dyn KernelServices>;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    // ── Minimal fake implementations for trait-shape tests ──────────

    struct FakeAlloc;
    impl MemAllocator for FakeAlloc {
        fn alloc(&self, layout: core::alloc::Layout) -> Option<core::ptr::NonNull<u8>> {
            use std::alloc::{alloc, Layout as StdLayout};
            let sl = StdLayout::from_size_align(layout.size(), layout.align()).ok()?;
            let p = unsafe { alloc(sl) };
            if p.is_null() {
                None
            } else {
                Some(core::ptr::NonNull::new(p)?)
            }
        }
        fn dealloc(&self, ptr: core::ptr::NonNull<u8>, layout: core::alloc::Layout) {
            use std::alloc::{dealloc, Layout as StdLayout};
            let sl = StdLayout::from_size_align(layout.size(), layout.align()).unwrap();
            unsafe { dealloc(ptr.as_ptr(), sl) }
        }
        fn page_size(&self) -> usize {
            4096
        }
    }

    struct FakeTime;
    impl TimeSource for FakeTime {
        fn monotonic_ns(&self) -> u64 {
            1000
        }
        fn wallclock_ns(&self) -> u64 {
            2000
        }
    }

    struct FakeLogger;
    impl KernelLogger for FakeLogger {
        // All `KernelLogger` methods have defaults; nothing to override.
    }

    struct FakeFeatures;
    impl KernelFeatures for FakeFeatures {
        fn os_name(&self) -> &'static str {
            "fake"
        }
        fn os_version(&self) -> &'static str {
            "1.0-test"
        }
        fn is_kernel(&self) -> bool {
            false
        }
        fn has_block_io(&self) -> bool {
            true
        }
        fn has_async_io(&self) -> bool {
            true
        }
        fn has_dma(&self) -> bool {
            false
        }
    }

    struct FakeServices {
        alloc: FakeAlloc,
        time: FakeTime,
        logger: FakeLogger,
        features: FakeFeatures,
    }

    impl KernelServices for FakeServices {
        fn allocator(&self) -> &dyn MemAllocator {
            &self.alloc
        }
        fn time(&self) -> &dyn TimeSource {
            &self.time
        }
        fn logger(&self) -> &dyn KernelLogger {
            &self.logger
        }
        fn features(&self) -> &dyn KernelFeatures {
            &self.features
        }
        fn name(&self) -> &'static str {
            "fake-services"
        }
    }

    // ── Tests ────────────────────────────────────────────────────────

    #[test]
    fn services_expose_all_components() {
        let svc = FakeServices {
            alloc: FakeAlloc,
            time: FakeTime,
            logger: FakeLogger,
            features: FakeFeatures,
        };
        assert_eq!(svc.allocator().page_size(), 4096);
        assert_eq!(svc.time().monotonic_ns(), 1000);
        assert_eq!(svc.time().wallclock_ns(), 2000);
        assert_eq!(svc.features().os_name(), "fake");
        assert!(svc.features().has_block_io());
    }

    #[test]
    fn default_services_are_not_supported() {
        let svc = FakeServices {
            alloc: FakeAlloc,
            time: FakeTime,
            logger: FakeLogger,
            features: FakeFeatures,
        };
        assert_eq!(svc.virt_to_phys(0x1000), Err(ServiceError::NotSupported));
        assert_eq!(svc.phys_to_virt(0x1000), Err(ServiceError::NotSupported));
        // The fd / block I/O services are also opt-in: the default is
        // `NotSupported` until a backend provides a concrete impl.
        assert!(matches!(svc.fd_io(), Err(ServiceError::NotSupported)));
        assert!(matches!(svc.block_io(), Err(ServiceError::NotSupported)));
        assert_eq!(
            svc.block_read(0, 0, std::ptr::null_mut(), 0),
            Err(ServiceError::NotSupported)
        );
        assert_eq!(
            svc.block_write(0, 0, std::ptr::null(), 0),
            Err(ServiceError::NotSupported)
        );
        assert_eq!(svc.block_flush(0), Err(ServiceError::NotSupported));
    }

    #[test]
    fn service_error_display() {
        assert_eq!(
            ServiceError::NotSupported.to_string(),
            "service not supported on this backend"
        );
        assert_eq!(
            ServiceError::Internal("boom").to_string(),
            "internal service error: boom"
        );
        assert_eq!(
            ServiceError::PermissionDenied.to_string(),
            "insufficient privileges"
        );
    }

    #[test]
    fn services_handle_type_alias() {
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn KernelServices>();
    }

    #[test]
    fn trait_is_object_safe() {
        let svc = FakeServices {
            alloc: FakeAlloc,
            time: FakeTime,
            logger: FakeLogger,
            features: FakeFeatures,
        };
        let dyn_svc: &dyn KernelServices = &svc;
        assert_eq!(dyn_svc.name(), "fake-services");
    }
}
