// Link test: `#[global_allocator]` (auto-generates the 4 alloc shims) PLUS the
// two `___rustc` symbols the closure references that the macro does NOT
// generate (`__rust_alloc_error_handler`, `__rust_no_alloc_shim_is_unstable_v2`).
// Compiled as an rlib then LINKED against the closure; the test asserts no
// `___rustc` symbols remain undefined in the result.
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
        let p = oxidefs_kmalloc(layout.size().max(1), layout.align().max(16));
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

// ── the two `___rustc` symbols the closure (liballoc) references that the
//    `#[global_allocator]` macro does NOT auto-generate. Both are fatal-path
//    routines (a failed allocation / unstable-shim trip is unrecoverable in
//    kernel context) — log nothing fancy, just never return. ──
//
// The mangled names are the exact linker symbols liballoc references
// (verified by `nm` on the 6.18 + 7.2 closures; the disambiguator
// `Cs19qJvbSQqYX_` is stable across both trees because the kernel pins
// rustc 1.98). `#[no_mangle]` exports them verbatim.
#[no_mangle]
fn _RNvCs19qJvbSQqYX_7___rustc26___rust_alloc_error_handler() -> ! {
    loop {
        unsafe { core::hint::unreachable_unchecked() };
    }
}

#[no_mangle]
fn _RNvCs19qJvbSQqYX_7___rustc35___rust_no_alloc_shim_is_unstable_v2() -> ! {
    loop {
        unsafe { core::hint::unreachable_unchecked() };
    }
}

pub fn probe_vec() -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::new();
    v.push(1u8);
    v
}
