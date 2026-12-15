// SPDX-License-Identifier: GPL-2.0

//! M2 platform backend: the `PoolBackend` implementation for the kernel
//! module (`44_PLAN_KMOD_ENGINE.md` §2.2).
//!
//! Three types, all thin over the C shim in `backend.c`:
//!
//! - [`KernelVdev`] — a `BlockIo` over an opaque C-shim vdev file handle
//!   (`oxidefs_vdev_open` / `_read` / `_write` / `_fsync` / `_close` — the FreeBSD vnode/vfs path `falloc_noinstall` + `vn_open_cred` + `fo_read` / `fo_write` + `VOP_FSYNC` + `fo_close`).
//!   The handle is a raw pointer; dropping the `KernelVdev` closes the
//!   file. `Send + Sync` because the kernel file is reference-counted and
//!   the engine may use a pool from any thread (the engine invariant is a
//!   `Send + Sync` `Spa`).
//! - [`OxidefsKernelBackend`] — the `PoolBackend`: `create_pool` opens the
//!   vdev (creating + extending it), `open_pool` opens it, and `probe_pool`
//!   label-scans it — all over `Spa::create` / `Spa::import_opts` /
//!   `Spa::tryimport` (the `Spa` owns the labels + vdev tree + dataset
//!   layer `spa.dsl`, and is registered in the adapter's registry).
//! - [`oxidefs_kernel::freebsd::FreeBsdTime`] — the `TimeSource` the pool-level
//!   verbs that stamp on-disk timestamps (`Spa::export` labels, scrub
//!   start/end) read through `PoolBackend::time` (in-kernel: the
//!   `nanouptime/getnanotime (C shims in oxidefs_backend.c)`).
//!
//! The vdev path is `{root}/{pool}.vdev`, where `root` is the `vdev_root`
//! module parameter (read once at module init, through the stable
//! `oxidefs_vdev_root_path` accessor); a create/import nvlist with an
//! explicit `path` string key overrides it (mirroring the host test
//! backend and the C reference's `path` handling). `probe_pool` has no
//! pool name, so its nvlist must carry an explicit `path`.

use alloc::boxed::Box;
use alloc::ffi::CString;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error as EngineError, OxideResult};
use oxidefs_kernel::blockio::{BlockIo, BlockIoError};
use oxidefs_kernel::freebsd::FreeBsdTime;
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::time::TimeSource;
use oxidefs_kernel::{entropy_arc, SplitMixEntropy};
use oxidefs_kmod_adapter::dispatch::PoolBackend;
use oxidefs_kmod_adapter::{Nvlist, Spa};
use oxidefs_zfs::vdev::VdevKind;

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
    fn oxidefs_vdev_size(file: *mut core::ffi::c_void) -> i64;
    fn oxidefs_vdev_close(file: *mut core::ffi::c_void);
    fn oxidefs_vdev_root_path() -> *const core::ffi::c_char;
}

/// The `vdev_root` (pool create / open path prefix) source. In the
/// kernel build this is the C-shim accessor (the `SYSCTL`'d static in
/// `oxidefs_cdev.c`); in the std test build there is no C-shim, so the
/// `root` is empty (a pool create without an explicit `path` key
/// fails with `Io` — the documented contract, exercised by the tests
/// as the "empty root + no path → `Io`" case).
#[cfg(kernel)]
fn vdev_root() -> String {
    unsafe {
        let p = oxidefs_vdev_root_path();
        if p.is_null() {
            String::new()
        } else {
            core::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

#[cfg(not(kernel))]
fn vdev_root() -> String {
    String::new()
}

// ─────────────────────────────────────────────────────────────────────
// KernelVdev — `BlockIo` over a C-shim file handle
// ─────────────────────────────────────────────────────────────────────

/// A `BlockIo` over an opaque C-shim vdev file handle (the `struct file`
/// returned by `oxidefs_vdev_open`).
///
/// `Send + Sync` (a kernel file is reference-counted; the engine may touch
/// a pool from any thread — the engine's `Spa` invariant). Dropping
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
    /// The module's wall-clock / monotonic source (`nanouptime` / `getnanotime`), the
    /// `TimeSource` the pool-level verbs stamp on-disk timestamps with.
    time: FreeBsdTime,
}

impl core::fmt::Debug for OxidefsKernelBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OxidefsKernelBackend")
            .field("root", &self.root)
            .field("time", &self.time)
            .finish()
    }
}

impl OxidefsKernelBackend {
    /// Build the backend, reading the `vdev_root` through the platform
    /// source (the C-shim `SYSCTL` in the kernel build; an empty string
    /// in the std test build — which makes a pool create without an
    /// explicit `path` key fail with `Io`, the documented contract).
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: vdev_root(),
            time: FreeBsdTime::new(),
        }
    }
}

fn non_null(file: *mut core::ffi::c_void) -> OxideResult<core::ptr::NonNull<core::ffi::c_void>> {
    core::ptr::NonNull::new(file).ok_or(EngineError::Io)
}

/// Resolve the vdev path for a named pool: an explicit `path` key in the
/// nvlist wins, else `{root}/{pool}.vdev` (an empty `root` and no explicit
/// path fail early — the documented contract; proceeding would open
/// `/{pool}.vdev` on the host rootfs and run the full engine path, whose
/// deep frames exceed the kernel 16 KiB task stack and would oops).
fn vdev_path(root: &str, name: Option<&str>, vdev_spec: &[u8]) -> OxideResult<String> {
    // Decode the `path` key allocation-free (via the BorrowedNvlist view) —
    // the box-panic fix (no owned Nvlist, no String per field in the ioctl
    // fault/atomic context). `get_string` is allocation-free (a `&str` view).
    // An EMPTY `vdev_spec` (zc_nvlist_src_size == 0, the "no input" state)
    // means "no path key" → use the default (`{root}/{name}.vdev`).
    // The view must outlive the `&str` (bind the parsed nvlist to a `Result`
    // that lives to the end of the function).
    let view = oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec);
    let path = view.as_ref().ok().and_then(|v| v.get_string("path"));
    match path {
        Some(p) => Ok(p.to_string()),
        None => {
            let name = name.ok_or(EngineError::InvalidArgument)?;
            if root.is_empty() {
                return Err(EngineError::Io);
            }
            Ok(format!("{}/{}.vdev", root, name))
        }
    }
}

impl PoolBackend for OxidefsKernelBackend {
    fn create_pool(&self, name: &str, vdev_spec: &[u8]) -> OxideResult<Box<Spa>> {
        let path = vdev_path(&self.root, Some(name), vdev_spec)?;
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field). `get_u64` is
        // allocation-free (a scalar read).
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field). An EMPTY
        // vdev_spec (no input) → the default (128M).
        let size = match oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec) {
            Ok(view) => view.get_u64("size"),
            Err(_) => None,
        };
        let vdev_size = size.unwrap_or(128 << 20);

        // `oxidefs_vdev_open` → `oxidefs_vdev_open` reads a NUL-terminated C string
        // from kernel memory. A Rust `String` is *not* NUL-terminated, so pass
        // a `CString` (bytes + trailing NUL) and keep it alive across the call.
        let cpath = CString::new(path.as_str()).map_err(|_| EngineError::InvalidArgument)?;
        let file = unsafe { oxidefs_vdev_open(cpath.as_ptr(), 1) };
        let file = non_null(file)?;
        unsafe {
            if oxidefs_vdev_truncate(file.as_ptr(), vdev_size as i64) < 0 {
                oxidefs_vdev_close(file.as_ptr());
                return Err(EngineError::Io);
            }
        }

        let io = KernelVdev(file);
        let dev = Arc::from_concrete(Arc::new(io));
        let leaves = vec![(path, VdevKind::File, dev, vdev_size)];
        // The entropy source (Component 4): the deterministic
        // `SplitMixEntropy` fixture (C draws from `random_get_pseudo_bytes`;
        // the oracle masks the values).
        Spa::create(
            name,
            leaves,
            &self.time,
            entropy_arc(SplitMixEntropy::default()),
        )
    }

    fn open_pool(&self, name: &str, vdev_spec: &[u8], force: bool) -> OxideResult<Box<Spa>> {
        let path = vdev_path(&self.root, Some(name), vdev_spec)?;
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field).
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field). An EMPTY
        // vdev_spec (no input) → the default (128M).
        let size = match oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec) {
            Ok(view) => view.get_u64("size"),
            Err(_) => None,
        };
        let vdev_size = size.unwrap_or(128 << 20);

        // `oxidefs_vdev_open` reads a NUL-terminated C string; a Rust `String` is not
        // NUL-terminated, so hand it a `CString` kept alive across the call.
        let cpath = CString::new(path.as_str()).map_err(|_| EngineError::InvalidArgument)?;
        let file = unsafe { oxidefs_vdev_open(cpath.as_ptr(), 0) };
        let file = non_null(file)?;

        let io = KernelVdev(file);
        let dev = Arc::from_concrete(Arc::new(io));
        Spa::import_opts(
            vec![(path, dev, vdev_size)],
            None,
            None,
            force,
            entropy_arc(SplitMixEntropy::default()),
        )
    }

    fn probe_pool(&self, vdev_spec: &[u8]) -> OxideResult<Vec<Nvlist>> {
        // A probe has no pool name: the nvlist must name the vdev explicitly
        // (`{root}/{pool}.vdev` has no name to derive it from).
        let path = vdev_path(&self.root, None, vdev_spec)?;
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field).
        // Decode `size` allocation-free (via the BorrowedNvlist view) — the
        // box-panic fix (no owned Nvlist, no String per field). An EMPTY
        // vdev_spec (no input) → the default (128M).
        let size = match oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec) {
            Ok(view) => view.get_u64("size"),
            Err(_) => None,
        };
        let vdev_size = size.unwrap_or(128 << 20);

        // `oxidefs_vdev_open` reads a NUL-terminated C string; a Rust `String` is not
        // NUL-terminated, so hand it a `CString` kept alive across the call.
        let cpath = CString::new(path.as_str()).map_err(|_| EngineError::InvalidArgument)?;
        let file = unsafe { oxidefs_vdev_open(cpath.as_ptr(), 0) };
        let file = non_null(file)?;

        let io = KernelVdev(file);
        let dev = Arc::from_concrete(Arc::new(io));
        Spa::tryimport(vec![(path, dev, vdev_size)])
    }

    fn open_vdev(&self, path: &str) -> OxideResult<(Arc<dyn BlockIo>, u64)> {
        // C `vdev_file_open` (add / attach leg): the file must already
        // exist (C never creates on add) and is opened without
        // truncation — a leg that already carries a pool label keeps it
        // (the engine's in-use check reads it back); the size is the
        // file's actual size (C reads it from the file, `fstat`).
        // `oxidefs_vdev_open` reads a NUL-terminated C string; a Rust `String`/`&str`
        // is not NUL-terminated, so hand it a `CString` kept alive across call.
        let cpath = CString::new(path).map_err(|_| EngineError::InvalidArgument)?;
        let file = unsafe { oxidefs_vdev_open(cpath.as_ptr(), 0) };
        let file = non_null(file).map_err(|_| EngineError::NotFound)?;
        let size = unsafe { oxidefs_vdev_size(file.as_ptr()) };
        if size <= 0 {
            unsafe { oxidefs_vdev_close(file.as_ptr()) };
            return Err(EngineError::NotFound);
        }
        Ok((Arc::from_concrete(Arc::new(KernelVdev(file))), size as u64))
    }

    fn time(&self) -> &dyn TimeSource {
        &self.time
    }
}
