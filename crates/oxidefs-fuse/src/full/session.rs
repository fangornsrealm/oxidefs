// SPDX-License-Identifier: MIT OR Apache-2.0
//! The per-mount FUSE session: owns the [`Zfs`] engine, the [`NodeidTable`],
//! and the open-file table, and implements every FUSE opcode as a method
//! that returns an [`OxideResult<Reply>`].
//!
//! ## Design
//!
//! * **Single-threaded.** The `Zfs` engine is `!Send` (it carries `&mut`
//!   write paths). The session is owned by the main-loop thread; the
//!   FUSE kernel delivers one message at a time to the reader fd, so
//!   there is no concurrency.
//! * **Txg counter.** The session allocates a monotonically increasing
//!   `Txg` (starting at `Txg::MINIMUM`) for every engine call. The
//!   `Zfs` engine in `Layout::Zfsfs` mode uses its own `next_txg_slot()`
//!   for writes, so the caller-supplied `txg` is only used for reads
//!   and metadata ops.
//! * **Time.** `now` is `SystemTime::now()` in seconds.
//!
//! ## Reply encoding
//!
//! Each method returns an [`OxideResult<Reply>`] where [`Reply`] is an
//! enum carrying the opcode-specific payload. The caller (the dispatch
//! layer) converts `Err(e)` → negative errno and serialises the
//! [`Reply`] variant into a `Vec<u8>` payload.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_zfs::zfsfs::{
    S_IFDIR, S_IFREG, ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_UID, Zstat, ZstatFs,
};

use super::nodeid::NodeidTable;
use super::protocol2::{Attr, AttrOut, EntryOut, OpenOut, Statfs};

/// Attribute cache timeout for GETATTR replies (seconds). A finite value is
/// required: `attr_valid = 0` tells the kernel to treat the attributes as
/// already stale; a reasonable finite timeout matches the engine's
/// time-coherent model (the session supplies its own `now`).
const ATTR_VALID_SECS: u64 = 1;

// ─────────────────────────────────────────────────────────────────────
// Open-file table
// ─────────────────────────────────────────────────────────────────────

/// One entry in the open-file table.
#[derive(Debug, Clone, Copy)]
pub struct OpenFileEntry {
    /// The engine zoid of the open file/directory.
    pub zoid: u64,
    /// `true` if this handle was opened via `OPENDIR` (a directory
    /// stream); `false` for regular files.
    pub is_dir: bool,
    /// The FUSE open flags (from `fuse_open_in.flags`).
    pub flags: u32,
}

/// A remembered name for a zoid (parent zoid + name): the FUSE `LINK`
/// protocol names the source by its nodeid only, but the engine's
/// `link` needs the source *directory and name*, so the session caches
/// the last-observed `(parent, name)` for every zoid it sees through
/// `LOOKUP` / `CREATE` / `MKDIR` / `READDIR`.
#[derive(Debug, Clone)]
struct NameRec {
    parent: u64,
    name: String,
}

// ─────────────────────────────────────────────────────────────────────
// Reply
// ─────────────────────────────────────────────────────────────────────

/// The opcode-specific reply payload.
///
/// Each variant carries exactly the bytes the kernel expects in the
/// FUSE reply body (after the 16-byte `fuse_out_header`).
#[derive(Debug)]
pub enum Reply {
    /// No payload (`UNLINK`, `RMDIR`, `RENAME`, `RELEASE`, `FLUSH`,
    /// `DESTROY`, `FORGET`, `BATCH_FORGET`, `FSYNC`, `FSYNCDIR`, `ACCESS`,
    /// `RELEASEDIR`, `SYNCFS`).
    None,
    /// An inode entry (`LOOKUP`, `SETATTR`, `MKDIR`, `LINK`).
    Entry(EntryOut),
    /// An attribute (`GETATTR`).
    Attr(Attr),
    /// Updated attributes (`SETATTR`): a bare `fuse_attr` wrapped in the
    /// `fuse_attr_out` header — the kernel's `fuse_perform_setattr`
    /// registers `out_args[0].size = sizeof(struct fuse_attr_out)` (104 B),
    /// so a bare `fuse_entry_out`/`fuse_attr` reply is rejected EINVAL.
    AttrOut(Attr),
    /// An open handle (`OPEN`, `OPENDIR`).
    Open(OpenOut),
    /// A create result (`CREATE`): entry + open.
    Create { entry: EntryOut, open: OpenOut },
    /// Raw data bytes (`READ`).
    Data(Vec<u8>),
    /// Bytes written (`WRITE`): the full `fuse_write_out` (8 B — `written`
    /// u32 + `padding` u32; the kernel rejects a bare u32 reply EINVAL).
    Written(u32),
    /// Filesystem statistics (`STATFS`).
    Statfs(Statfs),
    /// Concatenated `fuse_dirent` entries (`READDIR`).
    Readdir(Vec<u8>),
    /// LSEEK result: the full `fuse_lseek_out` (16 B — `offset` u64,
    /// `whence` u32, `padding` u32; the kernel rejects an 8-byte reply).
    Lseek { offset: u64, whence: u32 },
}

impl Reply {
    /// Serialise the reply into a `Vec<u8>` payload (the bytes that go
    /// after the `fuse_out_header` in the FUSE reply).
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Reply::None => Vec::new(),
            Reply::Entry(e) => {
                let mut buf = vec![0u8; EntryOut::SIZE];
                e.to_bytes(&mut buf);
                buf
            }
            Reply::Attr(a) => {
                // The GETATTR (op 3) reply MUST be `fuse_attr_out` (104 B) —
                // the kernel's request carries out_args[0].size = 104, so a
                // bare `fuse_attr` (88 B) is rejected EINVAL. Wrap the attr
                // with an attr_valid cache-timeout header.
                let ao = AttrOut {
                    attr_valid: ATTR_VALID_SECS,
                    attr_valid_nsec: 0,
                    dummy: 0,
                    attr: *a,
                };
                let mut buf = vec![0u8; AttrOut::SIZE];
                ao.to_bytes(&mut buf);
                buf
            }
            Reply::AttrOut(a) => {
                let ao = AttrOut {
                    attr_valid: ATTR_VALID_SECS,
                    attr_valid_nsec: 0,
                    dummy: 0,
                    attr: *a,
                };
                let mut buf = vec![0u8; AttrOut::SIZE];
                ao.to_bytes(&mut buf);
                buf
            }
            Reply::Open(o) => {
                let mut buf = vec![0u8; OpenOut::SIZE];
                o.to_bytes(&mut buf);
                buf
            }
            Reply::Create { entry, open } => {
                let mut buf = vec![0u8; EntryOut::SIZE + OpenOut::SIZE];
                entry.to_bytes(&mut buf);
                open.to_bytes(&mut buf[EntryOut::SIZE..]);
                buf
            }
            Reply::Data(d) => d.clone(),
            Reply::Written(n) => {
                let wo = super::protocol2::WriteOut {
                    written: *n,
                    padding: 0,
                };
                let mut buf = vec![0u8; super::protocol2::WriteOut::SIZE];
                wo.to_bytes(&mut buf);
                buf
            }
            Reply::Statfs(s) => {
                let mut buf = vec![0u8; Statfs::SIZE];
                s.to_bytes(&mut buf);
                buf
            }
            Reply::Readdir(d) => d.clone(),
            Reply::Lseek { offset, whence } => {
                let lo = super::protocol2::LseekOut {
                    offset: *offset,
                    whence: *whence,
                    padding: 0,
                };
                let mut buf = vec![0u8; super::protocol2::LseekOut::SIZE];
                lo.to_bytes(&mut buf);
                buf
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// FuseSession
// ─────────────────────────────────────────────────────────────────────

/// The per-mount FUSE session.
///
/// Owns the [`oxidefs_zfs::zfsfs::Zfs`] engine by value (the engine is
/// `!Send`; the session is consumed by the single main-loop thread).
pub struct FuseSession {
    /// The ZPL engine (the backing store). `None` while a [`Self::commit`]
    /// is in flight (the commit closes the engine, adopts its superblock
    /// into the pool, syncs, and re-opens it — then this is `Some` again).
    zfs: Option<oxidefs_zfs::zfsfs::Zfs>,
    /// The `nodeid` → `zoid` inode table.
    pub(crate) nodeids: NodeidTable,
    /// The open-file table: `fh` → entry.
    open_files: HashMap<u64, OpenFileEntry>,
    /// The next file handle to allocate (starts at 1).
    next_fh: u64,
    /// The monotonically increasing txg counter.
    txg: u64,
    /// The name cache: `zoid` → last-observed `(parent zoid, name)`
    /// (the `LINK` protocol support, see [`Self::link`]).
    names: HashMap<u64, NameRec>,
    /// The in-pool backing store (`Some` only for a `<pool>/<ds>` mount):
    /// the pool + the dataset's dsobj. Present so [`Self::commit`] can run
    /// the C commit procedure after every mutating op (adopt the closed
    /// superblock into the pool + `pool.sync()`), then re-open the
    /// dataset over it.
    in_pool: Option<(oxidefs_server::spa_engine::SpaPool, u64)>,
}

impl FuseSession {
    /// Create a new session around an already-mounted `Zfs` engine.
    ///
    /// Registers the root (nodeid 1 → `zfs.root()`).
    ///
    /// `in_pool` carries the backing pool + dsobj for an in-pool
    /// (`<pool>/<ds>`) mount — the [`Self::commit`] procedure needs them
    /// to adopt the dataset's superblock back into the pool and sync it
    /// (C `dmu_tx_commit` → `dsl_dataset_sync` + `dsl_pool_sync`). A
    /// standalone mount has none (its vdev is already durable) and passes
    /// `None`.
    #[must_use]
    pub fn new_with_pool(
        zfs: oxidefs_zfs::zfsfs::Zfs,
        in_pool: Option<(oxidefs_server::spa_engine::SpaPool, u64)>,
    ) -> Self {
        let root_zoid = zfs.root();
        let nodeids = NodeidTable::new();
        nodeids.register_root(root_zoid, 1);
        let in_pool = in_pool.map(|(pool, dsobj)| (pool, dsobj));
        Self {
            zfs: Some(zfs),
            nodeids,
            open_files: HashMap::new(),
            next_fh: 1,
            txg: Txg::MINIMUM.to_u64(),
            names: HashMap::new(),
            in_pool,
        }
    }

    /// Create a new session around an already-mounted `Zfs` engine (a
    /// standalone dataset — no pool to commit into).
    #[must_use]
    pub fn new(zfs: oxidefs_zfs::zfsfs::Zfs) -> Self {
        Self::new_with_pool(zfs, None)
    }

    /// Commit the engine's mutations into the backing store — the C
    /// procedure for an in-pool dataset (C `dmu_tx_commit` runs
    /// `dsl_dataset_sync` + `dsl_pool_sync` **synchronously in the write
    /// path**, so the pool is durable the moment a write returns: the
    /// dataset's superblock is adopted into the pool and the SPA sync
    /// re-packs it into the C-visible dnode array + refreshes the
    /// uberblock).
    ///
    /// The commit consumes the [`Zfs`], so the session re-opens the
    /// dataset (`zpl_mount_c`) over the pool's now-current superblock.
    /// The nodeid table stays valid: nodeids map to engine `zoid`s and a
    /// re-open of the same dataset resolves the same zoids (the root's
    /// master-ZAP `ROOT` entry is stable across opens).
    ///
    /// A standalone dataset is write-through (its vdev is already durable)
    /// — the commit is a no-op.
    ///
    /// # Errors
    ///
    /// The adopt / sync / re-open error (the engine is `Some` — a session
    /// mid-commit is single-threaded, so this cannot race).
    pub fn commit(&mut self) -> OxideResult<()> {
        let (pool, dsobj) = match self.in_pool.as_mut() {
            Some((pool, dsobj)) => (pool, *dsobj),
            None => return Ok(()),
        };
        let zfs = self.zfs.take().ok_or(Error::StaleHandle)?;
        let (sb, reg) = zfs.close();
        {
            let dsl = pool.spa.dsl_mut();
            dsl.adopt_dataset_objset_sb(dsobj, sb);
            if let Some(reg) = reg {
                if !reg.is_empty() {
                    if let Some(ds) = dsl.dataset_mut(dsobj) {
                        ds.objset_registry = Some(reg);
                    }
                }
            }
        }
        pool.sync()?;
        self.zfs = Some(pool.spa.dsl_mut().zpl_mount_c(dsobj, Txg::MINIMUM)?);
        Ok(())
    }

    /// The engine, mutable (the session's single data plane). `StaleHandle`
    /// if it is momentarily absent (only during a [`Self::commit`]).
    fn zfs_mut(&mut self) -> OxideResult<&mut oxidefs_zfs::zfsfs::Zfs> {
        self.zfs.as_mut().ok_or(Error::StaleHandle)
    }

    /// Clean shutdown on unmount: release the engine (and the in-pool
    /// backing pool).
    ///
    /// The per-op [`Self::commit`] already made the pool durable after
    /// **every** mutating op (C `dmu_tx_commit` → `dsl_dataset_sync` +
    /// `dsl_pool_sync`), so at a clean unmount the engine holds **no
    /// uncommitted writes** — dropping it is a no-op data-wise. We
    /// deliberately do **not** re-adopt the engine's superblock here: after
    /// the last commit it is identical to the pool's, and re-adopting a
    /// stale one would clobber any later change (a single-writer FUSE mount
    /// has none, but the stale-sb adoption is exactly the clobber that
    /// corrupts under a concurrent accessor). A standalone dataset is
    /// write-through (its vdev is durable) → a plain drop either way.
    ///
    /// Consumes the session (the engine + pool are released).
    pub fn shutdown(mut self) {
        // Drop the engine + pool; the on-disk state is already current.
        let _ = self.zfs.take();
        let _ = self.in_pool.take();
    }

    /// Remember the `(parent, name)` for `zoid` (the `LINK` support:
    /// the engine's `link` needs the source directory + name, which the
    /// FUSE protocol only gives as the source nodeid).
    fn record_name(&mut self, zoid: u64, parent: u64, name: &str) {
        self.names.insert(zoid, NameRec { parent, name: name.to_string() });
    }

    // ── helpers ──────────────────────────────────────────────────────

    /// The current txg (monotonically increasing).
    fn txg(&mut self) -> Txg {
        let t = Txg::from_u64(self.txg);
        self.txg += 1;
        t
    }

    /// The current wall-clock time in seconds since the Unix epoch.
    fn now(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Resolve a FUSE `nodeid` to the engine `zoid`.
    fn zoid(&self, nodeid: u64) -> OxideResult<u64> {
        self.nodeids
            .zoid_of(nodeid)
            .ok_or(Error::NotFound)
    }

    /// Allocate a new file handle.
    fn new_fh(&mut self) -> u64 {
        let fh = self.next_fh;
        self.next_fh += 1;
        fh
    }

    /// Build an `EntryOut` for a zoid (does a `getattr` internally).
    fn entry_out(&mut self, nodeid: u64, zoid: u64) -> OxideResult<EntryOut> {
        let t = self.txg();
        let zstat = self.zfs_mut()?.getattr(zoid, t)?;
        let attr = Self::zstat_to_attr(zoid, &zstat);
        Ok(EntryOut {
            nodeid,
            generation: 1,
            entry_valid: 1,       // 1 second
            attr_valid: 1,        // 1 second
            entry_valid_nsec: 0,
            attr_valid_nsec: 0,
            attr,
        })
    }

    /// Convert a [`Zstat`] to a FUSE [`Attr`].
    fn zstat_to_attr(zoid: u64, st: &Zstat) -> Attr {
        Attr {
            ino: zoid,
            size: st.st_size,
            blocks: st.st_size / 512, // 512-byte sectors (FUSE convention)
            atime: st.st_atime,
            mtime: st.st_mtime,
            ctime: st.st_ctime,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode: st.st_mode as u32,
            nlink: st.st_nlink as u32,
            uid: st.st_uid as u32,
            gid: st.st_gid as u32,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// Allocate a new nodeid for a zoid (for a freshly-created inode).
    fn alloc_nodeid(&mut self, zoid: u64) -> u64 {
        let nodeid = self.nodeids.alloc();
        self.nodeids.insert(nodeid, zoid, 1);
        nodeid
    }

    // ── INIT ─────────────────────────────────────────────────────────

    /// FUSE_INIT: negotiate the protocol version and reply.
    pub fn init(&mut self, _in: &super::protocol2::Init) -> OxideResult<Reply> {
        use super::protocol2::{
            FUSE_ASYNC_READ, FUSE_ATOMIC_O_TRUNC, FUSE_BIG_WRITES, FUSE_AUTO_INVAL_DATA,
            FUSE_HANDLE_KILLPRIV, FUSE_HANDLE_KILLPRIV_V2, FUSE_MAX_PAGES, FUSE_PARALLEL_DIROPS,
        };
        // Connection limits the kernel stores and enforces on EVERY subsequent
        // reply (verified against the running kernel's `fuse_dev_write` /
        // `copy_out_args`): a reply whose payload exceeds `max_write` (when the
        // FUSE_MAX_PAGES flag is absent the cap is `max_pages * PAGE_SIZE`) is
        // rejected with EINVAL, and the connection is then dead (every later
        // `write(2)` on /dev/fuse fails EINVAL). `max_write: 1` / `max_pages: 0`
        // advertised here earlier caused exactly that — the GETATTR (104 B)
        // reply after the INIT (80 B) was refused EINVAL. Use page-granular,
        // in-range values (the host's `max_pages_limit` is 256; the reply body
        // is a small struct + at most one data page).
        let out = super::protocol2::InitReply {
            major: super::protocol2::FUSE_KERNEL_VERSION,
            minor: super::protocol2::FUSE_KERNEL_MINOR_VERSION,
            max_readahead: 128 * 1024,
            // FUSE_DO_READDIRPLUS is intentionally NOT advertised: the daemon
            // implements plain READDIR (op 28) but not READDIRPLUS (op 44).
            // Advertising DO_READDIRPLUS makes the kernel prefer op 44, which
            // we reject ENOSYS → `ls` fails "Function not implemented".
            flags: FUSE_ASYNC_READ
                | FUSE_ATOMIC_O_TRUNC
                | FUSE_BIG_WRITES
                | FUSE_AUTO_INVAL_DATA
                | FUSE_PARALLEL_DIROPS
                | FUSE_HANDLE_KILLPRIV
                | FUSE_HANDLE_KILLPRIV_V2
                | FUSE_MAX_PAGES,
            max_background: 16,
            congestion_threshold: 16,
            // max_write in BYTES (not pages). 128 KiB matches `max_readahead`.
            max_write: 128 * 1024,
            time_gran: 1,
            // max_pages in PAGES: the kernel caps the reply buffer at
            // max_pages * PAGE_SIZE (4 KiB here). 256 pages = 1 MiB, which is
            // within the host's fs.fuse.max_pages_limit (256) and comfortably
            // above the largest single reply the engine emits.
            max_pages: 256,
            map_alignment: 0,
            flags2: 0,
            max_stack_depth: 0,
            request_timeout: 0,
            unused: [0u16; 11],
        };
        // Encode the InitReply into a Vec<u8>.
        let mut buf = vec![0u8; std::mem::size_of_val(&out)];
        out.to_bytes(&mut buf);
        // The INIT reply is a raw payload (no OutHeader wrapper needed —
        // the caller handles the OutHeader).
        Ok(Reply::Data(buf))
    }

    // ── LOOKUP ───────────────────────────────────────────────────────

    /// FUSE_LOOKUP: resolve `name` in the directory `nodeid` to a child
    /// inode, returning the child's `EntryOut`.
    pub fn lookup(&mut self, nodeid: u64, name: &str) -> OxideResult<Reply> {
        let parent_zoid = self.zoid(nodeid)?;
        let t = self.txg();
        let child_zoid = self.zfs_mut()?.lookup(parent_zoid, name.as_bytes(), t)?;
        self.record_name(child_zoid, parent_zoid, name);

        // If the zoid already has a nodeid, reuse it and bump the refcount.
        let child_nodeid = match self.nodeids.nodeid_of(child_zoid) {
            Some(nid) => {
                self.nodeids.inc(nid);
                nid
            }
            None => self.alloc_nodeid(child_zoid),
        };

        let entry = self.entry_out(child_nodeid, child_zoid)?;
        Ok(Reply::Entry(entry))
    }

    // ── FORGET ───────────────────────────────────────────────────────

    /// FUSE_FORGET: decrement the refcount of `nodeid`.
    pub fn forget(&mut self, nodeid: u64, nlookup: u64) -> OxideResult<Reply> {
        self.nodeids.forget(nodeid, nlookup);
        Ok(Reply::None)
    }

    /// FUSE_BATCH_FORGET: decrement refcounts for a batch of nodeids.
    pub fn batch_forget(
        &mut self,
        nodes: &[super::protocol2::ForgetNode],
    ) -> OxideResult<Reply> {
        self.nodeids.batch_forget(nodes);
        Ok(Reply::None)
    }

    // ── GETATTR ──────────────────────────────────────────────────────

    /// FUSE_GETATTR: return the attributes of `nodeid`.
    pub fn getattr(&mut self, nodeid: u64) -> OxideResult<Reply> {
        let zoid = self.zoid(nodeid)?;
        let t = self.txg();
        let zstat = self.zfs_mut()?.getattr(zoid, t)?;
        Ok(Reply::Attr(Self::zstat_to_attr(zoid, &zstat)))
    }

    // ── SETATTR ──────────────────────────────────────────────────────

    /// FUSE_SETATTR: set attributes on `nodeid`.
    ///
    /// `valid` is the `FATTR_*` bitmask; `size`, `mode`, `uid`, `gid`,
    /// `atime`, `mtime` are the new values (only the fields whose
    /// corresponding `FATTR_*` bit is set in `valid` are applied).
    pub fn setattr(
        &mut self,
        nodeid: u64,
        valid: u32,
        size: u64,
        mode: u32,
        uid: u32,
        gid: u32,
        atime: u64,
        mtime: u64,
    ) -> OxideResult<Reply> {
        use super::protocol2::{
            FATTR_ATIME, FATTR_GID, FATTR_MODE, FATTR_MTIME, FATTR_SIZE, FATTR_UID,
        };
        use oxidefs_zfs::zfsfs::{
            ZFS_SET_ATIME, ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_MTIME, ZFS_SET_SIZE, ZFS_SET_UID,
        };

        let zoid = self.zoid(nodeid)?;
        let mut mask: u64 = 0;

        if valid & FATTR_MODE != 0 {
            mask |= ZFS_SET_MODE;
        }
        if valid & FATTR_UID != 0 {
            mask |= ZFS_SET_UID;
        }
        if valid & FATTR_GID != 0 {
            mask |= ZFS_SET_GID;
        }
        if valid & FATTR_SIZE != 0 {
            mask |= ZFS_SET_SIZE;
        }
        if valid & FATTR_ATIME != 0 {
            mask |= ZFS_SET_ATIME;
        }
        if valid & FATTR_MTIME != 0 {
            mask |= ZFS_SET_MTIME;
        }

        if mask != 0 {
            let now = self.now();
            let t = self.txg();
            self.zfs_mut()?.setattr(zoid, mask, mode as u64, uid as u64, gid as u64, size, atime, mtime, t, now)?;
            self.commit()?;
        }

        // FUSE_SETATTR returns a `fuse_attr_out` (the updated attributes
        // with a cache-validity header) — NOT a `fuse_entry_out`.
        let t = self.txg();
        let zstat = self.zfs_mut()?.getattr(zoid, t)?;
        Ok(Reply::AttrOut(Self::zstat_to_attr(zoid, &zstat)))
    }

    // ── OPEN ─────────────────────────────────────────────────────────

    /// FUSE_OPEN: open the file `nodeid` and return a file handle.
    pub fn open(&mut self, nodeid: u64, flags: u32) -> OxideResult<Reply> {
        let zoid = self.zoid(nodeid)?;
        // O_TRUNC: the kernel requests a truncate-to-zero on open. The
        // FUSE protocol does not pass O_TRUNC directly — the kernel sends
        // a SETATTR(size=0) before the OPEN when O_TRUNC is set. But some
        // FUSE daemons handle O_TRUNC in the OPEN reply's open_flags.
        // The `FUSE_ATOMIC_O_TRUNC` flag in the INIT reply tells the kernel
        // that the daemon will handle O_TRUNC atomically in OPEN.
        // If the daemon advertised FUSE_ATOMIC_O_TRUNC, the kernel will
        // NOT send a separate SETATTR — the daemon must truncate in OPEN.
        const O_TRUNC: u32 = 0o1000;
        if flags & O_TRUNC != 0 {
            let t = self.txg();
            self.zfs_mut()?.truncate(zoid, 0, t)?;
            self.commit()?;
        }
        let fh = self.new_fh();
        self.open_files.insert(
            fh,
            OpenFileEntry {
                zoid,
                is_dir: false,
                flags,
            },
        );
        Ok(Reply::Open(OpenOut {
            fh,
            open_flags: 0,
            backing_id: 0,
        }))
    }

    // ── READ ─────────────────────────────────────────────────────────

    /// FUSE_READ: read `len` bytes at `offset` from the file handle `fh`.
    pub fn read(&mut self, fh: u64, offset: u64, len: u64) -> OxideResult<Reply> {
        let zoid = self
            .open_files
            .get(&fh)
            .ok_or(Error::StaleHandle)?
            .zoid;
        let t = self.txg();
        let data = self.zfs_mut()?.read(zoid, offset, len, t)?;
        Ok(Reply::Data(data))
    }

    // ── WRITE ────────────────────────────────────────────────────────

    /// FUSE_WRITE: write `data` at `offset` to the file handle `fh`.
    pub fn write(&mut self, fh: u64, offset: u64, data: &[u8]) -> OxideResult<Reply> {
        let zoid = self
            .open_files
            .get(&fh)
            .ok_or(Error::StaleHandle)?
            .zoid;
        let now = self.now();
        let t = self.txg();
        let _new_size = self.zfs_mut()?.write(zoid, offset, data, t, now)?;
        self.commit()?;
        Ok(Reply::Written(data.len() as u32))
    }

    // ── STATFS ───────────────────────────────────────────────────────

    /// FUSE_STATFS: return the filesystem statistics.
    pub fn statfs(&mut self) -> OxideResult<Reply> {
        let s: ZstatFs = self.zfs_mut()?.statfs();
        let st = Statfs {
            blocks: s.f_blocks,
            bfree: s.f_bfree,
            bavail: s.f_bavail,
            files: s.f_files,
            ffree: s.f_ffree,
            bsize: s.f_bsize as u32,
            namelen: s.f_namemax as u32,
            frsize: s.f_bsize as u32,
            padding: 0,
            spare: [0; 6],
        };
        Ok(Reply::Statfs(st))
    }

    // ── RELEASE ──────────────────────────────────────────────────────

    /// FUSE_RELEASE: release the file handle `fh`.
    pub fn release(&mut self, fh: u64) -> OxideResult<Reply> {
        self.open_files.remove(&fh);
        Ok(Reply::None)
    }

    // ── FSYNC ────────────────────────────────────────────────────────

    /// FUSE_FSYNC: synchronise the file (no-op: the engine is write-through).
    pub fn fsync(&mut self, fh: u64) -> OxideResult<Reply> {
        // Verify the handle is valid.
        self.open_files.get(&fh).ok_or(Error::StaleHandle)?;
        Ok(Reply::None)
    }

    // ── FLUSH ────────────────────────────────────────────────────────

    /// FUSE_FLUSH: flush the file (no-op).
    pub fn flush(&mut self, fh: u64) -> OxideResult<Reply> {
        self.open_files.get(&fh).ok_or(Error::StaleHandle)?;
        Ok(Reply::None)
    }

    // ── MKDIR ────────────────────────────────────────────────────────

    /// FUSE_MKDIR: create directory `name` in `nodeid`.
    pub fn mkdir(&mut self, nodeid: u64, name: &str, mode: u32, umask: u32) -> OxideResult<Reply> {
        let parent_zoid = self.zoid(nodeid)?;
        let now = self.now();
        let eff_mode = (mode as u64) & !(umask as u64) | S_IFDIR; // apply umask, keep S_IFDIR
        let t = self.txg();
        let child_zoid = self.zfs_mut()?.mkdir(parent_zoid, name.as_bytes(), t, now, 0, 0, eff_mode)?;
        self.commit()?;
        self.record_name(child_zoid, parent_zoid, name);
        let child_nodeid = self.alloc_nodeid(child_zoid);
        let entry = self.entry_out(child_nodeid, child_zoid)?;
        Ok(Reply::Entry(entry))
    }

    // ── UNLINK ───────────────────────────────────────────────────────

    /// FUSE_UNLINK: remove file `name` from `nodeid`.
    pub fn unlink(&mut self, nodeid: u64, name: &str) -> OxideResult<Reply> {
        let parent_zoid = self.zoid(nodeid)?;
        let t = self.txg();
        self.zfs_mut()?.unlink(parent_zoid, name.as_bytes(), t)?;
        self.commit()?;
        Ok(Reply::None)
    }

    // ── RMDIR ────────────────────────────────────────────────────────

    /// FUSE_RMDIR: remove empty directory `name` from `nodeid`.
    pub fn rmdir(&mut self, nodeid: u64, name: &str) -> OxideResult<Reply> {
        let parent_zoid = self.zoid(nodeid)?;
        let t = self.txg();
        self.zfs_mut()?.rmdir(parent_zoid, name.as_bytes(), t)?;
        self.commit()?;
        Ok(Reply::None)
    }

    // ── RENAME ───────────────────────────────────────────────────────

    /// FUSE_RENAME: rename `name` in `nodeid` to `new_name` in `new_nodeid`.
    pub fn rename(&mut self, nodeid: u64, name: &str, new_nodeid: u64, new_name: &str) -> OxideResult<Reply> {
        let sdir = self.zoid(nodeid)?;
        let tdir = self.zoid(new_nodeid)?;
        let t = self.txg();
        self.zfs_mut()?.rename(sdir, name.as_bytes(), tdir, new_name.as_bytes(), t)?;
        self.commit()?;
        Ok(Reply::None)
    }

    // ── LINK ─────────────────────────────────────────────────────────

    /// FUSE_LINK: create hard link `name` in `nodeid` to `old_nodeid`.
    ///
    /// The FUSE protocol names the source by its nodeid only, but the
    /// engine's `link` needs the source *directory and name* — so the
    /// session's name cache ([`Self::record_name`], populated by
    /// `LOOKUP` / `CREATE` / `MKDIR` / `READDIR`) supplies it. If the
    /// cache has no record (the source was never looked up on this
    /// mount), the op fails with `ENOSYS`.
    pub fn link(&mut self, old_nodeid: u64, nodeid: u64, name: &str) -> OxideResult<Reply> {
        let old_zoid = self.zoid(old_nodeid)?;
        let tdir = self.zoid(nodeid)?;
        let NameRec { parent: sdir, name: sname } = self
            .names
            .get(&old_zoid)
            .cloned()
            .ok_or(Error::NotSupported)?;
        let t = self.txg();
        self.zfs_mut()?
            .link(sdir, sname.as_bytes(), tdir, name.as_bytes(), t)?;
        self.commit()?;
        // Remember the new name too (it may be the next link's source).
        self.record_name(old_zoid, tdir, name);
        // FUSE_LINK returns a `fuse_entry_out` (the linked inode entry).
        Ok(Reply::Entry(self.entry_out(nodeid, old_zoid)?))
    }

    // ── OPENDIR ──────────────────────────────────────────────────────

    /// FUSE_OPENDIR: open directory `nodeid` and return a file handle.
    pub fn opendir(&mut self, nodeid: u64, flags: u32) -> OxideResult<Reply> {
        let zoid = self.zoid(nodeid)?;
        let fh = self.new_fh();
        self.open_files.insert(
            fh,
            OpenFileEntry {
                zoid,
                is_dir: true,
                flags,
            },
        );
        Ok(Reply::Open(OpenOut {
            fh,
            open_flags: 0,
            backing_id: 0,
        }))
    }

    // ── READDIR ──────────────────────────────────────────────────────

    /// FUSE_READDIR: enumerate the directory handle `fh` starting at
    /// `offset`.
    ///
    /// The engine's `zfs.readdir` returns all entries at once (no
    /// pagination). The `offset` parameter is ignored (a 0 offset
    /// returns all entries; a non-zero offset returns an empty list,
    /// signalling end of directory).
    pub fn readdir(&mut self, fh: u64, offset: u64) -> OxideResult<Reply> {
        let entry = self
            .open_files
            .get(&fh)
            .ok_or(Error::StaleHandle)?;
        if !entry.is_dir {
            return Err(Error::NotADirectory);
        }
        let dir_zoid = entry.zoid; // copy out: the borrow must end before self mutation

        if offset > 0 {
            // Non-zero offset: the kernel has already read all entries.
            return Ok(Reply::Readdir(Vec::new()));
        }

        let t = self.txg();
        let entries = self.zfs_mut()?.readdir(dir_zoid, t)?;
        let mut buf = Vec::new();

        for (i, (name, child_zoid)) in entries.iter().enumerate() {
            self.record_name(*child_zoid, dir_zoid, name);
            let ino = *child_zoid;
            let off = (i + 1) as u64;
            let name_bytes = name.as_bytes();
            let namelen = name_bytes.len() as u32;

            // Determine dtype from the child's mode.
            let dtype = self.child_dtype(*child_zoid);

            // Encode: ino(8) + off(8) + namelen(4) + dtype(4) + name
            buf.extend_from_slice(&ino.to_le_bytes());
            buf.extend_from_slice(&off.to_le_bytes());
            buf.extend_from_slice(&namelen.to_le_bytes());
            buf.extend_from_slice(&dtype.to_le_bytes());
            buf.extend_from_slice(name_bytes);
            // Pad to 8-byte boundary.
            let total = 24 + namelen as usize;
            let pad = (8 - (total % 8)) % 8;
            for _ in 0..pad {
                buf.push(0);
            }
        }

        Ok(Reply::Readdir(buf))
    }

    /// Get the `dtype` for a child zoid (best-effort: does a `getattr`).
    fn child_dtype(&mut self, zoid: u64) -> u32 {
        let t = self.txg();
        match self.zfs.as_mut().expect("the engine").znode(zoid, t) {
            Ok(znode) => {
                if znode.is_dir() {
                    4 // DT_DIR
                } else if znode.is_file() {
                    8 // DT_REG
                } else {
                    1 // DT_UNKNOWN
                }
            }
            Err(_) => 1, // DT_UNKNOWN
        }
    }

    // ── RELEASEDIR ───────────────────────────────────────────────────

    /// FUSE_RELEASEDIR: release the directory handle `fh`.
    pub fn releasedir(&mut self, fh: u64) -> OxideResult<Reply> {
        self.open_files.remove(&fh);
        Ok(Reply::None)
    }

    // ── FSYNCDIR ─────────────────────────────────────────────────────

    /// FUSE_FSYNCDIR: synchronise the directory (no-op).
    pub fn fsyncdir(&mut self, fh: u64) -> OxideResult<Reply> {
        self.open_files.get(&fh).ok_or(Error::StaleHandle)?;
        Ok(Reply::None)
    }

    // ── ACCESS ───────────────────────────────────────────────────────

    /// FUSE_ACCESS: check access to `nodeid` (no-op: we allow all access).
    pub fn access(&mut self, nodeid: u64, _mask: u32) -> OxideResult<Reply> {
        // Verify the inode exists.
        self.zoid(nodeid)?;
        Ok(Reply::None)
    }

    // ── CREATE ───────────────────────────────────────────────────────

    /// FUSE_CREATE: create file `name` in `nodeid` and return an
    /// entry + open handle.
    pub fn create(
        &mut self,
        nodeid: u64,
        name: &str,
        mode: u32,
        umask: u32,
        flags: u32,
    ) -> OxideResult<Reply> {
        let parent_zoid = self.zoid(nodeid)?;
        let now = self.now();
        let eff_mode = (mode as u64) & !(umask as u64) | S_IFREG; // apply umask, keep S_IFREG
        let t = self.txg();
        let child_zoid = self.zfs_mut()?.create(parent_zoid, name.as_bytes(), t, now, 0, 0, eff_mode)?;
        self.commit()?;
        self.record_name(child_zoid, parent_zoid, name);
        let child_nodeid = self.alloc_nodeid(child_zoid);
        let entry = self.entry_out(child_nodeid, child_zoid)?;
        let fh = self.new_fh();
        self.open_files.insert(
            fh,
            OpenFileEntry {
                zoid: child_zoid,
                is_dir: false,
                flags,
            },
        );
        Ok(Reply::Create {
            entry,
            open: OpenOut {
                fh,
                open_flags: 0,
                backing_id: 0,
            },
        })
    }

    // ── DESTROY ──────────────────────────────────────────────────────

    /// FUSE_DESTROY: clean up the session (called by the kernel on
    /// unmount). Frees **every** nodeid — including the root, since the
    /// kernel is done with the whole tree — and every open handle.
    ///
    /// After `DESTROY` the kernel holds no references at all, so the
    /// `NodeidTable` is emptied entirely (not merely reset to the root as
    /// [`NodeidTable::clear`] does by default): a stray later request to
    /// nodeid 1 is then a stale reference and maps to `ENOENT`.
    pub fn destroy(&mut self) -> OxideResult<Reply> {
        self.nodeids.forget_all_including_root();
        self.open_files.clear();
        Ok(Reply::None)
    }

    // ── LSEEK ────────────────────────────────────────────────────────

    /// FUSE_LSEEK: seek to the next non-zero byte (not supported by
    /// the engine; returns ENOSYS).
    pub fn lseek(&mut self, _fh: u64, _offset: u64, _whence: u32) -> OxideResult<Reply> {
        Err(Error::NotSupported)
    }

    // ── FALLOCATE ────────────────────────────────────────────────────

    /// FUSE_FALLOCATE: preallocate (not supported by the engine).
    pub fn fallocate(&mut self, _fh: u64, _offset: u64, _length: u64, _mode: u32) -> OxideResult<Reply> {
        Err(Error::NotSupported)
    }

    // ─────────────────────────────────────────────────────────────────
    // High-level (libfuse3 / FreeBSD) entry points
    //
    // The libfuse3 **high-level** API is *path-based* (it hands the
    // callback a mount-relative path, not a `nodeid`), and it splits
    // `SETATTR` into `chmod` / `chown` / `truncate` / `utimens` instead
    // of one `FATTR_*`-masked call. These methods resolve the path
    // against the engine (a `lookup` walk from the root) and drive the
    // **same** `Zfs` VFS ops as the nodeid-based entry points above —
    // the front-end that needs them is the FreeBSD FUSE front-end
    // (crate `fuse3`, `#[cfg(target_os = "freebsd")]`), which talks to
    // the FreeBSD `fusefs` kernel module through libfuse3 rather than
    // the Linux `/dev/fuse` char device. They return the engine's raw
    // `Zstat` / `ZstatFs` (not the Linux-wire [`Reply`]) because the
    // front-end fills the host's `struct stat` / `statvfs` directly.
    // ─────────────────────────────────────────────────────────────────

    /// Resolve a mount-relative `path` to an engine `zoid` by walking
    /// `lookup` from the root. The empty path (or `/`) is the root.
    pub fn path_to_zoid(&mut self, path: &str) -> OxideResult<u64> {
        let mut zoid = self.zfs_mut()?.root();
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let t = self.txg();
            zoid = self.zfs_mut()?.lookup(zoid, comp.as_bytes(), t)?;
        }
        Ok(zoid)
    }

    /// The engine `Zstat` for `path` (the front-end fills `struct stat`).
    pub fn getattr_path(&mut self, path: &str) -> OxideResult<Zstat> {
        let zoid = self.path_to_zoid(path)?;
        let t = self.txg();
        self.zfs_mut()?.getattr(zoid, t)
    }

    /// The engine `Zstat` for an open handle `fh` (the front-end fills
    /// `struct stat` for the `readdir` filler).
    pub fn stat_zoid(&mut self, zoid: u64) -> OxideResult<Zstat> {
        let t = self.txg();
        self.zfs_mut()?.getattr(zoid, t)
    }

    /// Split a path into its `(parent path, leaf name)` pair. The parent
    /// of a top-level file is the empty string (the root).
    fn split_parent(path: &str) -> (String, String) {
        let p = path.trim_start_matches('/');
        match p.rfind('/') {
            Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
            None => (String::new(), p.to_string()),
        }
    }

    /// Create a regular file `path` with `mode` (the `create` callback).
    pub fn create_path(&mut self, path: &str, mode: u32) -> OxideResult<()> {
        let (parent, name) = Self::split_parent(path);
        let parent_zoid = self.path_to_zoid(&parent)?;
        let now = self.now();
        let t = self.txg();
        self.zfs_mut()?
            .create(parent_zoid, name.as_bytes(), t, now, 0, 0, mode as u64 | S_IFREG)?;
        self.commit()?;
        Ok(())
    }

    /// Create a directory `path` with `mode` (the `mkdir` callback).
    pub fn mkdir_path(&mut self, path: &str, mode: u32) -> OxideResult<()> {
        let (parent, name) = Self::split_parent(path);
        let parent_zoid = self.path_to_zoid(&parent)?;
        let now = self.now();
        let t = self.txg();
        self.zfs_mut()?
            .mkdir(parent_zoid, name.as_bytes(), t, now, 0, 0, mode as u64 | S_IFDIR)?;
        self.commit()?;
        Ok(())
    }

    /// Remove the file `path` (the `unlink` callback).
    pub fn unlink_path(&mut self, path: &str) -> OxideResult<()> {
        let (parent, name) = Self::split_parent(path);
        let parent_zoid = self.path_to_zoid(&parent)?;
        let t = self.txg();
        self.zfs_mut()?.unlink(parent_zoid, name.as_bytes(), t)?;
        self.commit()
    }

    /// Remove the empty directory `path` (the `rmdir` callback).
    pub fn rmdir_path(&mut self, path: &str) -> OxideResult<()> {
        let (parent, name) = Self::split_parent(path);
        let parent_zoid = self.path_to_zoid(&parent)?;
        let t = self.txg();
        self.zfs_mut()?.rmdir(parent_zoid, name.as_bytes(), t)?;
        self.commit()
    }

    /// Rename `from` to `to` (the `rename` callback).
    pub fn rename_path(&mut self, from: &str, to: &str) -> OxideResult<()> {
        let (sdir, sname) = Self::split_parent(from);
        let (tdir, tname) = Self::split_parent(to);
        let sdir_zoid = self.path_to_zoid(&sdir)?;
        let tdir_zoid = self.path_to_zoid(&tdir)?;
        let t = self.txg();
        self.zfs_mut()?
            .rename(sdir_zoid, sname.as_bytes(), tdir_zoid, tname.as_bytes(), t)?;
        self.commit()
    }

    /// Create a hard link `newname` to the existing file `oldname`
    /// (the `link` callback: `oldname` is the source, `newname` the new
    /// name — both full paths).
    pub fn link_path(&mut self, oldname: &str, newname: &str) -> OxideResult<()> {
        let (sdir, sname) = Self::split_parent(oldname);
        let (tdir, tname) = Self::split_parent(newname);
        let sdir_zoid = self.path_to_zoid(&sdir)?;
        let tdir_zoid = self.path_to_zoid(&tdir)?;
        let t = self.txg();
        self.zfs_mut()?
            .link(sdir_zoid, sname.as_bytes(), tdir_zoid, tname.as_bytes(), t)?;
        self.commit()
    }

    /// Change the mode of `path` (the `chmod` callback).
    pub fn chmod_path(&mut self, path: &str, mode: u32) -> OxideResult<()> {
        let zoid = self.path_to_zoid(path)?;
        let now = self.now();
        let t = self.txg();
        self.zfs_mut()?
            .setattr(zoid, ZFS_SET_MODE, mode as u64, 0, 0, 0, 0, 0, t, now)?;
        self.commit()
    }

    /// Change the owner / group of `path` (the `chown` callback).
    pub fn chown_path(&mut self, path: &str, uid: u32, gid: u32) -> OxideResult<()> {
        let zoid = self.path_to_zoid(path)?;
        let now = self.now();
        let t = self.txg();
        self.zfs_mut()?
            .setattr(zoid, ZFS_SET_UID | ZFS_SET_GID, 0, uid as u64, gid as u64, 0, 0, 0, t, now)?;
        self.commit()
    }

    /// Truncate `path` to `size` (the `truncate` callback).
    pub fn truncate_path(&mut self, path: &str, size: u64) -> OxideResult<()> {
        let zoid = self.path_to_zoid(path)?;
        let t = self.txg();
        self.zfs_mut()?.truncate(zoid, size, t)?;
        self.commit()
    }

    /// Filesystem statistics (the `statfs` callback): the engine `ZstatFs`
    /// (the front-end fills the host `struct statvfs`).
    pub fn statfs_raw(&mut self) -> ZstatFs {
        self.zfs.as_ref().expect("the engine").statfs()
    }

    // ── open-handle (fh) entry points for the high-level API ────────
    // The high-level API passes an opaque file handle (it stores it in
    // `fi->fh` at `open` / `create` / `opendir`, and hands it back in
    // `read` / `write` / `release` / …). We store the engine `zoid` as
    // the handle, reusing the same open-file table the nodeid path uses.

    /// Open the file at `path` for data I/O; return the file handle
    /// (resolves `path` → `zoid`, then opens it — the `open` callback).
    pub fn open_path(&mut self, path: &str, flags: u32) -> OxideResult<u64> {
        let zoid = self.path_to_zoid(path)?;
        self.open_zoid(zoid, flags)
    }

    /// Open the directory at `path` for `readdir`; return the file handle
    /// (resolves `path` → `zoid`, then opens it — the `opendir` callback).
    pub fn opendir_path(&mut self, path: &str, flags: u32) -> OxideResult<u64> {
        let zoid = self.path_to_zoid(path)?;
        self.opendir_zoid(zoid, flags)
    }

    /// Open the file `zoid` for data I/O; return the file handle. The
    /// `open` callback resolves `path` → `zoid` and then calls this.
    pub fn open_zoid(&mut self, zoid: u64, flags: u32) -> OxideResult<u64> {
        // `O_TRUNC` (0o1000): the high-level API may ask for a truncate
        // on open; the engine is write-through, so a size-0 write is the
        // C-faithful truncate.
        const O_TRUNC: u32 = 0o1000;
        if flags & O_TRUNC != 0 {
            let t = self.txg();
            self.zfs_mut()?.truncate(zoid, 0, t)?;
            self.commit()?;
        }
        let fh = self.new_fh();
        self.open_files.insert(
            fh,
            OpenFileEntry {
                zoid,
                is_dir: false,
                flags,
            },
        );
        Ok(fh)
    }

    /// Open the directory `zoid` for `readdir`; return the file handle
    /// (the `opendir` callback resolves `path` → `zoid` then calls this).
    pub fn opendir_zoid(&mut self, zoid: u64, flags: u32) -> OxideResult<u64> {
        let fh = self.new_fh();
        self.open_files.insert(
            fh,
            OpenFileEntry {
                zoid,
                is_dir: true,
                flags,
            },
        );
        Ok(fh)
    }

    /// The `(name, child zoid)` entries of the directory handle `fh`
    /// (the `readdir` callback feeds them to libfuse's filler).
    pub fn readdir_zoid(&mut self, fh: u64) -> OxideResult<Vec<(String, u64)>> {
        let entry = self.open_files.get(&fh).ok_or(Error::StaleHandle)?;
        if !entry.is_dir {
            return Err(Error::NotADirectory);
        }
        let zoid = entry.zoid;
        let t = self.txg();
        let entries = self.zfs_mut()?.readdir(zoid, t)?;
        for (name, child) in &entries {
            self.record_name(*child, zoid, name);
        }
        Ok(entries)
    }

    /// Read `len` bytes at `off` from the handle `fh` (the `read` callback).
    pub fn read_fh(&mut self, fh: u64, off: u64, len: u64) -> OxideResult<Vec<u8>> {
        let zoid = self.open_files.get(&fh).ok_or(Error::StaleHandle)?.zoid;
        let t = self.txg();
        self.zfs_mut()?.read(zoid, off, len, t)
    }

    /// Write `data` at `off` to the handle `fh`; return bytes written
    /// (the `write` callback).
    pub fn write_fh(&mut self, fh: u64, off: u64, data: &[u8]) -> OxideResult<u32> {
        let zoid = self.open_files.get(&fh).ok_or(Error::StaleHandle)?.zoid;
        let now = self.now();
        let t = self.txg();
        self.zfs_mut()?.write(zoid, off, data, t, now)?;
        self.commit()?;
        Ok(data.len() as u32)
    }

    /// Release the handle `fh` (the `release` / `releasedir` callback).
    pub fn release_fh(&mut self, fh: u64) -> OxideResult<()> {
        self.open_files.remove(&fh);
        Ok(())
    }

    /// Verify `fh` is a live handle (the `fsync` / `fsyncdir` / `flush`
    /// callbacks — the engine is write-through, so this is a no-op once
    /// the handle is valid).
    pub fn touch_fh(&mut self, fh: u64) -> OxideResult<()> {
        self.open_files.get(&fh).ok_or(Error::StaleHandle)?;
        Ok(())
    }
}
