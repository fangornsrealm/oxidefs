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

use crate::sync::{Arc, ArcInner};

#[cfg(not(feature = "no_std"))]
use std::collections::BTreeMap;
#[cfg(not(feature = "no_std"))]
use std::io::{Read, Write};
#[cfg(not(feature = "no_std"))]
use std::sync::Mutex;
#[cfg(not(feature = "no_std"))]
use std::vec::Vec;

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
    /// The connection was aborted by the peer or the OS (`ECONNABORTED`);
    /// for streaming this is a clean disconnect.
    ConnectionAborted,
    /// The backing device went away (POSIX `ENODEV`). For a FUSE daemon this
    /// is the unmount signal: the kernel wakes a blocked `read(2)` with
    /// `ENODEV` (`fs/fuse/dev.c: fc->aborted ? -ECONNABORTED : -ENODEV`), and
    /// `FUSE_ABORT_ERROR` is not negotiated — so an unmount is a *clean
    /// disconnect*, not an I/O failure. Consumers (e.g. the full FUSE driver)
    /// must treat it like EOF and commit, not bail without committing.
    DeviceDisconnected,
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
            Self::ConnectionAborted => write!(f, "connection aborted"),
            Self::DeviceDisconnected => write!(f, "device disconnected (unmount)"),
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
// Backends (std builds)
// ─────────────────────────────────────────────────────────────────────

/// [`FdIo`] backend over a raw POSIX descriptor (`read(2)` / `write(2)`).
///
/// For this backend the `fd` argument of every [`FdIo`] call **is** a
/// POSIX file descriptor (a pipe end, stdout, a file — e.g. the target of
/// a `zfs send` / `zfs receive` stream).  It is a unit struct: the
/// descriptor is passed per call, like the trait's kernel backend.
///
/// ## Error mapping (C send/recv parity)
///
/// * `read` returns `Ok(0)` on EOF (the peer closed the stream);
/// * `EINTR` is retried transparently (inside `std::io`);
/// * `EAGAIN` / `EWOULDBLOCK` on a non-blocking fd →
///   [`FdIoError::WouldBlock`];
/// * `EPIPE` — the reader went away mid-transfer (C `zfs send` dies with
///   "Broken pipe") → [`FdIoError::Canceled`] so the engine aborts;
/// * anything else → [`FdIoError::Io`].
#[cfg(not(feature = "no_std"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct RawFdIo;

#[cfg(not(feature = "no_std"))]
impl RawFdIo {
    /// Construct the raw-fd backend (the descriptor is supplied per call).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(not(feature = "no_std"))]
impl FdIo for RawFdIo {
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        let raw = validate_fd(fd)?;
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            // SAFETY: `raw` was validated above, `buf` is a valid, in-bounds
            // region of `buf.len()` bytes, and POSIX `read` honors `count`.
            let n = unsafe { sys::read(raw, buf.as_mut_ptr(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = map_os_error();
            // EINTR: retry (what `std::io` does internally for you).
            if !matches!(err, FdIoError::Interrupted) {
                return Err(err);
            }
        }
    }

    fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        let raw = validate_fd(fd)?;
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            // SAFETY: as in `read` — valid fd, valid in-bounds buffer.
            let n = unsafe { sys::write(raw, buf.as_ptr(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = map_os_error();
            if !matches!(err, FdIoError::Interrupted) {
                return Err(err);
            }
        }
    }
}

/// POSIX `read`/`write(2)` (raw `extern "C"`, matching this crate's style;
/// std's `BorrowedFd` does not carry `Read`/`Write` impls, and adding the
/// `libc` crate for two syscalls is not worth a dependency).
#[cfg(not(feature = "no_std"))]
mod sys {
    pub(super) type RawFd = std::os::unix::io::RawFd;

    unsafe extern "C" {
        pub(super) fn read(fd: RawFd, buf: *mut u8, count: usize) -> isize;
        pub(super) fn write(fd: RawFd, buf: *const u8, count: usize) -> isize;
    }
}

#[cfg(not(feature = "no_std"))]
fn validate_fd(fd: u64) -> Result<std::os::unix::io::RawFd, FdIoError> {
    if fd > std::os::unix::io::RawFd::MAX as u64 {
        return Err(FdIoError::InvalidFd);
    }
    Ok(fd as std::os::unix::io::RawFd)
}

#[cfg(not(feature = "no_std"))]
fn map_io_error(e: std::io::Error) -> FdIoError {
    use std::io::ErrorKind;
    // `ENODEV` is the kernel's unmount signal for a FUSE reader (it has no
    // dedicated `ErrorKind` — it surfaces as `Other`) — detect it via the raw
    // OS error so a clean unmount is distinguishable from a real I/O failure.
    if let Some(code) = e.raw_os_error() {
        if code == crate::errno::ENODEV as i32 {
            return FdIoError::DeviceDisconnected;
        }
    }
    match e.kind() {
        ErrorKind::WouldBlock => FdIoError::WouldBlock,
        // The peer went away mid-stream: "Broken pipe" → abort the
        // transfer (C parity: `zfs send` dies on `EPIPE`).
        ErrorKind::BrokenPipe => FdIoError::Canceled,
        // `ECONNABORTED`: the peer aborted the connection — a clean
        // disconnect for stream consumers (FUSE client gone).
        ErrorKind::ConnectionAborted => FdIoError::ConnectionAborted,
        ErrorKind::Interrupted => FdIoError::Interrupted,
        ErrorKind::UnexpectedEof => FdIoError::Eof,
        _ => FdIoError::Io,
    }
}

/// Map the thread's `errno` (set by a failed `read(2)`/`write(2)`) into an
/// [`FdIoError`].  The errno → [`std::io::ErrorKind`] translation is done by
/// `std` itself (`Error::last_os_error().kind()`), so the mapping is correct
/// on every supported OS without hard-coding errno numbers.
///
/// POSIX `read`/`write` signal failure with a `-1` return **and** the error
/// in `errno` (they do not return a negative errno like a kernel ABI), so
/// the errno must be fetched separately.
#[cfg(not(feature = "no_std"))]
fn map_os_error() -> FdIoError {
    map_io_error(std::io::Error::last_os_error())
}

/// In-memory [`FdIo`] backend for tests and tooling: each `fd` id maps
/// to a read queue (FIFO of bytes) and a write sink (append-only
/// capture).  Lets stream code run without a real descriptor — and, with
/// a real pipe, compare against [`RawFdIo`].
///
/// State lives behind a [`Mutex`] (not `RefCell`) because the [`FdIo`
/// supertrait bounds require implementors to be `Send + Sync`, so the
/// trait can be used as `dyn FdIo`.
#[cfg(not(feature = "no_std"))]
#[derive(Debug, Default)]
pub struct MemFdIo {
    state: Mutex<BTreeMap<u64, (Vec<u8>, Vec<u8>)>>,
    /// If set, `read`/`write` return this error instead.
    forced: Mutex<Option<FdIoError>>,
}

#[cfg(not(feature = "no_std"))]
impl MemFdIo {
    /// Construct an empty in-memory backend (no fds registered).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `fd` with `read_data` as its initial read queue.
    pub fn register(&self, fd: u64, read_data: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .insert(fd, (read_data, Vec::new()));
    }

    /// Force every subsequent `read`/`write` to fail with `err`.
    pub fn set_error(&self, err: FdIoError) {
        *self.forced.lock().unwrap() = Some(err);
    }

    /// Clear a previously forced error.
    pub fn clear_error(&self) {
        *self.forced.lock().unwrap() = None;
    }

    /// The bytes written to `fd` so far (the write sink).
    pub fn written(&self, fd: u64) -> Vec<u8> {
        self.state
            .lock()
            .unwrap()
            .get(&fd)
            .map(|(_, w)| w.clone())
            .unwrap_or_default()
    }

    /// The bytes still queued for reading on `fd`.
    pub fn queued(&self, fd: u64) -> Vec<u8> {
        self.state
            .lock()
            .unwrap()
            .get(&fd)
            .map(|(r, _)| r.clone())
            .unwrap_or_default()
    }
}

#[cfg(not(feature = "no_std"))]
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

/// Cap each primitive `read` at `n` bytes (forces the exact-read loops
/// to run).  A test double for backends that hand over more bytes than
/// requested; used by the stream codec tests in `oxidefs-zfs`.
#[cfg(not(feature = "no_std"))]
pub struct Limiting<I: FdIo> {
    /// The wrapped backend.
    pub inner: I,
    /// Maximum bytes a single primitive `read` may return.
    pub cap: usize,
}

#[cfg(not(feature = "no_std"))]
impl<I: FdIo> FdIo for Limiting<I> {
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        let want = self.cap.min(buf.len()).max(1);
        let mut head = vec![0u8; want];
        let n = self.inner.read(fd, &mut head)?;
        buf[..n].copy_from_slice(&head[..n]);
        Ok(n)
    }
    fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        self.inner.write(fd, buf)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// `Arc<dyn FdIo>` (trait-object streaming seam)
// ─────────────────────────────────────────────────────────────────────────────

/// Blanket `FdIo` implementation for an `Arc<dyn FdIo>`: delegates to the
/// boxed backend. This lets a streaming seam be stored as
/// `Arc<dyn FdIo>` and then handed around / shared without re-erasing on
/// every call.
impl FdIo for Arc<dyn FdIo> {
    fn read(&self, fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        (**self).read(fd, buf)
    }
    fn write(&self, fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        (**self).write(fd, buf)
    }
}

/// Coerce a concrete `Arc<T: FdIo>` into an `Arc<dyn FdIo>` without a heap
/// copy.
///
/// The kernel `Arc` does not implement `CoerceUnsized`, so the conversion
/// reinterprets the shared allocation through its raw pointer. This is
/// **sound for any pointee alignment** (not just pointer-aligned types)
/// because the soundness does not depend on `ArcInner<T>` and
/// `ArcInner<dyn FdIo>` having identical layouts:
///
/// * `ArcInner` stores the exact [`core::alloc::Layout`] the allocation was
///   made with as a fixed-size field *ahead of* the unsized `data` field
///   (`ArcInner::layout`). That field sits at the same byte offset in every
///   `ArcInner<…>` instantiation (concrete and trait-object alike), so the
///   `Arc<dyn FdIo>` that takes over the raw pointer reads back the layout
///   the concrete allocation was actually made with.
/// * [`Arc::drop`](crate::sync::Arc) deallocates with **that stored layout**,
///   never a layout reconstructed from the pointee at drop time. So the
///   dealloc uses the exact layout the alloc used — even if the pointee's
///   alignment differs from the trait object's.
///
/// Defined as a **freestanding function** (not an inherent
/// `Arc<dyn FdIo>::from_concrete` method) so the name does not collide with
/// [`crate::blockio`]'s `Arc<dyn BlockIo>::from_concrete`: an unqualified
/// `Arc::from_concrete` is ambiguous across the workspace once two traits
/// each expose a `from_concrete` associated function. `oxidefs-zfs` makes the
/// same choice with `space_sink_from_concrete`.
pub fn fdio_from_concrete<T: FdIo + 'static>(t: Arc<T>) -> Arc<dyn FdIo> {
    let raw = t.into_raw();
    // SAFETY: the cast reinterprets the allocation's pointer as
    // `*const ArcInner<dyn FdIo>`. The fixed-size prefix fields
    // (`count`, `weak` and, critically, `layout`) are at identical offsets in
    // `ArcInner<T>` and `ArcInner<dyn FdIo>` (both `#[repr(C)]` with the same
    // leading fixed-size fields, and `layout` precedes the unsized `data`),
    // so `Arc::drop` — which only ever touches those prefix fields and
    // deallocates with the stored `layout` — is well-formed for the
    // trait-object type. `raw` is a valid live `ArcInner<T>` allocation with
    // a non-zero strong count.
    let coerced = raw as *const ArcInner<dyn FdIo>;
    // SAFETY: `coerced` was produced by `Arc::into_raw` of a live,
    // non-freed allocation; see the trait-object safety notes above.
    unsafe { Arc::from_raw(coerced) }
}

// ─────────────────────────────────────────────────────────────────────────────
// Userspace file backend (`std`-gated; never in the kernel path)
// ─────────────────────────────────────────────────────────────────────────────

/// A [`FdIo`] backed by a real [`std::fs::File`], standing in for the stream
/// file descriptor a `zfs send` / `zfs receive` transfers to (the `file` vdev
/// analogue for the byte-stream path: the target/origin of a pool send/recv).
///
/// The [`std::fs::File`] sits behind a [`std::sync::Mutex`] so the `&self`
/// trait methods can seek and transfer without a `&mut self` receiver, and the
/// impl stays `Send + Sync` for the `dyn FdIo` surface.
///
/// The `fd` argument of every [`FdIo`] call is **ignored**: this backend
/// carries exactly one descriptor (the file it was constructed with), so the
/// per-call handle is a no-op. Use [`crate::fdio::RawFdIo`] when the caller
/// must supply the descriptor per call.
///
/// `std`-gated: compiled only in host builds; the `no_std` kernel path uses
/// the OS `vfs_read`/`vfs_write` layer instead and never links this.
#[cfg(not(feature = "no_std"))]
pub struct FileFdIo {
    file: std::sync::Mutex<std::fs::File>,
}

#[cfg(not(feature = "no_std"))]
impl std::fmt::Debug for FileFdIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileFdIo").finish()
    }
}

#[cfg(not(feature = "no_std"))]
impl FileFdIo {
    /// Open (creating and truncating) a file as a fresh stream sink/origin.
    pub fn create(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
        })
    }

    /// Open an existing file (no truncation) as a stream.
    pub fn open(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
        })
    }

    /// Open an existing file (no truncation) as a **read-only** stream (a
    /// receive-source / probe path that must not write).
    pub fn open_ro(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
        })
    }

    /// The current size of the backing file in bytes.
    pub fn size(&self) -> std::io::Result<u64> {
        let f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f.metadata()?.len())
    }
}

#[cfg(not(feature = "no_std"))]
impl FdIo for FileFdIo {
    fn read(&self, _fd: u64, buf: &mut [u8]) -> Result<usize, FdIoError> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        // Method-call syntax auto-derefs `MutexGuard<File>` to `File` (the
        // `Read` impl lives on `File`, reached through `DerefMut`). `read`
        // maps EOF (0 bytes) to `Ok(0)`; a true error (closed/empty read)
        // surfaces as `UnexpectedEof` → `Eof` (a *normal* end of stream, per
        // the trait contract).
        match f.read(buf) {
            Ok(n) => Ok(n),
            Err(e) => Err(map_io_error(e)),
        }
    }

    fn write(&self, _fd: u64, buf: &[u8]) -> Result<usize, FdIoError> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        match f.write(buf) {
            Ok(n) => Ok(n),
            Err(e) => Err(map_io_error(e)),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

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
        // Simulate partial reads by capping the primitive to one byte at
        // a time so the next call can still see the rest.
        let limited = Limiting { inner: io, cap: 1 };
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

    // ── RawFdIo over a real pipe(2) ──

    #[test]
    fn raw_fd_pipe_roundtrip() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe(2)");
        let io = RawFdIo::new();

        let data: &[u8] = b"hello oxidefs send stream";
        let n = io.write(fds[1] as u64, data).expect("write to pipe");
        assert_eq!(n, data.len());

        let mut buf = vec![0u8; data.len()];
        let n = io
            .read_exact(fds[0] as u64, &mut buf)
            .expect("read from pipe");
        assert_eq!(n, data.len());
        assert_eq!(&buf, data);

        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn raw_fd_eof_after_writer_closes() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe(2)");
        let io = RawFdIo::new();

        assert_eq!(io.write(fds[1] as u64, b"ab").unwrap(), 2);
        unsafe { libc::close(fds[1]) };

        // Drain, then EOF (0 bytes).
        let mut buf = [0u8; 8];
        assert_eq!(io.read(fds[0] as u64, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"ab");
        assert_eq!(io.read(fds[0] as u64, &mut buf).unwrap(), 0, "EOF");

        unsafe { libc::close(fds[0]) };
    }

    #[test]
    fn raw_fd_broken_pipe_is_canceled() {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe(2)");
        let io = RawFdIo::new();

        // Close the read end → writes get EPIPE → Canceled (C parity:
        // "Broken pipe" aborts a `zfs send`).
        unsafe { libc::close(fds[0]) };
        assert_eq!(
            io.write(fds[1] as u64, b"stream bytes"),
            Err(FdIoError::Canceled),
            "EPIPE must map to Canceled"
        );

        unsafe { libc::close(fds[1]) };
    }

    #[test]
    fn raw_fd_invalid_and_out_of_range() {
        let io = RawFdIo::new();
        let mut buf = [0u8; 4];
        // Out-of-range handle → InvalidFd without a syscall.
        assert_eq!(
            io.read(i32::MAX as u64 + 1, &mut buf),
            Err(FdIoError::InvalidFd)
        );
        // Closed/unopened descriptor → an I/O error (EBADF), not a panic.
        assert!(io.read(999_999, &mut buf).is_err());
    }
}
