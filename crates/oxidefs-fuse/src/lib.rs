//! # oxidefs-fuse
//!
//! FUSE (Filesystem in Userspace) front-end for OxideFS.
//!
//! This crate is **only** the FUSE-specific half of the daemon: the
//! `/dev/fuse` run loop, the FUSE wire format, and the opcode→handler
//! shim. Everything FUSE-agnostic — the dispatch core, the context, the
//! engine, the tunables — lives in [`oxidefs_server`], so a
//! `linux-kmod` front-end or a FreeBSD kernel driver can reuse the same
//! core against a different kernel interface.
//!
//! ## Layered responsibilities
//!
//! | Layer | Crate | Role |
//! |---|---|---|
//! | 1. FUSE kernel driver | (Linux kernel) | Delivers FUSE requests via `/dev/fuse` |
//! | 2. **FUSE front-end** | **`oxidefs-fuse`** (this crate) | `/dev/fuse` loop, FUSE wire format, opcode→handler shim |
//! | 3. **Server core** | **`oxidefs-server`** | Context, control dispatch, engine, tunables (shared by every front-end) |
//! | 4. Control-plane API | `oxidefs-ioctl` | `ZFS_IOC_*` command numbers + `IocCmd` enum |
//! | 5. Safe core | `oxidefs-safe` | Thread-safe pool / vdev / dataset model (`Arc<Mutex<…>>`) |
//! | 6. Data model | `oxidefs-core` | Types, error codes, C-ABI wire formats |
//! | 7. OS abstraction | `oxidefs-kernel` | `FdIo` (fd I/O), errno table |
//!
//! ## Modules
//!
//! - [`protocol`] – the FUSE wire format: `#[repr(C)]` `InHeader` /
//!   `OutHeader`, `InMessage`, `Statfs`, the opcode constants, the
//!   `parse_message` / `encode_reply` helpers, and the
//!   `Stat` ↔ core `Dataset`/`Pool` conversion.
//! - [`data`] – the opcode→handler shim: maps each FUSE `InMessage`
//!   (`getattr`, `statfs`, `setattr`, `open`, `release`, `read`,
//!   `write`, `create`, `mkdir`, `rmdir`, `unlink`, …) onto the
//!   [`oxidefs_server`] data-plane / control-plane entry points and
//!   shapes the reply.
//!
//! ## Design invariants
//!
//! 1. **FUSE-only surface.** No generic engine / dispatch / context code
//!    here — that is [`oxidefs_server`]'s job.
//! 2. **Safe by default.** `unsafe` is confined to the raw-pointer /
//!    byte-slice boundary in [`protocol`], and is annotated with
//!    `// SAFETY:` comments.
//! 3. **No `unwrap()` in non-test code.**
//! 4. **Error paths are uniform.** The shim returns `DataReply` /
//!    `OxideResult<_>`; the reply encoder translates that into the
//!    negative-errno FUSE wire format via [`fuse_errno`].
//! 5. **Thread safety.** Every public type in this crate is
//!    `Send + Sync`.
//!
//! ## Safety notes
//!
//! FUSE callbacks may be invoked concurrently from multiple kernel
//! threads (one per in-flight request). All shared state accessed by the
//! callbacks is guarded by interior mutability (via `Arc<Mutex<…>>` in
//! the server core), and raw-pointer access into the C-ABI wire types is
//! confined to the `protocol` module and is `unsafe`-annotated with a
//! `// SAFETY:` comment at each site.

pub mod data;
pub mod full;
pub mod protocol;

// Re-export the core types that FUSE callbacks return / consume, so
// downstream callers can `use oxidefs_fuse::{Error, OxideResult, …}`
// without a second `oxidefs_core` import.
pub use oxidefs_core::{DatasetId, Error, ObjId, OxideResult, PoolId, Txg, VdevId};

// Re-export the server-core context types so the FUSE front-end's public
// API (`errno_from_result`, the `data` shim) keeps a stable naming path.
pub use oxidefs_server::{FileId, FuseContext, OpenFile};

pub use protocol::{
    encode_ioctl_reply, encode_reply, InHeader, InMessage, Message, OutHeader, OxideResultEncoded,
    Stat, Statfs,
};

/// FUSE protocol version constants.
///
/// These match the `FUSE_KERNEL_VERSION` / `FUSE_KERNEL_MINOR_VERSION`
/// pair that the Linux kernel's FUSE driver reports in the `FUSE_INIT`
/// handshake. OxideFS targets the same version as the `fuse` crate
/// (>= 7.31), which is the version present in every distribution kernel
/// from ~2022 onward.
pub mod version {
    /// Major FUSE protocol version.
    pub const KERNEL_MAJOR: u32 = 7;
    /// Minor FUSE protocol version.
    pub const KERNEL_MINOR: u32 = 31;
    /// Maximum size of a single FUSE request / reply buffer.
    ///
    /// 16 MiB is the default in the Linux FUSE driver
    /// (`max_pages = 16 * 1024 pages`). Larger values require a
    /// compatible kernel and are not used in the MVP.
    pub const MAX_BUFFER_SIZE: usize = 16 * 1024 * 1024;
    /// Maximum number of in-flight requests the FUSE driver will issue
    /// before blocking. 128 matches the `max_background` default.
    pub const MAX_BACKGROUND: u16 = 128;
}

/// Convert an [`Error`] to the negative `errno` that the FUSE driver
/// expects in the `out.error` field of `fuse_out_header`.
///
/// FUSE uses the **negative** errno convention (matching the kernel),
/// so `0` means success and `-EIO` (i.e. `-5`) means an I/O error.
///
/// The success type `T` is **unconstrained by design**: the value is
/// dropped here because a FUSE reply carries its payload in the message
/// body, written separately from the header's `error` field. When the
/// success value is irrelevant, name it `()` to make that explicit
/// (e.g. `fuse_errno::<()>(result)`).
///
/// # Example
///
/// ```
/// use oxidefs_fuse::{Error, fuse_errno};
///
/// assert_eq!(fuse_errno(Ok::<u32, Error>(0)), 0);
/// assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -oxidefs_kernel::errno::ENOSPC);
/// ```
#[must_use]
pub fn fuse_errno<T>(result: Result<T, Error>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(e) => -e.to_errno(),
    }
}

/// Convert an `OxideResult` to the negative `errno` form expected by the
/// FUSE driver, recording the error in the context's error counter.
///
/// The context error counter is only incremented on the error path, so
/// that `total_errors()` is a meaningful diagnostic.
#[must_use]
pub fn errno_from_result<T>(ctx: &FuseContext, result: Result<T, Error>) -> i32 {
    let e = fuse_errno(result);
    if e < 0 {
        ctx.record_error();
    }
    e
}

/// Options for the main FUSE message loop.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// The path to the FUSE device. Defaults to `/dev/fuse`.
    pub fuse_dev: &'static str,
    /// If `true`, treat `EPIPE` / `ECONNABORTED` / `EOF` as a clean
    /// disconnect (the `fusermount -u` / `umount` path) rather than a
    /// hard error.
    pub treat_disconnect_as_ok: bool,
    /// The FUSE file descriptor to read from / write to. When `None`,
    /// the fd is derived from the `FUSE_DEVICE_FD` environment variable
    /// (the `fusermount3 -s` launch convention), or — as a fallback —
    /// `/dev/fuse` is opened directly (the legacy path).
    pub fuse_fd: Option<std::os::unix::io::RawFd>,
    /// If `true`, the loop does **not** perform the `FUSE_INIT`
    /// handshake — the caller (a mount-helper such as `oxfuser`) has
    /// already done the INIT exchange on the fd, so the first message
    /// the loop reads is a normal request (LOOKUP, GETATTR, …).
    ///
    /// This is the seam that lets a libfuse3-backed mount helper own the
    /// INIT negotiation while the daemon takes over the data plane.
    pub skip_init: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fuse_dev: "/dev/fuse",
            treat_disconnect_as_ok: true,
            fuse_fd: None,
            skip_init: false,
        }
    }
}

/// Main FUSE message loop.
///
/// Opens `/dev/fuse` (or the path in `opts.fuse_dev`), performs the
/// `FUSE_INIT` handshake, and enters the read-dispatch-write loop for
/// the lifetime of the mount.
///
/// # Returns
///
/// * `Ok(())` – the FUSE driver disconnected cleanly (unmount).
/// * `Err(e)` – an unrecoverable error (e.g. `/dev/fuse` closed,
///   signal received).
///
/// # Panics
///
/// Panics if the FUSE protocol version negotiated with the kernel is
/// incompatible with [`version::KERNEL_MAJOR`].
///
/// # Freeze-and-stop
///
/// Before entering the loop, the process-wide panic hook is replaced
/// with the freeze-and-stop handler
/// ([`oxidefs_server::install_freeze_and_stop_hook`]): any panic in the
/// daemon logs a conclusive message, freezes every registered pool in
/// its last correct state, and leaves the daemon in an aborted state
/// (all I/O refused with `EIO`).
pub fn run(ctx: FuseContext) -> OxideResult<()> {
    run_with_options(ctx, RunOptions::default())
}

/// Internal: map a transport-level [`oxidefs_kernel::fdio::FdIoError`]
/// into the daemon's [`Error`].
fn fdio_err(e: oxidefs_kernel::fdio::FdIoError, what: &str) -> Error {
    Error::Other(format!("{what} failed: {e}"))
}

/// Internal: enter the message loop with explicit options.
fn run_with_options(ctx: FuseContext, opts: RunOptions) -> OxideResult<()> {
    use oxidefs_kernel::fdio::{FdIo, FdIoError};
    use std::os::unix::io::AsRawFd;

    // Freeze-and-stop: a panic anywhere in this process is a fatal event.
    // Install the handler (shared through an `Arc` so it outlives this
    // frame) before any I/O can be in flight.
    let shared = std::sync::Arc::new(ctx);
    oxidefs_server::install_freeze_and_stop_hook(&shared);
    // All later uses are read-only through the shared context.
    let ctx: &FuseContext = &*shared;

    // ── Open /dev/fuse ───────────────────────────────────────────────
    // `file` stays alive for the whole mount: dropping it closes the fd.
    // (O_CLOEXEC is not requested here — the daemon is the only owner
    // of this fd and has no children to leak it to.)
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(opts.fuse_dev)
        .map_err(|e| {
            Error::from_errno(e.raw_os_error().unwrap_or(oxidefs_kernel::errno::ENXIO))
                .unwrap_or(Error::Io)
        })?;
    let fd = file.as_raw_fd() as u64;
    let io = oxidefs_kernel::fdio::RawFdIo;

    // ── FUSE_INIT handshake ──────────────────────────────────────────
    // The kernel writes a FUSE_INIT request to the fd; we read it,
    // negotiate, and write the reply. One kernel write = one message,
    // so a single (non-looping) read is the correct primitive.
    let mut init_buf = vec![0u8; 4096];
    let n = io
        .read(fd, &mut init_buf)
        .map_err(|e| fdio_err(e, "FUSE_INIT read"))?;
    if n == 0 {
        // EOF before INIT: the mount point went away.
        return Err(Error::Io);
    }
    let req = InMessage::parse(&init_buf[..n])?;
    if req.header.opcode != protocol::OP_INIT {
        return Err(Error::InvalidArgument);
    }
    let negotiated = match &req.payload {
        Some(Message::Init(init)) => init,
        _ => return Err(Error::InvalidArgument),
    };
    if negotiated.major < version::KERNEL_MAJOR {
        return Err(Error::NotSupported);
    }

    // Dispatch the INIT through the data-plane shim, which returns a
    // `DataReply` with the encoded `InitReply` payload.
    let data_reply = data::dispatch(&ctx, &req);
    let mut outbuf = vec![0u8; protocol::OUT_HEADER_SIZE + data_reply.payload.len()];
    match protocol::encode_reply(
        &mut outbuf,
        req.header.unique,
        data_reply.err,
        &data_reply.payload,
    ) {
        OxideResultEncoded::Ok(len) => {
            io.write_all(fd, &outbuf[..len])
                .map_err(|e| fdio_err(e, "FUSE_INIT reply"))?;
        }
        OxideResultEncoded::BufferTooSmall => return Err(Error::InvalidArgument),
    }

    // ── Main loop ────────────────────────────────────────────────────
    let mut req_buf = vec![0u8; protocol::MAX_MSG_SIZE];
    loop {
        // One kernel write = one FUSE message: a single `read` (never
        // `read_exact`) keeps messages from merging.
        let n = match io.read(fd, &mut req_buf) {
            Ok(0) => {
                // EOF: the kernel has disconnected (fusermount -u).
                return Ok(());
            }
            Err(FdIoError::Eof) => return Ok(()),
            Err(FdIoError::Canceled | FdIoError::ConnectionAborted) => {
                // EPIPE / ECONNABORTED: the peer went away.
                if opts.treat_disconnect_as_ok {
                    return Ok(());
                }
                return Err(Error::Io);
            }
            Err(e) => return Err(fdio_err(e, "request read")),
            Ok(n) => n, // n > 0: one complete FUSE message
        };
        let req = match InMessage::parse(&req_buf[..n]) {
            Ok(m) => m,
            Err(_) => {
                // Malformed message: reply with EINVAL and continue.
                let mut errbuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                match protocol::encode_reply(&mut errbuf, 1, -oxidefs_kernel::errno::EINVAL, &[]) {
                    OxideResultEncoded::Ok(len) => {
                        let _ = io.write_all(fd, &errbuf[..len]);
                    }
                    OxideResultEncoded::BufferTooSmall => {}
                }
                continue;
            }
        };
        ctx.begin_request();
        let guard = DropGuard::new(&ctx);
        let reply = data::dispatch(&ctx, &req);
        // Record the error in the context counter if the dispatch
        // returned a non-zero errno.
        if reply.err < 0 {
            ctx.record_error();
        }
        let mut outbuf = vec![0u8; protocol::OUT_HEADER_SIZE + reply.payload.len()];
        match protocol::encode_reply(&mut outbuf, req.header.unique, reply.err, &reply.payload) {
            OxideResultEncoded::Ok(len) => {
                let _ = io.write_all(fd, &outbuf[..len]);
            }
            OxideResultEncoded::BufferTooSmall => {
                // The payload was too large to fit; reply with EIO.
                let mut ebuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                if let OxideResultEncoded::Ok(elen) = protocol::encode_reply(
                    &mut ebuf,
                    req.header.unique,
                    -oxidefs_kernel::errno::EIO,
                    &[],
                ) {
                    let _ = io.write_all(fd, &ebuf[..elen]);
                }
            }
        }
        drop(guard);
    }
}

/// RAII decrement of the in-flight counter.
struct DropGuard<'a> {
    ctx: &'a FuseContext,
}

impl<'a> DropGuard<'a> {
    fn new(ctx: &'a FuseContext) -> Self {
        Self { ctx }
    }
}

impl Drop for DropGuard<'_> {
    fn drop(&mut self) {
        self.ctx.end_request();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Full driver run loop (protocol2 + data2 over /dev/fuse)
// ─────────────────────────────────────────────────────────────────────

/// Main FUSE message loop for the **full driver**.
///
/// Like [`run`], this opens `/dev/fuse` (or `opts.fuse_dev`), performs
/// the `FUSE_INIT` handshake, and enters the read-dispatch-write loop —
/// but it dispatches every opcode through the full driver
/// ([`full::data2::dispatch`]) against a real ZPL dataset ([`full::session::FuseSession`])
/// instead of the legacy `SafePool` shim.
///
/// # Freeze-and-stop
///
/// A panic anywhere in the process is a fatal event: the process-wide
/// panic handler (installed by
/// [`oxidefs_server::install_freeze_and_stop_hook`]) freezes every
/// registered pool in its last correct state and aborts the daemon,
/// and every subsequent FUSE request returns `-EIO`.
///
/// # Return value
///
/// On a clean disconnect (EOF / EPIPE from the kernel on unmount) the
/// [`full::session::FuseSession`] is handed back to the caller — it owns
/// the [`oxidefs_zfs::zfsfs::Zfs`] engine, and the caller decides its
/// fate (e.g. an in-pool dataset's daemon closes it and adopts the
/// superblock into the pool). On any error the `FuseSession` (and its
/// `Zfs`) is dropped with it — no commit, the loop was not clean.
pub fn run_full(
    ctx: FuseContext,
    session: full::session::FuseSession,
    opts: RunOptions,
) -> OxideResult<full::session::FuseSession> {
    use oxidefs_kernel::fdio::{FdIo, FdIoError};
    use std::os::unix::io::AsRawFd;

    use full::protocol2 as p2;

    let shared = std::sync::Arc::new(ctx);
    oxidefs_server::install_freeze_and_stop_hook(&shared);
    let ctx: &FuseContext = &*shared;

    // ── Open /dev/fuse ───────────────────────────────────────────────
    // `file` stays alive for the whole mount: dropping it closes the fd.
    // Two modes: (a) `opts.fuse_fd` / `FUSE_DEVICE_FD` — the daemon was
    // launched by `fusermount3 -s`, which created the mount and hands us
    // the device fd (no open/close of `/dev/fuse` at all); (b) the
    // legacy path — open `/dev/fuse` directly.
    let fuse_fd = match opts.fuse_fd {
        Some(fd) => fd,
        None => {
            // `fusermount3 -s` sets FUSE_DEVICE_FD in the child's env.
            let env_fd = std::env::var_os("FUSE_DEVICE_FD")
                .and_then(|v| v.to_str().and_then(|s| s.parse().ok()));
            match env_fd {
                Some(fd) => fd,
                None => {
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(opts.fuse_dev)
                        .map_err(|e| {
                            Error::from_errno(e.raw_os_error().unwrap_or(oxidefs_kernel::errno::ENXIO))
                                .unwrap_or(Error::Io)
                        })?;
                    let fd = file.as_raw_fd() as u64;
                    // Keep the `File` alive (so the fd stays open) for the
                    // whole mount.
                    std::mem::forget(file);
                    fd as std::os::unix::io::RawFd
                }
            }
        }
    };
    let fd = fuse_fd as u64;
    let io = oxidefs_kernel::fdio::RawFdIo;
    let mut session = session;

    // ── FUSE_INIT handshake ──────────────────────────────────────────
    // If the caller (a mount-helper such as oxfuser) already performed the
    // INIT handshake on this fd, skip it — the next message is a normal
    // request (LOOKUP / GETATTR / …).
    if !opts.skip_init {
        // The kernel's FUSE /dev/fuse read requires a buffer of at least
        // ~8 KiB (the default `max_write` page count); a smaller buffer is
        // rejected with EINVAL (verified empirically: 128/512/4096 → EINVAL,
        // 8192 → the 104-byte INIT message). Read into a page-sized buffer.
        let mut init_buf = vec![0u8; 8192];
        let n = io.read(fd, &mut init_buf).map_err(|e| fdio_err(e, "FUSE_INIT read"))?;
        if n < p2::IN_HEADER_SIZE {
            return Err(Error::Io);
        }
        let req = p2::parse_message(&init_buf[..n])?;
        if req.header.opcode != p2::OP_INIT {
            return Err(Error::InvalidArgument);
        }

        // Dispatch the INIT through the full session (negotiate + reply).
        let reply = match req.payload {
            full::protocol2::Message::Init(init) => session.init(&init),
            _ => Err(Error::InvalidArgument),
        };
        if let Err(e) = reply {
            let mut outbuf = vec![0u8; p2::OUT_HEADER_SIZE];
            let _ = p2::encode_reply(&mut outbuf, req.header.unique, -e.to_errno(), &[]);
            let _ = io.write_all(fd, &outbuf);
            return Err(e);
        }
        let reply = reply?;
        let payload = reply.to_bytes();
        let mut outbuf = vec![0u8; p2::OUT_HEADER_SIZE + payload.len()];
        let len = p2::encode_reply(&mut outbuf, req.header.unique, 0, &payload);
        io.write_all(fd, &outbuf[..len]).map_err(|e| fdio_err(e, "FUSE_INIT reply"))?;
    }

    // ── Main loop ────────────────────────────────────────────────────
    let mut req_buf = vec![0u8; p2::MAX_MSG_SIZE];
    loop {
        let n = match io.read(fd, &mut req_buf) {
            // A clean disconnect (EOF / EPIPE from the kernel on unmount)
            // exits the loop — the session is handed back to the caller
            // (below) so it can commit the dataset's writes.
            Ok(0) => break,
            Err(FdIoError::Eof) => break,
            // ENODEV: the kernel's unmount signal for a blocked FUSE reader
            // (`fs/fuse/dev.c`: `fc->aborted ? -ECONNABORTED : -ENODEV`).
            // `FUSE_ABORT_ERROR` is not negotiated, so an unmount always
            // arrives as ENODEV — a clean disconnect, so the session is
            // handed back to the caller to commit (not a hard error).
            Err(FdIoError::DeviceDisconnected) => {
                if opts.treat_disconnect_as_ok {
                    break;
                }
                return Err(Error::Io);
            }
            Err(FdIoError::Canceled | FdIoError::ConnectionAborted) => {
                if opts.treat_disconnect_as_ok {
                    break;
                }
                return Err(Error::Io);
            }
            Err(e) => return Err(fdio_err(e, "request read")),
            Ok(n) => n,
        };
        if ctx.is_aborted() {
            // Freeze-and-stop: refuse every request with EIO.
            let mut errbuf = vec![0u8; p2::OUT_HEADER_SIZE];
            if let Ok(msg) = p2::parse_message(&req_buf[..n]) {
                let _ = p2::encode_reply(&mut errbuf, msg.header.unique, -oxidefs_kernel::errno::EIO, &[]);
            } else {
                let _ = p2::encode_reply(&mut errbuf, 1, -oxidefs_kernel::errno::EIO, &[]);
            }
            let _ = io.write_all(fd, &errbuf);
            continue;
        }
        let req = match p2::parse_message(&req_buf[..n]) {
            Ok(m) => m,
            Err(_) => {
                let mut errbuf = vec![0u8; p2::OUT_HEADER_SIZE];
                let _ = p2::encode_reply(&mut errbuf, 1, -oxidefs_kernel::errno::EINVAL, &[]);
                let _ = io.write_all(fd, &errbuf);
                continue;
            }
        };
        ctx.begin_request();
        let guard = DropGuard::new(ctx);
        let reply = full::data2::dispatch(&mut session, &req);
        if reply.err < 0 {
            ctx.record_error();
        }
        let mut outbuf = vec![0u8; p2::OUT_HEADER_SIZE + reply.payload.len()];
        let len = p2::encode_reply(&mut outbuf, req.header.unique, reply.err, &reply.payload);
        let _ = io.write_all(fd, &outbuf[..len]);
        drop(guard);
    }

    // Clean disconnect: the `Zfs` (and its writes) still live in the
    // session — hand it back so the caller can close it and commit (adopt
    // the superblock into the pool) if the dataset is in-pool.
    Ok(session)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_ioctl::IocCmd;
    use oxidefs_kernel::errno::{EIO, ENOENT, ENOSPC, EROFS};

    // ── fuse_errno ──────────────────────────────────────────────────

    #[test]
    fn fuse_errno_ok_is_zero() {
        assert_eq!(fuse_errno(Ok::<u32, Error>(42)), 0);
    }

    #[test]
    fn fuse_errno_maps_to_negative_errno() {
        assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -ENOSPC);
        assert_eq!(fuse_errno::<()>(Err(Error::NotFound)), -ENOENT);
        assert_eq!(fuse_errno::<()>(Err(Error::ReadOnly)), -EROFS);
    }

    // ── shared helpers ───────────────────────────────────────────────

    /// Build a `FuseContext` holding a single active pool named `name`.
    fn ctx_with_pool(name: &str) -> FuseContext {
        use oxidefs_core::pool::{Pool, PoolState, VdevChildConfig, VdevConfig, VdevKind};
        use oxidefs_core::vdev::{Vdev, VdevRole};
        use oxidefs_core::VdevId;
        use oxidefs_safe::{SafePool, SafeVdev};

        let ctx = FuseContext::default();
        let vdev = VdevConfig {
            id: VdevId::from_u64(1),
            kind: VdevKind::Single,
            children: vec![VdevChildConfig {
                path: format!("/dev/{name}0"),
                is_log: false,
                is_cache: false,
            }],
            path: format!("/dev/{name}0"),
        };
        let mut pool = Pool::new(PoolId::from_u64(1), name.to_string(), 0, vec![vdev]);
        pool.transition_to(PoolState::Active).unwrap();
        let _ = VdevRole::Data; // keep import used
        {
            let sp = SafePool::new(pool);
            let vdev = SafeVdev::new(Vdev::new(
                VdevId::from_u64(1),
                format!("/dev/{name}0"),
                VdevRole::Data,
            ));
            sp.push_vdev(oxidefs_kernel::sync::Arc::new(vdev));
            ctx.register_pool(sp);
        }
        ctx
    }

    // ── freeze-and-stop ──────────────────────────────────────────────

    #[test]
    fn freeze_and_stop_panic_hook_aborts_daemon() {
        // Integration: a panic in the daemon (simulated here and caught)
        // must leave the daemon aborted and its pool frozen — the
        // freeze-and-stop requirement end to end.
        let ctx = ctx_with_pool("tank"); // registered Active
        let shared = std::sync::Arc::new(ctx);
        oxidefs_server::install_freeze_and_stop_hook(&shared);

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("test: simulated unrecoverable engine failure");
        }));
        assert!(res.is_err(), "the simulated panic must fire");

        // The daemon is aborted with a conclusive reason…
        assert!(shared.is_aborted());
        assert!(shared
            .fatal_reason()
            .unwrap()
            .contains("simulated unrecoverable engine failure"));

        // …the pool holds its last correct state (frozen, terminal)…
        let tank = shared.get_pool("tank").unwrap();
        assert_eq!(tank.state(), oxidefs_core::pool::PoolState::Frozen);
        assert!(tank
            .transition_to(oxidefs_core::pool::PoolState::Active)
            .is_err());

        // …and dispatch now refuses everything with EIO.
        let msg = InMessage {
            header: InHeader {
                len: 40,
                opcode: protocol::OP_GETATTR,
                unique: 99,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Getattr),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = data::dispatch(&shared, &msg);
        assert_eq!(r.err, -(EIO as i32));
    }

    #[test]
    fn version_constants_are_sane() {
        assert!(version::KERNEL_MAJOR >= 7, "FUSE protocol too old");
        assert!(version::MAX_BUFFER_SIZE >= 1024 * 1024, "buffer too small");
        assert!(version::MAX_BACKGROUND >= 16, "background queue too small");
    }

    // ── re-exports ──────────────────────────────────────────────────

    #[test]
    fn reexports_resolve() {
        let _: PoolId = PoolId::from_u64(1);
        let _: DatasetId = DatasetId::from_u64(2);
        let _: VdevId = VdevId::from_u64(3);
        let _: ObjId = ObjId::from_u64(4);
        let _: Txg = Txg::from_u64(5);
        let _err: Error = Error::NotFound;
        let _ok: OxideResult<u32> = Ok(0);
        // Server-core context re-exports (stable public path).
        let _ctx: FuseContext = FuseContext::default();
    }

    // ── protocol wire-format round-trips ─────────────────────────────

    #[test]
    fn in_message_rejects_short_buffer() {
        let short = vec![0u8; protocol::IN_HEADER_SIZE - 1];
        assert!(protocol::InMessage::parse(&short).is_err());
    }

    #[test]
    fn encode_reply_roundtrip() {
        // Encode a payload-free reply and verify the OutHeader bytes.
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE];
        let n = match protocol::encode_reply(&mut out, 7, 0, &[]) {
            protocol::OxideResultEncoded::Ok(n) => n,
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        };
        assert_eq!(n, protocol::OUT_HEADER_SIZE);
        let len = u32::from_ne_bytes(out[0..4].try_into().unwrap());
        let err = i32::from_ne_bytes(out[4..8].try_into().unwrap());
        let unique = u64::from_ne_bytes(out[8..16].try_into().unwrap());
        assert_eq!(len as usize, protocol::OUT_HEADER_SIZE);
        assert_eq!(err, 0);
        assert_eq!(unique, 7);
    }

    #[test]
    fn encode_reply_carries_payload() {
        let payload = b"hello";
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE + payload.len()];
        let n = match protocol::encode_reply(&mut out, 3, -ENOENT, payload) {
            protocol::OxideResultEncoded::Ok(n) => n,
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        };
        assert_eq!(n, protocol::OUT_HEADER_SIZE + payload.len());
        let err = i32::from_ne_bytes(out[4..8].try_into().unwrap());
        assert_eq!(err, -ENOENT);
        assert_eq!(&out[protocol::OUT_HEADER_SIZE..], payload);
    }

    #[test]
    fn encode_reply_buffer_too_small() {
        let payload = b"abcdef";
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE]; // too small
        let res = protocol::encode_reply(&mut out, 1, 0, payload);
        assert!(matches!(res, protocol::OxideResultEncoded::BufferTooSmall));
    }

    #[test]
    fn encode_ioctl_reply_roundtrip() {
        let payload_json = r#"{"ok":true}"#;
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE + 4 + payload_json.len()];
        let n = match protocol::encode_ioctl_reply(&mut out, 99, IocCmd::PoolCreate, payload_json) {
            protocol::OxideResultEncoded::Ok(n) => n,
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        };
        assert_eq!(n, protocol::OUT_HEADER_SIZE + 4 + payload_json.len());
        let cmd = u32::from_ne_bytes(
            out[protocol::OUT_HEADER_SIZE..protocol::OUT_HEADER_SIZE + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cmd, 0x5a00);
        let json_back = std::str::from_utf8(&out[protocol::OUT_HEADER_SIZE + 4..]).unwrap();
        assert_eq!(json_back, payload_json);
    }

    // ── data-plane shim ──────────────────────────────────────────────

    #[test]
    fn data_create_write_read_roundtrip() {
        let ctx = ctx_with_pool("tank");
        let file_id = data::create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        let payload: Vec<u8> = (0..4096u16).map(|i| (i & 0xff) as u8).collect();
        let n = data::write(&ctx, file_id, &payload, 0).unwrap();
        assert_eq!(n, payload.len());
        assert!(data::read(&ctx, file_id, 0, 4096).is_ok());
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let ds = datasets
            .iter()
            .find(|d| d.name() == "tank/data")
            .expect("dataset tank/data not found");
        assert!(ds.lock().stats.referenced >= payload.len() as u64);
    }

    #[test]
    fn data_mkdir_unlink_roundtrip() {
        let ctx = ctx_with_pool("tank");
        data::mkdir(&ctx, "tank/dir", 0o040755).unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let has_dir = pool.datasets().iter().any(|d| d.name() == "tank/dir");
        assert!(has_dir, "tank/dir must be registered");
        data::unlink(&ctx, "tank/dir").unwrap();
        assert!(pool.datasets().is_empty());
    }

    #[test]
    fn data_getattr_statfs() {
        let ctx = ctx_with_pool("tank");
        assert!(data::getattr(&ctx, None, 0).is_ok());
        assert!(data::statfs(&ctx, None).is_ok());
    }
}
