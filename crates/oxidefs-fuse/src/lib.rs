//! # oxidefs-fuse
//!
//! FUSE (Filesystem in Userspace) interface layer for OxideFS.
//!
//! This crate sits between the FUSE kernel driver (which delivers
//! `read`, `write`, `lookup`, `getattr`, … syscalls and the
//! control-plane `ioctl()` commands defined in [`oxidefs_ioctl`]) and
//! the safe, thread-safe Rust core in [`oxidefs_safe`] /
//! [`oxidefs_core`].
//!
//! ## Responsibilities (Phase 3 — not yet implemented)
//!
//! | Layer | Crate | Role |
//! |---|---|---|
//! | 1. FUSE kernel driver | (Linux kernel) | Delivers FUSE requests via `/dev/fuse` |
//! | 2. **FUSE interface** | **`oxidefs-fuse`** | **Parses FUSE messages, dispatches to core, encodes replies** |
//! | 3. Control-plane API | `oxidefs-ioctl` | `ZFS_IOC_*` command definitions and wire structs |
//! | 4. Safe core | `oxidefs-safe` | Thread-safe pool / vdev / dataset model (`Arc<Mutex<…>>`) |
//! | 5. Data model | `oxidefs-core` | Types, error codes, C-ABI wire formats |
//!
//! Once implemented, this crate will provide:
//!
//! - [`FuseContext`] – the per-connection state shared across all FUSE
//!   callbacks (pool handle, mount namespace, error counters).
//! - [`FileOps`] – the data-plane operations (`open`, `read`, `write`,
//!   `readdir`, `stat`, …) dispatched from the FUSE message loop.
//! - [`ControlOps`] – the control-plane operations (`create`, `destroy`,
//!   `snapshot`, `send`, `receive`, `scrub`, …) that map 1:1 to the
//!   `ZFS_IOC_*` commands in [`oxidefs_ioctl`].
//! - A `run()` function that takes a `FuseContext`, opens `/dev/fuse`,
//!   and enters the main message loop.
//!
//! ## Current status
//!
//! This is a **placeholder stub** created during workspace scaffolding
//! (Phase 0/1). The modules listed above are intentionally left as
//! `todo!()` so that:
//!
//! 1. The workspace resolves and all `cargo build` / `cargo test`
//!    invocations succeed across the tree.
//! 2. Downstream crates (`opool`, `ofs`) can declare a dependency on
//!    `oxidefs-fuse` and re-export its types *after* Phase 3 fills in
//!    the bodies.
//! 3. The public API surface is fixed early, so later phases only
//!    *implement* — they do not *redesign*.
//!
//! ## Safety notes
//!
//! FUSE callbacks may be invoked concurrently from multiple kernel
//! threads (one per in-flight request). All shared state accessed by
//! the callbacks **must** be guarded by `Mutex` / `RwLock` (via
//! `Arc`-wrapped handles from [`oxidefs_safe`]). Raw pointer access
//! into the C-ABI wire types in [`oxidefs_core::cabi`] is confined to
//! the message-encode/decode boundary and is `unsafe`-annotated with a
//! `// SAFETY:` comment at each site.

// Re-export the core types that FUSE callbacks return / consume, so
// downstream callers can `use oxidefs_fuse::{Error, OxideResult, …}`
// without a second `oxidefs_core` import.
pub use oxidefs_core::{DatasetId, Error, ObjId, OxideResult, PoolId, Txg, VdevId};

// Re-export the control-plane command identifiers so that the
// dispatch table in Phase 3 can be written as a match over
// `IocCmd::PoolCreate` etc. without importing `oxidefs_ioctl`
// directly at every call site.
pub use oxidefs_ioctl::IocCmd;

/// FUSE protocol version constants.
///
/// These match the `FUSE_KERNEL_VERSION` / `FUSE_KERNEL_MINOR_VERSION`
/// pair that the Linux kernel's FUSE driver reports in the
/// `FUSE_INIT` handshake. OxideFS targets the same version as the
/// `fuse` crate (>= 7.31), which is the version present in every
/// distribution kernel from ~2022 onward.
pub mod version {
    /// Major FUSE protocol version.
    pub const KERNEL_MAJOR: u32 = 7;
    /// Minor FUSE protocol version.
    pub const KERNEL_MINOR: u32 = 31;
    /// Maximum size of a single FUSE request / reply buffer.
    ///
    /// 16 MiB is the default in the Linux FUSE driver
    /// (`max_pages = 16 * 1024 pages`). Larger values require a
    /// compatible kernel and are not used in the MVP.
    pub const MAX_BUFFER_SIZE: usize = 16 * 1024 * 1024;
    /// Maximum number of in-flight requests the FUSE driver will
    /// issue before blocking. 128 matches the `max_background`
    /// default.
    pub const MAX_BACKGROUND: u16 = 128;
}

/// Per-connection FUSE context.
///
/// Created once per `/dev/fuse` file descriptor (i.e. per mounted
/// filesystem instance) and shared (via `Arc`) across all FUSE
/// callbacks. Holds the long-lived handles into the pool and the
/// dataset tree that the data-plane and control-plane operations
/// need.
///
/// # Thread safety
///
/// `FuseContext` is `Send + Sync`: all mutable fields are protected
/// by interior mutability primitives (`AtomicU64`, `Mutex<…>`).
///
/// # Example (Phase 3 target)
///
/// ```ignore
/// use oxidefs_fuse::FuseContext;
///
/// let ctx = FuseContext::new(pool_handle);
/// oxidefs_fuse::run(ctx).expect("fuse run loop failed");
/// ```
#[derive(Debug)]
pub struct FuseContext {
    /// Handle to the pool that backs this FUSE mount.
    ///
    /// In Phase 3 this will be an
    /// `Arc<oxidefs_safe::SafePool>` (or equivalent) that the
    /// control-plane operations (create / destroy / scrub) mutate
    /// under lock.
    pub pool: std::marker::PhantomData<std::sync::Arc<dyn std::any::Any + Send + Sync>>,

    /// Counter of in-flight FUSE requests (for diagnostics and for
    /// the `FUSE_FLUSH` / `FUSE_RELEASE` handshake in Phase 3).
    pub inflight: std::sync::atomic::AtomicU64,

    /// Cumulative count of FUSE errors returned to the kernel
    /// (for `dmesg`-style diagnostics).
    pub error_count: std::sync::atomic::AtomicU64,
}

impl FuseContext {
    /// Create a new `FuseContext`.
    ///
    /// # Arguments
    ///
    /// * `pool` – the safe-Rust pool handle that backs this FUSE
    ///   mount. In the stub this is only used to satisfy the type
    ///   system; Phase 3 will dereference it for every operation.
    #[must_use]
    pub fn new(_pool: std::sync::Arc<dyn std::any::Any + Send + Sync>) -> Self {
        Self {
            pool: std::marker::PhantomData,
            inflight: std::sync::atomic::AtomicU64::new(0),
            error_count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Increment the in-flight counter (called at the top of every
    /// FUSE callback).
    pub fn begin_request(&self) {
        self.inflight
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Decrement the in-flight counter (called at the end of every
    /// FUSE callback, on both success and error paths).
    pub fn end_request(&self) {
        self.inflight
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record an error returned to the kernel.
    pub fn record_error(&self) {
        self.error_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Current number of in-flight FUSE requests.
    #[must_use]
    pub fn inflight_count(&self) -> u64 {
        self.inflight.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Cumulative number of FUSE errors returned so far.
    #[must_use]
    pub fn total_errors(&self) -> u64 {
        self.error_count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for FuseContext {
    fn default() -> Self {
        Self {
            pool: std::marker::PhantomData,
            inflight: std::sync::atomic::AtomicU64::new(0),
            error_count: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Convert an [`Error`] to the negative `errno` that the FUSE driver
/// expects in the `out.error` field of `fuse_out_header`.
///
/// FUSE uses the **negative** errno convention (matching the kernel),
/// so `0` means success and `-EIO` (i.e. `-5`) means an I/O error.
///
/// # Example
///
/// ```
/// use oxidefs_fuse::{Error, fuse_errno};
///
/// assert_eq!(fuse_errno(Ok::<u32, Error>(0)), 0);
/// assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -libc::ENOSPC);
/// ```
///
/// # Safety
///
/// This function is pure (no `unsafe`); the caller is responsible
/// for writing the returned value into the FUSE reply header.
#[must_use]
pub fn fuse_errno<T>(result: Result<T, Error>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(e) => -e.to_errno(),
    }
}

/// Main FUSE message loop (Phase 3 — not yet implemented).
///
/// Opens `/dev/fuse`, performs the `FUSE_INIT` handshake, and enters
/// the read-dispatch-write loop for the lifetime of the mount.
///
/// # Arguments
///
/// * `ctx` – the shared [`FuseContext`] for this mount.
///
/// # Returns
///
/// * `Ok(())` – the FUSE driver disconnected cleanly (unmount).
/// * `Err(e)` – an unrecoverable error (e.g. `/dev/fuse` closed,
///   signal received).
///
/// # Panics
///
/// Panics if the FUSE protocol version negotiated with the kernel is
/// incompatible with [`version::KERNEL_MAJOR`].
pub fn run(_ctx: FuseContext) -> OxideResult<()> {
    // Phase 3: implement the FUSE message loop.
    //
    // The full implementation will:
    //   1. Open /dev/fuse (or use the pre-opened fd passed via
    //      OXIDEFS_FUSE_FD).
    //   2. Perform FUSE_INIT, checking the negotiated version.
    //   3. Loop:
    //        a. Read a fuse_in_header + payload.
    //        b. Dispatch to the appropriate handler in
    //           `FileOps` / `ControlOps`.
    //        c. Encode the reply (fuse_out_header + payload) with
    //           `fuse_errno()` for the error code.
    //        d. Write the reply to /dev/fuse.
    //   4. On FUSE_FLUSH / EOF / ECONNABORTED, shut down cleanly.
    let _ = version::KERNEL_MAJOR; // silence "unused" in the stub
    let _ = _ctx;
    todo!("oxidefs-fuse::run() is implemented in Phase 3 (see plan.md)")
}

/// Dispatch a control-plane [`IocCmd`] to the core (Phase 3).
///
/// This is the single entry point that the FUSE `ioctl` path uses to
/// route `ZFS_IOC_POOL_CREATE`, `ZFS_IOC_SNAPSHOT`, `ZFS_IOC_SEND`,
/// … to the corresponding safe-Rust operation.
///
/// # Arguments
///
/// * `ctx` – the shared [`FuseContext`].
/// * `cmd` – the parsed command (from [`oxidefs_ioctl`]).
/// * `arg` – the raw user-space argument buffer (size in bytes is
///   carried by the caller; the stub ignores it).
///
/// # Returns
///
/// The command's return value (0 on success, negative errno on
/// failure), matching the Linux `ioctl()` calling convention.
pub fn dispatch_control(
    _ctx: &FuseContext,
    _cmd: IocCmd,
    _arg: *const std::ffi::c_void,
    _arg_len: usize,
) -> OxideResult<i32> {
    // Phase 3: match on `_cmd` and call the appropriate
    // oxidefs_safe::SafePool / SafeDataset method.
    todo!("oxidefs-fuse::dispatch_control() is implemented in Phase 3 (see plan.md)")
}

// ---------------------------------------------------------------------------
// Stub tests
//
// These tests verify that the stub's public surface is consistent and
// that the in-flight / error counters behave correctly. They are
// expected to keep passing as Phase 3 fills in the bodies, so they
// serve as a light API-contract test.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_errno_ok_is_zero() {
        assert_eq!(fuse_errno(Ok::<u32, Error>(42)), 0);
    }

    #[test]
    fn fuse_errno_maps_to_negative_errno() {
        assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -libc::ENOSPC);
        assert_eq!(fuse_errno::<()>(Err(Error::NotFound)), -libc::ENOENT);
        assert_eq!(fuse_errno::<()>(Err(Error::ReadOnly)), -libc::EROFS);
    }

    #[test]
    fn fuse_context_counters() {
        let ctx = FuseContext::default();
        assert_eq!(ctx.inflight_count(), 0);
        assert_eq!(ctx.total_errors(), 0);

        ctx.begin_request();
        ctx.begin_request();
        assert_eq!(ctx.inflight_count(), 2);

        ctx.record_error();
        assert_eq!(ctx.total_errors(), 1);

        ctx.end_request();
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 0);
    }

    #[test]
    fn fuse_context_send_sync() {
        // Compile-time check: FuseContext must be Send + Sync so it
        // can be shared across the FUSE kernel's worker threads.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FuseContext>();
    }

    #[test]
    fn version_constants_are_sane() {
        assert!(version::KERNEL_MAJOR >= 7, "FUSE protocol too old");
        assert!(version::MAX_BUFFER_SIZE >= 1024 * 1024, "buffer too small");
        assert!(version::MAX_BACKGROUND >= 16, "background queue too small");
    }

    #[test]
    fn reexports_resolve() {
        // Ensure the re-exports at the crate root actually point at
        // the core types (guards against a silent rename in
        // oxidefs-core that would break downstream crates).
        let _: PoolId = PoolId::from_u64(1);
        let _: DatasetId = DatasetId::from_u64(2);
        let _: VdevId = VdevId::from_u64(3);
        let _: ObjId = ObjId::from_u64(4);
        let _: Txg = Txg::from_u64(5);
        let _err: Error = Error::NotFound;
        let _ok: OxideResult<u32> = Ok(0);
    }
}
