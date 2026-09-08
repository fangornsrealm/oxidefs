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
use std::sync::atomic::{AtomicU64, Ordering};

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
        }
    }

    // ── Pool registry ──────────────────────────────────────────────

    /// Register a pool in the context.
    ///
    /// If a pool with the same name is already registered it is replaced
    /// by the newly provided pool, and the new `Arc` is returned.
    pub fn register_pool(&self, pool: SafePool) -> Arc<SafePool> {
        let name = pool.name();
        let mut pools = self.pools.lock().expect("pools lock poisoned");
        let arc = Arc::new(pool);
        pools.insert(name, arc.clone());
        arc
    }

    /// Look up a pool by name.
    #[must_use]
    pub fn get_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.get(name).cloned()
    }

    /// Remove a pool from the context.
    ///
    /// Returns the removed pool, or `None` if not found.
    pub fn remove_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let mut pools = self.pools.lock().expect("pools lock poisoned");
        pools.remove(name)
    }

    /// List all registered pool names.
    #[must_use]
    pub fn pool_names(&self) -> Vec<String> {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.keys().cloned().collect()
    }

    /// Number of registered pools.
    #[must_use]
    pub fn pool_count(&self) -> usize {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.len()
    }

    // ── Open-file table ────────────────────────────────────────────

    /// Allocate a new file handle and register it.
    pub fn open_file(&self, dataset: Arc<SafeDataset>) -> FileId {
        let id = self.next_file_id.fetch_add(1, Ordering::SeqCst);
        let mut files = self.open_files.lock().expect("open_files lock poisoned");
        files.insert(id, OpenFile::new(dataset));
        id
    }

    /// Look up an open file by handle.
    #[must_use]
    pub fn get_open_file(&self, fh: FileId) -> Option<OpenFile> {
        let files = self.open_files.lock().expect("open_files lock poisoned");
        files.get(&fh).cloned()
    }

    /// Close (remove) an open file handle.
    ///
    /// Returns `true` if the handle was found and removed.
    pub fn close_file(&self, fh: FileId) -> bool {
        let mut files = self.open_files.lock().expect("open_files lock poisoned");
        files.remove(&fh).is_some()
    }

    /// Number of currently open files.
    #[must_use]
    pub fn open_file_count(&self) -> usize {
        let files = self.open_files.lock().expect("open_files lock poisoned");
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
    use oxidefs_core::pool::Pool;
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

    // ── Send + Sync ────────────────────────────────────────────────

    #[test]
    fn fuse_context_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FuseContext>();
        assert_send_sync::<SafePool>();
        assert_send_sync::<SafeDataset>();
    }
}
