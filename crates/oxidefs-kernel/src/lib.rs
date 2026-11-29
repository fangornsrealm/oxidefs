//! # oxidefs-kernel
//!
//! OS abstraction layer for the OxideFS kernel integration.
//!
//! The goal of this crate is to isolate **every** OS-specific kernel
//! interaction behind a small, well-defined Rust trait so that the
//! same core code (`oxidefs-core` / `oxidefs-safe` / the FUSE bridge)
//! can be linked:
//!
//! * as a **Linux kernel module** (in-kernel Rust, `no_std`),
//! * as a **FreeBSD kernel module** (in-kernel Rust or C shim), and
//! * later as modules for other OSes (Redox, …) by adding a new
//!   backend here.
//!
//! ## What the abstraction covers
//!
//! | Concern | Trait / API |
//! |---|---|
//! | Kernel-safe memory allocation (kernel-heap) | [`mem::MemAllocator`] |
//! | Reference counting + interior mutability | [`sync::{Arc, Mutex}`] |
//! | Diagnostics (kernel log ring) | [`log::KernelLogger`] |
//! | Time source (kernel ticks / `ktime`) | [`time::TimeSource`] |
//! | Per-OS kernel feature probes | [`features::KernelFeatures`] |
//! | File-descriptor I/O (send/receive streaming) | [`fdio::FdIo`] |
//! | Block I/O (vdev reads/writes) | [`blockio::BlockIo`] |
//! | Errno numbers (the OS ABI table) | [`errno`] |
//! | Char-device ioctl dispatch | [`cdev::IocDispatchTable`] |
//!
//! ## Backend selection
//!
//! Cargo features are the build-time selector:
//!
//! | Feature | Backend | Notes |
//! |---|---|---|
//! | `linux` (default) | `linux` | Linux kernel module / userspace tests |
//! | `freebsd` | `freebsd` | FreeBSD kernel module |
//!
//! The backend is chosen **at compile time**; switching OSes only
//! requires flipping the feature flag.  All backends implement the
//! *same* trait, so higher-level code (`oxidefs-fuse`, `oxidefs-safe`,
//! the future `kernel/` module) never sees a difference.
//!
//! ## Design invariants
//!
//! 1. **Trait-stable surface.**  The traits in this crate are the only
//!    API surface the rest of the codebase may rely on for OS-specific
//!    work.  Adding a new OS means adding a new `impl` block, not
//!    touching any other crate.
//! 2. **No `std` leakage.**  The crate is `no_std`-clean by default:
//!    it uses only `core` + `alloc` + the `log` facade.  `std`-based
//!    backends (for host-based unit tests — e.g. the `std::fs::File`
//!    block-I/O and `std::sync::Mutex` test helpers) live behind
//!    `#[cfg(test)]` and are never part of the shipped surface.
//! 3. **Send + Sync everywhere.**  Every public type is `Send + Sync`
//!    (or documented as `!Sync` if it carries an intrinsic lock).
//!
//! ## Example
//!
//! ```ignore
//! use oxidefs_kernel::KernelServices;
//!
//! // In a Linux kernel module:
//! let svc: Arc<dyn KernelServices> = Arc::new(oxidefs_kernel::linux::LinuxServices::new());
//!
//! // In a FreeBSD kernel module:
//! let svc: Arc<dyn KernelServices> = Arc::new(oxidefs_kernel::freebsd::FreeBsdServices::new());
//!
//! // Both backends implement the same interface.
//! let bytes = svc.alloc.alloc(4096);
//! ```

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

pub mod backend;
pub mod blockio;
pub mod cdev;
pub mod errno;
pub mod fdio;
pub mod features;
pub mod log;
pub mod mem;
pub mod random;
pub mod sync;
pub mod time;

#[cfg(feature = "freebsd")]
pub mod freebsd;
#[cfg(feature = "linux")]
pub mod linux;

// ─────────────────────────────────────────────────────────────────────
// Re-exports
// ─────────────────────────────────────────────────────────────────────

pub use alloc::string::String;
pub use alloc::vec::Vec;

pub use backend::KernelServices;
#[cfg(not(feature = "no_std"))]
pub use blockio::FileBlockIo;
pub use blockio::{BlockIo, BlockIoError};
pub use cdev::{ioc_vecnum, name_check, IocDispatchTable, IocLookupError, IocNameError};
pub use errno::{
    EACCES, EBUSY, ECONNABORTED, EDQUOT, EEXIST, EINTR, EIO, EISDIR, ELOOP, ENAMETOOLONG, ENOENT,
    ENOSPC, ENOSYS, ENOTDIR, ENOTEMPTY, ENOTSUP, ENOTTY, ENXIO, EPERM, EPIPE, EPROTONOSUPPORT,
    EROFS, ESTALE, ETIMEDOUT,
};
#[cfg(not(feature = "no_std"))]
pub use fdio::FileFdIo;
pub use fdio::{fdio_from_concrete, FdIo, FdIoError};
pub use features::KernelFeatures;
pub use log::KernelLogger;
pub use mem::MemAllocator;
#[cfg(feature = "random")]
pub use random::StdEntropy;
pub use random::{entropy_arc, EntropyError, EntropySource, SplitMixEntropy};
pub use sync::{Arc, Mutex, MutexGuard, Waiter};
pub use time::TimeSource;

#[cfg(all(feature = "freebsd", not(feature = "linux")))]
pub use freebsd::FreeBsdServices as DefaultServices;
/// The active backend, chosen by the build (default: Linux).
#[cfg(feature = "linux")]
pub use linux::LinuxServices as DefaultServices;
