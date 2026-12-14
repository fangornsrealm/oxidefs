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
pub mod deep;
pub mod errno;
pub mod fdio;
pub mod features;
pub mod log;
pub mod mem;
pub mod random;
pub mod sync;
pub mod time;

// ─────────────────────────────────────────────────────────────────────
// Cooperative preemption for the in-kernel spin loops
// ─────────────────────────────────────────────────────────────────────
//
// The `no_std` (in-kernel) build's synchronisation primitives
// ([`sync::Mutex::lock`], [`sync::Waiter::wait`], [`sync::Waiter::wait_timeout`])
// spin on atomics.  On the kernel target that spin must not be a bare
// `core::hint::spin_loop()` (`PAUSE`): it is a non-yielding busy loop that, on
// any lock contention or self-deadlock (re-entrancy is *not* detected in-kernel),
// pegs a core until the iTCO watchdog hard-resets the box.  That is the exact
// failure class of the 2026-12-03 and 2026-12-04 silent box deaths (no oops,
// no panic, a clean last journal line followed by a reset).
//
// `sync_yield_spin()` is the single preemption point the spin loops call.  It
// degrades to `spin_loop()` in userspace (no kernel, no watchdog — the right
// thing to do) and to the C-shim `oxidefs_yield_spin()` in-kernel, which issues
// `cond_resched()` (a no-op in interrupt context, a real preemption point in
// process context).  The effect: a contended lock no longer starves the
// heartbeat; the box survives, and the stall is now observable in `live_log`
// (the other cores keep running) instead of killing the machine.

/// Yield once from inside an in-kernel spin loop.
///
/// Userspace: `core::hint::spin_loop()` (a `PAUSE`, no preemption needed).
/// Kernel (no_std): `cond_resched()` via the C shim — see module doc.
#[cfg(not(feature = "no_std"))]
#[inline]
pub fn sync_yield_spin() {
    core::hint::spin_loop();
}

#[cfg(feature = "no_std")]
pub fn sync_yield_spin() {
    extern "C" {
        /// Provided by `kernel/oxidefs-kmodule/backend.c`.  Safe to call from
        /// any context: `cond_resched()` is a no-op when the current task is
        /// not runnable or we are in interrupt context.
        fn oxidefs_yield_spin();
    }
    unsafe {
        oxidefs_yield_spin();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Re-entrancy detection: per-task id + fatal handler (in-kernel only)
// ─────────────────────────────────────────────────────────────────────
//
// The engine's [`sync::Mutex`] is **non-reentrant** and *detects* re-entrant
// acquisition: `Mutex::lock()` records the current task's id in `self.owner`,
// and a second `lock()` by the same id is a fatal bug (it would spin forever —
// a hung CPU in the kernel).  `sync.rs::current_owner_id()` is the single
// source of that id.  In `no_std` there is no portable "current task" in
// `core`, so the id is supplied from the kernel (see below).
//
// On detection the engine MUST take the codebase's proven fatal path (log via
// an allocation-free C hook + park the task in a *yielding* loop — exactly the
// allocator-error handler in `oxidefs_main.rs`), **not** `panic!`: the kernel
// Rust build is `-Cpanic=abort` and this binary defines no
// `#[panic_handler]`, so a no_std `panic!` lowers to an unreachable trap
// (`#UD` in-kernel) — a box-killer in its own right.  `sync_reentrancy_fatal`
// is the `no_std` hook that replaces the `panic!` `sync.rs` would otherwise
// call on a detected re-entrant lock.

/// The current task's stable id, for lock re-entrancy detection.
///
/// Only defined in the `no_std` (in-kernel) build, where there is no portable
/// "current task" in `core` and the id must come from the kernel.  Userspace
/// keeps its own `thread_local` owner registry (see `sync.rs::MUTEX_OWNER_ID`),
/// so `sync.rs` calls this only from its `#[cfg(feature = "no_std")]` branch.
///
/// Kernel: the kernel's current-task id via the C shim (see
/// `oxidefs_current_task_id` in `backend.c`).  `> 0` for a real task, distinct
/// across concurrently-running tasks.
#[cfg(feature = "no_std")]
pub fn sync_current_task_id() -> usize {
    extern "C" {
        /// Provided by `kernel/oxidefs-kmodule/backend.c`.  Returns
        /// `current->pid` (thread id), mapped to `usize::MAX` for the
        /// reserved kernel-thread pid 0.  Stable per task, `> 0` for a real
        /// task, distinct across concurrently-running tasks.
        fn oxidefs_current_task_id() -> usize;
    }
    unsafe {
        oxidefs_current_task_id()
    }
}

/// Terminal handler for a detected re-entrant `Mutex::lock()`.
///
/// Userspace: a real, handled panic in a normal process (the engine detects
/// the re-entrant lock and panics with this message).  Kernel (no_std): the
/// proven fatal path — the C hook `oxidefs_reentrancy_fatal` (`pr_emerg` +
/// `dump_stack`, then park the task in a *yielding* loop) so the box survives
/// with a diagnosable log instead of resetting.
#[cfg(not(feature = "no_std"))]
pub fn sync_reentrancy_fatal(_what: &str) -> ! {
    // Userspace: this is a real panic in a normal process — the engine already
    // `panic!`s with a descriptive message on detection; this hook exists only
    // as the `no_std` branch's replacement for that `panic!`.
    panic!("oxidefs: mutex re-entrancy (userspace — the engine panic!s on this path)")
}

#[cfg(feature = "no_std")]
pub fn sync_reentrancy_fatal(_what: &str) -> ! {
    extern "C" {
        /// Provided by `kernel/oxidefs-kmodule/backend.c`.  Logs the fatal
        /// condition + the recursive caller's backtrace (`pr_emerg` +
        /// `dump_stack`), then parks the task in a *yielding* loop
        /// (`cond_resched` + interruptible sleep) — it **never returns**.
        /// Declared `-> !` to mirror that; the OOM handler's
        /// `oxidefs_alloc_failed`/`oxidefs_yield_wait` pair is the same
        /// log-then-park shape, proven safe in the 2026-12-03 box-kill class.
        fn oxidefs_reentrancy_fatal() -> !;
    }
    // Trailing expression of a `-> !` fn: the C hook logs + parks the task
    // and never returns, so control never leaves this block.  No trap, no
    // `unreachable_unchecked` — the C side is what actually stops the task
    // (yielding, not aborting).
    unsafe { oxidefs_reentrancy_fatal() }
}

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
