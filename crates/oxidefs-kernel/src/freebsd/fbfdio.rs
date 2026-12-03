//! FreeBSD fd I/O (send/receive streaming path).
//!
//! | Mode      | Mechanism                                              |
//! |-----------|--------------------------------------------------------|
//! | userspace | the `FdIo` trait's shape — the concrete backend is `crate::fdio::RawFdIo` (POSIX `read(2)`/`write(2)`, shared with the Linux backend) |
//! | in-kernel | the C-shim's `vfs_read` / `vfs_write` pair (FreeBSD kernel; the C reference is `ddi_copyin` / `ddi_copyout` in SPL `spl_misc.c`, which route to `copyin` / `copyout`) |
//!
//! C reference (ZFS):
//!
//! * `module/os/freebsd/spl/spl_misc.c`:
//!
//!   ```c
//!   int
//!   ddi_copyin(const void *from, void *to, size_t len, int flags)
//!   {
//!       if (flags & FKIOCTL) {
//!           memcpy(to, from, len);
//!           return (0);
//!       }
//!       return (copyin(from, to, len));
//!   }
//!
//!   int
//!   ddi_copyout(const void *from, void *to, size_t len, int flags)
//!   {
//!       if (flags & FKIOCTL) {
//!           memcpy(to, from, len);
//!           return (0);
//!       }
//!       return (copyout(from, to, len));
//!   }
//!   ```
//!
//! * `module/zfs/zfs_ioctl.c` — the ioctl dispatcher that calls
//!   `ddi_copyin` / `ddi_copyout` for `ZFS_IOC_CREATE` /
//!   `ZFS_IOC_DESTROY` / `ZFS_IOC_RECV` / `ZFS_IOC_SEND` etc.
//!
//! The Rust engine's `ZFS_IOC_SEND` / `ZFS_IOC_RECV` streaming path
//! uses `FdIo::read` / `FdIo::write` with the opaque `fd` handle; in
//! the kernel build the C-shim's `vfs_read` / `vfs_write` is the
//! FreeBSD equivalent of the Linux `kernel_read` / `kernel_write`
//! (see `kernel/oxidefs-kmodule/backend.c`).

use crate::fdio::{FdIo, FdIoError};

/// A `FdIo` for the FreeBSD backend.
///
/// * **Userspace** — a trait-shape stub: `read` / `write` return
///   `FdIoError::InvalidFd`.  The real userspace backend is
///   `crate::fdio::RawFdIo` (POSIX `read(2)`/`write(2)`, shared with
///   the Linux backend); this type exists so the `freebsd` module
///   exposes a `FdIo` of the right shape for the `KernelServices`
///   facade and the parity tests.
/// * **In-kernel** — wraps the C-shim's `vfs_read` / `vfs_write` pair.
///   The `fd` argument of every `read` / `write` call **is** a FreeBSD
///   kernel `struct file *` (as a `u64`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FreeBsdFdIo;

impl FdIo for FreeBsdFdIo {
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        #[cfg(feature = "no_std")]
        {
            // C-shim FFI: `oxidefs_vdev_read` expects a non-null `pos`
            // pointer (it passes it to `kernel_read`, which advances it).
            // For the streaming path (ZFS_IOC_RECV) the file's current
            // position is the source of truth — seed `pos` with 0, the
            // standard "read from the current position" convention.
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
        let io = FreeBsdFdIo;
        let mut buf = [0u8; 16];
        assert_eq!(io.read(0, &mut buf), Err(FdIoError::InvalidFd));
        assert_eq!(io.write(0, &buf), Err(FdIoError::InvalidFd));
    }

    #[test]
    fn object_safe() {
        fn take(_: &dyn FdIo) {}
        let io = FreeBsdFdIo;
        take(&io);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<FreeBsdFdIo>();
        assert_sync::<FreeBsdFdIo>();
        assert_send::<dyn FdIo>();
        assert_sync::<dyn FdIo>();
    }
}
