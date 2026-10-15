//! # Layer 8 — ZPL: the POSIX file system engine (the `fs` half of `zfsfs`)
//!
//! The VFS operation set over one dataset's DMU objset (PLAN §1 row 8,
//! `PLAN_LAYER_08_09_zpl_zvol.md` §4): a persistent dataset
//! ([`ZfsHeader`]) in object 3, a znode table in object 1, ZAP-backed
//! directory contents, block-backed file data, and a ZIL (intent log) for
//! crash consistency of the multi-step metadata operations.
//!
//! ## The object map (per dataset objset)
//!
//! | object (== zoid) | role |
//! |---|---|
//! | [`ZFS_ZNODE_OBJECT`] (1) | the znode table: block `zoid` = one [`ZnodeRecord`] |
//! | [`ZFS_ROOT_OBJECT`] (2)  | the root directory (a ZAP) |
//! | [`ZFS_HEADER_OBJECT`] (3)| block 0 = the [`ZfsHeader`] (the ZIL header + the scalars) |
//! | `≥ 5`                   | a file's data blocks, or a directory's ZAP |
//!
//! ## Durability (the crash-consistency spine)
//!
//! Every mutation is applied durably (the DMU substrate is write-through:
//! data → dnode → superblock) and then logged to the ZIL, which is committed
//! **synchronously** (the LWB is durable before the mutation returns). On
//! [`Zfs::mount`], the ZIL is reset (the [`ZfsReplay`] vector re-applies
//! every un-replayed record — idempotently — and the stale log space is
//! crash-cleaned). That is the D04 `fsync`/`O_SYNC` guarantee.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the name / block buffers, `core` otherwise.
//! The engine is `Send` (the front-end shares it via `Arc + Mutex`); the
//! std build is for the unit tests (in-memory `MockExecutor` device).

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;
use oxidefs_kernel::sync::{Arc, Weak};

use crate::arc::ArcCache;
use crate::dmu::dnode::ot;
use crate::dmu::objset::Objset;
use crate::dmu::sendrecv::{
    recv_into, send_full, RecvBegin, SendBegin, StreamReader, StreamWriter,
};
use crate::dmu::space::{DmuSuperblock, DNODE_BYTES, SUPERBLOCK_OFFSET};
use crate::io::api::{zio_read_phys, zio_write_phys};
use crate::io::blkptr::BlkPtrRaw;
use crate::io::buf::ZioBuf;
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::{MockExecutor, Zio, ZioExecutor};
use crate::resume::ResumeToken;
use crate::sa::{SaHandle, SaOs, SA_LEGACY_ZPL_BONUSLEN};
use crate::zap::{Zap, ZapIo};
use crate::zil::abi::{
    Lr, LrCreate, LrLink, LrRemove, LrRename, LrSetattr, LrTruncate, LrWrite, WrState, TX_CREATE,
    TX_LINK, TX_MKDIR, TX_REMOVE, TX_RENAME, TX_RMDIR, TX_SETATTR, TX_TRUNCATE, TX_WRITE,
};
use crate::zil::zlog::{GetWriteData, Itx, Replay, Zilog};

use super::abi::{
    Fuid, QuotaRecord, ZfsHeader, ZnodePhys, ZnodeRecord, Zstat, ZstatFs, S_IFDIR, S_IFMT, S_IFREG,
    ZFS_DATASET_BLOCKSIZE, ZFS_FIRST_ZOID, ZFS_HEADER_MAGIC, ZFS_HEADER_OBJECT, ZFS_ROOT_OBJECT,
    ZFS_SET_ATIME, ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_MTIME, ZFS_SET_SIZE, ZFS_SET_UID,
    ZFS_ZAP_SALT, ZFS_ZNODE_OBJECT,
};

// ─────────────────────────────────────────────────────────────────────
// Space sink (K5 D3.3/D3.4) — the DSL accounting hook
// ─────────────────────────────────────────────────────────────────────

/// The pool-space sink a mounted dataset reports block births and kills
/// to (K5 D3.3/D3.4): the DSL layer charges its dataset record's
/// `used` / `refer` / `dd_used_breakdown` accounting (and the clone /
/// origin relationships behind them) for the blocks the ZPL data plane
/// allocates and frees. `Send + Sync` so a [`Zfs`] can be shared while
/// the sink's pool is driven elsewhere (the front-end holds the
/// `DslPool`).
pub trait SpaceSink: Send + Sync {
    /// `bytes` of block space are now used by the dataset (a born block;
    /// the inverse of [`Self::unduse_space`]).
    fn diduse_space(&self, bytes: u64);
    /// `bytes` of block space the dataset used are now free (a killed
    /// block; the inverse of [`Self::diduse_space`]).
    fn unduse_space(&self, bytes: u64);
}

/// Coerce a concrete [`Arc<T>`] (`T: SpaceSink`) into the object
/// [`Arc<dyn SpaceSink>`] a [`Zfs`]'s sink field holds.
///
/// The `oxidefs-kernel` [`Arc`] is `no_std` and has no stable
/// `CoerceUnsized` (that would need nightly `coerce_unsized` + `unsize`),
/// so — exactly as [`oxidefs_kernel::blockio`'s
/// `Arc<dyn BlockIo>::from_concrete`] does for the block-I/O surface — the
/// hand-off is a raw-pointer re-interpretation. `ArcInner` is `#[repr(C)]`
/// with the fixed-size fields (`count`, `weak`, `layout`) ahead of the
/// unsized `data`, so they sit at identical offsets in the concrete and
/// trait-object instantiations; and `Arc::drop` deallocates with the stored
/// `layout`, never a pointee-reconstructed one. The conversion is therefore
/// sound for any pointee alignment.
pub fn space_sink_from_concrete<T: SpaceSink + 'static>(t: Arc<T>) -> Arc<dyn SpaceSink> {
    let raw = t.into_raw();
    let coerced = raw as *const oxidefs_kernel::sync::ArcInner<dyn SpaceSink>;
    // SAFETY: the fixed-size prefix fields (`count`, `weak`, `layout`) are at
    // identical offsets in `ArcInner<T>` and `ArcInner<dyn SpaceSink>` (both
    // `#[repr(C)]`, `layout` ahead of the unsized `data`), so `Arc::drop`
    // — which only touches those prefix fields and deallocates with the
    // stored `layout` — is well-formed for the trait-object type; `raw` is a
    // valid, live, non-freed `ArcInner<T>` allocation.
    unsafe { Arc::from_raw(coerced) }
}

// ─────────────────────────────────────────────────────────────────────
// Shared I/O context (owned by the dataset, reachable by the ZIL callbacks)
// ─────────────────────────────────────────────────────────────────────

/// A type-erased [`ZioExecutor`] (the [`crate::dsl::pool::DslExecutor`]
/// pattern): wraps any executor so [`Shared`] (and the ZIL callbacks that
/// reach it) are non-generic.  The stack's I/O APIs take
/// `&impl ZioExecutor`, and a concrete wrapper satisfies that with the
/// executor behind the box — no trait-object `?Sized` bounds needed.
struct ErasedExecutor {
    inner: Box<dyn ZioExecutor + Send + Sync>,
}

impl ErasedExecutor {
    /// Wrap any executor.
    #[must_use]
    fn new(executor: impl ZioExecutor + Send + Sync + 'static) -> Self {
        Self {
            inner: Box::new(executor),
        }
    }
}

impl ZioExecutor for ErasedExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        self.inner.read(zio)
    }
    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        self.inner.write(zio)
    }
    fn flush(&self) -> Result<(), ZioError> {
        self.inner.flush()
    }
}

/// The immutable I/O context a [`Zfs`] dataset drives its substrate with.
///
/// It is shared (by `Arc`) with the [`Replay`](crate::zil::zlog::Replay) /
/// [`GetWriteData`](crate::zil::zlog::GetWriteData) callbacks the ZIL invokes
/// during commit / replay. Those callbacks reach it through a `Weak` handle
/// (see [`ZfsReplay`] / [`ZfsGetData`]) so no reference cycle forms (this
/// struct holds no pointer back to the dataset).
struct Shared {
    /// The ARC (admission / read cache).
    arc: ArcCache,
    /// The (erased) I/O backend.
    exec: Arc<ErasedExecutor>,
    /// The dataset's DMU objset id (== 1, the first).
    os_id: u64,
    /// The dataset's data block size (bytes).
    blocksize: u64,
    /// The vdev (pool) size in bytes (for `statfs`).
    vdev_size: u64,
}

// ─────────────────────────────────────────────────────────────────────
// Zfs — the dataset (the engine) + Inner — its state
// ─────────────────────────────────────────────────────────────────────

/// A mounted ZPL dataset: the VFS operation set over one DMU objset (C
/// `zfs.h` / `zfs_vnops.c`), with ZIL-backed crash consistency.
///
/// The caller (the FUSE/CLI front-end) supplies the transaction group and the
/// current time (seconds); the engine supplies the records and the durability.
/// [`Zfs::init`] creates a fresh dataset; [`Zfs::mount`] opens (and
/// crash-replays) an existing one.
pub struct Zfs {
    inner: Inner,
}

/// The dataset's state (the single source of durable truth is `sb`).
struct Inner {
    /// The pool superblock (the objset registry + space allocator).
    sb: DmuSuperblock,
    /// The dataset's DMU objset id.
    os_id: u64,
    /// The dataset's root-directory zoid (K9 G3.3 follow-up):
    /// [`ZFS_ROOT_OBJECT`] (2) in the zfsfs layout; the master node's
    /// micro-ZAP `ROOT` entry in a C layout (a live C dataset's root is 34
    /// in the golden layout, **not** the zfsfs convention). The front-end's
    /// path resolution and root-relative ops key off this.
    root: u64,
    /// The dataset header (persisted to object 3, block 0).
    header: ZfsHeader,
    /// The dataset's ZIL (restored from / written back to `header.zh`).
    zil: Zilog,
    /// The shared I/O context (also reachable by the ZIL callbacks).
    shared: Arc<Shared>,
    /// The dataset's data block size (bytes).
    blocksize: u64,
    /// The pool-space sink (K5 D3.3/D3.4): writes (block births) and
    /// unlink / rmdir (block kills) are reported to it so the DSL layer's
    /// `used` / `refer` accounting stays live. `None` for standalone
    /// datasets (unit-test datasets, the CLI write path without a DSL
    /// pool) — the ZPL data plane is unchanged either way.
    space_sink: Option<Arc<dyn SpaceSink>>,
    /// The znode storage layout (K9 G3.3): which on-disk form the engine
    /// translates reads from *and* writes to — the zfsfs object-1 table +
    /// ZIL, or a C dnode's 264-byte legacy ZPL bonus. The core create /
    /// mkdir / unlink / rmdir / rename / link / write / truncate / setattr
    /// mutations are layout-aware (I3) and run on both; the quota / projid /
    /// receive operations (which read the zfsfs object-1 table) stay
    /// zfsfs-only — see [`Self::require_zfsfs_layout`].
    layout: Layout,
}

/// The znode storage layout of a mounted dataset (K9 G3.3 I2).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// The zfsfs-native layout: the znode table in object 1 (block `zoid` =
    /// one [`ZnodeRecord`]), a directory's child ZAP at object `zoid`, the
    /// `ZfsHeader` in object 3, and the ZIL.
    Zfsfs,
    /// The C ZPL layout: each znode is a **dnode** (its `zoid`'s bonus is
    /// the 264-byte legacy ZPL SA bonus, the C `znode_phys_t`-equivalent),
    /// a directory's child ZAP lives in the **dir znode's own object**
    /// (an inline micro-ZAP for small dirs, a micro-ZAP block in the
    /// dnode's own block map otherwise — the live OpenZFS 2.4.4 layout),
    /// file data is the dnode's own block map — and there is **no** zfsfs
    /// header object or ZIL.
    C,
}

impl Layout {
    /// Mutation gate (K9 G3.3): the zfsfs-table-backed operations — the
    /// quota / projid setters and `recv` — read the object-1 znode table,
    /// which a C ZPL objset does not have (objects 1 / 3 are reserved there),
    /// so refuse them on a C mount explicitly instead of corrupting. The
    /// core create / mkdir / unlink / rmdir / rename / link / write / truncate
    /// / setattr mutations are layout-aware (I3) and run on both.
    fn require_zfsfs_layout(self) -> OxideResult<()> {
        if self == Layout::C {
            return Err(Error::NotSupported);
        }
        Ok(())
    }
}

/// An in-memory znode: the zoid plus the cached object-1 record (C
/// `znode_t`, the `zn_phys` portion). [`Zfs::znode`] hands these out.
pub struct Znode {
    /// The zoid (the file-system inode number).
    pub zoid: u64,
    /// The znode record (size / mode / uid / gid / times).
    pub rec: ZnodeRecord,
}

impl Znode {
    /// Construct a znode from a zoid and its record.
    #[must_use]
    pub fn new(zoid: u64, rec: ZnodeRecord) -> Self {
        Self { zoid, rec }
    }
    /// The file-type bits (`S_IFREG` / `S_IFDIR` / …).
    #[must_use]
    pub const fn ftype(&self) -> u64 {
        self.rec.ftype()
    }
    /// Whether this is a directory.
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        self.rec.ftype() == S_IFDIR
    }
    /// Whether this is a regular file.
    #[must_use]
    pub const fn is_file(&self) -> bool {
        self.rec.ftype() == S_IFREG
    }
    /// The project id (`0` = unset; C `SA_ZPL_PROJID`).
    #[must_use]
    pub const fn projid(&self) -> u64 {
        self.rec.zn_projid
    }
    /// The `stat` projection of this znode.
    #[must_use]
    pub fn to_stat(&self) -> Zstat {
        znode_to_stat(self.zoid, &self.rec)
    }
}

/// The C ZPL root zoid (K9 G3.3 follow-up): the master node's (object
/// [`ZFS_ZNODE_OBJECT`]) micro-ZAP `ROOT` entry — a live C dataset's root is
/// **not** the zfsfs-conventional [`ZFS_ROOT_OBJECT`] (2) (OpenZFS allocates
/// it after the reserved 1–36; 34 in the golden layout). Any error (a
/// simplified fixture's master node without a ZAP, or a master node without
/// the entry) falls back to the zfsfs convention, keeping both layouts' read
/// paths working.
fn c_root_zoid<E: ZioExecutor + Send + Sync>(
    arc: &ArcCache,
    exec: &E,
    sb: &DmuSuperblock,
    os_id: u64,
    txg: Txg,
) -> u64 {
    let io = ZapIo::new(txg, arc, exec);
    Zap::open(sb.clone(), os_id, ZFS_ZNODE_OBJECT, &io)
        .and_then(|mut zap| zap.lookup(b"ROOT", &io))
        .unwrap_or(ZFS_ROOT_OBJECT)
}

impl Zfs {
    // -- lifecycle (C `zfs_dataset_create` / `zfs_znode`) -----------------

    /// Create a fresh dataset on a vdev of `vdev_size` (C `zfs_dataset_create`
    /// + the objset/znode/ZAP bootstrap): the dataset's DMU objset, the
    /// header object, the root-directory znode, and the root-directory ZAP.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the bootstrap;
    /// - the mapped ZIO error on a write failure.
    pub fn init(
        vdev_size: u64,
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        txg: Txg,
        now: u64,
    ) -> OxideResult<Zfs> {
        let os_id: u64 = 1;
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let mut os = Objset::create(vdev_size, blocksize)?;
        debug_assert_eq!(os.id(), os_id);

        // Object 3 block 0 — the dataset header (the ZIL header is zeroed;
        // the `next_zoid` counter starts past the reserved 1..=4).
        let header = ZfsHeader::new(1, ZFS_FIRST_ZOID);
        os.write(
            ZFS_HEADER_OBJECT,
            0,
            pad(header.to_bytes(), blocksize as usize),
            txg,
            &arc,
            &exec,
        )?;

        // Object 1 block 2 — the root-directory znode record.
        let root_rec = dir_record(ZFS_ROOT_OBJECT, now, 0, 0, 0o755);
        os.write(
            ZFS_ZNODE_OBJECT,
            ZFS_ROOT_OBJECT,
            pad(root_rec.to_bytes(), blocksize as usize),
            txg,
            &arc,
            &exec,
        )?;

        // Object 2 block 0 — the root-directory ZAP (a fresh micro header).
        let micro = micro_zap_block0(blocksize)?;
        os.write(ZFS_ROOT_OBJECT, 0, micro, txg, &arc, &exec)?;

        let sb = os.close();

        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size,
        });
        let weak = Arc::downgrade(&shared);
        let mut zil = Zilog::new(os_id, blocksize);
        zil.set_replay(Box::new(ZfsReplay { core: weak.clone() }));
        zil.get_data = Some(Box::new(ZfsGetData { core: weak }));

        Ok(Zfs {
            inner: Inner {
                sb,
                os_id,
                root: ZFS_ROOT_OBJECT,
                header,
                zil,
                shared,
                blocksize,
                space_sink: None,
                layout: Layout::Zfsfs,
            },
        })
    }

    /// Open (mount) an existing dataset on the device (C `zfs_mount`): load
    /// the superblock + header, restore the ZIL from the header, and
    /// **crash-replay** any un-replayed intent-log records (idempotently)
    /// before crash-cleaning the stale log space.
    ///
    /// This is the **standalone-vdev** special case: the superblock is read
    /// from the device and the dataset is the pool's first objset (`os_id =
    /// 1`). Mounting over an *already-loaded* pool superblock and an
    /// arbitrary dataset objset id is [`Zfs::mount_objset`].
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a bad header (magic) or superblock;
    /// - [`Error::Io`] / [`Error::NotSupported`] — a replayed record failed
    ///   (the open aborts, matching the C `zil_replay` behavior);
    /// - the mapped ZIO error on a read / write failure.
    pub fn mount(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        let sb = read_superblock(&exec, txg)?;
        Self::mount_core(arc, exec, sb, 1, txg)
    }

    /// Open (mount) a dataset over an **already-loaded** pool superblock `sb`
    /// and an **arbitrary** objset id `os_id` (C `dmu_objset_open`): the
    /// **in-pool** path, where the pool's superblock is provided and the
    /// dataset is one of many objsets (its `dsobj`) rather than the
    /// standalone-vdev special case (`Zfs::mount`, objset 1 over a freshly-
    /// read superblock).
    ///
    /// The superblock is not re-read from the device: it is taken by value
    /// from the caller (the DSL layer's already-loaded pool superblock).
    ///
    /// # Errors
    ///
    /// As [`Zfs::mount`], plus:
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in `sb`.
    pub fn mount_objset(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        Self::mount_core(arc, exec, sb, os_id, txg)
    }

    /// Open (mount) a **C-layout ZPL** dataset over an **already-loaded** pool
    /// superblock `sb` and objset id `os_id` (K9 G3.3 I2): the A→B in-pool
    /// read path, where the dataset's znodes are C dnodes (bonus = the 264-
    /// byte legacy ZPL SA bonus, a directory's child ZAP in the dir znode's
    /// own object) rather than the zfsfs-native object map.
    ///
    /// A C dataset has **no** zfsfs header object (object 3) and **no** ZIL —
    /// so unlike [`Self::mount_core`] this performs no header / ZIL I/O and
    /// no replay: the `ZfsHeader` / `Zilog` fields are dummies, unused by the
    /// C read path (`getattr` / `znode` / `readdir` / `lookup` / `read`) or
    /// the C write path (I3: `create` / `mkdir` / `unlink` / `rmdir` /
    /// `rename` / `link` / `write` / `truncate` / `setattr` — the DMU ops are
    /// write-through, so there is no ZIL to log to or header to write back).
    /// The zfsfs-table-backed operations (quota / projid setters, `recv`)
    /// still refuse with [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in `sb`.
    pub fn mount_c(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        // Verify the objset exists (the open also loads the dnode registry);
        // no header / ZIL I/O (a C dataset carries neither).
        let sb = {
            let os = Objset::open(sb, &arc, os_id, txg, &exec)?;
            os.close()
        };
        // The C root zoid (the master node's micro-ZAP `ROOT` entry) — a
        // live C dataset's root is **not** the zfsfs-conventional object 2
        // (OpenZFS allocates it after the reserved 1–36; 34 in the golden
        // layout). Any error (a simplified fixture's master node without a
        // ZAP, or a master node without the entry) falls back to the zfsfs
        // convention, keeping both layouts' read paths working.
        let root = c_root_zoid(&arc, &exec, &sb, os_id, txg);
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size: sb.vdev_size,
        });
        Ok(Zfs {
            inner: Inner {
                sb,
                os_id,
                root,
                // Dummies: a C dataset has no header object / ZIL; the C
                // read path never touches these (the mutation gate refuses
                // before any ZIL / header write could happen).
                header: ZfsHeader::new(1, ZFS_FIRST_ZOID),
                zil: Zilog::new(os_id, blocksize),
                shared,
                blocksize,
                space_sink: None,
                layout: Layout::C,
            },
        })
    }

    /// The shared open path for both [`Zfs::mount`] and [`Zfs::mount_objset`]:
    /// load the header + ZIL from an already-loaded superblock `sb` for objset
    /// `os_id`, crash-replay any un-replayed intent-log records (idempotently)
    /// before crash-cleaning the stale log space, and persist the
    /// (crash-cleaned) header + superblock so the durable state reflects the
    /// replay.
    ///
    /// `exec` is borrowed for the header read, then moved into the (erased) I/O
    /// context; all borrows complete before the move.
    fn mount_core(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let mut sb = sb;

        // The header (object 3, block 0).
        let mut os = Objset::open(sb.clone(), &arc, os_id, txg, &exec)?;
        let block = os.read(ZFS_HEADER_OBJECT, 0, txg, &arc, &exec)?;
        sb = os.close();
        if block.len() < ZfsHeader::SIZE {
            return Err(Error::Corrupt);
        }
        let mut header = ZfsHeader::from_bytes(&block);
        if header.magic != ZFS_HEADER_MAGIC {
            return Err(Error::Corrupt);
        }

        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size: sb.vdev_size,
        });
        let weak = Arc::downgrade(&shared);
        let mut zil = Zilog::with_header(os_id, blocksize, header.zh);
        zil.set_replay(Box::new(ZfsReplay { core: weak.clone() }));
        zil.get_data = Some(Box::new(ZfsGetData { core: weak }));

        // The open path: replay the un-replayed records, then crash-clean.
        zil.reset(&mut sb, shared.exec.as_ref())?;
        header.zh = zil.header;

        let inner = Inner {
            sb,
            os_id,
            root: ZFS_ROOT_OBJECT,
            header,
            zil,
            shared,
            blocksize,
            space_sink: None,
            layout: Layout::Zfsfs,
        };
        let mut zfs = Zfs { inner };
        // Persist the (crash-cleaned) header + superblock so the durable
        // state reflects the replay.
        zfs.persist_header_and_sb(txg)?;
        Ok(zfs)
    }

    /// Wire the dataset's pool-space sink (K5 D3.3/D3.4): subsequent
    /// writes (block births) and unlink / rmdir (block kills) are reported
    /// to `sink` (the DSL layer's `used` / `refer` / breakdown
    /// accounting). Non-breaking: a dataset created without a sink
    /// behaves exactly as before.
    #[must_use]
    pub fn with_space_sink(mut self, sink: Arc<dyn SpaceSink>) -> Self {
        self.inner.space_sink = Some(sink);
        self
    }

    /// Close the dataset, handing back the pool superblock (every write is
    /// already durable, so this is a hand-off, not a flush).
    pub fn close(self) -> DmuSuperblock {
        self.inner.sb
    }

    /// The dataset's root-directory zoid (K9 G3.3 follow-up):
    /// [`ZFS_ROOT_OBJECT`] (2) in the zfsfs layout; the master node's
    /// micro-ZAP `ROOT` entry in a C layout (a live C dataset's root is 34
    /// in the golden layout, **not** the zfsfs convention). The front-end's
    /// path resolution and root-relative ops key off this.
    #[must_use]
    pub fn root(&self) -> u64 {
        self.inner.root
    }

    // -- read path (C `zfs_znode` / `zfs_vop_*`) --------------------------

    /// Resolve `name` in directory `parent` to its zoid (C `zfs_znode`
    /// lookup).
    ///
    /// # Errors
    ///
    /// [`Error::NotADirectory`] if `parent` is not a directory;
    /// [`Error::NotFound`] if `name` is absent.
    pub fn lookup(&self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<u64> {
        let c = &self.inner;
        check_dir(c, parent, txg)?;
        dir_lookup(c, parent, name, txg)
    }

    /// The `stat` projection of the zoid's znode (C `zfs_vop_getattr`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the zoid is not a present znode.
    pub fn getattr(&self, zoid: u64, txg: Txg) -> OxideResult<Zstat> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(znode_to_stat(zoid, &rec))
    }

    /// The zoid's in-memory znode (record + zoid).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the zoid is not a present znode.
    pub fn znode(&self, zoid: u64, txg: Txg) -> OxideResult<Znode> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(Znode::new(zoid, rec))
    }

    /// Enumerate a directory's entries as `(name, child zoid)` pairs (C
    /// `zfs_vop_readdir`).
    ///
    /// # Errors
    ///
    /// [`Error::NotADirectory`] if `zoid` is not a directory.
    pub fn readdir(&self, zoid: u64, txg: Txg) -> OxideResult<Vec<(String, u64)>> {
        let c = &self.inner;
        check_dir(c, zoid, txg)?;
        let io = zap_io(c, txg);
        // A directory with no ZAP block yet (a fresh C dataset's root — C
        // creates the child ZAP lazily on the first insert) is empty.
        let mut zap = match Zap::open(c.sb.clone(), c.os_id, zoid, &io) {
            Ok(zap) => zap,
            Err(Error::NotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut cursor = zap.cursor_init(&io)?;
        let mut out = Vec::new();
        while let Some(attr) = cursor.next() {
            let name = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
            out.push((name.to_string(), zfs_dirent_obj(attr.value)));
        }
        Ok(out)
    }

    /// Read `len` bytes of the file at `offset` (C `zfs_vop_read`). A hole
    /// block reads as zeros; a read past the end is clipped.
    ///
    /// # Errors
    ///
    /// - [`Error::IsADirectory`] — `zoid` is a directory;
    /// - [`Error::NotFound`] — the zoid is not a present znode.
    pub fn read(&self, zoid: u64, offset: u64, len: u64, txg: Txg) -> OxideResult<Vec<u8>> {
        let c = &self.inner;
        let rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        let len = len.min(rec.zn_size.saturating_sub(offset));
        if len == 0 {
            return Ok(Vec::new());
        }
        let blocksize = c.blocksize;
        let start_blk = offset / blocksize;
        let end_blk = (offset + len - 1) / blocksize;
        let mut out = Vec::with_capacity(len as usize);
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        for blk in start_blk..=end_blk {
            let block = match os.read(zoid, blk, txg, &c.shared.arc, c.shared.exec.as_ref()) {
                Ok(b) => b,
                Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
                Err(e) => return Err(e),
            };
            let block_off = blk * blocksize;
            let in_block = (offset.saturating_sub(block_off)) as usize;
            let chunk = core::cmp::min(
                len as usize - out.len(),
                block.len().saturating_sub(in_block),
            );
            out.extend_from_slice(&block[in_block..in_block + chunk]);
        }
        out.truncate(len as usize);
        Ok(out)
    }

    /// The `statfs` projection, sourced from the pool's free space (the min
    /// mirror leg bounds `f_bfree`/`f_bavail`; C `zfs_statfs`).
    #[must_use]
    pub fn statfs(&self) -> ZstatFs {
        let c = &self.inner;
        let blocksize = c.blocksize;
        let free = c.sb.free_space();
        let files = if c.layout == Layout::C {
            // A C dataset's znodes are its dnodes — count the objects directly
            // (there is no zfsfs `next_zoid` cursor to project from).
            c.sb.objset(c.os_id)
                .map_or(0, |rec| rec.objects.len() as u64)
        } else {
            // The zoid sequence hands out files/dirs and, on first quota use,
            // the per-owner quota table object; subtract the table so
            // `f_files` stays the count of real znodes (not the quota table).
            let mut files = c.header.next_zoid.saturating_sub(ZFS_FIRST_ZOID);
            if c.header.quota_obj != 0 {
                files = files.saturating_sub(1);
            }
            files
        };
        ZstatFs {
            f_bsize: blocksize,
            f_blocks: c.shared.vdev_size / blocksize,
            f_bfree: free / blocksize,
            f_bavail: free / blocksize,
            f_files: files,
            f_ffree: u64::MAX,
            f_namemax: 255,
        }
    }

    // -- mutation path (each: apply durably → log → commit) ---------------

    /// Create a regular file `name` in directory `parent` (C
    /// `zfs_vop_create` → `TX_CREATE`), returning its zoid.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NotADirectory`],
    /// [`Error::NoSpaceLeft`].
    pub fn create(
        &mut self,
        parent: u64,
        name: &[u8],
        txg: Txg,
        now: u64,
        uid: u64,
        gid: u64,
        mode: u64,
    ) -> OxideResult<u64> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        if dir_contains(c, parent, name, txg)? {
            return Err(Error::AlreadyExists);
        }
        if c.sb.free_space() < c.blocksize {
            return Err(Error::NoSpaceLeft);
        }
        let zoid = alloc_zoid(c, txg)?;
        let rec = file_record(zoid, now, uid, gid, mode);
        write_znode_record(c, zoid, &rec, txg)?;
        dir_add(c, parent, name, zoid, txg)?;
        let itx = build_create_itx(parent, zoid, &rec, name, now, TX_CREATE);
        self.commit_op(txg, zoid, itx)?;
        Ok(zoid)
    }

    /// Create an empty directory `name` in directory `parent` (C
    /// `zfs_vop_mkdir` → `TX_MKDIR`), returning its zoid.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NotADirectory`],
    /// [`Error::NoSpaceLeft`].
    pub fn mkdir(
        &mut self,
        parent: u64,
        name: &[u8],
        txg: Txg,
        now: u64,
        uid: u64,
        gid: u64,
        mode: u64,
    ) -> OxideResult<u64> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        if dir_contains(c, parent, name, txg)? {
            return Err(Error::AlreadyExists);
        }
        if c.sb.free_space() < 2 * c.blocksize {
            return Err(Error::NoSpaceLeft);
        }
        let zoid = alloc_zoid(c, txg)?;
        let rec = dir_record(zoid, now, uid, gid, mode);
        write_znode_record(c, zoid, &rec, txg)?;
        init_dir_zap(c, zoid, txg)?;
        dir_add(c, parent, name, zoid, txg)?;
        let itx = build_create_itx(parent, zoid, &rec, name, now, TX_MKDIR);
        self.commit_op(txg, zoid, itx)?;
        Ok(zoid)
    }

    /// Remove the file `name` from directory `parent` (C `zfs_vop_unlink`
    /// → `TX_REMOVE`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`],
    /// [`Error::NotPermitted`] (a directory).
    pub fn unlink(&mut self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        let zoid = dir_lookup(c, parent, name, txg)?;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::NotPermitted);
        }
        dir_remove(c, parent, name, txg)?;
        // Hard links: the object is freed only when this was its last name
        // (C `dn_nlinks`); an unlinked name drops the link count and the data
        // blocks stay for the surviving links.
        let last = rec.is_last_link();
        rec.drop_link();
        if last {
            free_zoid(c, zoid, txg)?;
        } else {
            write_znode_record(c, zoid, &rec, txg)?;
        }
        let itx = build_remove_itx(parent, name, TX_REMOVE);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Remove the empty directory `name` from directory `parent` (C
    /// `zfs_vop_rmdir` → `TX_RMDIR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`], [`Error::NotEmpty`].
    pub fn rmdir(&mut self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        let zoid = dir_lookup(c, parent, name, txg)?;
        let rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() != S_IFDIR {
            return Err(Error::NotADirectory);
        }
        if dir_count(c, zoid, txg)? > 0 {
            return Err(Error::NotEmpty);
        }
        dir_remove(c, parent, name, txg)?;
        free_zoid(c, zoid, txg)?;
        let itx = build_remove_itx(parent, name, TX_RMDIR);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Rename `sname` in `sdir` to `tname` in `tdir` (C `zfs_vop_renamedir`
    /// / `zfs_vop_rename` → `TX_RENAME`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`], [`Error::AlreadyExists`].
    pub fn rename(
        &mut self,
        sdir: u64,
        sname: &[u8],
        tdir: u64,
        tname: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, sdir, txg)?;
        check_dir(c, tdir, txg)?;
        let zoid = dir_lookup(c, sdir, sname, txg)?;
        if dir_contains(c, tdir, tname, txg)? {
            return Err(Error::AlreadyExists);
        }
        dir_remove(c, sdir, sname, txg)?;
        dir_add(c, tdir, tname, zoid, txg)?;
        let itx = build_rename_itx(sdir, tdir, sname, tname);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Create a hard link `tname` in directory `tdir` to the existing file
    /// `sname` in `sdir` (C `zfs_vop_link` → `TX_LINK`). The target must be a
    /// regular file; the link shares the file's data blocks and bumps its link
    /// count (the C `dn_nlinks`). The link is removed (and only then freed) by
    /// `unlink`.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — `sname` is absent;
    /// - [`Error::NotADirectory`] — `sdir` or `tdir` is not a directory;
    /// - [`Error::AlreadyExists`] — `tname` already exists in `tdir`;
    /// - [`Error::NotPermitted`] — the source is a directory.
    pub fn link(
        &mut self,
        sdir: u64,
        sname: &[u8],
        tdir: u64,
        tname: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, sdir, txg)?;
        check_dir(c, tdir, txg)?;
        let zoid = dir_lookup(c, sdir, sname, txg)?;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() != S_IFREG {
            return Err(Error::NotPermitted);
        }
        if dir_contains(c, tdir, tname, txg)? {
            return Err(Error::AlreadyExists);
        }
        rec.bump_link();
        write_znode_record(c, zoid, &rec, txg)?;
        dir_add(c, tdir, tname, zoid, txg)?;
        let itx = build_link_itx(tdir, tname, zoid);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Write `data` to the file `zoid` at `offset` (C `zfs_vop_write` →
    /// `TX_WRITE`), returning the new file size. Sparse beyond `data` reads
    /// as zeros; the write is logged in ≤ 2 KiB in-band chunks, and the log
    /// is crash-cleaned after the commit (the data and the znode record are
    /// already durable, so the pool is left ZIL-clean and the next open
    /// never re-walks and re-replays the chain — an O(file size) cost).
    ///
    /// # Errors
    ///
    /// [`Error::IsADirectory`], [`Error::QuotaExceeded`],
    /// [`Error::NoSpaceLeft`], [`Error::NotFound`].
    pub fn write(
        &mut self,
        zoid: u64,
        offset: u64,
        data: &[u8],
        txg: Txg,
        now: u64,
    ) -> OxideResult<u64> {
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        let len = data.len() as u64;
        let new_size = rec.zn_size.max(offset.saturating_add(len));
        // Quota enforcement is a zfsfs-layout concern (the object-1 table's
        // used counters, `owner_usage` / `dataset_used`); a C dataset's quota
        // lives in its DSL dataset record, so a C mount skips it — those walks
        // read object 1, which a C ZPL objset has no znode table in.
        if self.inner.layout == Layout::Zfsfs {
            // C `zfs_vnops.c` write loop: reject the write when the owner's
            // used space has already reached the quota (C
            // `zfs_id_overblockquota` → EDQUOT; the write that crosses the
            // quota was the one allowed).
            self.check_owner_quota(&rec, txg)?;
            // C dataset quota (`zfs set quota=`): a space reservation — the
            // write that would push the dataset's used space past its quota
            // is refused (ENOSPC / [`Error::NoSpaceLeft`]); the per-owner
            // EDQUOT path above is the user/group-quota half. The increment
            // is the file's size growth (what the logical-size sum the quota
            // tracks actually grows by), not the byte count — a past-EOF /
            // sparse write grows more than it writes.
            self.check_dataset_quota(new_size.saturating_sub(rec.zn_size), txg)?;
        }
        let c = &mut self.inner;
        if len > c.sb.free_space() {
            return Err(Error::NoSpaceLeft);
        }
        write_data(c, zoid, offset, data, txg)?;
        rec.zn_size = new_size;
        rec.phys.zn_mtime = now;
        rec.phys.zn_atime = now;
        write_znode_record(c, zoid, &rec, txg)?;
        // The ZIL (the zfsfs layout's crash-consistency log) — a C dataset
        // carries no ZIL: its data blocks and znode record are already
        // durable above (write-through), so there is nothing to log or to
        // crash-clean.
        if c.layout == Layout::Zfsfs {
            // One `TX_WRITE` per ≤ 2 KiB chunk (in-band `WR_COPIED`), all
            // committed together below.
            const CHUNK: u64 = 2048;
            let mut pos = 0usize;
            while (pos as u64) < len {
                let n = core::cmp::min(CHUNK, len - pos as u64) as usize;
                let itx = build_write_itx(zoid, offset + pos as u64, &data[pos..pos + n]);
                c.zil.itx_assign(itx, txg.to_u64());
                pos += n;
            }
            c.zil
                .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), zoid, true)?;
            // Crash-clean the just-committed log (the C `zil_sync` +
            // `zil_clean` txg-sync path): the data blocks and the znode record
            // are already durable above, so the committed `TX_WRITE` records
            // are pure recovery redundancy. Freeing the LWBs now leaves the
            // pool ZIL-clean, so the next open (`Zfs::mount` → `zil.reset`)
            // skips the replay walk entirely instead of re-reading and
            // re-applying every record of this write on each open.
            self.sync(txg)?;
        }
        Ok(new_size)
    }

    /// Set the file `zoid`'s size to `newsize` (C `zfs_vop_setattr`
    /// `FSET_SIZE` → `TX_TRUNCATE`).
    ///
    /// # Errors
    ///
    /// [`Error::IsADirectory`], [`Error::QuotaExceeded`], [`Error::NotFound`].
    pub fn truncate(&mut self, zoid: u64, newsize: u64, txg: Txg) -> OxideResult<()> {
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        // A size *growth* grows the owner's used space, so gate it the same
        // way (C does not check truncate — its used counters track allocated
        // blocks and a truncate growth allocates none; the MVP sums logical
        // `zn_size`, so an un-gated `ftruncate` would bypass the quota). A C
        // dataset's quota lives in its DSL dataset record, so the gate is a
        // zfsfs-layout concern only.
        if newsize > rec.zn_size && self.inner.layout == Layout::Zfsfs {
            self.check_owner_quota(&rec, txg)?;
            // A size growth grows the dataset's used space too — gate it the
            // same way as the owner-quota half (C dataset quota → ENOSPC).
            self.check_dataset_quota(newsize - rec.zn_size, txg)?;
        }
        let c = &mut self.inner;
        rec.zn_size = newsize;
        write_znode_record(c, zoid, &rec, txg)?;
        let itx = build_truncate_itx(zoid, newsize);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Update `zoid`'s attributes per the `ZFS_SET_*` `mask` (C
    /// `zfs_vop_setattr` → `TX_SETATTR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::QuotaExceeded`] (an ownership change to
    /// an over-quota owner).
    pub fn setattr(
        &mut self,
        zoid: u64,
        mask: u64,
        mode: u64,
        uid: u64,
        gid: u64,
        size: u64,
        atime: u64,
        mtime: u64,
        txg: Txg,
        now: u64,
    ) -> OxideResult<()> {
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        // C `zfs_vnops.c` `zfs_setattr`: an ownership change to an
        // already-over-quota owner is rejected before any attribute is
        // applied (C `zfs_id_overquota` = byte quota || object quota → EDQUOT).
        // A C dataset's quota lives in its DSL dataset record, so the gate is
        // a zfsfs-layout concern only.
        if self.inner.layout == Layout::Zfsfs {
            if mask & ZFS_SET_UID != 0
                && uid != rec.zn_uid
                && self.owner_over_any_quota(true, uid, txg)?
            {
                return Err(Error::QuotaExceeded);
            }
            if mask & ZFS_SET_GID != 0
                && gid != rec.zn_gid
                && self.owner_over_any_quota(false, gid, txg)?
            {
                return Err(Error::QuotaExceeded);
            }
        }
        let c = &mut self.inner;
        if mask & ZFS_SET_MODE != 0 {
            rec.zn_mode = (rec.zn_mode & S_IFMT) | mode;
        }
        if mask & ZFS_SET_UID != 0 {
            rec.zn_uid = uid;
        }
        if mask & ZFS_SET_GID != 0 {
            rec.zn_gid = gid;
        }
        if mask & ZFS_SET_SIZE != 0 {
            rec.zn_size = size;
        }
        if mask & ZFS_SET_ATIME != 0 {
            rec.phys.zn_atime = atime;
        }
        if mask & ZFS_SET_MTIME != 0 {
            rec.phys.zn_mtime = mtime;
        }
        rec.phys.zn_ctime = now;
        write_znode_record(c, zoid, &rec, txg)?;
        let itx = build_setattr_itx(zoid, mask, mode, uid, gid, size, atime, mtime);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Set `zoid`'s project id (C `zfs project -s` / `security.zfs.projectid`
    /// → the dynamic `SA_ZPL_PROJID` SA attr).
    ///
    /// The id is stored in the zfsfs znode record (`zn_projid`) — the
    /// zfsfs-native home for the per-znode project id (zfsfs znodes are table
    /// records, not the C `z_is_sa` bonus record). `0` clears it (C:
    /// `ZFS_DEFAULT_PROJID` / "unset").
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::IsADirectory`].
    pub fn set_projid(&mut self, zoid: u64, projid: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        let c = &mut self.inner;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        rec.zn_projid = projid;
        write_znode_record(c, zoid, &rec, txg)?;
        self.commit_op(txg, zoid, build_projid_itx(zoid))?;
        Ok(())
    }

    /// Get `zoid`'s project id (C `zfs project -g` / `security.zfs.projectid`).
    /// `0` = unset (callers map this to `ENOATTR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`].
    pub fn get_projid(&self, zoid: u64, txg: Txg) -> OxideResult<u64> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(rec.zn_projid)
    }

    // -- P1.7 quota introspection (D10: `zfs userspace` / `groupspace`) ----

    /// Set the user (uid) quota `limit` in bytes (C `zfs set userquota@<uid>=<size>`
    /// / `ofs userspace <ds> <uid> <size>`). `0` clears it (C "none").
    ///
    /// The limit is stored at block `uid` of the dataset's per-owner quota
    /// table (object [`ZfsHeader::quota_obj`]); the table object is allocated
    /// from the zoid sequence on first use (it is then never a zoid, so
    /// `(object 1, block quota_obj)` stays a hole).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_user_quota(&mut self, uid: u64, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_limit(true, uid, limit, txg)
    }

    /// Set the group (gid) quota `limit` in bytes (C `zfs set groupquota@<gid>=<size>`
    /// / `ofs groupspace <ds> <gid> <size>`). `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_group_quota(&mut self, gid: u64, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_limit(false, gid, limit, txg)
    }

    /// The user (uid) quota `limit` in bytes (C `zfs get userquota@<uid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_user_quota(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_limit(true, uid, txg)
    }

    /// The group (gid) quota `limit` in bytes (C `zfs get groupquota@<gid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_group_quota(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_limit(false, gid, txg)
    }

    /// The used space for a user (uid): the sum of the live znodes' logical
    /// sizes owned by `uid` (C `zfs userspace`'s "used" column). The MVP sums
    /// the logical [`ZnodeRecord::zn_size`] (the engine tracks logical size —
    /// `truncate` is a logical resize) rather than the C exact allocated-block
    /// count, so this is a coherent read-only projection of durable state.
    pub fn user_used(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(uid, true, txg)?.0)
    }

    /// The used space for a group (gid) (C `zfs groupspace`'s "used").
    pub fn group_used(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(gid, false, txg)?.0)
    }

    /// The number of live znodes owned by a user (uid) (C `zfs userspace`
    /// "objused" column). A hole (freed) zoid is not counted.
    pub fn user_objused(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(uid, true, txg)?.1)
    }

    /// The number of live znodes owned by a group (gid) (C `zfs groupspace`
    /// "objused" column).
    pub fn group_objused(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(gid, false, txg)?.1)
    }

    /// Set the user (uid) object quota `objquota` — the maximum number of
    /// live znodes uid `N` may own (C `zfs set userobjquota@<uid>=<count>`).
    /// `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_user_objquota(&mut self, uid: u64, objquota: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_objquota(true, uid, objquota, txg)
    }

    /// Set the group (gid) object quota `objquota` (C `zfs set groupobjquota@<gid>=<count>`).
    /// `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_group_objquota(&mut self, gid: u64, objquota: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_objquota(false, gid, objquota, txg)
    }

    /// The user (uid) object quota `objquota` (C `zfs get userobjquota@<uid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_user_objquota(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_objquota(true, uid, txg)
    }

    /// The group (gid) object quota `objquota` (C `zfs get groupobjquota@<gid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_group_objquota(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_objquota(false, gid, txg)
    }

    // -- P1.8 dataset quota (C `zfs set quota=` → ENOSPC) -----------------

    /// Set the dataset's space quota `limit` in bytes (C `zfs set quota=<size>`
    /// / `ofs set quota=<size> <ds>`). `0` clears it (C `none` → unbounded).
    ///
    /// The limit is stored on the dataset's DMU objset record
    /// ([`crate::dmu::space::ObjsetRecord::quota`]) and enforced in
    /// [`Self::write`] / [`Self::truncate`] as [`Error::NoSpaceLeft`] — C's
    /// dataset quota is a space *reservation* at write time (ENOSPC),
    /// distinct from the per-owner EDQUOT path above.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the objset is missing, or a ZIO error on
    /// persist.
    pub fn set_dataset_quota(&mut self, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        let c = &mut self.inner;
        c.sb.objset_mut(c.os_id).ok_or(Error::NotFound)?.quota = limit;
        self.persist_header_and_sb(txg)
    }

    /// The dataset's space quota `limit` in bytes (C `zfs get quota`).
    /// `0` = no quota (C `none` → unbounded).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the objset is missing.
    pub fn get_dataset_quota(&self, _txg: Txg) -> OxideResult<u64> {
        Ok(self
            .inner
            .sb
            .objset(self.inner.os_id)
            .ok_or(Error::NotFound)?
            .quota)
    }

    // -- quota internals ---------------------------------------------------

    /// Set the user or group quota `limit` for `owner` (a uid or gid). The
    /// user and group limits share one table object and block (`owner`) but
    /// distinct record fields (`user_limit` / `group_limit`), so `userquota@N`
    /// and `groupquota@N` never collide; the other fields of the record (the
    /// sibling limit and both object quotas) are preserved.
    fn set_owner_limit(
        &mut self,
        is_user: bool,
        owner: u64,
        limit: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        // Read the existing record (immutable borrow) before mutating, so a
        // limit set preserves the other fields of the same record.
        let mut rec = self.read_quota_record(owner, txg)?;
        if is_user {
            rec.user_limit = limit;
        } else {
            rec.group_limit = limit;
        }
        self.write_quota_record(owner, &rec, txg)
    }

    /// Set the user or group object quota `objquota` for `owner` (a uid or
    /// gid), preserving the other three fields of the record.
    fn set_owner_objquota(
        &mut self,
        is_user: bool,
        owner: u64,
        objquota: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let mut rec = self.read_quota_record(owner, txg)?;
        if is_user {
            rec.user_objquota = objquota;
        } else {
            rec.group_objquota = objquota;
        }
        self.write_quota_record(owner, &rec, txg)
    }

    /// Write `rec` to block `owner` of the quota table (allocating the table
    /// object from the zoid sequence on first use), then persist the header
    /// and superblock.
    fn write_quota_record(&mut self, owner: u64, rec: &QuotaRecord, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        if c.header.quota_obj == 0 {
            if c.sb.free_space() < c.blocksize {
                return Err(Error::NoSpaceLeft);
            }
            c.header.quota_obj = c.header.next_zoid;
            c.header.next_zoid = c.header.next_zoid.wrapping_add(1);
        }
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        os.write(
            quota_obj,
            owner,
            pad(rec.to_bytes(), c.blocksize as usize),
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
        c.sb = os.close();
        self.persist_header_and_sb(txg)
    }

    /// Read the user or group quota `limit` for `owner` (`0` if the table is
    /// absent or `owner` has no entry).
    fn get_owner_limit(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<u64> {
        let rec = self.read_quota_record(owner, txg)?;
        Ok(if is_user {
            rec.user_limit
        } else {
            rec.group_limit
        })
    }

    /// Read the user or group object quota `objquota` for `owner` (`0` if the
    /// table is absent or `owner` has no entry).
    fn get_owner_objquota(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<u64> {
        let rec = self.read_quota_record(owner, txg)?;
        Ok(if is_user {
            rec.user_objquota
        } else {
            rec.group_objquota
        })
    }

    /// C `zfs_id_overblockquota` (zfs_quota.c): has `owner`'s used space
    /// already reached the quota? C checks `used >= quota` before each write
    /// chunk — the mutation that *crosses* the quota is allowed, the next
    /// one is rejected. `limit == 0` (no quota) is never over.
    fn owner_over_quota(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<bool> {
        let limit = self.get_owner_limit(is_user, owner, txg)?;
        if limit == 0 {
            return Ok(false);
        }
        Ok(self.owner_usage(owner, is_user, txg)?.0 >= limit)
    }

    /// C `zfs_id_overobjquota` (zfs_quota.c): has `owner`'s live-znode count
    /// already reached the object quota? `objquota == 0` (no quota) is never
    /// over.
    fn owner_over_objquota(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<bool> {
        let objquota = self.get_owner_objquota(is_user, owner, txg)?;
        if objquota == 0 {
            return Ok(false);
        }
        Ok(self.owner_usage(owner, is_user, txg)?.1 >= objquota)
    }

    /// C `zfs_id_overquota` (zfs_quota.c): is `owner` over *either* its byte
    /// quota or its object quota? (Used on the ownership-change path, where
    /// C checks both.)
    fn owner_over_any_quota(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<bool> {
        Ok(self.owner_over_quota(is_user, owner, txg)?
            || self.owner_over_objquota(is_user, owner, txg)?)
    }

    /// C `zfs_vnops.c` write-loop check: reject a size-growing mutation when
    /// the znode's uid or gid is over quota (C returns EDQUOT).
    fn check_owner_quota(&self, rec: &ZnodeRecord, txg: Txg) -> OxideResult<()> {
        if self.owner_over_quota(true, rec.zn_uid, txg)?
            || self.owner_over_quota(false, rec.zn_gid, txg)?
        {
            return Err(Error::QuotaExceeded);
        }
        Ok(())
    }

    /// Read the quota record at block `owner` of the quota table (`zeroed` if
    /// the table is absent, the object is unreadable, or the block is a hole).
    fn read_quota_record(&self, owner: u64, txg: Txg) -> OxideResult<QuotaRecord> {
        let c = &self.inner;
        if c.header.quota_obj == 0 {
            return Ok(QuotaRecord::zeroed());
        }
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let block = match os.read(
            c.header.quota_obj,
            owner,
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        ) {
            Ok(block) => block,
            Err(Error::NotFound) => return Ok(QuotaRecord::zeroed()),
            Err(e) => return Err(e),
        };
        if block.len() < QuotaRecord::SIZE {
            return Err(Error::Corrupt);
        }
        Ok(QuotaRecord::from_bytes(&block))
    }

    /// The usage for `owner` (by uid or gid): `(used bytes, object count)` —
    /// the saturating sum of the live znodes' logical sizes owned by `owner`
    /// (C `zfs userspace`'s "used" column) and the count of those live znodes
    /// (C `zfs userspace`'s "objused" column).
    fn owner_usage(&self, owner: u64, by_uid: bool, txg: Txg) -> OxideResult<(u64, u64)> {
        let c = &self.inner;
        let first = ZFS_FIRST_ZOID;
        let last = c.header.next_zoid;
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let mut used: u64 = 0;
        let mut objects: u64 = 0;
        for zoid in first..last {
            if zoid == quota_obj {
                continue; // the quota table object is not a znode
            }
            let block = os.read(
                ZFS_ZNODE_OBJECT,
                zoid,
                txg,
                &c.shared.arc,
                c.shared.exec.as_ref(),
            )?;
            if block.len() < ZnodeRecord::SIZE {
                continue;
            }
            let rec = ZnodeRecord::from_bytes(&block);
            if !rec.is_present() {
                continue; // a hole (freed zoid, or not in the znode table)
            }
            let matches = if by_uid {
                rec.zn_uid == owner
            } else {
                rec.zn_gid == owner
            };
            if matches {
                used = used.saturating_add(rec.zn_size);
                objects = objects.saturating_add(1);
            }
        }
        Ok((used, objects))
    }

    /// The dataset's used space (the C `zfs get used` proxy for the MVP):
    /// the saturating sum of every live znode's logical size — the same
    /// coherent read-only projection [`Self::owner_usage`] makes per owner,
    /// minus the owner filter. The quota-table object is not a znode and is
    /// excluded. The CLI's `zfs set quota=` gate uses it (C: a quota below
    /// the used space is the `size is less than current used or reserved
    /// space` ENOSPC).
    pub fn dataset_used(&self, txg: Txg) -> OxideResult<u64> {
        let c = &self.inner;
        let first = ZFS_FIRST_ZOID;
        let last = c.header.next_zoid;
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let mut used: u64 = 0;
        for zoid in first..last {
            if zoid == quota_obj {
                continue; // the quota table object is not a znode
            }
            let block = os.read(
                ZFS_ZNODE_OBJECT,
                zoid,
                txg,
                &c.shared.arc,
                c.shared.exec.as_ref(),
            )?;
            if block.len() < ZnodeRecord::SIZE {
                continue;
            }
            let rec = ZnodeRecord::from_bytes(&block);
            if !rec.is_present() {
                continue; // a hole (freed zoid, or not in the znode table)
            }
            used = used.saturating_add(rec.zn_size);
        }
        Ok(used)
    }

    /// C dataset-quota enforcement (a space reservation, not the per-owner
    /// EDQUOT path): reject a size-growing mutation when it would push the
    /// dataset's used space past its quota — the *overshooting* write is
    /// refused (ENOSPC); it never reaches the quota and overshoots.
    /// `quota == 0` (none) is unbounded.
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the mutation would exceed the quota, or
    /// [`Error::NotFound`] if the objset is missing.
    fn check_dataset_quota(&self, len: u64, txg: Txg) -> OxideResult<()> {
        let c = &self.inner;
        let quota = c.sb.objset(c.os_id).ok_or(Error::NotFound)?.quota;
        if quota == 0 {
            return Ok(());
        }
        if self.dataset_used(txg)?.saturating_add(len) > quota {
            return Err(Error::NoSpaceLeft);
        }
        Ok(())
    }

    /// Commit (durable) the dataset's pending intent-log records for `zoid`
    /// (C `zil_commit` / the `fsync`/`O_SYNC` path).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if a record exceeds the per-block budget, or
    /// the pool is full.
    pub fn fsync(&mut self, zoid: u64, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        // A C dataset has no ZIL to commit: its data + record are already
        // durable (write-through), so the fsync is a no-op.
        if c.layout == Layout::C {
            return Ok(());
        }
        c.zil
            .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), zoid, true)?;
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    /// The txg-sync hook for this dataset's ZIL (C `zil_sync` + `zil_clean`,
    /// driven from the objset's txg-sync path): advance `zh_replay_seq` past
    /// every fully-synced LWB and free those blocks back to the pool, then
    /// persist the (possibly cleaned) header + superblock. After this, a crash
    /// no longer needs to replay the synced records (the open path
    /// [`Self::mount`] replays only what `sync` has not yet cleaned).
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure.
    pub fn sync(&mut self, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        // A C dataset has no ZIL to sync / clean: the data + record are
        // already durable, so this is a no-op.
        if c.layout == Layout::C {
            return Ok(());
        }
        c.zil.sync(txg.to_u64());
        c.zil.clean(&mut c.sb, txg.to_u64());
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    // -- send (K6-10, C `dmu_send.c` full path) ----------------------------

    /// `zfs send` (full, non-incremental) driver for this dataset (C
    /// `dmu_send.c`): open the dataset's objset, have [`send_full`] walk its
    /// objects in ascending id order and emit the `BEGIN … END` replay stream
    /// to `out`, then close the objset (a send is read-only, so the close is
    /// a hand-off, not a flush).
    ///
    /// # Preconditions
    ///
    /// The dataset must be **ZIL-clean** at send time (C `zfs send` →
    /// `zfs_sync`): the ZIL log blocks live in pool space and are *not* part
    /// of the stream, so a committed-but-uncleaned ZIL would leave a dangling
    /// `zh_log` in the received header. The pool layer satisfies this by
    /// mounting first ([`Self::mount`] cleans the ZIL) or by a [`Self::sync`].
    ///
    /// # Arguments
    ///
    /// * `txg` — the transaction group to read at.
    /// * `out` — the stream codec to write the records to (C the send
    ///   callback's file descriptor).
    /// * `begin` — the caller-supplied dataset-identity / feature-flag
    ///   parameters (the pool layer builds them from the dataset's DSL
    ///   identity; C `dsl_dataset` → `dump_begin`).
    ///
    /// # Errors
    ///
    /// The mapped codec error on a backend failure, [`Error::NotFound`] if
    /// an allocated object's dnode cannot be loaded, or [`Error::Corrupt`]
    /// for an unreadable block.
    pub fn send<Io: FdIo>(
        &self,
        txg: Txg,
        out: &mut StreamWriter<Io>,
        begin: &SendBegin,
    ) -> OxideResult<()> {
        let c = &self.inner;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let res = send_full(
            &mut os,
            &c.shared.arc,
            txg,
            c.shared.exec.as_ref(),
            out,
            begin,
        );
        drop(os);
        res
    }

    /// `zfs receive` driver for this dataset (C `dmu_recv.c`): open the
    /// dataset's objset, have [`recv_into`] replay the stream's body into it
    /// (its `DRR_BEGIN` was consumed by the caller — [`recv_begin`](crate::dmu::sendrecv::recv_begin)
    /// — so the engine's incremental target checks ran before any record was
    /// applied), then close the objset, handing back the updated pool
    /// superblock (each record was made durable as it was received; the
    /// close is a hand-off, not a flush).
    ///
    /// # Arguments
    ///
    /// * `txg` — the transaction group the receive commits in.
    /// * `stream` — the codec to read the records from (positioned just
    ///   past the `DRR_BEGIN` record).
    /// * `begin` — the validated `DRR_BEGIN` (its flags and resume state
    ///   seed the receive; `fromguid != 0` gates the incremental reconcile).
    ///
    /// # Returns
    ///
    /// A `(result, resume_state)` pair (the same shape as [`recv_into`]).
    /// `result` is `Ok(())` when the body replayed to a clean `DRR_END`, else
    /// the mapped error. `resume_state` is the resumable-receive state the
    /// receive reached — advanced by `save_resume_state` as records are
    /// applied — and is returned **even when `result` is an error** (a
    /// truncated resumable receive keeps its partial state for `zfs send -t`;
    /// C persists it to the dataset on truncation). `None` when the stream is
    /// not resumable.
    ///
    /// # Errors
    ///
    /// The mapped codec error on a backend failure, [`Error::NotSupported`]
    /// for a protected / byteswapped / compressed raw record, [`Error::InvalidArgument`]
    /// for a malformed record or a full stream re-declaring an existing
    /// object, [`Error::AlreadyExists`] in the latter case, [`Error::Corrupt`]
    /// for a truncated / checksum-mismatched stream, or
    /// [`Error::NotFound`] if the objset cannot be opened.
    pub fn recv<Io: FdIo>(
        &mut self,
        txg: Txg,
        stream: &mut StreamReader<Io>,
        begin: RecvBegin,
    ) -> (OxideResult<()>, Option<ResumeToken>) {
        // The tuple return forecloses the `?` operator: a pre-receive failure
        // (the layout gate, the objset open) is folded into the `result` half
        // (with `state` `None` — nothing was received, so no state was built).
        if let Err(e) = self.inner.layout.require_zfsfs_layout() {
            return (Err(e), None);
        }
        let c = &mut self.inner;
        let mut os = match Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        ) {
            Ok(os) => os,
            Err(e) => return (Err(e), None),
        };
        let (res, state) = recv_into(
            &mut os,
            &c.shared.arc,
            txg,
            c.shared.exec.as_ref(),
            stream,
            begin,
        );
        c.sb = os.close();
        (res, state)
    }

    // -- internals ---------------------------------------------------------

    /// Log `itx` and commit it durably, then persist the header + superblock.
    /// A C dataset has no ZIL / header object: its mutations are applied
    /// durably by the DMU ops above (record + superblock), so the commit is a
    /// no-op (there is no object-3 header to log to or write back).
    fn commit_op(&mut self, txg: Txg, foid: u64, itx: Itx) -> OxideResult<()> {
        let c = &mut self.inner;
        if c.layout == Layout::C {
            return Ok(());
        }
        if itx.txtype() != 0 {
            c.zil.itx_assign(itx, txg.to_u64());
        }
        c.zil
            .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), foid, true)?;
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    /// Write the header (object 3, block 0) and then the superblock (last).
    fn persist_header_and_sb(&mut self, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        let header_bytes = pad(c.header.to_bytes(), c.blocksize as usize);
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        os.write(
            ZFS_HEADER_OBJECT,
            0,
            header_bytes,
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
        c.sb = os.close();
        write_superblock(&c.sb, txg, c.shared.exec.as_ref())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Substrate helpers (drive the by-value Objset / Zap through the context)
// ─────────────────────────────────────────────────────────────────────

fn zap_io(c: &Inner, txg: Txg) -> ZapIo<'_, ErasedExecutor> {
    ZapIo::new(txg, &c.shared.arc, c.shared.exec.as_ref())
}

/// Zero-pad `bytes` up to `blocksize`.
fn pad(mut bytes: Vec<u8>, blocksize: usize) -> Vec<u8> {
    bytes.resize(blocksize, 0);
    bytes
}

/// A file znode record (type bits forced to `S_IFREG`).
fn file_record(zoid: u64, now: u64, uid: u64, gid: u64, mode: u64) -> ZnodeRecord {
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(zoid),
            zn_atime: now,
            zn_mtime: now,
            zn_ctime: now,
            zn_crtime: now,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: S_IFREG | (mode & !S_IFMT),
        zn_uid: uid,
        zn_gid: gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

/// A directory znode record (type bits forced to `S_IFDIR`).
fn dir_record(zoid: u64, now: u64, uid: u64, gid: u64, mode: u64) -> ZnodeRecord {
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(zoid),
            zn_atime: now,
            zn_mtime: now,
            zn_ctime: now,
            zn_crtime: now,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: S_IFDIR | (mode & !S_IFMT),
        zn_uid: uid,
        zn_gid: gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

/// The `stat` projection of a znode record.
fn znode_to_stat(zoid: u64, rec: &ZnodeRecord) -> Zstat {
    Zstat {
        st_ino: zoid,
        st_mode: rec.zn_mode,
        st_size: rec.zn_size,
        st_uid: rec.zn_uid,
        st_gid: rec.zn_gid,
        st_atime: rec.phys.zn_atime,
        st_mtime: rec.phys.zn_mtime,
        st_ctime: rec.phys.zn_ctime,
        st_crtime: rec.phys.zn_crtime,
        // A regular file reports its real hard-link count (C `dn_nlinks`);
        // a directory keeps its conventional 2 (its `.` entry + the parent's
        // reference to it).
        st_nlink: if rec.ftype() == S_IFDIR {
            2
        } else {
            rec.link_count() as u64
        },
    }
}

/// `ENOTDIR` gate: `zoid` must be a present directory.
fn check_dir(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let rec = read_znode_record(c, zoid, txg)?;
    if rec.ftype() != S_IFDIR {
        return Err(Error::NotADirectory);
    }
    Ok(())
}

/// Read the znode record for `zoid`: the zfsfs object-1 table (block
/// `zoid` = one 128-B [`ZnodeRecord`]) on a [`Layout::Zfsfs`] mount, the
/// dnode's own legacy ZPL SA bonus on a [`Layout::C`] mount (see
/// [`read_c_znode_record`]); `ENOENT` if a hole.
fn read_znode_record(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<ZnodeRecord> {
    if c.layout == Layout::C {
        return read_c_znode_record(c, zoid, txg);
    }
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    let block = os.read(
        ZFS_ZNODE_OBJECT,
        zoid,
        txg,
        &c.shared.arc,
        c.shared.exec.as_ref(),
    )?;
    if block.len() < ZnodeRecord::SIZE {
        return Err(Error::Corrupt);
    }
    let rec = ZnodeRecord::from_bytes(&block);
    if !rec.is_present() {
        return Err(Error::NotFound);
    }
    Ok(rec)
}

/// The C ZPL dynamic SA attrs 16–21 (C `zfs_attr_table`, `zfs_sa.c`): the six
/// non-legacy attrs a `zfs_sa_upgrade` znode carries. Registered at indices
/// 16–21 in C order so the names match the C registry ZAP (obj 35) for
/// `SaOs::setup`'s `load_registry` name-matching; the lengths/bswaps are the
/// C values (the registry read is authoritative, but these seed the table
/// before it runs). The legacy 0–15 are fixed by [`SaOs::new`].
const C_ZPL_DYNAMIC_ATTRS: [crate::sa::SaAttrReg; 6] = [
    crate::sa::SaAttrReg {
        name: "ZPL_DACL_COUNT",
        length: 8,
        bswap: crate::sa::SaBswapType::SaUint64Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_SYMLINK",
        length: 0,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_SCANSTAMP",
        length: 32,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_DACL_ACES",
        length: 0,
        bswap: crate::sa::SaBswapType::SaAcl,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_DXATTR",
        length: 0,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_PROJID",
        length: 8,
        bswap: crate::sa::SaBswapType::SaUint64Array,
    },
];

/// The SA master object id for a [`Layout::C`] dataset (the master node's
/// (object [`ZFS_ZNODE_OBJECT`]) `SA_ATTRS` entry — C `ZFS_SA_ATTRS` →
/// `zfs_sa_setup`'s `sa_setup` reads the registry + layouts from it). A
/// dataset without the entry (a simplified fixture) returns `0`; the caller
/// then falls back to the legacy layout 0 alone.
fn c_sa_master_obj(c: &Inner, txg: Txg) -> u64 {
    let io = zap_io(c, txg);
    Zap::open(c.sb.clone(), c.os_id, ZFS_ZNODE_OBJECT, &io)
        .and_then(|mut zap| zap.lookup(b"SA_ATTRS", &io))
        .unwrap_or(0)
}

/// Read the znode record of a [`Layout::C`] dataset at `zoid` (K9 G3.3 I2):
/// a C znode is not an object-1 table entry — its record is the dnode's
/// own bonus. A C-created root znode carries a `DMU_OT_SA` bonus (the
/// `zfs_sa_upgrade` shape — an SA header naming a dynamic layout, e.g. the
/// 168-byte layout 2); the engine's own writes carry the 264-byte legacy ZPL
/// bonus (a `DMU_OT_ZNODE` bonus decoded by layout 0). Both are read through
/// the SA surface (C `zfs_znode.c` reads the same attrs through `sa_lookup`).
///
/// The SA context is attached via [`SaOs::setup`] (C `sa_setup`) so the
/// dynamic layouts named by the SA header are known; a dataset without the
/// `SA_ATTRS` entry falls back to the legacy layout 0 alone.
///
/// # Errors
///
/// - [`Error::NotFound`] — no such object (in C, a hole *is* the absence of
///   the dnode) or an attr absent from the layout;
/// - [`Error::Corrupt`] — a malformed bonus.
fn read_c_znode_record(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<ZnodeRecord> {
    let io = zap_io(c, txg);
    let mut sa = SaOs::new(c.sb.clone(), c.os_id);
    // Attach the SA context (C `sa_setup`) so the dynamic layouts named by
    // a `DMU_OT_SA` bonus's header are known. A dataset without the `SA_ATTRS`
    // entry (a simplified fixture) keeps the legacy layout 0 alone.
    let sa_master = c_sa_master_obj(c, txg);
    if sa_master != 0 {
        sa.setup(sa_master, &C_ZPL_DYNAMIC_ATTRS, &io)?;
    }
    let hdl = sa.handle_get(zoid, &io)?;
    let mut rec = ZnodeRecord::zeroed();
    rec.phys.zn_fuid = Fuid::from_foid(zoid);
    // The 16-byte SA timestamps are (tv_sec, tv_nsec) — the MVP keeps the
    // seconds (C `znode_phys_t` is seconds-only too; the nsec is dropped).
    rec.phys.zn_atime = sa_ts(&sa, &hdl, 0)?;
    rec.phys.zn_mtime = sa_ts(&sa, &hdl, 1)?;
    rec.phys.zn_ctime = sa_ts(&sa, &hdl, 2)?;
    rec.phys.zn_crtime = sa_ts(&sa, &hdl, 3)?;
    rec.zn_mode = sa_u64(&sa, &hdl, 5)?;
    rec.zn_size = sa_u64(&sa, &hdl, 6)?;
    // C `zpl_links` == `dn_nlinks`; the record carries `nlinks − 1` in the
    // `zn_flags` low bits (`link_count()` restores the base 1).
    let links = sa_u64(&sa, &hdl, 8)?;
    rec.zn_flags = links.saturating_sub(1) as u32 & ZnodeRecord::NLINKS_BITS;
    rec.zn_uid = sa_u64(&sa, &hdl, 12)?;
    rec.zn_gid = sa_u64(&sa, &hdl, 13)?;
    // `zn_projid` is the dynamic `zpl_projid` SA attr (registered at 16+) —
    // read in I3 (0 = unset).
    Ok(rec)
}

/// The seconds half of a 16-byte SA timestamp (C `zpl_atime` et al.: `tv_sec`
/// + `tv_nsec`; the MVP keeps `tv_sec`).
fn sa_ts(sa: &SaOs, hdl: &SaHandle, attr: u16) -> OxideResult<u64> {
    let mut buf = [0u8; 16];
    sa.lookup(hdl, attr, &mut buf)?;
    Ok(u64::from_le_bytes(core::array::from_fn(|i| buf[i])))
}

/// An 8-byte SA scalar (C `zpl_mode` / `zpl_size` / `zpl_links` / `zpl_uid`
/// / `zpl_gid`).
fn sa_u64(sa: &SaOs, hdl: &SaHandle, attr: u16) -> OxideResult<u64> {
    let mut buf = [0u8; 8];
    sa.lookup(hdl, attr, &mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

/// Write the znode record for `zoid`: the object-1 table (block `zoid` =
/// one [`ZnodeRecord`]) on a [`Layout::Zfsfs`] mount, the dnode's own
/// 264-byte legacy ZPL bonus on a [`Layout::C`] mount (see
/// [`write_c_znode_record`]).
fn write_znode_record(c: &mut Inner, zoid: u64, rec: &ZnodeRecord, txg: Txg) -> OxideResult<()> {
    if c.layout == Layout::C {
        return write_c_znode_record(c, zoid, rec, txg);
    }
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    os.write(
        ZFS_ZNODE_OBJECT,
        zoid,
        pad(rec.to_bytes(), c.blocksize as usize),
        txg,
        &c.shared.arc,
        c.shared.exec.as_ref(),
    )?;
    c.sb = os.close();
    Ok(())
}

/// Write the znode record of a [`Layout::C`] dataset at `zoid` (K9 G3.3 I3):
/// a C znode's record is its dnode's bonus — the 264-byte legacy ZPL SA bonus
/// (the C `znode_phys_t`). Create the dnode on the first write, rewrite its
/// bonus thereafter (the dnode's `dn_bonuslen` already spans it). The
/// `sync_dnode_record` at the end of each op persists the record + superblock
/// (write-through; no separate header write).
///
/// The dnode's `dn_type` is the C data type for the znode's file type — a
/// regular file is `DMU_OT_PLAIN_FILE_CONTENTS`, a directory `DMU_OT_ZAP` —
/// while the *bonus* type stays `DMU_OT_ZNODE` (the legacy non-SA form the I2
/// read path decodes). The bonus's `zn_gen` must be non-zero: C
/// `zfs_znode_alloc` rejects a legacy ZPL bonus with `zn_gen == 0`
/// (`tmp_gen == 0` → NULL → `zfs_zget` returns ENOENT), so it carries the
/// write's txg (C's "generation — txg of creation").
fn write_c_znode_record(c: &mut Inner, zoid: u64, rec: &ZnodeRecord, txg: Txg) -> OxideResult<()> {
    let bonus = c_znode_bonus(rec, txg.to_u64());
    // C regular files are `DMU_OT_PLAIN_FILE_CONTENTS`; directories are
    // `DMU_OT_ZAP` (their child map). `DMU_OT_ZNODE` is the *bonus* type,
    // not a valid data type — C reads the file through `dn_type`.
    let dn_type = if rec.ftype() == S_IFDIR {
        ot::OBJECT_DIRECTORY
    } else {
        ot::PLAIN_FILE_CONTENTS
    };
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    if os.contains_object(zoid) {
        os.set_bonus(zoid, &bonus, &c.shared.arc, txg, c.shared.exec.as_ref())?;
    } else {
        os.create_object(
            zoid,
            c.blocksize,
            dn_type,
            ot::ZNODE,
            &bonus,
            txg,
            c.shared.exec.as_ref(),
        )?;
    }
    c.sb = os.close();
    Ok(())
}

/// Build the 264-byte legacy ZPL SA bonus (the C `znode_phys_t`,
/// `sa_legacy_zpl_layout`) from a znode record — the inverse of
/// [`read_c_znode_record`]: the four 16-byte timestamps (seconds in the first
/// half, nsec zero), then `gen` (the znode's generation — C
/// `zfs_znode_alloc` requires it non-zero), `mode`, `size`, `parent` (0),
/// `links` (the record's link count), `xattr` / `rdev` / `flags` (0), `uid`,
/// `gid`, the 32-byte pad (0), and the 88-byte ACL (0).
fn c_znode_bonus(rec: &ZnodeRecord, gen: u64) -> Vec<u8> {
    let mut b = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
    b[0..8].copy_from_slice(&rec.phys.zn_atime.to_le_bytes());
    b[16..24].copy_from_slice(&rec.phys.zn_mtime.to_le_bytes());
    b[32..40].copy_from_slice(&rec.phys.zn_ctime.to_le_bytes());
    b[48..56].copy_from_slice(&rec.phys.zn_crtime.to_le_bytes());
    b[64..72].copy_from_slice(&gen.to_le_bytes());
    b[72..80].copy_from_slice(&rec.zn_mode.to_le_bytes());
    b[80..88].copy_from_slice(&rec.zn_size.to_le_bytes());
    b[96..104].copy_from_slice(&(rec.link_count() as u64).to_le_bytes());
    b[128..136].copy_from_slice(&rec.zn_uid.to_le_bytes());
    b[136..144].copy_from_slice(&rec.zn_gid.to_le_bytes());
    b
}

/// Allocate the next zoid for a new znode (K9 G3.3 I3): the zfsfs layout
/// advances the header's `next_zoid` cursor (≥ [`ZFS_FIRST_ZOID`]); a C
/// dataset allocates from the DMU object space one above the highest
/// in-use object ([`Objset::next_zoid`] — C zoids extend past the reserved
/// skeleton, the master node + SA objects + root, so a golden layout hands
/// out 37, never the zfsfs-conventional 2). The C claim is per-`Objset`
/// -instance (dropped on close); the id is materialized + persisted by the
/// `create_object` in [`write_c_znode_record`], so the claim's lifetime is
/// moot.
fn alloc_zoid(c: &mut Inner, txg: Txg) -> OxideResult<u64> {
    match c.layout {
        Layout::Zfsfs => {
            let zoid = c.header.next_zoid;
            c.header.next_zoid = zoid.wrapping_add(1);
            Ok(zoid)
        }
        Layout::C => {
            let mut os = Objset::open(
                c.sb.clone(),
                &c.shared.arc,
                c.os_id,
                txg,
                c.shared.exec.as_ref(),
            )?;
            Ok(os.next_zoid())
        }
    }
}

/// Initialize a directory's ZAP (object `zoid`, block 0 = a micro header).
fn init_dir_zap(c: &mut Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let micro = micro_zap_block0(c.blocksize)?;
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    os.write(zoid, 0, micro, txg, &c.shared.arc, c.shared.exec.as_ref())?;
    c.sb = os.close();
    Ok(())
}

/// A correct micro-ZAP block 0, built by creating a throwaway ZAP on a
/// discard in-memory device and reading its first block back. (This produces
/// the same byte-correct header for our fixed salt + blocksize without
/// re-deriving the `MzapHeader` layout by hand.)
fn micro_zap_block0(blocksize: u64) -> OxideResult<Vec<u8>> {
    // The pool allocator reserves the first `DATA_START` (1 MiB) for the
    // superblock, so the throwaway device must be at least that large.
    let vdev_size = 4 * 1024 * 1024;
    let discard = MockExecutor::new(vdev_size as usize);
    let arc = ArcCache::new(4096);
    let io = ZapIo::new(Txg::MINIMUM, &arc, &discard);
    let zap = Zap::create(vdev_size, blocksize, ZFS_ZAP_SALT, 0, 0, &io)?;
    let sb = zap.close();
    let mut os = Objset::open(sb, &arc, 1, Txg::MINIMUM, &discard)?;
    os.read(1, 0, Txg::MINIMUM, &arc, &discard)
}

/// Add `name → zoid` to directory `doid`'s ZAP. A directory with no ZAP
/// block yet — a fresh C dataset's root (C creates the child ZAP lazily on
/// the first insert; `mkdir`'s [`init_dir_zap`] is the same path for a new
/// directory) — is initialized with a micro-ZAP header first.
fn dir_add(c: &mut Inner, doid: u64, name: &[u8], zoid: u64, txg: Txg) -> OxideResult<()> {
    // A directory with no ZAP block yet (a fresh C dataset's root) is
    // initialized first — `init_dir_zap` needs `&mut c`, so before any `io`
    // borrow.
    let needs_init = {
        let io = zap_io(c, txg);
        match Zap::open(c.sb.clone(), c.os_id, doid, &io) {
            Ok(_) => false,
            Err(Error::NotFound) => true,
            Err(e) => return Err(e),
        }
    };
    if needs_init {
        init_dir_zap(c, doid, txg)?;
    }
    let io = zap_io(c, txg);
    let mut zap = Zap::open(c.sb.clone(), c.os_id, doid, &io)?;
    zap.add(name, zoid, &io)?;
    c.sb = zap.close();
    Ok(())
}

/// Whether `name` is present in directory `doid`'s ZAP (a directory with no
/// ZAP block yet is empty).
fn dir_contains(c: &Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<bool> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, doid, &io) {
        Ok(mut zap) => Ok(zap.contains(name, &io)?),
        Err(Error::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Extract the child object id from a ZPL dirent value (C `ZFS_DIRENT_OBJ`):
/// the C fork stores `(type << 60) | obj` in the ZAP value — the top 4 bits
/// carry the entry type, the low 48 bits the object id (C `zfs_znode.h`
/// `ZFS_DIRENT_OBJ`). Masking is a no-op for plain zoid values written by
/// oxidefs (`dir_add`), so both read directions stay consistent.
const fn zfs_dirent_obj(de: u64) -> u64 {
    de & 0x0000_FFFF_FFFF_FFFF
}

/// Look up `name` in directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty, so the name is absent).
fn dir_lookup(c: &Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<u64> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, doid, &io) {
        Ok(mut zap) => Ok(zfs_dirent_obj(zap.lookup(name, &io)?)),
        Err(Error::NotFound) => Err(Error::NotFound),
        Err(e) => Err(e),
    }
}

/// Remove `name` from directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty, so the name is absent).
fn dir_remove(c: &mut Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, doid, &io) {
        Ok(mut zap) => {
            zap.remove(name, &io)?;
            c.sb = zap.close();
            Ok(())
        }
        Err(Error::NotFound) => Err(Error::NotFound),
        Err(e) => Err(e),
    }
}

/// The entry count of directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty).
fn dir_count(c: &Inner, doid: u64, txg: Txg) -> OxideResult<u64> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, doid, &io) {
        Ok(mut zap) => Ok(zap.count(&io)?),
        Err(Error::NotFound) => Ok(0),
        Err(e) => Err(e),
    }
}

/// Write `data` to file `zoid` at `offset` (whole blocks; a partial first /
/// last block is read-modify-written), updating the superblock.
fn write_data(c: &mut Inner, zoid: u64, offset: u64, data: &[u8], txg: Txg) -> OxideResult<()> {
    let blocksize = c.blocksize;
    let len = data.len() as u64;
    if len == 0 {
        return Ok(());
    }
    let start_blk = offset / blocksize;
    let end_blk = (offset + len - 1) / blocksize;
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    let mut pos = 0usize;
    let mut in_block = (offset % blocksize) as usize;
    let mut new_bytes: u64 = 0;
    let mut object_new = true;
    for blk in start_blk..=end_blk {
        let slice_len = core::cmp::min(len - pos as u64, blocksize - in_block as u64) as usize;
        let mut block = match os.read(zoid, blk, txg, &c.shared.arc, c.shared.exec.as_ref()) {
            Ok(b) => {
                object_new = false;
                b
            }
            Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
            Err(e) => return Err(e),
        };
        // K5 D3.3: a slot that was a hole becomes a new pool allocation by
        // this write (`dsl_dataset_block_born`, charge `blocksize`); an
        // existing block is rewritten in place (C net-zero: no new space).
        // A never-written object has every slot as a hole.
        let was_hole = if object_new {
            true
        } else {
            os.dnode(zoid)
                .and_then(|dn| dn.block(0, blk))
                .map_or(true, |bp| bp.is_hole())
        };
        if was_hole {
            new_bytes = new_bytes.saturating_add(blocksize);
        }
        block[in_block..in_block + slice_len].copy_from_slice(&data[pos..pos + slice_len]);
        os.write(zoid, blk, block, txg, &c.shared.arc, c.shared.exec.as_ref())?;
        pos += slice_len;
        in_block = 0;
    }
    c.sb = os.close();
    if new_bytes > 0 {
        if let Some(sink) = c.space_sink.as_ref() {
            sink.diduse_space(new_bytes);
        }
    }
    Ok(())
}

/// Free the zoid's data object (object `zoid`) and zero its znode record
/// (object 1, block `zoid`). The shared znode table (object 1) is not freed.
/// The data blocks returned to the pool (K5 D3.3 — `dsl_dataset_block_kill`)
/// are reported to the space sink, minus the dnode record itself (the write
/// side never charged dnode-record growth — the MVP simplification).
fn free_zoid(c: &mut Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    let freed_data = match os.free_object(zoid, txg, &c.shared.arc, c.shared.exec.as_ref()) {
        Ok(bytes) => bytes.saturating_sub(DNODE_BYTES),
        Err(Error::NotFound) => 0,
        Err(e) => return Err(e),
    };
    // A C dataset has no object-1 znode table: the dnode (its bonus *is*
    // the record) and its data blocks are freed by `free_object` above.
    // The zfsfs layout additionally zeroes its object-1 table slot.
    if c.layout == Layout::Zfsfs {
        os.write(
            ZFS_ZNODE_OBJECT,
            zoid,
            alloc::vec![0u8; c.blocksize as usize],
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
    }
    c.sb = os.close();
    if freed_data > 0 {
        if let Some(sink) = c.space_sink.as_ref() {
            sink.unduse_space(freed_data);
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Raw superblock I/O (the crash-consistency commit point)
// ─────────────────────────────────────────────────────────────────────

/// A read budget large enough for the MVP pool superblock body.
const SB_READ_SIZE: u64 = 64 * 1024;

/// Read + deserialize the pool superblock at [`SUPERBLOCK_OFFSET`].
///
/// Public because a receive onto an **existing** dataset must open its
/// objset at the DMU level without mounting the ZPL layer (a partial
/// resumable target's header object may not be populated yet): the engine's
/// resume-receive path reads the superblock this way and drives
/// [`crate::Objset::open`] + [`crate::dmu::sendrecv::recv_into`] directly.
pub fn read_superblock(executor: &impl ZioExecutor, txg: Txg) -> OxideResult<DmuSuperblock> {
    let z = zio_read_phys(txg, ZioPriority::SyncRead, SUPERBLOCK_OFFSET, SB_READ_SIZE);
    z.set_data_buf(ZioBuf::with_len(SB_READ_SIZE as usize));
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    DmuSuperblock::deserialize(&z.data_slice())
}

/// Serialize + write the pool superblock (durable).
fn write_superblock(sb: &DmuSuperblock, txg: Txg, executor: &impl ZioExecutor) -> OxideResult<()> {
    let bytes = sb.serialize();
    let z = zio_write_phys(
        txg,
        ZioPriority::SyncWrite,
        SUPERBLOCK_OFFSET,
        bytes.len() as u64,
    );
    z.set_data(&bytes);
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// ZIL itx builders (C `zfs_create_itx` / `zfs_write_itx` / …)
// ─────────────────────────────────────────────────────────────────────

fn new_itx(lr: Vec<u8>, foid: u64) -> Itx {
    Itx {
        itx_private: core::ptr::null_mut(),
        itx_gen: 0,
        itx_wr_state: WrState::Indirect,
        itx_sync: true,
        itx_callback: None,
        itx_oid: foid,
        lr,
    }
}

/// A `TX_CREATE` / `TX_MKDIR` record (the 104-byte prefix + NUL-terminated
/// name).
fn build_create_itx(
    doid: u64,
    foid: u64,
    rec: &ZnodeRecord,
    name: &[u8],
    now: u64,
    txtype: u64,
) -> Itx {
    let reclen = LrCreate::SIZE as u64 + name.len() as u64 + 1;
    let lr_create = LrCreate {
        common: Lr {
            lrc_txtype: txtype,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
        lr_foid: foid,
        lr_mode: rec.zn_mode,
        lr_uid: rec.zn_uid,
        lr_gid: rec.zn_gid,
        lr_gen: now,
        lr_crtime: [now, 0],
        lr_rdev: 0,
    };
    let mut lr = lr_create.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, foid)
}

/// A `TX_REMOVE` / `TX_RMDIR` record (the 40-byte prefix + NUL-terminated
/// name).
fn build_remove_itx(doid: u64, name: &[u8], txtype: u64) -> Itx {
    let reclen = LrRemove::SIZE as u64 + name.len() as u64 + 1;
    let lr_remove = LrRemove {
        common: Lr {
            lrc_txtype: txtype,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
    };
    let mut lr = lr_remove.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, 0)
}

/// A `TX_LINK` record (the 48-byte `lr_link_t` prefix + the NUL-terminated
/// link name). The linked object's zoid is `lr_link_obj`.
fn build_link_itx(doid: u64, name: &[u8], link_obj: u64) -> Itx {
    let reclen = LrLink::SIZE as u64 + name.len() as u64 + 1;
    let lr_link = LrLink {
        common: Lr {
            lrc_txtype: TX_LINK,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
        lr_link_obj: link_obj,
    };
    let mut lr = lr_link.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, link_obj)
}

/// A `TX_RENAME` record (the 48-byte prefix + two NUL-terminated names).
fn build_rename_itx(sdoid: u64, tdoid: u64, sname: &[u8], tname: &[u8]) -> Itx {
    let reclen = LrRename::SIZE as u64 + sname.len() as u64 + 1 + tname.len() as u64 + 1;
    let lr_rename = LrRename {
        common: Lr {
            lrc_txtype: TX_RENAME,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_sdoid: sdoid,
        lr_tdoid: tdoid,
    };
    let mut lr = lr_rename.to_bytes();
    lr.extend_from_slice(sname);
    lr.push(0);
    lr.extend_from_slice(tname);
    lr.push(0);
    new_itx(lr, 0)
}

/// A `TX_WRITE` record (`WR_COPIED`: the 192-byte prefix + in-band data).
fn build_write_itx(foid: u64, offset: u64, data: &[u8]) -> Itx {
    let reclen = LrWrite::SIZE as u64 + data.len() as u64;
    let lrw = LrWrite {
        common: Lr {
            lrc_txtype: TX_WRITE,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: offset,
        lr_length: data.len() as u64,
        lr_blkoff: 0,
        lr_blkptr: BlkPtrRaw::ZERO,
    };
    let mut lr = lrw.to_bytes();
    lr.extend_from_slice(data);
    let mut itx = new_itx(lr, foid);
    itx.itx_wr_state = WrState::Copied;
    itx
}

/// A `TX_TRUNCATE` record.
fn build_truncate_itx(foid: u64, newsize: u64) -> Itx {
    let lr_trunc = LrTruncate {
        common: Lr {
            lrc_txtype: TX_TRUNCATE,
            lrc_reclen: LrTruncate::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: 0,
        lr_length: newsize,
    };
    new_itx(lr_trunc.to_bytes(), foid)
}

/// A zero-txtype record for a scalar attribute update (`set_projid`).
///
/// `commit_op` skips `itx_assign` when `txtype() == 0`, so the projid's
/// durability comes from the record write + the header/superblock persist,
/// not a ZIL replay (C has no `TX_SETPRID`; a `TX_SETATTR`-shaped itx would
/// need a new `Lr*` + replay handler — out of slice-1 scope).
fn build_projid_itx(foid: u64) -> Itx {
    let mut itx = Itx::new(0, 32);
    itx.itx_oid = foid;
    itx
}

/// A `TX_SETATTR` record.
fn build_setattr_itx(
    foid: u64,
    mask: u64,
    mode: u64,
    uid: u64,
    gid: u64,
    size: u64,
    atime: u64,
    mtime: u64,
) -> Itx {
    let lr_sa = LrSetattr {
        common: Lr {
            lrc_txtype: TX_SETATTR,
            lrc_reclen: LrSetattr::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_mask: mask,
        lr_mode: mode,
        lr_uid: uid,
        lr_gid: gid,
        lr_size: size,
        lr_atime: [atime, 0],
        lr_mtime: [mtime, 0],
    };
    new_itx(lr_sa.to_bytes(), foid)
}

// ─────────────────────────────────────────────────────────────────────
// The ZPL `Replay` vector (C `zfs_replay_*`) — applied on [`Zfs::mount`]
// ─────────────────────────────────────────────────────────────────────

/// The C `zfs_replay_*` vector: re-applies one intent-log record
/// idempotently (the effect was already durable write-through; replay is the
/// safety net for a torn / partial op). It reaches the dataset's I/O context
/// through a `Weak` handle (no reference cycle: [`Shared`] points nowhere
/// back).
struct ZfsReplay {
    core: Weak<Shared>,
}

impl ZfsReplay {
    fn apply(shared: &Shared, txtype: u64, lr: &[u8], data: Option<&[u8]>) -> OxideResult<()> {
        // A corrupt `lrc_reclen` (a torn log write, a bit-flip) can make `lr`
        // shorter than this record type's on-disk size: the replay walk
        // (`zil::replay`) only guarantees the 32-byte common `Lr` header, so a
        // record's length can land anywhere from `Lr::SIZE` up to its true
        // per-type size. Parsing a short record (each `Lr*::from_bytes` runs
        // `pod_from_bytes`'s `assert!(len >= size_of::<T>())`) or name-slicing
        // it (`record_name`'s `&lr[prefix..]`) would panic — a kernel oops on a
        // storage path. Report it as a record error instead: the walk tolerates
        // it (C `zil_replay_error`), records the EIO, and stops the replay.
        let min_len = match txtype {
            TX_CREATE | TX_MKDIR => LrCreate::SIZE,
            TX_REMOVE | TX_RMDIR => LrRemove::SIZE,
            TX_RENAME => LrRename::SIZE,
            TX_LINK => LrLink::SIZE,
            TX_WRITE => LrWrite::SIZE,
            TX_TRUNCATE => LrTruncate::SIZE,
            TX_SETATTR => LrSetattr::SIZE,
            _ => return Err(Error::NotSupported),
        };
        if lr.len() < min_len {
            log::error!(
                "zfs: replay: txtype {txtype} record is {} bytes, shorter than the {min_len}-byte on-disk record (corrupt log)",
                lr.len()
            );
            return Err(Error::Io);
        }
        let txg = Txg::MINIMUM;
        let mut sb = read_superblock(shared.exec.as_ref(), txg)?;
        match txtype {
            TX_CREATE | TX_MKDIR => {
                let lr_create = LrCreate::from_bytes(lr);
                let name = record_name(lr, LrCreate::SIZE);
                let rec = record_from_create(&lr_create);
                // Idempotency probe (C `zfs_replay_create`): the effect may
                // already be durable — re-applying it unconditionally would
                // clobber state a later op set (e.g., a `TX_WRITE`'s size,
                // which postdates this record's own apply).
                let record_present =
                    match read_znode_record_shared(shared, &sb, lr_create.lr_foid, txg) {
                        Ok(_) => true,
                        Err(Error::NotFound) => false,
                        Err(e) => return Err(e),
                    };
                if record_present {
                    // A torn `mkdir` may have made the record durable before
                    // the ZAP block: ensure the header block is present.
                    if rec.ftype() == S_IFDIR {
                        ensure_dir_zap(shared, &mut sb, lr_create.lr_foid, txg)?;
                    }
                } else {
                    let mut os = Objset::open(
                        sb.clone(),
                        &shared.arc,
                        shared.os_id,
                        txg,
                        shared.exec.as_ref(),
                    )?;
                    os.write(
                        ZFS_ZNODE_OBJECT,
                        lr_create.lr_foid,
                        pad(rec.to_bytes(), shared.blocksize as usize),
                        txg,
                        &shared.arc,
                        shared.exec.as_ref(),
                    )?;
                    if rec.ftype() == S_IFDIR {
                        let micro = micro_zap_block0(shared.blocksize)?;
                        os.write(
                            lr_create.lr_foid,
                            0,
                            micro,
                            txg,
                            &shared.arc,
                            shared.exec.as_ref(),
                        )?;
                    }
                    sb = os.close();
                }
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_create.lr_doid, &io)?;
                // add-or-overwrite: idempotent
                zap.update(&name, lr_create.lr_foid, &io)?;
                sb = zap.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_REMOVE | TX_RMDIR => {
                let lr_remove = LrRemove::from_bytes(lr);
                let name = record_name(lr, LrRemove::SIZE);
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_remove.lr_doid, &io)?;
                // Remember the zoid before removing the name: the original
                // `unlink`/`rmdir` frees the object, so the replay must too.
                let removed_zoid = if zap.contains(&name, &io)? {
                    let zoid = zap.lookup(&name, &io)?;
                    zap.remove(&name, &io)?;
                    Some(zoid)
                } else {
                    None
                };
                sb = zap.close();
                // Free the object (idempotent). Without this, a `TX_CREATE`
                // replayed earlier in the chain resurrects a record the
                // original op had already freed, and the name-less record
                // leaks (the zoid stays allocated and resolvable).
                if let Some(zoid) = removed_zoid {
                    let mut os = Objset::open(
                        sb.clone(),
                        &shared.arc,
                        shared.os_id,
                        txg,
                        shared.exec.as_ref(),
                    )?;
                    match os.free_object(zoid, txg, &shared.arc, shared.exec.as_ref()) {
                        Ok(_) | Err(Error::NotFound) => {}
                        Err(e) => return Err(e),
                    }
                    os.write(
                        ZFS_ZNODE_OBJECT,
                        zoid,
                        alloc::vec![0u8; shared.blocksize as usize],
                        txg,
                        &shared.arc,
                        shared.exec.as_ref(),
                    )?;
                    sb = os.close();
                }
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_RENAME => {
                let lr_rename = LrRename::from_bytes(lr);
                let (sname, tname) = record_two_names(lr, LrRename::SIZE);
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap_s = Zap::open(sb.clone(), shared.os_id, lr_rename.lr_sdoid, &io)?;
                let zoid = if zap_s.contains(&sname, &io)? {
                    zap_s.lookup(&sname, &io)?
                } else {
                    return Ok(()); // already gone: idempotent no-op
                };
                zap_s.remove(&sname, &io)?;
                sb = zap_s.close();
                let mut zap_t = Zap::open(sb.clone(), shared.os_id, lr_rename.lr_tdoid, &io)?;
                zap_t.update(&tname, zoid, &io)?; // idempotent
                sb = zap_t.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_LINK => {
                let lr_link = LrLink::from_bytes(lr);
                let name = record_name(lr, LrLink::SIZE);
                // Idempotent (C `zfs_replay_link`): add-or-overwrite the dir
                // entry and bump the link count once only. The zoid already
                // exists (a link only ever points at a live object).
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_link.lr_doid, &io)?;
                if !zap.contains(&name, &io)? {
                    zap.add(&name, lr_link.lr_link_obj, &io)?;
                    let mut rec = read_znode_record_shared(shared, &sb, lr_link.lr_link_obj, txg)?;
                    rec.bump_link();
                    write_znode_record_shared(shared, &mut sb, lr_link.lr_link_obj, &rec, txg)?;
                }
                sb = zap.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_WRITE => {
                let lrw = LrWrite::from_bytes(lr);
                let d = match data {
                    Some(d) => d.to_vec(),
                    None => {
                        // `WR_COPIED`: the payload is inline after the prefix.
                        let end = (LrWrite::SIZE + lrw.lr_length as usize).min(lr.len());
                        lr[LrWrite::SIZE..end].to_vec()
                    }
                };
                replay_write(shared, &mut sb, lrw.lr_foid, lrw.lr_offset, &d, txg)?;
            }
            TX_TRUNCATE => {
                let lr_trunc = LrTruncate::from_bytes(lr);
                let mut rec = read_znode_record_shared(shared, &sb, lr_trunc.lr_foid, txg)?;
                rec.zn_size = lr_trunc.lr_length;
                write_znode_record_shared(shared, &mut sb, lr_trunc.lr_foid, &rec, txg)?;
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_SETATTR => {
                let lr_sa = LrSetattr::from_bytes(lr);
                let mut rec = read_znode_record_shared(shared, &sb, lr_sa.lr_foid, txg)?;
                if lr_sa.lr_mask & ZFS_SET_MODE != 0 {
                    rec.zn_mode = lr_sa.lr_mode;
                }
                if lr_sa.lr_mask & ZFS_SET_UID != 0 {
                    rec.zn_uid = lr_sa.lr_uid;
                }
                if lr_sa.lr_mask & ZFS_SET_GID != 0 {
                    rec.zn_gid = lr_sa.lr_gid;
                }
                if lr_sa.lr_mask & ZFS_SET_SIZE != 0 {
                    rec.zn_size = lr_sa.lr_size;
                }
                if lr_sa.lr_mask & ZFS_SET_ATIME != 0 {
                    rec.phys.zn_atime = lr_sa.lr_atime[0];
                }
                if lr_sa.lr_mask & ZFS_SET_MTIME != 0 {
                    rec.phys.zn_mtime = lr_sa.lr_mtime[0];
                }
                write_znode_record_shared(shared, &mut sb, lr_sa.lr_foid, &rec, txg)?;
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            _ => return Err(Error::NotSupported),
        }
        Ok(())
    }
}

impl Replay for ZfsReplay {
    fn replay(
        &self,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
        _byteswap: bool,
    ) -> OxideResult<()> {
        let Some(shared) = self.core.upgrade() else {
            return Err(Error::Internal);
        };
        ZfsReplay::apply(&shared, txtype, lr, data)
    }
}

/// The C `zil_get_data_t` vector: resolve the in-band write payload for a
/// `TX_WRITE` at commit time (the MVP writes are `WR_COPIED`, so this is
/// registered for completeness / the `WR_NEED_COPY` path).
struct ZfsGetData {
    core: Weak<Shared>,
}

impl GetWriteData for ZfsGetData {
    fn get_data(
        &self,
        oid: u64,
        offset: u64,
        length: u64,
        _gen: u64,
        _lrw: &mut LrWrite,
        buf: &mut [u8],
    ) -> OxideResult<()> {
        let Some(shared) = self.core.upgrade() else {
            return Err(Error::NotSupported);
        };
        if !buf.is_empty() {
            // `WR_NEED_COPY`: fetch the payload from the file's (durable) block.
            let txg = Txg::MINIMUM;
            let sb = read_superblock(shared.exec.as_ref(), txg)?;
            let mut os = Objset::open(sb, &shared.arc, shared.os_id, txg, shared.exec.as_ref())?;
            let blk = offset / shared.blocksize;
            let in_block = (offset % shared.blocksize) as usize;
            let block = match os.read(oid, blk, txg, &shared.arc, shared.exec.as_ref()) {
                Ok(b) => b,
                Err(Error::NotFound) => alloc::vec![0u8; shared.blocksize as usize],
                Err(e) => return Err(e),
            };
            let n = core::cmp::min(
                buf.len(),
                core::cmp::min(length as usize, block.len().saturating_sub(in_block)),
            );
            buf[..n].copy_from_slice(&block[in_block..in_block + n]);
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Replay-side helpers (Shared + a mutable sb)
// ─────────────────────────────────────────────────────────────────────

/// A NUL-terminated name following a fixed-length record prefix.
fn record_name(lr: &[u8], prefix: usize) -> Vec<u8> {
    let rest = &lr[prefix..];
    let nul = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    rest[..nul].to_vec()
}

/// Two NUL-terminated names following a fixed-length record prefix.
fn record_two_names(lr: &[u8], prefix: usize) -> (Vec<u8>, Vec<u8>) {
    let rest = &lr[prefix..];
    let nul1 = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let first = rest[..nul1].to_vec();
    let second = if nul1 + 1 < rest.len() {
        let r2 = &rest[nul1 + 1..];
        let nul2 = r2.iter().position(|&b| b == 0).unwrap_or(r2.len());
        r2[..nul2].to_vec()
    } else {
        Vec::new()
    };
    (first, second)
}

/// Reconstruct a znode record from an `LrCreate` (for replay).
fn record_from_create(lr_create: &LrCreate) -> ZnodeRecord {
    let crtime = lr_create.lr_crtime[0];
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(lr_create.lr_foid),
            zn_atime: crtime,
            zn_mtime: crtime,
            zn_ctime: crtime,
            zn_crtime: crtime,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: lr_create.lr_mode,
        zn_uid: lr_create.lr_uid,
        zn_gid: lr_create.lr_gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

fn read_znode_record_shared(
    shared: &Shared,
    sb: &DmuSuperblock,
    zoid: u64,
    txg: Txg,
) -> OxideResult<ZnodeRecord> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    let block = os.read(
        ZFS_ZNODE_OBJECT,
        zoid,
        txg,
        &shared.arc,
        shared.exec.as_ref(),
    )?;
    if block.len() < ZnodeRecord::SIZE {
        return Err(Error::Corrupt);
    }
    let rec = ZnodeRecord::from_bytes(&block);
    if !rec.is_present() {
        return Err(Error::NotFound);
    }
    Ok(rec)
}

fn write_znode_record_shared(
    shared: &Shared,
    sb: &mut DmuSuperblock,
    zoid: u64,
    rec: &ZnodeRecord,
    txg: Txg,
) -> OxideResult<()> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    os.write(
        ZFS_ZNODE_OBJECT,
        zoid,
        pad(rec.to_bytes(), shared.blocksize as usize),
        txg,
        &shared.arc,
        shared.exec.as_ref(),
    )?;
    *sb = os.close();
    Ok(())
}

fn replay_write(
    shared: &Shared,
    sb: &mut DmuSuperblock,
    zoid: u64,
    offset: u64,
    data: &[u8],
    txg: Txg,
) -> OxideResult<()> {
    let blocksize = shared.blocksize;
    let len = data.len() as u64;
    if len == 0 {
        return Ok(());
    }
    let start_blk = offset / blocksize;
    let end_blk = (offset + len - 1) / blocksize;
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    let mut pos = 0usize;
    let mut in_block = (offset % blocksize) as usize;
    for blk in start_blk..=end_blk {
        let slice_len = core::cmp::min(len - pos as u64, blocksize - in_block as u64) as usize;
        let mut block = match os.read(zoid, blk, txg, &shared.arc, shared.exec.as_ref()) {
            Ok(b) => b,
            Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
            Err(e) => return Err(e),
        };
        block[in_block..in_block + slice_len].copy_from_slice(&data[pos..pos + slice_len]);
        os.write(zoid, blk, block, txg, &shared.arc, shared.exec.as_ref())?;
        pos += slice_len;
        in_block = 0;
    }
    *sb = os.close();
    // A torn write may have made the data durable before the size update
    // (`Zfs::write` writes the data block, then the record): restore the
    // size idempotently (it only ever grows). A missing record (a write
    // with no `TX_CREATE`) has nothing to size.
    if let Ok(mut rec) = read_znode_record_shared(shared, sb, zoid, txg) {
        let new_size = rec.zn_size.max(offset.saturating_add(len));
        if rec.zn_size != new_size {
            rec.zn_size = new_size;
            write_znode_record_shared(shared, sb, zoid, &rec, txg)?;
        }
    }
    write_superblock(sb, txg, shared.exec.as_ref())?;
    Ok(())
}

/// Ensure the directory's ZAP object has its micro block 0 (idempotent):
/// a torn `mkdir` may have made the znode record durable before the ZAP
/// block, so replay re-writes the header block if the object is absent.
fn ensure_dir_zap(shared: &Shared, sb: &mut DmuSuperblock, zoid: u64, txg: Txg) -> OxideResult<()> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    match os.read(zoid, 0, txg, &shared.arc, shared.exec.as_ref()) {
        Ok(_) => {} // the ZAP block is durable
        Err(Error::NotFound) => {
            let micro = micro_zap_block0(shared.blocksize)?;
            os.write(zoid, 0, micro, txg, &shared.arc, shared.exec.as_ref())?;
        }
        Err(e) => return Err(e),
    }
    *sb = os.close();
    Ok(())
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::dnode::ot;
    use crate::sa::SA_LEGACY_ZPL_BONUSLEN;
    use oxidefs_kernel::sync::{Arc as KArc, Mutex};

    const VDEV: u64 = 8 << 20;
    const TXG: Txg = Txg::from_u64(1);

    fn fresh_mem() -> KArc<Mutex<Vec<u8>>> {
        KArc::new(Mutex::new(vec![0u8; VDEV as usize]))
    }

    fn make_fs(mem: KArc<Mutex<Vec<u8>>>) -> Zfs {
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);
        Zfs::init(VDEV, arc, exec, TXG, 100).unwrap()
    }

    fn reopen(mem: &KArc<Mutex<Vec<u8>>>) -> Zfs {
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);
        Zfs::mount(arc, exec, TXG).unwrap()
    }

    #[test]
    fn init_then_mount_roundtrip() {
        let mem = fresh_mem();
        let zfs = make_fs(mem.clone());
        let st = zfs.getattr(ZFS_ROOT_OBJECT, TXG).unwrap();
        assert_eq!(st.st_mode & S_IFMT, S_IFDIR);
        let fs = zfs.statfs();
        assert_eq!(fs.f_bsize, ZFS_DATASET_BLOCKSIZE);
        assert!(fs.f_blocks > 0);
        drop(zfs);
        let zfs2 = reopen(&mem);
        let st2 = zfs2.getattr(ZFS_ROOT_OBJECT, TXG).unwrap();
        assert_eq!(st2.st_mode & S_IFMT, S_IFDIR);
    }

    #[test]
    fn init_then_mount_objset_over_provided_sb_roundtrip() {
        // I1 (K9 G3.3): the "mount over a provided `(sb, os_id)`" mechanism the
        // in-pool path depends on. `Zfs::init` creates the dataset and `close()`
        // hands back the pool superblock; `Zfs::mount_objset` re-opens the
        // dataset over that *provided* superblock + objset id (here objset 1,
        // the standalone-vdev case) on a *second* executor over the same
        // shared device, without re-reading the superblock from the vdev.
        let mem = fresh_mem();
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"objset", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        // Hand-off: close gives back the pool superblock (the provided `sb`).
        let sb = zfs.close();

        // Re-open over the *provided* superblock + objset id (objset 1), a
        // second executor over the same shared device.
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);
        let zfs2 = Zfs::mount_objset(arc, exec, sb, 1, TXG).unwrap();
        let zoid2 = zfs2.lookup(root, b"objset", TXG).unwrap();
        assert_eq!(zoid2, zoid);
        let got = zfs2.read(zoid2, 0, 4096, TXG).unwrap();
        assert_eq!(got, data);
        let st = zfs2.getattr(zoid2, TXG).unwrap();
        assert_eq!(st.st_size, 4096);
        assert_eq!(st.st_mode & S_IFMT, S_IFREG);
    }

    /// The 264-byte legacy ZPL SA bonus (the C `znode_phys_t`-equivalent,
    /// `sa_legacy_zpl_layout`): the four 16-byte timestamps (seconds in the
    /// first half, nsec zeroed), then the eight 8-byte scalars `gen`, `mode`,
    /// `size`, `parent`, `links`, `xattr`, `rdev`, `flags`, then `uid`,
    /// `gid`, the 32-byte pad, and the 88-byte ACL (all zero here).
    fn legacy_zpl_bonus(
        atime: u64,
        mtime: u64,
        ctime: u64,
        crtime: u64,
        mode: u64,
        size: u64,
        parent: u64,
        links: u64,
        uid: u64,
        gid: u64,
    ) -> Vec<u8> {
        let mut b = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
        b[0..8].copy_from_slice(&atime.to_le_bytes());
        b[16..24].copy_from_slice(&mtime.to_le_bytes());
        b[32..40].copy_from_slice(&ctime.to_le_bytes());
        b[48..56].copy_from_slice(&crtime.to_le_bytes());
        b[72..80].copy_from_slice(&mode.to_le_bytes());
        b[80..88].copy_from_slice(&size.to_le_bytes());
        b[88..96].copy_from_slice(&parent.to_le_bytes());
        b[96..104].copy_from_slice(&links.to_le_bytes());
        b[128..136].copy_from_slice(&uid.to_le_bytes());
        b[136..144].copy_from_slice(&gid.to_le_bytes());
        b
    }

    #[test]
    fn c_layout_read_translation() {
        // I2 (K9 G3.3): a C-layout dataset — each znode is a dnode whose
        // bonus is the 264-byte legacy ZPL SA bonus, a directory's child ZAP
        // lives in the dir znode's own object (its block map), the file's
        // data in the file znode's own block map, and there is no zfsfs
        // header object or ZIL (the live OpenZFS 2.4.4 layout). The read
        // path (`getattr` / `lookup` / `readdir` / `read`) must translate it
        // to zfsfs records. (The write path landed in I3 — see
        // `c_layout_write_translation`.)
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);

        // obj 2 = the dir znode, obj 4 = the file znode (their bonuses are
        // the records; there is no object-1 znode table). The file's bonus
        // size must equal its data (the read path clips at `zn_size`, the C
        // behavior).
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        let dir_bonus =
            legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 2, 2, 1000, 1001);
        let file_bonus = legacy_zpl_bonus(
            1000,
            2000,
            3000,
            500,
            S_IFREG | 0o644,
            data.len() as u64,
            2,
            1,
            1000,
            1001,
        );
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
        os.create_object(
            2,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &dir_bonus,
            TXG,
            &exec,
        )
        .expect("dir znode");
        os.create_object(
            4,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &file_bonus,
            TXG,
            &exec,
        )
        .expect("file znode");
        // The dir's child ZAP — in the dir znode's own object (block 0 = a
        // fresh micro header; the `file → 4` entry lands after the close).
        os.write(
            2,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("dir ZAP block 0");
        // The file's data — in the file znode's own object.
        os.write(4, 0, data.clone(), TXG, &arc, &exec)
            .expect("file data");
        let sb = os.close();

        // The dir entry `file → 4` (the ZAP lives at obj 2, the dir znode).
        let io = ZapIo::new(TXG, &arc, &exec);
        let mut zap = Zap::open(sb.clone(), 1, 2, &io).expect("dir ZAP");
        zap.add(b"file", 4, &io).expect("add entry");
        let sb = zap.close();

        let mut zfs = Zfs::mount_c(arc, exec, sb, 1, TXG).expect("mount_c");

        // The dir translates from its bonus: mode / times / owner / links.
        let st = zfs.getattr(2, TXG).expect("getattr dir");
        assert_eq!(st.st_mode, S_IFDIR | 0o755, "dir mode from the bonus");
        assert_eq!(st.st_atime, 1000);
        assert_eq!(st.st_mtime, 2000);
        assert_eq!(st.st_ctime, 3000);
        assert_eq!(st.st_crtime, 500);
        assert_eq!(st.st_uid, 1000);
        assert_eq!(st.st_gid, 1001);
        assert_eq!(st.st_nlink, 2, "a directory keeps its conventional 2");

        // `lookup` / `readdir` resolve through the ZAP in the dir znode's
        // own object.
        assert_eq!(zfs.lookup(2, b"file", TXG).expect("lookup"), 4);
        assert_eq!(
            zfs.readdir(2, TXG).expect("readdir"),
            vec![(String::from("file"), 4)]
        );

        // The file translates from its bonus; `read` is byte-exact through
        // the file znode's own block map.
        let stf = zfs.getattr(4, TXG).expect("getattr file");
        assert_eq!(stf.st_mode, S_IFREG | 0o644, "file mode from the bonus");
        assert_eq!(stf.st_size, 4096, "file size from the bonus");
        assert_eq!(stf.st_nlink, 1, "a single link");
        let got = zfs.read(4, 0, 4096, TXG).expect("read");
        assert_eq!(got, data, "the file data is byte-exact");

        // Reading a directory is refused by the translated type bits, and a
        // hole is the absence of the dnode itself (`NotFound`).
        assert_eq!(zfs.read(2, 0, 4, TXG), Err(Error::IsADirectory));
        assert_eq!(zfs.getattr(9, TXG), Err(Error::NotFound));

        // I3 landed the write translation: a C mount is no longer read-only —
        // the write applies durably (the file's data + the dnode's bonus),
        // replacing the read-only stub the mutation gate enforced before I3.
        let newsize = zfs
            .write(4, 0, &[0u8; 8], TXG, 4000)
            .expect("write now allowed");
        assert_eq!(newsize, 4096, "the size is max(old, offset + len)");
    }

    #[test]
    fn c_dirent_type_bits_are_stripped_on_lookup() {
        // A→B (K9 G3.3): the C fork stores a ZPL dirent's ZAP value as
        // `(type << 60) | obj` — the top 4 bits carry the entry type, the low
        // 48 bits the child object id (C `zfs_znode.h` `ZFS_DIRENT_OBJ`).
        // `lookup` / `readdir` must return the low 48 bits (the object id),
        // not the raw encoded value — otherwise the read path chases a
        // non-existent object (`no such file or directory`) while `readdir`
        // (names only) still lists the entry.
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);

        // obj 2 = the dir znode (block 0 = its child ZAP), obj 4 = the file
        // znode (the real child object id the dirent points at).
        let dir_bonus =
            legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 2, 2, 1000, 1001);
        let file_bonus = legacy_zpl_bonus(
            1000,
            2000,
            3000,
            500,
            S_IFREG | 0o644,
            4096,
            2,
            1,
            1000,
            1001,
        );
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
        os.create_object(
            2,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &dir_bonus,
            TXG,
            &exec,
        )
        .expect("dir znode");
        os.create_object(
            4,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &file_bonus,
            TXG,
            &exec,
        )
        .expect("file znode");
        os.write(
            2,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("dir ZAP block 0");
        let sb = os.close();

        // The C dirent value: type `0x8` in the top 4 bits, object id `4` in
        // the low 48 bits — `0x8000000000000004` (the live `probe.txt` value
        // was `0x8000000000000002`: type `0x8` | object `2`).
        const C_DIRENT: u64 = 0x8000_0000_0000_0004;
        let io = ZapIo::new(TXG, &arc, &exec);
        let mut zap = Zap::open(sb.clone(), 1, 2, &io).expect("dir ZAP");
        zap.add(b"file", C_DIRENT, &io).expect("add C-style entry");
        let sb = zap.close();

        let zfs = Zfs::mount_c(arc, exec, sb, 1, TXG).expect("mount_c");

        // Both the lookup and the readdir projection strip the type bits,
        // returning the child's object id (4), so the read path resolves the
        // file instead of a non-existent `0x8000...` object.
        assert_eq!(
            zfs.lookup(2, b"file", TXG).expect("lookup"),
            4,
            "lookup strips the dirent type bits"
        );
        assert_eq!(
            zfs.readdir(2, TXG).expect("readdir"),
            vec![(String::from("file"), 4)],
            "readdir strips the dirent type bits"
        );
        // And the stripped zoid is the real file.
        let st = zfs.getattr(4, TXG).expect("getattr file");
        assert_eq!(st.st_mode, S_IFREG | 0o644, "the stripped zoid is the file");
    }

    #[test]
    fn c_layout_write_translation() {
        // I3 (K9 G3.3): a C-layout dataset is now **writable**. Each mutation
        // translates to C dnode + 264-byte legacy ZPL bonus + ZAP child-map
        // writes via the DMU `Objset` (no zfsfs object-1 table, no ZIL, no
        // header object), and the I2 read path decodes the result byte-exactly.
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);

        // Object 1 = the master node (reserved — so `next_zoid()` hands out
        // 3, the first real zoid), object 2 = the root dir (its bonus is the
        // record; block 0 is its child ZAP). The live OpenZFS ZPL layout.
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
        os.create_object(
            1,
            ZFS_DATASET_BLOCKSIZE,
            ot::NONE,
            ot::NONE,
            &[],
            TXG,
            &exec,
        )
        .expect("master node");
        let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
        os.create_object(
            2,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &root_bonus,
            TXG,
            &exec,
        )
        .expect("root znode");
        os.write(
            2,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("root ZAP block 0");
        let sb = os.close();
        let mut zfs = Zfs::mount_c(arc, exec, sb, 1, TXG).expect("mount_c");

        // `create` in the root: allocates zoid 3 (one above the highest
        // in-use object — the reserved master node + root), writes its
        // record as the dnode's 264-byte bonus, adds `file → 3` to the
        // root's ZAP (in the root znode's own object); the commit is a
        // no-op (no ZIL / header object to log to or write back).
        let zoid = zfs
            .create(2, b"file", TXG, 100, 1000, 1001, 0o644)
            .expect("create");
        assert_eq!(zoid, 3, "the first zoid on a C dataset");

        // `write` is durable write-through (data + record), with no ZIL to log
        // or to crash-clean.
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        let newsize = zfs.write(zoid, 0, &data, TXG, 200).expect("write");
        assert_eq!(newsize, 4096);

        // The I2 read path decodes the written record + data byte-exactly.
        let st = zfs.getattr(zoid, TXG).expect("getattr");
        assert_eq!(st.st_mode, S_IFREG | 0o644, "mode from the bonus");
        assert_eq!(st.st_size, 4096, "size from the bonus");
        assert_eq!(st.st_uid, 1000, "uid from the bonus");
        assert_eq!(st.st_gid, 1001, "gid from the bonus");
        assert_eq!(st.st_nlink, 1, "a single link");
        assert_eq!(
            zfs.read(zoid, 0, 4096, TXG).expect("read"),
            data,
            "data byte-exact"
        );
        assert_eq!(
            zfs.lookup(2, b"file", TXG).expect("lookup"),
            3,
            "root ZAP entry"
        );
        assert_eq!(
            zfs.readdir(2, TXG).expect("readdir"),
            vec![(String::from("file"), 3)]
        );

        // `mkdir` in the root → zoid 4 (its record *and* child ZAP both live in
        // its own dnode).
        let dir = zfs
            .mkdir(2, b"sub", TXG, 100, 1000, 1001, 0o755)
            .expect("mkdir");
        assert_eq!(dir, 4, "the second zoid");
        let st_dir = zfs.getattr(dir, TXG).expect("getattr dir");
        assert_eq!(st_dir.st_mode, S_IFDIR | 0o755, "dir mode from the bonus");
        assert_eq!(st_dir.st_nlink, 2, "a directory keeps its conventional 2");
        assert_eq!(zfs.lookup(2, b"sub", TXG).expect("lookup sub"), 4);

        // A `create` inside the subdir → zoid 5, its data byte-exact.
        let inner = zfs
            .create(dir, b"inner", TXG, 100, 1000, 1001, 0o644)
            .expect("create inner");
        assert_eq!(inner, 5, "the third zoid");
        let data2: Vec<u8> = (0..2048u16).map(|i| (i % 97) as u8).collect();
        zfs.write(inner, 0, &data2, TXG, 300).expect("write inner");
        assert_eq!(
            zfs.read(inner, 0, 2048, TXG).expect("read inner"),
            data2,
            "inner data byte-exact"
        );
        assert_eq!(zfs.lookup(dir, b"inner", TXG).expect("lookup inner"), 5);

        // `unlink` frees the file's dnode (its record *and* data blocks) — a
        // C hole is the absence of the dnode, so `getattr` / `lookup` are now
        // `NotFound`.
        zfs.unlink(dir, b"inner", TXG).expect("unlink");
        assert_eq!(zfs.getattr(inner, TXG), Err(Error::NotFound));
        assert_eq!(zfs.lookup(dir, b"inner", TXG), Err(Error::NotFound));

        // `rmdir` frees the (now-empty) subdir's dnode.
        zfs.rmdir(2, b"sub", TXG).expect("rmdir");
        assert_eq!(zfs.getattr(dir, TXG), Err(Error::NotFound));
        assert_eq!(zfs.lookup(2, b"sub", TXG), Err(Error::NotFound));

        // The root still holds its single surviving entry.
        assert_eq!(
            zfs.readdir(2, TXG).expect("readdir final"),
            vec![(String::from("file"), 3)]
        );
    }

    #[test]
    fn c_layout_znode_dnode_type_and_gen() {
        // B→A interop (the C VFS gap): C `zfs_znode_alloc` (zfs_znode_os.c)
        // returns NULL when the legacy ZPL bonus's `zn_gen` is 0 (`tmp_gen
        // == 0` → `zfs_zget` ENOENT — `stat`/`ls` fail on every oxide-created
        // znode), and C reads a znode's data through its dnode's `dn_type`
        // (a file is `DMU_OT_PLAIN_FILE_CONTENTS`, a dir `DMU_OT_ZAP`) — its
        // bonus type is only `DMU_OT_ZNODE` (the legacy layout marker). Both
        // invariants must hold for every znode a [`Layout::C`] mount creates.
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);

        // Same C skeleton as `c_layout_write_translation`: obj 1 = the
        // reserved master node, obj 2 = the root dir (bonus + child ZAP).
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
        os.create_object(
            1,
            ZFS_DATASET_BLOCKSIZE,
            ot::NONE,
            ot::NONE,
            &[],
            TXG,
            &exec,
        )
        .expect("master node");
        let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
        os.create_object(
            2,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &root_bonus,
            TXG,
            &exec,
        )
        .expect("root znode");
        os.write(
            2,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("root ZAP block 0");
        let sb = os.close();
        let mut zfs = Zfs::mount_c(arc, exec, sb, 1, TXG).expect("mount_c");

        // One file, one dir — both records written by
        // `write_c_znode_record`.
        let file = zfs
            .create(2, b"f", TXG, 100, 1000, 1001, 0o644)
            .expect("create");
        let dir = zfs
            .mkdir(2, b"sub", TXG, 100, 1000, 1001, 0o755)
            .expect("mkdir");

        // Read the dnodes back (the post-write superblock carries the record
        // table): the C `dn_type` contract. The mount owns `arc`/`exec`, so
        // the read-back takes fresh handles over the same shared vdev memory.
        let arc2 = ArcCache::new(64 << 20);
        let exec2 = MockExecutor::with_memory(mem.clone());
        let sb = zfs.close();
        let mut os = Objset::open(sb, &arc2, 1, TXG, &exec2).expect("reopen");
        assert_eq!(
            os.object_type(file),
            Some(ot::PLAIN_FILE_CONTENTS),
            "the file dnode is PLAIN_FILE_CONTENTS"
        );
        assert_eq!(
            os.object_type(dir),
            Some(ot::OBJECT_DIRECTORY),
            "the dir dnode is a ZAP"
        );

        // And the bonus's `zn_gen` (offset 64) is non-zero on both — the
        // value C `zfs_znode_alloc` requires, zero meaning NULL znode →
        // ENOENT.
        for zoid in [file, dir] {
            let bonus = os.bonus(zoid, &arc2, TXG, &exec2).expect("bonus");
            assert_eq!(
                bonus.len(),
                SA_LEGACY_ZPL_BONUSLEN,
                "a 264-byte legacy ZPL bonus"
            );
            let gen = u64::from_le_bytes(bonus[64..72].try_into().expect("8 bytes"));
            assert!(gen != 0, "zn_gen is non-zero (C requires it)");
        }
    }

    #[test]
    fn mount_c_discovers_root_from_master_node() {
        // K9 G3.3 follow-up: a **live** C dataset's root is *not* the zfsfs
        // conventional object 2 — OpenZFS allocates it after the reserved
        // objects (34 in the golden layout), and the master node's (object 1)
        // micro-ZAP pins it via the `ROOT` entry. `mount_c` must discover the
        // root from that entry (falling back to the zfsfs convention when the
        // master node has no ZAP, as in `c_layout_write_translation`).
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);

        // Object 1 = the master node (block 0 = its micro-ZAP, `ROOT → 34`);
        // object 34 = the root dir (bonus + child ZAP); object 35 = a file.
        const ROOT: u64 = 34;
        const FILE: u64 = 35;
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
        os.create_object(
            1,
            ZFS_DATASET_BLOCKSIZE,
            ot::NONE,
            ot::NONE,
            &[],
            TXG,
            &exec,
        )
        .expect("master node");
        os.write(
            1,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("master node micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("master node ZAP block 0");
        let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
        os.create_object(
            ROOT,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &root_bonus,
            TXG,
            &exec,
        )
        .expect("root znode (obj 34)");
        os.write(
            ROOT,
            0,
            micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("root micro header"),
            TXG,
            &arc,
            &exec,
        )
        .expect("root ZAP block 0");
        let file_bonus = legacy_zpl_bonus(
            1000,
            2000,
            3000,
            500,
            S_IFREG | 0o644,
            4096,
            ROOT,
            1,
            1000,
            1001,
        );
        os.create_object(
            FILE,
            ZFS_DATASET_BLOCKSIZE,
            ot::ZNODE,
            ot::ZNODE,
            &file_bonus,
            TXG,
            &exec,
        )
        .expect("file znode (obj 35)");
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        os.write(FILE, 0, data.clone(), TXG, &arc, &exec)
            .expect("file data");
        let sb = os.close();

        // The root's ZAP: `file → 35`; the master node's micro-ZAP: `ROOT → 34`.
        let io = ZapIo::new(TXG, &arc, &exec);
        let mut zap = Zap::open(sb.clone(), 1, ROOT, &io).expect("root ZAP");
        zap.add(b"file", FILE, &io).expect("add file entry");
        let sb = zap.close();
        let mut zap = Zap::open(sb.clone(), 1, 1, &io).expect("master node ZAP");
        zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
        let sb = zap.close();

        let mut zfs = Zfs::mount_c(arc, exec, sb, 1, TXG).expect("mount_c");

        // The root is discovered from the master node, *not* the zfsfs
        // convention (object 2 does not even exist in this dataset).
        assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");

        // The read path resolves through the discovered root: `getattr` on the
        // root, `lookup` / `readdir` through its ZAP, `read` byte-exact.
        let st = zfs.getattr(ROOT, TXG).expect("getattr root");
        assert_eq!(st.st_mode & S_IFMT, S_IFDIR, "the root is a directory");
        assert_eq!(zfs.lookup(ROOT, b"file", TXG).expect("lookup"), FILE);
        assert_eq!(
            zfs.readdir(ROOT, TXG).expect("readdir"),
            vec![(String::from("file"), FILE)]
        );
        assert_eq!(zfs.read(FILE, 0, 4096, TXG).expect("read"), data);
        assert_eq!(
            zfs.getattr(2, TXG),
            Err(Error::NotFound),
            "object 2 is not the root"
        );

        // And the write path keys off the same discovered root: a `create` in
        // the root allocates the next zoid and lands in the root's ZAP.
        let new_zoid = zfs
            .create(ROOT, b"new", TXG, 100, 1000, 1001, 0o644)
            .expect("create in the discovered root");
        assert_eq!(zfs.lookup(ROOT, b"new", TXG).expect("lookup new"), new_zoid);
        let mut entries = zfs.readdir(ROOT, TXG).expect("readdir after create");
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            entries,
            vec![
                (String::from("file"), FILE),
                (String::from("new"), new_zoid)
            ]
        );
    }

    #[test]
    fn create_write_read_roundtrip() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"hello", TXG, 100, 0, 0, 0o644).unwrap();
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        let newsize = zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        assert_eq!(newsize, 4096);
        let got = zfs.read(zoid, 0, 4096, TXG).unwrap();
        assert_eq!(got, data);
        let st = zfs.getattr(zoid, TXG).unwrap();
        assert_eq!(st.st_size, 4096);
        assert_eq!(st.st_mode & S_IFMT, S_IFREG);
        let entries = zfs.readdir(root, TXG).unwrap();
        assert!(entries.iter().any(|(n, z)| n == "hello" && *z == zoid));
    }

    #[test]
    fn write_survives_multi_mount_replay() {
        // Regression (D04): a write committed in one mount must survive a
        // remount that ZIL-replays it, even when the replay path frees blocks
        // back into the shared allocator and a later mount reuses them. This
        // exercises the `DmuSpace::alloc` split path (see
        // `dmu::space::tests::split_does_not_double_allocate`).
        let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();
        let mem = fresh_mem();
        // process 1: init + mkdir + create.
        {
            let mut zfs = make_fs(mem.clone());
            let dir = zfs
                .mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, 100, 0, 0, 0o755)
                .unwrap();
            zfs.create(dir, b"f1", TXG, 100, 0, 0, 0o644).unwrap();
            drop(zfs);
        }
        // process 2: write dir/f1.
        {
            let mut zfs = reopen(&mem);
            let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).unwrap();
            let f1 = zfs.lookup(dir, b"f1", TXG).unwrap();
            zfs.write(f1, 0, &data, TXG, 100).unwrap();
            drop(zfs);
        }
        // process 3: read dir/f1 (the crash-replay boundary).
        let zfs = reopen(&mem);
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).unwrap();
        let f1 = zfs.lookup(dir, b"f1", TXG).unwrap();
        let got = zfs.read(f1, 0, 512, TXG).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn sync_reclaims_lwb_then_remount_is_a_noop() {
        // P0.2 (the txg-sync hook, C `zil_sync` + `zil_clean` from the
        // objset's sync path): `write` crash-cleans its own log (the data is
        // already durable, so the pool is left ZIL-clean); the dirty log this
        // test reclaims therefore comes from the `commit_op` path (`truncate`
        // commits without cleaning). After `sync` the synced log blocks are
        // freed back to the pool and the header is persisted clean — so a
        // crash + remount (the open path's `Zilog::reset`) replays nothing,
        // and the data the synced records described is present.
        let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();
        let mem = fresh_mem();
        {
            let mut zfs = make_fs(mem.clone());
            let zoid = zfs
                .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
                .unwrap();
            zfs.write(zoid, 0, &data, TXG, 100).unwrap();
            assert!(
                zfs.inner.zil.header.log().is_hole(),
                "write leaves the pool ZIL-clean (crash-cleaned)"
            );
            // `truncate` (the `commit_op` path) commits without cleaning —
            // the dirty log the `sync` below reclaims. (A fresh txg: after
            // `write`'s `sync(TXG)` the txg-1 slot is already synced, and a
            // synced txg's itx can't re-enter the commit list — the C txg
            // lifecycle — so the truncate lands on txg 2.)
            zfs.truncate(zoid, 1024, Txg::from_u64(2)).unwrap();
            assert!(
                !zfs.inner.zil.header.log().is_hole(),
                "truncate committed a log block"
            );
            let free_after_truncate = zfs.inner.sb.free_space();
            zfs.sync(Txg::from_u64(2)).unwrap();
            let free_after_sync = zfs.inner.sb.free_space();
            assert!(
                free_after_sync > free_after_truncate,
                "sync + clean frees the synced log blocks"
            );
            assert!(
                zfs.inner.zil.header.log().is_hole(),
                "clean re-pointed the chain at a hole"
            );
            drop(zfs); // crash — after a clean sync
        }
        // Remount: the open path finds nothing to replay; the data is there.
        let zfs = reopen(&mem);
        let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
        assert_eq!(zfs.read(zoid, 0, 512, TXG).unwrap(), data);
    }

    // -- P0.3 (D04 fsync end-to-end, single + mirror) ----------------------

    use oxidefs_kernel::blockio::{BlockIo, BlockIoError};

    use crate::spa::PoolExecutor;

    /// An in-memory block device — a single mirror leg (the `spa` tests'
    /// `MemDev` pattern, shared through the kernel `Arc` so we can inspect
    /// the raw bytes while also handing a trait-object leg to the executor).
    struct MemLeg {
        mem: KArc<Mutex<Vec<u8>>>,
    }

    impl MemLeg {
        fn new(size: u64) -> KArc<Self> {
            KArc::new(Self {
                mem: KArc::new(Mutex::new(vec![0u8; size as usize])),
            })
        }
    }

    impl BlockIo for MemLeg {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.mem.lock();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.mem.lock();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A failed mirror leg (a demoted disk): reads fail, and — because a
    /// failed leg no longer receives durable writes (the surviving leg is
    /// authoritative) — writes are dropped, not errored. This is the shape of
    /// a leg the ZIO layer has given up on, so the mirror's read hook serves
    /// every transfer from the healthy leg.
    struct FailedLeg;

    impl BlockIo for FailedLeg {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Ok(()) // dropped — a failed leg no longer lands durable writes
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    fn leg_arc(leg: &KArc<MemLeg>) -> KArc<dyn BlockIo> {
        KArc::from_concrete(KArc::clone(leg))
    }

    /// Drive the D04 lifecycle over a set of legs: `create` + `write` +
    /// **`fsync`** (the durability barrier), then a kill (drop, no txg sync),
    /// then a remount (the open path replays the fsync'd intent log) that
    /// reads the data back. The replay path is the ZIL's own production
    /// `ZfsReplay` vector — no test fakes.
    fn d04_fsync_kill_remount(legs: Vec<KArc<dyn BlockIo>>) {
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        // process 1: create + write + fsync, then kill -9 (no txg sync).
        {
            let mut zfs = Zfs::init(
                VDEV,
                ArcCache::new(64 << 20),
                PoolExecutor::new(legs.clone(), 0),
                TXG,
                100,
            )
            .unwrap();
            let zoid = zfs
                .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
                .unwrap();
            zfs.write(zoid, 0, &data, TXG, 100).unwrap();
            zfs.fsync(zoid, TXG).unwrap(); // the D04 durability barrier
            drop(zfs);
        }
        // process 2: remount — the open path replays the fsync'd log.
        let zfs = Zfs::mount(ArcCache::new(64 << 20), PoolExecutor::new(legs, 0), TXG).unwrap();
        let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
        assert_eq!(zfs.read(zoid, 0, 4096, TXG).unwrap(), data);
    }

    #[test]
    fn d04_fsync_kill_remount_single() {
        // A single-leg pool: one in-memory device behind the executor.
        let leg = MemLeg::new(VDEV);
        d04_fsync_kill_remount(vec![leg_arc(&leg)]);
    }

    #[test]
    fn d04_fsync_kill_remount_mirror() {
        // A two-leg mirror: the write lands on both legs (any fail = fail) and
        // the fsync'd data survives a kill on the healthy pair.
        let a = MemLeg::new(VDEV);
        let b = MemLeg::new(VDEV);
        d04_fsync_kill_remount(vec![leg_arc(&a), leg_arc(&b)]);
        // The mirror invariant: every write went to both legs, so the two are
        // byte-identical (the surviving leg is a full copy).
        assert_eq!(*a.mem.lock(), *b.mem.lock());
    }

    #[test]
    fn d04_fsync_kill_remount_mirror_survives_leg_death() {
        // A mirror survives a dead leg that a single pool cannot: after the
        // write + fsync + kill, one leg is failed and the remount's reads are
        // served by the surviving leg — the mirror read hook through the whole
        // ZPL + ZIL stack.
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        let a = MemLeg::new(VDEV);
        let b = MemLeg::new(VDEV);
        // process 1: write + fsync to both (healthy) legs, then kill.
        {
            let mut zfs = Zfs::init(
                VDEV,
                ArcCache::new(64 << 20),
                PoolExecutor::new(vec![leg_arc(&a), leg_arc(&b)], 0),
                TXG,
                100,
            )
            .unwrap();
            let zoid = zfs
                .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
                .unwrap();
            zfs.write(zoid, 0, &data, TXG, 100).unwrap();
            zfs.fsync(zoid, TXG).unwrap();
            drop(zfs);
        }
        // process 2: leg `a` has failed — the remount reads from the surviving `b`.
        let zfs = Zfs::mount(
            ArcCache::new(64 << 20),
            PoolExecutor::new(
                vec![KArc::from_concrete(KArc::new(FailedLeg)), leg_arc(&b)],
                0,
            ),
            TXG,
        )
        .unwrap();
        let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
        assert_eq!(zfs.read(zoid, 0, 4096, TXG).unwrap(), data);
    }

    #[test]
    fn mkdir_readdir_unlink() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let d = zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
        assert_eq!(zfs.getattr(d, TXG).unwrap().st_mode & S_IFMT, S_IFDIR);
        let f = zfs.create(d, b"inner", TXG, 100, 0, 0, 0o644).unwrap();
        assert!(zfs
            .readdir(d, TXG)
            .unwrap()
            .iter()
            .any(|(n, _)| n == "inner"));
        let _ = f;
        zfs.unlink(d, b"inner", TXG).unwrap();
        assert!(zfs.readdir(d, TXG).unwrap().is_empty());
        zfs.rmdir(root, b"sub", TXG).unwrap();
        assert!(zfs.readdir(root, TXG).unwrap().is_empty());
    }

    #[test]
    fn rename_moves_entry() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"old", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.rename(root, b"old", root, b"new", TXG).unwrap();
        assert_eq!(zfs.lookup(root, b"new", TXG).unwrap(), zoid);
        assert!(matches!(
            zfs.lookup(root, b"old", TXG),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn sparse_read_is_zeros() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"sparse", TXG, 100, 0, 0, 0o644).unwrap();
        // Write only the second 4 KiB block; the first is a hole.
        let data = vec![0xABu8; 4096];
        zfs.write(zoid, 4096, &data, TXG, 200).unwrap();
        let first = zfs.read(zoid, 0, 4096, TXG).unwrap();
        assert!(first.iter().all(|&b| b == 0));
        let second = zfs.read(zoid, 4096, 4096, TXG).unwrap();
        assert_eq!(second, data);
    }

    #[test]
    fn truncate_sets_size() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"t", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
        zfs.truncate(zoid, 100, TXG).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 100);
    }

    #[test]
    fn setattr_updates_mode_and_size() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"m", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.setattr(
            zoid,
            ZFS_SET_MODE | ZFS_SET_SIZE,
            0o600,
            0,
            0,
            1234,
            0,
            0,
            TXG,
            300,
        )
        .unwrap();
        let st = zfs.getattr(zoid, TXG).unwrap();
        assert_eq!(st.st_mode & !S_IFMT, 0o600);
        assert_eq!(st.st_size, 1234);
    }

    // -- P1.7 projid (D10 surface: `zfs project -s/-g` on a znode) ---------

    #[test]
    fn set_get_projid_roundtrip() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"p", TXG, 100, 1000, 2000, 0o644).unwrap();
        // Unset by default (C `ZFS_DEFAULT_PROJID` == 0).
        assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 0);
        zfs.set_projid(zoid, 42, TXG).unwrap();
        assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 42);
        // The `znode` accessor surfaces it too, and the record round-trips
        // with the new 128-byte field (uid/gid/mode all intact).
        let zn = zfs.znode(zoid, TXG).unwrap();
        assert_eq!(zn.projid(), 42);
        assert_eq!(zn.rec.zn_uid, 1000);
        assert_eq!(zn.rec.zn_gid, 2000);
        assert_eq!(zn.rec.zn_mode & !S_IFMT, 0o644);
        // Reset clears it back to the default.
        zfs.set_projid(zoid, 0, TXG).unwrap();
        assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 0);
    }

    #[test]
    fn set_projid_rejects_directory() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let dir = zfs
            .mkdir(ZFS_ROOT_OBJECT, b"d", TXG, 100, 0, 0, 0o755)
            .unwrap();
        assert!(matches!(
            zfs.set_projid(dir, 42, TXG),
            Err(Error::IsADirectory)
        ));
    }

    #[test]
    fn set_get_projid_missing_zoid() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let missing = ZFS_ROOT_OBJECT + 1000; // never allocated
        assert!(matches!(
            zfs.set_projid(missing, 42, TXG),
            Err(Error::NotFound)
        ));
        assert!(matches!(zfs.get_projid(missing, TXG), Err(Error::NotFound)));
    }

    #[test]
    fn set_projid_survives_crash_reopen() {
        let mem = fresh_mem();
        {
            let mut zfs = make_fs(mem.clone());
            let root = ZFS_ROOT_OBJECT;
            let zoid = zfs.create(root, b"persist", TXG, 100, 0, 0, 0o644).unwrap();
            zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
            zfs.set_projid(zoid, 7, TXG).unwrap();
            drop(zfs); // crash
        }
        // Remount: the projid is durable via the record write (not a ZIL
        // replay), and the rest of the record (size) is intact.
        let zfs = reopen(&mem);
        let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"persist", TXG).unwrap();
        assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 7);
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
    }

    // -- P1.7 quota introspection (D10: `zfs userspace` / `groupspace`) ----

    #[test]
    fn set_get_user_quota_roundtrip() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        // No quota table yet: get is 0 (C "none").
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 0);
        zfs.set_user_quota(1000, 4096, TXG).unwrap();
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
        // A different uid is unaffected.
        assert_eq!(zfs.get_user_quota(1001, TXG).unwrap(), 0);
        // Reset clears it back to "none".
        zfs.set_user_quota(1000, 0, TXG).unwrap();
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 0);
    }

    #[test]
    fn set_get_group_quota_roundtrip() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 0);
        zfs.set_group_quota(2000, 8192, TXG).unwrap();
        assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 8192);
        zfs.set_group_quota(2000, 0, TXG).unwrap();
        assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 0);
    }

    #[test]
    fn user_and_group_used_sum_owned_file_sizes() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // uid 1000 owns a (4096) + b (8192); uid 5000 owns c (16384).
        // gid 2000 owns a + c; gid 3000 owns b.
        let a = zfs.create(root, b"a", TXG, 100, 1000, 2000, 0o644).unwrap();
        let b = zfs.create(root, b"b", TXG, 100, 1000, 3000, 0o644).unwrap();
        let c = zfs.create(root, b"c", TXG, 100, 5000, 2000, 0o644).unwrap();
        zfs.write(a, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        zfs.write(b, 0, &vec![0u8; 8192], TXG, 200).unwrap();
        zfs.write(c, 0, &vec![0u8; 16384], TXG, 200).unwrap();
        assert_eq!(zfs.user_used(1000, TXG).unwrap(), 4096 + 8192);
        assert_eq!(zfs.user_used(5000, TXG).unwrap(), 16384);
        // An owner with no files is 0.
        assert_eq!(zfs.user_used(9999, TXG).unwrap(), 0);
        assert_eq!(zfs.group_used(2000, TXG).unwrap(), 4096 + 16384);
        assert_eq!(zfs.group_used(3000, TXG).unwrap(), 8192);
        // Setting a quota does not change the used sum (they're independent),
        // and the quota table object is not counted as a znode in `statfs`.
        zfs.set_user_quota(1000, 65536, TXG).unwrap();
        assert_eq!(zfs.user_used(1000, TXG).unwrap(), 4096 + 8192);
        assert_eq!(zfs.statfs().f_files, 3);
    }

    #[test]
    fn quota_survives_crash_reopen() {
        let mem = fresh_mem();
        {
            let mut zfs = make_fs(mem.clone());
            let root = ZFS_ROOT_OBJECT;
            let zoid = zfs.create(root, b"persist", TXG, 100, 0, 0, 0o644).unwrap();
            zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
            zfs.set_user_quota(0, 16384, TXG).unwrap();
            zfs.set_group_quota(0, 32768, TXG).unwrap();
            drop(zfs); // crash
        }
        let zfs = reopen(&mem);
        assert_eq!(zfs.get_user_quota(0, TXG).unwrap(), 16384);
        assert_eq!(zfs.get_group_quota(0, TXG).unwrap(), 32768);
        // The used sum is derivable from the durable records (uid 0 / gid 0).
        assert_eq!(zfs.user_used(0, TXG).unwrap(), 4096);
        assert_eq!(zfs.group_used(0, TXG).unwrap(), 4096);
    }

    // -- P1.8 quota enforcement (C `zfs_id_overblockquota` → EDQUOT) -------

    #[test]
    fn write_rejected_once_user_quota_reached() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
        zfs.set_user_quota(1000, 4096, TXG).unwrap();
        // used (0) < quota: the write that reaches the quota is allowed (C
        // checks `used >= quota` before each chunk; the crossing chunk passes).
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        // used (4096) >= quota (4096): the next write is rejected (EDQUOT).
        assert_eq!(
            zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
            Error::QuotaExceeded
        );
        // The rejected write changed nothing.
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
        // A different owner (uid 5000, no quota) can still write.
        let g = zfs.create(root, b"g", TXG, 100, 5000, 2000, 0o644).unwrap();
        zfs.write(g, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    }

    #[test]
    fn write_rejected_once_group_quota_reached() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
        zfs.set_group_quota(2000, 4096, TXG).unwrap();
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        assert_eq!(
            zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
            Error::QuotaExceeded
        );
    }

    // -- P1.8 dataset quota (C `zfs set quota=` → ENOSPC) -----------------

    #[test]
    fn set_get_dataset_quota_roundtrip() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        // No quota at all: 0 (C "none").
        assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 0);
        zfs.set_dataset_quota(65536, TXG).unwrap();
        assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 65536);
        // Clearing reverts it to "none".
        zfs.set_dataset_quota(0, TXG).unwrap();
        assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 0);
    }

    #[test]
    fn dataset_quota_survives_crash_reopen() {
        let mem = fresh_mem();
        {
            let mut zfs = make_fs(mem.clone());
            zfs.set_dataset_quota(32768, TXG).unwrap();
            drop(zfs); // crash
        }
        let zfs = reopen(&mem);
        assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 32768);
    }

    #[test]
    fn write_rejected_when_dataset_quota_would_be_overshot() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.set_dataset_quota(4096, TXG).unwrap();
        // used (0) + 4096 <= 4096: the write that reaches the quota is allowed.
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        // used (4096) + 1 > 4096: the overshooting write is refused (ENOSPC).
        assert_eq!(
            zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
            Error::NoSpaceLeft
        );
        // The refused write changed nothing.
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
    }

    #[test]
    fn past_eof_write_grows_by_size_not_byte_count() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.set_dataset_quota(4096, TXG).unwrap();
        // One byte written at offset 4096 grows the file to 4097 — past the
        // budget — so it is refused even though only 1 byte is written (the
        // increment is the size growth, not the byte count).
        assert_eq!(
            zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
            Error::NoSpaceLeft
        );
        // The same write within a larger budget is allowed.
        zfs.set_dataset_quota(8192, TXG).unwrap();
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4097);
    }

    #[test]
    fn write_refused_when_dataset_quota_spans_files() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // Two files together exceed the 8192 budget — a *dataset* (not
        // owner) limit, so it catches b's write even though b has no owner quota.
        let a = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
        let b = zfs.create(root, b"b", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.set_dataset_quota(8192, TXG).unwrap();
        zfs.write(a, 0, &vec![0u8; 8192], TXG, 200).unwrap(); // used at quota
        assert_eq!(
            zfs.write(b, 0, &[0u8], TXG, 200).unwrap_err(),
            Error::NoSpaceLeft
        );
    }

    #[test]
    fn dataset_quota_clear_readmits_writes() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.set_dataset_quota(4096, TXG).unwrap();
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        assert_eq!(
            zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
            Error::NoSpaceLeft
        );
        // Clearing the dataset quota re-admits the write.
        zfs.set_dataset_quota(0, TXG).unwrap();
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap();
    }

    #[test]
    fn truncate_growth_refused_when_dataset_quota_would_be_overshot() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.set_dataset_quota(4096, TXG).unwrap();
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap(); // used at quota
                                                                 // A growth would overshoot the dataset budget: refused (ENOSPC).
        assert_eq!(
            zfs.truncate(zoid, 8192, TXG).unwrap_err(),
            Error::NoSpaceLeft
        );
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
        // A shrink is always allowed.
        zfs.truncate(zoid, 2048, TXG).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 2048);
    }

    #[test]
    fn write_allowed_when_quota_absent_or_cleared() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
        // No quota at all: writes of any size are allowed.
        zfs.write(zoid, 0, &vec![0u8; 8192], TXG, 200).unwrap();
        // A quota set *above* the used sum is not hit.
        zfs.set_user_quota(1000, 16384, TXG).unwrap();
        zfs.write(zoid, 8192, &vec![0u8; 4096], TXG, 200).unwrap(); // used 12288 < 16384
                                                                    // Clearing the quota (0) re-admits writes past the old limit.
        zfs.set_user_quota(1000, 0, TXG).unwrap();
        zfs.write(zoid, 12288, &vec![0u8; 1024], TXG, 200).unwrap();
    }

    #[test]
    fn truncate_growth_rejected_when_owner_over_quota() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
        zfs.set_user_quota(1000, 4096, TXG).unwrap();
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap(); // used at quota
                                                                 // Growth would push used past the quota: rejected (EDQUOT).
        assert_eq!(
            zfs.truncate(zoid, 8192, TXG).unwrap_err(),
            Error::QuotaExceeded
        );
        // The size is unchanged, and shrinking is always allowed.
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
        zfs.truncate(zoid, 2048, TXG).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 2048);
    }

    #[test]
    fn setattr_chown_rejected_when_new_owner_over_quota() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // uid 5000 is at its quota (used 4096 >= limit 4096).
        let owned = zfs
            .create(root, b"owned", TXG, 100, 5000, 3000, 0o644)
            .unwrap();
        zfs.write(owned, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        zfs.set_user_quota(5000, 4096, TXG).unwrap();
        // A file of an under-quota owner (uid 1000, no quota)...
        let victim = zfs
            .create(root, b"victim", TXG, 100, 1000, 3000, 0o644)
            .unwrap();
        // ...chowned to the over-quota uid is rejected (C `zfs_setattr` → EDQUOT).
        let err = zfs.setattr(victim, ZFS_SET_UID, 0, 5000, 3000, 0, 0, 0, TXG, 200);
        assert_eq!(err.unwrap_err(), Error::QuotaExceeded);
        // The owner is unchanged.
        assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 1000);
        // Chown to an under-quota owner is fine.
        zfs.setattr(victim, ZFS_SET_UID, 0, 100, 3000, 0, 0, 0, TXG, 200)
            .unwrap();
        assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 100);
    }

    // -- P1.7 D10 slice 4: object counters (`objused` / `objquota`) ---------

    #[test]
    fn objquota_set_get_roundtrip_preserves_sibling_fields() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        // Byte limits first, so an objquota set must preserve them...
        zfs.set_user_quota(1000, 4096, TXG).unwrap();
        zfs.set_group_quota(1000, 8192, TXG).unwrap();
        zfs.set_user_objquota(1000, 3, TXG).unwrap();
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
        assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
        assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 3);
        // ...and a group objquota for the same id coexists (no collision).
        zfs.set_group_objquota(1000, 7, TXG).unwrap();
        assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
        assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 3);
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
        assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
        // Clearing (0) re-reads as "none", leaving the siblings intact.
        zfs.set_user_objquota(1000, 0, TXG).unwrap();
        assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 0);
        assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
        // All of it survives a crash/reopen (durable in the shared table).
        drop(zfs);
        let zfs = reopen(&mem);
        assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
        assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
        assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 0);
        assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
    }

    #[test]
    fn user_and_group_objused_count_live_znodes() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // uid 777 owns two files; gid 888 owns one of them plus a directory.
        zfs.create(root, b"a", TXG, 100, 777, 888, 0o644).unwrap();
        let b = zfs.create(root, b"b", TXG, 100, 777, 999, 0o644).unwrap();
        zfs.mkdir(root, b"d", TXG, 100, 999, 888, 0o755).unwrap();
        assert_eq!(zfs.user_objused(777, TXG).unwrap(), 2);
        assert_eq!(zfs.group_objused(888, TXG).unwrap(), 2); // a + d
        assert_eq!(zfs.user_objused(4321, TXG).unwrap(), 0);
        // A freed zoid becomes a hole and drops out of the count (C counts
        // live objects only).
        zfs.unlink(root, b"a", TXG).unwrap();
        assert_eq!(zfs.user_objused(777, TXG).unwrap(), 1);
        assert_eq!(zfs.group_objused(888, TXG).unwrap(), 1);
        // The quota table object is not a znode (never counted, uid 0 / gid 0).
        zfs.set_user_quota(777, 4096, TXG).unwrap();
        zfs.set_user_objquota(777, 5, TXG).unwrap();
        assert_eq!(zfs.user_objused(777, TXG).unwrap(), 1);
        // The bytes sum and the object count come from the same walk.
        zfs.write(b, 0, &vec![0u8; 8192], TXG, 200).unwrap();
        assert_eq!(zfs.user_used(777, TXG).unwrap(), 8192);
    }

    #[test]
    fn setattr_chown_rejected_when_new_owner_over_objquota() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // uid 5000 owns two live znodes — at its object quota of 2.
        zfs.create(root, b"f1", TXG, 100, 5000, 3000, 0o644)
            .unwrap();
        zfs.create(root, b"f2", TXG, 100, 5000, 3000, 0o644)
            .unwrap();
        zfs.set_user_objquota(5000, 2, TXG).unwrap();
        // A file of an under-object-quota owner (uid 1000, no objquota)...
        let victim = zfs
            .create(root, b"victim", TXG, 100, 1000, 3000, 0o644)
            .unwrap();
        // ...chowned to the over-objquota uid is rejected (C `zfs_setattr`
        // → `zfs_id_overquota` (byte || obj) → EDQUOT).
        let err = zfs.setattr(victim, ZFS_SET_UID, 0, 5000, 3000, 0, 0, 0, TXG, 200);
        assert_eq!(err.unwrap_err(), Error::QuotaExceeded);
        assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 1000);
        // Chown to an under-object-quota owner is fine.
        zfs.setattr(victim, ZFS_SET_UID, 0, 100, 3000, 0, 0, 0, TXG, 200)
            .unwrap();
        assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 100);
    }

    #[test]
    fn write_and_create_not_gated_by_objquota_c_parity() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        // uid 1000 already owns one live znode (f) — at its object quota of 1.
        let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
        zfs.set_user_objquota(1000, 1, TXG).unwrap();
        // C checks only byte quotas in the write loop (`zfs_id_overblockquota`)
        // and no quota kind at all in `zfs_create` / `zfs_mkdir`: writes and
        // further creates stay allowed past the object quota (documented MVP
        // parity with C, whose objquota bites only on ownership/ACL changes).
        zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        let g = zfs.create(root, b"g", TXG, 100, 1000, 2000, 0o644).unwrap();
        zfs.write(g, 0, &vec![0u8; 4096], TXG, 200).unwrap();
        assert_eq!(zfs.user_objused(1000, TXG).unwrap(), 2); // over, and fine
    }

    /// A record whose `lrc_reclen` is valid against the 32-byte common header
    /// but below its type's on-disk size (a torn log write, a bit-flip) must
    /// be reported as a replay error — not panic. Before the guard in
    /// `ZfsReplay::apply`, each branch parsed the short record through
    /// `pod_from_bytes` (an `assert!(len >= size_of::<T>())`) and sliced it
    /// for the trailing name(s) (`&lr[prefix..]`); both panicked on a short
    /// record — a kernel oops on a storage path. The guard now turns each into
    /// the tolerated `Error::Io` (the C `zil_replay_error` path: the walk
    /// records the EIO and stops the replay, the open succeeds).
    #[test]
    fn corrupt_short_record_is_error_not_panic() {
        let mem = fresh_mem();
        let zfs = make_fs(mem);
        let shared = zfs.inner.shared.as_ref();
        // `Lr::SIZE` (32) <= len < the per-type size: the replay walk admits
        // such a record (it only bounds-checks against the common header), so
        // it reaches `apply` — where the pre-fix parse/name-slice would panic.
        let short = vec![0u8; Lr::SIZE + 4]; // 36 bytes: > header (32), < every record type
        for (txtype, type_size) in [
            (TX_CREATE, LrCreate::SIZE),
            (TX_REMOVE, LrRemove::SIZE),
            (TX_RENAME, LrRename::SIZE),
            (TX_SETATTR, LrSetattr::SIZE),
        ] {
            assert!(
                short.len() < type_size,
                "test precondition: the short record must be below the type size"
            );
            // Must be a tolerated error, never a panic.
            let res = ZfsReplay::apply(shared, txtype, &short, None);
            assert!(matches!(res, Err(Error::Io)), "txtype {txtype}");
        }
    }

    #[test]
    fn create_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs
            .create(root, b"crashfile", TXG, 100, 0, 0, 0o644)
            .unwrap();
        let data = vec![0xABu8; 1024];
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        // "crash": drop the dataset; the device survives.
        drop(zfs);
        // Reopen (crash-replays the ZIL, idempotently).
        let zfs2 = reopen(&mem);
        assert_eq!(zfs2.lookup(root, b"crashfile", TXG).unwrap(), zoid);
        let got = zfs2.read(zoid, 0, 1024, TXG).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn mkdir_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let dir = zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
        // "crash": drop the dataset; the device survives.
        drop(zfs);
        // Reopen (crash-replays the ZIL, idempotently).
        let zfs2 = reopen(&mem);
        assert_eq!(zfs2.lookup(root, b"sub", TXG).unwrap(), dir);
        let st = zfs2.getattr(dir, TXG).unwrap();
        assert_eq!(st.st_mode & S_IFMT, S_IFDIR);
    }

    #[test]
    fn unlink_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"victim", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.unlink(root, b"victim", TXG).unwrap();
        drop(zfs);
        let zfs2 = reopen(&mem);
        // The name is gone and the zoid is no longer resolvable.
        assert!(zfs2.lookup(root, b"victim", TXG).is_err());
        assert!(zfs2.getattr(zoid, TXG).is_err());
    }

    #[test]
    fn rename_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let dir = zfs.mkdir(root, b"rd", TXG, 100, 0, 0, 0o755).unwrap();
        let zoid = zfs.create(dir, b"old", TXG, 100, 0, 0, 0o644).unwrap();
        let data = vec![0xC3u8; 512];
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        zfs.rename(dir, b"old", dir, b"new", TXG).unwrap();
        drop(zfs);
        let zfs2 = reopen(&mem);
        let dir2 = zfs2.lookup(root, b"rd", TXG).unwrap();
        // The new name resolves to the same zoid; the old name is gone.
        assert_eq!(zfs2.lookup(dir2, b"new", TXG).unwrap(), zoid);
        assert!(zfs2.lookup(dir2, b"old", TXG).is_err());
        let got = zfs2.read(zoid, 0, 512, TXG).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn truncate_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"trunc", TXG, 100, 0, 0, 0o644).unwrap();
        let data = vec![0x5Au8; 4096];
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        // Shrink to 1024; the retained prefix must survive the replay.
        zfs.truncate(zoid, 1024, TXG).unwrap();
        drop(zfs);
        let zfs2 = reopen(&mem);
        let st = zfs2.getattr(zoid, TXG).unwrap();
        assert_eq!(st.st_size, 1024);
        let got = zfs2.read(zoid, 0, 1024, TXG).unwrap();
        assert_eq!(got.len(), 1024);
        assert!(got.iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn setattr_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"mode", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.setattr(zoid, ZFS_SET_MODE, 0o600, 0, 0, 0, 0, 0, TXG, 200)
            .unwrap();
        drop(zfs);
        let zfs2 = reopen(&mem);
        let st = zfs2.getattr(zoid, TXG).unwrap();
        assert_eq!(st.st_mode & 0o777, 0o600);
    }

    #[test]
    fn already_exists_is_rejected() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        zfs.create(root, b"x", TXG, 100, 0, 0, 0o644).unwrap();
        assert!(matches!(
            zfs.create(root, b"x", TXG, 100, 0, 0, 0o644),
            Err(Error::AlreadyExists)
        ));
    }

    #[test]
    fn unlink_refuses_a_directory() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        zfs.mkdir(root, b"d", TXG, 100, 0, 0, 0o755).unwrap();
        assert!(matches!(
            zfs.unlink(root, b"d", TXG),
            Err(Error::NotPermitted)
        ));
    }

    #[test]
    fn rmdir_refuses_nonempty() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let d = zfs.mkdir(root, b"full", TXG, 100, 0, 0, 0o755).unwrap();
        zfs.create(d, b"kid", TXG, 100, 0, 0, 0o644).unwrap();
        assert!(matches!(
            zfs.rmdir(root, b"full", TXG),
            Err(Error::NotEmpty)
        ));
    }

    #[test]
    fn read_on_directory_is_eisdir() {
        let mem = fresh_mem();
        let zfs = make_fs(mem.clone());
        assert!(matches!(
            zfs.read(ZFS_ROOT_OBJECT, 0, 4, TXG),
            Err(Error::IsADirectory)
        ));
    }

    #[test]
    fn link_creates_a_second_name_for_the_same_object() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
        let data: Vec<u8> = (0..2048u16).map(|i| (i % 251) as u8).collect();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        // Both names resolve to the same zoid.
        zfs.link(root, b"src", root, b"dst", TXG).unwrap();
        assert_eq!(zfs.lookup(root, b"src", TXG).unwrap(), zoid);
        assert_eq!(zfs.lookup(root, b"dst", TXG).unwrap(), zoid);
        // The data is shared: reading either name returns the same bytes.
        let via_src = zfs.read(zoid, 0, 2048, TXG).unwrap();
        assert_eq!(via_src, data);
        let st = zfs.getattr(zoid, TXG).unwrap();
        assert_eq!(st.st_nlink, 2);
        // Both entries are visible in the directory.
        let entries = zfs.readdir(root, TXG).unwrap();
        assert!(entries.iter().any(|(n, z)| n == "src" && *z == zoid));
        assert!(entries.iter().any(|(n, z)| n == "dst" && *z == zoid));
    }

    #[test]
    fn link_unlink_first_name_keeps_the_second() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
        let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        zfs.link(root, b"a", root, b"b", TXG).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 2);
        // Unlink one name: the object survives under the other name.
        zfs.unlink(root, b"a", TXG).unwrap();
        assert!(matches!(zfs.lookup(root, b"a", TXG), Err(Error::NotFound)));
        assert_eq!(zfs.lookup(root, b"b", TXG).unwrap(), zoid);
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 1);
        // The data is still intact through the surviving name.
        assert_eq!(zfs.read(zoid, 0, 1024, TXG).unwrap(), data);
    }

    #[test]
    fn link_then_unlink_both_frees_the_object() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
        let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        zfs.link(root, b"a", root, b"b", TXG).unwrap();
        // First unlink drops the count to 1 (not freed yet).
        zfs.unlink(root, b"a", TXG).unwrap();
        assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 1);
        // Second unlink is the last link: the object is freed.
        zfs.unlink(root, b"b", TXG).unwrap();
        // The record is gone (a freed zoid is a hole).
        assert!(matches!(zfs.getattr(zoid, TXG), Err(Error::NotFound)));
        assert!(zfs.readdir(root, TXG).unwrap().is_empty());
    }

    #[test]
    fn link_refuses_a_directory() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        zfs.mkdir(root, b"d", TXG, 100, 0, 0, 0o755).unwrap();
        assert!(matches!(
            zfs.link(root, b"d", root, b"dlink", TXG),
            Err(Error::NotPermitted)
        ));
    }

    #[test]
    fn link_refuses_an_existing_target() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.create(root, b"dst", TXG, 100, 0, 0, 0o644).unwrap();
        assert!(matches!(
            zfs.link(root, b"src", root, b"dst", TXG),
            Err(Error::AlreadyExists)
        ));
        let _ = zoid;
    }

    #[test]
    fn link_then_crash_reopen_effect_holds() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs
            .create(root, b"crashsrc", TXG, 100, 0, 0, 0o644)
            .unwrap();
        let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        zfs.link(root, b"crashsrc", root, b"crashdst", TXG).unwrap();
        // "crash": drop the dataset; the device survives.
        drop(zfs);
        // Reopen (crash-replays the ZIL, idempotently).
        let zfs2 = reopen(&mem);
        assert_eq!(zfs2.lookup(root, b"crashsrc", TXG).unwrap(), zoid);
        assert_eq!(zfs2.lookup(root, b"crashdst", TXG).unwrap(), zoid);
        assert_eq!(zfs2.getattr(zoid, TXG).unwrap().st_nlink, 2);
        assert_eq!(zfs2.read(zoid, 0, 1024, TXG).unwrap(), data);
    }

    #[test]
    fn link_writes_to_the_shared_object_through_either_name() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.write(zoid, 0, &vec![0x11u8; 1024], TXG, 200).unwrap();
        zfs.link(root, b"src", root, b"dst", TXG).unwrap();
        // Overwrite through the second name; the first sees the change.
        zfs.write(zoid, 0, &vec![0x22u8; 1024], TXG, 300).unwrap();
        assert_eq!(zfs.read(zoid, 0, 1024, TXG).unwrap(), vec![0x22u8; 1024]);
    }

    // -- send (K6-10) ------------------------------------------------------

    use oxidefs_core::cabi::{DMU_BACKUP_FEATURE_RESUMING, DMU_OST_ZFS};
    use oxidefs_kernel::fdio::MemFdIo;

    use crate::dmu::sendrecv::recv_full;
    use crate::dmu::sendrecv::stream::StreamReader;
    use crate::resume::ResumeToken;

    const SEND_FD: u64 = 7;

    /// Capture a `zfs send` stream of `zfs` over an in-memory pipe (the C
    /// send-to-fd path, stood in by [`MemFdIo`]).
    fn capture_send(zfs: &Zfs, begin: &SendBegin) -> Vec<u8> {
        let io = MemFdIo::new();
        io.register(SEND_FD, Vec::new());
        let mut w = StreamWriter::new(io, SEND_FD);
        zfs.send(TXG, &mut w, begin).expect("Zfs::send");
        let io = w.into_inner();
        io.written(SEND_FD)
    }

    /// Receive `bytes` into a fresh device (C `zfs receive` into a new
    /// dataset: a new objset, not an existing `Zfs`) and mount the result as
    /// a `Zfs` (validating the ZIL-replay-on-mount path of a received
    /// dataset).
    fn receive_and_mount(bytes: &[u8], resumable: bool) -> (Zfs, Option<ResumeToken>) {
        let mem = fresh_mem();
        let exec = MockExecutor::with_memory(mem.clone());
        let arc = ArcCache::new(64 << 20);
        let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("create");
        let io = MemFdIo::new();
        io.register(SEND_FD, bytes.to_vec());
        let mut r = StreamReader::new(io, SEND_FD);
        let state = recv_full(&mut os, &arc, TXG, &exec, &mut r, resumable).expect("recv_full");
        drop(os);
        (Zfs::mount(arc, exec, TXG).expect("mount"), state)
    }

    #[test]
    fn send_roundtrip_mounts_and_reads_back() {
        let mem = fresh_mem();
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
        let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
        let data: Vec<u8> = (0..10_000usize).map(|i| (i % 251) as u8).collect();
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        zfs.fsync(zoid, TXG).unwrap();

        // The send precondition (C `zfs send` → `zfs_sync`): a ZIL-clean
        // dataset. The real flow mounts first — and [`Zfs::mount`] cleans the
        // ZIL — so remount to drop the in-flight log before sending. (The ZIL
        // log blocks live in pool space and are *not* part of the stream, so
        // a dirty ZIL would leave a dangling `zh_log` after receive.)
        drop(zfs);
        let zfs = reopen(&mem);

        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            toguid: 0xDEAD,
            creation_time: 100,
            toname: "tank/data".to_string(),
            ..Default::default()
        };
        let bytes = capture_send(&zfs, &begin);
        assert!(!bytes.is_empty());

        // The received dataset mounts as a valid ZPL dataset with the same
        // contents.
        let (recv, state) = receive_and_mount(&bytes, false);
        assert!(state.is_none());
        assert_eq!(recv.lookup(root, b"a", TXG).unwrap(), zoid);
        assert_eq!(recv.read(zoid, 0, 10_000, TXG).unwrap(), data);
        let entries = recv.readdir(root, TXG).unwrap();
        assert!(entries.iter().any(|(n, _)| n == "a"));
        assert!(entries.iter().any(|(n, _)| n == "sub"));
    }

    #[test]
    fn send_resumable_stream_yields_a_resume_state() {
        let mem = fresh_mem();
        let zfs = make_fs(mem.clone());
        // A **fresh** send: no `DMU_BACKUP_FEATURE_RESUMING` (C sets that only
        // on a `zfs send -t` resume). Trackability comes from the `receive -s`
        // intent, not the stream (C `dmu_recv_begin_sync`, gated on
        // `drc_resumable` alone).
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            toname: "tank/data".to_string(),
            ..Default::default()
        };
        let bytes = capture_send(&zfs, &begin);
        // The resumable intent on a fresh stream seeds the state.
        let (_recv, state) = receive_and_mount(&bytes, true);
        assert!(state.is_some());
        // …but the same fresh stream without the intent yields none.
        let (_recv, state) = receive_and_mount(&bytes, false);
        assert!(state.is_none());
    }

    #[test]
    fn send_resuming_stream_is_not_reseeded() {
        let mem = fresh_mem();
        let zfs = make_fs(mem.clone());
        // A `zfs send -t` resume: the RESUMING bit + the resume position.
        // C `dmu_recv_resume_begin_sync` uses the dataset's *saved* state — it
        // does **not** re-seed — so the driver yields `None` here (a fresh
        // target has no saved state).
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: DMU_BACKUP_FEATURE_RESUMING,
            resume_object: ZFS_ROOT_OBJECT,
            resume_offset: 0,
            toname: "tank/data".to_string(),
            ..Default::default()
        };
        let bytes = capture_send(&zfs, &begin);
        let (_recv, state) = receive_and_mount(&bytes, true);
        assert!(state.is_none(), "a resume stream is not re-seeded");
    }

    // -- K5 D3.3: the ZPL data-plane's [`SpaceSink`] reports --------------

    /// A test double: records every `diduse_space` / `unduse_space` report
    /// so the ZPL write / unlink charge points can be asserted against.
    #[derive(Clone)]
    struct RecordingSink {
        diduse: KArc<Mutex<Vec<u64>>>,
        unduse: KArc<Mutex<Vec<u64>>>,
    }

    impl SpaceSink for RecordingSink {
        fn diduse_space(&self, bytes: u64) {
            self.diduse.lock().push(bytes);
        }
        fn unduse_space(&self, bytes: u64) {
            self.unduse.lock().push(bytes);
        }
    }

    #[test]
    fn write_charges_the_space_sink_and_unlink_releases() {
        let mem = fresh_mem();
        let sink = RecordingSink {
            diduse: KArc::new(Mutex::new(Vec::new())),
            unduse: KArc::new(Mutex::new(Vec::new())),
        };
        let recording = sink.clone();
        let mut zfs =
            make_fs(mem.clone()).with_space_sink(space_sink_from_concrete(KArc::new(sink)));

        // A plain `create` lays down a dnode but no data block — it charges
        // nothing (only `write_data` / `free_zoid` report).
        let zoid = zfs
            .create(ZFS_ROOT_OBJECT, b"n", TXG, 100, 0, 0, 0o644)
            .unwrap();
        assert!(
            recording.diduse.lock().is_empty(),
            "create charges no data space"
        );
        assert!(recording.unduse.lock().is_empty());

        // One 4 KiB write → one 4 KiB block slot born → one 4096 report.
        let data = [7u8; 4096];
        zfs.write(zoid, 0, &data, TXG, 200).unwrap();
        assert_eq!(recording.diduse.lock().as_slice(), [4096u64]);
        assert!(recording.unduse.lock().is_empty());

        // An in-place rewrite of the same slot is not a new hole — it
        // charges nothing (the space is already accounted).
        zfs.write(zoid, 0, &[8u8; 4096], TXG, 300).unwrap();
        assert_eq!(
            recording.diduse.lock().as_slice(),
            [4096u64],
            "a rewrite charges nothing"
        );

        // Unlink frees the data block (the dnode overhead is excluded) —
        // one 4096 release.
        zfs.unlink(ZFS_ROOT_OBJECT, b"n", TXG).unwrap();
        assert_eq!(
            recording.unduse.lock().as_slice(),
            [4096u64],
            "unlink releases the data block"
        );
    }
}
