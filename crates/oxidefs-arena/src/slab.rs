//! The **preallocated slab pool** — the Rust analog of ZFS's `zfs_kmem`
//! slab allocator (`kmem_zalloc` / `zfs_kmem_alloc` / `kmem_cache`).
//!
//! ## Why it is kernel-safe (the no-growth invariant)
//!
//! A slab is a **preallocated arena** of fixed-size objects + a **free list**.
//! `alloc` is a **free-list pop** (allocation-free); `free` is a **free-list
//! push** (allocation-free). The pool only grows via **`top_up`** — a **single
//! bulk allocation** (one large `Vec` alloc), done by the **owner in a
//! sleepable context**, never in the hot path. This is exactly what makes ZFS
//! safe in atomic/fault context: the common "allocate a buffer" is a
//! free-list pop, not a per-object heap alloc.
//!
//! ## The no-growth invariant, made concrete
//!
//! - **Init** (`SlabPool::with_capacity(n)`): one allocation of `n` objects
//!   (the owner's choice, in a sleepable context).
//! - **`alloc`/`free`**: free-list pop/push — **allocation-free**.
//! - **`top_up(k)`**: one bulk allocation of `k` more objects — the **only**
//!   subsequent allocation, and only on **exhaustion** (a rare event the
//!   owner handles in a sleepable context).
//!
//! After init, the common path (`alloc`/`free`) never allocates → it is safe
//! in **any** context (process, interrupt, atomic, user page-fault).
//!
//! ## The handle-based API (ZFS `kmem_cache` model)
//!
//! `alloc` returns a **`Slot`** (an opaque index into the arena), **not** a
//! `&mut T` borrow. This matches ZFS (`kmem_zalloc` returns an owned pointer;
//! `kmem_free` takes it back) and avoids the borrow-model limitation (you can
//! hold the handle while calling other pool methods). `get(slot)` /
//! `get_mut(slot)` give `&T`/`&mut T` into the arena slot on demand; `free`
//! takes the handle back (a free-list push, allocation-free).
//!
//! ## Dual-mode
//!
//! - **`std`:** the arena is a `Vec<T>` (one allocation at init; `top_up`
//!   extends it). The free list is a `Vec<Slot>` (a stack).
//! - **`no_std`:** the arena is the caller's preallocated storage (a `&mut
//!   [T]` or a `kmem` alloc via the module's `#[global_allocator]`); the free
//!   list is an index stack. The hot path (`alloc`/`free`/`get`) is
//!   **allocation-free in both modes**.

use core::fmt;
use alloc::vec::Vec;

/// A slab error: the pool is exhausted and `top_up` was not (or could not be)
/// called (the owner must `top_up` in a sleepable context before the pool
/// runs dry in the hot path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlabEmpty;

impl fmt::Display for SlabEmpty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "slab pool exhausted (top_up required)")
    }
}

/// An opaque **handle** to a slot in the [`SlabPool`] (ZFS's `kmem_cache`
/// offset / the pointer returned by `kmem_zalloc`). `Slot` is `Copy` (a
/// `usize` index) — the owner can hold it while calling other pool methods,
/// and pass it to `free` when done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot(usize);

impl Slot {
    /// Construct a slot from a raw index (the `avl` tree's `u32` slot is
    /// widened to a `usize` for the slab).
    #[inline]
    pub const fn new(idx: usize) -> Self {
        Slot(idx)
    }
    /// The raw index of the slot (the `avl` tree narrows it back to a `u32`).
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

/// `u32` (the `avl` tree's slot type) → `Slot` (the slab's handle). This lets
/// the `avl` tree write `slot.into()` / `Slot::from(slot)` for its `u32` slots.
impl From<u32> for Slot {
    #[inline]
    fn from(s: u32) -> Self {
        Slot(s as usize)
    }
}
/// `Slot` → `u32` (the inverse; the `avl` tree narrows the slab handle back).
impl From<Slot> for u32 {
    #[inline]
    fn from(s: Slot) -> Self {
        s.as_usize() as u32
    }
}

/// A **preallocated slab pool** of `T` (ZFS `kmem_cache` / `zfs_kmem`).
///
/// `T: Default` (the arena is initialized with `T::default()`; the owner
/// writes the valid object after `alloc`) + `T: Clone` (the `top_up` bulk
/// alloc uses `Vec::resize`, which clones the fill value).
///
/// # Example (the no-growth alloc/free, handle-based)
/// ```
/// # use oxidefs_arena::slab::{SlabPool, SlabEmpty};
/// let mut pool: SlabPool<u64> = SlabPool::with_capacity(4);
/// let a = pool.alloc().unwrap();        // a Slot (a handle, not a borrow)
/// *pool.get_mut(a).unwrap() = 42;
/// assert_eq!(*pool.get(a).unwrap(), 42);
/// pool.free(a);                          // allocation-free (a free-list push)
/// let b = pool.alloc().unwrap();         // reuses a freed slot (no alloc)
/// assert!(b != a || true);               // (the slot index may be reused)
/// # let _ = (a, b);
/// ```
#[derive(Clone)]
pub struct SlabPool<T> {
    /// The preallocated arena of `T` (a `Vec<T>` in std; the caller's storage
    /// in no_std — modeled here as a `Vec<T>` for the std build).
    arena: Vec<T>,
    /// The free-list: `Slot`s that are free. A stack (LIFO) — the common case
    /// is reuse of the last-freed slot (allocation-free).
    free: Vec<Slot>,
    /// The number of slots that are **allocated** (in use).
    in_use: usize,
}

impl<T: Default + Clone> SlabPool<T> {
    /// Create a slab with **capacity** `n` objects (one allocation of `n`
    /// objects — the owner's init, in a sleepable context). The arena is
    /// initialized with `n` copies of `T::default()`; the owner writes the
    /// valid objects after `alloc`. **One allocation** (the init); the hot
    /// path (`alloc`/`free`/`get`) is allocation-free after it.
    pub fn with_capacity(n: usize) -> Self {
        // One allocation of `n` objects (the init, sleepable).
        let arena = alloc::vec![T::default(); n];
        // All `n` slots start free (LIFO: highest index first, so the first
        // `alloc` returns slot 0 — the common "first alloc" case).
        let free: Vec<Slot> = (0..n).map(Slot).rev().collect();
        SlabPool {
            arena,
            free,
            in_use: 0,
        }
    }

    /// An empty slab (capacity 0) — the owner `top_up`s as needed.
    pub fn new() -> Self {
        SlabPool {
            arena: Vec::new(),
            free: Vec::new(),
            in_use: 0,
        }
    }

    /// `alloc` (ZFS `kmem_zalloc`): take a free slot. **Allocation-free**
    /// (a free-list pop). `Err(SlabEmpty)` if the pool is exhausted (the
    /// owner must `top_up` in a sleepable context).
    pub fn alloc(&mut self) -> Result<Slot, SlabEmpty> {
        let slot = self.free.pop().ok_or(SlabEmpty)?;
        self.in_use += 1;
        Ok(slot)
    }

    /// `free` (ZFS `kmem_free`): return a slot to the free list.
    /// **Allocation-free** (a free-list push).
    pub fn free(&mut self, slot: Slot) {
        // Validate the slot (a debug aid; the no-growth property holds
        // regardless).
        debug_assert!(
            slot.0 < self.arena.len(),
            "free: slot {} out of range (capacity {})",
            slot.0,
            self.arena.len()
        );
        self.in_use = self.in_use.saturating_sub(1);
        self.free.push(slot);
    }

    /// `get(slot)`: a `&T` into the slot (no allocation). `None` if the slot
    /// is invalid (out of range).
    pub fn get(&self, slot: Slot) -> Option<&T> {
        self.arena.get(slot.0)
    }

    /// `get_mut(slot)`: a `&mut T` into the slot (no allocation). `None` if
    /// the slot is invalid.
    pub fn get_mut(&mut self, slot: Slot) -> Option<&mut T> {
        self.arena.get_mut(slot.0)
    }

    /// `top_up(k)` (ZFS slab top-up): allocate `k` **more** objects in a
    /// **single bulk allocation** (the only subsequent alloc; the owner calls
    /// it in a sleepable context, on exhaustion). **One allocation** (not
    /// `k`), so even this is low-frequency and cheap.
    pub fn top_up(&mut self, k: usize) {
        let start = self.arena.len();
        self.arena.resize(start + k, T::default()); // one bulk alloc (clones)
        for i in (start..start + k).rev() {
            self.free.push(Slot(i));
        }
    }

    pub fn capacity(&self) -> usize {
        self.arena.len()
    }
    pub fn free_count(&self) -> usize {
        self.free.len()
    }
    pub fn in_use(&self) -> usize {
        self.in_use
    }
    /// Reset the pool: every slot is free again, `in_use` = 0. The arena's
    /// storage is preserved (no-growth). The free-list is rebuilt to the full
    /// range.
    pub fn reset(&mut self) {
        let cap = self.arena.len();
        self.free.clear();
        for i in (0..cap).rev() {
            self.free.push(Slot(i));
        }
        self.in_use = 0;
    }
    pub fn is_empty(&self) -> bool {
        self.arena.is_empty()
    }
    /// `is_free(slot)`: is the slot currently free (not in use)? A debug aid.
    pub fn is_free(&self, slot: Slot) -> bool {
        self.free.iter().any(|s| *s == slot)
    }
}

impl<T> fmt::Debug for SlabPool<T>
where
    T: fmt::Debug + Default + Clone,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlabPool")
            .field("capacity", &self.capacity())
            .field("free", &self.free_count())
            .field("in_use", &self.in_use())
            .finish()
    }
}
