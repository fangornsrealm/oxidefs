// Probe: `#[global_allocator]` over C-shim `oxidefs_kmalloc`/`oxidefs_kfree`
// (scratch; deleted after M2 lands).
#![no_std]
extern crate alloc;

use core::alloc::{GlobalAlloc, Layout};

extern "C" {
    fn oxidefs_kmalloc(size: usize, align: usize) -> *mut core::ffi::c_void;
    fn oxidefs_kfree(ptr: *mut core::ffi::c_void);
}

pub struct KmallocGlobal;

unsafe impl GlobalAlloc for KmallocGlobal {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(16);
        let p = oxidefs_kmalloc(layout.size().max(1), align);
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        p as *mut u8
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        oxidefs_kfree(ptr as *mut core::ffi::c_void);
    }
}

#[global_allocator]
static OXIDEFS_GLOBAL_ALLOC: KmallocGlobal = KmallocGlobal;

pub fn probe_vec() -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::new();
    v.push(1u8);
    v
}
