// SPDX-License-Identifier: GPL-2.0

//! M2 platform backend: the `PoolBackend` implementation for the kernel
//! module (`44_PLAN_KMOD_ENGINE.md` §2.2).
//!
//! Two types, both thin over the C shim in `backend.c`:
//!
//! - [`KernelVdev`] — a `BlockIo` over an opaque C-shim vdev file handle
//!   (`filp_open` / `kernel_read` / `kernel_write` / `vfs_fsync` / `fput`).
//!   The handle is a raw pointer; dropping the `KernelVdev` closes the
//!   file. `Send + Sync` because the kernel file is reference-counted and
//!   the engine may use a pool from any thread (the engine invariant is a
//!   `Send + Sync` `DslPool`).
//! - [`OxidefsKernelBackend`] — the `PoolBackend`: `create_pool` opens the
//!   vdev (creating + extending it), `open_pool` opens it, and both hand a
//!   `DslPool` to the adapter's registry (the engine's `BlockIoExecutor` /
//!   `DslExecutor` chain over this `BlockIo`).
//!
//! The vdev path is `{root}/{pool}.vdev`, where `root` is the `vdev_root`
//! module parameter (read once at module init, through the stable
//! `oxidefs_vdev_root_path` accessor); a create/import nvlist with an
//! explicit `path` string key overrides it (mirroring the host test
//! backend and the C reference's `path` handling).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};

use oxidefs_core::{Error as EngineError, OxideResult, Txg};
use oxidefs_kernel::blockio::{BlockIo, BlockIoError};
use oxidefs_kernel::{entropy_arc, SplitMixEntropy};
use oxidefs_kmod_adapter::dispatch::PoolBackend;
use oxidefs_kmod_adapter::{ArcCache, DslExecutor, DslPool, Nvlist};
use oxidefs_zfs::io::BlockIoExecutor;

// ─────────────────────────────────────────────────────────────────────
// C-shim surface (defined in `backend.c`; see that file for the semantics)
// ─────────────────────────────────────────────────────────────────────

extern "C" {
    fn oxidefs_vdev_open(path: *const core::ffi::c_char, create: u32) -> *mut core::ffi::c_void;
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
    fn oxidefs_vdev_truncate(file: *mut core::ffi::c_void, len: i64) -> i32;
    fn oxidefs_vdev_close(file: *mut core::ffi::c_void);
    fn oxidefs_vdev_root_path() -> *const core::ffi::c_char;
}

// ─────────────────────────────────────────────────────────────────────
// KernelVdev — `BlockIo` over a C-shim file handle
// ─────────────────────────────────────────────────────────────────────

/// A `BlockIo` over an opaque C-shim vdev file handle (the `struct file`
/// returned by `oxidefs_vdev_open`).
///
/// `Send + Sync` (a kernel file is reference-counted; the engine may touch
/// a pool from any thread — the engine's `DslPool` invariant). Dropping
/// the handle closes the file.
pub struct KernelVdev(core::ptr::NonNull<core::ffi::c_void>);

impl core::fmt::Debug for KernelVdev {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("KernelVdev").field(&self.0.as_ptr()).finish()
    }
}

unsafe impl Send for KernelVdev {}
unsafe impl Sync for KernelVdev {}

impl Drop for KernelVdev {
    fn drop(&mut self) {
        unsafe { oxidefs_vdev_close(self.0.as_ptr()) };
    }
}

impl BlockIo for KernelVdev {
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

// ─────────────────────────────────────────────────────────────────────
// OxidefsKernelBackend — the module's `PoolBackend`
// ─────────────────────────────────────────────────────────────────────

/// The module's `PoolBackend`: pool create/open over vdev *files* in the
/// `vdev_root` directory (see the module parameter in `backend.c`).
pub struct OxidefsKernelBackend {
    /// The `vdev_root` module parameter (read once at module init).
    root: String,
}

impl core::fmt::Debug for OxidefsKernelBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OxidefsKernelBackend")
            .field("root", &self.root)
            .finish()
    }
}

impl OxidefsKernelBackend {
    /// Build the backend, reading the `vdev_root` module parameter through
    /// the stable C accessor (an empty parameter yields an empty `root`,
    /// which makes a pool create fail with `Io` until one is supplied).
    #[must_use]
    pub fn new() -> Self {
        let root = unsafe {
            let p = oxidefs_vdev_root_path();
            if p.is_null() {
                String::new()
            } else {
                core::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        Self { root }
    }
}

fn non_null(file: *mut core::ffi::c_void) -> OxideResult<core::ptr::NonNull<core::ffi::c_void>> {
    core::ptr::NonNull::new(file).ok_or(EngineError::Io)
}

impl PoolBackend for OxidefsKernelBackend {
    fn create_pool(&self, name: &str, vdev_spec: &Nvlist, txg: Txg) -> OxideResult<DslPool> {
        // The vdev path: the explicit `path` key wins, else `{root}/{pool}.vdev`.
        let path = match vdev_spec.get_string("path") {
            Some(p) => p.to_string(),
            None => {
                // No `vdev_root` and no explicit path: fail early (the
                // documented contract). Proceeding would open `/{pool}.vdev`
                // on the host rootfs and run the full engine create path —
                // whose label-init frame (768 KiB) exceeds the kernel
                // 16 KiB task stack and would oops.
                if self.root.is_empty() {
                    return Err(EngineError::Io);
                }
                format!("{}/{}.vdev", self.root, name)
            }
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

        let io = KernelVdev(file);
        let exec = DslExecutor::new(BlockIoExecutor::new(Box::new(io)));
        DslPool::create(
            name,
            vdev_size,
            ArcCache::new(1 << 20),
            exec,
            entropy_arc(SplitMixEntropy::default()),
            txg,
        )
    }

    fn open_pool(&self, name: &str, vdev_spec: &Nvlist, txg: Txg) -> OxideResult<DslPool> {
        let path = match vdev_spec.get_string("path") {
            Some(p) => p.to_string(),
            None => {
                // Same early-fail contract as `create_pool` (see there).
                if self.root.is_empty() {
                    return Err(EngineError::Io);
                }
                format!("{}/{}.vdev", self.root, name)
            }
        };

        let file = unsafe { oxidefs_vdev_open(path.as_ptr() as *const core::ffi::c_char, 0) };
        let file = non_null(file)?;

        let io = KernelVdev(file);
        let exec = DslExecutor::new(BlockIoExecutor::new(Box::new(io)));
        DslPool::open(
            name,
            ArcCache::new(1 << 20),
            exec,
            txg,
            entropy_arc(SplitMixEntropy::default()),
        )
    }
}
