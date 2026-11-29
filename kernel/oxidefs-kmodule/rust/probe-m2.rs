// M2 API probe — compile-only verification of every kernel / alloc / engine
// API that `oxidefs_main.rs` + `backend.rs` will use on this tree.
//
// NOT part of the module (not referenced by oxidefs_main.rs); compiled
// standalone as an rlib with the module's exact rustc flags. If this file
// compiles, every API it names is available on this kernel tree.

#![no_std]
extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

// ── 1. module-lifetime registry (raw-pointer static; `kernel::sync::OnceCell`
//    is NOT in the 6.18 tree, so the stable surface is a plain `static mut`)
static mut CTX_SLOT: *const u8 = core::ptr::null();

#[allow(static_mut_refs)]
fn static_mut_probe() -> Option<*const u8> {
    static X: u8 = 1;
    unsafe {
        if CTX_SLOT.is_null() {
            CTX_SLOT = &X;
        }
    }
    let p = unsafe { CTX_SLOT };
    if p.is_null() {
        None
    } else {
        let _ = unsafe { *p };
        Some(p)
    }
}

// ── 2. dynamic-length user<->kernel copies + errno ───────────────────────
use kernel::error::Error;
use kernel::uaccess::{UserPtr, UserSlice};

fn read_dyn(dst: &mut [u8], user: usize) -> Result<(), Error> {
    let mut r = UserSlice::new(UserPtr::from_addr(user), dst.len()).reader();
    r.read_slice(dst)
}

fn write_dyn(user: usize, src: &[u8]) -> Result<(), Error> {
    let mut w = UserSlice::new(UserPtr::from_addr(user), src.len()).writer();
    w.write_slice(src)
}

fn from_errno_probe(e: i32) -> Error {
    Error::from_errno(e)
}

// ── 3. #[global_allocator] over the C shim (backend.c) ───────────────────
#[repr(C)]
pub struct OxidefsAlloc;

extern "C" {
    fn oxidefs_kmalloc(size: usize, align: usize) -> *mut u8;
    fn oxidefs_kfree(ptr: *mut u8);
}

unsafe impl alloc::alloc::GlobalAlloc for OxidefsAlloc {
    unsafe fn alloc(&self, layout: alloc::alloc::Layout) -> *mut u8 {
        let p = oxidefs_kmalloc(layout.size(), layout.align());
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: alloc::alloc::Layout) {
        oxidefs_kfree(ptr);
    }
    unsafe fn alloc_zeroed(&self, layout: alloc::alloc::Layout) -> *mut u8 {
        let p = oxidefs_kmalloc(layout.size(), layout.align());
        if p.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        core::ptr::write_bytes(p, 0, layout.size());
        p
    }
    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: alloc::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        let nl = match alloc::alloc::Layout::from_size_align(new_size, layout.align()) {
            Ok(nl) => nl,
            Err(_) => alloc::alloc::handle_alloc_error(layout),
        };
        let np = oxidefs_kmalloc(nl.size(), nl.align());
        if np.is_null() {
            alloc::alloc::handle_alloc_error(nl);
        }
        core::ptr::copy_nonoverlapping(ptr, np, new_size.min(layout.size()));
        oxidefs_kfree(ptr);
        np
    }
}

#[global_allocator]
static OXIDEFS_ALLOC: OxidefsAlloc = OxidefsAlloc;

// ── 4. alloc types the module will name ─────────────────────────────────
fn box_probe() -> Box<u64> {
    Box::new(42)
}

fn str_probe() -> String {
    String::from("x")
}

fn vec_probe(n: usize) -> Vec<u8> {
    vec![0u8; n]
}

// ── 5. transmute_copy round trip over the 13744-byte wire struct ─────────
const WIRE_SIZE: usize = 4096 * 3 + 256 + 1200;

fn wire_transmute_probe() {
    let zc: oxidefs_core::cabi::ZfsCmd = unsafe { core::mem::zeroed() };
    let bytes: [u8; WIRE_SIZE] = unsafe { core::mem::transmute_copy(&zc) };
    let zc2: oxidefs_core::cabi::ZfsCmd = unsafe { core::mem::transmute_copy(&bytes) };
    let _ = (zc2, bytes[0]);
}

// ── 6. the full backend flow (mirrors backend.rs) ───────────────────────
use core::ptr::NonNull;

use oxidefs_core::{OxideResult, Txg};
use oxidefs_kernel::blockio::{BlockIo, BlockIoError};
use oxidefs_kernel::linux::LinuxTime;
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::time::TimeSource;
use oxidefs_kernel::{entropy_arc, SplitMixEntropy};
use oxidefs_kmod_adapter::dispatch::PoolBackend;
use oxidefs_kmod_adapter::wire::ZfsCmdWire;
use oxidefs_kmod_adapter::{Nvlist, Spa};
use oxidefs_zfs::vdev::VdevKind;

type EngineError = oxidefs_core::Error;

/// A `BlockIo` over an opaque C-shim file pointer (mirrors `KernelVdev`).
struct VdevFile(NonNull<core::ffi::c_void>);

impl core::fmt::Debug for VdevFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("VdevFile").field(&self.0.as_ptr()).finish()
    }
}

unsafe impl Send for VdevFile {}
unsafe impl Sync for VdevFile {}

impl Drop for VdevFile {
    fn drop(&mut self) {
        unsafe { oxidefs_vdev_close(self.0.as_ptr()) };
    }
}

extern "C" {
    fn oxidefs_vdev_close(file: *mut core::ffi::c_void);
}

impl BlockIo for VdevFile {
    fn block_size(&self) -> usize {
        4096
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        let mut pos = offset as i64;
        let n =
            unsafe { oxidefs_vdev_read(self.0.as_ptr(), buf.as_mut_ptr(), buf.len(), &mut pos) };
        if n < 0 {
            return Err(BlockIoError::Io);
        }
        if (n as usize) < buf.len() {
            return Err(BlockIoError::OutOfRange);
        }
        Ok(())
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        let mut pos = offset as i64;
        let n = unsafe { oxidefs_vdev_write(self.0.as_ptr(), buf.as_ptr(), buf.len(), &mut pos) };
        if n < 0 {
            return Err(BlockIoError::Io);
        }
        if (n as usize) < buf.len() {
            return Err(BlockIoError::Io);
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        if unsafe { oxidefs_vdev_fsync(self.0.as_ptr()) } < 0 {
            return Err(BlockIoError::Io);
        }
        Ok(())
    }
}

extern "C" {
    fn oxidefs_vdev_read(
        file: *mut core::ffi::c_void,
        buf: *mut u8,
        len: usize,
        pos: *mut i64,
    ) -> isize;
    fn oxidefs_vdev_write(
        file: *mut core::ffi::c_void,
        buf: *const u8,
        len: usize,
        pos: *mut i64,
    ) -> isize;
    fn oxidefs_vdev_fsync(file: *mut core::ffi::c_void) -> i32;
}

/// The `PoolBackend` for the module (mirrors `OxidefsKernelBackend`).
struct KernelBackendProbe {
    root: String,
    time: LinuxTime,
}

impl PoolBackend for KernelBackendProbe {
    fn create_pool(&self, name: &str, vdev_spec: &Nvlist) -> OxideResult<Spa> {
        let path = match vdev_spec.get_string("path") {
            Some(p) => p.to_string(),
            None => format!("{}/{}.vdev", self.root, name),
        };
        let vdev_size = vdev_spec.get_u64("size").unwrap_or(128 << 20);
        let file = unsafe { oxidefs_vdev_open(path.as_ptr() as *const core::ffi::c_char, 1) };
        let file = non_null(file)?;
        unsafe {
            if oxidefs_vdev_truncate(file.as_ptr(), vdev_size as i64) < 0 {
                oxidefs_vdev_close(file.as_ptr());
                return Err(EngineError::Io);
            }
        }
        let io = VdevFile(file);
        let dev = Arc::from_concrete(Arc::new(io));
        let leaves = alloc::vec![(path, VdevKind::File, dev, vdev_size)];
        Spa::create(
            name,
            leaves,
            &self.time,
            entropy_arc(SplitMixEntropy::default()),
        )
    }

    fn open_pool(&self, name: &str, vdev_spec: &Nvlist, force: bool) -> OxideResult<Spa> {
        let path = match vdev_spec.get_string("path") {
            Some(p) => p.to_string(),
            None => format!("{}/{}.vdev", self.root, name),
        };
        let vdev_size = vdev_spec.get_u64("size").unwrap_or(128 << 20);
        let file = unsafe { oxidefs_vdev_open(path.as_ptr() as *const core::ffi::c_char, 0) };
        let file = non_null(file)?;
        let io = VdevFile(file);
        let dev = Arc::from_concrete(Arc::new(io));
        Spa::import_opts(
            alloc::vec![(path, dev, vdev_size)],
            None,
            None,
            force,
            entropy_arc(SplitMixEntropy::default()),
        )
    }

    fn probe_pool(&self, vdev_spec: &Nvlist) -> OxideResult<alloc::vec::Vec<Nvlist>> {
        let path = vdev_spec
            .get_string("path")
            .ok_or(EngineError::InvalidArgument)?
            .to_string();
        let vdev_size = vdev_spec.get_u64("size").unwrap_or(128 << 20);
        let file = unsafe { oxidefs_vdev_open(path.as_ptr() as *const core::ffi::c_char, 0) };
        let file = non_null(file)?;
        let io = VdevFile(file);
        let dev = Arc::from_concrete(Arc::new(io));
        Spa::tryimport(alloc::vec![(path, dev, vdev_size)])
    }

    fn open_vdev(&self, path: &str) -> OxideResult<(Arc<dyn BlockIo>, u64)> {
        // C `vdev_file_open` (add / attach leg): existing file, no
        // truncation (a leg that already carries a pool label keeps it);
        // size = the file's actual size (C reads it from the file).
        let file = unsafe { oxidefs_vdev_open(path.as_ptr() as *const core::ffi::c_char, 0) };
        let file = non_null(file).map_err(|_| EngineError::NotFound)?;
        let size = unsafe { oxidefs_vdev_size(file.as_ptr()) };
        if size <= 0 {
            oxidefs_vdev_close(file.as_ptr());
            return Err(EngineError::NotFound);
        }
        Ok((Arc::from_concrete(Arc::new(VdevFile(file))), size as u64))
    }

    fn time(&self) -> &dyn TimeSource {
        &self.time
    }
}

fn non_null(file: *mut core::ffi::c_void) -> OxideResult<NonNull<core::ffi::c_void>> {
    NonNull::new(file).ok_or(EngineError::Io)
}

extern "C" {
    fn oxidefs_vdev_open(path: *const core::ffi::c_char, create: u32) -> *mut core::ffi::c_void;
    fn oxidefs_vdev_truncate(file: *mut core::ffi::c_void, len: i64) -> i32;
    fn oxidefs_vdev_size(file: *mut core::ffi::c_void) -> i64;
}

// ── 7. the adapter dispatch entry (mirrors step 6 of dispatch) ──────────
fn dispatch_probe(
    ctx: &oxidefs_kmod_adapter::OxidefsContext,
    backend: &KernelBackendProbe,
    cmd_code: u32,
    wire: &mut ZfsCmdWire,
) -> OxideResult<()> {
    oxidefs_kmod_adapter::dispatch::dispatch(ctx, backend, cmd_code, wire, Txg::MINIMUM)
}

// ── 8. pin_data + KBox + GFP (already K1-proven; re-asserted for this
//      tree so the whole surface is verified in one compile) ─────────────
use kernel::prelude::*;

fn pin_data_probe() -> Result<(), Error> {
    let box_ = KBox::new(42u64, GFP_KERNEL)?;
    let _ = *box_;
    Ok(())
}

// keep the engine `Arc` import alive (it is the same `Arc` the adapter's
// `entropy_arc` returns — type identity across crates is what matters)
fn arc_probe() -> oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource> {
    entropy_arc(SplitMixEntropy::default())
}
