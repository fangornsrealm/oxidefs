//! Per-connection state shared across all FUSE callbacks.
//!
//! [`FuseContext`] holds:
//!
//! - The pool registry (all pools known to the daemon).
//! - The open file table (file handles → dataset + offset).
//! - In-flight and error counters for diagnostics.
//!
//! All state is `Arc<Mutex<…>>` so that multiple FUSE kernel worker
//! threads can invoke handlers concurrently.

use oxidefs_kernel::sync::{Arc, Mutex};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use oxidefs_safe::{SafeDataset, SafePool};

/// A unique file handle assigned by the FUSE daemon.
///
/// The kernel returns this to the calling process in the `open`/`create`
/// reply and passes it back on `read`/`write`/`release`.
pub type FileId = u64;

/// An entry in the open-file table.
#[derive(Debug, Clone)]
pub struct OpenFile {
    /// The dataset this file belongs to.
    pub dataset: Arc<SafeDataset>,
    /// The file's current offset (bytes from the start of the file).
    pub offset: u64,
    /// Whether the file was opened with `O_DIRECT`.
    pub direct_io: bool,
}

impl OpenFile {
    /// Create a new open-file entry.
    #[must_use]
    pub fn new(dataset: Arc<SafeDataset>) -> Self {
        Self {
            dataset,
            offset: 0,
            direct_io: false,
        }
    }
}

/// Per-connection state for the FUSE daemon.
///
/// # Thread safety
///
/// All mutable state is guarded by `Mutex`. The lock hierarchy is:
/// 1. `pools` (pool registry)
/// 2. `open_files` (file table)
///
/// This prevents deadlocks when handlers need to hold both.
#[derive(Debug)]
pub struct FuseContext {
    /// All pools known to the daemon, keyed by name.
    pools: Mutex<HashMap<String, Arc<SafePool>>>,

    /// Open files, keyed by [`FileId`].
    open_files: Mutex<HashMap<FileId, OpenFile>>,

    /// Next file ID to assign.
    next_file_id: AtomicU64,

    /// Number of requests currently in flight.
    inflight: AtomicU64,

    /// Total number of errors returned to the kernel.
    total_errors: AtomicU64,

    /// Freeze-and-stop: set (once) when the daemon aborts after an
    /// unrecoverable error; from then on `dispatch` rejects every
    /// request with `EIO` and no pool is mutated further.
    aborted: AtomicBool,

    /// The reason recorded by the first [`Self::abort`] call
    /// (`None` until an abort happens), for diagnostics.
    fatal_reason: Mutex<Option<String>>,

    /// The engine root (`OFS_ROOT`) this context's control plane drives
    /// against (K5 D7.2). When set, the dataset-control verbs that have a
    /// real engine counterpart — snapshot / clone / snapshot-list — open the
    /// pool from this root and call the engine verb (`crate::engine::Pool`)
    /// instead of pushing a fake `SafeDataset` row into the data-model
    /// registry. `None` (the [`Self::new`] default) keeps the MVP
    /// wire-parity data-model path.
    engine_root: Option<PathBuf>,
}

impl FuseContext {
    /// Create a new empty context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pools: Mutex::new(HashMap::new()),
            open_files: Mutex::new(HashMap::new()),
            next_file_id: AtomicU64::new(1),
            inflight: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            aborted: AtomicBool::new(false),
            fatal_reason: Mutex::new(None),
            engine_root: None,
        }
    }

    /// Create a context whose control plane drives the engine at `root`
    /// (K5 D7.2): the snapshot / clone / snapshot-list verbs open the pool
    /// from `root` and call the real engine verbs instead of the
    /// data-model registry. See [`Self::engine_root`].
    #[must_use]
    pub fn with_engine_root(root: PathBuf) -> Self {
        let mut ctx = Self::new();
        ctx.engine_root = Some(root);
        ctx
    }

    /// The engine root this context's control plane drives against (K5
    /// D7.2), if any. `None` selects the MVP wire-parity data-model path.
    #[must_use]
    pub fn engine_root(&self) -> Option<&Path> {
        self.engine_root.as_deref()
    }

    // ── Pool registry ──────────────────────────────────────────────

    /// Register a pool in the context.
    ///
    /// If a pool with the same name is already registered it is replaced
    /// by the newly provided pool, and the new `Arc` is returned.
    pub fn register_pool(&self, pool: SafePool) -> Arc<SafePool> {
        let name = pool.name();
        let mut pools = self.pools.lock();
        let arc = Arc::new(pool);
        pools.insert(name, arc.clone());
        arc
    }

    /// Look up a pool by name.
    #[must_use]
    pub fn get_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let pools = self.pools.lock();
        pools.get(name).cloned()
    }

    /// Remove a pool from the context.
    ///
    /// Returns the removed pool, or `None` if not found.
    pub fn remove_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let mut pools = self.pools.lock();
        pools.remove(name)
    }

    /// List all registered pool names.
    #[must_use]
    pub fn pool_names(&self) -> Vec<String> {
        let pools = self.pools.lock();
        pools.keys().cloned().collect()
    }

    /// Number of registered pools.
    #[must_use]
    pub fn pool_count(&self) -> usize {
        let pools = self.pools.lock();
        pools.len()
    }

    // ── Open-file table ────────────────────────────────────────────

    /// Allocate a new file handle and register it.
    pub fn open_file(&self, dataset: Arc<SafeDataset>) -> FileId {
        let id = self.next_file_id.fetch_add(1, Ordering::SeqCst);
        let mut files = self.open_files.lock();
        files.insert(id, OpenFile::new(dataset));
        id
    }

    /// Look up an open file by handle.
    #[must_use]
    pub fn get_open_file(&self, fh: FileId) -> Option<OpenFile> {
        let files = self.open_files.lock();
        files.get(&fh).cloned()
    }

    /// Close (remove) an open file handle.
    ///
    /// Returns `true` if the handle was found and removed.
    pub fn close_file(&self, fh: FileId) -> bool {
        let mut files = self.open_files.lock();
        files.remove(&fh).is_some()
    }

    /// Number of currently open files.
    #[must_use]
    pub fn open_file_count(&self) -> usize {
        let files = self.open_files.lock();
        files.len()
    }

    // ── Counters ───────────────────────────────────────────────────

    /// Increment the in-flight request counter.
    pub fn begin_request(&self) {
        self.inflight.fetch_add(1, Ordering::SeqCst);
    }

    /// Decrement the in-flight request counter.
    pub fn end_request(&self) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Current number of in-flight requests.
    #[must_use]
    pub fn inflight_count(&self) -> u64 {
        self.inflight.load(Ordering::SeqCst)
    }

    /// Record an error (increment the total error counter).
    pub fn record_error(&self) {
        self.total_errors.fetch_add(1, Ordering::SeqCst);
    }

    /// Total number of errors returned to the kernel.
    #[must_use]
    pub fn total_errors(&self) -> u64 {
        self.total_errors.load(Ordering::SeqCst)
    }

    // ── Freeze-and-stop (fatal-error containment) ─────────────

    /// Abort the daemon after an unrecoverable error (the freeze-and-stop
    /// requirement, requirement 1 of the three-part stop):
    ///
    /// - records `reason` (first call wins),
    /// - emits a conclusive `log::error!` with the reason, and
    /// - flips the `aborted` flag; from that moment on, [`dispatch`](
    ///   crate::data::dispatch) rejects **every** request with `EIO` —
    ///   no further mutation of any pool is possible through this context.
    ///
    /// The flag is sticky: once aborted, the context stays aborted.
    pub fn abort(&self, reason: &str) {
        {
            let mut fatal = self.fatal_reason.lock();
            if fatal.is_none() {
                *fatal = Some(reason.to_string());
            }
        }
        // The flag flip is the one-way commit (SeqCst: every thread that
        // observes the abort afterwards must also see the recorded reason).
        self.aborted.store(true, Ordering::SeqCst);
        let reason = self.fatal_reason().unwrap_or_default();
        log::error!(
            "oxidefs_fuse: FATAL — aborting daemon: {reason}; \
             all subsequent I/O will be rejected with EIO"
        );
    }

    /// Whether the daemon has been aborted (freeze-and-stop).
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    /// The reason recorded by the first [`Self::abort`] call, if any.
    #[must_use]
    pub fn fatal_reason(&self) -> Option<String> {
        self.fatal_reason.lock().clone()
    }

    /// Full freeze-and-stop sequence for this context:
    ///
    /// 1. [`Self::abort`] — stop new I/O immediately (requirement: "safely
    ///    stop operation": from this instant, `dispatch` rejects everything
    ///    with `EIO`), and
    /// 2. freeze every registered pool into its terminal `Frozen` state so
    ///    the pool models hold their last correct state and report it as
    ///    such (requirement: "freeze the pools in their last correct
    ///    state"). A pool that refuses the transition (e.g. it was never
    ///    online) is logged; the abort itself has already taken effect.
    pub fn abort_all_pools(&self, reason: &str) {
        self.abort(reason);
        let pools = self.pools.lock().values().cloned().collect::<Vec<_>>();
        for pool in &pools {
            if let Err(e) = pool.freeze() {
                log::error!(
                    "oxidefs_fuse: FATAL — could not freeze pool '{}': {e} (daemon is still aborted)",
                    pool.name()
                );
            }
        }
    }
}

impl Default for FuseContext {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::dataset::{Dataset, DatasetType};
    use oxidefs_core::pool::{Pool, PoolState};
    use oxidefs_core::types::{DatasetId, PoolId};

    fn make_pool(name: &str) -> SafePool {
        let p = Pool::try_new(PoolId::from_u64(1), name.to_string(), 0, vec![]).unwrap();
        SafePool::new(p)
    }

    fn make_dataset(name: &str) -> SafeDataset {
        let d = Dataset::new(
            DatasetId::from_u64(1),
            name.to_string(),
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        );
        SafeDataset::new(d)
    }

    // ── pool registry ──────────────────────────────────────────────

    #[test]
    fn register_and_get_pool() {
        let ctx = FuseContext::new();
        let arc = ctx.register_pool(make_pool("tank"));
        assert_eq!(arc.name(), "tank");
        assert!(ctx.get_pool("tank").is_some());
        assert!(ctx.get_pool("nope").is_none());
        assert_eq!(ctx.pool_count(), 1);
    }

    #[test]
    fn register_duplicate_pool_replaces() {
        let ctx = FuseContext::new();
        let a = ctx.register_pool(make_pool("tank"));
        let b = ctx.register_pool(make_pool("tank"));
        // The second registration replaces the first.
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(ctx.pool_count(), 1);
    }

    #[test]
    fn remove_pool() {
        let ctx = FuseContext::new();
        ctx.register_pool(make_pool("tank"));
        assert!(ctx.remove_pool("tank").is_some());
        assert!(ctx.get_pool("tank").is_none());
        assert!(ctx.remove_pool("tank").is_none());
    }

    #[test]
    fn pool_names() {
        let ctx = FuseContext::new();
        ctx.register_pool(make_pool("alpha"));
        ctx.register_pool(make_pool("beta"));
        let mut names = ctx.pool_names();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    // ── open-file table ────────────────────────────────────────────

    #[test]
    fn open_and_close_file() {
        let ctx = FuseContext::new();
        let ds = Arc::new(make_dataset("tank/data"));
        let fh = ctx.open_file(ds);
        assert_eq!(ctx.open_file_count(), 1);

        let of = ctx.get_open_file(fh).unwrap();
        assert_eq!(of.dataset.name(), "tank/data");
        assert_eq!(of.offset, 0);

        assert!(ctx.close_file(fh));
        assert_eq!(ctx.open_file_count(), 0);
        assert!(!ctx.close_file(fh));
    }

    #[test]
    fn file_ids_are_unique() {
        let ctx = FuseContext::new();
        let ds = Arc::new(make_dataset("tank/data"));
        let fh1 = ctx.open_file(ds.clone());
        let fh2 = ctx.open_file(ds);
        assert_ne!(fh1, fh2);
    }

    // ── counters ───────────────────────────────────────────────────

    #[test]
    fn inflight_counters() {
        let ctx = FuseContext::new();
        assert_eq!(ctx.inflight_count(), 0);
        ctx.begin_request();
        ctx.begin_request();
        assert_eq!(ctx.inflight_count(), 2);
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 1);
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 0);
    }

    #[test]
    fn error_counter() {
        let ctx = FuseContext::new();
        assert_eq!(ctx.total_errors(), 0);
        ctx.record_error();
        ctx.record_error();
        assert_eq!(ctx.total_errors(), 2);
    }

    // ── freeze-and-stop ──────────────────────────────────────

    #[test]
    fn abort_is_sticky_and_records_first_reason() {
        let ctx = FuseContext::new();
        assert!(!ctx.is_aborted());
        assert_eq!(ctx.fatal_reason(), None);

        ctx.abort("reason one");
        assert!(ctx.is_aborted());
        assert_eq!(ctx.fatal_reason().as_deref(), Some("reason one"));

        // Second abort: the flag is already set and the first reason wins.
        ctx.abort("reason two");
        assert!(ctx.is_aborted());
        assert_eq!(ctx.fatal_reason().as_deref(), Some("reason one"));
    }

    #[test]
    fn abort_all_pools_freezes_online_pools() {
        let ctx = FuseContext::new();
        let tank = ctx.register_pool(make_pool("tank"));
        tank.transition_to(PoolState::Active).unwrap();

        ctx.abort_all_pools("simulated daemon crash");

        assert!(ctx.is_aborted());
        assert_eq!(
            ctx.fatal_reason().as_deref(),
            Some("simulated daemon crash")
        );
        assert_eq!(tank.state(), PoolState::Frozen);

        // Frozen is terminal: nothing may un-freeze the pool.
        assert!(tank.transition_to(PoolState::Active).is_err());
        assert_eq!(tank.state(), PoolState::Frozen);
    }

    #[test]
    fn abort_all_pools_tolerates_offline_pools() {
        // A pool that was never brought online cannot transition to
        // Frozen — that must not stop the abort itself.
        let ctx = FuseContext::new();
        let tank = ctx.register_pool(make_pool("tank")); // stays Creating
        ctx.abort_all_pools("simulated daemon crash");
        assert!(ctx.is_aborted());
        assert_eq!(tank.state(), PoolState::Creating);
    }

    // ── Send + Sync ────────────────────────────────────────────────

    #[test]
    fn fuse_context_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FuseContext>();
        assert_send_sync::<SafePool>();
        assert_send_sync::<SafeDataset>();
    }
}
