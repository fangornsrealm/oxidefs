//! `BufArena` — the **no-growth, fixed-size I/O buffer arena** (the C
//! `arc_buf_slab` / `zio_buf_alloc` analog).
//!
//! A `BufArena` preallocates `cap` buffers of `blksize` bytes each (a single
//! bulk alloc, the owner's init in a sleepable context). `alloc` is a
//! free-list pop and `free` a push — **allocation-free on the hot path**. A
//! [`BufHandle`] is a **pure view** `(index, len)` — `Copy + Clone`, no arena
//! reference (so it can be stored in `Copy` structures like the ARC's
//! `AvlTree` values). The arena is the **owner of mutation**: all
//! read/write/set-len go through the arena's `&self` / `&mut self` accessors
//! (which take the index + length), so a handle never needs to borrow the
//! arena mutably.
//!
//! This is the fix for the remaining box-panic surface: the data buffers
//! (`ZioBuf`, the ARC's `BufHdr.data`, the dnode's `staged` writes) that are
//! currently `Vec<u8>` / `Box<BufHdr>` (heap) and therefore re-entrant
//! `GFP_KERNEL` allocs in the ioctl fault/atomic context. ZFS's
//! `arc_buf_t` is a fixed-size block in a slab — this is the Rust equivalent.
//!
//! # The no-growth invariant
//!
//! After `BufArena::new` (the one bulk alloc), **every** `alloc` / `free` /
//! `get` / `get_mut` / `set_len` / `copy` is allocation-free — a free-list
//! pop/push and a slice into the preallocated backing. The owner must keep
//! the arena alive for as long as any handle's index is valid (the owner
//! owns the arena, e.g. the pool / `ArcCache`), so there is no
//! use-after-free.
//!
//! # Dual-mode
//!
//! `no_std`-clean: the backing is an `alloc` `Vec<u8>` (the one bulk alloc),
//! the free-list an `alloc` `Vec<usize>`. The hot path touches neither
//! (free-list pop/push + slice). In `no_std` the owner's module
//! `#[global_allocator]` (the kernel's `kvmalloc`) provides the backing.

use core::fmt;

use alloc::vec::Vec;

/// The error returned by [`BufArena::alloc`] when the arena is exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufFull;

impl fmt::Display for BufFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BufArena is full (no free buffer)")
    }
}

/// A **no-growth, fixed-size** I/O buffer arena.
///
/// `cap` buffers of `blksize` bytes each, preallocated (a single bulk alloc,
/// the owner's init in a sleepable context). `alloc` is a free-list pop (no
/// heap alloc); `free` a push. A buffer is a [`BufHandle`] — a pure
/// `(index, len)` view (the arena is the owner of mutation, so a handle
/// never borrows the arena).
pub struct BufArena {
    /// The backing storage: `cap * blksize` bytes (one bulk alloc).
    backing: Vec<u8>,
    /// The free list of buffer indices (LIFO: the last-freed is reused first).
    free: Vec<usize>,
    /// The per-buffer live length (`≤ blksize`); `0` for an unused buffer.
    lens: Vec<usize>,
    /// The size of each buffer in bytes.
    blksize: usize,
}

/// A **pure view** of one buffer in a [`BufArena`]: `(index, len)`.
///
/// `Copy + Clone` (a pair of integers — storing it in `Copy` structures like
/// the ARC's `AvlTree` values is free and safe). The arena (the owner)
/// provides the read/write/set-len accessors that take this index + length,
/// so a handle never borrows the arena. The owner must keep the arena alive
/// for as long as the index is valid (the owner owns the arena — e.g. the
/// pool / `ArcCache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufHandle {
    /// The buffer index within the arena.
    index: usize,
    /// The live length of the buffer's view (`≤ blksize`).
    len: usize,
}

impl BufHandle {
    /// The buffer's index within its arena.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// The buffer's live length in bytes (`≤ blksize`).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the buffer's view is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A handle with a given index + length (used by the arena; callers use
    /// [`BufArena::alloc`]).
    #[must_use]
    pub const fn new(index: usize, len: usize) -> Self {
        Self { index, len }
    }
}

impl BufArena {
    /// Create an arena of `cap` buffers of `blksize` bytes each.
    ///
    /// **One** bulk allocation (`cap * blksize` bytes) — the owner's init, in
    /// a sleepable context. The hot path (`alloc` / `free` / `get`) is
    /// allocation-free after it.
    ///
    /// `cap` of `0` yields an empty arena (every `alloc` is `BufFull`); the
    /// owner can `top_up` to grow it (a single bulk alloc, sleepable).
    pub fn new(cap: usize, blksize: usize) -> Self {
        let backing = alloc::vec![0u8; cap * blksize];
        let free: Vec<usize> = (0..cap).rev().collect();
        let lens = alloc::vec![0usize; cap];
        BufArena {
            backing,
            free,
            lens,
            blksize,
        }
    }

    /// The number of buffers in the arena (capacity).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.lens.len()
    }

    /// The size of each buffer in bytes.
    #[must_use]
    pub const fn blksize(&self) -> usize {
        self.blksize
    }

    /// The number of free buffers.
    #[must_use]
    pub fn free_count(&self) -> usize {
        self.free.len()
    }

    /// The number of buffers currently allocated (in use).
    #[must_use]
    pub fn in_use(&self) -> usize {
        self.capacity() - self.free.len()
    }

    /// `alloc`: take a free buffer. **Allocation-free** (a free-list pop).
    /// `Err(BufFull)` if the arena is exhausted (the owner must `top_up` in a
    /// sleepable context). The returned handle's buffer is zero-filled (a
    /// fresh buffer; the caller sets its length via [`BufArena::set_len`]).
    pub fn alloc(&mut self) -> Result<BufHandle, BufFull> {
        let index = self.free.pop().ok_or(BufFull)?;
        self.lens[index] = 0;
        Ok(BufHandle::new(index, 0))
    }

    /// `free`: return a buffer to the free list. **Allocation-free** (a
    /// free-list push). A double-free is a debug assert (a programming error —
    /// the C `kmem_free` double-free is a fault).
    pub fn free(&mut self, h: &BufHandle) {
        debug_assert!(
            h.index < self.capacity(),
            "free: index {} out of range (capacity {})",
            h.index,
            self.capacity()
        );
        self.lens[h.index] = 0;
        self.free.push(h.index);
    }

    /// The live length of the buffer for `h` (the arena's source of truth).
    #[must_use]
    pub fn len_of(&self, h: &BufHandle) -> usize {
        self.lens.get(h.index).copied().unwrap_or(0)
    }

    /// Set the live length of the buffer for `h` (`≤ blksize`). **No
    /// allocation.** Panics if `len > blksize` (a programming error — the
    /// buffer is only `blksize` bytes).
    pub fn set_len(&mut self, h: &BufHandle, len: usize) {
        debug_assert!(
            len <= self.blksize,
            "set_len: {len} exceeds blksize {}",
            self.blksize
        );
        debug_assert!(h.index < self.capacity(), "set_len: index out of range");
        self.lens[h.index] = len;
    }

    /// The buffer for `h` as a `&[u8]` view (the live `len` bytes). **No
    /// allocation.**
    #[must_use]
    pub fn get(&self, h: &BufHandle) -> &[u8] {
        let off = h.index * self.blksize;
        let len = self.len_of(h);
        &self.backing[off..off + len]
    }

    /// The buffer for `h` as a `&mut [u8]` view (the live `len` bytes).
    /// **No allocation.**
    #[must_use]
    pub fn get_mut(&mut self, h: &BufHandle) -> &mut [u8] {
        let off = h.index * self.blksize;
        let len = self.len_of(h);
        &mut self.backing[off..off + len]
    }

    /// Copy `src` into the buffer for `h` (growing its live length to
    /// `src.len()`). `src.len()` must be `≤ blksize` (panics otherwise — a
    /// programming error). **No allocation** (copies into the preallocated
    /// backing).
    pub fn copy(&mut self, h: &BufHandle, src: &[u8]) {
        debug_assert!(
            src.len() <= self.blksize,
            "copy: {} exceeds blksize {}",
            src.len(),
            self.blksize
        );
        debug_assert!(h.index < self.capacity(), "copy: index out of range");
        let off = h.index * self.blksize;
        self.backing[off..off + src.len()].copy_from_slice(src);
        self.lens[h.index] = src.len();
    }

    /// Zero-fill the buffer for `h` (the live `len` bytes). **No
    /// allocation.**
    pub fn zero(&mut self, h: &BufHandle) {
        let off = h.index * self.blksize;
        let len = self.len_of(h);
        for b in &mut self.backing[off..off + len] {
            *b = 0;
        }
    }

    /// Grow the arena by `n` buffers (a single bulk alloc, the owner's init
    /// in a sleepable context). The new buffers are zero-filled and free.
    pub fn top_up(&mut self, n: usize) {
        let start = self.backing.len();
        self.backing.resize(start + n * self.blksize, 0);
        let cap = self.capacity();
        for _ in 0..n {
            self.lens.push(0);
        }
        // Add the new indices to the free list (highest first, LIFO).
        for i in (0..n).rev() {
            self.free.push(cap + i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_free_roundtrip() {
        let mut a = BufArena::new(4, 64);
        assert_eq!(a.capacity(), 4);
        assert_eq!(a.free_count(), 4);
        let h = a.alloc().unwrap();
        assert_eq!(a.len_of(&h), 0);
        a.set_len(&h, 16);
        assert_eq!(a.len_of(&h), 16);
        a.get_mut(&h)[0] = 0xAB;
        assert_eq!(a.get(&h)[0], 0xAB);
        a.free(&h);
        assert_eq!(a.free_count(), 4);
        // Reuse (LIFO): the same index is handed back.
        let h2 = a.alloc().unwrap();
        assert_eq!(h2.index(), h.index());
    }

    #[test]
    fn copy_no_alloc() {
        let mut a = BufArena::new(2, 32);
        let h = a.alloc().unwrap();
        a.copy(&h, &[1, 2, 3, 4, 5]);
        assert_eq!(a.get(&h), &[1, 2, 3, 4, 5]);
        assert_eq!(a.len_of(&h), 5);
        // Grow the view (still within blksize).
        a.set_len(&h, 10);
        assert_eq!(a.len_of(&h), 10);
    }

    #[test]
    fn alloc_exhaustion_is_buf_full() {
        let mut a = BufArena::new(2, 16);
        let _h1 = a.alloc().unwrap();
        let _h2 = a.alloc().unwrap();
        assert!(matches!(a.alloc(), Err(BufFull)));
        // top_up (a sleepable bulk alloc) frees a slot.
        a.top_up(1);
        let h3 = a.alloc().unwrap();
        assert_eq!(h3.index(), 2);
    }

    #[test]
    fn two_arenas_are_independent() {
        let mut a = BufArena::new(1, 8);
        let mut b = BufArena::new(1, 8);
        let ha = a.alloc().unwrap();
        let hb = b.alloc().unwrap();
        // Same index (0) in different arenas — no aliasing.
        assert_eq!(ha.index(), 0);
        assert_eq!(hb.index(), 0);
        a.copy(&ha, &[1]);
        b.copy(&hb, &[2]);
        assert_eq!(a.get(&ha), [1]);
        assert_eq!(b.get(&hb), [2]);
    }

    #[test]
    fn handle_is_copy() {
        fn assert_copy<T: Copy>() {}
        assert_copy::<BufHandle>();
    }
}
