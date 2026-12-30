// SPDX-License-Identifier: GPL-2.0

//! M2 platform backend: the `PoolBackend` implementation for the kernel
//! module (`44_PLAN_KMOD_ENGINE.md` §2.2).
//!
//! Three types, all thin over the C shim in `backend.c`:
//!
//! - [`KernelVdev`] — a `BlockIo` over an opaque C-shim vdev file handle
//!   (`filp_open` / `kernel_read` / `kernel_write` / `vfs_fsync` / `fput`).
//!   The handle is a raw pointer; dropping the `KernelVdev` closes the
//!   file. `Send + Sync` because the kernel file is reference-counted and
//!   the engine may use a pool from any thread (the engine invariant is a
//!   `Send + Sync` `Spa`).
//! - [`OxidefsKernelBackend`] — the `PoolBackend`: `create_pool` opens the
//!   vdev (creating + extending it), `open_pool` opens it, and `probe_pool`
//!   label-scans it — all over `Spa::create` / `Spa::import_opts` /
//!   `Spa::tryimport` (the `Spa` owns the labels + vdev tree + dataset
//!   layer `spa.dsl`, and is registered in the adapter's registry).
//! - [`oxidefs_kernel::linux::LinuxTime`] — the `TimeSource` the pool-level
//!   verbs that stamp on-disk timestamps (`Spa::export` labels, scrub
//!   start/end) read through `PoolBackend::time` (in-kernel: the
//!   `ktime_get_*_ns` shims in `ktime_shim.c`).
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
use oxidefs_kernel::linux::LinuxTime;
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
    /// The module's wall-clock / monotonic source (`ktime_get_*_ns`), the
    /// `TimeSource` the pool-level verbs stamp on-disk timestamps with.
    time: LinuxTime,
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
        Self {
            root,
            time: LinuxTime::new(),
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
        // Decode the multi-leg vdev spec (allocation-free, via the
        // BorrowedNvlist view — the box-panic fix; no owned Nvlist, no
        // String per field in the ioctl context). The spec carries:
        //   kind          : "single" | "mirror" | "raidz" | "draid"
        //   legcount      : number of legs
        //   path0..pathN-1: per-leg device paths
        //   size          : per-leg size (default 128 MiB)
        //   parity        : raidz parity (1..=3)
        //   draid_ndata, draid_nparity, draid_nspares, draid_ngroups
        // The view must outlive any `&str` we borrow from it, so keep it
        // alive to the end of the function.
        let view = match oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec) {
            Ok(v) => v,
            Err(_) => return Err(EngineError::InvalidArgument),
        };
        let kind = view
            .get_string("kind")
            .unwrap_or("single")
            .to_string();
        let legcount = view.get_u64("legcount").unwrap_or(1) as usize;
        if legcount == 0 {
            return Err(EngineError::InvalidArgument);
        }
        let vdev_size = view.get_u64("size").unwrap_or(128 << 20);
        let parity = view.get_u64("parity").unwrap_or(1) as u8;
        let d_ndata = view.get_u64("draid_ndata").unwrap_or(0) as u8;
        let d_nparity = view.get_u64("draid_nparity").unwrap_or(parity as u64) as u8;
        let d_nspares = view.get_u64("draid_nspares").unwrap_or(0) as u8;
        let d_ngroups = view.get_u64("draid_ngroups").unwrap_or(1) as u8;

        // Open each leg (create + truncate to vdev_size) and build the
        // `Vec<(path, kind, device, psize)>` leaf list the engine wants.
        let mut leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)> =
            Vec::with_capacity(legcount);
        for i in 0..legcount {
            // path0..pathN-1; a bare `path` key is honoured for the
            // single-leg case (backward compat with the old wire format).
            // `format!` is a bounded heap alloc (one small String per leg);
            // safe in the ioctl's normal process context (not fault/atomic).
            let key = format!("path{i}");
            let path = view
                .get_string(key.as_str())
                .or_else(|| view.get_string("path"))
                .map(|p| p.to_string())
                .or_else(|| {
                    // No explicit path: derive `{root}/{pool}.vdev{i}`
                    // (single-leg → no suffix, the legacy form).
                    if self.root.is_empty() {
                        None
                    } else if i == 0 && legcount == 1 {
                        Some(format!("{}/{}.vdev", self.root, name))
                    } else {
                        Some(format!("{}/{}.vdev{i}", self.root, name))
                    }
                })
                .ok_or(EngineError::InvalidArgument)?;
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
            leaves.push((path, VdevKind::File, dev, vdev_size));
        }

        // G-7 (add-on vdev surface): the special (C `zpool create … special
        // <dev>`) and log (SLOG, C `zpool create … log <dev>`) tops. The
        // engine's `Spa::create_special` / `Spa::create_log` /
        // `Spa::create_special_log` build them as real allocating root
        // children (the same surfaces the fuse leg's `create_special_impl`
        // uses). The CLI already refuses special / log on raidz / draid (the
        // engine has no add-on-on-raidz surface), so the data kind here is
        // always single / mirror when an add-on is present.
        let special_path = view
            .get_string("special")
            .map(|p| p.to_string())
            .filter(|p| !p.is_empty());
        let log_path = view
            .get_string("log")
            .map(|p| p.to_string())
            .filter(|p| !p.is_empty());

        // Open an add-on leaf (create + truncate to vdev_size) — the same
        // `KernelVdev` shape as a data leg (a `VdevKind::File` leaf).
        let open_addon =
            |path: &str| -> Result<(String, VdevKind, Arc<dyn BlockIo>, u64), EngineError> {
                let cpath =
                    CString::new(path).map_err(|_| EngineError::InvalidArgument)?;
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
                Ok((path.to_string(), VdevKind::File, dev, vdev_size))
            };

        // The entropy source (Component 4): the deterministic
        // `SplitMixEntropy` fixture (C draws from `random_get_pseudo_bytes`;
        // the oracle masks the values).
        let entropy = entropy_arc(SplitMixEntropy::default());

        // G-7: special / log add-on tops (2-D dispatch).
        if special_path.is_some() || log_path.is_some() {
            if (kind == "raidz" || kind == "draid")
                && (special_path.is_some() || log_path.is_some())
            {
                // Defensive: the CLI refuses this; the engine has no
                // add-on-on-raidz surface.
                return Err(EngineError::NotSupported);
            }
            let special = if let Some(p) = special_path {
                Some(open_addon(p.as_str())?)
            } else {
                None
            };
            let log = if let Some(p) = log_path {
                Some(open_addon(p.as_str())?)
            } else {
                None
            };
            return match (special, log) {
                (Some(s), Some(l)) => {
                    Spa::create_special_log(name, leaves, s, l, &self.time, entropy)
                }
                (Some(s), None) => Spa::create_special(name, leaves, s, &self.time, entropy),
                (None, Some(l)) => Spa::create_log(name, leaves, l, &self.time, entropy),
                (None, None) => unreachable!(),
            };
        }

        // Dispatch on the vdev kind (the data-only path — no add-on tops).
        match kind.as_str() {
            "single" => Spa::create(name, leaves, &self.time, entropy),
            "mirror" => Spa::create(name, leaves, &self.time, entropy), // 1 leaf → single, ≥2 → mirror
            "raidz" => Spa::create_raidz(name, leaves, parity, &self.time, entropy),
            "draid" => {
                // The CLI derives `draid_ndata` from the leg count when not
                // given explicitly (C `zpool create draid`'s default).
                let ndata = if d_ndata == 0 {
                    (legcount as u8).saturating_sub(d_nparity).saturating_sub(d_nspares)
                } else {
                    d_ndata
                };
                Spa::create_draid(
                    name,
                    leaves,
                    ndata,
                    d_nparity,
                    d_nspares,
                    d_ngroups,
                    &self.time,
                    entropy,
                )
            }
            _ => Err(EngineError::InvalidArgument),
        }
    }

    fn open_pool(&self, name: &str, vdev_spec: &[u8], force: bool) -> OxideResult<Box<Spa>> {
        // Multi-leg import (G-6): the wire carries the same leg list as the
        // create / add paths — `legcount` + `path0..pathN-1` + `size` — and
        // the engine matches each leaf to its label by path (falling back to
        // the basename, `spa/build.rs` `build_node`). A single `path` key
        // (or an EMPTY spec) is the single-leg fallback: `{root}/{pool}.vdev`.
        let view = oxidefs_nvpair::BorrowedNvlist::parse(vdev_spec);
        let legcount = view
            .as_ref()
            .ok()
            .and_then(|v| v.get_u64("legcount"))
            .unwrap_or(1) as usize;
        if legcount == 0 {
            return Err(EngineError::InvalidArgument);
        }
        let vdev_size = view
            .as_ref()
            .ok()
            .and_then(|v| v.get_u64("size"))
            .unwrap_or(128 << 20);

        let mut leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::with_capacity(legcount);
        for i in 0..legcount {
            // `path{i}` per leg; a bare `path` key is honoured (single-leg
            // wire + backward compat); else `{root}/{pool}.vdev` (legacy).
            let key = format!("path{i}");
            let path = view
                .as_ref()
                .ok()
                .and_then(|v| v.get_string(key.as_str())
                    .or_else(|| v.get_string("path"))
                    .map(|p| p.to_string()))
                .unwrap_or_else(|| {
                    if self.root.is_empty() {
                        // No root + no explicit path: refuse early (a
                        // `/{pool}.vdev` on the host rootfs would run the
                        // full engine path against the wrong file).
                        String::new()
                    } else if i == 0 && legcount == 1 {
                        format!("{}/{}.vdev", self.root, name)
                    } else {
                        format!("{}/{}.vdev{i}", self.root, name)
                    }
                });
            if path.is_empty() {
                return Err(EngineError::InvalidArgument);
            }
            // Import opens an EXISTING leg — never create / truncate (C
            // `zpool import` refuses missing devices; `create: 0` below).
            let cpath = CString::new(path.as_str()).map_err(|_| EngineError::InvalidArgument)?;
            let file = unsafe { oxidefs_vdev_open(cpath.as_ptr(), 0) };
            let file = non_null(file)?;

            let io = KernelVdev(file);
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path, dev, vdev_size));
        }
        Spa::import_opts(
            leaves,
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

        // `filp_open` reads a NUL-terminated C string; a Rust `String` is not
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
        // `filp_open` reads a NUL-terminated C string; a Rust `String`/`&str`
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
