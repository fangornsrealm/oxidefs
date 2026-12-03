//! FreeBSD block I/O (vdev reads/writes).
//!
//! | Mode      | Mechanism                                              |
//! |-----------|--------------------------------------------------------|
//! | userspace | a **trait-shape stub**: `block_size()` returns 512; `read` / `write` / `flush` return `BlockIoError::Io`.  The real userspace backend is `crate::blockio::FileBlockIo` (the same `std::fs::File`-backed shim the Linux backend uses, `cfg(not(no_std))`). |
//! | in-kernel | the C-shim's `oxidefs_vdev_*` pair (declared in `super::ffi`) — the same C-shim ABI the Linux kmodule uses (`kernel/oxidefs-kmodule/backend.c`).  On FreeBSD the C-shim opens the vdev as a file (`open(path, O_RDWR)`) and routes to `read` / `write` / `fstat` / `fcntl(F_FULLFSYNC)` / `close`, exactly the path `module/zfs/vdev_file.c` uses. |
//!
//! C reference (ZFS):
//!
//! * `module/zfs/vdev_file.c` — the file-backed vdev:
//!
//!   ```c
//!   int
//!   file_open(vdev_t *vd)
//!   {
//!       ...
//!       f = open(vd->vdev_path, O_RDWR | O_DIRECT, 0644);
//!       ...
//!   }
//!   ```
//!
//! * `module/os/freebsd/zfs/vdev_geom.c` — the GEOM-backed vdev
//!   (`vdev_geom_attach` / `vdev_geom_read` / `vdev_geom_write` /
//!   `vdev_geom_bio_start`):
//!
//!   ```c
//!   static int
//!   vdev_geom_read(vdev_t *vd, zio_t *zio)
//!   {
//!       ...
//!       error = g_io_request(bio);   /* consumer-side: issue to GEOM */
//!       ...
//!   }
//!   ```
//!
//! The OxideFS Rust engine treats the vdev handle as an **opaque
//! pointer** and issues I/O through the C-shim's `oxidefs_vdev_read` /
//! `oxidefs_vdev_write` / `oxidefs_vdev_fsync` / `oxidefs_vdev_size` /
//! `oxidefs_vdev_close` — so the same `FreeBsdBlockIo` type works on
//! both `vdev_file` and `vdev_geom` (a GEOM vdev is exposed at
//! `/dev/da*` on FreeBSD, which the file shim opens like a file).

use crate::blockio::{BlockIo, BlockIoError};

/// A `BlockIo` for the FreeBSD backend.
///
/// `Send + Sync` (the kernel file is reference-counted; the engine may
/// touch a pool from any thread — the engine's `Spa` invariant).
///
/// ## Userspace
///
/// A trait-shape stub: `block_size()` is 512 (the historical sector
/// size, matching `FileBlockIo`'s default) and `read` / `write` /
/// `flush` return `BlockIoError::Io`.  The real userspace backend is
/// `crate::blockio::FileBlockIo` (a `std::fs::File`-backed shim shared
/// with the Linux backend); this type exists so the `freebsd` module
/// exposes a `BlockIo` of the right shape for the `KernelServices`
/// facade and the parity tests.
///
/// ## In-kernel
///
/// Wraps the C-shim's vdev file handle.  Construct with
/// [`FreeBsdBlockIo::with_handle`] from a handle returned by the
/// C-shim's `oxidefs_vdev_open` (see `super::ffi`).  `Drop` closes the
/// handle.
/// The `Send + Sync` bound on `BlockIo` (supertrait) and the
/// `Send + Sync` bound on `KernelServices` require this type to be
/// both.  The `handle` is a raw pointer that is **not** `Send` by
/// default; we assert `Send + Sync` because the C-shim's vdev handle
/// is a reference-counted kernel object (the C-shim guarantees this —
/// see `kernel/oxidefs-kmodule/backend.c` `oxidefs_vdev_open`, which
/// returns a `struct file *` held by reference).  The engine may use
/// a pool from any thread (the engine's `Spa` invariant), so sharing
/// the handle across threads is safe.
///
/// The `PhantomData<Weak<()>>` marker is the standard pattern for
/// "this type holds a shared, reference-counted handle" — it is
/// `Send + Sync` and does not add any data (zero-sized).
#[derive(Debug)]
pub struct FreeBsdBlockIo {
    /// The opaque vdev handle (NULL in the userspace stub).
    handle: *mut core::ffi::c_void,
    /// The device's block size in bytes (the C-shim's `O_DIRECT` /
    /// GEOM minimum I/O size — 512 on every supported FreeBSD arch;
    /// the GEOM layer can require 4096 for some media but the C-shim
    /// always exposes 512 as the engine-side minimum).
    block: usize,
    /// Marker: the handle is a shared, reference-counted kernel object.
    /// `Weak<()>` is `Send + Sync` and zero-sized (no runtime cost).
    _shared: core::marker::PhantomData<crate::sync::Weak<()>>,
}

// SAFETY: the handle is a shared, reference-counted kernel object (see
// the type-level docs).  Sharing across threads is the engine's
// `Spa` invariant.
unsafe impl Send for FreeBsdBlockIo {}
unsafe impl Sync for FreeBsdBlockIo {}

impl FreeBsdBlockIo {
    /// Create a new `FreeBsdBlockIo` with a 512-byte block size and a
    /// NULL handle.
    ///
    /// In userspace this is the trait-shape stub (all I/O methods
    /// return `BlockIoError::Io`).  In-kernel it is the "not yet
    /// opened" state (use `with_handle` to wrap a live vdev).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            handle: core::ptr::null_mut(),
            block: 512,
            _shared: core::marker::PhantomData,
        }
    }

    /// Create a `FreeBsdBlockIo` wrapping an already-opened vdev handle
    /// (the C-shim's `oxidefs_vdev_open` return value).
    ///
    /// Only meaningful in the `no_std` build — in userspace the handle
    /// is ignored (the trait-shape stub path).
    ///
    /// # Safety
    ///
    /// `handle` must be a live, non-NULL handle returned by
    /// `oxidefs_vdev_open` that has not been `oxidefs_vdev_close`d.
    pub const unsafe fn with_handle(handle: *mut core::ffi::c_void, block: usize) -> Self {
        Self {
            handle,
            block,
            _shared: core::marker::PhantomData,
        }
    }

    /// The underlying vdev handle (NULL when not opened).
    ///
    /// Useful for the engine to share the handle with other backends
    /// (e.g. the C-shim's `oxidefs_vdev_size` for probe paths).
    #[must_use]
    pub const fn handle(&self) -> *mut core::ffi::c_void {
        self.handle
    }
}

impl BlockIo for FreeBsdBlockIo {
    fn block_size(&self) -> usize {
        self.block
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        #[cfg(feature = "no_std")]
        {
            if self.handle.is_null() {
                return Err(BlockIoError::Io);
            }
            let mut pos = offset as i64;
            // SAFETY: `handle` is a live C-shim file handle; `buf` is a
            // valid, in-bounds region; the C-shim honors `len` and
            // advances `*pos` by the bytes read (or sets it to -1 on
            // error).
            let n = unsafe {
                super::ffi::oxidefs_vdev_read(self.handle, buf.as_mut_ptr(), buf.len(), &mut pos)
            };
            if n < 0 {
                return Err(BlockIoError::Io);
            }
            if n as usize != buf.len() {
                return Err(BlockIoError::OutOfRange);
            }
            Ok(())
        }
        #[cfg(not(feature = "no_std"))]
        {
            let _ = (offset, buf);
            Err(BlockIoError::Io)
        }
    }

    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        #[cfg(feature = "no_std")]
        {
            if self.handle.is_null() {
                return Err(BlockIoError::Io);
            }
            let mut pos = offset as i64;
            // SAFETY: as in `read`.
            let n = unsafe {
                super::ffi::oxidefs_vdev_write(self.handle, buf.as_ptr(), buf.len(), &mut pos)
            };
            if n < 0 {
                return Err(BlockIoError::Io);
            }
            if n as usize != buf.len() {
                return Err(BlockIoError::Io);
            }
            Ok(())
        }
        #[cfg(not(feature = "no_std"))]
        {
            let _ = (offset, buf);
            Err(BlockIoError::Io)
        }
    }

    fn flush(&self) -> Result<(), BlockIoError> {
        #[cfg(feature = "no_std")]
        {
            if self.handle.is_null() {
                return Err(BlockIoError::Io);
            }
            // SAFETY: `handle` is a live C-shim file handle; the C-shim
            // performs `fcntl(F_FULLFSYNC)` (FreeBSD) or `vfs_fsync`
            // (Linux) and returns 0 on success, a negative errno on
            // failure.
            let r = unsafe { super::ffi::oxidefs_vdev_fsync(self.handle) };
            if r != 0 {
                return Err(BlockIoError::Io);
            }
            Ok(())
        }
        #[cfg(not(feature = "no_std"))]
        {
            Err(BlockIoError::Io)
        }
    }
}

/// Close the vdev handle (in-kernel only; no-op in userspace).
///
/// Called by the engine when a pool is destroyed.
impl FreeBsdBlockIo {
    /// Close the underlying vdev (in-kernel).
    ///
    /// # Safety
    ///
    /// In userspace this is a no-op.  In-kernel, the caller must
    /// guarantee no other `FreeBsdBlockIo` is using the same handle
    /// and that no `read` / `write` / `flush` is in flight.
    pub unsafe fn close_handle(&mut self) {
        #[cfg(feature = "no_std")]
        {
            if !self.handle.is_null() {
                // SAFETY: the caller's contract (see above).
                unsafe {
                    super::ffi::oxidefs_vdev_close(self.handle);
                }
                self.handle = core::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_size_is_at_least_512() {
        let io = FreeBsdBlockIo::new();
        assert!(io.block_size() >= 512);
    }

    #[test]
    fn null_handle_reports_io_error() {
        let io = FreeBsdBlockIo::new();
        let mut buf = [0u8; 512];
        assert_eq!(io.read(0, &mut buf), Err(BlockIoError::Io));
        assert_eq!(io.write(0, &buf), Err(BlockIoError::Io));
        assert_eq!(io.flush(), Err(BlockIoError::Io));
    }

    #[test]
    fn object_safe() {
        fn take(_: &dyn BlockIo) {}
        let io = FreeBsdBlockIo::new();
        take(&io);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<FreeBsdBlockIo>();
        assert_sync::<FreeBsdBlockIo>();
        assert_send::<dyn BlockIo>();
        assert_sync::<dyn BlockIo>();
    }
}
