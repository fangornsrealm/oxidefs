//! # oxidefs-safe
//!
//! Thread-safe Rust representations of OxideFS core structures.
//!
//! This crate provides the **safe, thread-safe** layer of the OxideFS
//! architecture. Every pointer in the C source (`spa_t *`, `vdev_t *`,
//! `dsl_dataset_t *`, …) is replaced with `Option<Arc<Mutex<T>>>`, making
//! all structures safe to share across threads without data races.
//!
//! ## Architecture
//!
//! ```text
//!  C source (OpenZFS)          oxidefs-core           oxidefs-safe
//!  ───────────────────         ──────────────         ──────────────
//!  spa_t  ──────►  cabi::ZpoolStat   ──────►  SafePool
//!  vdev_t ──────►  cabi::ZpoolVdev   ──────►  SafeVdev
//!  dsl_ds_t ─────►  cabi::ZfsStat    ──────►  SafeDataset
//!
//!  Pointers:                 Raw C layout:          Arc<Mutex<T>>:
//!  struct X *child;    ──►   child: *mut X   ──►   child: Option<Arc<Mutex<X>>>
//! ```
//!
//! ## Design invariants
//!
//! 1. **Thread safety.** Every public type in this crate is `Send + Sync`.
//!    Shared ownership is expressed via `Arc`; mutation is guarded by `Mutex`.
//! 2. **No raw pointers.** Safe Rust code never touches raw pointers. The
//!    C-ABI boundary is confined to `oxidefs-core::cabi`.
//! 3. **Bidirectional conversion.** Each safe type provides:
//!    - `to_capi()` → the `#[repr(C)]` struct (for FFI / ioctl)
//!    - `from_capi()` ← the `#[repr(C)]` struct (from FFI / ioctl)
//! 4. **Readability.** This is a reference implementation. Code is explicit,
//!    not clever. Optimisation is a later pass.
//!
//! ## MVP coverage (Phase 2)
//!
//! | Safe type     | Wraps (core)        | Children (Arc\<Mutex\>)              |
//! |---------------|---------------------|--------------------------------------|
//! | `SafePool`    | `Pool`              | `Vec<Arc<SafeVdev>>`, datasets       |
//! | `SafeVdev`    | `Vdev`              | `Vec<Arc<SafeVdev>>` (children)      |
//! | `SafeDataset` | `Dataset`           | `Option<Arc<SafeDataset>>` (origin)  |
//! | `SafeSnapshot`| `SnapshotInfo`      | —                                    |
//! | `SafeClone`   | `CloneInfo`         | —                                    |
//!
//! The full structure hierarchy is derived from the
//! `data/struct-children.json` lookup table (produced by
//! `oxidefs-analyze`).

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

#[cfg(feature = "no_std")]
use alloc::string::String;
#[cfg(feature = "no_std")]
use alloc::vec::Vec;

use oxidefs_kernel::sync::{Arc, Mutex, MutexGuard, TryLockError};

use oxidefs_core::dataset::{Dataset, DatasetState, DatasetType};
use oxidefs_core::error::OxideResult;
use oxidefs_core::pool::{Pool, PoolState};
use oxidefs_core::types::PoolId;
use oxidefs_core::vdev::{Vdev, VdevRole, VdevState};

// ─────────────────────────────────────────────────────────────────────
// Re-exports
// ─────────────────────────────────────────────────────────────────────

// (Core types are already imported via `use oxidefs_core::types::{...}` above;
//  downstream crates should import directly from `oxidefs_core`.)

// Synchronization primitives (Arc, Mutex, MutexGuard, TryLockError) are
// provided by `oxidefs-kernel::sync`, which works identically in std
// (userspace) and no_std (in-kernel) builds.

// ─────────────────────────────────────────────────────────────────────
// Helper: shared-mutex cell
// ─────────────────────────────────────────────────────────────────────

/// A thread-safe, shareable cell.
///
/// This is the building block for all "pointer" fields in the safe
/// structures. Where the C source has `struct X *child;`, the safe
/// source has `Option<SharedCell<X>>`.
///
/// # Why `Arc<Mutex<T>>` and not `Rc<RefCell<T>>`?
///
/// - `Arc` is `Send + Sync`, so the structure can cross thread
///   boundaries (required for the kernel module and FUSE layer, which
///   are multi-threaded).
/// - `Mutex` is appropriate for the MVP: contention is low (few
///   concurrent writers per pool), and `Mutex` is simpler to reason
///   about than `RwLock` or lock-free alternatives.
///
/// # Deadlock avoidance
///
/// Locks are always acquired in a consistent global order:
/// Pool → Vdev → Dataset. A child never holds a lock on its parent
/// while acquiring a lock on its children.
#[derive(Debug)]
pub struct SharedCell<T> {
    #[allow(dead_code)] // field accessed via methods; kept for layout symmetry
    inner: Mutex<T>,
}

impl<T> SharedCell<T> {
    /// Create a new shared cell.
    #[must_use]
    pub fn new(value: T) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(value),
        })
    }

    /// Lock and get a guard.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock().expect("oxidefs-safe: mutex poisoned")
    }

    /// Try to lock (non-blocking).
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError> {
        self.inner.try_lock()
    }

    /// Replace the value.
    pub fn replace(&self, value: T) -> T {
        core::mem::replace(&mut *self.lock(), value)
    }

    /// Get a reference without locking (unsafe; only valid if you can
    /// guarantee no other thread is mutating).
    ///
    /// # Safety
    ///
    /// Get a reference to the inner value by cloning it out.
    ///
    /// This acquires the lock, clones the value, and releases the lock.
    /// It is the sound alternative to the removed `get_unchecked` which
    /// had no way to return a valid `&T` from a `Mutex<T>` without
    /// holding the guard.
    ///
    /// # Panics
    ///
    /// Panics if the mutex is poisoned.
    pub fn get_ref(&self) -> T
    where
        T: Clone,
    {
        self.inner
            .lock()
            .expect("oxidefs-safe: mutex poisoned")
            .clone()
    }
}

// NOTE: `SharedCell` deliberately does NOT implement `Clone`. A `Clone`
// impl that panics (or silently shares the `Mutex`) violates the trait
// contract; to get another handle, `Arc::clone(&shared_cell)` is the
// correct idiom, and to deep-copy the inner value use
// `SharedCell::new(shared_cell.get_ref())`.

// ─────────────────────────────────────────────────────────────────────
// SafePool
// ─────────────────────────────────────────────────────────────────────

/// Thread-safe pool.
///
/// Wraps the `oxidefs_core::Pool` model and provides `Send + Sync`
/// semantics. Child vdevs and datasets are stored as
/// `Option<Arc<SafeVdev>>` / `Option<Arc<SafeDataset>>`, mirroring
/// the C pointer fields `spa_t.vdevs` and `spa_t.datasets`.
///
/// # Example
///
/// ```rust
/// use oxidefs_safe::SafePool;
/// use oxidefs_core::pool::{Pool, PoolState};
/// use oxidefs_core::types::PoolId;
///
/// let core_pool = Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).unwrap();
/// let safe_pool = SafePool::new(core_pool);
///
/// // Lock and mutate
/// {
///     let mut p = safe_pool.lock();
///     p.state = PoolState::Active;
/// }
///
/// // Read
/// assert_eq!(safe_pool.lock().name, "tank");
/// ```
#[derive(Debug)]
pub struct SafePool {
    /// The core pool data. Guarded by a Mutex for thread safety.
    inner: Mutex<Pool>,

    /// Child vdevs. In the C source these are `vdev_t *vdevs[]`;
    /// here each is a shared, thread-safe cell.
    ///
    /// Guarded by a `Mutex` for interior mutability, so that code holding
    /// an `Arc<SafePool>` can still mutate the vdev topology (e.g.
    /// `zpool add` / `zpool remove` in the FUSE control plane).
    vdevs: Mutex<Vec<Arc<SafeVdev>>>,

    /// Child datasets. In the C source these are `dsl_dataset_t *`;
    /// here each is a shared, thread-safe cell.
    ///
    /// Guarded by a `Mutex` for interior mutability, so that code holding
    /// an `Arc<SafePool>` can still add/remove datasets (e.g.
    /// `zfs create` / `zfs destroy` in the FUSE control plane).
    datasets: Mutex<Vec<Arc<SafeDataset>>>,
}

impl SafePool {
    /// Create a new `SafePool` from a core `Pool`.
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self {
            inner: Mutex::new(pool),
            vdevs: Mutex::new(Vec::new()),
            datasets: Mutex::new(Vec::new()),
        }
    }

    /// Lock the pool for reading/writing.
    #[must_use]
    pub fn lock(&self) -> MutexGuard<'_, Pool> {
        self.inner.lock().expect("SafePool: mutex poisoned")
    }

    /// Try to lock (non-blocking).
    pub fn try_lock(&self) -> Result<MutexGuard<'_, Pool>, TryLockError> {
        self.inner.try_lock()
    }

    /// Add a child vdev.
    pub fn add_vdev(&mut self, vdev: SafeVdev) {
        let mut vdevs = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
        vdevs.push(Arc::new(vdev));
    }

    /// Add a child dataset.
    pub fn add_dataset(&mut self, ds: SafeDataset) {
        let mut datasets = self
            .datasets
            .lock()
            .expect("SafePool: datasets mutex poisoned");
        datasets.push(Arc::new(ds));
    }

    /// Replace the child vdevs list.
    ///
    /// This is a `&self` operation (interior mutability) so that code
    /// holding an `Arc<SafePool>` can still update the vdev topology
    /// (e.g. `zpool add` / `zpool remove` in the FUSE control plane).
    pub fn replace_vdevs(&self, vdevs: Vec<Arc<SafeVdev>>) {
        let mut list = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
        *list = vdevs;
    }

    /// Replace the child datasets list.
    ///
    /// This is a `&self` operation (interior mutability) so that code
    /// holding an `Arc<SafePool>` can still add/remove datasets
    /// (e.g. `zfs create` / `zfs destroy` in the FUSE control plane).
    pub fn replace_datasets(&self, datasets: Vec<Arc<SafeDataset>>) {
        let mut list = self
            .datasets
            .lock()
            .expect("SafePool: datasets mutex poisoned");
        *list = datasets;
    }

    /// Add a vdev to the vdevs list (interior mutability, `&self`).
    pub fn push_vdev(&self, vdev: Arc<SafeVdev>) {
        let mut vdevs = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
        vdevs.push(vdev);
    }

    /// Add a dataset to the datasets list (interior mutability, `&self`).
    pub fn push_dataset(&self, ds: Arc<SafeDataset>) {
        let mut datasets = self
            .datasets
            .lock()
            .expect("SafePool: datasets mutex poisoned");
        datasets.push(ds);
    }

    /// Remove the first dataset whose name matches `name`.
    ///
    /// Returns the removed dataset, or `None` if not found.
    pub fn remove_dataset_by_name(&self, name: &str) -> Option<Arc<SafeDataset>> {
        let mut datasets = self
            .datasets
            .lock()
            .expect("SafePool: datasets mutex poisoned");
        let idx = datasets.iter().position(|d| d.name() == name)?;
        Some(datasets.remove(idx))
    }

    /// Get the vdevs.
    ///
    /// Returns a `MutexGuard` view; while held, the underlying vdev list
    /// cannot be mutated from elsewhere. Indexing, `iter()`, `len()`, and
    /// `is_empty()` all work via `Deref`.
    #[must_use]
    pub fn vdevs(&self) -> MutexGuard<'_, Vec<Arc<SafeVdev>>> {
        self.vdevs.lock().expect("SafePool: vdevs mutex poisoned")
    }

    /// Get the datasets.
    ///
    /// Returns a `MutexGuard` view; while held, the underlying dataset list
    /// cannot be mutated from elsewhere. Indexing, `iter()`, `len()`, and
    /// `is_empty()` all work via `Deref`.
    #[must_use]
    pub fn datasets(&self) -> MutexGuard<'_, Vec<Arc<SafeDataset>>> {
        self.datasets
            .lock()
            .expect("SafePool: datasets mutex poisoned")
    }

    /// The pool name.
    #[must_use]
    pub fn name(&self) -> String {
        self.lock().name.clone()
    }

    /// The pool state.
    #[must_use]
    pub fn state(&self) -> PoolState {
        self.lock().state
    }

    /// The pool ID.
    #[must_use]
    pub fn id(&self) -> PoolId {
        self.lock().id
    }

    /// Attempt a state transition.
    pub fn transition_to(&self, target: PoolState) -> OxideResult<()> {
        let mut p = self.lock();
        p.transition_to(target)
    }

    /// Freeze the pool after an unrecoverable error (freeze-and-stop):
    /// transition it to [`PoolState::Frozen`], the terminal state that
    /// refuses all further I/O and never leaves.
    ///
    /// This records the frozen state in the pool model (and therefore in
    /// every [`to_capi`](Self::to_capi) snapshot taken afterwards); the
    /// engine-level flush + stop lives in `oxidefs_zfs` (`Spa::freeze`),
    /// which the caller performs on its own `Spa` before / alongside this.
    ///
    /// # Errors
    ///
    /// [`oxidefs_core::Error::PoolStateError`] if the pool is not in an
    /// online state (an offline pool has nothing to freeze). A pool that
    /// is **already** frozen is refused as well — freezing is a one-way
    /// transition and the state is already final.
    pub fn freeze(&self) -> OxideResult<()> {
        if self.state().is_frozen() {
            return Err(oxidefs_core::Error::PoolStateError.into());
        }
        self.transition_to(PoolState::Frozen).inspect_err(|e| {
            log::error!("safe: FATAL — failed to freeze pool '{}': {e}", self.name());
        })
    }

    // ── C-ABI conversion ────────────────────────────────────────────

    /// Convert to the C-ABI `ZpoolStat` (for FFI / ioctl).
    ///
    /// This performs a safe → C conversion. The resulting `ZpoolStat`
    /// is a snapshot; it does not live-update as the pool changes.
    #[must_use]
    pub fn to_capi(&self) -> oxidefs_core::cabi::ZpoolStat {
        oxidefs_core::cabi::SafePoolStat::from_pool(&self.lock()).into()
    }

    /// Convert from a C-ABI `ZpoolStat`.
    ///
    /// This performs a C → safe conversion. The resulting `SafePool`
    /// is a new, independent copy; it is not linked back to the
    /// original C allocation.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that the `ZpoolStat` is valid and
    /// that any `nvlist` handles it contains point to live memory
    /// (or are null).
    pub fn from_capi(stat: &oxidefs_core::cabi::ZpoolStat) -> Self {
        let safe_stat = oxidefs_core::cabi::SafePoolStat::from_c(stat);
        Self::new(safe_stat.to_pool())
    }
}

// SafePool is Send + Sync by construction: all fields are
// Arc<Mutex<T>> (which is Send + Sync when T: Send + Sync).
// The compile-time assertions in the tests module verify this.

// ─────────────────────────────────────────────────────────────────────
// SafeVdev
// ─────────────────────────────────────────────────────────────────────

/// Thread-safe vdev (virtual device).
///
/// Wraps the `oxidefs_core::Vdev` model. Child devices (disks in a
/// mirror/raidz) are stored as `Option<Arc<SafeVdev>>`, mirroring
/// the C `vdev_t *child_vdevs[]`.
#[derive(Debug)]
pub struct SafeVdev {
    inner: Mutex<Vdev>,

    /// Child vdevs (the individual disks in a mirror/raidz group).
    /// `None` for a leaf (single) vdev.
    ///
    /// Guarded by a `Mutex` for interior mutability, so that code holding
    /// an `Arc<SafeVdev>` can still mutate the child list (e.g.
    /// `zpool attach` in the FUSE control plane).
    children: Mutex<Vec<Arc<SafeVdev>>>,
}

impl SafeVdev {
    /// Create a new `SafeVdev`.
    #[must_use]
    pub fn new(vdev: Vdev) -> Self {
        Self {
            inner: Mutex::new(vdev),
            children: Mutex::new(Vec::new()),
        }
    }

    /// Lock the vdev.
    #[must_use]
    pub fn lock(&self) -> MutexGuard<'_, Vdev> {
        self.inner.lock().expect("SafeVdev: mutex poisoned")
    }

    /// The vdev path.
    #[must_use]
    pub fn path(&self) -> String {
        self.lock().path.clone()
    }

    /// The vdev state.
    #[must_use]
    pub fn state(&self) -> VdevState {
        self.lock().state
    }

    /// The vdev role.
    #[must_use]
    pub fn role(&self) -> VdevRole {
        self.lock().role
    }

    /// Add a child vdev.
    pub fn add_child(&mut self, child: SafeVdev) {
        let mut children = self
            .children
            .lock()
            .expect("SafeVdev: children mutex poisoned");
        children.push(Arc::new(child));
    }

    /// Add a child vdev (interior mutability, `&self`).
    ///
    /// This allows code holding an `Arc<SafeVdev>` to grow the vdev's
    /// child list (e.g. `zpool attach` in the FUSE control plane).
    pub fn push_child(&self, child: Arc<SafeVdev>) {
        let mut children = self
            .children
            .lock()
            .expect("SafeVdev: children mutex poisoned");
        children.push(child);
    }

    /// Remove the first child whose path matches `path`.
    ///
    /// Returns the removed child, or `None` if no child has that path.
    pub fn remove_child_by_path(&self, path: &str) -> Option<Arc<SafeVdev>> {
        let mut children = self
            .children
            .lock()
            .expect("SafeVdev: children mutex poisoned");
        let idx = children.iter().position(|c| c.path() == path)?;
        Some(children.remove(idx))
    }

    /// Get the children.
    ///
    /// Returns a `MutexGuard` view; while held, the underlying child list
    /// cannot be mutated from elsewhere. Indexing, `iter()`, `len()`, and
    /// `is_empty()` all work via `Deref`.
    #[must_use]
    pub fn children(&self) -> MutexGuard<'_, Vec<Arc<SafeVdev>>> {
        self.children
            .lock()
            .expect("SafeVdev: children mutex poisoned")
    }

    /// Attempt a state transition.
    pub fn transition_to(&self, target: VdevState) -> OxideResult<()> {
        let mut v = self.lock();
        v.transition_to(target)
    }

    // ── C-ABI conversion ────────────────────────────────────────────

    /// Convert to the C-ABI `ZpoolVdev`.
    #[must_use]
    pub fn to_capi(&self) -> oxidefs_core::cabi::ZpoolVdev {
        let v = self.lock();
        oxidefs_core::cabi::ZpoolVdev {
            zv_path: [0i8; oxidefs_core::cabi::MAXNAMELEN], // simplified
            zv_state: v.state.to_c_state(),
            zv_role: match v.role {
                VdevRole::Data => 0,
                VdevRole::Log => 1,
                VdevRole::Cache => 2,
                VdevRole::Special => 3,
            },
            zv_type: 0, // simplified: single
            zv_pad: 0,
            zv_id: v.id.to_u64(),
            zv_capacity: v.stats.capacity,
            zv_allocated: v.stats.allocated,
            zv_free: v.stats.free,
            zv_reserved: 0,
            zv_io_ops: v.stats.io_ops,
            zv_bytes_read: v.stats.bytes_read,
            zv_bytes_written: v.stats.bytes_written,
            zv_io_error_count: v.stats.io_error_count,
            zv_checksum_error_count: v.stats.checksum_error_count,
            zv_correctable_error_count: v.stats.correctable_error_count,
            zv_num_children: {
                let children = self
                    .children
                    .lock()
                    .expect("SafeVdev: children mutex poisoned");
                children.len() as u32
            },
            zv_pad2: 0,
            zv_last_io_time: v.stats.last_io_timestamp_ns,
        }
    }
}

// SafeVdev is Send + Sync by construction (same reasoning as SafePool).

// ─────────────────────────────────────────────────────────────────────
// SafeDataset
// ─────────────────────────────────────────────────────────────────────

/// Thread-safe dataset.
///
/// Wraps the `oxidefs_core::Dataset` model. The origin snapshot
/// (for clones) is stored as `Option<Arc<SafeDataset>>`, mirroring
/// the C `dsl_dataset_t.origin` pointer.
#[derive(Debug)]
pub struct SafeDataset {
    inner: Mutex<Dataset>,

    /// If this is a clone: a reference to the origin snapshot dataset.
    /// `None` for non-clone datasets.
    origin: Option<Arc<SafeDataset>>,

    /// Snapshots of this dataset.
    snapshots: Vec<Arc<SafeDataset>>,

    /// Clones derived from this dataset's snapshots.
    clones: Vec<Arc<SafeDataset>>,
}

impl SafeDataset {
    /// Create a new `SafeDataset`.
    #[must_use]
    pub fn new(ds: Dataset) -> Self {
        Self {
            inner: Mutex::new(ds),
            origin: None,
            snapshots: Vec::new(),
            clones: Vec::new(),
        }
    }

    /// Lock the dataset.
    #[must_use]
    pub fn lock(&self) -> MutexGuard<'_, Dataset> {
        self.inner.lock().expect("SafeDataset: mutex poisoned")
    }

    /// The dataset name.
    #[must_use]
    pub fn name(&self) -> String {
        self.lock().name.clone()
    }

    /// The dataset type.
    #[must_use]
    pub fn dataset_type(&self) -> DatasetType {
        self.lock().dataset_type
    }

    /// The dataset state.
    #[must_use]
    pub fn state(&self) -> DatasetState {
        self.lock().state
    }

    /// Set the origin (for clones).
    pub fn set_origin(&mut self, origin: Arc<SafeDataset>) {
        self.origin = Some(origin);
    }

    /// Get the origin.
    #[must_use]
    pub fn origin(&self) -> Option<&Arc<SafeDataset>> {
        self.origin.as_ref()
    }

    /// Add a snapshot.
    pub fn add_snapshot(&mut self, snap: SafeDataset) {
        self.snapshots.push(Arc::new(snap));
    }

    /// Add a clone.
    pub fn add_clone(&mut self, clone: SafeDataset) {
        self.clones.push(Arc::new(clone));
    }

    /// Get the snapshots.
    #[must_use]
    pub fn snapshots(&self) -> &[Arc<SafeDataset>] {
        &self.snapshots
    }

    /// Get the clones.
    #[must_use]
    pub fn clones(&self) -> &[Arc<SafeDataset>] {
        &self.clones
    }

    /// Attempt a state transition.
    pub fn transition_to(&self, target: DatasetState) -> OxideResult<()> {
        let mut ds = self.lock();
        ds.transition_to(target)
    }

    // ── C-ABI conversion ────────────────────────────────────────────

    /// Convert to the C-ABI `ZfsStat`.
    #[must_use]
    pub fn to_capi(&self) -> oxidefs_core::cabi::ZfsStat {
        oxidefs_core::cabi::SafeZfsStat::from_dataset(&self.lock()).into()
    }

    /// Convert from a C-ABI `ZfsStat`.
    ///
    /// # Safety
    /// See `SafePool::from_capi` for the contract.
    pub fn from_capi(stat: &oxidefs_core::cabi::ZfsStat) -> Self {
        let safe_stat = oxidefs_core::cabi::SafeZfsStat::from_c(stat);
        Self::new(safe_stat.to_dataset())
    }
}

// SafeDataset is Send + Sync by construction (same reasoning as SafePool).

// ─────────────────────────────────────────────────────────────────────
// SafeDrr* — send/receive replay record wrappers
// ─────────────────────────────────────────────────────────────────────
//
// The 12 `drr_*` records are the fixed-size headers of a raw `zfs send` /
// `zfs receive` stream. Each is a `#[repr(C)]` leaf in `oxidefs-core::cabi`
// (Phase 2.4). These `Safe*` wrappers add:
//   (b) a `Send + Sync` compile-time assertion,
//   (c) a `to_capi` / `from_capi` roundtrip, and
//   (d) confirmation that no field is a raw pointer (all are scalars), so
//       the "pointer fields → `Option<Arc<Mutex<...>>>`" rule is vacuously
//       satisfied.
//
// Because every `drr_*` field is a scalar, the safe wrapper is a thin
// `Copy`/`Clone` holder around the C-ABI struct. No `Arc<Mutex<..>>` is
// needed — there are no child struct pointers to share across threads.

use oxidefs_core::cabi::{
    DrrBegin, DrrChecksum, DrrEnd, DrrFree, DrrFreeobjects, DrrObject, DrrObjectRange, DrrRedact,
    DrrSpill, DrrWrite, DrrWriteByref, DrrWriteEmbedded,
};

/// A generic thread-safe holder for a scalar-only C-ABI replay record.
///
/// `SafeDrr<T>` is `Send + Sync` for every `T: Copy` (all `drr_*` types are
/// `Copy`), which is the invariant required by the "Safe pointers" rule in
/// the plan — there are no raw pointers inside any of them.
#[derive(Debug, Clone, Copy)]
pub struct SafeDrr<T: Copy> {
    rec: T,
}

impl<T: Copy> SafeDrr<T> {
    /// Create a new wrapper around an existing C-ABI record.
    #[must_use]
    pub fn new(rec: T) -> Self {
        Self { rec }
    }

    /// The underlying C-ABI record (a snapshot).
    #[must_use]
    pub fn to_capi(&self) -> T {
        self.rec
    }

    /// Wrap an existing C-ABI record (inverse of `to_capi`).
    #[must_use]
    pub fn from_capi(rec: &T) -> Self {
        Self { rec: *rec }
    }

    /// Read a reference to the underlying record.
    #[must_use]
    pub fn as_c(&self) -> &T {
        &self.rec
    }

    /// Write a new value in place.
    pub fn replace(&mut self, rec: T) {
        self.rec = rec;
    }
}

impl<T: Copy + Default> Default for SafeDrr<T> {
    fn default() -> Self {
        Self { rec: T::default() }
    }
}

/// Convenience type aliases so callers can write `SafeDrrBegin` etc.
pub type SafeDrrBegin = SafeDrr<DrrBegin>;
pub type SafeDrrEnd = SafeDrr<DrrEnd>;
pub type SafeDrrObject = SafeDrr<DrrObject>;
pub type SafeDrrFreeobjects = SafeDrr<DrrFreeobjects>;
pub type SafeDrrWrite = SafeDrr<DrrWrite>;
pub type SafeDrrFree = SafeDrr<DrrFree>;
pub type SafeDrrWriteByref = SafeDrr<DrrWriteByref>;
pub type SafeDrrSpill = SafeDrr<DrrSpill>;
pub type SafeDrrWriteEmbedded = SafeDrr<DrrWriteEmbedded>;
pub type SafeDrrObjectRange = SafeDrr<DrrObjectRange>;
pub type SafeDrrRedact = SafeDrr<DrrRedact>;
pub type SafeDrrChecksum = SafeDrr<DrrChecksum>;

// Re-export the scalar helpers used inside `DrrWrite` / `DrrWriteByref` /
// `DrrSpill` / `DrrObjectRange` so downstream code can reference them via
// `oxidefs_safe::{ZioCksum, DdtKey}` without importing `oxidefs_core` directly.
pub use oxidefs_core::cabi::{DdtKey as SafeDdtKey, ZioCksum as SafeZioCksum};

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, not(feature = "no_std")))]
mod tests {
    use super::*;
    use oxidefs_core::types::{DatasetId, VdevId};

    fn sample_pool() -> Pool {
        Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).expect("valid pool")
    }

    fn sample_vdev() -> Vdev {
        Vdev::new(VdevId::from_u64(0), "/dev/sda", VdevRole::Data)
    }

    fn sample_dataset() -> Dataset {
        Dataset::new(
            DatasetId::from_u64(5),
            "tank/data",
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        )
    }

    // -- SharedCell ------------------------------------------------------

    #[test]
    fn shared_cell_basic() {
        let cell = SharedCell::new(42u64);
        assert_eq!(*cell.lock(), 42);
        cell.replace(100);
        assert_eq!(*cell.lock(), 100);
    }

    #[test]
    fn shared_cell_try_lock() {
        let cell = SharedCell::new(42u64);
        let _guard = cell.lock();
        // While the lock is held, try_lock should fail
        assert!(cell.try_lock().is_err());
        // After releasing, it should succeed
        drop(_guard);
        assert!(cell.try_lock().is_ok());
    }

    // -- SafePool ----------------------------------------------------------

    #[test]
    fn safe_pool_new() {
        let pool = SafePool::new(sample_pool());
        assert_eq!(pool.name(), "tank");
        assert_eq!(pool.id(), PoolId::from_u64(1));
        assert_eq!(pool.state(), PoolState::Creating);
        assert!(pool.vdevs().is_empty());
        assert!(pool.datasets().is_empty());
    }

    #[test]
    fn safe_pool_transition() {
        let pool = SafePool::new(sample_pool());
        pool.transition_to(PoolState::Active).unwrap();
        assert_eq!(pool.state(), PoolState::Active);

        // Illegal transition should fail
        pool.transition_to(PoolState::Creating).unwrap_err();
        // State should be unchanged
        assert_eq!(pool.state(), PoolState::Active);
    }

    #[test]
    fn safe_pool_freeze_is_terminal() {
        let pool = SafePool::new(sample_pool());
        pool.transition_to(PoolState::Active).unwrap();

        // Online → Frozen is legal; the state is final.
        pool.freeze().unwrap();
        assert_eq!(pool.state(), PoolState::Frozen);
        assert!(pool.state().is_frozen());

        // Nothing may leave Frozen, not even a transition attempt.
        pool.transition_to(PoolState::Active).unwrap_err();
        assert_eq!(pool.state(), PoolState::Frozen);

        // Freezing an already-frozen pool is refused (one-way).
        pool.freeze().unwrap_err();
        assert_eq!(pool.state(), PoolState::Frozen);
    }

    #[test]
    fn safe_pool_freeze_refused_when_offline() {
        // A pool that was never brought online has nothing to freeze.
        let pool = SafePool::new(sample_pool());
        assert_eq!(pool.state(), PoolState::Creating);
        pool.freeze().unwrap_err();
        assert_eq!(pool.state(), PoolState::Creating);
    }

    #[test]
    fn safe_pool_add_vdev_and_dataset() {
        let mut pool = SafePool::new(sample_pool());
        pool.add_vdev(SafeVdev::new(sample_vdev()));
        pool.add_dataset(SafeDataset::new(sample_dataset()));

        assert_eq!(pool.vdevs().len(), 1);
        assert_eq!(pool.datasets().len(), 1);
        assert_eq!(pool.vdevs()[0].path(), "/dev/sda");
        assert_eq!(pool.datasets()[0].name(), "tank/data");
    }

    #[test]
    fn safe_pool_send_sync() {
        // Compile-time check: SafePool must be Send + Sync
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafePool>();
        assert_sync::<SafePool>();
    }

    // -- SafeVdev ----------------------------------------------------------

    #[test]
    fn safe_vdev_new() {
        let vdev = SafeVdev::new(sample_vdev());
        assert_eq!(vdev.path(), "/dev/sda");
        assert_eq!(vdev.state(), VdevState::Online);
        assert_eq!(vdev.role(), VdevRole::Data);
        assert!(vdev.children().is_empty());
    }

    #[test]
    fn safe_vdev_transition() {
        let vdev = SafeVdev::new(sample_vdev());
        vdev.transition_to(VdevState::Degraded).unwrap();
        assert_eq!(vdev.state(), VdevState::Degraded);

        // Recovery
        vdev.transition_to(VdevState::Online).unwrap();
        assert_eq!(vdev.state(), VdevState::Online);
    }

    #[test]
    fn safe_vdev_add_child() {
        let mut parent = SafeVdev::new(sample_vdev());
        parent.add_child(SafeVdev::new(Vdev::new(
            VdevId::from_u64(1),
            "/dev/sda1",
            VdevRole::Data,
        )));
        assert_eq!(parent.children().len(), 1);
        assert_eq!(parent.children()[0].path(), "/dev/sda1");
    }

    #[test]
    fn safe_vdev_to_capi() {
        let vdev = SafeVdev::new(sample_vdev());
        let capi = vdev.to_capi();
        assert_eq!(capi.zv_state, VdevState::Online.to_c_state());
        assert_eq!(capi.zv_id, 0);
    }

    #[test]
    fn safe_vdev_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeVdev>();
        assert_sync::<SafeVdev>();
    }

    // -- SafeDataset -------------------------------------------------------

    #[test]
    fn safe_dataset_new() {
        let ds = SafeDataset::new(sample_dataset());
        assert_eq!(ds.name(), "tank/data");
        assert_eq!(ds.dataset_type(), DatasetType::Filesystem);
        assert_eq!(ds.state(), DatasetState::Online);
        assert!(ds.origin().is_none());
        assert!(ds.snapshots().is_empty());
        assert!(ds.clones().is_empty());
    }

    #[test]
    fn safe_dataset_snapshot_and_clone() {
        let mut ds = SafeDataset::new(sample_dataset());

        // Create a snapshot
        let snap = SafeDataset::new(Dataset::new(
            DatasetId::from_u64(10),
            "tank/data@snap1",
            PoolId::from_u64(1),
            DatasetType::Snapshot,
        ));
        ds.add_snapshot(snap);
        assert_eq!(ds.snapshots().len(), 1);

        // Create a clone from the snapshot
        let mut clone = SafeDataset::new(Dataset::new(
            DatasetId::from_u64(20),
            "tank/data-clone",
            PoolId::from_u64(1),
            DatasetType::Clone,
        ));
        clone.set_origin(Arc::clone(&ds.snapshots()[0]));
        ds.add_clone(clone);
        assert_eq!(ds.clones().len(), 1);
    }

    #[test]
    fn safe_dataset_transition() {
        let ds = SafeDataset::new(sample_dataset());
        ds.transition_to(DatasetState::Readonly).unwrap();
        assert_eq!(ds.state(), DatasetState::Readonly);

        ds.transition_to(DatasetState::Online).unwrap();
        assert_eq!(ds.state(), DatasetState::Online);
    }

    #[test]
    fn safe_dataset_to_capi() {
        let ds = SafeDataset::new(sample_dataset());
        let capi = ds.to_capi();
        assert_eq!(capi.zs_type, DatasetType::Filesystem.to_c_type());
        assert_eq!(capi.zs_state, DatasetState::Online.to_c_state());
    }

    #[test]
    fn safe_dataset_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDataset>();
        assert_sync::<SafeDataset>();
    }

    // -- Multi-threaded test ----------------------------------------------

    #[test]
    fn multi_threaded_pool() {
        use std::sync::Arc as StdArc;
        use std::thread;

        let pool = StdArc::new(SafePool::new(sample_pool()));

        let mut handles = Vec::new();
        for _i in 0..4 {
            let p = StdArc::clone(&pool);
            handles.push(thread::spawn(move || {
                p.transition_to(PoolState::Active).ok();
                p.name()
            }));
        }

        for h in handles {
            let name = h.join().unwrap();
            assert_eq!(name, "tank");
        }
    }

    // -- Round-trip: safe → capi → safe ------------------------------------

    #[test]
    fn pool_roundtrip_through_capi() {
        let original = SafePool::new(sample_pool());
        original.transition_to(PoolState::Active).unwrap();

        let capi = original.to_capi();
        let restored = SafePool::from_capi(&capi);

        assert_eq!(restored.name(), "tank");
        assert_eq!(restored.state(), PoolState::Active);
    }

    #[test]
    fn dataset_roundtrip_through_capi() {
        let original = SafeDataset::new(sample_dataset());

        let capi = original.to_capi();
        let restored = SafeDataset::from_capi(&capi);

        assert_eq!(restored.name(), "tank/data");
        assert_eq!(restored.dataset_type(), DatasetType::Filesystem);
        assert_eq!(restored.state(), DatasetState::Online);
    }

    // -- SafeDrr<T> — Send+Sync compile-time assertions -------------------

    #[test]
    fn safe_drr_begin_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrBegin>();
        assert_sync::<SafeDrrBegin>();
    }

    #[test]
    fn safe_drr_end_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrEnd>();
        assert_sync::<SafeDrrEnd>();
    }

    #[test]
    fn safe_drr_object_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrObject>();
        assert_sync::<SafeDrrObject>();
    }

    #[test]
    fn safe_drr_freeobjects_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrFreeobjects>();
        assert_sync::<SafeDrrFreeobjects>();
    }

    #[test]
    fn safe_drr_write_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrWrite>();
        assert_sync::<SafeDrrWrite>();
    }

    #[test]
    fn safe_drr_free_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrFree>();
        assert_sync::<SafeDrrFree>();
    }

    #[test]
    fn safe_drr_write_byref_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrWriteByref>();
        assert_sync::<SafeDrrWriteByref>();
    }

    #[test]
    fn safe_drr_spill_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrSpill>();
        assert_sync::<SafeDrrSpill>();
    }

    #[test]
    fn safe_drr_write_embedded_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrWriteEmbedded>();
        assert_sync::<SafeDrrWriteEmbedded>();
    }

    #[test]
    fn safe_drr_object_range_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrObjectRange>();
        assert_sync::<SafeDrrObjectRange>();
    }

    #[test]
    fn safe_drr_redact_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrRedact>();
        assert_sync::<SafeDrrRedact>();
    }

    #[test]
    fn safe_drr_checksum_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SafeDrrChecksum>();
        assert_sync::<SafeDrrChecksum>();
    }

    // -- SafeDrr<T> — to_capi / from_capi roundtrip tests ------------------
    //
    // We use `mem::zeroed()` to construct the C-ABI records (all fields are
    // primitive integers / integer arrays) and then set the specific fields
    // we want to verify. This avoids depending on exact type aliases for
    // padding and name-array fields.

    #[test]
    fn safe_drr_begin_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrBegin>() };
        rec.drr_magic = 0x2F61_D211_0000_0001;
        rec.drr_toguid = 42;
        rec.drr_fromguid = 99;

        let safe = SafeDrrBegin::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrBegin::from_capi(&capi);
        let final_rec = restored.to_capi();
        assert_eq!(final_rec.drr_magic, 0x2F61_D211_0000_0001);
        assert_eq!(final_rec.drr_toguid, 42);
        assert_eq!(final_rec.drr_fromguid, 99);
    }

    #[test]
    fn safe_drr_end_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrEnd>() };
        rec.drr_toguid = 77;
        rec.drr_checksum.zc_word = [1, 2, 3, 4];

        let safe = SafeDrrEnd::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrEnd::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_toguid, 77);
        assert_eq!(restored.to_capi().drr_checksum.zc_word, [1, 2, 3, 4]);
    }

    #[test]
    fn safe_drr_object_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrObject>() };
        rec.drr_object = 100;
        rec.drr_blksz = 4096;
        rec.drr_toguid = 5;

        let safe = SafeDrrObject::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrObject::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 100);
        assert_eq!(restored.to_capi().drr_blksz, 4096);
        assert_eq!(restored.to_capi().drr_toguid, 5);
    }

    #[test]
    fn safe_drr_freeobjects_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrFreeobjects>() };
        rec.drr_firstobj = 10;
        rec.drr_numobjs = 20;
        rec.drr_toguid = 30;

        let safe = SafeDrrFreeobjects::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrFreeobjects::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_firstobj, 10);
        assert_eq!(restored.to_capi().drr_numobjs, 20);
        assert_eq!(restored.to_capi().drr_toguid, 30);
    }

    #[test]
    fn safe_drr_write_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrWrite>() };
        rec.drr_object = 50;
        rec.drr_logical_size = 4096;
        rec.drr_toguid = 3;

        let safe = SafeDrrWrite::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrWrite::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 50);
        assert_eq!(restored.to_capi().drr_logical_size, 4096);
        assert_eq!(restored.to_capi().drr_toguid, 3);
    }

    #[test]
    fn safe_drr_free_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrFree>() };
        rec.drr_object = 60;
        rec.drr_length = 8192;
        rec.drr_toguid = 4;

        let safe = SafeDrrFree::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrFree::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 60);
        assert_eq!(restored.to_capi().drr_length, 8192);
        assert_eq!(restored.to_capi().drr_toguid, 4);
    }

    #[test]
    fn safe_drr_write_byref_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrWriteByref>() };
        rec.drr_object = 70;
        rec.drr_refobject = 80;
        rec.drr_toguid = 5;

        let safe = SafeDrrWriteByref::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrWriteByref::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 70);
        assert_eq!(restored.to_capi().drr_refobject, 80);
        assert_eq!(restored.to_capi().drr_toguid, 5);
    }

    #[test]
    fn safe_drr_spill_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrSpill>() };
        rec.drr_object = 90;
        rec.drr_length = 4096;
        rec.drr_toguid = 8;

        let safe = SafeDrrSpill::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrSpill::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 90);
        assert_eq!(restored.to_capi().drr_length, 4096);
        assert_eq!(restored.to_capi().drr_toguid, 8);
    }

    #[test]
    fn safe_drr_write_embedded_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrWriteEmbedded>() };
        rec.drr_object = 100;
        rec.drr_length = 4096;
        rec.drr_toguid = 9;

        let safe = SafeDrrWriteEmbedded::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrWriteEmbedded::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 100);
        assert_eq!(restored.to_capi().drr_length, 4096);
        assert_eq!(restored.to_capi().drr_toguid, 9);
    }

    #[test]
    fn safe_drr_object_range_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrObjectRange>() };
        rec.drr_firstobj = 10;
        rec.drr_numslots = 100;
        rec.drr_toguid = 12;

        let safe = SafeDrrObjectRange::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrObjectRange::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_firstobj, 10);
        assert_eq!(restored.to_capi().drr_numslots, 100);
        assert_eq!(restored.to_capi().drr_toguid, 12);
    }

    #[test]
    fn safe_drr_redact_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrRedact>() };
        rec.drr_object = 110;
        rec.drr_length = 4096;
        rec.drr_toguid = 13;

        let safe = SafeDrrRedact::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrRedact::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_object, 110);
        assert_eq!(restored.to_capi().drr_length, 4096);
        assert_eq!(restored.to_capi().drr_toguid, 13);
    }

    #[test]
    fn safe_drr_checksum_roundtrip() {
        let mut rec = unsafe { std::mem::zeroed::<DrrChecksum>() };
        rec.drr_checksum.zc_word = [10, 20, 30, 40];

        let safe = SafeDrrChecksum::new(rec);
        let capi = safe.to_capi();
        let restored = SafeDrrChecksum::from_capi(&capi);
        assert_eq!(restored.to_capi().drr_checksum.zc_word, [10, 20, 30, 40]);
    }

    // -- SafeDrr<T> — basic new / replace / as_c tests ---------------------

    #[test]
    fn safe_drr_new_replace_as_c() {
        let mut rec = unsafe { std::mem::zeroed::<DrrFree>() };
        rec.drr_object = 1;
        let mut safe = SafeDrrFree::new(rec);
        assert_eq!(safe.as_c().drr_object, 1);

        rec.drr_object = 999;
        rec.drr_length = 2;
        safe.replace(rec);
        assert_eq!(safe.to_capi().drr_object, 999);
        assert_eq!(safe.as_c().drr_length, 2);
    }

    #[test]
    fn safe_drr_multi_threaded() {
        use std::sync::Arc as StdArc;
        use std::thread;

        let mut rec = unsafe { std::mem::zeroed::<DrrEnd>() };
        rec.drr_toguid = 42;
        let safe = StdArc::new(SafeDrrEnd::new(rec));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let s = StdArc::clone(&safe);
            handles.push(thread::spawn(move || s.to_capi().drr_toguid));
        }

        for h in handles {
            assert_eq!(h.join().unwrap(), 42);
        }
    }
}
