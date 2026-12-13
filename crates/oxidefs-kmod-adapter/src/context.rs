//! # context — `OxidefsContext`: the in-kernel pool / open-file registry
//! (`44_PLAN_KMOD_ENGINE.md` §2.6)
//!
//! The single shared object that lives behind the `/dev/oxidefs` misc device
//! for the life of the module. It is the in-kernel counterpart of
//! `oxidefs-fuse`'s `FuseContext`: it maps *names* (pools, datasets, open file
//! handles) to *engine state* — and, per §2.0, the **engine's persisted state
//! is the source of truth**, not a `SafePool`-style shadow model. A
//! `PoolHandle` wraps a live [`oxidefs_zfs::DslPool`]; dataset operations
//! lock the pool's own `DslPool` (its mutation methods are `&mut self`), which
//! is the same serialization the C `zfsvfs` / `dsl_pool` lock provides.
//!
//! ## Lock order (do not invert — §2.6)
//!
//! ```text
//!   OxidefsContext::pools        (outermost; the name → handle table)
//!       └── PoolHandle::pool     (per-pool; serializes DslPool mutation)
//!             └── dataset        (engine-internal; a &mut DslDataset under DslPool)
//! ```
//!
//! `open_files` is a *separate* table (file handle → dataset + offset); it is
//! **never** held across a pool lock, so it does not participate in the
//! hierarchy above. The dispatch layer (`crate::dispatch`) is the only caller
//! that takes more than one of these locks, and it always acquires them in the
//! order above. The engine's mutation methods are `&mut self`, so holding
//! `PoolHandle::pool` is what serializes a dataset op — a second op on the same
//! pool simply blocks on the `Mutex`.
//!
//! ## `no_std`
//!
//! `Send + Sync` (the invariant in `oxidefs-kernel/src/lib.rs`): the handles
//! are `oxidefs_kernel::sync::Arc` + `Mutex` (core-atomic backed), the maps are
//! `alloc::collections::BTreeMap` (or `std::collections::BTreeMap` in the
//! std build), and the counters are `core::sync::atomic::AtomicU64`. Nothing
//! here names a `std` type on the `no_std` path, so the whole struct can be
//! dropped into a `#[pin_data]` module as the misc device's private data.

use oxidefs_kernel::sync::{Arc, Mutex};

#[cfg(feature = "no_std")]
use alloc::boxed::Box;
#[cfg(feature = "no_std")]
use alloc::collections::BTreeMap;
#[cfg(feature = "no_std")]
use alloc::string::{String, ToString};
#[cfg(feature = "no_std")]
use alloc::vec::Vec;

#[cfg(not(feature = "no_std"))]
use std::collections::BTreeMap;
#[cfg(not(feature = "no_std"))]
use std::string::{String, ToString};

use oxidefs_core::{Error, OxideResult};
use oxidefs_zfs::Spa;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ─────────────────────────────────────────────────────────────────────
// PoolHandle — one live pool, locked per-pool
// ─────────────────────────────────────────────────────────────────────

/// One registered pool: its name plus a per-pool mutex around the live
/// [`Spa`] (the Storage Pool Abstraction — the vdev tree, the labels,
/// and the dataset layer [`oxidefs_zfs::DslPool`] at `spa.dsl`).
///
/// The handle owns the whole pool, not just the dataset layer: the pool-level
/// verbs (export / scrub / vdev ops) mutate the `Spa`'s vdevs and labels, and
/// the dataset verbs run on `spa.dsl` — one lock serializes both, matching C's
/// single `spa` lock (C `zfsvfs` / `dsl_pool` lock). Because the engine's
/// mutating methods take `&mut self`, holding this `Mutex` is what serializes
/// every operation on this pool. Readers (status, dataset listing) also take
/// it — the engine's getters are `&self`, but a single `Mutex` is simpler and
/// deadlock-free, matching the FUSE front-end which locks the pool for every
/// operation.
///
/// The handle is shared with open files via [`Arc`] so an open file can hold
/// its pool alive after the pool is removed from the registry (C keeps the
/// `dsl_pool` refcounted the same way).
#[derive(Debug)]
pub struct PoolHandle {
    /// The pool name (the registry key).
    pub name: String,
    /// The live engine pool (`Spa`: vdevs + labels + the `DslPool` dataset
    /// layer at [`Spa::dsl`]), serialized by this `Mutex`.
    ///
    /// Heap-boxed (kernel stack budget, 2026-12-13): a 1,784 B `Spa` by
    /// value in a frame reserves a 1,784 B sret/local slot; `Box<Spa>`
    /// moves that to the heap (the pre-pinned pool) and leaves a pointer
    /// in the frame.
    pub spa: Mutex<Box<Spa>>,
}

impl PoolHandle {
    /// Wrap a live pool under its per-pool lock.
    pub fn new(name: String, spa: Box<Spa>) -> Self {
        Self {
            name,
            spa: Mutex::new(spa),
        }
    }

    /// The pool's free space (C `dsl_pool_free_space`) — a read through the
    /// lock (C `zfs_ioc_pool_stats`).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.spa.lock().dsl.free_space()
    }

    /// The pool's used space (C `dsl_pool_space_used`).
    #[must_use]
    pub fn used_space(&self) -> u64 {
        self.spa.lock().dsl.used_space()
    }

    /// The allocatable space (C `dsl_pool_space_available`).
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.spa.lock().dsl.space_available()
    }

    /// The number of datasets in the pool (C `dp_map`).
    #[must_use]
    pub fn dataset_count(&self) -> usize {
        self.spa.lock().dsl.datasets().len()
    }

    /// Resolve a caller name (`pool/...` or relative) to its dataset object id
    /// (C `dsl_dataset_head` + `dp_map` lookup).
    pub fn dataset_dsobj(&self, name: &str) -> OxideResult<u64> {
        let dsl = &self.spa.lock().dsl;
        let full = dsl.resolve_name(name)?;
        dsl.dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)
    }
}

// ─────────────────────────────────────────────────────────────────────
// OpenFile — one open file handle (fh → dataset + offset)
// ─────────────────────────────────────────────────────────────────────

/// One entry in the open-file table: a user-visible file handle mapped to the
/// dataset it names, the dataset's object id (the data-plane `zoid` root), and
/// the file's current read/write offset (the `lseek` state the FUSE `open` /
/// `read` / `write` path maintains).
///
/// The `Arc<PoolHandle>` keeps the pool (and its `DslPool`) alive for as long
/// as any file on it is open, even if the pool is removed from the registry —
/// mirroring C's refcounted `dsl_pool` / `zfsvfs` (an open file is not lost by
/// `zpool export` until it is closed).
#[derive(Debug, Clone)]
pub struct OpenFile {
    /// The file handle (the `u64` the misc device handed to user space).
    pub fh: u64,
    /// The pool the dataset lives in (kept alive for the file's lifetime).
    pub pool: Arc<PoolHandle>,
    /// The dataset's object id within the pool (the `zoid` root for I/O).
    pub dsobj: u64,
    /// Current file offset (`lseek`), in bytes.
    pub offset: u64,
    /// `O_RDWR` / `O_WRONLY` / … flag subset (kept from the open(2) `flags`).
    pub flags: u32,
}

// ─────────────────────────────────────────────────────────────────────
// OxidefsContext — the shared registry (module-static, behind the device)
// ─────────────────────────────────────────────────────────────────────

/// The in-kernel pool / dataset / open-file registry for `/dev/oxidefs`.
///
/// A single `OxidefsContext` is created in the module `init` and stored as the
/// misc device's private data; every ioctl and every open/read/write on
/// `/dev/oxidefs` routes through it. It is the *stable, version-independent*
/// state of the module — the version-sensitive bits (the `miscdevice` vtable,
/// the `UserSlice` copies, the `CStr` device name) live in `compat.rs`
/// (`oxidefs-kmodule`) and are the only things that differ across 6.18 / 6.19 /
/// 7.x (Gate A, §1.4/§1.6).
///
/// ## Counters
///
/// `inflight` and `total_errors` are the same two the FUSE `FuseContext`
/// keeps (in-flight ioctls and cumulative dispatch failures), used by the
/// status / introspection commands and the E5 hardening gates. They are
/// `core` atomics, so they are `no_std`-clean and `Send + Sync`.
#[derive(Debug)]
pub struct OxidefsContext {
    /// Pool name → live pool handle. **Outermost lock** in the §2.6 hierarchy.
    pools: Mutex<BTreeMap<String, Arc<PoolHandle>>>,

    /// Open file handle → open-file state. A *separate* table (never held
    /// across a pool lock), so it sits outside the pool hierarchy.
    open_files: Mutex<BTreeMap<u64, OpenFile>>,

    /// Next file handle to hand out (monotonic, starting at 1).
    next_file_id: AtomicU64,

    /// Number of ioctls currently in flight (increment on entry, decrement on
    /// exit of `crate::dispatch`).
    inflight: AtomicU64,

    /// Cumulative count of dispatch failures (errno ≠ 0), for the status /
    /// hardening gates (E5).
    total_errors: AtomicU64,

    /// Freeze-and-stop: set (once) when the module aborts after an
    /// unrecoverable error. From that moment on, [`crate::dispatch::dispatch`]
    /// refuses **every** ioctl with EIO and no pool is mutated further —
    /// the in-kernel half of the "freeze and stop" requirement (the
    /// kernel module's `#[panic_handler]` is the caller of [`Self::abort`]).
    aborted: AtomicBool,
}

impl OxidefsContext {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pools: Mutex::new(BTreeMap::new()),
            open_files: Mutex::new(BTreeMap::new()),
            next_file_id: AtomicU64::new(1),
            inflight: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            aborted: AtomicBool::new(false),
        }
    }

    // -- pools ----------------------------------------------------------

    /// Register a live pool under `name`, returning a shared handle to it.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`] if the pool is already registered (C
    /// `zfs_ioc_pool_create` → `already exists`).
    pub fn register_pool(&self, name: &str, spa: Box<Spa>) -> OxideResult<Arc<PoolHandle>> {
        let mut pools = self.pools.lock();
        if pools.contains_key(name) {
            return Err(Error::AlreadyExists);
        }
        let handle = Arc::new(PoolHandle::new(name.to_string(), spa));
        pools.insert(name.to_string(), handle.clone());
        Ok(handle)
    }

    /// Look up a live pool by name (C `dsl_pool_lookup`).
    pub fn get_pool(&self, name: &str) -> Option<Arc<PoolHandle>> {
        self.pools.lock().get(name).cloned()
    }

    /// Remove a pool from the registry by name.
    ///
    /// Returns `true` if it was present. Open files that reference the pool
    /// keep it alive (their `Arc<PoolHandle>` outlives the registry entry, as
    /// in C), so removing here only detaches the name.
    pub fn remove_pool(&self, name: &str) -> bool {
        self.pools.lock().remove(name).is_some()
    }

    /// The set of registered pool names (sorted), for `zpool list`-style
    /// introspection and the K2 gates.
    #[must_use]
    pub fn pool_names(&self) -> Vec<String> {
        let pools = self.pools.lock();
        pools.keys().cloned().collect()
    }

    /// The number of registered pools.
    #[must_use]
    pub fn pool_count(&self) -> usize {
        self.pools.lock().len()
    }

    // -- freeze-and-stop -------------------------------------------------

    /// Abort the module after an unrecoverable error (the in-kernel
    /// freeze-and-stop requirement):
    ///
    /// - emits a conclusive `log::error!` naming the reason (in-kernel the
    ///   `log` facade maps to the kernel log, i.e. dmesg — the "system
    ///   log" the requirement asks for), and
    /// - flips the `aborted` flag; from that moment on, every
    ///   [`crate::dispatch::dispatch`] call is refused with `EIO`
    ///   (`Error::Io`) before touching a pool, so the pools hold their
    ///   last correct state ("freeze" + "safely stop").
    ///
    /// The flag is sticky (once aborted, always aborted). The kernel
    /// module's `#[panic_handler]` — which must live in the module binary
    /// itself — calls this with the panic message, then stops.
    pub fn abort(&self, reason: &str) {
        if !self.aborted.swap(true, Ordering::SeqCst) {
            log::error!(
                "oxidefs: FATAL — {reason}; aborting: all further ioctls will be refused with EIO"
            );
        }
    }

    /// Mark the module aborted **without logging** (allocation-free).
    ///
    /// This is the last-resort path used from the Rust allocation-error
    /// handler, where any `log::`/`format!` call would itself attempt an
    /// allocation — which, mid-OOM, re-enters the allocation-error handler
    /// (infinite recursion → stack overflow → kernel oops). The flag flip is
    /// a lock-free atomic store, so it is safe in that context. The reason
    /// ("why we halted") is deliberately *not* recorded here — it is second-
    /// grade information; the primary signal is the flag itself, which makes
    /// every subsequent ioctl refuse with `EIO` (see [`crate::dispatch::dispatch`]).
    pub fn halt(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    /// Whether the module has been aborted (freeze-and-stop).
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    // -- open files -----------------------------------------------------

    /// Allocate the next unique file handle (monotonic from 1).
    #[must_use]
    pub fn next_file_id(&self) -> u64 {
        // `fetch_add` returns the *previous* value, which is the one to hand
        // out; the counter is then advanced for the next caller.
        self.next_file_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Record an open file and return its handle.
    pub fn open_file(&self, pool: Arc<PoolHandle>, dsobj: u64, flags: u32) -> OxideResult<u64> {
        let fh = self.next_file_id();
        let entry = OpenFile {
            fh,
            pool,
            dsobj,
            offset: 0,
            flags,
        };
        let mut open_files = self.open_files.lock();
        open_files.insert(fh, entry);
        Ok(fh)
    }

    /// Look up an open file by handle.
    pub fn get_open_file(&self, fh: u64) -> Option<OpenFile> {
        self.open_files.lock().get(&fh).cloned()
    }

    /// Close an open file by handle. Returns `true` if it was open.
    pub fn close_file(&self, fh: u64) -> bool {
        self.open_files.lock().remove(&fh).is_some()
    }

    /// Advance an open file's offset by `delta` (the `lseek` / post-I/O
    /// update). `None` if the handle is not open.
    pub fn advance_offset(&self, fh: u64, delta: i64) -> Option<u64> {
        let mut open_files = self.open_files.lock();
        let entry = open_files.get_mut(&fh)?;
        entry.offset = entry.offset.checked_add_signed(delta)?;
        Some(entry.offset)
    }

    /// The number of currently open files.
    #[must_use]
    pub fn open_file_count(&self) -> usize {
        self.open_files.lock().len()
    }

    // -- counters -------------------------------------------------------

    /// Increment the in-flight ioctl count (call on ioctl entry).
    #[must_use]
    pub fn inflight_begin(&self) -> u64 {
        self.inflight.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Decrement the in-flight ioctl count (call on ioctl exit).
    pub fn inflight_end(&self) {
        self.inflight.fetch_sub(1, Ordering::Relaxed);
    }

    /// Record a dispatch failure (errno ≠ 0) for the hardening gates.
    pub fn record_error(&self) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// The current in-flight ioctl count.
    #[must_use]
    pub fn inflight(&self) -> u64 {
        self.inflight.load(Ordering::Relaxed)
    }

    /// The cumulative dispatch-failure count.
    #[must_use]
    pub fn total_errors(&self) -> u64 {
        self.total_errors.load(Ordering::Relaxed)
    }
}

impl Default for OxidefsContext {
    fn default() -> Self {
        Self::new()
    }
}

// `Send + Sync` (the `oxidefs-kernel` invariant): `Arc` / `Mutex` / atomics /
// `BTreeMap` are all `Send + Sync`, and `DslPool` is `Send + Sync` (the engine
// is shared via `Arc + Mutex`, exactly as documented in `zfsfs/fs.rs`). This
// is what lets a single `OxidefsContext` sit behind the misc device and be
/// reached from every open / ioctl, on every thread, with no extra indirection.
//
// `Send`/`Sync` are asserted at compile time below so a future field that is
// not `Send + Sync` breaks the build immediately rather than surfacing as a
// kernel panic at load.
const fn _assert_send_sync<T: Send + Sync>() {}
const _CTX_IS_SEND_SYNC: () = _assert_send_sync::<OxidefsContext>();
const _POOL_IS_SEND_SYNC: () = _assert_send_sync::<PoolHandle>();

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a real pool over a fresh temp vdev (pre-size the vdev file, wrap
    /// it in `FileBlockIo`, then `Spa::create` — the same chain the
    /// `SpaPool::create` control plane uses). 128 MiB is plenty for the
    /// labels + MOS + name ZAP + root dataset.
    ///
    /// Returns the pool plus the `TempDir` that keeps the vdev file alive —
    /// callers must keep the returned `TempDir` in scope for the pool's
    /// lifetime.
    fn make_pool(name: &str) -> (Box<Spa>, tempfile::TempDir) {
        use oxidefs_kernel::sync::Arc;
        use oxidefs_kernel::time::TimeSource;
        use oxidefs_kernel::FileBlockIo;
        use oxidefs_zfs::vdev::VdevKind;

        struct StdTime;
        impl TimeSource for StdTime {
            fn monotonic_ns(&self) -> u64 {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            }
            fn wallclock_ns(&self) -> u64 {
                self.monotonic_ns()
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let vdev = dir.path().join(format!("{name}.vdev"));
        let vdev_size: u64 = 128 << 20;
        std::fs::File::create(&vdev)
            .expect("create vdev")
            .set_len(vdev_size)
            .expect("pre-size vdev");
        let io = FileBlockIo::open(&vdev, 4096).expect("open blockio");
        let dev = Arc::from_concrete(Arc::new(io));
        let path = vdev.display().to_string();
        let leaves = vec![(path, VdevKind::File, dev, vdev_size)];
        let spa = Spa::create(
            name,
            leaves,
            &StdTime,
            // The tests' entropy source (Component 4): the deterministic
            // `SplitMixEntropy` fixture (C draws from `random_get_pseudo_bytes`;
            // the oracle masks the values).
            oxidefs_kernel::entropy_arc(oxidefs_kernel::SplitMixEntropy::default()),
        )
        .expect("create pool");
        (spa, dir)
    }

    /// `OxidefsContext` is `Send + Sync` (required for a module-static behind
    /// the misc device). Compile-time assertion; this is the runtime-free proof
    /// the §2.6 hierarchy is shareable across threads.
    #[test]
    fn context_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OxidefsContext>();
        assert_send_sync::<PoolHandle>();
    }

    #[test]
    fn register_get_remove_round_trip() {
        let ctx = OxidefsContext::new();
        assert!(ctx.get_pool("tank").is_none());
        assert_eq!(ctx.pool_count(), 0);

        // Register a real pool → present under its name. `_vdev` (the TempDir)
        // keeps the vdev file alive for the test's lifetime.
        let (pool, _vdev) = make_pool("tank");
        let handle = ctx.register_pool("tank", pool).expect("register pool");
        assert!(ctx.get_pool("tank").is_some());
        assert_eq!(ctx.pool_names(), vec!["tank".to_string()]);
        assert_eq!(ctx.pool_count(), 1);
        assert_eq!(handle.name, "tank");

        // Duplicate registration is refused (C: "pool name already exists") —
        // the check fires before the (unused) second pool is ever touched, so
        // it is built over its own vdev to keep the assertion honest.
        let (dup, _vdev2) = make_pool("tank2");
        assert!(matches!(
            ctx.register_pool("tank", dup),
            Err(Error::AlreadyExists)
        ));

        // Removal detaches the name (an open file's `Arc` would keep the pool
        // alive past removal, exactly as in C).
        assert!(ctx.remove_pool("tank"));
        assert!(ctx.get_pool("tank").is_none());
        assert!(!ctx.remove_pool("tank"));
        assert_eq!(ctx.pool_count(), 0);
        let _ = handle;
    }

    #[test]
    fn file_ids_are_unique_and_monotonic() {
        let ctx = OxidefsContext::new();
        let a = ctx.next_file_id();
        let b = ctx.next_file_id();
        let c = ctx.next_file_id();
        assert_eq!(a, 1);
        assert_eq!(b, 2);
        assert_eq!(c, 3);
    }

    #[test]
    fn open_and_close_file_tracks_count() {
        let ctx = OxidefsContext::new();
        assert_eq!(ctx.open_file_count(), 0);

        // `open_file` stores an `Arc<PoolHandle>`; build one over a fresh temp
        // vdev. `_vdev` keeps the vdev file alive for the test's lifetime.
        let (pool, _vdev) = make_pool("tank");
        let handle = Arc::new(PoolHandle::new("tank".to_string(), pool));

        // Opening a file inserts it and bumps the count.
        let fh = ctx.open_file(handle.clone(), 1, 0).expect("open_file");
        assert_eq!(ctx.open_file_count(), 1);

        // The offset starts at 0 and advances by the delta on a known handle.
        assert_eq!(ctx.advance_offset(fh, 5), Some(5));
        assert_eq!(ctx.advance_offset(fh, 3), Some(8));

        // `advance_offset` on an unknown handle returns None (no panic).
        assert_eq!(ctx.advance_offset(999_999, 5), None);

        // Closing a present handle removes it and decrements the count.
        assert!(ctx.close_file(fh));
        assert_eq!(ctx.open_file_count(), 0);

        // Closing an absent handle is a no-op (returns false).
        let absent = ctx.close_file(999_999);
        assert!(!absent);
    }

    #[test]
    fn inflight_counter_is_balanced() {
        let ctx = OxidefsContext::new();
        assert_eq!(ctx.inflight(), 0);
        let _ = ctx.inflight_begin();
        let _ = ctx.inflight_begin();
        assert_eq!(ctx.inflight(), 2);
        ctx.inflight_end();
        assert_eq!(ctx.inflight(), 1);
        ctx.inflight_end();
        assert_eq!(ctx.inflight(), 0);
    }

    #[test]
    fn total_errors_accumulates() {
        let ctx = OxidefsContext::new();
        assert_eq!(ctx.total_errors(), 0);
        ctx.record_error();
        ctx.record_error();
        ctx.record_error();
        assert_eq!(ctx.total_errors(), 3);
    }
}
