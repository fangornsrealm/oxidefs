//! Kernel-safe memory allocation.
//!
//! This module defines the [`MemAllocator`] trait, which abstracts over
//! the OS-specific memory allocation mechanism so that the same OxideFS
//! code can run as:
//!
//! * a **Linux kernel module** (using `kmalloc`/`kfree` or `alloc_pages`),
//! * a **FreeBSD kernel module** (using `kmem_malloc`/`kmem_free`),
//! * or in **userspace** (for testing and the FUSE daemon).
//!
//! ## Design notes
//!
//! * The trait is **object-safe** (`dyn MemAllocator`) so it can be
//!   stored in the [`crate::backend::KernelServices`] bundle.
//! * All methods take `&self` — the allocator itself is immutable;
//!   only the heap it manages changes.
//! * `Layout` (from `core::alloc`) is the standard descriptor for size
//!   + alignment, making the trait portable across OSes and bit-widths.
//! * Failure is reported via `Option<NonNull<u8>>` (no panics),
//!   matching kernel conventions where `NULL` means "out of memory".

use core::alloc::Layout;
use core::ptr::NonNull;

// ─────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────

/// A kernel-safe memory allocator.
///
/// Implementors provide the actual allocation mechanism for the target
/// OS.  Higher-level code (`oxidefs-safe`, the FUSE bridge, the future
/// `kernel/` module) depends only on this trait, never on a concrete
/// allocator.
///
/// # Safety contract
///
/// * Memory returned by [`Self::alloc`] is **uninitialised**.  Callers
///   must either use [`Self::alloc_zeroed`] or explicitly initialise
///   every byte before reading.
/// * A pointer returned by [`Self::alloc`] may only be passed back to
///   [`Self::dealloc`] with the **same** `Layout` that was used for
///   the allocation.  Using a different layout is undefined behaviour.
/// * Pointers must not be used after [`Self::dealloc`] has been called
///   on them.
///
/// # Example
///
/// ```ignore
/// use core::alloc::Layout;
/// use oxidefs_kernel::mem::MemAllocator;
///
/// let alloc: &dyn MemAllocator = /* ... */;
///
/// // Allocate a zeroed 64-byte buffer (8-byte aligned).
/// let layout = Layout::new::<[u8; 64]>().unwrap();
/// let ptr = alloc.alloc_zeroed(layout).expect("64 B alloc failed");
///
/// // Use the buffer...
/// let buf = unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), 64) };
/// buf[0] = 0x42;
///
/// // Release.
/// alloc.dealloc(ptr, layout);
/// ```
pub trait MemAllocator: Send + Sync {
    /// Allocate a block of memory with the given size and alignment.
    ///
    /// The returned memory is **uninitialised** (see the trait-level
    /// safety contract).  Returns `None` if the allocation failed
    /// (out of memory, or the allocation flags disallowed sleeping).
    ///
    /// # Arguments
    ///
    /// * `layout` — the size (bytes) and alignment (bytes) required.
    ///   `Layout::align()` must be a power of two and ≥ 1;
    ///   `Layout::size()` must be ≥ 0.
    fn alloc(&self, layout: Layout) -> Option<NonNull<u8>>;

    /// Deallocate a block of memory previously allocated by
    /// [`Self::alloc`].
    ///
    /// # Safety
    ///
    /// * `ptr` must have been returned by a prior call to
    ///   [`Self::alloc`] on **this** allocator.
    /// * `layout` must be the **same** layout used in the
    ///   corresponding `alloc` call (size and alignment).
    /// * The pointer must not have been already freed (double-free).
    /// * The pointer must not be in use (all references dropped).
    fn dealloc(&self, ptr: NonNull<u8>, layout: Layout);

    /// The system page size in bytes.
    ///
    /// This is the fundamental granularity for DMA-capable allocations
    /// and for the OS page table.  On x86-64 Linux and FreeBSD this is
    /// typically 4096, but may be 16384 or 65536 on some configurations.
    fn page_size(&self) -> usize;

    /// Allocate a **zeroed** block of memory.
    ///
    /// This is the preferred method when the caller needs a clean
    /// buffer (e.g. kernel structs that must be zero-initialised).
    ///
    /// # Default implementation
    ///
    /// Calls [`Self::alloc`] and then writes zeros over the entire
    /// region.  Backends that can zero during allocation (e.g. Linux
    /// `kzalloc`) should override this for efficiency.
    fn alloc_zeroed(&self, layout: Layout) -> Option<NonNull<u8>> {
        let ptr = self.alloc(layout)?;
        // SAFETY: `ptr` is valid for `layout.size()` bytes and
        //         `layout.align()` alignment (guaranteed by `alloc`).
        //         Writing zeros is always a valid initialisation.
        unsafe {
            core::ptr::write_bytes(ptr.as_ptr(), 0, layout.size());
        }
        Some(ptr)
    }

    /// Allocate a **page-aligned** block of memory suitable for DMA.
    ///
    /// The allocation size is rounded up to the next multiple of
    /// [`Self::page_size`].  The returned pointer is aligned to the
    /// page boundary.
    ///
    /// Returns `None` if `size` is zero or the allocation fails.
    ///
    /// # Use case
    ///
    /// DMA-capable hardware requires buffers that are page-aligned so
    /// the physical address can be programmed into the device.  This
    /// method abstracts the page-alignment requirement away from the
    /// caller.
    fn alloc_page_aligned(&self, size: usize) -> Option<NonNull<u8>> {
        let page = self.page_size();
        if size == 0 {
            return None;
        }
        // Round up to a whole number of pages.
        let rounded = size.div_ceil(page) * page;
        let layout = Layout::from_size_align(rounded, page).ok()?;
        self.alloc(layout)
    }

    /// The largest single allocation this allocator can satisfy.
    ///
    /// Returns the maximum `Layout::size()` that will not fail due to
    /// size limits (ignoring transient out-of-memory).  This is useful
    /// for pre-validating bulk allocations (e.g. pool labels,
    /// transaction-glob buffers).
    ///
    /// # Default implementation
    ///
    /// Returns `usize::MAX / 2` (a conservative upper bound).
    /// Backends should override with their true limit (e.g. Linux
    /// `PAGE_SIZE * PAGE_ALLOC_MAX` or the `kmem` arena size on
    /// FreeBSD).
    fn max_alloc_size(&self) -> usize {
        usize::MAX / 2
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// A simple counting allocator for trait-shape verification.
    struct TestAllocator {
        page: usize,
    }

    impl TestAllocator {
        fn new() -> Self {
            Self { page: 4096 }
        }
    }

    impl MemAllocator for TestAllocator {
        fn alloc(&self, layout: Layout) -> Option<NonNull<u8>> {
            // Use the global allocator (std in tests).
            use std::alloc::{alloc, Layout as StdLayout};
            let raw =
                unsafe { alloc(StdLayout::from_size_align(layout.size(), layout.align()).ok()?) };
            if raw.is_null() {
                None
            } else {
                NonNull::new(raw)
            }
        }

        fn dealloc(&self, ptr: NonNull<u8>, layout: Layout) {
            use std::alloc::{dealloc, Layout as StdLayout};
            let sl = StdLayout::from_size_align(layout.size(), layout.align()).unwrap();
            unsafe {
                dealloc(ptr.as_ptr(), sl);
            }
        }

        fn page_size(&self) -> usize {
            self.page
        }
    }

    #[test]
    fn test_alloc_dealloc_roundtrip() {
        let a = TestAllocator::new();
        let layout = Layout::new::<u64>();
        let ptr = a.alloc(layout).expect("alloc failed");
        // Write a value and read it back.
        unsafe {
            *ptr.as_ptr().cast::<u64>() = 0xDEAD_BEEF;
            assert_eq!(*ptr.as_ptr().cast::<u64>(), 0xDEAD_BEEF);
        }
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_alloc_zeroed_is_zero() {
        let a = TestAllocator::new();
        let layout = Layout::new::<[u8; 256]>();
        let ptr = a.alloc_zeroed(layout).expect("alloc_zeroed failed");
        unsafe {
            let slice = core::slice::from_raw_parts(ptr.as_ptr(), 256);
            assert!(slice.iter().all(|&b| b == 0), "memory not zeroed");
        }
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_page_aligned_alignment() {
        let a = TestAllocator::new();
        let page = a.page_size();
        assert_eq!(page % 4096, 0); // page is a multiple of 4 KiB

        let ptr = a
            .alloc_page_aligned(100)
            .expect("page-aligned alloc failed");
        let addr = ptr.as_ptr() as usize;
        assert_eq!(addr % page, 0, "pointer not page-aligned: {addr:#x}");
        // SAFETY: valid for at least `page` bytes (rounded up from 100).
        unsafe {
            let slice = core::slice::from_raw_parts_mut(ptr.as_ptr(), page);
            slice.copy_from_slice(&[0u8; 4096][..page.min(4096)]);
        }
        a.dealloc(ptr, Layout::from_size_align(page, page).unwrap());
    }

    #[test]
    fn test_page_aligned_zero_size_returns_none() {
        let a = TestAllocator::new();
        assert!(a.alloc_page_aligned(0).is_none());
    }

    #[test]
    fn test_max_alloc_size_is_reasonable() {
        let a = TestAllocator::new();
        assert!(a.max_alloc_size() > 4096);
        assert!(a.max_alloc_size() < usize::MAX);
    }

    #[test]
    fn test_trait_is_object_safe() {
        // Compile-time check: `dyn MemAllocator` is valid.
        let a: Box<dyn MemAllocator> = Box::new(TestAllocator::new());
        let layout = Layout::new::<u32>();
        let ptr = a.alloc(layout).expect("alloc via dyn failed");
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<TestAllocator>();
        assert_sync::<TestAllocator>();
        // The trait object is Send + Sync because the supertrait bounds
        // require it.
        assert_send::<dyn MemAllocator>();
        assert_sync::<dyn MemAllocator>();
    }
}
