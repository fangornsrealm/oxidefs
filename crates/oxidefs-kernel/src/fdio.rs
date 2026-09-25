//! File-descriptor I/O (the `ZFS_IOC_SEND` / `RECV` streaming path).
//!
//! Send/receive transfer a data stream to a **user file descriptor**: in
//! kernel the engine calls `vfs_write`/`vfs_read`, in userspace the FUSE
//! bridge calls `write(2)`/`read(2)`.  This trait isolates that
//! difference so the same streaming code (`oxidefs-safe`, the future K2+
//! engine) runs on both sides.
//!
//! ## Design notes
//!
//! * `fd` is an opaque `u64` handle: a kernel `struct file *` address, a
//!   POSIX descriptor, or a test id.  Backends interpret it; callers
//!   never do.
//! * Errors are a small, `no_std`-clean enum (`FdIoError`) with
//!   retry/cancel semantics the engine can branch on (e.g. `Canceled` →
//!   abort send; `WouldBlock` → park and retry).
//! * The trait is **object-safe** (`dyn FdIo`) so it can be stored in
//!   the [`crate::backend::KernelServices`] facade.
//! * `read_exact` / `write_all` loop over the primitive `read` /
//!   `write` and have default implementations.

use core::fmt;

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from file-descriptor I/O operations.
///
/// The engine branches on these: `Canceled` aborts the transfer,
/// `WouldBlock` is retried once the fd becomes ready, `Eof` ends a read
/// stream, and `Fatal` propagates as an ioctl failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdIoError {
    /// The fd handle is not valid (closed, or not a fd at all).
    InvalidFd,
    /// End of stream: a `read` returned EOF before the buffer filled.
    Eof,
    /// The fd is non-blocking and the operation could not complete yet
    /// (retry when ready).
    WouldBlock,
    /// The operation was interrupted by a signal (safe to retry).
    Interrupted,
    /// The operation was canceled by the user (e.g. `SIGINT` on send;
    /// kernel `io_cancel`).
    Canceled,
    /// An I/O error with no backend-specific detail.
    Io,
    /// A fatal, non-retryable error with a backend message.
    Fatal(&'static str),
}

impl fmt::Display for FdIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFd => write!(f, "invalid file descriptor"),
            Self::Eof => write!(f, "end of stream"),
            Self::WouldBlock => write!(f, "operation would block"),
            Self::Interrupted => write!(f, "operation interrupted by signal"),
            Self::Canceled => write!(f, "operation canceled"),
            Self::Io => write!(f, "I/O error"),
            Self::Fatal(msg) => write!(f, "fatal I/O error: {msg}"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────

/// File-descriptor oriented I/O.
///
/// Implementors provide the OS mechanism (kernel `vfs_read`/`vfs_write`,
/// userspace `read(2)`/`write(2)`, or an in-memory backend for tests).
pub trait FdIo: Send + Sync {
    /// Read up to `buf.len()` bytes from `fd` into `buf`.
    ///
    /// Returns the number of bytes actually read.  A return of `0`
    /// means **EOF** (the peer closed the stream).  `WouldBlock` means
    /// no data is available on a non-blocking fd.
    ///
    /// # Arguments
    ///
    /// * `fd` — the opaque file-descriptor handle.
    /// * `buf` — destination buffer (reads at most `buf.len()` bytes).
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError>;

    /// Write up to `buf.len()` bytes from `buf` to `fd`.
    ///
    /// Returns the number of bytes actually written (a partial write is
    /// legal on both POSIX and kernel `vfs_write`).  `Canceled` means
    /// the transfer was aborted by the user.
    ///
    /// # Arguments
    ///
    /// * `fd` — the opaque file-descriptor handle.
    /// * `buf` — source buffer (writes at most `buf.len()` bytes).
    fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError>;

    /// Read exactly `buf.len()` bytes, or until **EOF**.
    ///
    /// Returns the total number of bytes read.  If fewer than
    /// `buf.len()` bytes were read, the fd hit end-of-stream (this is a
    /// *normal* completion of a receive, not an error).  `Canceled` and
    /// `Fatal` still propagate.
    ///
    /// # Default implementation
    ///
    /// Loops [`Self::read`], resuming at the current offset, until the
    /// buffer is full or `read` returns `0`.
    fn read_exact(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let n = self.read(fd, &mut buf[offset..])?;
            if n == 0 {
                // EOF: normal end of stream.
                break;
            }
            offset += n;
        }
        Ok(offset)
    }

    /// Write all of `buf`, retrying after partial writes.
    ///
    /// `WouldBlock` is **not** retried (the caller is expected to wait
    /// for the fd to become writable first); `Canceled` / `Fatal`
    /// propagate immediately.
    ///
    /// # Default implementation
    ///
    /// Loops [`Self::write`] from the current offset until every byte
    /// has been written.
    fn write_all(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            let n = self.write(fd, &buf[offset..])?;
            if n == 0 {
                // A 0-byte `write` on non-empty data is a protocol
                // violation in both POSIX and kernel `vfs_write`.
                return Err(FdIoError::Io);
            }
            offset += n;
        }
        Ok(offset)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (in-memory backend, std-clean)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;
    use std::sync::Mutex;

    /// In-memory fd backend: each `fd` id maps to a read queue and a
    /// write sink.  Lets the trait's loop semantics be tested without a
    /// real descriptor.
    ///
    /// State lives behind a [`Mutex`] (not `RefCell`) because the
    /// [`FdIo`] supertrait bounds require the implementor to be
    /// `Send + Sync`, so the trait can be used as `dyn FdIo`.
    struct MemFdIo {
        state: Mutex<BTreeMap<u64, (Vec<u8>, Vec<u8>)>>,
        /// If set, `read`/`write` return this error instead.
        forced: Mutex<Option<FdIoError>>,
    }

    impl MemFdIo {
        fn new() -> Self {
            Self {
                state: Mutex::new(BTreeMap::new()),
                forced: Mutex::new(None),
            }
        }

        fn register(&self, fd: u64, read_data: Vec<u8>) {
            self.state
                .lock()
                .unwrap()
                .insert(fd, (read_data, Vec::new()));
        }

        fn set_error(&self, err: FdIoError) {
            *self.forced.lock().unwrap() = Some(err);
        }

        fn written(&self, fd: u64) -> Vec<u8> {
            self.state
                .lock()
                .unwrap()
                .get(&fd)
                .map(|(_, w)| w.clone())
                .unwrap_or_default()
        }
    }

    impl FdIo for MemFdIo {
        fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
            if let Some(e) = *self.forced.lock().unwrap() {
                return Err(e);
            }
            let mut st = self.state.lock().unwrap();
            let (rq, _) = st.get_mut(&fd).ok_or(FdIoError::InvalidFd)?;
            let n = rq.len().min(buf.len());
            buf[..n].copy_from_slice(&rq[..n]);
            rq.drain(..n);
            Ok(n)
        }

        fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
            if let Some(e) = *self.forced.lock().unwrap() {
                return Err(e);
            }
            let mut st = self.state.lock().unwrap();
            let (_, w) = st.get_mut(&fd).ok_or(FdIoError::InvalidFd)?;
            let n = buf.len();
            w.extend_from_slice(&buf[..n]);
            Ok(n)
        }
    }

    #[test]
    fn read_fills_from_queue() {
        let io = MemFdIo::new();
        io.register(1, vec![1, 2, 3, 4]);
        let mut buf = [0u8; 3];
        let n = io.read(1, &mut buf).unwrap();
        assert_eq!(n, 3);
        assert_eq!(buf, [1, 2, 3]);
        // One byte left in the queue.
        let mut rest = [0u8; 1];
        assert_eq!(io.read(1, &mut rest).unwrap(), 1);
        assert_eq!(rest, [4]);
        // Queue drained → EOF (0 bytes).
        assert_eq!(io.read(1, &mut rest).unwrap(), 0);
    }

    #[test]
    fn read_unknown_fd_is_invalid() {
        let io = MemFdIo::new();
        let mut buf = [0u8; 4];
        assert_eq!(io.read(99, &mut buf), Err(FdIoError::InvalidFd));
    }

    #[test]
    fn read_exact_loops_until_full_or_eof() {
        let io = MemFdIo::new();
        io.register(1, vec![1, 2, 3, 4]);
        let mut buf = [0u8; 4];
        // Simulate partial reads by forcing the primitive to hand over
        // one byte at a time: wrap with a limiting reader that holds
        // back surplus bytes so the next call can still see them.
        struct Limit1 {
            inner: MemFdIo,
            held: Mutex<Vec<u8>>,
        }
        impl FdIo for Limit1 {
            fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
                let mut held = self.held.lock().unwrap();
                if held.is_empty() {
                    let mut tmp = [0u8; 1];
                    let n = self.inner.read(fd, &mut tmp)?;
                    if n == 0 {
                        return Ok(0);
                    }
                    held.extend_from_slice(&tmp[..n]);
                }
                let take = held.len().min(buf.len());
                buf[..take].copy_from_slice(&held[..take]);
                held.drain(..take);
                Ok(take)
            }
            fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
                self.inner.write(fd, buf)
            }
        }
        let limited = Limit1 {
            inner: io,
            held: Mutex::new(Vec::new()),
        };
        let n = limited.read_exact(1, &mut buf).unwrap();
        assert_eq!(n, 4);
        assert_eq!(buf, [1, 2, 3, 4]);
    }

    #[test]
    fn read_exact_eof_is_normal_completion() {
        let io = MemFdIo::new();
        io.register(1, vec![7, 8]);
        let mut buf = [0u8; 8];
        let n = io.read_exact(1, &mut buf).unwrap();
        assert_eq!(n, 2, "EOF ends the read at the bytes received");
        assert_eq!(&buf[..2], &[7, 8]);
    }

    #[test]
    fn write_all_appends_everything() {
        let io = MemFdIo::new();
        io.register(1, Vec::new());
        let n = io.write_all(1, &[9, 9, 9, 9, 9]).unwrap();
        assert_eq!(n, 5);
        assert_eq!(io.written(1), vec![9, 9, 9, 9, 9]);
    }

    #[test]
    fn cancellation_propagates() {
        let io = MemFdIo::new();
        io.register(1, Vec::new());
        io.set_error(FdIoError::Canceled);
        let mut buf = [0u8; 4];
        assert_eq!(io.read(1, &mut buf), Err(FdIoError::Canceled));
        assert_eq!(io.write_all(1, &[1]), Err(FdIoError::Canceled));
    }

    #[test]
    fn error_display() {
        assert!(FdIoError::Canceled.to_string().contains("canceled"));
        assert!(FdIoError::Eof.to_string().contains("end of stream"));
        assert!(FdIoError::Fatal("boom").to_string().contains("boom"));
    }

    #[test]
    fn trait_is_object_safe_and_send_sync() {
        let io = MemFdIo::new();
        let dyn_io: Box<dyn FdIo> = Box::new(io);
        // Exercise the trait object (shape check).
        let mut buf = [0u8; 4];
        assert_eq!(dyn_io.read(42, &mut buf), Err(FdIoError::InvalidFd));
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn FdIo>();
    }
}
