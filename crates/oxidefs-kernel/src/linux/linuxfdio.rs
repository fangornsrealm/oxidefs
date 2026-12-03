//! Linux fd I/O (send/receive streaming path).
//!
//! | Mode      | Mechanism                                              |
//! |-----------|--------------------------------------------------------|
//! | userspace | a **trait-shape stub**: `read` / `write` return `FdIoError::InvalidFd`.  The real userspace backend is `crate::fdio::RawFdIo` (POSIX `read(2)`/`write(2)`). |
//! | in-kernel | the C-shim's `oxidefs_vdev_read` / `oxidefs_vdev_write` pair (the `vfs_read` / `vfs_write` path for the streaming path; the C reference is `ddi_copyin` / `ddi_copyout` in SPL `spl_misc.c`). |
//!
//! C reference (ZFS):
//!
//! * `module/os/linux/spl/spl_misc.c`:
//!
//!   ```c
//!   int
//!   ddi_copyin(const void *from, void *to, size_t len, int flags)
//!   {
//!       ...
//!       return (copy_from_user(to, from, len));
//!   }
//!   ```
//!
//! * `module/zfs/zfs_ioctl.c` — the ioctl dispatcher that calls
//!   `ddi_copyin` / `ddi_copyout` for `ZFS_IOC_RECV` / `ZFS_IOC_SEND`.
//!
//! The Rust engine's `ZFS_IOC_SEND` / `ZFS_IOC_RECV` streaming path
//! uses `FdIo::read` / `FdIo::write` with the opaque `fd` handle; in
//! the kernel build the C-shim's `vfs_read` / `vfs_write` is the
//! equivalent of the FreeBSD `ddi_copyin` / `ddi_copyout`.

use crate::fdio::{FdIo, FdIoError};

/// A `FdIo` for the Linux backend.
///
/// * **Userspace** — a trait-shape stub: `read` / `write` return
///   `FdIoError::InvalidFd`.  The real userspace backend is
///   `crate::fdio::RawFdIo` (POSIX `read(2)`/`write(2)`); this type
///   exists so the `linux` module exposes a `FdIo` of the right shape
///   for the `KernelServices` facade and the parity tests.
/// * **In-kernel** — wraps the C-shim's `vfs_read` / `vfs_write` pair.
///   The `fd` argument of every `read` / `write` call **is** a Linux
///   kernel `struct file *` (as a `u64`).
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxFdIo;

impl FdIo for LinuxFdIo {
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        #[cfg(feature = "no_std")]
        {
            let file = fd as *mut core::ffi::c_void;
            if file.is_null() {
                return Err(FdIoError::InvalidFd);
            }
            let mut pos: i64 = 0;
            // SAFETY: `file` is a valid `struct file *` (the C-shim
            // guarantees it); `buf` is a valid, in-bounds region; `pos`
            // is a live stack variable the C-shim advances.
            let n = unsafe {
                super::ffi::oxidefs_vdev_read(file, buf.as_mut_ptr(), buf.len(), &mut pos)
            };
            if n < 0 {
                return Err(FdIoError::Io);
            }
            Ok(n as usize)
        }
        #[cfg(not(feature = "no_std"))]
        {
            let _ = (fd, buf);
            Err(FdIoError::InvalidFd)
        }
    }

    fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        #[cfg(feature = "no_std")]
        {
            let file = fd as *mut core::ffi::c_void;
            if file.is_null() {
                return Err(FdIoError::InvalidFd);
            }
            let mut pos: i64 = 0;
            // SAFETY: as in `read`.
            let n = unsafe {
                super::ffi::oxidefs_vdev_write(file, buf.as_ptr(), buf.len(), &mut pos)
            };
            if n < 0 {
                return Err(FdIoError::Io);
            }
            Ok(n as usize)
        }
        #[cfg(not(feature = "no_std"))]
        {
            let _ = (fd, buf);
            Err(FdIoError::InvalidFd)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_fd_in_userspace() {
        let io = LinuxFdIo;
        let mut buf = [0u8; 16];
        assert_eq!(io.read(0, &mut buf), Err(FdIoError::InvalidFd));
        assert_eq!(io.write(0, &buf), Err(FdIoError::InvalidFd));
    }

    #[test]
    fn object_safe() {
        fn take(_: &dyn FdIo) {}
        let io = LinuxFdIo;
        take(&io);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<LinuxFdIo>();
        assert_sync::<LinuxFdIo>();
        assert_send::<dyn FdIo>();
        assert_sync::<dyn FdIo>();
    }
}
