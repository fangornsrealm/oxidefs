//! # oxidefs-fuse
//!
//! FUSE (Filesystem in Userspace) interface layer for OxideFS.
//!
//! This crate bridges the Linux FUSE kernel driver (which delivers
//! `read`, `write`, `lookup`, `getattr`, … syscalls via `/dev/fuse`)
//! to the safe, thread-safe Rust core in [`oxidefs_safe`] /
//! [`oxidefs_core`].
//!
//! ## Layered responsibilities
//!
//! | Layer | Crate | Role |
//! |---|---|---|
//! | 1. FUSE kernel driver | (Linux kernel) | Delivers FUSE requests via `/dev/fuse` |
//! | 2. **FUSE interface** | **`oxidefs-fuse`** (this crate) | Parses FUSE messages, dispatches to core, encodes replies |
//! | 3. Control-plane API | `oxidefs-ioctl` | `ZFS_IOC_*` command numbers + `IocCmd` enum |
//! | 4. Safe core | `oxidefs-safe` | Thread-safe pool / vdev / dataset model (`Arc<Mutex<…>>`) |
//! | 5. Data model | `oxidefs-core` | Types, error codes, C-ABI wire formats |
//!
//! ## Modules
//!
//! - [`context`] – [`FuseContext`]: per-connection state shared across all
//!   FUSE callbacks (pool registry, open file table, in-flight/error
//!   counters).
//! - [`protocol`] – the FUSE wire format: `#[repr(C)]` `InHeader` /
//!   `OutHeader`, `InMessage` / `OutMessage`, `Statfs`, the opcode
//!   constants, the `parse_message` / `encode_reply` helpers, and the
//!   `Stat` ↔ core `Dataset`/`Pool` conversion.
//! - [`control`] – [`dispatch_json`]: maps every [`IocCmd`] variant to the
//!   corresponding `SafePool` / `SafeVdev` / `SafeDataset` mutation.
//! - [`data`] – data-plane handlers (`getattr`, `statfs`, `setattr`,
//!   `open`, `release`, `read`, `write`, `create`, `mkdir`, `rmdir`,
//!   `unlink`).
//! - [`run`] – opens `/dev/fuse`, performs the `FUSE_INIT` handshake,
//!   and enters the main `read → dispatch → write` loop.
//!
//! ## Design invariants
//!
//! 1. **Safe by default.** All shared state is `Arc<Mutex<…>>`; `unsafe`
//!    is confined to the raw-pointer / byte-slice boundary in
//!    [`protocol`], and is annotated with `// SAFETY:` comments.
//! 2. **No `unwrap()` in non-test code.**
//! 3. **Error paths are uniform.** Every fallible handler returns
//!    `OxideResult<_>`; the reply encoder translates that into the
//!    negative-errno FUSE wire format via [`fuse_errno`].
//! 4. **Thread safety.** Every public type in this crate is
//!    `Send + Sync` so that multiple FUSE kernel worker threads can
//!    invoke handlers concurrently.
//!
//! ## Example (mock-fd pipe test, see `#[cfg(test)]` at the bottom)
//!
//! ```ignore
//! use oxidefs_fuse::context::FuseContext;
//! use oxidefs_fuse::{protocol, run};
//!
//! let ctx = FuseContext::default();
//! let mut buf = vec![0u8; 4096];
//! // write FUSE_INIT to the pipe, then:
//! let req = protocol::parse_message(&buf).unwrap();
//! let reply = protocol::encode_reply(ctx.inflight_count(), &req, Ok(0), &[]);
//! // write reply back to the pipe; read; verify out_header.error == 0
//! ```
//!
//! ## Safety notes
//!
//! FUSE callbacks may be invoked concurrently from multiple kernel
//! threads (one per in-flight request). All shared state accessed by the
//! callbacks is guarded by interior mutability (via `Arc<Mutex<…>>`),
//! and raw-pointer access into the C-ABI wire types is confined to the
//! `protocol` module and is `unsafe`-annotated with a `// SAFETY:`
//! comment at each site.

pub mod context;
pub mod control;
pub mod data;
pub mod engine;
pub mod protocol;
pub mod spa_engine;

// Re-export the core types that FUSE callbacks return / consume, so
// downstream callers can `use oxidefs_fuse::{Error, OxideResult, …}`
// without a second `oxidefs_core` import.
pub use oxidefs_core::{DatasetId, Error, ObjId, OxideResult, PoolId, Txg, VdevId};

// Re-export the nvpair type so engine callers (the `opool` CLI)
// can name `SpaPool::tryimport`'s candidate lists without a second
// `oxidefs_nvpair` import.
pub use oxidefs_nvpair::Nvlist;

// Re-export the control-plane command identifiers so that the dispatch
// table in `control` can be written as a match over
// `IocCmd::PoolCreate` etc. without importing `oxidefs_ioctl` directly
// at every call site.
pub use oxidefs_ioctl::IocCmd;

pub use context::{FileId, FuseContext, OpenFile};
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
/// assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -libc::ENOSPC);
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
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fuse_dev: "/dev/fuse",
            treat_disconnect_as_ok: true,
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
/// with the freeze-and-stop handler ([`install_freeze_and_stop_hook`]):
/// any panic in the daemon logs a conclusive message, freezes every
/// registered pool in its last correct state, and leaves the daemon in
/// an aborted state (all I/O refused with `EIO`).
pub fn run(ctx: FuseContext) -> OxideResult<()> {
    run_with_options(ctx, RunOptions::default())
}

/// Install the daemon's freeze-and-stop panic handler (the userspace half
/// of the "freeze and stop" requirement).
///
/// Replaces the process-wide `std::panic` hook with one that, on **any**
/// panic:
///
/// 1. emits a conclusive fatal message (the `log` facade **and** stderr,
///    so it survives even if no logger is installed — in the FUSE daemon
///    stderr is the system log),
/// 2. calls [`FuseContext::abort_all_pools`] — the daemon becomes aborted
///    (every later `dispatch` is refused with `EIO`) and each registered
///    pool transitions to its terminal `Frozen` state, holding its last
///    correct state, and
/// 3. lets the normal unwind/abort proceed (the "safe stop" itself: the
///    panicking thread dies and the FUSE mount stops serving the client).
///
/// The in-kernel counterpart lives in the kernel module's own
/// `#[panic_handler]` (a handler can only be defined in the final binary),
/// which must do the same: log the message, freeze the registered pools
/// (via `oxidefs_kmod_adapter::OxidefsContext::abort`), and stop.
///
/// # Note
///
/// This is a process-wide override: calling it twice (for example from
/// another crate) replaces the previous handler. It must be called with
/// the same context the daemon loop will dispatch with.
pub fn install_freeze_and_stop_hook(shared: &std::sync::Arc<FuseContext>) {
    let shared = std::sync::Arc::clone(shared);
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let loc = info
            .location()
            .map(std::string::ToString::to_string)
            .unwrap_or_else(|| "<unknown location>".to_string());
        let reason = format!("panic at {loc}: {payload}");
        // `log` first (journald / configured sink), then stderr so the
        // message is conclusive even without a logger in this process.
        log::error!("oxidefs_fuse: FATAL — {reason}; freezing all pools in their last correct state (subsequent I/O will be refused with EIO)");
        eprintln!("oxidefs_fuse: FATAL — {reason}; freezing all pools in their last correct state (subsequent I/O will be refused with EIO)");
        shared.abort_all_pools(&reason);
    }));
}

/// Internal: enter the message loop with explicit options.
fn run_with_options(ctx: FuseContext, opts: RunOptions) -> OxideResult<()> {
    use std::os::unix::io::RawFd;

    // Freeze-and-stop: a panic anywhere in this process is a fatal event.
    // Install the handler (shared through an `Arc` so it outlives this
    // frame) before any I/O can be in flight.
    let shared = std::sync::Arc::new(ctx);
    install_freeze_and_stop_hook(&shared);
    // All later uses are read-only through the shared context.
    let ctx: &FuseContext = &*shared;

    // ── Open /dev/fuse ───────────────────────────────────────────────
    let fd: RawFd = unsafe {
        // SAFETY: `opts.fuse_dev` is a static NUL-terminated C string.
        let c_path = std::ffi::CString::new(opts.fuse_dev).map_err(|_| Error::InvalidArgument)?;
        let r = libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if r < 0 {
            return Err(Error::from_errno(
                std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::ENXIO),
            )
            .unwrap_or(Error::Io));
        }
        r
    };

    // ── FUSE_INIT handshake ──────────────────────────────────────────
    // The kernel writes a FUSE_INIT request to the fd; we read it,
    // negotiate, and write the reply.
    let mut init_buf = vec![0u8; 4096];
    let n = read_n(fd, &mut init_buf, "FUSE_INIT")?;
    let req = InMessage::parse(&init_buf[..n])?;
    if req.header.opcode != protocol::OP_INIT {
        let _ = unsafe { libc::close(fd) };
        return Err(Error::InvalidArgument);
    }
    let negotiated = match &req.payload {
        Some(Message::Init(init)) => init,
        _ => {
            let _ = unsafe { libc::close(fd) };
            return Err(Error::InvalidArgument);
        }
    };
    if negotiated.major < version::KERNEL_MAJOR {
        let _ = unsafe { libc::close(fd) };
        return Err(Error::NotSupported);
    }

    // Dispatch the INIT through the data-plane dispatcher, which
    // returns a `DataReply` with the encoded `InitReply` payload.
    let data_reply = data::dispatch(&ctx, &req);
    let mut outbuf = vec![0u8; protocol::OUT_HEADER_SIZE + data_reply.payload.len()];
    match protocol::encode_reply(
        &mut outbuf,
        req.header.unique,
        data_reply.err,
        &data_reply.payload,
    ) {
        OxideResultEncoded::Ok(len) => {
            write_all(fd, &outbuf[..len])?;
        }
        OxideResultEncoded::BufferTooSmall => {
            let _ = unsafe { libc::close(fd) };
            return Err(Error::InvalidArgument);
        }
    }

    // ── Main loop ────────────────────────────────────────────────────
    let mut req_buf = vec![0u8; protocol::MAX_MSG_SIZE];
    loop {
        let n = read_n(fd, &mut req_buf, "request")?;
        if n == 0 {
            // EOF: the kernel has disconnected (fusermount -u).
            let _ = unsafe { libc::close(fd) };
            return Ok(());
        }
        let req = match InMessage::parse(&req_buf[..n]) {
            Ok(m) => m,
            Err(_) => {
                // Malformed message: reply with EINVAL and continue.
                let mut errbuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                match protocol::encode_reply(&mut errbuf, 1, -libc::EINVAL as i32, &[]) {
                    OxideResultEncoded::Ok(len) => {
                        let _ = write_all(fd, &errbuf[..len]);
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
                let _ = write_all(fd, &outbuf[..len]);
            }
            OxideResultEncoded::BufferTooSmall => {
                // The payload was too large to fit; reply with EIO.
                let mut ebuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                if let OxideResultEncoded::Ok(elen) =
                    protocol::encode_reply(&mut ebuf, req.header.unique, -libc::EIO as i32, &[])
                {
                    let _ = write_all(fd, &ebuf[..elen]);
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

/// Read exactly `buf.len()` bytes from `fd` (or until EOF/error).
fn read_n(fd: i32, buf: &mut [u8], _what: &str) -> OxideResult<usize> {
    loop {
        let r = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if r >= 0 {
            return Ok(r as usize);
        }
        let e = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        match e {
            libc::EINTR => continue,
            libc::ECONNABORTED => return Ok(0),
            _ => {
                return Err(Error::from_errno(e)
                    .unwrap_or_else(|| Error::Other(format!("read failed with errno {e}"))))
            }
        }
    }
}

/// Write all bytes of `buf` to `fd`, retrying on partial writes.
fn write_all(fd: i32, buf: &[u8]) -> OxideResult<()> {
    let mut off = 0usize;
    while off < buf.len() {
        let r = unsafe { libc::write(fd, buf[off..].as_ptr() as *const _, buf.len() - off) };
        if r >= 0 {
            off += r as usize;
            continue;
        }
        let e = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if e == libc::EINTR {
            continue;
        }
        return Err(Error::from_errno(e)
            .unwrap_or_else(|| Error::Other(format!("write failed with errno {e}"))));
    }
    Ok(())
}

// (stale helpers removed — use `protocol::encode_reply` directly)

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── fuse_errno ──────────────────────────────────────────────────

    #[test]
    fn fuse_errno_ok_is_zero() {
        assert_eq!(fuse_errno(Ok::<u32, Error>(42)), 0);
    }

    #[test]
    fn fuse_errno_maps_to_negative_errno() {
        assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -libc::ENOSPC);
        assert_eq!(fuse_errno::<()>(Err(Error::NotFound)), -libc::ENOENT);
        assert_eq!(fuse_errno::<()>(Err(Error::ReadOnly)), -libc::EROFS);
    }

    // ── context ─────────────────────────────────────────────────────

    #[test]
    fn fuse_context_counters() {
        let ctx = FuseContext::default();
        assert_eq!(ctx.inflight_count(), 0);
        assert_eq!(ctx.total_errors(), 0);

        ctx.begin_request();
        ctx.begin_request();
        assert_eq!(ctx.inflight_count(), 2);

        ctx.record_error();
        assert_eq!(ctx.total_errors(), 1);

        ctx.end_request();
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 0);
    }

    #[test]
    fn fuse_context_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FuseContext>();
    }

    #[test]
    fn freeze_and_stop_panic_hook_aborts_daemon() {
        // Integration: a panic in the daemon (simulated here and caught)
        // must leave the daemon aborted and its pool frozen — the
        // freeze-and-stop requirement end to end.
        let ctx = ctx_with_pool("tank"); // registered Active
        let shared = std::sync::Arc::new(ctx);
        install_freeze_and_stop_hook(&shared);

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
        assert_eq!(tank.state(), PoolState::Frozen);
        assert!(tank.transition_to(PoolState::Active).is_err());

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
        assert_eq!(r.err, -(libc::EIO as i32));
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
        let n = match protocol::encode_reply(&mut out, 3, -libc::ENOENT, payload) {
            protocol::OxideResultEncoded::Ok(n) => n,
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        };
        assert_eq!(n, protocol::OUT_HEADER_SIZE + payload.len());
        let err = i32::from_ne_bytes(out[4..8].try_into().unwrap());
        assert_eq!(err, -libc::ENOENT);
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

    // ── control-plane dispatch (one test per supported IocCmd) ──────

    use oxidefs_core::pool::{Pool, PoolState, VdevChildConfig, VdevConfig, VdevKind};
    use oxidefs_core::vdev::Vdev;
    use oxidefs_core::vdev::VdevRole;
    use oxidefs_core::VdevId;
    use oxidefs_safe::SafePool;
    use oxidefs_safe::SafeVdev;

    /// Build a `FuseContext` holding a single active pool named `name`.
    fn ctx_with_pool(name: &str) -> FuseContext {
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

    fn dispatch(
        ctx: &FuseContext,
        cmd: IocCmd,
        payload: serde_json::Value,
    ) -> OxideResult<control::DispatchResult> {
        let s = payload.to_string();
        control::dispatch_control(ctx, cmd, &s)
    }

    #[test]
    fn dispatch_pool_create_registers() {
        let ctx = FuseContext::default();
        let payload = serde_json::json!({
            "name": "tank",
            "vdevs": [{ "kind": "single", "paths": ["/dev/sda"], "parity": 0, "is_log": false, "is_cache": false }],
            "force": false,
            "properties": [],
            "alt_paths": []
        });
        dispatch(&ctx, IocCmd::PoolCreate, payload).unwrap();
        let p = ctx.get_pool("tank").unwrap();
        assert_eq!(p.state(), PoolState::Active);
        assert_eq!(p.vdevs().len(), 1);
        // Idempotency: a second create of the same pool must fail.
        let again = dispatch(
            &ctx,
            IocCmd::PoolCreate,
            serde_json::json!({
                "name": "tank",
                "vdevs": [],
                "force": false,
                "properties": [],
                "alt_paths": []
            }),
        );
        assert!(matches!(again, Err(Error::AlreadyExists)));
    }

    #[test]
    fn dispatch_pool_destroy() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::PoolDestroy,
            serde_json::json!({"name":"tank"}),
        )
        .unwrap();
        assert!(ctx.get_pool("tank").is_none(), "pool must be removed");
    }

    #[test]
    fn dispatch_pool_export_import_cycle() {
        let ctx = ctx_with_pool("tank");
        dispatch(&ctx, IocCmd::PoolExport, serde_json::json!({"name":"tank"})).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Exported);
        dispatch(&ctx, IocCmd::PoolImport, serde_json::json!({"name":"tank","readonly":false,"force":false,"alt_root":"/","hostid":0})).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Active);
    }

    #[test]
    fn dispatch_pool_scrub_increments() {
        let ctx = ctx_with_pool("tank");
        let before = ctx.get_pool("tank").unwrap().lock().stats.scrub_count;
        dispatch(&ctx, IocCmd::PoolScrub, serde_json::json!({"name":"tank"})).unwrap();
        let after = ctx.get_pool("tank").unwrap().lock().stats.scrub_count;
        assert!(after > before, "scrub_count must increase");
    }

    #[test]
    fn dispatch_pool_stats() {
        let ctx = ctx_with_pool("tank");
        let r = dispatch(&ctx, IocCmd::PoolStats, serde_json::json!({"name":"tank"})).unwrap();
        assert_eq!(r.cmd_num, IocCmd::PoolStats.to_u32());
        assert!(!r.payload.is_empty());
    }

    #[test]
    fn dispatch_pool_configs() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::PoolConfigs,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_unsupported_commands_report_not_supported() {
        let ctx = ctx_with_pool("tank");
        for cmd in [
            IocCmd::PoolScan,
            IocCmd::PoolFreeze,
            IocCmd::PoolUpgrade,
            IocCmd::PoolGetHistory,
            IocCmd::PoolCheckpoint,
            IocCmd::PoolDiscardCheckpoint,
            IocCmd::PoolInitialize,
            IocCmd::PoolTrim,
            IocCmd::PoolPrefetch,
            IocCmd::PoolReguid,
            IocCmd::PoolReopen,
            IocCmd::PoolSync,
            IocCmd::PoolWait,
            IocCmd::PoolCondense,
            IocCmd::PoolDdtPrune,
            IocCmd::VdevDetach,
            IocCmd::VdevSetPath,
            IocCmd::VdevSetFru,
            IocCmd::VdevSplit,
            IocCmd::Clear,
            IocCmd::ErrorLog,
            IocCmd::ObjsetZplProps,
            IocCmd::ObjToStats,
            IocCmd::SpaceSnaps,
            IocCmd::SendProgress,
            IocCmd::SendSpace,
        ] {
            let res = dispatch(&ctx, cmd, serde_json::json!({"name":"tank"}));
            assert!(
                matches!(res, Err(Error::NotSupported)),
                "{:?} should be NotSupported, got {res:?}",
                cmd
            );
        }
    }

    #[test]
    fn dispatch_vdev_add() {
        let ctx = ctx_with_pool("tank");
        let before = ctx.get_pool("tank").unwrap().vdevs().len();
        dispatch(
            &ctx,
            IocCmd::VdevAdd,
            serde_json::json!({"name":"tank","path":"/dev/sdz"}),
        )
        .unwrap();
        let after = ctx.get_pool("tank").unwrap().vdevs().len();
        assert_eq!(after, before + 1, "vdev add must grow the vdev list");
    }

    #[test]
    fn dispatch_vdev_attach_grows_children() {
        let ctx = ctx_with_pool("tank");
        let before = ctx
            .get_pool("tank")
            .unwrap()
            .vdevs()
            .first()
            .map(|v| v.children().len())
            .unwrap_or(0);
        dispatch(
            &ctx,
            IocCmd::VdevAttach,
            serde_json::json!({"name":"tank","path":"/dev/sdz"}),
        )
        .unwrap();
        let after = ctx
            .get_pool("tank")
            .unwrap()
            .vdevs()
            .first()
            .map(|v| v.children().len())
            .unwrap_or(0);
        assert_eq!(after, before + 1, "attach must grow the vdev's children");
    }

    #[test]
    fn dispatch_vdev_setstate() {
        let ctx = ctx_with_pool("tank");
        let r = dispatch(
            &ctx,
            IocCmd::VdevSetState,
            serde_json::json!({"name":"tank","state":"offline"}),
        )
        .unwrap();
        assert_eq!(r.cmd_num, IocCmd::VdevSetState.to_u32());
    }

    #[test]
    fn dispatch_vdev_getprop_getprops() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::VdevGetProp,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::VdevGetProps,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_pool_setprops_getprops() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","props":{"comment":"hello"}})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::PoolGetProps,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_create_dataset() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let found = datasets.iter().find(|d| d.name() == "tank/data");
        assert!(found.is_some(), "dataset tank/data must be registered");
    }

    #[test]
    fn dispatch_destroy_dataset() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let before = pool.datasets().len();
        dispatch(
            &ctx,
            IocCmd::Destroy,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert_eq!(before, 1, "create should have registered one dataset");
    }

    #[test]
    fn dispatch_snapshot_registers() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let before = pool.datasets().len();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        let after = ctx.get_pool("tank").unwrap().datasets().len();
        assert_eq!(
            after,
            before + 1,
            "snapshot must be registered as a dataset"
        );
    }

    #[test]
    fn dispatch_clone_registers() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Clone,
            serde_json::json!({"snapshot":"tank/data@snap1","clone":"tank/clone1"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let clone = datasets.iter().find(|d| d.name() == "tank/clone1");
        assert!(clone.is_some(), "clone tank/clone1 must be registered");
    }

    #[test]
    fn dispatch_rollback() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Rollback,
            serde_json::json!({"name":"tank/data@snap1"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_rename() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Rename,
            serde_json::json!({"old":"tank/data","new":"tank/data2"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_destroysnaps_tmsnapshot() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::DestroySnaps,
            serde_json::json!({"name":"tank/data@snap1"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::TmpSnapshot,
            serde_json::json!({"name":"tank/data"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_setprop_inherit() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::SetProp,
            serde_json::json!({"name":"tank/data","property":"compression","value":"lz4"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::InheritProp,
            serde_json::json!({"name":"tank/data","property":"compression"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_objset_stats() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let r = dispatch(
            &ctx,
            IocCmd::ObjsetStats,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert_eq!(r.cmd_num, IocCmd::ObjsetStats.to_u32());
        let v: serde_json::Value = serde_json::from_str(&r.payload).unwrap();
        assert_eq!(v["name"], "tank/data");
    }

    #[test]
    fn dispatch_datasetlistnext_snapshotlistnext() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::DatasetListNext,
            serde_json::json!({"pool":"tank"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::SnapshotListNext,
            serde_json::json!({"name":"tank/data"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_send() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Send,
            serde_json::json!({"dataset":"tank/data"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::SendNew,
            serde_json::json!({"dataset":"tank/data"})
        )
        .is_ok());
    }

    // ── data handlers (create / write / mkdir / getattr) ─────────────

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
