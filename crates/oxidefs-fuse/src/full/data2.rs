// SPDX-License-Identifier: MIT OR Apache-2.0
//! The full-driver dispatch: maps each parsed FUSE message to the
//! [`FuseSession`] method and shapes the [`DataReply2`].
//!
//! This is the replacement for the legacy [`crate::data::dispatch`] —
//! it speaks the canonical wire format ([`super::protocol2`]) and talks
//! to the `Zfs` engine through the [`FuseSession`].

use oxidefs_core::Error;
use oxidefs_kernel::errno::ENOSYS;

use super::protocol2::{InMessage, Message};
use super::session::{FuseSession, Reply};

/// The reply produced by dispatching one full-driver FUSE request.
///
/// The run loop feeds `err` and `payload` to
/// [`protocol2::encode_reply`] to build the wire-format response.
#[derive(Debug)]
pub struct DataReply2 {
    /// FUSE reply `error` field (`0` = success, negative errno otherwise).
    pub err: i32,
    /// Encoded reply payload (after the `fuse_out_header`).
    pub payload: Vec<u8>,
}

impl DataReply2 {
    /// A success reply with no payload.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            err: 0,
            payload: Vec::new(),
        }
    }

    /// An error reply (no payload).
    #[must_use]
    pub fn err(errno: i32) -> Self {
        Self {
            err: -errno,
            payload: Vec::new(),
        }
    }
}

/// Dispatch one parsed FUSE message to the session.
///
/// Opcodes the engine does not support (yet) reply with `-ENOSYS` (see
/// the plan: `FUSE_READLINK`, `FUSE_SYMLINK`, `FUSE_MKNOD`, the POSIX
/// locks, `FUSE_POLL`, `FUSE_IOCTL`, the DAX ops, `FUSE_STATX`,
/// `FUSE_COPY_FILE_RANGE`, `FUSE_TMPFILE`). `FUSE_FALLOCATE` is a
/// no-op success.
#[must_use]
pub fn dispatch(session: &mut FuseSession, msg: &InMessage) -> DataReply2 {
    let r = match &msg.payload {
        // ── metadata ────────────────────────────────────────────────
        Message::Init(init) => session.init(init),
        Message::Lookup => match &msg.name {
            Some(name) => session.lookup(msg.header.nodeid, name),
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Forget(node) => session.forget(node.nodeid, node.nlookup),
        Message::Getattr(_) => session.getattr(msg.header.nodeid),
        Message::Setattr(s) => session.setattr(
            msg.header.nodeid,
            s.valid,
            s.size,
            s.mode,
            s.uid,
            s.gid,
            s.atime,
            s.mtime,
        ),
        Message::Mkdir(m) => match &msg.name {
            Some(name) => session.mkdir(msg.header.nodeid, name, m.mode, m.umask),
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Unlink => match &msg.name {
            Some(name) => session.unlink(msg.header.nodeid, name),
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Rmdir => match &msg.name {
            Some(name) => session.rmdir(msg.header.nodeid, name),
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Rename(_) => match (&msg.name, &msg.name2) {
            (Some(old), Some(new)) => {
                let newdir = match &msg.payload {
                    Message::Rename(r) => r.newdir,
                    _ => 0,
                };
                session.rename(msg.header.nodeid, old, newdir, new)
            }
            _ => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Rename2(r) => match (&msg.name, &msg.name2) {
            (Some(old), Some(new)) => session.rename(msg.header.nodeid, old, r.newdir, new),
            _ => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Link(l) => match &msg.name {
            Some(name) => session.link(l.oldnodeid, msg.header.nodeid, name),
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::Access(a) => session.access(msg.header.nodeid, a.mask),
        Message::Statfs => session.statfs(),

        // ── data path ───────────────────────────────────────────────
        Message::Open(o) => session.open(msg.header.nodeid, o.flags),
        Message::Read(r) => session.read(r.fh, r.offset, r.size as u64),
        Message::Write(w) => {
            let r = session.write(w.fh, w.offset, &msg.raw);
            if let Err(ref e) = r {
                log::warn!("fusefull: WRITE fh={} offset={} len={} → {e:?}", w.fh, w.offset, msg.raw.len());
            }
            r
        }
        Message::Release(r) => session.release(r.fh),
        Message::Fsync(r) => session.fsync(r.fh),
        Message::Flush(r) => session.flush(r.fh),
        Message::Fallocate(f) => session.fallocate(f.fh, f.offset, f.length, f.mode),
        Message::Lseek(l) => session.lseek(l.fh, l.offset, l.whence),

        // ── directory stream ────────────────────────────────────────
        Message::Opendir(o) => session.opendir(msg.header.nodeid, o.flags),
        Message::Readdir(r) => session.readdir(r.fh, r.offset),
        Message::Releasedir(r) => session.releasedir(r.fh),
        Message::Fsyncdir(r) => session.fsyncdir(r.fh),

        // ── create / teardown ───────────────────────────────────────
        Message::Create(c) => match &msg.name {
            Some(name) => {
                let r = session.create(msg.header.nodeid, name, c.mode, c.umask, c.flags);
                if let Err(ref e) = r {
                    log::warn!("fusefull: CREATE nodeid={} name={} mode={:#o} → {e:?}", msg.header.nodeid, name, c.mode);
                }
                r
            }
            None => Err(oxidefs_core::Error::InvalidArgument),
        },
        Message::BatchForget(_, nodes) => session.batch_forget(nodes),
        Message::Destroy => session.destroy(),

        // ── not (yet) supported by the engine ───────────────────────
        Message::Readlink
        | Message::Symlink
        | Message::Mknod(_)
        | Message::Setxattr(_)
        | Message::Getxattr(_)
        | Message::Listxattr(_)
        | Message::Removexattr
        | Message::Ioctl
        | Message::Poll
        | Message::Readdirplus
        | Message::Setupmapping
        | Message::Removemapping
        | Message::Syncfs
        | Message::Tmpfile
        | Message::Statx
        | Message::CopyFileRange(_)
        | Message::CopyFileRange64(_) => Err(oxidefs_core::Error::NotSupported),

        // ── protocol housekeeping (no engine work) ─────────────────
        // INTERRUPT: the kernel may send it for any request; we are
        // single-threaded and synchronous, so there is nothing to
        // cancel — ack it.
        Message::Interrupt => Ok(Reply::None),
        // BMAP: block mapping is not exposed; ENOSYS is the correct
        // reply (the kernel falls back to its own accounting).
        Message::Bmap => Err(oxidefs_core::Error::NotSupported),
        // Unknown opcode: ENOSYS (the kernel will not retry it).
        Message::Unknown { .. } => Err(oxidefs_core::Error::NotSupported),
    };

    match r {
        Ok(reply) => DataReply2 {
            err: 0,
            payload: reply.to_bytes(),
        },
        // `Error::NotSupported` (the engine's "not yet" signal) is reported
        // to FUSE as `-ENOSYS` (38) — the kernel's standard "this operation
        // is not implemented" answer — rather than the engine's raw mapping
        // to `EOPNOTSUPP` (95).
        Err(e) if matches!(e, Error::NotSupported) => DataReply2::err(ENOSYS),
        Err(e) => DataReply2::err(e.to_errno()),
    }
}
