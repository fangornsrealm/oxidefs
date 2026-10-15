//! # oxidefs-server
//!
//! The **FUSE-agnostic core** of OxideFS: everything a storage front-end
//! needs to dispatch control-plane commands, serve the data plane, and
//! manage pool / vdev / dataset state — with **no** FUSE wire format,
//! no `/dev/fuse`, and no FUSE opcode anywhere.
//!
//! This crate exists so that every front-end (the Linux FUSE daemon in
//! the `oxidefs-fuse` crate, a future `linux-kmod` front-end, a FreeBSD kernel
//! driver, …) can share the *same* engine, context, and dispatch code
//! instead of each re-deriving it.
//!
//! ## Layered responsibilities
//!
//! | Layer | Crate | Role |
//! |---|---|---|
//! | Front-end (FUSE) | `oxidefs-fuse` | `/dev/fuse` run loop, FUSE wire format (`protocol` / `data`) |
//! | **Server core** | **`oxidefs-server`** (this crate) | Context, control dispatch, engine, tunables |
//! | Control-plane API | `oxidefs-ioctl` | `ZFS_IOC_*` command numbers + `IocCmd` enum |
//! | Safe core | `oxidefs-safe` | Thread-safe pool / vdev / dataset model (`Arc<Mutex<…>>`) |
//! | Data model | `oxidefs-core` | Types, error codes, C-ABI wire formats |
//! | OS abstraction | `oxidefs-kernel` | `FdIo` / `MemAllocator` / errno table |
//!
//! ## Modules
//!
//! - [`context`] – [`FuseContext`]: per-connection state shared across all
//!   callbacks (pool registry, open file table, in-flight/error
//!   counters, freeze-and-stop `abort` state).
//! - [`control`] – [`control::dispatch_control`]: maps every [`IocCmd`] variant to
//!   the corresponding `SafePool` / `SafeVdev` / `SafeDataset` mutation.
//! - [`engine`] – the ZFS engine bridge (`Pool`) over [`oxidefs_zfs`]:
//!   the file-backed data-plane backing store.
//! - [`spa_engine`] – [`spa_engine::SpaPool`]: the `zpool`-side pool view
//!   (import / create / export / scrub …) over the same engine.
//! - [`tunables`] – the std in-memory [`tunables::InMemoryTunableProvider`]
//!   for the userspace daemon and test harness.
//!
//! ## Design invariants
//!
//! 1. **Safe by default.** All shared state is `Arc<Mutex<…>>`; `unsafe`
//!    is confined to the C-ABI / locale boundary in [`engine`], and is
//!    annotated with `// SAFETY:` comments.
//! 2. **No `unwrap()` in non-test code.**
//! 3. **Error paths are uniform.** Every fallible handler returns
//!    `OxideResult<_>`; each front-end translates that into its own
//!    wire format (FUSE negative-errno via `oxidefs_fuse::fuse_errno`,
//!    kernel errno via `oxidefs_kmod_adapter`).
//! 4. **Thread safety.** Every public type in this crate is
//!    `Send + Sync` so that multiple front-end worker threads can invoke
//!    handlers concurrently.
//!
//! ## Freeze-and-stop
//!
//! [`install_freeze_and_stop_hook`] installs the userspace half of the
//! "freeze and stop" requirement: on **any** panic the daemon logs a
//! conclusive message, freezes every registered pool in its last correct
//! state, and leaves itself aborted (all later I/O refused with `EIO`).
//! It is front-end-agnostic daemon glue — any userspace front-end (FUSE
//! or otherwise) installs it.

pub mod context;
pub mod control;
pub mod engine;
pub mod spa_engine;
pub mod tunables;

// Re-export the core types that dispatch / engine code returns and
// consumes, so front-ends and CLIs can name them as
// `oxidefs_server::{Error, OxideResult, …}` without a second
// `oxidefs_core` import.
pub use oxidefs_core::{DatasetId, Error, ObjId, OxideResult, PoolId, Txg, VdevId};

// Re-export the nvpair type so engine callers (the `opool` CLI)
// can name `SpaPool::tryimport`'s candidate lists without a second
// `oxidefs_nvpair` import.
pub use oxidefs_nvpair::{Nvlist, NvpairValue};

// Re-export the control-plane command identifiers so dispatch tables
// can be written as a match over `IocCmd::PoolCreate` etc. without
// importing `oxidefs_ioctl` directly at every call site.
pub use oxidefs_ioctl::IocCmd;

pub use context::{FileId, FuseContext, OpenFile};

/// Install the daemon's freeze-and-stop panic handler (the userspace half
/// of the "freeze and stop" requirement).
///
/// Replaces the process-wide `std::panic` hook with one that, on **any**
/// panic:
///
/// 1. emits a conclusive fatal message (the `log` facade **and** stderr,
///    so it survives even if no logger is installed — in a userspace
///    daemon stderr is the system log),
/// 2. calls [`FuseContext::abort_all_pools`] — the daemon becomes aborted
///    (every later `dispatch` is refused with `EIO`) and each registered
///    pool transitions to its terminal `Frozen` state, holding its last
///    correct state, and
/// 3. lets the normal unwind/abort proceed (the "safe stop" itself: the
///    panicking thread dies and the mount stops serving the client).
///
/// The in-kernel counterpart lives in the kernel module's own
/// `#[panic_handler]` (a handler can only be defined in the final binary),
/// which must do the same: log the message, freeze the registered pools
/// (via `oxidefs_kmod_adapter::OxidefsContext::abort`), and stop.
///
/// # Note
///
/// This is a process-wide override: calling it twice (for example from
/// another crate) replaces the previous handler. It must be called with
/// the same context the daemon loop will dispatch with.
pub fn install_freeze_and_stop_hook(shared: &std::sync::Arc<FuseContext>) {
    let shared = std::sync::Arc::clone(shared);
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let loc = info
            .location()
            .map(std::string::ToString::to_string)
            .unwrap_or_else(|| "<unknown location>".to_string());
        let reason = format!("panic at {loc}: {payload}");
        // `log` first (journald / configured sink), then stderr so the
        // message is conclusive even without a logger in this process.
        log::error!("oxidefs: FATAL — {reason}; freezing all pools in their last correct state (subsequent I/O will be refused with EIO)");
        eprintln!("oxidefs: FATAL — {reason}; freezing all pools in their last correct state (subsequent I/O will be refused with EIO)");
        shared.abort_all_pools(&reason);
    }));
}
