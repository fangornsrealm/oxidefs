//! Linux block I/O (vdev reads/writes).
//!
//! | Mode      | Mechanism                                              |
//! |-----------|--------------------------------------------------------|
//! | userspace | a **trait-shape stub**: `block_size()` returns 512; `read` / `write` / `flush` return `BlockIoError::Io`.  The real userspace backend is `crate::blockio::FileBlockIo` (the same `std::fs::File`-backed shim shared with the FreeBSD backend). |
//! | in-kernel | the C-shim's `oxidefs_vdev_*` pair (declared in `super::ffi`) — the same C-shim ABI as the existing kmodule (`kernel/oxidefs-kmodule/backend.c`).  The C-shim opens the vdev as a file (`filp_open`) and routes to `kernel_read` / `kernel_write` / `vfs_fsync` / `i_size_read` / `fput`. |
//!
//! C reference (ZFS):
//!
//! * `module/zfs/vdev_file.c` — the file-backed vdev (`file_open` /
//!   `file_read` / `file_write` / `file_close` / `file_fsync`).
//! * `module/zfs/vdev_disk.c` — the disk-backed vdev (direct block I/O via
//!   `blkdev_issue_read` / `blkdev_issue_write` / `blkdev_issue_flush`).
//!
//! The OxideFS Rust engine treats the vdev handle as an **opaque
//! pointer** and issues I/O through the C-shim's `oxidefs_vdev_read` /
//! `oxidefs_vdev_write` / `oxidefs_vdev_fsync` / `oxidefs_vdev_size` /
//! `oxidefs_vdev_close` — so the same `LinuxBlockIo` type works on both
//! `vdev_file` and `vdev_disk`.

use crate::blockio::{BlockIo, BlockIoError};

/// A `BlockIo` for the Linux backend.
///
/// `Send + Sync` (the kernel file is reference-counted; the engine may
/// touch a pool from any thread — the engine's `Spa` invariant).
///
/// ## Userspace
///
/// A trait-shape stub: `block_size()` is 512 and `read` / `write` /
/// `flush` return `BlockIoError::Io`.  The real userspace backend is
/// `crate::blockio::FileBlockIo`; this type exists so the `linux` module
/// exposes a `BlockIo` of the right shape for the `KernelServices`
/// facade and the parity tests.
///
/// ## In-kernel
///
/// Wraps the C-shim's vdev file handle.  Construct with
/// [`LinuxBlockIo::with_handle`] from a handle returned by the C-shim's
/// `oxidefs_vdev_open` (see `super::ffi`).
#[derive(Debug)]
pub struct LinuxBlockIo {
    /// The opaque vdev handle (NULL in the userspace stub).
    handle: *mut core::ffi::c_void,
    /// The device's block size in bytes (512 on every supported Linux
    /// arch; the block layer can require 4096 for some media but the
    /// C-shim always exposes 512 as the engine-side minimum).
    block: usize,
    /// Marker: the handle is a shared, reference-counted kernel object.
    /// `Weak<()>` is `Send + Sync` and zero-sized (no runtime cost).
    _shared: core::marker::PhantomData<crate::sync::Weak<()>>,
}

// SAFETY: the handle is a shared, reference-counted kernel object (see
// the type-level docs).  Sharing across threads is the engine's
// `Spa` invariant.
unsafe impl Send for LinuxBlockIo {}
unsafe impl Sync for LinuxBlockIo {}

impl LinuxBlockIo {
    /// Create a new `LinuxBlockIo` with a 512-byte block size and a
    /// NULL handle (the userspace trait-shape stub, or the in-kernel
    /// "not yet opened" state).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            handle: core::ptr::null_mut(),
            block: 512,
            _shared: core::marker::PhantomData,
        }
    }

    /// Create a `LinuxBlockIo` wrapping an already-opened vdev handle
    /// (the C-shim's `oxidefs_vdev_open` return value).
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
    #[must_use]
    pub const fn handle(&self) -> *mut core::ffi::c_void {
        self.handle
    }
}

impl BlockIo for LinuxBlockIo {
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
            // advances `*pos` by the bytes read.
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
            // performs `vfs_fsync` and returns 0 on success, a negative
            // errno on failure.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_size_is_at_least_512() {
        let io = LinuxBlockIo::new();
        assert!(io.block_size() >= 512);
    }

    #[test]
    fn null_handle_reports_io_error() {
        let io = LinuxBlockIo::new();
        let mut buf = [0u8; 512];
        assert_eq!(io.read(0, &mut buf), Err(BlockIoError::Io));
        assert_eq!(io.write(0, &buf), Err(BlockIoError::Io));
        assert_eq!(io.flush(), Err(BlockIoError::Io));
    }

    #[test]
    fn object_safe() {
        fn take(_: &dyn BlockIo) {}
        let io = LinuxBlockIo::new();
        take(&io);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<LinuxBlockIo>();
        assert_sync::<LinuxBlockIo>();
        assert_send::<dyn BlockIo>();
        assert_sync::<dyn BlockIo>();
    }
}
