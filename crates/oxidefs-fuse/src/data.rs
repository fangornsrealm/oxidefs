//! Data-plane handlers for the OxideFS FUSE bridge.
//!
//! These functions map the FUSE data-path opcodes (`getattr`, `statfs`,
//! `setattr`, `open`, `create`, `read`, `write`, `release`, `mkdir`,
//! `rmdir`, `unlink`, `rename`) onto the safe core model
//! (`SafePool` / `SafeDataset`).
//!
//! ## MVP simplifications
//!
//! * A FUSE "file" maps 1:1 onto a dataset (the Phase 3 model has no
//!   per-inode object tree yet). `open`/`create` therefore resolve a
//!   dataset *name* and register an entry in the `FuseContext` open-file
//!   table.
//! * `write` accounts bytes by growing the owning dataset's
//!   `stats.referenced` to `max(referenced, offset + len)`; `read`
//!   validates the handle and returns an empty payload (the in-memory
//!   MVP does not store file bodies).
//! * `rename` is accepted and no-oped (tracked through the control
//!   plane's `IocCmd::Rename` semantics in the reply).
//!
//! The [`dispatch`] function is the single entry point used by the
//! main message loop in [`crate::run_with_options`]: it consumes a
//! parsed [`InMessage`] and produces a [`DataReply`] carrying the
//! negative-errno result code plus an optional encoded reply payload
//! (`Stat` / `Statfs` / `OpenReply` / raw data bytes).

use oxidefs_kernel::errno;
use oxidefs_kernel::sync::Arc;

use oxidefs_core::dataset::{Dataset, DatasetType};
use oxidefs_core::{DatasetId, Error, OxideResult};
use oxidefs_safe::SafeDataset;
use oxidefs_server::context::{FileId, FuseContext};

use crate::protocol::{self, InMessage, Message};

/// Inode number assigned to the pool root directory.
///
/// Matches the FUSE convention where the root has node ID `1`.
pub const ROOT_INO: u64 = 1;

// ─────────────────────────────────────────────────────────────────────
// Result type
// ─────────────────────────────────────────────────────────────────────

/// The reply produced by dispatching one FUSE data-plane request.
///
/// The main loop in `crate::run_with_options` feeds `err` and `payload`
/// to [`protocol::encode_reply`] to build the wire-format response.
#[derive(Debug)]
pub struct DataReply {
    /// FUSE reply `error` field (`0` = success, negative errno otherwise).
    pub err: i32,
    /// Encoded reply payload (e.g. `Stat`, `Statfs`, `OpenReply`).
    ///
    /// Empty for opcodes that carry no payload (e.g. `SETATTR`, `UNLINK`).
    pub payload: Vec<u8>,
}

impl DataReply {
    /// A success reply with no payload.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            err: 0,
            payload: Vec::new(),
        }
    }

    /// A success reply with an encoded payload.
    #[must_use]
    pub fn ok_with(payload: Vec<u8>) -> Self {
        Self { err: 0, payload }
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

// ─────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────

/// Extract the pool name (first `pool/fs` component) from a dataset name.
fn pool_name_of(name: &str) -> &str {
    name.split('/').next().unwrap_or(name)
}

/// Resolve a dataset by full name from the pool registry.
fn find_dataset(ctx: &FuseContext, name: &str) -> OxideResult<Arc<SafeDataset>> {
    let pool_name = pool_name_of(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;
    let ds = pool
        .datasets()
        .iter()
        .find(|d| d.name() == name)
        .cloned()
        .ok_or(Error::DatasetNotFound)?;
    Ok(ds)
}

/// Create a dataset (and register it in the pool) if it does not yet
/// exist. Reuses the existing dataset on subsequent calls (idempotent,
/// matching POSIX `mkdir` semantics where creating an existing directory
/// is a no-op).
fn ensure_dataset(
    ctx: &FuseContext,
    name: &str,
    kind: DatasetType,
) -> OxideResult<Arc<SafeDataset>> {
    if let Ok(existing) = find_dataset(ctx, name) {
        return Ok(existing);
    }
    let pool_name = pool_name_of(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    // Deterministic stand-in dataset ID: FNV-1a hash of the name.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in name.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let ds_id = 1_000 + (h % 1_000_000);

    let ds = Dataset::new(
        DatasetId::from_u64(ds_id),
        name.to_string(),
        pool.id(),
        kind,
    );
    let arc = Arc::new(SafeDataset::new(ds));
    pool.push_dataset(arc.clone());
    Ok(arc)
}

// ─────────────────────────────────────────────────────────────────────
// Data-plane handlers
// ─────────────────────────────────────────────────────────────────────

/// `FUSE_GETATTR` — return attributes for a node.
///
/// * `name` – the dataset name, or `None` for the root.
/// * `_flags` – the `FUSE_GETATTR` flags (ignored in the MVP).
///
/// Returns the encoded [`protocol::Stat`] bytes.
pub fn getattr(ctx: &FuseContext, name: Option<&str>, _flags: u32) -> OxideResult<Vec<u8>> {
    match name {
        None => {
            let stat = match ctx.pool_names().into_iter().next() {
                Some(pname) => {
                    let pool = ctx.get_pool(&pname).expect("pool just listed");
                    let p = pool.lock();
                    protocol::Stat::from_pool(&p)
                }
                None => protocol::Stat {
                    st_ino: ROOT_INO,
                    st_mode: 0o040_755,
                    st_nlink: 2,
                    st_size: 4096,
                    st_blksize: 4096,
                    st_blocks: 8,
                    ..Default::default()
                },
            };
            let mut buf = vec![0u8; protocol::Stat::SIZE];
            stat.to_bytes(&mut buf);
            Ok(buf)
        }
        Some(name) => {
            let ds = find_dataset(ctx, name)?;
            let d = ds.lock();
            let stat = protocol::Stat::from_dataset(&d);
            let mut buf = vec![0u8; protocol::Stat::SIZE];
            stat.to_bytes(&mut buf);
            Ok(buf)
        }
    }
}

/// `FUSE_STATFS` — return filesystem statistics.
///
/// * `name` – dataset name, or `None` for the root.
pub fn statfs(ctx: &FuseContext, name: Option<&str>) -> OxideResult<Vec<u8>> {
    let s = match name {
        None => {
            let pname = ctx
                .pool_names()
                .into_iter()
                .next()
                .ok_or(Error::PoolNotFound)?;
            let pool = ctx.get_pool(&pname).expect("pool just listed");
            let p = pool.lock();
            protocol::Statfs::from_pool(&p)
        }
        Some(name) => {
            let ds = find_dataset(ctx, name)?;
            let d = ds.lock();
            protocol::Statfs::from_dataset(&d)
        }
    };
    let mut buf = vec![0u8; protocol::Statfs::SIZE];
    s.to_bytes(&mut buf);
    Ok(buf)
}

/// `FUSE_SETATTR` — change attributes.
///
/// The MVP rejects size changes on the root (`EROFS`) and accepts all
/// other attribute updates as no-ops.
pub fn setattr(
    ctx: &FuseContext,
    name: Option<&str>,
    payload: &protocol::SetattrIn,
) -> OxideResult<()> {
    match name {
        None => {
            // FUSE_SET_ATTR_SIZE is bit 1 of the `valid` mask.
            if payload.valid & (1 << 1) != 0 {
                return Err(Error::ReadOnly);
            }
            let _ = ctx;
            Ok(())
        }
        Some(name) => {
            find_dataset(ctx, name)?;
            Ok(())
        }
    }
}

/// `FUSE_OPEN` — register an open-file handle for the named dataset.
pub fn open(ctx: &FuseContext, _node: u64, name: Option<&str>) -> OxideResult<FileId> {
    let name = name.ok_or(Error::InvalidArgument)?;
    let ds = find_dataset(ctx, name)?;
    Ok(ctx.open_file(ds))
}

/// `FUSE_CREATE` — create the dataset (if needed) and open it.
///
/// Returns the freshly allocated file handle.
pub fn create(
    ctx: &FuseContext,
    _node: u64,
    name: Option<&str>,
    _mode: u32,
) -> OxideResult<FileId> {
    let name = name.ok_or(Error::InvalidArgument)?;
    let ds = ensure_dataset(ctx, name, DatasetType::Filesystem)?;
    Ok(ctx.open_file(ds))
}

/// `FUSE_READ` — validate the handle.
///
/// The MVP does not store file bodies, so the reply payload is empty.
pub fn read(ctx: &FuseContext, fh: FileId, _offset: u64, _size: u32) -> OxideResult<Vec<u8>> {
    let _of = ctx.get_open_file(fh).ok_or(Error::NotFound)?;
    Ok(Vec::new())
}

/// `FUSE_WRITE` — account `payload.len()` bytes at `offset`.
///
/// Grows the owning dataset's `stats.referenced` to at least
/// `offset + len` (byte accounting for the in-memory MVP).
pub fn write(ctx: &FuseContext, fh: FileId, payload: &[u8], offset: u64) -> OxideResult<usize> {
    let of = ctx.get_open_file(fh).ok_or(Error::NotFound)?;
    let end = offset
        .checked_add(payload.len() as u64)
        .ok_or(Error::NoSpaceLeft)?;
    {
        let mut d = of.dataset.lock();
        if d.stats.referenced < end {
            d.stats.referenced = end;
        }
    }
    Ok(payload.len())
}

/// `FUSE_RELEASE` — drop the open-file handle.
///
/// Returns `true` if a handle was actually removed (the kernel sends
/// `release` even for failed `open`s, so a missing handle is not an
/// error).
pub fn release(ctx: &FuseContext, fh: FileId) -> OxideResult<bool> {
    Ok(ctx.close_file(fh))
}

/// `FUSE_MKDIR` — create a filesystem dataset under the pool.
pub fn mkdir(ctx: &FuseContext, name: &str, _mode: u32) -> OxideResult<()> {
    ensure_dataset(ctx, name, DatasetType::Filesystem)?;
    Ok(())
}

/// `FUSE_RMDIR` — destroy a child filesystem dataset.
pub fn rmdir(ctx: &FuseContext, name: &str) -> OxideResult<()> {
    let pool_name = pool_name_of(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;
    if pool.remove_dataset_by_name(name).is_none() {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// `FUSE_UNLINK` — same as [`rmdir`] in the MVP (a "file" is a dataset;
/// unlinking it destroys the dataset).
pub fn unlink(ctx: &FuseContext, name: &str) -> OxideResult<()> {
    rmdir(ctx, name)
}

/// `FUSE_RENAME` — accepted and no-oped in the MVP (the rename is
/// tracked through the control plane's `IocCmd::Rename`).
pub fn rename(_ctx: &FuseContext, old: &str, new: &str) -> OxideResult<()> {
    if old.is_empty() || new.is_empty() {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Dispatch (main-loop entry point)
// ─────────────────────────────────────────────────────────────────────

/// Dispatch a parsed FUSE request to the appropriate data-plane handler
/// and produce the encoded reply.
///
/// This is the single function called from the `read → dispatch → write`
/// main loop in [`crate::run_with_options`]. It is infallible: all
/// errors are translated into the negative-errno `DataReply.err` field
/// so the daemon can always respond to the kernel.
pub fn dispatch(ctx: &FuseContext, msg: &InMessage) -> DataReply {
    // Freeze-and-stop: once the daemon has aborted (an unrecoverable
    // error), **every** request is refused with EIO and no pool is
    // touched — the pools keep their last correct state (requirement:
    // "safely stop operation", with the conclusive log emitted by the
    // caller of `FuseContext::abort`).
    if ctx.is_aborted() {
        ctx.record_error();
        return DataReply::err(errno::EIO);
    }

    match &msg.payload {
        Some(Message::Init(init)) => {
            if init.major < protocol::FUSE_KERNEL_VERSION {
                return DataReply::err(errno::EPROTONOSUPPORT);
            }
            let reply = protocol::InitReply {
                major: protocol::FUSE_KERNEL_VERSION,
                minor: protocol::FUSE_KERNEL_MINOR_VERSION,
                max_readahead: 128 * 1024,
                flags: protocol::INIT_F_ASYNC_READ | protocol::INIT_F_AUTO_INVAL_DATA,
                max_background: crate::version::MAX_BACKGROUND,
                congestion_threshold: crate::version::MAX_BACKGROUND,
                time_gran: 1,
                max_write: 16 * 1024 * 1024,
                max_pages: 4096,
                unused: [0; 9],
            };
            let mut buf = vec![0u8; std::mem::size_of::<protocol::InitReply>()];
            reply.to_bytes(&mut buf);
            DataReply::ok_with(buf)
        }

        Some(Message::Getattr) => match getattr(ctx, msg.name.as_deref(), 0) {
            Ok(payload) => DataReply::ok_with(payload),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Statfs) => match statfs(ctx, msg.name.as_deref()) {
            Ok(payload) => DataReply::ok_with(payload),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Setattr(s)) => match setattr(ctx, msg.name.as_deref(), s) {
            Ok(()) => DataReply::ok(),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Open(_)) => match open(ctx, msg.header.unique, msg.name.as_deref()) {
            Ok(fh) => {
                let reply = protocol::OpenReply {
                    fh,
                    flags: protocol::FOPEN_DIRECT_IO,
                    padding: 0,
                };
                let mut buf = vec![0u8; protocol::OpenReply::SIZE];
                reply.to_bytes(&mut buf);
                DataReply::ok_with(buf)
            }
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Create(c)) => {
            let mode = c.mode;
            match create(ctx, msg.header.unique, msg.name.as_deref(), mode) {
                Ok(fh) => {
                    let reply = protocol::OpenReply {
                        fh,
                        flags: protocol::FOPEN_DIRECT_IO,
                        padding: 0,
                    };
                    let mut buf = vec![0u8; protocol::OpenReply::SIZE];
                    reply.to_bytes(&mut buf);
                    DataReply::ok_with(buf)
                }
                Err(e) => DataReply::err(e.to_errno()),
            }
        }

        Some(Message::Read(r)) => match read(ctx, r.fh, r.offset, r.size) {
            Ok(data) => DataReply::ok_with(data),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Write(w)) => match write(ctx, w.fh, &msg.raw_payload, w.offset) {
            Ok(n) => DataReply::ok_with(n.to_le_bytes().to_vec()),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Release(r)) => match release(ctx, r.fh) {
            Ok(_) => DataReply::ok(),
            Err(e) => DataReply::err(e.to_errno()),
        },

        Some(Message::Mkdir(_)) => {
            let name = match msg.name.as_deref() {
                Some(n) => n,
                None => return DataReply::err(errno::EINVAL),
            };
            match mkdir(ctx, name, 0o040_755) {
                Ok(()) => DataReply::ok(),
                Err(e) => DataReply::err(e.to_errno()),
            }
        }

        Some(Message::Unlink) => {
            let name = match msg.name.as_deref() {
                Some(n) => n,
                None => return DataReply::err(errno::EINVAL),
            };
            match unlink(ctx, name) {
                Ok(()) => DataReply::ok(),
                Err(e) => DataReply::err(e.to_errno()),
            }
        }

        Some(Message::Rmdir) => {
            let name = match msg.name.as_deref() {
                Some(n) => n,
                None => return DataReply::err(errno::EINVAL),
            };
            match rmdir(ctx, name) {
                Ok(()) => DataReply::ok(),
                Err(e) => DataReply::err(e.to_errno()),
            }
        }

        Some(Message::Rename) => {
            let old = match msg.name.as_deref() {
                Some(n) => n,
                None => return DataReply::err(errno::EINVAL),
            };
            // The MVP parser only retains the old name; use it as both
            // for the no-op validation path.
            match rename(ctx, old, old) {
                Ok(()) => DataReply::ok(),
                Err(e) => DataReply::err(e.to_errno()),
            }
        }

        Some(Message::Flush) => DataReply::ok(),

        Some(Message::Fsync(_)) => DataReply::ok(),

        Some(Message::Mknod)
        | Some(Message::Getxattr(_))
        | Some(Message::Setxattr(_))
        | Some(Message::Ioctl(_)) => DataReply::err(errno::ENOSYS),

        Some(Message::Unknown { .. }) => DataReply::err(errno::ENOSYS),

        None => DataReply::err(errno::EINVAL),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::pool::{Pool, PoolState, VdevChildConfig, VdevConfig, VdevKind};
    use oxidefs_core::{PoolId, VdevId};
    use oxidefs_safe::SafePool;

    /// Build a `FuseContext` with a single active pool named `name`.
    fn ctx_with_pool(name: &str) -> FuseContext {
        let ctx = FuseContext::new();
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
        let sp = SafePool::new(pool);
        ctx.register_pool(sp);
        ctx
    }

    /// Build a raw wire-format FUSE request byte buffer.
    fn build_request(opcode: u32, unique: u64, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; protocol::IN_HEADER_SIZE + payload.len()];
        let h = protocol::InHeader {
            len: buf.len() as u32,
            opcode,
            unique,
            pid: 1234,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);
        buf[protocol::IN_HEADER_SIZE..].copy_from_slice(payload);
        buf
    }

    // ── static guarantees ───────────────────────────────────────────

    #[test]
    fn data_reply_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DataReply>();
    }

    #[test]
    fn root_ino_is_one() {
        assert_eq!(ROOT_INO, 1);
    }

    #[test]
    fn data_reply_ok_has_zero_err() {
        let r = DataReply::ok();
        assert_eq!(r.err, 0);
        assert!(r.payload.is_empty());
    }

    #[test]
    fn data_reply_err_is_negative() {
        let r = DataReply::err(errno::ENOENT);
        assert_eq!(r.err, -errno::ENOENT);
        assert!(r.payload.is_empty());
    }

    // ── getattr / statfs ────────────────────────────────────────────

    #[test]
    fn getattr_root_is_directory() {
        let ctx = ctx_with_pool("tank");
        let bytes = getattr(&ctx, None, 0).unwrap();
        assert_eq!(bytes.len(), protocol::Stat::SIZE);
        let stat = protocol::Stat::from_bytes(&bytes).unwrap();
        assert_eq!(
            stat.st_mode & 0o170000,
            0o040000,
            "root must be a directory"
        );
        assert_eq!(stat.st_ino, ROOT_INO);
    }

    #[test]
    fn getattr_root_with_no_pools_is_still_ok() {
        let ctx = FuseContext::new();
        let bytes = getattr(&ctx, None, 0).unwrap();
        let stat = protocol::Stat::from_bytes(&bytes).unwrap();
        assert_eq!(stat.st_mode & 0o170000, 0o040000);
    }

    #[test]
    fn getattr_dataset_returns_dataset_stat() {
        let ctx = ctx_with_pool("tank");
        create(&ctx, 0, Some("tank/data"), 0o100644).unwrap();
        let bytes = getattr(&ctx, Some("tank/data"), 0).unwrap();
        let stat = protocol::Stat::from_bytes(&bytes).unwrap();
        assert_eq!(stat.st_mode & 0o170000, 0o040000);
    }

    #[test]
    fn getattr_missing_dataset_is_err() {
        let ctx = ctx_with_pool("tank");
        let err = getattr(&ctx, Some("tank/nope"), 0).unwrap_err();
        assert!(matches!(err, Error::DatasetNotFound | Error::PoolNotFound));
    }

    #[test]
    fn statfs_root_is_positive() {
        let ctx = ctx_with_pool("tank");
        let bytes = statfs(&ctx, None).unwrap();
        assert_eq!(bytes.len(), protocol::Statfs::SIZE);
        let s = protocol::Statfs::from_bytes(&bytes).unwrap();
        assert!(s.bsize >= 512, "block size must be sane");
        assert!(s.namelen >= 255, "max name length must be >= 255");
    }

    #[test]
    fn statfs_without_pools_is_err() {
        let ctx = FuseContext::new();
        assert!(statfs(&ctx, None).is_err());
    }

    #[test]
    fn statfs_dataset_returns_dataset_stats() {
        let ctx = ctx_with_pool("tank");
        create(&ctx, 0, Some("tank/data"), 0o100644).unwrap();
        let bytes = statfs(&ctx, Some("tank/data")).unwrap();
        let s = protocol::Statfs::from_bytes(&bytes).unwrap();
        assert!(s.bsize >= 512);
    }

    // ── setattr ─────────────────────────────────────────────────────

    fn make_setattr(valid: u32, size: u64) -> protocol::SetattrIn {
        protocol::SetattrIn {
            valid,
            padding: 0,
            size,
            atime: 0,
            atimensec: 0,
            mtime: 0,
            mtimensec: 0,
            ctime: 0,
            ctimensec: 0,
            mode: 0,
            unused4: 0,
            uid: 0,
            gid: 0,
            unused6: 0,
        }
    }

    #[test]
    fn setattr_root_size_is_readonly() {
        let ctx = ctx_with_pool("tank");
        let s = make_setattr(1 << 1, 4096);
        let err = setattr(&ctx, None, &s).unwrap_err();
        assert!(matches!(err, Error::ReadOnly));
    }

    #[test]
    fn setattr_root_no_size_is_ok() {
        let ctx = ctx_with_pool("tank");
        let s = make_setattr(0, 0);
        setattr(&ctx, None, &s).unwrap();
    }

    #[test]
    fn setattr_dataset_noop_ok() {
        let ctx = ctx_with_pool("tank");
        create(&ctx, 0, Some("tank/data"), 0o100644).unwrap();
        let s = make_setattr(0, 0);
        setattr(&ctx, Some("tank/data"), &s).unwrap();
    }

    #[test]
    fn setattr_missing_dataset_is_err() {
        let ctx = ctx_with_pool("tank");
        let s = make_setattr(0, 0);
        assert!(setattr(&ctx, Some("tank/ghost"), &s).is_err());
    }

    // ── open / create / read / write / release ──────────────────────

    #[test]
    fn open_requires_name() {
        let ctx = ctx_with_pool("tank");
        assert!(open(&ctx, 1, None).is_err());
    }

    #[test]
    fn open_unknown_dataset_is_err() {
        let ctx = ctx_with_pool("tank");
        assert!(matches!(
            open(&ctx, 1, Some("tank/ghost")).unwrap_err(),
            Error::DatasetNotFound
        ));
    }

    #[test]
    fn open_existing_dataset_returns_handle() {
        let ctx = ctx_with_pool("tank");
        create(&ctx, 0, Some("tank/data"), 0o100644).unwrap();
        let fh = open(&ctx, 1, Some("tank/data")).unwrap();
        assert!(fh >= 1, "file handle must be a positive ID");
        assert!(ctx.get_open_file(fh).is_some(), "handle must be registered");
    }

    #[test]
    fn create_returns_file_handle() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        assert!(fh >= 1);
        assert!(ctx.get_open_file(fh).is_some());
    }

    #[test]
    fn create_requires_name() {
        let ctx = ctx_with_pool("tank");
        assert!(create(&ctx, 1, None, 0o100644).is_err());
    }

    #[test]
    fn write_grows_referenced() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        let payload: Vec<u8> = (0..4096u16).map(|i| (i & 0xff) as u8).collect();
        let n = write(&ctx, fh, &payload, 0).unwrap();
        assert_eq!(n, payload.len());
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let ds = datasets
            .iter()
            .find(|d| d.name() == "tank/data")
            .expect("dataset tank/data not found");
        assert!(ds.lock().stats.referenced >= payload.len() as u64);
    }

    #[test]
    fn write_sparse_offset_advances_referenced() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        let payload = vec![0u8; 8];
        let _ = write(&ctx, fh, &payload, 1000).unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let ds = datasets.iter().find(|d| d.name() == "tank/data").unwrap();
        assert_eq!(ds.lock().stats.referenced, 1008);
    }

    #[test]
    fn write_does_not_shrink_referenced() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        // Write 4096 bytes at offset 0.
        write(&ctx, fh, &vec![0u8; 4096], 0).unwrap();
        // Write 8 bytes at offset 0 (smaller, earlier).
        write(&ctx, fh, &vec![0u8; 8], 0).unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let ds = datasets.iter().find(|d| d.name() == "tank/data").unwrap();
        assert_eq!(
            ds.lock().stats.referenced,
            4096,
            "referenced must not shrink"
        );
    }

    #[test]
    fn write_bad_handle_is_err() {
        let ctx = ctx_with_pool("tank");
        assert!(write(&ctx, 9999, &[0u8; 16], 0).is_err());
    }

    #[test]
    fn read_validates_handle() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        assert!(read(&ctx, fh, 0, 4096).is_ok());
        assert!(read(&ctx, 9999, 0, 4096).is_err());
    }

    #[test]
    fn release_removes_handle() {
        let ctx = ctx_with_pool("tank");
        let fh = create(&ctx, 1, Some("tank/data"), 0o100644).unwrap();
        assert!(release(&ctx, fh).unwrap());
        assert!(
            !release(&ctx, fh).unwrap(),
            "second release must report no-op"
        );
    }

    // ── mkdir / rmdir / unlink / rename ─────────────────────────────

    #[test]
    fn mkdir_creates_dataset() {
        let ctx = ctx_with_pool("tank");
        mkdir(&ctx, "tank/dir", 0o040755).unwrap();
        assert!(ctx
            .get_pool("tank")
            .unwrap()
            .datasets()
            .iter()
            .any(|d| d.name() == "tank/dir"));
    }

    #[test]
    fn mkdir_idempotent() {
        let ctx = ctx_with_pool("tank");
        mkdir(&ctx, "tank/dir", 0o040755).unwrap();
        mkdir(&ctx, "tank/dir", 0o040755).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().datasets().len(), 1);
    }

    #[test]
    fn rmdir_removes_dataset() {
        let ctx = ctx_with_pool("tank");
        mkdir(&ctx, "tank/dir", 0o040755).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().datasets().len(), 1);
        rmdir(&ctx, "tank/dir").unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().datasets().len(), 0);
    }

    #[test]
    fn rmdir_missing_is_err() {
        let ctx = ctx_with_pool("tank");
        assert!(matches!(
            rmdir(&ctx, "tank/nope").unwrap_err(),
            Error::NotFound
        ));
    }

    #[test]
    fn unlink_alias_of_rmdir() {
        let ctx = ctx_with_pool("tank");
        mkdir(&ctx, "tank/file", 0o100644).unwrap();
        unlink(&ctx, "tank/file").unwrap();
        assert!(ctx.get_pool("tank").unwrap().datasets().is_empty());
    }

    #[test]
    fn rename_validates_names() {
        let ctx = ctx_with_pool("tank");
        assert!(rename(&ctx, "", "tank/x").is_err());
        assert!(rename(&ctx, "tank/a", "tank/b").is_ok());
    }

    #[test]
    fn rename_empty_new_name_is_err() {
        let ctx = ctx_with_pool("tank");
        assert!(rename(&ctx, "tank/a", "").is_err());
    }

    // ── dispatch (full InMessage round-trip) ────────────────────────

    #[test]
    fn dispatch_init_negotiates() {
        let ctx = FuseContext::new();
        let init = protocol::Init {
            major: protocol::FUSE_KERNEL_VERSION,
            minor: protocol::FUSE_KERNEL_MINOR_VERSION,
            max_readahead: 128 * 1024,
            flags: 0,
            max_background: 128,
            congestion_threshold: 128,
            time_gran: 1,
            max_write: 16 * 1024 * 1024,
            max_pages: 4096,
            unused: [0; 9],
        };
        // Override with a properly-sized buffer via InMessage::parse.
        // Actually, Init doesn't implement to_bytes, so we test via the
        // handler directly.
        let r = dispatch(
            &ctx,
            &InMessage {
                header: protocol::InHeader {
                    len: 40,
                    opcode: protocol::OP_INIT,
                    unique: 1,
                    pid: 0,
                    uid: 0,
                    gid: 0,
                },
                payload: Some(Message::Init(init)),
                name: None,
                raw_payload: Vec::new(),
            },
        );
        assert_eq!(r.err, 0);
        assert!(!r.payload.is_empty(), "INIT reply must carry InitReply");
        let ir = protocol::InitReply::from_bytes(&r.payload).unwrap();
        assert_eq!(ir.major, protocol::FUSE_KERNEL_VERSION);
        assert_eq!(ir.minor, protocol::FUSE_KERNEL_MINOR_VERSION);
        assert_eq!(ir.max_write, 16 * 1024 * 1024);
    }

    #[test]
    fn dispatch_init_rejects_old_version() {
        let ctx = FuseContext::new();
        let init = protocol::Init {
            major: 1,
            minor: 0,
            max_readahead: 0,
            flags: 0,
            max_background: 0,
            congestion_threshold: 0,
            time_gran: 0,
            max_write: 0,
            max_pages: 0,
            unused: [0; 9],
        };
        let r = dispatch(
            &ctx,
            &InMessage {
                header: protocol::InHeader {
                    len: 40,
                    opcode: protocol::OP_INIT,
                    unique: 1,
                    pid: 0,
                    uid: 0,
                    gid: 0,
                },
                payload: Some(Message::Init(init)),
                name: None,
                raw_payload: Vec::new(),
            },
        );
        assert!(r.err < 0, "old FUSE version must be rejected");
    }

    #[test]
    fn dispatch_getattr_root() {
        let ctx = ctx_with_pool("tank");
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_GETATTR,
                unique: 2,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Getattr),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert_eq!(r.err, 0);
        let stat = protocol::Stat::from_bytes(&r.payload).unwrap();
        assert_eq!(stat.st_mode & 0o170000, 0o040000);
    }

    #[test]
    fn dispatch_rejects_everything_after_abort() {
        // Freeze-and-stop: once the daemon aborts, **every** request —
        // read or write — is refused with EIO before any pool is touched.
        let ctx = ctx_with_pool("tank");
        ctx.abort("test: simulated unrecoverable error");
        assert!(ctx.is_aborted());

        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_GETATTR,
                unique: 42,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Getattr),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert_eq!(
            r.err,
            -(errno::EIO as i32),
            "aborted daemon must answer EIO"
        );
        assert!(r.payload.is_empty());
    }

    #[test]
    fn dispatch_statfs() {
        let ctx = ctx_with_pool("tank");
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_STATFS,
                unique: 3,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Statfs),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert_eq!(r.err, 0);
        let s = protocol::Statfs::from_bytes(&r.payload).unwrap();
        assert!(s.bsize >= 512);
    }

    #[test]
    fn dispatch_setattr_root_size_fails() {
        let ctx = ctx_with_pool("tank");
        let s = make_setattr(1 << 1, 4096);
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_SETATTR,
                unique: 4,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Setattr(s)),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert!(r.err < 0, "root setattr(size) must fail");
        assert_eq!(r.err, -errno::EROFS);
    }

    #[test]
    fn dispatch_unknown_opcode_is_err() {
        let ctx = ctx_with_pool("tank");
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: 0xFFFF,
                unique: 5,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Unknown { opcode: 0xFFFF }),
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert!(r.err < 0);
        assert_eq!(r.err, -errno::ENOSYS);
    }

    #[test]
    fn dispatch_no_payload_is_err() {
        let ctx = ctx_with_pool("tank");
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: 99,
                unique: 6,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: None,
            name: None,
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert!(r.err < 0);
    }

    #[test]
    fn dispatch_mkdir_via_message() {
        let ctx = ctx_with_pool("tank");
        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_MKDIR,
                unique: 7,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Mkdir(protocol::MkdirIn {
                mode: 0o040755,
                umask: 0o022,
            })),
            name: Some("tank/newdir".to_string()),
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert_eq!(r.err, 0);
        assert!(ctx
            .get_pool("tank")
            .unwrap()
            .datasets()
            .iter()
            .any(|d| d.name() == "tank/newdir"));
    }

    #[test]
    fn dispatch_unlink_via_message() {
        let ctx = ctx_with_pool("tank");
        // Create first.
        let _ = create(&ctx, 0, Some("tank/todelete"), 0o100644).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().datasets().len(), 1);

        let msg = InMessage {
            header: protocol::InHeader {
                len: 40,
                opcode: protocol::OP_UNLINK,
                unique: 8,
                pid: 0,
                uid: 0,
                gid: 0,
            },
            payload: Some(Message::Unlink),
            name: Some("tank/todelete".to_string()),
            raw_payload: Vec::new(),
        };
        let r = dispatch(&ctx, &msg);
        assert_eq!(r.err, 0);
        assert!(ctx.get_pool("tank").unwrap().datasets().is_empty());
    }

    // ── parse_message integration ───────────────────────────────────

    #[test]
    fn parse_message_rejects_too_short_buffer() {
        let short = [0u8; protocol::IN_HEADER_SIZE - 1];
        assert!(InMessage::parse(&short).is_err());
    }

    #[test]
    fn parse_message_roundtrip_getattr() {
        let buf = build_request(protocol::OP_GETATTR, 11, &[]);
        let msg = InMessage::parse(&buf).unwrap();
        assert_eq!(msg.header.opcode, protocol::OP_GETATTR);
        assert_eq!(msg.header.unique, 11);
        match &msg.payload {
            Some(Message::Getattr) => {}
            other => panic!("expected Getattr, got {other:?}"),
        }
    }

    #[test]
    fn parse_message_roundtrip_statfs() {
        let buf = build_request(protocol::OP_STATFS, 22, &[]);
        let msg = InMessage::parse(&buf).unwrap();
        assert_eq!(msg.header.opcode, protocol::OP_STATFS);
        assert!(matches!(msg.payload, Some(Message::Statfs)));
    }

    #[test]
    fn parse_message_unlink_extracts_name() {
        // Build a FUSE_UNLINK payload: just the NUL-terminated name.
        let name = b"tank/ myfile\0";
        let buf = build_request(protocol::OP_UNLINK, 33, name);
        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(msg.payload, None));
        assert_eq!(msg.name.as_deref(), Some("tank/ myfile"));
    }

    #[test]
    fn parse_message_create_extracts_name() {
        // FUSE_CREATE payload: fuse_create_in (8 bytes) + NUL-terminated name.
        let create_in = protocol::CreateIn {
            mode: 0o100644,
            flags: 0,
        };
        let name_bytes = b"tank/newfile\0";
        let mut payload =
            Vec::with_capacity(std::mem::size_of::<protocol::CreateIn>() + name_bytes.len());
        // SAFETY: CreateIn is #[repr(C)] with all-integer fields.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &create_in as *const protocol::CreateIn as *const u8,
                payload.as_mut_ptr(),
                std::mem::size_of::<protocol::CreateIn>(),
            );
            payload.set_len(std::mem::size_of::<protocol::CreateIn>());
        }
        payload.extend_from_slice(name_bytes);

        let buf = build_request(protocol::OP_CREATE, 44, &payload);
        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(msg.payload, Some(Message::Create(_))));
        assert_eq!(msg.name.as_deref(), Some("tank/newfile"));
    }

    #[test]
    fn parse_message_write_extracts_data() {
        // FUSE_WRITE payload: fuse_write_in (24 bytes) + data.
        let write_in = protocol::WriteIn {
            fh: 1,
            offset: 0,
            mode: 0,
            flags: 0,
            total: 5,
            padding: 0,
        };
        let data = b"hello";
        let mut payload = Vec::with_capacity(std::mem::size_of::<protocol::WriteIn>() + data.len());
        unsafe {
            std::ptr::copy_nonoverlapping(
                &write_in as *const protocol::WriteIn as *const u8,
                payload.as_mut_ptr(),
                std::mem::size_of::<protocol::WriteIn>(),
            );
            payload.set_len(std::mem::size_of::<protocol::WriteIn>());
        }
        payload.extend_from_slice(data);

        let buf = build_request(protocol::OP_WRITE, 55, &payload);
        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(msg.payload, Some(Message::Write(_))));
        assert_eq!(msg.raw_payload, b"hello");
    }

    // ── encode_reply integration ────────────────────────────────────

    #[test]
    fn encode_reply_produces_valid_out_header() {
        let payload = b"payload-bytes";
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE + payload.len()];
        let result = protocol::encode_reply(&mut out, 42, 0, payload);
        match result {
            protocol::OxideResultEncoded::Ok(len) => {
                assert_eq!(len, protocol::OUT_HEADER_SIZE + payload.len());
                // Verify the out header.
                let h = protocol::OutHeader {
                    len: len as u32,
                    error: 0,
                    unique: 42,
                };
                let mut expected = vec![0u8; protocol::OUT_HEADER_SIZE];
                h.to_bytes(&mut expected);
                assert_eq!(&out[..protocol::OUT_HEADER_SIZE], &expected[..]);
                assert_eq!(&out[protocol::OUT_HEADER_SIZE..], payload);
            }
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        }
    }

    #[test]
    fn encode_reply_buffer_too_small() {
        let payload = b"long-payload";
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE]; // too small
        let result = protocol::encode_reply(&mut out, 1, 0, payload);
        assert!(matches!(
            result,
            protocol::OxideResultEncoded::BufferTooSmall
        ));
    }

    #[test]
    fn encode_reply_error_code() {
        let mut out = vec![0u8; protocol::OUT_HEADER_SIZE];
        let result = protocol::encode_reply(&mut out, 7, -errno::ENOENT, &[]);
        match result {
            protocol::OxideResultEncoded::Ok(len) => {
                assert_eq!(len, protocol::OUT_HEADER_SIZE);
                // Read back the error field.
                let err = i32::from_ne_bytes(out[4..8].try_into().unwrap());
                assert_eq!(err, -errno::ENOENT);
                let unique = u64::from_ne_bytes(out[8..16].try_into().unwrap());
                assert_eq!(unique, 7);
            }
            protocol::OxideResultEncoded::BufferTooSmall => panic!("buffer too small"),
        }
    }
}
