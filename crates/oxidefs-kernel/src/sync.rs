//! `no_std`-clean synchronisation primitives for kernel use.
//!
//! The OxideFS safe layer (`oxidefs-safe`) and the FUSE bridge use
//! `Arc<Mutex<T>>` for shared ownership and interior mutability.  In a
//! kernel build we cannot link `std::sync` — this module provides the
//! same surface with `core::alloc` + atomics as the backing
//! primitives, and works identically in std (userspace tests) and
//! no_std (in-kernel) builds.
//!
//! # API compatibility with `std::sync`
//!
//! ```ignore
//! use oxidefs_kernel::sync::{Arc, Mutex};
//! let m: Arc<Mutex<i32>> = Arc::new(Mutex::new(42));
//! *m.lock().expect("lock") += 1;
//! ```
//!
//! Differences from `std::sync`:
//! * `Mutex::lock` is **infallible** (no poisoning).  The
//!   `MutexGuard::expect` method is present as a no-op so that call
//!   sites that do `lock().expect("...")` compile identically in both
//!   std and no_std builds.
//! * `Arc` supports weak references ([`Weak`] via [`Arc::downgrade`]),
//!   matching `std::sync`'s strong/weak count semantics: a [`Weak`] does not
//!   keep the pointee alive, and [`Weak::upgrade`] is `None` once the last
//!   [`Arc`] is gone.
//! * `Arc` does **not** implement `CoerceUnsized` (that is a nightly-only
//!   stabilisation), so there is no *implicit* `Arc<Concrete>` →
//!   `Arc<dyn Trait>` coercion.  Instead the conversion is **explicit and
//!   sound**: each allocation carries the exact [`Layout`] it was made with
//!   in its header (`ArcInner::layout`), and [`Arc::drop`] deallocates with
//!   that identical layout — never reconstructed from the pointee.  A
//!   pointer-based coercion helper built on that invariant is therefore safe
//!   for **any** pointee alignment (including 16/32-byte SIMD / crypto
//!   types), not just pointer-aligned ones.  Use
//!   `Arc<dyn BlockIo>::from_concrete` in [`crate::blockio`] (or
//!   take `&dyn Trait` via `Deref`):
//!
//!   ```ignore
//!   let svc = Arc::new(LinuxServices::new());   // Arc<LinuxServices>
//!   let _: &dyn KernelServices = &*svc;          // works on stable
//!   ```
//! * `Mutex` is a **spin** lock: holding it for a long time is a
//!   priority-inversion risk in the kernel.  Keep critical sections
//!   short.

use core::alloc::Layout;
use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────
// Arc
// ─────────────────────────────────────────────────────────────────────

/// A reference-counted, thread-safe shared pointer (no_std equivalent
/// of `std::sync::Arc`).
///
/// # Safety
///
/// `Arc<T>` is `Send + Sync` when `T: Send + Sync`.  The reference
/// count is maintained with `Acquire`/`Release` atomics so that all
/// writes performed before a clone (or before the last drop) are
/// visible to other threads.
pub struct Arc<T: ?Sized> {
    ptr: NonNull<ArcInner<T>>,
}

/// The allocation layout behind an [`Arc`]: a strong reference count
/// followed by the pointee.
///
/// Public (with private fields) so that [`Arc::into_raw`]/[`Arc::from_raw`]
/// can expose the raw allocation type in their signatures.  Do not
/// construct it directly.
#[repr(C)]
pub struct ArcInner<T: ?Sized> {
    /// Strong reference count (number of live `Arc<T>` values).
    count: AtomicUsize,
    /// Weak reference count (number of live [`Weak`] values, plus one base
    /// count held by the allocation itself — see [`Weak`]).
    weak: AtomicUsize,
    /// The exact [`Layout`] the allocation was made with.
    ///
    /// Stored here — *before* the unsized `data` field — so that
    /// [`Arc::drop`] deallocates with the **identical** layout that
    /// [`Arc::new`] allocated.  This removes the previous need to
    /// reconstruct the layout from `size_of_val(&data)` /
    /// `align_of_val(&data)` at drop time, which was unsound for unsized
    /// `T` (trait objects): the reconstructed layout could disagree with the
    /// one used at allocation when the pointee's alignment differs,
    /// producing a mis-aligned `dealloc` (a heap-corruption / kernel-panic
    /// vector — the audit's finding #1).  Because `layout` is a fixed-size
    /// field ahead of `data`, it sits at the same offset in every
    /// `ArcInner<…>` instantiation (concrete and trait-object alike), so even
    /// a cross-type raw-pointer hand-off reads the correct layout back.
    layout: Layout,
    /// The pointee.
    data: T,
}

impl<T: ?Sized> Clone for Arc<T> {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`
        // because this `Arc` has not been dropped (we are in `clone`).
        unsafe {
            let inner = self.ptr.as_ptr();
            // Acquire so that any writes that preceded the clone are
            // visible to the new owner.
            let old = (*inner).count.fetch_add(1, Ordering::Acquire);
            debug_assert!(old != 0, "Arc::clone on freed inner");
        }
        Self { ptr: self.ptr }
    }
}

impl<T: ?Sized> Drop for Arc<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`.
        unsafe {
            let inner = self.ptr.as_ptr();
            // Release so that all writes performed by this thread before
            // the drop are visible to the thread that frees the inner.
            let old = (*inner).count.fetch_sub(1, Ordering::Release);
            if old == 1 {
                // Last strong reference: drop the pointee, then release the
                // allocation's base weak slot.  The allocation is freed here
                // only when no [`Weak`] remains; otherwise the last
                // [`Weak::drop`] frees it (the pointee is already dropped).
                core::ptr::drop_in_place(&mut (*inner).data);
                let old_weak = (*inner).weak.fetch_sub(1, Ordering::Acquire);
                if old_weak == 1 {
                    let dealloc_layout = (*inner).layout;
                    let ptr = inner as *mut u8;
                    alloc::alloc::dealloc(ptr, dealloc_layout);
                }
            }
        }
    }
}

impl<T> fmt::Debug for Arc<T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> fmt::Display for Arc<T>
where
    T: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: ?Sized> core::ops::Deref for Arc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: `self.ptr` is a valid pointer to a live `ArcInner<T>`
        // (guaranteed by the reference count being > 0 while this `Arc`
        // is alive).
        unsafe { &(*self.ptr.as_ptr()).data }
    }
}

impl<T: ?Sized> core::ops::DerefMut for Arc<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` implies exclusive access to this `Arc`,
        // and the reference count is > 0 while this `Arc` is alive.
        unsafe { &mut (*self.ptr.as_ptr()).data }
    }
}

// `Arc<Concrete>` can be auto-deref-coerced to `&dyn Trait` (where
// `Concrete: Trait`) on stable Rust.  A full `CoerceUnsized` impl
// (enabling `Arc<Concrete>` → `Arc<dyn Trait>` at a binding site)
// requires nightly `coerce_unsized` + `unsize`, which is not available
// here.  The explicit, layout-safe coercion for trait-object handles is
// provided by `Arc<dyn Trait>::from_concrete` (see [`crate::blockio`]) —
// safe because `ArcInner` stores the exact [`Layout`] the allocation was
// made with and [`Arc::drop`] deallocates with that identical layout, so
// the conversion is correct for any pointee alignment.

impl<T> Arc<T> {
    /// Create a new `Arc<T>` wrapping `value`.
    ///
    /// # Panics
    ///
    /// Panics if the allocation fails (calls `alloc::handle_alloc_error`).
    #[must_use]
    pub fn new(value: T) -> Self {
        // Compute the layout for `ArcInner<T>` = `AtomicUsize` + `AtomicUsize`
        // + `Layout` + `T`.  We use `size_of_val` / `align_of_val` so this
        // works for both Sized and unsized (`?Sized`) `T` (e.g. trait
        // objects).  The resulting `layout` is the single source of truth
        // for the allocation; it is stored in the header
        // (`ArcInner::layout`) so that [`Arc::drop`] deallocates with
        // exactly this layout.
        let data_layout = Layout::from_size_align(
            core::mem::size_of_val(&value),
            core::mem::align_of_val(&value),
        )
        .unwrap();
        let (mid, _) = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<AtomicUsize>())
            .unwrap();
        let (mid, _) = mid.extend(Layout::new::<Layout>()).unwrap();
        let (layout, _) = mid.extend(data_layout).unwrap();
        // SAFETY: `layout` is well-formed (non-zero size, valid
        // alignment for `ArcInner<T>`).  `handle_alloc_error` is called
        // on a null result.
        let mem = unsafe { alloc::alloc::alloc(layout) } as *mut ArcInner<T>;
        if mem.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `mem` is a fresh, validly-aligned pointer with the
        // correct layout for `ArcInner<T>` (`layout` was just used to
        // allocate).  The `ArcInner` fields are written immediately below,
        // so no uninitialised memory is read.
        unsafe {
            core::ptr::write(
                mem,
                ArcInner {
                    count: AtomicUsize::new(1),
                    // The base weak slot: keeps the allocation (but not the
                    // pointee) alive so a [`Weak`] outlives the last [`Arc`],
                    // and is released by the last [`Arc`] (see `Drop`).
                    weak: AtomicUsize::new(1),
                    layout,
                    data: value,
                },
            );
        }
        Self {
            ptr: NonNull::new(mem).expect("alloc returned non-null"),
        }
    }
}

impl<T: ?Sized> Arc<T> {
    /// Get the raw pointer to the contained value (for FFI / `cabi`
    /// interop, and for identity comparison via [`Self::ptr_eq`]).
    #[must_use]
    pub fn as_ptr(&self) -> *const T {
        // SAFETY: see `deref`.
        unsafe { &(*self.ptr.as_ptr()).data }
    }

    /// Get the number of live strong references to this allocation.
    #[must_use]
    pub fn strong_count(&self) -> usize {
        // SAFETY: see `deref`.
        unsafe { (*self.ptr.as_ptr()).count.load(Ordering::Acquire) }
    }

    /// Create a new [`Weak`] reference to this allocation (std
    /// `Arc::downgrade` semantics): the [`Weak`] does not keep the pointee
    /// alive, and keeps the allocation live so a later [`Weak::upgrade`]
    /// fails cleanly (returning `None`) once the last strong reference is
    /// gone.
    ///
    /// [`Weak::upgrade`]: crate::sync::Weak::upgrade
    #[must_use]
    pub fn downgrade(this: &Self) -> Weak<T> {
        // SAFETY: `this.ptr` is a valid, live pointer to an `ArcInner<T>`.
        unsafe {
            let inner = this.ptr.as_ptr();
            (*inner).weak.fetch_add(1, Ordering::Acquire);
        }
        Weak { ptr: this.ptr }
    }

    /// The exact [`Layout`] the allocation was made with (stored in the
    /// header at [`ArcInner::layout`]).
    ///
    /// # Safety
    ///
    /// Only exposed for the in-crate test that verifies the
    /// `Arc<dyn Trait>` coercion preserves the allocation layout (audit
    /// finding #1). Callers outside that test should treat this as an
    /// implementation detail; the value is only meaningful for the single
    /// allocation it was written by.
    #[allow(unused)]
    pub unsafe fn debug_layout(&self) -> Layout {
        (*self.ptr.as_ptr()).layout
    }

    /// Check whether two `Arc` pointers point to the same allocation
    /// (address equality — `core::ptr::addr_eq`, metadata ignored; for a
    /// given `T` two identical addresses carry identical metadata).
    #[must_use]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        core::ptr::addr_eq(this.ptr.as_ptr(), other.ptr.as_ptr())
    }

    /// Consume this `Arc`, returning a raw pointer to the allocation
    /// without decrementing the strong count.
    ///
    /// Each call must be paired with exactly one [`Arc::from_raw`] (or
    /// another `Arc` clone being dropped) to reclaim the allocation.
    #[must_use]
    pub fn into_raw(self) -> *const ArcInner<T> {
        let ptr = self.ptr.as_ptr();
        core::mem::forget(self);
        ptr
    }

    /// Rebuild an `Arc` from a raw pointer produced by
    /// [`Arc::into_raw`].
    ///
    /// Takes over ownership of one strong reference; the strong count
    /// is left unchanged.
    ///
    /// # Safety
    ///
    /// `ptr` must have been produced by [`Arc::into_raw`] (or cast
    /// from one of a layout-compatible type — see
    /// [`crate::blockio::Arc`]), must not have been freed, and the
    /// strong count it points at must be non-zero.
    pub unsafe fn from_raw(ptr: *const ArcInner<T>) -> Self {
        Self {
            ptr: NonNull::new(ptr as *mut ArcInner<T>).expect("Arc::from_raw on null pointer"),
        }
    }
}

impl<T: ?Sized> core::convert::AsRef<T> for Arc<T> {
    fn as_ref(&self) -> &T {
        &self
    }
}

// `?Sized` so `Arc<dyn Trait>` is `Send + Sync` when the trait is (std
// matches this: `unsafe impl<T: ?Sized + Send + Sync> Send for Arc<T>`).
unsafe impl<T: Send + Sync + ?Sized> Send for Arc<T> {}
unsafe impl<T: Send + Sync + ?Sized> Sync for Arc<T> {}

// ─────────────────────────────────────────────────────────────────────
// Weak
// ─────────────────────────────────────────────────────────────────────

/// A weak reference to an [`Arc`] allocation (no_std equivalent of
/// `std::sync::Weak`): does **not** keep the pointee alive.
///
/// Made by [`Arc::downgrade`].  While the last [`Arc`] is alive,
/// [`Self::upgrade`] yields a fresh [`Arc`]; once it is gone, `upgrade`
/// returns `None`.  The allocation (counts + layout header) outlives the
/// last [`Arc`] by one weak count, so a [`Weak`] that survives the last
/// strong reference is dropped safely.
///
/// # Safety
///
/// `Weak<T>` is `Send + Sync` when `T: Send + Sync` (std matches this).
pub struct Weak<T: ?Sized> {
    ptr: NonNull<ArcInner<T>>,
}

impl<T: ?Sized> Clone for Weak<T> {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`
        // (a live `Weak` always keeps the allocation alive).
        unsafe {
            let inner = self.ptr.as_ptr();
            let old = (*inner).weak.fetch_add(1, Ordering::Acquire);
            debug_assert!(old != 0, "Weak::clone on freed inner");
        }
        Self { ptr: self.ptr }
    }
}

impl<T: ?Sized> Drop for Weak<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`.
        unsafe {
            let inner = self.ptr.as_ptr();
            let old = (*inner).weak.fetch_sub(1, Ordering::Release);
            if old == 1 {
                // Last weak reference.  The allocation is freed only when the
                // strong count is already zero — in which case the pointee
                // was dropped by the last `Arc::drop` (whose base-weak
                // release found this count non-zero and deferred the free).
                // If the strong count is non-zero the allocation stays alive
                // (its base weak slot is still held), so nothing to do.
                if (*inner).count.load(Ordering::Acquire) == 0 {
                    let dealloc_layout = (*inner).layout;
                    let ptr = inner as *mut u8;
                    alloc::alloc::dealloc(ptr, dealloc_layout);
                }
            }
        }
    }
}

impl<T: ?Sized> Weak<T> {
    /// Build a new [`Weak`] wrapping `value`, with zero strong references
    /// (std `Weak::new` semantics: [`Self::upgrade`] is immediately
    /// `None`).
    ///
    /// # Panics
    ///
    /// Panics if the allocation fails (calls `alloc::handle_alloc_error`).
    #[must_use]
    pub fn new(value: T) -> Self
    where
        T: Sized,
    {
        // `ArcInner<T>` with the strong count zeroed.  Same layout
        // derivation as [`Arc::new`] (so `Drop` frees with the right
        // layout); the pointee is placed, then the weak count is left at
        // its base 1 so this `Weak` alone can reclaim the allocation.
        let data_layout = Layout::from_size_align(
            core::mem::size_of_val(&value),
            core::mem::align_of_val(&value),
        )
        .unwrap();
        let (mid, _) = Layout::new::<AtomicUsize>()
            .extend(Layout::new::<AtomicUsize>())
            .unwrap();
        let (mid, _) = mid.extend(Layout::new::<Layout>()).unwrap();
        let (layout, _) = mid.extend(data_layout).unwrap();
        // SAFETY: `layout` is well-formed (non-zero size, valid alignment
        // for `ArcInner<T>`).
        let mem = unsafe { alloc::alloc::alloc(layout) } as *mut ArcInner<T>;
        if mem.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `mem` is a fresh, validly-aligned pointer; every field is
        // written below, so no uninitialised memory is read.
        unsafe {
            core::ptr::write(
                mem,
                ArcInner {
                    count: AtomicUsize::new(0),
                    weak: AtomicUsize::new(1),
                    layout,
                    data: value,
                },
            );
        }
        Self {
            ptr: NonNull::new(mem).expect("alloc returned non-null"),
        }
    }

    /// Attempt to obtain an [`Arc`], checking that the pointee is still
    /// alive (std `Weak::upgrade` semantics): `Some` while at least one
    /// strong reference remains, `None` after the last [`Arc`] was dropped.
    #[must_use]
    pub fn upgrade(&self) -> Option<Arc<T>> {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`.
        unsafe {
            let inner = self.ptr.as_ptr();
            loop {
                let old = (*inner).count.load(Ordering::Acquire);
                if old == 0 {
                    return None;
                }
                // The compare-exchange is what keeps this race-free against
                // a concurrent last-`Arc` drop: if the strong count has
                // already hit zero the CAS fails and we re-check, so we
                // never resurrect a dropped pointee.
                match (*inner).count.compare_exchange_weak(
                    old,
                    old + 1,
                    Ordering::Acquire,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        // The strong reference we just took carries the
                        // allocation's base weak slot (released by its own
                        // `Arc::drop`), so release this `Weak`'s claim.
                        (*inner).weak.fetch_sub(1, Ordering::Acquire);
                        return Some(Arc { ptr: self.ptr });
                    }
                    Err(_) => continue,
                }
            }
        }
    }

    /// Get the number of live strong references to this allocation.
    #[must_use]
    pub fn strong_count(&self) -> usize {
        // SAFETY: see `upgrade`.
        unsafe { (*self.ptr.as_ptr()).count.load(Ordering::Acquire) }
    }

    /// Get the number of live weak references to this allocation.
    #[must_use]
    pub fn weak_count(&self) -> usize {
        // SAFETY: a live `Weak` keeps the allocation alive.
        unsafe { (*self.ptr.as_ptr()).weak.load(Ordering::Acquire) }
    }
}

// `?Sized` so `Weak<dyn Trait>` is `Send + Sync` when the trait is (std
// matches this: `unsafe impl<T: ?Sized + Send + Sync> Send for Weak<T>`).
unsafe impl<T: Send + Sync + ?Sized> Send for Weak<T> {}
unsafe impl<T: Send + Sync + ?Sized> Sync for Weak<T> {}

// ─────────────────────────────────────────────────────────────────────
// Mutex (spinlock-based)
// ─────────────────────────────────────────────────────────────────────

/// A mutex in kernel / no_std mode, backed by a spinlock.
///
/// Unlike `std::sync::Mutex`, this mutex cannot be poisoned (there is
/// no concept of a dropped guard holding a poisoned lock in a
/// spinlock).  `lock()` is therefore infallible and returns a
/// [`MutexGuard`] directly.
///
/// Re-entrant acquisition — `lock()`/`try_lock()` by the thread that
/// already holds the lock — is **detected and panics immediately**
/// with a diagnostic message instead of spinning forever
/// (self-deadlock, which hangs the CPU in the kernel), matching
/// `std::sync::Mutex`'s own behavior for recursive acquisition.  In
/// `no_std` builds there is no portable "current task" primitive in
/// `core`, so detection is disabled there and an in-kernel backend
/// must supply a task id if it wants the same guarantee.
///
/// The `MutexGuard` carries a no-op `expect` method so that call sites
/// written for `std::sync::Mutex` (i.e. `m.lock().expect("...")`)
/// compile unchanged.
pub struct Mutex<T: ?Sized> {
    locked: AtomicBool,
    /// Id of the thread currently holding the lock ([`OWNER_NONE`] when
    /// unlocked or when no owner identity is available).  Used only for
    /// re-entrancy detection.
    owner: AtomicUsize,
    data: T,
}

impl<T> fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mutex")
            .field("locked", &self.locked.load(Ordering::Relaxed))
            .field("owner", &self.owner.load(Ordering::Relaxed))
            .finish()
    }
}

impl<T> Mutex<T> {
    /// Create a new `Mutex` wrapping `value`.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            owner: AtomicUsize::new(OWNER_NONE),
            data: value,
        }
    }

    /// Fail fast on re-entrant acquisition, which would otherwise spin
    /// forever (self-deadlock — a hung CPU in the kernel).  Matches
    /// `std::sync::Mutex`, which panics on recursive acquisition.
    fn check_reentrancy(&self) {
        let me = current_owner_id();
        if me != OWNER_NONE && self.owner.load(Ordering::Acquire) == me {
            // Fatal, but *diagnosable*: the kernel (no_std) build takes the
            // proven fatal path (C hook `oxidefs_reentrancy_fatal`: pr_emerg +
            // dump_stack of the recursive caller, then park the task in a
            // yielding loop) instead of `panic!` — the kernel Rust build is
            // `-Cpanic=abort` with no `#[panic_handler]`, so a no_std
            // `panic!` is an unreachable `#UD` trap (a box-killer).  In
            // userspace the same call panics with this message.  See
            // `crate::sync_reentrancy_fatal`.
            crate::sync_reentrancy_fatal(
                "Mutex re-entrancy: the current thread already holds this lock. \
                 This spinlock is non-reentrant and the recursive lock() would \
                 otherwise spin forever (in the kernel: a hung CPU). \
                 Drop the outstanding guard before locking again."
            );
        }
    }

    /// Lock the mutex, spinning until it becomes available.
    ///
    /// In kernel mode this must be called with preemption disabled (or
    /// in an interrupt context where the holder cannot be preempted to
    /// a lower priority).  The backend's `KernelServices` is
    /// responsible for setting up the appropriate execution context
    /// before invoking code that takes this lock.
    ///
    /// # Re-entrancy
    ///
    /// This mutex is **non-reentrant** and **detects** re-entrant
    /// acquisition: if the current thread calls `lock()` while it
    /// already holds the lock, it panics immediately (see `# Panics`)
    /// instead of spinning forever.  Never acquire a `Mutex` from a
    /// critical section of the same `Mutex` (directly or through a
    /// helper), and keep the lock hierarchy consistent (see the
    /// `oxidefs-safe` layer: Pool → Vdev → Dataset).
    ///
    /// # Panics
    ///
    /// Panics if the current thread already holds this lock (re-entrant
    /// acquisition).  Otherwise never panics.
    #[must_use]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.check_reentrancy();
        // Spin until we acquire the lock.
        loop {
            // `compare_exchange_weak` is preferred in a spin loop:
            // it allows the CPU to handle spurious failures without
            // a full memory barrier, and it maps well to PAUSE on x86.
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // We now hold the lock.
                break;
            }
            // Cooperative preemption point.  On the kernel (no_std) build
            // this is a C-shim call to `cond_resched()` — a no-op in
            // interrupt context, a real preemption point in process
            // context — so a contended or self-deadlocked lock cannot
            // starve the iTCO watchdog into a hard box reset.  In
            // userspace it degrades to `core::hint::spin_loop()`, which
            // is the right thing to do there (no kernel, no watchdog).
            // See the `sync_yield_spin` doc for the failure class this
            // fix addresses (2026-12-03 / 2026-12-04 iTCO deaths).
            crate::sync_yield_spin();
        }
        // Record ownership for re-entrancy detection (Release so the
        // next re-acquirer's Acquire load observes it).
        self.owner.store(current_owner_id(), Ordering::Release);
        MutexGuard {
            mutex: self,
            _phantom: PhantomData,
        }
    }

    /// Attempt to lock the mutex without blocking.
    ///
    /// Returns [`Err(TryLockError)`] if the mutex is currently held by
    /// another thread.
    ///
    /// This matches the `std::sync::Mutex::try_lock` signature
    /// (`Result<MutexGuard, TryLockError>`), so code written for
    /// `std::sync` compiles unchanged.
    ///
    /// # Panics
    ///
    /// Panics if the current thread already holds this lock (re-entrant
    /// acquisition) — exactly as `std::sync::Mutex::try_lock` panics on
    /// recursive acquisition.
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError> {
        self.check_reentrancy();
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.owner.store(current_owner_id(), Ordering::Release);
            Ok(MutexGuard {
                mutex: self,
                _phantom: PhantomData,
            })
        } else {
            Err(TryLockError)
        }
    }

    /// Consume the mutex, returning the inner value (the
    /// `std::sync::Mutex::into_inner` counterpart). The spinlock is never
    /// poisoned, so this is infallible — no `Result`.
    ///
    /// # Panics
    ///
    /// Panics if the lock is currently held by another thread (the guard
    /// would still be outstanding) — a caller bug, exactly as with
    /// `std::sync::Mutex::into_inner` on a locked mutex.
    #[must_use]
    pub fn into_inner(self) -> T {
        assert!(
            !self.locked.load(Ordering::Acquire),
            "Mutex::into_inner on a locked mutex"
        );
        self.data
    }
}

/// Error returned by [`Mutex::try_lock`] when the mutex is held by
/// another thread.
///
/// This is the no_std equivalent of `std::sync::TryLockError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TryLockError;

impl core::fmt::Display for TryLockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "lock is held by another thread")
    }
}

/// RAII guard returned by [`Mutex::lock`] / [`Mutex::try_lock`].
///
/// Releases the mutex on drop.
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    _phantom: PhantomData<&'a ()>,
}

impl<'a, T> MutexGuard<'a, T> {
    /// Present for API compatibility with `std::sync::MutexGuard`
    /// (which is returned from `Result<MutexGuard, PoisonError>` and
    /// thus requires `.expect(...)` or `.unwrap(...)` at every call
    /// site).
    ///
    /// This method is a **no-op**: the kernel `Mutex` cannot be
    /// poisoned, so there is nothing to check.  It exists solely so
    /// that code written for `std::sync::Mutex` compiles unchanged.
    #[must_use]
    pub fn expect(self, _msg: &str) -> Self {
        self
    }
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.mutex.data
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: We hold the lock (guaranteed by construction), which
        // gives us exclusive access to `data`.  The `&Mutex<T>` →
        // `*mut Mutex<T>` → `&mut T` cast is sound precisely because no
        // other thread can reach `data` while the lock is held.
        let lock = self.mutex as *const Mutex<T> as *mut Mutex<T>;
        unsafe { &mut (*lock).data }
    }
}

impl<T> fmt::Debug for MutexGuard<'_, T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.mutex.data, f)
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Release the lock.  `Release` ordering ensures that all
        // writes performed while holding the lock are visible to the
        // thread that next acquires it.
        self.mutex.locked_release();
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Internal: release the lock (called from `MutexGuard::drop`).
    fn locked_release(&self) {
        // Clear ownership first, then the lock itself; both `Release`
        // so a next acquirer that `Acquire`-CASes on `locked` observes
        // the cleared owner and re-entrancy detection stays accurate.
        self.owner.store(OWNER_NONE, Ordering::Release);
        self.locked.store(false, Ordering::Release);
    }
}

/// `Mutex::owner` sentinel meaning "unlocked" (also the value used
/// when no owner identity is available, i.e. detection is disabled).
/// Reserved: never a real owner id, since a `me == OWNER_NONE` thread
/// skips the re-entrancy check entirely (no false positives).
const OWNER_NONE: usize = 0;

#[cfg(not(feature = "no_std"))]
std::thread_local! {
    /// Per-thread stable non-zero owner id, self-assigned on first
    /// contact with any `Mutex` (so the re-entrancy check can never
    /// false-positive across threads).
    static MUTEX_OWNER_ID: std::cell::Cell<usize> = std::cell::Cell::new(OWNER_NONE);
}

/// Counter handing out unique owner ids in std builds (starts at 1;
/// [`OWNER_NONE`] is reserved).
#[cfg(not(feature = "no_std"))]
static NEXT_MUTEX_OWNER_ID: AtomicUsize = AtomicUsize::new(1);

/// Identity of the calling thread, for re-entrancy detection.
///
/// In std builds each thread self-assigns a unique non-zero id on its
/// first `Mutex` interaction, so owner comparisons are collision-free.
/// In `no_std` builds there is no portable "current task" primitive in
/// `core`, so this returns [`OWNER_NONE`], which **disables**
/// detection: a kernel backend can later supply a task id here (the
/// in-kernel module binary owns that interface).
#[inline]
fn current_owner_id() -> usize {
    #[cfg(not(feature = "no_std"))]
    {
        MUTEX_OWNER_ID.with(|id| {
            let mine = id.get();
            if mine == OWNER_NONE {
                id.set(NEXT_MUTEX_OWNER_ID.fetch_add(1, Ordering::Relaxed));
            }
            id.get()
        })
    }
    #[cfg(feature = "no_std")]
    {
        // The kernel's current-task id (see `crate::sync_current_task_id` ->
        // the C shim `oxidefs_current_task_id`).  Restores re-entrancy
        // detection in the in-kernel build: a recursive `lock()` by the same
        // task now trips `check_reentrancy()` and takes the diagnostic fatal
        // path, instead of the old `OWNER_NONE` that silently disabled
        // detection and let the recursive spin run forever (a hung CPU).
        crate::sync_current_task_id()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Send + Sync
// ─────────────────────────────────────────────────────────────────────

// `Mutex<T>` is `Send` when `T: Send` (the lock can be moved between
// threads) and `Sync` when `T: Send` (a `&Mutex<T>` can be shared
// between threads; interior mutability is provided by the lock).
unsafe impl<T: Send + ?Sized> Send for Mutex<T> {}
unsafe impl<T: Send + ?Sized> Sync for Mutex<T> {}

// `MutexGuard<'a, T>` borrows from a `Mutex<T>`; it is `Send` when
// `T: Send` (the guard can be moved to another thread while holding
// the lock, which is the same guarantee `std::sync::MutexGuard` gives).
unsafe impl<T: Send + ?Sized> Send for MutexGuard<'_, T> {}

// ─────────────────────────────────────────────────────────────────────
// Waiter (wait/wake)
// ─────────────────────────────────────────────────────────────────────

/// A wait/wake synchronisation primitive (the `no_std` counterpart of a
/// condition-variable signal).
///
/// A [`Waiter`] is shared via [`Arc`]: the completing context (thread N,
/// a softirq, a taskq worker) calls [`Waiter::wake`] exactly once, and the
/// waiting context blocks in [`Waiter::wait`] until the signal arrives.  This
/// is the primitive an I/O completion protocol (e.g. `oxidefs-zfs`'s
/// `Zio::start` / `Zio::attach_waiter`) is built on: a child finishing on one
/// thread wakes the parent — and ultimately the SPA thread awaiting the root.
///
/// # Discipline
///
/// There is no blocking system call available in a kernel build, so
/// [`Waiter::wait`] **spins** (`core::hint::spin_loop()`), the same
/// discipline as the [`Mutex`] in this module: correct on both std and no_std,
/// and appropriate for the short, bounded waits of an I/O completion (a leaf's
/// device I/O in flight).  A cooperative scheduler that must not burn a core
/// should instead poll [`Waiter::is_ready`] from its own loop.
///
/// # Bounding the wait (audit finding #11)
///
/// An I/O that never completes (a device hang, a DMA fault the backend failed
/// to report) must not spin a core forever.  Two mechanisms make that
/// impossible here:
///
/// * [`Waiter::wait_timeout`] spins at most for a caller-supplied deadline and
///   then returns `false`, so the caller can surface a `ZioError` / pool-freeze
///   instead of livelocking; and
/// * [`Waiter::abort`] sets a *fatal token* that immediately unblocks every
///   spinning [`Waiter::wait`] / [`Waiter::wait_timeout`] and makes them
///   report a fatal (non-retryable) outcome via [`Waiter::fatal`] — the signal
///   the freeze path (finding #12) uses to turn a stuck completion into an
///   error rather than a hang.
///
/// The normal signal is idempotent: extra [`Waiter::wake`] calls after the
/// first are no-ops until [`Waiter::reset`].
pub struct Waiter {
    ready: AtomicBool,
    /// The fatal token (see the `Bounding the wait` note).  Set by
    /// [`Waiter::abort`]; read on every spin iteration of `wait` /
    /// `wait_timeout`.  `AtomicBool` keeps this lock-free and `no_std`-clean.
    fatal: AtomicBool,
}

impl core::fmt::Debug for Waiter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Waiter")
            .field("ready", &self.ready.load(Ordering::Relaxed))
            .field("fatal", &self.fatal.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for Waiter {
    fn default() -> Self {
        Self::new()
    }
}

impl Waiter {
    /// A fresh waiter, not yet signalled.
    pub const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            fatal: AtomicBool::new(false),
        }
    }

    /// Signal readiness; wakes a spinning [`Waiter::wait`].  Idempotent.
    pub fn wake(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Return `true` if [`Waiter::abort`] has been called.  A waiting caller
    /// uses this to turn the unblock into a fatal error rather than a
    /// spurious success (audit finding #11 / #12).
    #[must_use]
    pub fn fatal(&self) -> bool {
        self.fatal.load(Ordering::Acquire)
    }

    /// Abort this waiter with a **fatal token**: every thread spinning in
    /// [`Waiter::wait`] / [`Waiter::wait_timeout`] returns immediately, and
    /// [`Waiter::fatal`] reports `true` so the caller surfaces an error
    /// (e.g. `ZioError::Faulted`) instead of blocking forever on a completion
    /// that never arrives.  This is the "signal a fatal token so `wait`
    /// returns instead of spinning" step of the freeze path (finding #12).
    ///
    /// Idempotent.
    pub fn abort(&self) {
        self.fatal.store(true, Ordering::Release);
        self.ready.store(true, Ordering::Release);
    }

    /// Returns `true` once [`Waiter::wake`] has been called (a non-blocking
    /// poll, for cooperative schedulers).
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Spin until [`Waiter::wake`] or [`Waiter::abort`] has been called (see
    /// the discipline note in the type docs).
    ///
    /// Unlike the unbounded spin this *used to be*, the wait now always
    /// terminates: either the normal signal arrives, or the fatal token is set
    /// (by [`Waiter::abort`]) and the wait returns so the caller can report a
    /// fatal error.  A caller that needs a *time-bounded* wait should use
    /// [`Waiter::wait_timeout`] instead.
    pub fn wait(&self) {
        while !self.ready.load(Ordering::Acquire) {
            // Preemption point — see [`crate::sync_yield_spin`] and the
            // `Mutex::lock` note for why a bare `spin_loop()` here was a
            // box-killer in-kernel (unbounded + non-yielding + no fatal
            // escape in this variant).
            crate::sync_yield_spin();
        }
    }

    /// Spin until [`Waiter::wake`] / [`Waiter::abort`] or until `timeout`
    /// elapses, whichever comes first.
    ///
    /// Returns `true` if the waiter was signalled (normal wake or abort), and
    /// `false` on timeout.  On `true`, check [`Waiter::fatal`] to distinguish a
    /// genuine completion from a fatal abort (audit finding #11: a device that
    /// hangs must become a `ZioError::IoTimeout`-style error, not a livelock).
    ///
    /// The kernel has no sleeping primitive available here, so the wait is a
    /// busy-spin bounded by a *wall-clock deadline* taken from the crate's
    /// [`crate::time::TimeSource`] (monotonic nanoseconds).  The bound is
    /// therefore real (it does not depend on the scheduler), and a hung I/O
    /// costs at most `timeout` of CPU rather than forever.
    #[must_use]
    pub fn wait_timeout(&self, timeout_ns: u64, clock: &impl crate::time::TimeSource) -> bool {
        let start = clock.monotonic_ns();
        loop {
            if self.ready.load(Ordering::Acquire) {
                return true;
            }
            if clock.monotonic_ns().wrapping_sub(start) >= timeout_ns {
                return false;
            }
            crate::sync_yield_spin();
        }
    }

    /// Reset to the not-signalled, non-fatal state (for reuse).
    pub fn reset(&self) {
        self.fatal.store(false, Ordering::Release);
        self.ready.store(false, Ordering::Release);
    }
}

// `Waiter` is a single atomic; safe to share and move across threads.
unsafe impl Send for Waiter {}
unsafe impl Sync for Waiter {}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn arc_new_and_deref() {
        let a = Arc::new(String::from("hello"));
        assert_eq!(&*a, "hello");
        assert_eq!(a.strong_count(), 1);
    }

    #[test]
    fn arc_clone_increments_count() {
        let a = Arc::new(42u32);
        let b = a.clone();
        assert_eq!(a.strong_count(), 2);
        assert_eq!(b.strong_count(), 2);
        assert_eq!(*b, 42);
    }

    #[test]
    fn arc_drop_decrements_count() {
        let a = Arc::new(42u32);
        let b = a.clone();
        assert_eq!(a.strong_count(), 2);
        drop(a);
        assert_eq!(b.strong_count(), 1);
        assert_eq!(*b, 42);
    }

    #[test]
    fn arc_deref_mut() {
        let a = Arc::new(Mutex::new(vec![1u8, 2, 3]));
        {
            let mut guard = a.lock();
            guard.push(4);
        }
        let guard = a.lock();
        assert_eq!(*guard, vec![1, 2, 3, 4]);
    }

    #[test]
    fn mutex_lock_and_mutate() {
        let m = Mutex::new(0i32);
        *m.lock() += 1;
        *m.lock() += 2;
        assert_eq!(*m.lock(), 3);
    }

    #[test]
    fn mutex_expect_is_noop() {
        let m = Mutex::new(String::from("ok"));
        let guard = m.lock().expect("should not be poisoned");
        assert_eq!(&*guard, "ok");
    }

    #[test]
    #[should_panic(expected = "re-entrancy")]
    fn mutex_recursive_lock_panics_instead_of_hanging() {
        let m = Mutex::new(0u8);
        let _guard = m.lock();
        let _ = m.lock(); // panics: this thread already holds the lock
    }

    #[test]
    #[should_panic(expected = "re-entrancy")]
    fn mutex_recursive_try_lock_panics_instead_of_hanging() {
        let m = Mutex::new(0u8);
        let _guard = m.lock();
        let _ = m.try_lock(); // panics: this thread already holds the lock
    }

    #[test]
    fn mutex_relock_after_guard_drop() {
        let m = Mutex::new(0u8);
        {
            let g = m.lock();
            assert_eq!(*g, 0);
        }
        // Guard dropped → ownership cleared → re-lock must succeed
        // (detection must not fire for sequential acquisition).
        assert_eq!(*m.lock(), 0);
    }

    #[test]
    fn mutex_try_lock_contention() {
        // Contention is a cross-thread property: hold the lock on one
        // thread, and a *different* thread must get `Err` (never a
        // panic).  Same-thread re-entrancy is covered by
        // `mutex_recursive_try_lock_panics_instead_of_hanging`.
        let m = Arc::new(Mutex::new(0i32));
        let other = m.clone();
        let acquired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acquired_flag = acquired.clone();
        let release_flag = release.clone();
        let t = std::thread::spawn(move || {
            let _g = other.lock();
            acquired_flag.store(true, std::sync::atomic::Ordering::Release);
            // Hold until the test signals, so there is no sleep/timing
            // race.
            while !release_flag.load(std::sync::atomic::Ordering::Acquire) {
                core::hint::spin_loop();
            }
        });
        while !acquired.load(std::sync::atomic::Ordering::Acquire) {
            core::hint::spin_loop();
        }
        assert!(
            m.try_lock().is_err(),
            "try_lock should fail while held by another thread"
        );
        release.store(true, std::sync::atomic::Ordering::Release);
        t.join().expect("worker thread");
        // Once the holder is gone, try_lock succeeds again.
        assert!(m.try_lock().is_ok());
    }

    #[test]
    fn arc_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Arc<String>>();
        assert_send_sync::<Arc<i32>>();
    }

    #[test]
    fn mutex_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<Mutex<String>>();
        assert_sync::<Mutex<String>>();
    }

    #[test]
    fn mutex_guard_send() {
        // A guard can be moved to another thread (like std::sync::MutexGuard).
        fn assert_send<T: Send>() {}
        assert_send::<MutexGuard<'static, String>>();
    }

    #[test]
    fn concurrent_arc_usage() {
        // Smoke test: multiple threads (simulated with sequential
        // clone/drop) share an Arc without corrupting the refcount.
        let a = Arc::new(vec![0u8; 64]);
        let handles: Vec<_> = (0..16).map(|_| a.clone()).collect();
        assert_eq!(a.strong_count(), 17);
        drop(handles);
        assert_eq!(a.strong_count(), 1);
        assert_eq!(a[0], 0);
    }

    #[test]
    fn arc_as_ptr() {
        let a = Arc::new(99u64);
        let raw = a.as_ptr();
        // SAFETY: `raw` points into a live `Arc` that is alive for the
        // duration of this test.
        unsafe {
            assert_eq!(*raw, 99);
        }
    }

    #[test]
    fn weak_upgrade_while_strong_is_alive() {
        let a = Arc::new(String::from("data"));
        let w = Arc::downgrade(&a);
        let u = w.upgrade().expect("strong ref alive");
        assert_eq!(&*u, "data");
        assert_eq!(a.strong_count(), 2);
        drop(u);
        assert_eq!(a.strong_count(), 1);
    }

    #[test]
    fn weak_does_not_extend_lifetime() {
        use core::sync::atomic::AtomicUsize;
        use core::sync::atomic::Ordering as AtomOrdering;

        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        struct DropCounter;
        impl Drop for DropCounter {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, AtomOrdering::Relaxed);
            }
        }

        let a = Arc::new(DropCounter);
        let w = Arc::downgrade(&a);
        assert_eq!(w.strong_count(), 1);
        drop(a); // last strong ref: the pointee is dropped now…
        assert_eq!(DROPPED.load(AtomOrdering::Relaxed), 1);
        // …and the Weak survives but upgrades to `None`.
        assert!(w.upgrade().is_none());
        drop(w); // …last weak ref frees the allocation.
        assert_eq!(DROPPED.load(AtomOrdering::Relaxed), 1);
    }

    #[test]
    fn weak_survives_last_arc_when_multiple_weak() {
        let a = Arc::new(7u8);
        let w1 = Arc::downgrade(&a);
        let w2 = w1.clone();
        // base slot + the two weaks.
        assert_eq!(w1.weak_count(), 3);
        drop(a);
        // Both weaks still valid: none of them is the last one yet.
        assert!(w1.upgrade().is_none());
        drop(w1);
        assert!(w2.upgrade().is_none());
        drop(w2);
    }

    #[test]
    fn weak_new_has_no_strong() {
        let w = Weak::new(42u32);
        assert!(w.upgrade().is_none());
        assert_eq!(w.strong_count(), 0);
        assert_eq!(w.weak_count(), 1);
    }

    #[test]
    fn weak_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Weak<String>>();
        assert_send_sync::<Weak<i32>>();
    }

    #[test]
    fn concurrent_weak_upgrade_smoke() {
        // Smoke test: clone/upgrade/drop the weak handles from many
        // "threads" (simulated sequentially) without corrupting the
        // refcounts or double-dropping the pointee.
        use core::sync::atomic::AtomicUsize;
        use core::sync::atomic::Ordering as AtomOrdering;

        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        struct DropCounter;
        impl Drop for DropCounter {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, AtomOrdering::Relaxed);
            }
        }

        let a = Arc::new(DropCounter);
        let mut weaks: Vec<_> = (0..16).map(|_| Arc::downgrade(&a)).collect();
        for _ in 0..8 {
            for w in weaks.iter() {
                assert!(w.upgrade().is_some());
            }
        }
        let _ = weaks.pop().unwrap().clone(); // a live Weak outliving the Arc
        drop(a);
        for w in weaks.iter() {
            assert!(w.upgrade().is_none());
        }
        drop(weaks);
        assert_eq!(DROPPED.load(AtomOrdering::Relaxed), 1);
    }

    #[test]
    fn waiter_starts_not_ready() {
        let w = Waiter::new();
        assert!(!w.is_ready());
        w.wake();
        assert!(w.is_ready());
        w.wake(); // idempotent
        assert!(w.is_ready());
    }

    #[test]
    fn waiter_cross_thread_wake() {
        let w = Arc::new(Waiter::new());
        let signaller = Arc::clone(&w);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            signaller.wake();
        });
        w.wait();
        assert!(w.is_ready());
        t.join().expect("signaller thread");
    }

    #[test]
    fn waiter_reset_reusable() {
        let w = Waiter::new();
        w.wake();
        w.wait();
        w.reset();
        assert!(!w.is_ready());
    }

    #[test]
    fn waiter_abort_sets_fatal_and_ready() {
        let w = Waiter::new();
        assert!(!w.fatal());
        assert!(!w.is_ready());
        w.abort();
        assert!(w.fatal());
        assert!(w.is_ready());
    }

    #[test]
    fn waiter_wake_does_not_set_fatal() {
        let w = Waiter::new();
        w.wake();
        assert!(w.is_ready());
        assert!(!w.fatal());
    }

    #[test]
    fn waiter_abort_is_idempotent() {
        let w = Waiter::new();
        w.abort();
        w.abort();
        assert!(w.fatal());
        assert!(w.is_ready());
    }

    #[test]
    fn waiter_reset_clears_fatal() {
        let w = Waiter::new();
        w.abort();
        assert!(w.fatal());
        w.reset();
        assert!(!w.fatal());
        assert!(!w.is_ready());
    }

    #[test]
    fn waiter_abort_unblocks_spinning_waiter() {
        let w = Arc::new(Waiter::new());
        let signaller = Arc::clone(&w);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            signaller.abort();
        });
        // wait() returns as soon as ready is set (by abort).
        w.wait();
        assert!(w.is_ready());
        assert!(w.fatal());
        t.join().expect("signaller thread");
    }
}
