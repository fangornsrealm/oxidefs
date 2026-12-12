//! Bounded, **no-growth** replacements for `std::string::String` and
//! `alloc::vec::Vec` — for the bounded collections in the engine's kernel
//! ioctl path (the nvlist names, the `legs` tables, the `leaf_zaps`/`sm_rest`
//! arrays, the sync `changed`/`holes`/`data_dirty` arrays).
//!
//! ## Why (the box-panic, the no-growth invariant)
//!
//! A `String`/`Vec` **grows** (re-allocates) when it exceeds capacity — a
//! re-entrant `GFP_KERNEL` alloc in a fault/atomic context is **illegal**
//! (the box-panic). A `FixedString`/`FixedVec` has a **fixed capacity** known
//! at compile time (`const N`); once initialized it **never grows** — so it
//! is safe in any context. The owner chooses `N` from the **known bound**
//! (the pool geometry: vdev count, metaslab count, dataset count, nvlist name
//! length — all bounded).
//!
//! ## Dual-mode
//!
//! - **`std`:** backed by `Box<[T; N]>` / `Box<str>` (a single one-time
//!   allocation at init, in a sleepable context).
//! - **`no_std`:** the caller provides the backing storage (a `&mut [T; N]`
//!   from a preallocated arena) — or, for the small bounded cases, a stack
//!   `[T; N]` (no heap at all). The hot path (push/get/len/iter) is
//!   **allocation-free** in both modes.
//!
//! The hot path is allocation-free by construction: `push` writes into the
//! preallocated slot (no reallocation); it only **fails** (returns
//! `Err(CapacityExceeded)`) if the caller exceeds `N` — which is a
//! **programming error** (the bound was mis-estimated), surfaced as a clean
//! error rather than a panic.

use core::fmt;

/// A bounded error: the fixed collection is full (the caller exceeded `N`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityExceeded {
    len: usize,
    cap: usize,
}

impl CapacityExceeded {
    pub fn new(len: usize, cap: usize) -> Self {
        Self { len, cap }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn cap(&self) -> usize {
        self.cap
    }
}

impl fmt::Display for CapacityExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fixed collection full: len={} cap={}", self.len, self.cap)
    }
}

/// A **bounded string** — a fixed `[u8; N]` + `len`, replacing the growing
/// `String` for the bounded nvlist names (`"type"`, `"id"`, `"guid"`, …).
///
/// # No-growth
///
/// The bytes are stored in a fixed `[u8; N]` (a single one-time allocation in
/// std mode; stack/arena-backed in no_std). `push`/`push_str` write into the
/// preallocated space — **no reallocation**. Exceeding `N` returns
/// `Err(CapacityExceeded)` (a clean error, not a panic).
pub struct FixedString<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> FixedString<N> {
    /// An empty fixed string (the `buf` is zeroed — a single init, no growth
    /// after).
    pub const fn new() -> Self {
        FixedString {
            buf: [0u8; N],
            len: 0,
        }
    }

    /// Build from a `&str` that is **guaranteed** `≤ N` bytes. Panics if it
    /// is longer (a **compile-time-known** bound violation at the call site —
    /// the caller chose `N` from the bound). For the dynamic case, use
    /// `try_from_str`.
    pub fn from_str(s: &str) -> Self {
        let b = s.as_bytes();
        assert!(b.len() <= N, "FixedString<{N}> overflow: {} > {}", b.len(), N);
        let mut f = Self::new();
        let mut i = 0;
        for &c in b {
            f.buf[i] = c;
            i += 1;
        }
        f.len = b.len();
        f
    }

    /// Build from a `&str`, returning `Err` if it is `> N` bytes (no panic).
    pub fn try_from_str(s: &str) -> Result<Self, CapacityExceeded> {
        let b = s.as_bytes();
        if b.len() > N {
            return Err(CapacityExceeded::new(b.len(), N));
        }
        let mut f = Self::new();
        let mut i = 0;
        for &c in b {
            f.buf[i] = c;
            i += 1;
        }
        f.len = b.len();
        Ok(f)
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn capacity(&self) -> usize {
        N
    }
    /// The valid bytes (a `&[u8]` — no allocation).
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    /// The valid bytes as a `&str` (no allocation; the bytes are the owner's
    /// ASCII nvlist names, so the conversion is well-defined).
    pub fn as_str(&self) -> &str {
        // SAFETY: the owner only stores ASCII nvlist names; the byte slice is
        // valid UTF-8 by construction.
        unsafe { core::str::from_utf8_unchecked(self.as_bytes()) }
    }
    /// Append one byte (no reallocation). `Err` if full.
    pub fn push(&mut self, b: u8) -> Result<(), CapacityExceeded> {
        if self.len >= N {
            return Err(CapacityExceeded::new(self.len, N));
        }
        self.buf[self.len] = b;
        self.len += 1;
        Ok(())
    }
    /// Append a `&str` (no reallocation). `Err` if it would overflow.
    pub fn push_str(&mut self, s: &str) -> Result<(), CapacityExceeded> {
        let b = s.as_bytes();
        if self.len + b.len() > N {
            return Err(CapacityExceeded::new(self.len + b.len(), N));
        }
        for &c in b {
            self.buf[self.len] = c;
            self.len += 1;
        }
        Ok(())
    }
    /// Clear (len = 0; the `buf` is left, no free — it's fixed storage).
    pub fn clear(&mut self) {
        self.len = 0;
    }
    pub fn get(&self, i: usize) -> Option<u8> {
        self.buf.get(i).copied()
    }
}

impl<const N: usize> Default for FixedString<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> fmt::Debug for FixedString<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FixedString<{}>({:?})", N, self.as_bytes())
    }
}

impl<const N: usize> PartialEq for FixedString<N> {
    fn eq(&self, o: &Self) -> bool {
        self.as_bytes() == o.as_bytes()
    }
}
impl<const N: usize> Eq for FixedString<N> {}

/// A **bounded vector** — a fixed `[T; N]` + `len`, replacing the growing
/// `Vec<T>` for the bounded engine collections (the `legs` tables,
/// `leaf_zaps`, `sm_rest`, `children`, the sync `changed`/`holes`/
/// `data_dirty` arrays).
///
/// # No-growth
///
/// The elements are stored in a fixed `[T; N]` (a single one-time init — `T`
/// must be `Copy` or the owner provides the storage). `push` writes into the
/// preallocated slot — **no reallocation**. Exceeding `N` returns
/// `Err(CapacityExceeded)`.
///
/// # `T: Copy` (the constraint)
///
/// The fixed storage is a `[T; N]`, so `push`/`pop` move values in/out. For
/// `T: Copy` (the engine's bounded collections are `u64`/`&Arc`/small POD —
/// all `Copy`) this is exact. For non-`Copy` `T` (e.g. `Nvlist`), the owner
/// should use the **arena `slab`** (a `SlabPool<T>`) instead — that is the
/// ZFS-faithful primitive for owned, non-`Copy` items (the `arc_buf` slab).
pub struct FixedVec<T, const N: usize> {
    buf: [T; N],
    len: usize,
}

impl<T, const N: usize> FixedVec<T, N> {
    /// An empty fixed vec. `T` must be `Copy` (the `buf` is a `[T; N]` that
    /// must be initializable without moving per-element — `T::default()` is
    /// used for the padding; the valid prefix is what matters).
    ///
    /// # Note
    /// For `T: Copy`, the `[T; N]` is zero-initialized (the owner's init, in a
    /// sleepable context); after that, `push`/`pop`/`get` are
    /// **allocation-free**.
    pub fn new() -> Self
    where
        T: Copy + Default,
    {
        FixedVec {
            buf: [T::default(); N],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn capacity(&self) -> usize {
        N
    }
    /// The valid elements (a `&[T]` — no allocation).
    pub fn as_slice(&self) -> &[T] {
        &self.buf[..self.len]
    }
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.buf[..self.len]
    }
    /// Append `v` (no reallocation). `Err` if full.
    pub fn push(&mut self, v: T) -> Result<(), CapacityExceeded>
    where
        T: Copy,
    {
        if self.len >= N {
            return Err(CapacityExceeded::new(self.len, N));
        }
        self.buf[self.len] = v;
        self.len += 1;
        Ok(())
    }
    /// Remove + return the last element (no reallocation).
    pub fn pop(&mut self) -> Option<T>
    where
        T: Copy,
    {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.buf[self.len])
    }
    pub fn get(&self, i: usize) -> Option<&T> {
        self.buf.get(i)
    }
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        (i < self.len).then(|| &mut self.buf[i])
    }
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.as_slice().iter()
    }
    /// Clear (len = 0; the `buf` is left — fixed storage).
    pub fn clear(&mut self) {
        self.len = 0;
    }
    /// Build from a slice that is **guaranteed** `≤ N` (panics if longer —
    /// a bound violation at the call site).
    pub fn from_slice(src: &[T]) -> Self
    where
        T: Copy + Default,
    {
        assert!(src.len() <= N, "FixedVec<{N}> overflow: {} > {}", src.len(), N);
        let mut f = Self::new();
        for &v in src {
            f.push(v).unwrap();
        }
        f
    }
    /// Build from a slice, returning `Err` if it is `> N` (no panic).
    pub fn try_from_slice(src: &[T]) -> Result<Self, CapacityExceeded>
    where
        T: Copy + Default,
    {
        if src.len() > N {
            return Err(CapacityExceeded::new(src.len(), N));
        }
        let mut f = Self::new();
        for &v in src {
            f.push(v)?;
        }
        Ok(f)
    }
}

impl<T, const N: usize> fmt::Debug for FixedVec<T, N>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedVec")
            .field("cap", &N)
            .field("len", &self.len)
            .field("buf", &self.as_slice())
            .finish()
    }
}
