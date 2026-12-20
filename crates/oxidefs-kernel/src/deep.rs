//! # deep — the `oxidefs_run_deep` seam (15.18)
//!
//! The dispatch boundary between the *dispatcher* kworker (the control-flow
//! chain: `dispatch → handle_* → engine`) and the *deep* kworker (the
//! transform + I/O leaf: `Zio::execute → apply_transform → aes_ccm_*`).
//!
//! ## What it does
//!
//! In the **host build** (`not no_std`): `run_deep` runs the function inline
//! (no thread, no workqueue — the 3,241 tests assume inline execution, R7).
//!
//! In the **kernel build** (`no_std`): `run_deep_raw` queues the function on
//! the **second** engine workqueue (`ox_engine_deep_wq`, 16 KiB kworker stack)
//! and blocks in `wait_for_completion_timeout(300 s)` while the worker runs it
//! on its own stack. The total depth at any instant is
//! `max(dispatcher, one worker)` + kernel frames — **not the sum** (exactly
//! what ZFS does with `dp->dp_sync_taskq` + `spa->spa_zio_taskq`).
//!
//! ## Safety contract (R2/R3/R4)
//!
//! - The worker receives a heap-resident `Box<DeepArgs>` (the trampoline
//!   reconstructs its `Arc<Zio>` / `&mut DslPool` from it).
//! - The caller **never** drops its pool lock / device pin while the worker
//!   may be running (the `UserPinGuard`/`ARef<Device>` at the ioctl entry
//!   pins the module for the whole ioctl; the dispatch completes before
//!   `rmmod` can make progress).
//! - The worker **never** acquires any lock the caller holds (R4: the sync
//!   body works on `&mut self` without re-locking).
//! - On `wait_for_completion_timeout` expiry: the work item is **leaked**
//!   (not freed — the kworker is still running it), the caller gets `-EIO`,
//!   and the box survives (R3: no UAF on timeout).
//!
//! ## C shim
//!
//! `kernel/oxidefs-kmodule/backend.c` provides:
//!
//! ```c
//! long  oxidefs_run_deep(void (*fn)(void*), void *arg);  // queue + wait
//! void  oxidefs_deep_workqueue_destroy(void);             // flush + destroy
//! ```

// ─────────────────────────────────────────────────────────────────────
// Host build: inline dispatch (no thread, no workqueue)
// ─────────────────────────────────────────────────────────────────────

#[cfg(not(feature = "no_std"))]
mod host {
    /// The function-pointer type (mirrors the kernel `oxidefs_deep_fn`): an
    /// `extern "C" fn(*mut c_void) -> isize`. The host build runs it inline,
    /// but the signature is the same so the same trampoline works in both
    /// builds (R7: the host tests assume inline execution — the trampoline
    /// body is identical, only the dispatch is a no-op).
    pub type DeepFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> isize;

    /// The function-pointer type for the **sync** pool (mirrors the kernel
    /// `oxidefs_sync_fn`): an `extern "C" fn(*mut c_void) -> isize`. Same
    /// ABI as `DeepFn` — the trampoline shape is identical; only the
    /// pool it's dispatched onto differs (the sync worker, not the deep
    /// worker). See `oxidefs_backend.c` for the `oxidefs_sync_workqueue_*`
    /// pool and `oxidefs_run_sync` dispatch.
    pub type SyncFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> isize;

    /// Run the deep work **inline** (the host build).
    ///
    /// This is the no-op dispatch: the work runs on the caller's stack (a
    /// normal process stack, not a 16 KiB kworker). The host tests assume
    /// inline execution (R7), so this is the expected behavior.
    ///
    /// # Arguments
    ///
    /// * `f` — the trampoline (`extern "C" fn(*mut c_void) -> isize`).
    /// * `arg` — the heap-resident context the trampoline reconstructs its
    ///   types from (a `Box<DeepArgs>` / `usize` array the caller allocated;
    ///   the trampoline drops the box at the end).
    ///
    /// # Returns
    ///
    /// The trampoline's `isize` return (its exact meaning is trampoline-
    /// specific: the zio trampoline returns the `ZioError` deep code, the
    /// sync trampoline the errno, the open trampoline a heap-result pointer
    /// tagged with bit 0 for Err).
    ///
    /// # Safety
    ///
    /// The caller must keep `arg`'s referent live for the duration of the
    /// call (the host build runs it inline, so `arg` is a local the caller
    /// holds — this is trivially satisfied).
    pub fn run_deep_raw(f: DeepFn, arg: *mut core::ffi::c_void) -> isize {
        unsafe { f(arg) }
    }

    /// Run the sync work **inline** (the host build) — a no-op dispatch
    /// (the host tests assume inline execution, R7).
    pub fn run_sync_raw(f: SyncFn, arg: *mut core::ffi::c_void) -> isize {
        unsafe { f(arg) }
    }

    /// Destroy the deep workqueue (host: no-op).
    pub fn deep_workqueue_destroy() {}

    /// Destroy the sync workqueue (host: no-op).
    pub fn sync_workqueue_destroy() {}
}

#[cfg(not(feature = "no_std"))]
pub use host::*;

// ─────────────────────────────────────────────────────────────────────
// Kernel build: dispatch onto the second kworker
// ─────────────────────────────────────────────────────────────────────

#[cfg(feature = "no_std")]
mod kernel {
    /// The function-pointer type (mirrors the C `oxidefs_deep_fn`): an
    /// `extern "C" fn(*mut c_void) -> isize` (C `long`, 8 bytes on x86-64).
    /// The trampoline returns its result as an `isize` (the zio trampoline
    /// the `ZioError` deep code, the sync trampoline the errno, the open
    /// trampoline a heap-result pointer tagged with bit 0 for Err).
    pub type DeepFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> isize;

    /// The function-pointer type for the **sync** pool (mirrors the C
    /// `oxidefs_sync_fn`): an `extern "C" fn(*mut c_void) -> isize`
    /// (C `long`, 8 bytes on x86-64). Same ABI as `DeepFn` — the trampoline
    /// shape is identical; only the pool it's dispatched onto differs (the
    /// sync worker, not the deep worker).
    pub type SyncFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> isize;

    extern "C" {
        /// Provided by `kernel/oxidefs-kmodule/backend.c`. Queues the
        /// trampoline on the deep workqueue and waits for it to complete
        /// (bounded, 300 s). Returns the trampoline's `isize` result, or a
        /// negative errno on failure (`-ENOMEM`, `-EIO`).
        ///
        /// On timeout: the work item is leaked (the kworker is still running
        /// it), the caller gets `-5` (`-EIO`), and the box survives.
        fn oxidefs_run_deep(fn_ptr: DeepFn, arg: *mut core::ffi::c_void) -> isize;

        /// Provided by `kernel/oxidefs-kmodule/backend.c`. Flushes +
        /// destroys the deep workqueue (at rmmod, called from
        /// `EngineFree::drop`).
        fn oxidefs_deep_workqueue_destroy();

        /// Provided by `kernel/oxidefs-kmodule/backend.c`. Queues the
        /// trampoline on the **sync** workqueue (1 dedicated worker) and
        /// waits for it to complete (bounded, 300 s). Same semantics as
        /// `oxidefs_run_deep`; dispatches onto the `dp_sync_taskq`
        /// equivalent pool. See `oxidefs_backend.c` for the pool globals.
        fn oxidefs_run_sync(fn_ptr: SyncFn, arg: *mut core::ffi::c_void) -> isize;

        /// Flushes + destroys the sync workqueue (at rmmod, called from
        /// `EngineFree::drop` *before* `oxidefs_deep_workqueue_destroy`
        /// — a sync worker may be in a cross-pool wait on the deep pool's
        /// `Zio::execute`, so the sync workers must drain first).
        fn oxidefs_sync_workqueue_destroy();
    }

    /// Run the deep work on the **second kworker** (the kernel build).
    ///
    /// Queues the trampoline on `ox_engine_deep_wq` (16 KiB stack) and
    /// blocks in `wait_for_completion_timeout(300 s)`. The caller's stack
    /// only pays for the dispatch frame (`queue_work` + `wait_for_completion`
    /// — a few hundred bytes), not for the callee chain.
    ///
    /// # Safety
    ///
    /// - `f` must be a **named** Rust fn (no captures — R6), with signature
    ///   `extern "C" fn(*mut c_void) -> isize` (the C `long` ABI). Its
    ///   `arg` must be a heap-resident context the trampoline reconstructs
    ///   its types from and drops at the end.
    /// - The caller must **not** free any memory the trampoline will access
    ///   (the `Arc<Zio>` / `&mut DslPool` must outlive the call — they are
    ///   heap-resident and refcounted, so they do).
    /// - The caller must **hold** any lock that the trampoline's body would
    ///   try to acquire (R4: no lock acquisition in the worker).
    ///
    /// # Returns
    ///
    /// The trampoline's `isize` result (its exact meaning is trampoline-
    /// specific: the zio trampoline returns the `ZioError` deep code, the
    /// sync trampoline the errno, the open trampoline a heap-result pointer
    /// tagged with bit 0 for Err), or a negative errno on a dispatch
    /// failure (`-ENOMEM`, `-EIO`).
    pub fn run_deep_raw(f: DeepFn, arg: *mut core::ffi::c_void) -> isize {
        unsafe { oxidefs_run_deep(f, arg) }
    }

    /// Run the sync work on the **dedicated sync worker** (the kernel
    /// build).
    ///
    /// Queues the trampoline on `ox_sync_tq` (1 worker, fresh 8 KiB
    /// kernel stack) and blocks in `cv_timedwait(300 s)`. The caller's
    /// stack only pays for the dispatch + wait frame, not for the callee
    /// chain (`DslPool::sync → write_dataset → DslExecutor → Objset /
    /// Dnode → ArcCache` — 10–17 KiB of chain).
    ///
    /// # Safety
    ///
    /// Same safety contract as [`run_deep_raw`] (R2/R3/R4, no lock
    /// acquisition in the worker). The trampoline receives a
    /// heap-resident `Box<SyncArgs>` (the `&mut Spa` / `&dyn TimeSource`
    /// references are `Send` — verified at the `Spa::sync` call site).
    pub fn run_sync_raw(f: SyncFn, arg: *mut core::ffi::c_void) -> isize {
        unsafe { oxidefs_run_sync(f, arg) }
    }

    /// Destroy the deep workqueue (at rmmod).
    pub fn deep_workqueue_destroy() {
        unsafe { oxidefs_deep_workqueue_destroy() }
    }

    /// Destroy the sync workqueue (at rmmod, *before* the deep pool —
    /// a sync worker may be in a cross-pool wait on the deep pool's
    /// `Zio::execute`).
    pub fn sync_workqueue_destroy() {
        unsafe { oxidefs_sync_workqueue_destroy() }
    }
}

#[cfg(feature = "no_std")]
pub use kernel::*;
