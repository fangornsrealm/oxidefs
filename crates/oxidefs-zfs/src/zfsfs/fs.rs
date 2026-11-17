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
// `String` / `ToString` are re-imported for the submodules (via `use super::*`);
// the facade itself does not name them, so allow the liveness lint here.
#[allow(unused_imports)]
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
    Fuid, QuotaRecord, ZfsHeader, ZnodePhys, ZnodeRecord, Zstat, S_IFDIR, S_IFMT, S_IFREG,
    ZFS_DATASET_BLOCKSIZE, ZFS_FIRST_ZOID, ZFS_HEADER_MAGIC, ZFS_HEADER_OBJECT, ZFS_ROOT_OBJECT,
    ZFS_SET_ATIME, ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_MTIME, ZFS_SET_SIZE, ZFS_SET_UID,
    ZFS_ZAP_SALT, ZFS_ZNODE_OBJECT,
};
// `ZstatFs` is re-imported for `vfs.rs::statfs`; the facade does not name it.
#[allow(unused_imports)]
use super::abi::ZstatFs;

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
    /// The read-recovery hook must pass through the erasure (an in-pool
    /// dataset's executor is `DslExecutor { RaidzExecutor }`; erasing it here
    /// without this delegation drops the RAID-Z `combrec` recovery the
    /// `Zfs` data plane drives).
    fn recover_read(
        &self,
        zio: &Zio,
        verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        self.inner.recover_read(zio, verify)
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
    // Read by `vfs.rs::statfs` (a sibling module); rustc's liveness does not
    // credit the cross-sibling read, so allow the lint.
    #[allow(dead_code)]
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
    /// The dataset's newest snapshot's creation txg (K5 I1): the COW birth
    /// gate — a non-hole block with `birth <=` this slot is shared with a
    /// snapshot, so an overwrite COWs to a fresh block (`write_data`) and a
    /// free of the object keeps it (`free_zoid`). `None` (→ the gate's
    /// [`Txg::INITIAL`]) when the head has no snapshot: then every block is
    /// owned by the head and rewrites / frees are unconditional. Set at mount
    /// time by the engine (mirroring [`Self::with_space_sink`]) — the value
    /// is the DSL snapshot record's `ds_creation_txg`, not the data plane's
    /// counter.
    snap_txg: Option<Txg>,
    /// The clone's data-object map (K5 I2): the `(zoid, clone data-object id)`
    /// pairs for this namespace's data objects. Empty for a head (identity:
    /// a zoid's data object is object `zoid` itself); populated for a clone
    /// (its data objects are `sync_clone`d from the snapshot's, so the clone
    /// reads / writes its own objects, not the head's). The reserved objects
    /// (1–4: the znode table, root ZAP, header, FUID) are shared with the
    /// head and are never in this map.
    data_map: alloc::vec::Vec<(u64, u64)>,
    /// Whether this namespace is a clone (K5 I2): its metadata (the znode
    /// table, the root ZAP) is **shared** with the head, so a `free_zoid`
    /// frees only the clone's own data object, not the shared znode record
    /// (a head owns its record and zeroes it on free, as before).
    is_clone: bool,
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

impl Inner {
    /// The physical data-object id for zoid `zoid` (K5 I2): this namespace's
    /// `data_map` entry if present, else `zoid` itself (the head's identity).
    /// The reserved objects (1–4) are shared with the head and never mapped, so
    /// they fall through to identity. A clone's data objects were `sync_clone`
    ///d from the snapshot's, so a clone reads / writes its own object id for a
    /// mapped zoid — the head keeps reading / writing its own.
    #[must_use]
    pub(crate) fn data_obj(&self, zoid: u64) -> u64 {
        self.data_map
            .iter()
            .find(|(z, _)| *z == zoid)
            .map(|(_, o)| *o)
            .unwrap_or(zoid)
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

// ─────────────────────────────────────────────────────────────────────
// Txg slots (K5 I0-A) — the dataset's own advancing txg counter
// ─────────────────────────────────────────────────────────────────────

impl Zfs {
    /// Consume the dataset's next txg slot (K5 I0-A): the current counter
    /// value is assigned to the caller's operation, then the counter advances
    /// past it ("assign current, then +1"). Returns the slot (a [`Txg`]) the
    /// operation's blocks are stamped with — the COW birth gate keys on these
    /// slots (a block born at a slot ≤ a snapshot's slot is shared, > it is
    /// unique), so a `write` stamps its blocks with the slot and a snapshot
    /// stamps its `ds_creation_txg` with its slot.
    ///
    /// The counter is the standalone zfsfs path's own (its blocks are not
    /// birthed by the SPA `TxgManager`); the caller-supplied `txg` is no
    /// longer the source of truth for block birth on that path.
    fn next_txg_slot(&mut self) -> Txg {
        let c = &mut self.inner;
        let slot = c.header.next_txg.max(Txg::MINIMUM.to_u64());
        c.header.next_txg = slot.wrapping_add(1);
        Txg::from_u64(slot)
    }

    /// Consume the dataset's next txg slot for a **snapshot** (K5 I0-A): the
    /// snapshot's `ds_creation_txg` is this slot, and the counter advances
    /// past it (so a block written after the snapshot is born at a strictly
    /// later slot and classifies unique against the gate). The slot is the
    /// caller's (the engine stamps it into the DSL snapshot record's
    /// `ds_creation_txg`); the counter advance is persisted (the header is
    /// durable truth), so it survives a reopen.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — a C-layout dataset (no zfsfs header object,
    ///   whose blocks the SPA `TxgManager` births);
    /// - the mapped ZIO error on the header persist failure.
    pub fn snapshot_txg(&mut self) -> OxideResult<Txg> {
        self.inner.layout.require_zfsfs_layout()?;
        let slot = self.next_txg_slot();
        self.persist_header_and_sb(slot)?;
        Ok(slot)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Area modules (split out of this file, 2026-10)
// ─────────────────────────────────────────────────────────────────────

mod clone;
mod data;
mod dir;
mod itx;
mod mount;
mod quota;
mod records;
mod replay;
mod sendrecv;
mod superblock;
mod sync;
mod vfs;

// Re-export the public API at its historical path (`zfsfs::fs::read_superblock`).
pub use superblock::read_superblock;

// The submodules (and the `tests` module) see each other's helpers through the
// `use super::*` chain. `data` / `dir` / `itx` are driven only by *sibling*
// modules (the VFS ops in `vfs.rs`), so the facade itself never names them —
// allow the unused-import lint on those globs. Their items carry
// `#![allow(dead_code)]` in their own modules for the same cross-sibling reason.
#[allow(unused_imports)]
use clone::*;
#[allow(unused_imports)]
use data::*;
#[allow(unused_imports)]
use dir::*;
#[allow(unused_imports)]
use itx::*;
use records::*;
use replay::*;
use superblock::*;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests;
