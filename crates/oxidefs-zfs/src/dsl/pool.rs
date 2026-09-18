//! # Layer 7 — DSL pool (C `dsl_pool_t`, `module/zfs/dsl_pool.c`)
//!
//! The pool's dataset layer (per `PLAN_LAYER_07_dsl.md` §4): the dataset
//! registry (C `dp_map`), the name map (C `dp_names` — a name ZAP in MOS),
//! the MOS (C `dp_mos` — objset [`MOS_OBJSET_ID`] of the [`DmuSuperblock`]),
//! the sync engine (C `dsl_sync_task` / `dsl_early_sync_task` /
//! `dsl_pool_sync`, over the type-erased [`SyncJob`] queues), the space
//! accounting (C `dsl_pool_space_*` / `dsl_dataset_willuse_space`), dataset
//! create / destroy (C `dsl_dataset_create` / `dsl_dataset_destroy`), the
//! inconsistent-dataset sweep (C `dsl_destroy_inconsistent`), and the GUID
//! counter (C `dp_guid`).
//!
//! ## The layout (MVP)
//!
//! One pool = one objset (the MOS, objset id [`MOS_OBJSET_ID`], 4096-byte
//! blocks) inside a [`DmuSuperblock`]:
//!
//! - **object 1** — the name ZAP (C `dp_names`): full dataset name → dsobj,
//!   plus the `free_bpobj` parity entry (C `free_bpobj_t` placeholder);
//! - **object 2 and up** — one dataset each, whose block 0 is the 768-byte
//!   combined header ([`super::abi::DslDatasetHeader`]) + the length-prefixed
//!   extras ([`DslDataset::header_bytes`] / [`DslDataset::from_block`]).
//!
//! The dataset name is **not** in block 0 (C keeps it in the pool's name
//! map) — it comes back from the name ZAP on reopen.
//!
//! Because [`Zap`] and [`Objset`] own their objset by value, every MOS
//! operation is a small open→use→close dance around [`Self::sb`] (the single
//! source of truth): open from a clone, act, and hand back the refreshed
//! superblock through [`Zap::close`] / [`Objset::close`].
//!
//! ## C → Rust
//!
//! | C | Rust |
//! |---|------|
//! | `dsl_pool_t` (dsl_pool.h) | [`DslPool`] |
//! | `dp_map` | `datasets` |
//! | `dp_names` (ZAP) | the name ZAP, MOS object 1 |
//! | `dp_mos` | objset [`MOS_OBJSET_ID`] |
//! | `dsl_pool_create` / `dsl_pool_open` / `dsl_pool_close` | [`DslPool::create`] / [`DslPool::open`] / [`DslPool::close`] |
//! | `dsl_dataset_create` (dsl_dataset.c:279) | [`DslPool::create_dataset`] |
//! | `dsl_dataset_destroy` (dsl_dataset.c:647) | [`DslPool::destroy_dataset`] |
//! | `dsl_destroy_inconsistent` (dsl_pool.c) | [`DslPool::destroy_inconsistent`] |
//! | `dsl_sync_task` / `dsl_early_sync_task` (+ `_nowait`) | [`DslPool::sync_task`] / [`DslPool::early_sync_task`] (`wait` picks the path) |
//! | `dsl_pool_sync` (dsl_pool.c) | [`DslPool::sync`] |
//! | `dsl_pool_free_space` / `dsl_pool_space_available` | [`DslPool::free_space`] / [`DslPool::space_available`] |
//! | `dsl_dataset_willuse_space` / `_diduse_space` / `dsl_pool_undirty_space` | [`DslPool::willuse_space`] / [`DslPool::diduse_space`] / [`DslPool::undirty_space`] |
//! | `dsl_pool_next_guid` | [`DslPool::next_guid`] |
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the maps and the names, `core` otherwise.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};

use crate::arc::ArcCache;
use crate::chksum::ZioChecksum;
use crate::compress::ZioCompress;
use crate::dmu::dnode::{ot, zio_err, SPA_MAXBLOCKSIZE};
use crate::dmu::objset::Objset;
use crate::dmu::phys::{
    blkptr_raw_to_bytes, DnodePhys, ObjsetPhys, DNODE_MIN_SIZE, DN_MAX_NBLKPTR, OBJSET_PHYS_SIZE_V3,
};
use crate::dmu::space::{DmuSuperblock, DATA_START, MIN_BLKSIZE, SUPERBLOCK_OFFSET};
use crate::io::api::zio_read_phys;
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, Dva};
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::{Zio, ZioExecutor};
use crate::zap::abi::MzapHeader;
use crate::zap::core::{Zap, ZapIo};

use super::abi::DS_FLAG_INCONSISTENT;
use super::dataset::DslDataset;
use super::prop::DslPropValue;
use super::synctask::SyncJob;
use super::userhold::{busy_message, user_hold_check};

// ─────────────────────────────────────────────────────────────────────
// Layout constants
// ─────────────────────────────────────────────────────────────────────

/// The MOS objset id (C `dp_mos` — the pool's metadata objset, id 1).
pub const MOS_OBJSET_ID: u64 = 1;
/// The name ZAP's object in MOS (C `dp_names`).
const NAME_ZAP_OBJ: u64 = 1;
/// The name ZAP's hash salt (non-zero; fixed so pools interoperate).
const NAME_ZAP_SALT: u64 = 0x603d95c6a909b2e5;
/// The MOS block size (C `SPA_OLD_MAXBLOCKSIZE`).
const MOS_BLOCKSIZE: u64 = 4096;
/// The volume data object's bonus length (C "ZVOL" SA layout: `volsize` +
/// `volblocksize`, 8 bytes each — the MVP's raw bonus, FINDINGS D2).
const ZVOL_BONUS_LEN: usize = 16;

/// The volume data object's bonus bytes: `{volsize, volblocksize}`, LE
/// (FINDINGS D2 — the C-parity payload without the `sa_handle_phys_t`
/// prefix this engine has no `sa` layout for).
fn zvol_bonus(volsize: u64, volblocksize: u64) -> [u8; ZVOL_BONUS_LEN] {
    let mut b = [0u8; ZVOL_BONUS_LEN];
    b[0..8].copy_from_slice(&volsize.to_le_bytes());
    b[8..16].copy_from_slice(&volblocksize.to_le_bytes());
    b
}
/// The superblock read window (the serialized body is self-terminating; the
/// tail is ignored on deserialize).
const SUPERBLOCK_READ_SIZE: u64 = 256 * 1024;

// ─────────────────────────────────────────────────────────────────────
// DslExecutor — the type-erased I/O backend
// ─────────────────────────────────────────────────────────────────────

/// A type-erased [`ZioExecutor`] (the [`crate::io::zio::BlockIoExecutor`]
/// pattern): wraps any executor so the pool's public surface and the queued
/// sync-task closures are non-generic.
pub struct DslExecutor {
    inner: Box<dyn ZioExecutor + Send + Sync>,
}

impl core::fmt::Debug for DslExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `Box<dyn ZioExecutor>` is not `Debug`; describe the wrapper by name.
        f.debug_struct("DslExecutor").finish_non_exhaustive()
    }
}

impl DslExecutor {
    /// Wrap any executor.
    #[must_use]
    pub fn new(executor: impl ZioExecutor + Send + Sync + 'static) -> Self {
        Self {
            inner: Box::new(executor),
        }
    }
}

impl ZioExecutor for DslExecutor {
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

// ─────────────────────────────────────────────────────────────────────
// DslPool
// ─────────────────────────────────────────────────────────────────────

/// One pool's dataset layer (C `dsl_pool_t`).
///
/// The superblock is the single source of durable truth; the `datasets` map
/// is its in-memory mirror (C `dp_map`). Every mutation that touches MOS is
/// durable on return (write-through, in the crash-consistent order the
/// DMU layer defines).
pub struct DslPool {
    /// The pool superblock (C: `dp_spa`'s durable state).
    sb: DmuSuperblock,
    /// The pool name (C `dp_name` — the root dataset's name).
    name: String,
    /// The root dataset's dsobj (C: the pool's root `dsl_dataset_t`).
    root_dsobj: u64,
    /// The datasets: `dsobj → dataset` (C `dp_map`).
    datasets: BTreeMap<u64, DslDataset>,
    /// The ARC (admission / read cache).
    arc: ArcCache,
    /// The (erased) I/O backend.
    exec: DslExecutor,
    /// Queued (nowait) sync tasks, FIFO (C `dp_sync_taskq`).
    sync_jobs: Vec<SyncJob>,
    /// Queued early sync tasks (C `dp_early_sync_taskq`) — run before the
    /// regular queue at sync.
    early_jobs: Vec<SyncJob>,
    /// Space dirtied since the last sync (C `dp_dirty_sync`).
    dirty_space: u64,
    /// The last txg that completed a sync (C `dsl_pool_sync` bookkeeping).
    last_sync_txg: Txg,
    /// The highest GUID handed out (C `dp_guid`; the root took 1).
    guid_counter: u64,
}

impl DslPool {
    // -- lifecycle (C `dsl_pool_create` / `_open` / `_close`) ------------

    /// Create a fresh pool (C `dsl_pool_create` + `dsl_dataset_create` for
    /// the root dataset): a MOS (objset 1, 4096-byte blocks), the name ZAP
    /// (MOS object 1) seeded with `free_bpobj` and the root name, and the
    /// root dataset (MOS object 2, block 0 = the combined header + extras).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed pool name;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the MOS.
    pub fn create(
        name: &str,
        vdev_size: u64,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
    ) -> OxideResult<Self> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let mut mos = Objset::create(vdev_size, MOS_BLOCKSIZE)?;

        // The name ZAP (C `dp_names`): MOS object 1, micro, registered below.
        let zap_obj = mos.next_object();
        let header = MzapHeader::micro(NAME_ZAP_SALT, 0).to_bytes();
        let mut zap_block0 = vec![0u8; MOS_BLOCKSIZE as usize];
        zap_block0[..header.len()].copy_from_slice(&header);
        mos.write(zap_obj, 0, zap_block0, txg, &arc, &exec)?;

        // The root dataset (C `dsl_dataset_create_sync_dd`): the next object.
        let root_dsobj = mos.next_object();
        let mut root = DslDataset::new(root_dsobj, name.to_string(), 0, txg, 1);
        root.props
            .set("mountpoint", DslPropValue::Str("/".to_string()))?;
        mos.write(root_dsobj, 0, root.header_bytes(), txg, &arc, &exec)?;

        let mut sb = mos.close();

        // Register the names (C `dsl_dataset_create_sync`'s name-map write).
        let io = ZapIo::new(txg, &arc, &exec);
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, zap_obj, &io)?;
        zap.update(b"free_bpobj", 1, &io)?;
        zap.add(name.as_bytes(), root_dsobj, &io)?;
        sb = zap.close();

        Ok(Self {
            sb,
            name: name.to_string(),
            root_dsobj,
            datasets: BTreeMap::from([(root_dsobj, root)]),
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            guid_counter: 1,
        })
    }

    /// Open an existing pool (C `dsl_pool_open`): read the superblock, walk
    /// the name ZAP (full name → dsobj), and rebuild each dataset from its
    /// block 0. A crashed create / destroy is swept on the way in (C
    /// `dsl_destroy_inconsistent`).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no dataset is named `name` (the wrong
    ///   pool for this device);
    /// - [`Error::Corrupt`] — a bad superblock, name ZAP, or dataset block;
    /// - the mapped ZIO error on a read failure.
    pub fn open(name: &str, arc: ArcCache, exec: DslExecutor, txg: Txg) -> OxideResult<Self> {
        if name.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut sb = read_superblock(&exec, txg)?;

        // The name map (C `dp_names`): full name → dsobj.
        let io = ZapIo::new(txg, &arc, &exec);
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(String, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            if attr.name == b"free_bpobj" {
                continue;
            }
            let dsname = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
            entries.push((dsname.to_string(), attr.value));
        }
        sb = zap.close();
        entries.sort(); // the cursor yields HCD order; normalize by name

        // Every dataset, from its block 0 (C `dsl_dataset_hold_obj`'s
        // restore half).
        let mut datasets = BTreeMap::new();
        let mut mos = Objset::open(sb.clone(), &arc, MOS_OBJSET_ID, txg, &exec)?;
        for (dsname, dsobj) in entries {
            let block = mos.read(dsobj, 0, txg, &arc, &exec)?;
            datasets.insert(dsobj, DslDataset::from_block(dsobj, dsname, &block)?);
        }
        sb = mos.close();

        let root_dsobj = datasets
            .values()
            .find(|d| d.name == name)
            .map(|d| d.dsobj)
            .ok_or(Error::PoolNotFound)?;
        let guid_counter = datasets.values().map(|d| d.ds.ds_guid).max().unwrap_or(1);

        let mut pool = Self {
            sb,
            name: name.to_string(),
            root_dsobj,
            datasets,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            guid_counter,
        };
        pool.destroy_inconsistent(txg)?;
        Ok(pool)
    }

    /// Close the pool (C `dsl_pool_close`), handing back the superblock.
    /// Every write is already durable (write-through), so this is a
    /// hand-off, not a flush.
    #[must_use]
    pub fn close(self) -> DmuSuperblock {
        self.sb
    }

    // -- accessors ---------------------------------------------------------

    /// The pool (root dataset) name (C `dp_name`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The root dataset's dsobj.
    #[must_use]
    pub const fn root_dsobj(&self) -> u64 {
        self.root_dsobj
    }

    /// All datasets: `dsobj → dataset` (C `dp_map`).
    #[must_use]
    pub fn datasets(&self) -> &BTreeMap<u64, DslDataset> {
        &self.datasets
    }

    /// The dataset `dsobj`, if any (C `dsl_dataset_hold_obj`'s lookup half).
    #[must_use]
    pub fn dataset(&self, dsobj: u64) -> Option<&DslDataset> {
        self.datasets.get(&dsobj)
    }

    /// Mutable access to `dsobj` (the sync-phase mutators ride on this).
    #[must_use]
    pub fn dataset_mut(&mut self, dsobj: u64) -> Option<&mut DslDataset> {
        self.datasets.get_mut(&dsobj)
    }

    /// The dataset by full name (C `dsl_dataset_name_search`).
    #[must_use]
    pub fn dataset_by_name(&self, name: &str) -> Option<&DslDataset> {
        self.datasets.values().find(|d| d.name == name)
    }

    // -- crate-internal accessors (the zvol layer's open→use→close) ------

    /// The pool superblock (crate-internal: the Layer 9 volume read/write
    /// path runs the same open→use→close dance over the pool's MOS).
    #[must_use]
    pub(crate) const fn sb(&self) -> &DmuSuperblock {
        &self.sb
    }

    /// The ARC (crate-internal, see [`Self::sb`]).
    #[must_use]
    pub(crate) const fn arc(&self) -> &ArcCache {
        &self.arc
    }

    /// The I/O backend (crate-internal, see [`Self::sb`]).
    #[must_use]
    pub(crate) const fn exec(&self) -> &DslExecutor {
        &self.exec
    }

    // -- the C-compatible MOS root (K8a, PLAN_K8 §2 Step 1) ---------------

    /// Assemble and write the C-compatible MOS root block (the C
    /// `dmu_objset_write_ready` + `spa_sync`'s `ub_rootbp`): a valid
    /// [`ObjsetPhys`] (`objset_phys_t`, 4096 B) whose `os_meta_dnode` is a
    /// valid [`DnodePhys`] (a `DMU_OT_DNODE` dnode) referencing the MOS
    /// dnode-array block (the dnode records of the MOS objects), and return
    /// the root [`BlkPtr`] (for `ub_rootbp`).
    ///
    /// The C oracle (a fresh `zpool create` pool, `zdb -ddd`) fixes the shape:
    /// the meta-dnode is type 10 (`DMU_OT_DNODE`), interior block shift 17
    /// (128 KiB), data block size 16 KiB (`dn_datablkszsec == 32`), and its
    /// top blkptr(s) reference the dnode-array (the per-object `dnode_phys_t`
    /// records, indexed by object id; object 0 itself lives in the
    /// `objset_phys_t`). K2 writes the root **uncompressed** (Fletcher4,
    /// `compress == off`) — C reads both compressed and uncompressed — so the
    /// raw bytes at the root are a decodable `objset_phys_t` (the live C pool
    /// happens to be LZ4 + edonr; that is not required for interop).
    ///
    /// Crash-consistent order (child before parent): the dnode-array block(s)
    /// are written before the `objset_phys_t` they are referenced by. The
    /// caller writes the uberblock (with the returned root blkptr) **last** —
    /// an old uberblock never references a missing root (PLAN §7.4).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the root;
    /// - the mapped ZIO error on a read / write failure.
    pub fn assemble_mos_root(&mut self, txg: Txg) -> OxideResult<BlkPtr> {
        let used = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .used;
        let objects: Vec<(u64, u64)> = {
            let rec = self.sb.objset(MOS_OBJSET_ID).expect("MOS objset present");
            rec.objects.iter().map(|(k, v)| (*k, *v)).collect()
        };
        let max_objid = objects.iter().map(|(k, _)| *k).max().unwrap_or(0);

        // The dnode-array data-block size (the C meta-dnode's `dn_datablkszsec`
        // == 32 → 16 KiB; 32 dnode slots per block).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB
        let slots_per_block = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
                                                                       // Object 0 is in the `objset_phys_t`; the array still reserves its slot,
                                                                       // so objects 0..=max_objid need `ceil((max_objid+1)/32)` blocks.
        let n_blocks = (max_objid + 1).div_ceil(slots_per_block).max(1);

        // 1) The level-0 dnode-array block(s), child-before-parent. Each block
        //    packs the dnode records whose object id falls in its slot range.
        let mut level0: Vec<BlkPtr> = Vec::with_capacity(n_blocks as usize);
        for i in 0..n_blocks {
            let off = self.sb.alloc_block(DNODE_ARRAY_BLK)?;
            let mut block = vec![0u8; DNODE_ARRAY_BLK as usize];
            for (objid, offset) in &objects {
                let slot = *objid as usize;
                if (slot / slots_per_block as usize) as u64 == i {
                    let rec = self.read_dnode_record(*offset, txg)?;
                    let within = (slot % slots_per_block as usize) * DNODE_MIN_SIZE;
                    block[within..within + DNODE_MIN_SIZE].copy_from_slice(&rec);
                }
            }
            level0.push(self.write_mos_block(
                DNODE_ARRAY_BLK,
                off,
                ot::DNODE,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, i),
                &block,
                txg,
            )?);
        }

        // 2) The meta-dnode (object 0): type 10, interior shift 17, 16 KiB data.
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.dn_indblkshift = 17; // 128 KiB interior blocks (C `DN_MAX_INDBLKSHIFT`)
        meta.set_dblksz(DNODE_ARRAY_BLK); // 16 KiB data blocks
        meta.dn_maxblkid = max_objid;
        meta.dn_used = used;

        if n_blocks as usize <= DN_MAX_NBLKPTR {
            // One level: the dnode tail carries the level-0 blkptrs directly
            // (≤ `DN_MAX_NBLKPTR` == 3, matching C's `dn_blkptr[3]`).
            meta.dn_nlevels = 1;
            meta.dn_nblkptr = n_blocks as u8;
            for (i, bp) in level0.iter().enumerate() {
                meta.set_blkptr(i, *bp);
            }
        } else {
            // Two levels: one 128 KiB interior block holds the level-0 blkptrs
            // (the C `dn_nlevels == 2` case once the array outgrows the tail).
            const IND_BLK: u64 = 1 << 17; // 128 KiB
            let ind_off = self.sb.alloc_block(IND_BLK)?;
            let mut ind = vec![0u8; IND_BLK as usize];
            for (i, bp) in level0.iter().enumerate() {
                let raw = blkptr_raw_to_bytes(&bp.to_raw());
                let off = i * mem::size_of::<BlkPtrRaw>();
                ind[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
            }
            let ind_bp = self.write_mos_block(
                IND_BLK,
                ind_off,
                ot::DNODE,
                1,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, 0),
                &ind,
                txg,
            )?;
            meta.dn_nlevels = 2;
            meta.dn_nblkptr = 1;
            meta.set_blkptr(0, ind_bp);
        }

        // 3) The `objset_phys_t` (the root): the meta-dnode first, the rest zero.
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        let os_bytes = os_phys.to_bytes();

        let os_off = self.sb.alloc_block(OBJSET_PHYS_SIZE_V3 as u64)?;
        let root_bp = self.write_mos_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            os_off,
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_bytes,
            txg,
        )?;

        Ok(root_bp)
    }

    /// Read one 512-byte dnode record verbatim from the vdev (a raw physical
    /// read — the dnode record is not a checksummed data block).
    fn read_dnode_record(&self, offset: u64, txg: Txg) -> OxideResult<[u8; DNODE_MIN_SIZE]> {
        let zio = zio_read_phys(txg, ZioPriority::SyncRead, offset, DNODE_MIN_SIZE as u64);
        let err: ZioError = zio.execute(&self.exec);
        if !err.is_ok() {
            return Err(zio_err(err));
        }
        let bytes = zio.data_slice();
        if bytes.len() < DNODE_MIN_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut out = [0u8; DNODE_MIN_SIZE];
        out.copy_from_slice(&bytes[..DNODE_MIN_SIZE]);
        Ok(out)
    }

    /// Allocate-free write of a MOS root-layer block through the ARC (a
    /// Fletcher4-verified, uncompressed block of `size` bytes at `offset`,
    /// block `type_` and `level`), returning the final [`BlkPtr`].
    fn write_mos_block(
        &mut self,
        size: u64,
        offset: u64,
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: size,
            vdev: 0,
            offset,
            gang: false,
        };
        bp.lsize = size;
        bp.psize = size;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = ZioCompress::Off.as_u8();
        bp.type_ = type_;
        bp.level = level;
        self.arc
            .write(zb, &bp, data, txg, &self.exec)
            .map_err(zio_err)
    }

    /// Adopt the superblock a caller advanced over this pool's MOS (C
    /// `dmu_objset_close`'s hand-off, the way [`Self::create_volume`] /
    /// [`Self::write_dataset`] take `mos.close()` back). The Layer 9 volume
    /// read/write path runs the same open→use→close dance over the pool's MOS
    /// from the sibling `zvol` module; it hands the refreshed superblock
    /// (the advanced allocator cursor) back through this so the pool's space
    /// accounting stays in step with the durable state.
    pub(crate) fn adopt_superblock(&mut self, sb: DmuSuperblock) {
        self.sb = sb;
    }

    /// The last txg that completed a [`Self::sync`] ([`Txg::INITIAL`] until
    /// the first one).
    #[must_use]
    pub const fn last_sync_txg(&self) -> Txg {
        self.last_sync_txg
    }

    /// The next GUID to hand out (C `dsl_pool_next_guid` — monotonic).
    pub fn next_guid(&mut self) -> u64 {
        self.guid_counter += 1;
        self.guid_counter
    }

    // -- MOS helpers (the open→use→close dance) ----------------------------

    /// The next free MOS object id (C `dmu_objset_next_object(dp_mos)`, over
    /// the MOS object registry — in-memory only, no I/O).
    fn mos_next_object(&self) -> u64 {
        self.sb
            .objsets
            .get(&MOS_OBJSET_ID)
            .map_or(1, |rec| rec.objects.keys().max().map_or(1, |m| m + 1))
    }

    /// Run `f` against the name ZAP (MOS object 1), refreshing the
    /// superblock with the ZAP's durable state when done (C: operations on
    /// `dp_names` run with the MOS held; the MVP's [`Zap`] owns its objset
    /// by value, so it is opened and closed around each use).
    fn with_name_zap<R>(
        &mut self,
        txg: Txg,
        f: impl FnOnce(&mut Zap, &ZapIo<DslExecutor>) -> OxideResult<R>,
    ) -> OxideResult<R> {
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let mut zap = Zap::open(self.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let r = f(&mut zap, &io)?;
        self.sb = zap.close();
        Ok(r)
    }

    /// The dsobj for `name`, if registered (C `dsl_dataset_name_search`
    /// over `dp_names`). Part of the name-map trio (`name_add` / `name_lookup`
    /// / `name_remove`); exercised by the unit tests (the pool's runtime paths
    /// walk the map via the cursor or the in-memory registry).
    #[allow(dead_code)]
    fn name_lookup(&mut self, name: &str, txg: Txg) -> OxideResult<Option<u64>> {
        self.with_name_zap(txg, |zap, io| match zap.lookup(name.as_bytes(), io) {
            Ok(dsobj) => Ok(Some(dsobj)),
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        })
    }

    /// Register `name` → `dsobj` (C `zap_add` on `dp_names`).
    fn name_add(&mut self, name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.add(name.as_bytes(), dsobj, io))
    }

    /// Remove `name` from the map (C `zap_remove` on `dp_names`).
    fn name_remove(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.remove(name.as_bytes(), io))
    }

    /// Persist the dataset's block 0 (C: the dataset's dnode sync through
    /// the MOS — the MVP's stand-in for the dnode-bonus write).
    pub(crate) fn write_dataset(&mut self, dsobj: u64, txg: Txg) -> OxideResult<()> {
        let block = {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            ds.header_bytes()
        };
        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.write(dsobj, 0, block, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        Ok(())
    }

    // -- dataset create / destroy (C `dsl_dataset_create` / `_destroy`) ----

    /// Create a dataset under the pool root (C `zfs_dataset_create` →
    /// `dsl_dataset_create`): `name` is relative to the pool (e.g. `a/b` on
    /// pool `tank` creates `tank/a/b`), the parent must exist (C
    /// `dsl_dataset_create_sync_check` → `ENOENT`), and the dataset's
    /// mountpoint inherits the parent's (`legacy` propagates).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::DatasetNotFound`] — the parent does not;
    /// - the mapped ZIO / space error on a write failure.
    pub fn create_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let full_name = format!("{}/{}", self.name, name);
        if self.datasets.values().any(|d| d.name == full_name) {
            return Err(Error::AlreadyExists);
        }
        let (parent_name, segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string(); // own it: `full_name` is moved into `new`
        let parent = self
            .datasets
            .values()
            .find(|d| d.name == parent_name)
            .ok_or(Error::DatasetNotFound)?;
        let parent_dsobj = parent.dsobj;
        let parent_mp = match parent.props.get("mountpoint")? {
            DslPropValue::Str(mp) => mp,
            DslPropValue::Int(_) => String::new(), // malformed; treat as legacy
        };

        let dsobj = self.mos_next_object();
        let mut ds = DslDataset::new(dsobj, full_name, 0, txg, self.next_guid());
        ds.dd.dd_parent_obj = parent_dsobj;
        let mp = if parent_mp == "legacy" {
            "legacy".to_string()
        } else if parent_mp.ends_with('/') {
            format!("{parent_mp}{segment}")
        } else {
            format!("{parent_mp}/{segment}")
        };
        ds.props.set("mountpoint", DslPropValue::Str(mp))?;

        // Durability: the dataset object (MOS), then the name-map entry.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, ds.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(&ds.name, dsobj, txg)?;
        self.datasets.insert(dsobj, ds);
        Ok(())
    }

    /// Create a volume dataset (C `zvol_create` → `dsl_dataset_create` with
    /// `DS_CREATE_ZVOL` + `dsl_dataset_diduse_space(ds, vsize)`, PLAN
    /// §4.5): the **whole** `volsize` is reserved up front (not just what
    /// gets written), the volume's data object is allocated with
    /// `dblksz == volblocksize` (C `dn_datablkszsec`), `dn_type ==
    /// DMU_OT_ZVOL`, and the 16-byte bonus `{volsize, volblocksize}`
    /// (FINDINGS D2), and the dataset's [`DslDataset::vol_obj`] link and
    /// the `volsize` / `volblocksize` props are persisted in its block 0.
    /// Returns the dataset's dsobj.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name; `volsize` is zero
    ///   or not a multiple of `volblocksize`; `volblocksize` is not a power
    ///   of two in `[MIN_BLKSIZE, SPA_MAXBLOCKSIZE]`;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::DatasetNotFound`] — the parent does not;
    /// - [`Error::NoSpaceLeft`] — the pool cannot hold the full reservation;
    /// - the mapped ZIO error on a write failure.
    pub fn create_volume(
        &mut self,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        // C `zvol_create`'s validation (zvol.c): a non-zero size that is a
        // multiple of the block size; a power-of-two block size in range.
        if volsize == 0
            || volsize % volblocksize != 0
            || !volblocksize.is_power_of_two()
            || volblocksize < MIN_BLKSIZE
            || volblocksize > SPA_MAXBLOCKSIZE
        {
            return Err(Error::InvalidArgument);
        }
        let full_name = format!("{}/{}", self.name, name);
        if self.datasets.values().any(|d| d.name == full_name) {
            return Err(Error::AlreadyExists);
        }
        let (parent_name, _segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let parent = self
            .datasets
            .values()
            .find(|d| d.name == parent_name)
            .ok_or(Error::DatasetNotFound)?;
        let parent_dsobj = parent.dsobj;

        // PLAN §4.5: reserve the whole volume up front (C
        // `dsl_dataset_willuse_space(ds, vsize)`; the fresh dataset's
        // quota is zero, so the pool check is the binding one).
        if volsize > self.space_available() {
            return Err(Error::NoSpaceLeft);
        }

        let dsobj = self.mos_next_object();
        let volobj = dsobj + 1; // object ids are unique and never reused

        let mut ds = DslDataset::new(dsobj, full_name.clone(), 0, txg, self.next_guid());
        ds.dd.dd_parent_obj = parent_dsobj;
        ds.props
            .set("mountpoint", DslPropValue::Str("none".to_string()))?;
        ds.props.set("volsize", DslPropValue::Int(volsize))?;
        ds.props
            .set("volblocksize", DslPropValue::Int(volblocksize))?;
        ds.vol_obj = volobj;

        // Register before the durable work so the C
        // `dsl_dataset_diduse_space(ds, vsize)` reservation (used ==
        // volsize from birth) rides on the lookup, and the block-0 write
        // below serializes the post-reservation accounting.
        self.datasets.insert(dsobj, ds);
        self.diduse_space(dsobj, volsize);

        // Durable: (1) the volume data object (dnode record + superblock),
        // (2) the dataset's block 0, (3) the name-map entry last (C
        // `dsl_dataset_create_sync`'s order — the name is the
        // commit point).
        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.create_object(
            volobj,
            volblocksize,
            ot::ZVOL,
            ot::UINT64_OTHER,
            &zvol_bonus(volsize, volblocksize),
            txg,
            &self.exec,
        )?;
        let block = self
            .datasets
            .get(&dsobj)
            .expect("just inserted")
            .header_bytes();
        mos.write(dsobj, 0, block, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();

        if let Err(e) = self.name_add(&full_name, dsobj, txg) {
            // Roll back the in-memory half (the durable half is an orphan
            // MOS object, the same class as a crashed `create_dataset` —
            // the sweep is the `DS_FLAG_INCONSISTENT` case).
            self.datasets.remove(&dsobj);
            self.undirty_space(volsize);
            return Err(e);
        }
        Ok(dsobj)
    }

    /// Resolve a caller name to its full form (C `zfs_dataset_*`'s name
    /// handling): the pool name and anything under it is taken as-is;
    /// anything else is relative to the pool root.
    pub fn resolve_name(&self, name: &str) -> OxideResult<String> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        if name == self.name || name.starts_with(&format!("{}/", self.name)) {
            return Ok(name.to_string());
        }
        Ok(format!("{}/{}", self.name, name))
    }

    /// Destroy a dataset (C `dsl_dataset_destroy`, dsl_dataset.c:647): the
    /// pool root is refused (C `zfs destroy` → `EPERM`), a held dataset is
    /// refused (C `dsl_destroy_head_check` → `EBUSY`), a non-empty dataset
    /// is refused without `recursive` (C `zfs_dataset_destroy`'s
    /// "has children" check → `EBUSY`); otherwise the children are freed
    /// deepest-first and the dataset itself is reclaimed (the name-map
    /// entry first, then the MOS object — the C `dsl_destroy_sync` order).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotPermitted`] — the pool root;
    /// - [`Error::TemporarilyUnavailable`] — held, or children without
    ///   `recursive` (both EBUSY in C);
    /// - the mapped ZIO error on a failure.
    pub fn destroy_dataset(&mut self, name: &str, txg: Txg, recursive: bool) -> OxideResult<()> {
        let full_name = self.resolve_name(name)?;
        let dsobj = self
            .dataset_by_name(&full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        if dsobj == self.root_dsobj {
            return Err(Error::NotPermitted);
        }
        user_hold_check(self, dsobj)?;

        let prefix = format!("{full_name}/");
        let children: Vec<String> = self
            .datasets
            .values()
            .filter(|d| d.name.starts_with(&prefix))
            .map(|d| d.name.clone())
            .collect();
        if !children.is_empty() && !recursive {
            let _ = busy_message("destroy", &full_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }
        if recursive {
            // Deepest first: in lexicographic order a dataset's
            // descendants always sort after it, so reverse = deepest first.
            let mut children = children;
            children.sort();
            children.reverse();
            for child in children {
                self.destroy_full(&child, txg)?;
            }
        }
        self.free_dataset(&full_name, dsobj, txg)
    }

    /// Destroy by full name, re-checking existence (the recursive path's
    /// entry point — the gates were already passed by the caller).
    fn destroy_full(&mut self, full_name: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self
            .dataset_by_name(full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        self.free_dataset(full_name, dsobj, txg)
    }

    /// Reclaim one dataset: the name-map entry, then the MOS objects (a
    /// volume's data object first — child before parent, C order), then the
    /// in-memory map (C `dsl_destroy_sync`'s durable order).
    fn free_dataset(&mut self, full_name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        let vol_obj = self.datasets.get(&dsobj).map(|d| d.vol_obj).unwrap_or(0);
        self.name_remove(full_name, txg)?;
        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        if vol_obj != 0 {
            mos.free_object(vol_obj, txg, &self.arc, &self.exec)?;
        }
        mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        self.datasets.remove(&dsobj);
        Ok(())
    }

    /// The pool-open sweep (C `dsl_destroy_inconsistent`, dsl_pool.c:930):
    /// a crashed create / destroy leaves `DS_FLAG_INCONSISTENT` datasets
    /// behind; reclaim them. The pool root is never swept (it cannot be
    /// inconsistent in the MVP; a root failure is a pool failure).
    pub fn destroy_inconsistent(&mut self, txg: Txg) -> OxideResult<()> {
        let doomed: Vec<(u64, String)> = self
            .datasets
            .values()
            .filter(|d| d.ds.ds_flags & DS_FLAG_INCONSISTENT != 0 && d.dsobj != self.root_dsobj)
            .map(|d| (d.dsobj, d.name.clone()))
            .collect();
        // C: `(void) dsl_destroy_head_sync(dp, ds, NULL, txg)` — the sweep
        // stops at (and reports) the first hard failure.
        let mut first_err: Option<Error> = None;
        for (dsobj, name) in doomed {
            if first_err.is_some() {
                continue;
            }
            if let Err(e) = self.free_dataset(&name, dsobj, txg) {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // -- the sync engine (C `dsl_sync_task` / `dsl_pool_sync`) -------------

    /// Queue (or, with `wait`, run immediately) a sync task (C
    /// `dsl_sync_task` / `dsl_sync_task_nowait`, dsl_synctask.c): the check
    /// phase runs first (and its failure aborts the task without running
    /// the sync phase), the sync phase runs at [`Self::sync`] over the
    /// already-resolved argument.
    ///
    /// The argument is handed to both closures by value (C: `void *arg`
    /// resolved once) — the type bound is `T: Clone + Send + Sync + 'static` (the
    /// nowait path boxes the closures, which must cross threads — see
    /// [`SyncJob`]).
    pub fn sync_task<T>(
        &mut self,
        txg: Txg,
        check: impl FnOnce(&mut DslPool, T) -> OxideResult<()> + Send + Sync + 'static,
        sync: impl FnOnce(&mut DslPool, T, Txg) -> OxideResult<()> + Send + Sync + 'static,
        arg: T,
        wait: bool,
    ) -> OxideResult<()>
    where
        T: Clone + Send + Sync + 'static,
    {
        if wait {
            // C `dsl_sync_task` (wait): run both phases inline, no queue.
            check(self, arg.clone())?;
            sync(self, arg, txg)?;
            return Ok(());
        }
        // C `dsl_sync_task_nowait`: erase into the queue (one copy of the
        // argument per closure — both cannot move the same value).
        let arg_check = arg.clone();
        self.sync_jobs.push(SyncJob {
            check: Box::new(move |pool: &mut DslPool| check(pool, arg_check)),
            sync: Box::new(move |pool: &mut DslPool, txg: Txg| sync(pool, arg, txg)),
        });
        Ok(())
    }

    /// Queue an early sync task (C `dsl_early_sync_task` /
    /// `dsl_early_sync_task_nowait`) — run before the regular queue at
    /// [`Self::sync`].
    pub fn early_sync_task<T>(
        &mut self,
        txg: Txg,
        check: impl FnOnce(&mut DslPool, T) -> OxideResult<()> + Send + Sync + 'static,
        sync: impl FnOnce(&mut DslPool, T, Txg) -> OxideResult<()> + Send + Sync + 'static,
        arg: T,
        wait: bool,
    ) -> OxideResult<()>
    where
        T: Clone + Send + Sync + 'static,
    {
        if wait {
            check(self, arg.clone())?;
            sync(self, arg, txg)?;
            return Ok(());
        }
        let arg_check = arg.clone();
        self.early_jobs.push(SyncJob {
            check: Box::new(move |pool: &mut DslPool| check(pool, arg_check)),
            sync: Box::new(move |pool: &mut DslPool, txg: Txg| sync(pool, arg, txg)),
        });
        Ok(())
    }

    /// The txg sync (C `dsl_pool_sync` → `dsl_pool_sync_done`): run the
    /// early queue, then the regular queue, each FIFO, each task's check
    /// phase before its sync phase. The batch is atomic: the first failure
    /// stops the sync (the remaining jobs are dropped) and the txg is not
    /// recorded; on success the ZILs are synced + cleaned (C
    /// `zil_sync` / `zil_clean`, from the objset's txg-sync path and
    /// `dsl_pool_sync_done`), the datasets whose ZIL header changed are
    /// persisted, the dirty space is cleared, and `txg` becomes the last
    /// synced txg.
    ///
    /// # Errors
    ///
    /// The first task's check / sync error.
    pub fn sync(&mut self, txg: Txg) -> OxideResult<()> {
        for job in core::mem::take(&mut self.early_jobs) {
            let check = job.check;
            let sync = job.sync;
            check(self)?;
            sync(self, txg)?;
        }
        for job in core::mem::take(&mut self.sync_jobs) {
            let check = job.check;
            let sync = job.sync;
            check(self)?;
            sync(self, txg)?;
        }
        // The ZIL sync / clean step (C `dmu_objset_sync` → `zil_sync` +
        // `dsl_pool_sync_done` → `zil_clean`): per dataset, mark `txg`'s
        // itxs synced, free the synced log blocks back to the pool's
        // superblock, and collect the datasets whose ZIL header changed so
        // the caller of `write_dataset` (after the loop) persists them.
        let txg64 = txg.to_u64();
        let mut changed: Vec<u64> = Vec::new();
        for (dsobj, ds) in self.datasets.iter_mut() {
            let before = ds.zil.lock().header;
            ds.zil_sync(txg64, &mut self.sb);
            if ds.zil.lock().header != before {
                changed.push(*dsobj);
            }
        }
        for dsobj in changed {
            self.write_dataset(dsobj, txg)?;
        }
        self.dirty_space = 0;
        self.last_sync_txg = txg;
        Ok(())
    }

    /// The open/mount path's ZIL step (C `zil_reset` / `zil_replay` at
    /// `zfs_mount` / `zvol_open`): per dataset, replay the pending
    /// intent-log records through the dataset's installed
    /// [`Replay`](crate::zil::Replay) vector (the consumer seam — C
    /// `zl_replayfunc`) and crash-clean, freeing the replayed blocks back to
    /// the pool and resetting the header to a clean state. The datasets
    /// whose header changed are persisted. A fresh dataset (hole log, no
    /// `ZIL_REPLAY_NEEDED`) is a no-op.
    ///
    /// The pool's open path ([`Self::open`]) deliberately does **not** call
    /// this — C re-plays the ZIL at the consumer's mount (`zfs_mount`,
    /// `zvol_open`), where the replay vector is installed, not at pool open.
    ///
    /// # Errors
    ///
    /// Propagates the replay vector's errors (a failed replay aborts the
    /// open).
    pub fn reset_zils(&mut self, txg: Txg) -> OxideResult<()> {
        let mut changed: Vec<u64> = Vec::new();
        for (dsobj, ds) in self.datasets.iter_mut() {
            let before = ds.zil.lock().header;
            ds.zil_reset(&mut self.sb, &self.exec)?;
            if ds.zil.lock().header != before {
                changed.push(*dsobj);
            }
        }
        for dsobj in changed {
            self.write_dataset(dsobj, txg)?;
        }
        Ok(())
    }

    // -- space accounting (C `dsl_pool_space_*`) ----------------------------

    /// The pool's free space (C `dsl_pool_free_space` — the allocator).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.sb.free_space()
    }

    /// The pool's used space (C `dsl_pool_space_used`): the bytes of the
    /// data region held by objects (the free space subtracted from the
    /// allocatable region — the metadata headroom is not "used").
    #[must_use]
    pub fn used_space(&self) -> u64 {
        (self.sb.vdev_size - DATA_START).saturating_sub(self.sb.free_space())
    }

    /// Space dirtied since the last [`Self::sync`] (C `dp_dirty_sync`).
    #[must_use]
    pub const fn dirty_space_used(&self) -> u64 {
        self.dirty_space
    }

    /// Space a new write may still use (C `dsl_pool_space_available`): the
    /// free space, minus the dirty (sync-pending) portion.
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.sb.free_space().saturating_sub(self.dirty_space)
    }

    /// `dsl_dataset_willuse_space` — would `delta` bytes fit for `dsobj`?
    /// The quota (C `dd_quota`) is checked first, then the pool.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::QuotaExceeded`] — past the dataset's quota;
    /// - [`Error::NoSpaceLeft`] — past the pool's available space.
    pub fn willuse_space(&self, dsobj: u64, delta: u64) -> OxideResult<()> {
        let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
        let quota = ds.dd.dd_quota;
        if quota != 0 && ds.dd.dd_used_bytes + delta > quota {
            return Err(Error::QuotaExceeded);
        }
        if delta > self.space_available() {
            return Err(Error::NoSpaceLeft);
        }
        Ok(())
    }

    /// `dsl_dataset_diduse_space` — `delta` bytes are now used by `dsobj`
    /// (dirty until the next [`Self::sync`]).
    pub fn diduse_space(&mut self, dsobj: u64, delta: u64) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_born(delta);
        }
        self.dirty_space += delta;
    }

    /// `dsl_pool_undirty_space` — cancel a [`Self::diduse_space`] (the C
    /// undirty path on a rolled-back write).
    pub fn undirty_space(&mut self, delta: u64) {
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }
}

/// Read + parse the pool superblock (C `dsl_pool_open`'s preread — the MVP's
/// superblock is a self-terminating blob at offset 0).
fn read_superblock(exec: &DslExecutor, txg: Txg) -> OxideResult<DmuSuperblock> {
    let zio = zio_read_phys(
        txg,
        ZioPriority::SyncRead,
        SUPERBLOCK_OFFSET,
        SUPERBLOCK_READ_SIZE,
    );
    let err: ZioError = zio.execute(exec);
    if !err.is_ok() {
        return Err(zio_err(err));
    }
    DmuSuperblock::deserialize(&zio.data_slice())
}

// ─────────────────────────────────────────────────────────────────────
// Tests (the PLAN §6 green gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dsl::dataset::DSL_DATASET_SPACE;
    use crate::dsl::userhold::{user_get_holds, user_hold, user_release};
    use crate::io::zio::MockExecutor;
    use crate::zil::{Itx, Replay};
    use oxidefs_kernel::sync::{Arc, Mutex};

    const VDEV: u64 = 8 << 20; // 8 MiB
    const TXG: Txg = Txg::from_u64(1);

    fn arc() -> ArcCache {
        ArcCache::new(1 << 20)
    }

    fn make_pool() -> DslPool {
        DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::new(VDEV as usize)),
            TXG,
        )
        .expect("create pool")
    }

    #[test]
    fn create_yields_root_dataset_and_name_zap() {
        let mut pool = make_pool();
        assert_eq!(pool.datasets().len(), 1);
        let root = pool.root_dsobj();
        let ds = pool.dataset(root).expect("root dataset");
        assert_eq!(ds.name, "tank");
        assert_eq!(ds.dd.dd_head_dataset_obj, root);
        assert_eq!(
            ds.props.get("mountpoint").expect("mountpoint"),
            DslPropValue::Str("/".to_string())
        );
        // MOS holds exactly the name ZAP and the root dataset.
        assert_eq!(pool.used_space(), 2 * DSL_DATASET_SPACE);
        assert_eq!(
            pool.name_lookup("free_bpobj", TXG).expect("name map"),
            Some(1)
        );
        assert_eq!(pool.name_lookup("tank", TXG).expect("name map"), Some(root));
        assert_eq!(pool.name_lookup("nope", TXG).expect("name map"), None);
    }

    // -- K8a: the C-compatible MOS root (PLAN_K8 §2 Step 1) --------------

    /// Read a block at the data-region `offset` (a raw physical read) off
    /// the shared in-memory device.
    fn read_block(mem: &Arc<Mutex<Vec<u8>>>, offset: u64, len: usize) -> Vec<u8> {
        let z = zio_read_phys(TXG, ZioPriority::SyncRead, offset, len as u64);
        let err = z.execute(&MockExecutor::with_memory(mem.clone()));
        assert!(err.is_ok(), "read at {offset}");
        z.data_slice()
    }

    #[test]
    fn assemble_mos_root_is_a_valid_objset_header() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        let root = pool.assemble_mos_root(TXG).expect("assemble mos root");

        // The root blkptr (for `ub_rootbp`): a non-HOLE, uncompressed,
        // Fletcher4-verified, level-0 `DMU_OT_OBJSET` block.
        assert!(!root.is_hole(), "root must be non-HOLE");
        assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
        assert_eq!(root.level, 0, "root is a level-0 block");
        assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
        assert_eq!(
            root.psize, OBJSET_PHYS_SIZE_V3 as u64,
            "psize == lsize (uncompressed)"
        );
        assert_eq!(
            root.checksum,
            ZioChecksum::Fletcher4.as_u8(),
            "checksum == fletcher4"
        );
        assert_eq!(root.compress, ZioCompress::Off.as_u8(), "uncompressed");

        // The block at the root DVA parses as an `objset_phys_t` whose
        // `os_meta_dnode` is a valid `DMU_OT_DNODE` dnode (the shape C's
        // `dmu_objset_open_impl` → `dnode_special_open` expects).
        let bytes = read_block(&mem, root.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
        let os = ObjsetPhys::from_bytes(&bytes);
        assert_eq!(os.os_type, 0, "MOS os_type == 0");
        let mdn = os.os_meta_dnode;
        assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
        assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
        assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
        assert_eq!(mdn.dn_datablkszsec, 32, "dn_datablkszsec == 32");
        assert_eq!(mdn.dn_nlevels, 1, "two MOS objects fit in one level");
        assert_eq!(mdn.dn_nblkptr, 1, "one level-0 block pointer");
        assert_eq!(
            mdn.dn_maxblkid, 2,
            "max object id (name ZAP + root dataset)"
        );
        let l0 = mdn.blkptr(0);
        assert!(
            !l0.is_hole(),
            "meta-dnode blkptr[0] (the dnode array) non-HOLE"
        );
        assert_eq!(
            l0.type_,
            ot::DNODE,
            "dnode-array block type == DMU_OT_DNODE"
        );
        assert_eq!(l0.level, 0, "dnode-array is level 0");
        assert_eq!(l0.lsize, 1 << 14, "dnode-array block is 16 KiB");
        assert_eq!(l0.checksum, ZioChecksum::Fletcher4.as_u8());
        assert_eq!(l0.compress, ZioCompress::Off.as_u8());
    }

    #[test]
    fn objset_phys_to_bytes_from_bytes_roundtrip() {
        let mut os = ObjsetPhys::zeroed();
        os.os_meta_dnode.dn_type = ot::DNODE;
        os.os_meta_dnode.dn_maxblkid = 7;
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: 16384,
            vdev: 3,
            offset: 0xdead_be00, // 512-aligned (Dva stores offset >> SPA_MINBLOCKSHIFT)
            gang: false,
        };
        bp.lsize = 16384;
        bp.psize = 16384;
        os.os_meta_dnode.set_blkptr(0, bp);
        os.os_type = 42;
        let back = ObjsetPhys::from_bytes(&os.to_bytes());
        assert_eq!(back.os_meta_dnode.dn_type, ot::DNODE);
        assert_eq!(back.os_meta_dnode.dn_maxblkid, 7);
        assert_eq!(back.os_meta_dnode.blkptr(0).blk_dva[0].offset, 0xdead_be00);
        assert_eq!(back.os_meta_dnode.blkptr(0).blk_dva[0].vdev, 3);
        assert_eq!(back.os_type, 42);
    }

    #[test]
    fn close_and_open_roundtrip_preserves_state() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("a", TXG).expect("create a");
        let root = pool.root_dsobj();
        user_hold(&mut pool, root, "h1", 123, TXG).expect("hold");
        let holds_before = user_get_holds(&pool, root).expect("holds");
        let used_before = pool.used_space();
        let _sb = pool.close();

        // A second executor over the same device memory (the C
        // "close, then import" path).
        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        assert_eq!(pool2.datasets().len(), 2);
        assert_eq!(pool2.used_space(), used_before);
        assert_eq!(pool2.root_dsobj(), root);
        let child = pool2.dataset_by_name("tank/a").expect("tank/a");
        assert_eq!(child.dd.dd_parent_obj, root);
        assert_eq!(
            child.props.get("mountpoint").expect("mountpoint"),
            DslPropValue::Str("/a".to_string())
        );
        assert_eq!(user_get_holds(&pool2, root).expect("holds"), holds_before);
    }

    #[test]
    fn release_clears_persisted_hold() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("a", TXG).expect("create a");
        let dsobj = pool.dataset_by_name("tank/a").expect("tank/a").dsobj;
        user_hold(&mut pool, dsobj, "h", 123, TXG).expect("hold");
        let _sb = pool.close();

        // Reopen: the hold persists and destroy is EBUSY.
        let mut pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("open");
        assert_eq!(user_get_holds(&pool2, dsobj).expect("holds").len(), 1);
        assert!(
            matches!(
                pool2.destroy_dataset("tank/a", TXG, false),
                Err(Error::TemporarilyUnavailable)
            ),
            "a held dataset is busy"
        );
        user_release(&mut pool2, dsobj, "h", TXG).expect("release");
        let _sb = pool2.close();

        // Reopen: the release persisted, so destroy now succeeds.
        let mut pool3 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        assert!(
            user_get_holds(&pool3, dsobj).expect("holds").is_empty(),
            "the release must persist across a reopen"
        );
        pool3
            .destroy_dataset("tank/a", TXG, false)
            .expect("destroy after release");
    }

    // -- volumes (Layer 9, PLAN §4.5) --------------------------------------

    #[test]
    fn create_volume_reserves_and_links() {
        let mut pool = make_pool();
        let avail_before = pool.space_available();
        let volsize: u64 = 1 << 20;
        let volblocksize: u64 = 64 * 1024;
        let dsobj = pool
            .create_volume("vol", volsize, volblocksize, TXG)
            .expect("create volume");
        let ds = pool.dataset(dsobj).expect("volume dataset");
        assert_eq!(ds.name, "tank/vol");
        assert_eq!(ds.prop_type(), "volume");
        assert_eq!(
            ds.vol_obj,
            dsobj + 1,
            "the volume object is the next MOS object"
        );
        assert_eq!(
            ds.props.get("mountpoint").expect("mountpoint"),
            DslPropValue::Str("none".to_string())
        );
        assert_eq!(ds.props.get_integer("volsize").expect("volsize"), volsize);
        assert_eq!(
            ds.props.get_integer("volblocksize").expect("volblocksize"),
            volblocksize
        );
        // The C `dsl_dataset_diduse_space(ds, vsize)`: used == volsize
        // from birth.
        assert_eq!(ds.prop_used(), volsize);
        assert_eq!(ds.prop_refer(), volsize);
        // The whole reservation is subtracted from the available space.
        assert!(pool.space_available() <= avail_before - volsize);
    }

    #[test]
    fn create_volume_validates() {
        let mut pool = make_pool();
        let blksz: u64 = 64 * 1024;
        // A size that is not a multiple of the block size (C → EINVAL).
        assert!(
            matches!(
                pool.create_volume("v1", (1 << 20) + 1, blksz, TXG),
                Err(Error::InvalidArgument)
            ),
            "a non-multiple volsize is rejected"
        );
        // A non-power-of-two block size (C → EINVAL).
        assert!(
            matches!(
                pool.create_volume("v2", 1 << 20, 60 * 1024, TXG),
                Err(Error::InvalidArgument)
            ),
            "a non-power-of-two volblocksize is rejected"
        );
        // A zero size.
        assert!(
            matches!(
                pool.create_volume("v3", 0, blksz, TXG),
                Err(Error::InvalidArgument)
            ),
            "a zero volsize is rejected"
        );
        // A missing parent (C → ENOENT).
        assert!(
            matches!(
                pool.create_volume("a/b/vol", 1 << 20, blksz, TXG),
                Err(Error::DatasetNotFound)
            ),
            "a missing parent is rejected"
        );
        // A duplicate name (C → EEXIST).
        pool.create_volume("vol", 1 << 20, blksz, TXG)
            .expect("create");
        assert!(
            matches!(
                pool.create_volume("vol", 1 << 20, blksz, TXG),
                Err(Error::AlreadyExists)
            ),
            "a duplicate is rejected"
        );
        // A reservation the pool cannot hold (C → ENOSPC).
        assert!(
            matches!(
                pool.create_volume("big", 16 << 20, blksz, TXG),
                Err(Error::NoSpaceLeft)
            ),
            "an over-sized reservation is rejected"
        );
    }

    #[test]
    fn close_and_open_roundtrip_preserves_volume() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        let dsobj = pool
            .create_volume("vol", 1 << 20, 64 * 1024, TXG)
            .expect("create volume");
        // One volume block of data (the data path through the MOS).
        {
            let mut mos = Objset::open(
                pool.sb().clone(),
                pool.arc(),
                MOS_OBJSET_ID,
                TXG,
                pool.exec(),
            )
            .expect("mos");
            let data = vec![0x5A; 64 * 1024];
            mos.write(dsobj + 1, 0, data, TXG, pool.arc(), pool.exec())
                .expect("write");
        }
        let _sb = pool.close();

        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        let ds2 = pool2
            .dataset_by_name("tank/vol")
            .expect("the volume survives a reopen");
        assert_eq!(ds2.dsobj, dsobj);
        assert_eq!(ds2.vol_obj, dsobj + 1, "the link survives");
        assert_eq!(ds2.prop_type(), "volume");
        assert_eq!(ds2.props.get_integer("volsize").expect("volsize"), 1 << 20);
        // The data survives too.
        let mut mos = Objset::open(
            pool2.sb().clone(),
            pool2.arc(),
            MOS_OBJSET_ID,
            TXG,
            pool2.exec(),
        )
        .expect("mos");
        let back = mos
            .read(ds2.vol_obj, 0, TXG, pool2.arc(), pool2.exec())
            .expect("read");
        assert_eq!(back, vec![0x5A; 64 * 1024]);
    }

    #[test]
    fn destroy_volume_frees_the_vol_obj() {
        let mut pool = make_pool();
        let used_before = pool.used_space();
        let dsobj = pool
            .create_volume("vol", 1 << 20, 64 * 1024, TXG)
            .expect("create volume");
        let volobj = dsobj + 1;
        // Four real data blocks.
        {
            let mut mos = Objset::open(
                pool.sb().clone(),
                pool.arc(),
                MOS_OBJSET_ID,
                TXG,
                pool.exec(),
            )
            .expect("mos");
            for i in 0..4u64 {
                mos.write(
                    volobj,
                    i,
                    vec![i as u8; 64 * 1024],
                    TXG,
                    pool.arc(),
                    pool.exec(),
                )
                .expect("write");
            }
            // Adopt the durable superblock the writes advanced (the four
            // blocks were allocated out of the MOS copy, not this pool's).
            pool.sb = mos.close();
        }
        let used_with_data = pool.used_space();
        assert!(
            used_with_data >= used_before + 4 * 64 * 1024,
            "the blocks are allocated"
        );

        pool.destroy_dataset("vol", TXG, false).expect("destroy");
        assert!(pool.dataset_by_name("tank/vol").is_none());
        // The volume data object is gone from MOS.
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            TXG,
            pool.exec(),
        )
        .expect("mos");
        assert!(
            matches!(
                mos.read(volobj, 0, TXG, pool.arc(), pool.exec()),
                Err(Error::NotFound)
            ),
            "the volume object is freed"
        );
        assert!(
            pool.used_space() < used_with_data,
            "the written blocks are reclaimed"
        );
    }

    #[test]
    fn open_rejects_a_wrong_pool_name() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        let _sb = pool.close();
        let err = match DslPool::open(
            "other",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        ) {
            Ok(_) => panic!("a wrong pool name must fail"),
            Err(e) => e,
        };
        assert_eq!(err, Error::PoolNotFound);
    }

    #[test]
    fn create_dataset_builds_the_tree() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        pool.create_dataset("a/b", TXG).expect("a/b");
        pool.create_dataset("a/b/c", TXG).expect("a/b/c");
        assert_eq!(pool.datasets().len(), 4);
        assert_eq!(pool.dataset_by_name("tank/a").expect("a").ds.ds_guid, 2);
        assert_eq!(
            pool.dataset_by_name("tank/a/b/c")
                .expect("c")
                .dd
                .dd_parent_obj,
            pool.dataset_by_name("tank/a/b").expect("b").dsobj
        );

        // The gates (C `dsl_dataset_create_sync_check`).
        assert!(matches!(
            pool.create_dataset("a", TXG),
            Err(Error::AlreadyExists)
        ));
        assert!(matches!(
            pool.create_dataset("x/y", TXG),
            Err(Error::DatasetNotFound)
        ));
        assert!(matches!(
            pool.create_dataset("a//b", TXG),
            Err(Error::InvalidArgument)
        ));
        assert!(matches!(
            pool.create_dataset("/a", TXG),
            Err(Error::InvalidArgument)
        ));
    }

    #[test]
    fn destroy_refuses_root_held_and_nonrecursive() {
        let mut pool = make_pool();
        // The pool root (C `zfs destroy` → `EPERM`).
        assert!(matches!(
            pool.destroy_dataset("tank", TXG, false),
            Err(Error::NotPermitted)
        ));
        assert!(matches!(
            pool.destroy_dataset("tank", TXG, true),
            Err(Error::NotPermitted)
        ));

        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;

        // A held dataset (C `dsl_destroy_head_check` → `EBUSY`), then the
        // release clears the gate.
        user_hold(&mut pool, dsobj, "h", 1, TXG).expect("hold");
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));
        user_release(&mut pool, dsobj, "h", TXG).expect("release");

        // Children without `-r` (C `zfs_dataset_destroy` → `EBUSY`).
        pool.create_dataset("a/b", TXG).expect("a/b");
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert!(pool.dataset_by_name("tank/a/b").is_some());

        // Unknown / malformed.
        assert!(matches!(
            pool.destroy_dataset("nope", TXG, false),
            Err(Error::DatasetNotFound)
        ));
        assert!(matches!(
            pool.destroy_dataset("a//b", TXG, false),
            Err(Error::InvalidArgument)
        ));
        // The release cleared the hold, so now the leaf is destroyable.
        pool.destroy_dataset("a/b", TXG, false)
            .expect("leaf destroy");
    }

    #[test]
    fn destroy_recursive_reclaims_space() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        pool.create_dataset("a/b", TXG).expect("a/b");
        pool.create_dataset("a/b/c", TXG).expect("a/b/c");
        let before = pool.used_space();
        assert_eq!(before, 5 * DSL_DATASET_SPACE);
        pool.destroy_dataset("a", TXG, true).expect("destroy -r");
        assert_eq!(pool.used_space(), before - 3 * DSL_DATASET_SPACE);
        assert_eq!(pool.datasets().len(), 1);
        // The name-map entries are gone too.
        assert_eq!(pool.name_lookup("tank/a", TXG).expect("name map"), None);
        assert_eq!(pool.name_lookup("tank/a/b/c", TXG).expect("name map"), None);
        assert_eq!(
            pool.name_lookup("tank", TXG).expect("name map"),
            Some(pool.root_dsobj())
        );
    }

    #[test]
    fn sync_runs_early_first_then_fifo() {
        let mut pool = make_pool();
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let l = log.clone();
            let l2 = l.clone();
            pool.early_sync_task(
                TXG,
                move |_p, s: String| {
                    l2.lock().push(format!("check:{s}"));
                    Ok(())
                },
                move |_p, s: String, _txg| {
                    l.lock().push(format!("sync:{s}"));
                    Ok(())
                },
                "early".to_string(),
                false,
            )
            .expect("queue early");
        }
        for i in 0..3u32 {
            let l = log.clone();
            let l2 = l.clone();
            pool.sync_task(
                TXG,
                move |_p, s: String| {
                    l2.lock().push(format!("check:{s}"));
                    Ok(())
                },
                move |_p, s: String, _txg| {
                    l.lock().push(format!("sync:{s}"));
                    Ok(())
                },
                format!("task{i}").to_string(),
                false,
            )
            .expect("queue task");
        }
        pool.sync(TXG).expect("sync");
        let got: Vec<String> = log.lock().clone();
        let want: Vec<String> = ["early", "task0", "task1", "task2"]
            .iter()
            .flat_map(|s| [format!("check:{s}"), format!("sync:{s}")])
            .collect();
        assert_eq!(got, want);
        assert_eq!(pool.last_sync_txg(), TXG);
        assert_eq!(pool.dirty_space_used(), 0);
    }

    #[test]
    fn sync_stops_at_the_failing_job() {
        let mut pool = make_pool();
        pool.sync_task(
            TXG,
            |_p, s: String| {
                if s == "bad" {
                    Err(Error::Internal)
                } else {
                    Ok(())
                }
            },
            |_p, _s: String, _txg| Ok(()),
            "bad".to_string(),
            false,
        )
        .expect("queue");
        pool.sync_task(
            TXG,
            |_p, _s: String| Ok(()),
            |_p, _s: String, _txg| Ok(()),
            "good".to_string(),
            false,
        )
        .expect("queue");
        let err = pool.sync(TXG).expect_err("must fail");
        assert_eq!(err, Error::Internal);
        assert_eq!(pool.last_sync_txg(), Txg::INITIAL); // the batch did not commit
    }

    #[test]
    fn wait_tasks_run_inline() {
        let mut pool = make_pool();
        pool.sync_task(
            TXG,
            |_p, s: String| {
                assert_eq!(s, "inline");
                Ok(())
            },
            |_p, _s: String, _txg| Ok(()),
            "inline".to_string(),
            true,
        )
        .expect("wait task");
        // Nothing was queued (the queues are still empty after a sync).
        assert!(matches!(pool.sync(TXG), Ok(())));
    }

    #[test]
    fn space_willuse_boundaries_and_quota() {
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        let avail = pool.space_available();
        assert!(avail > 0);
        pool.willuse_space(root, avail)
            .expect("the exact boundary fits");
        assert!(matches!(
            pool.willuse_space(root, avail + 1),
            Err(Error::NoSpaceLeft)
        ));
        assert!(matches!(
            pool.willuse_space(999, 8),
            Err(Error::DatasetNotFound)
        ));

        // A quota is checked before the pool (C `dsl_dataset_willuse_space`).
        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        pool.dataset_mut(dsobj).expect("a").dd.dd_quota = 4096;
        pool.willuse_space(dsobj, 4096)
            .expect("the quota boundary fits");
        assert!(matches!(
            pool.willuse_space(dsobj, 4097),
            Err(Error::QuotaExceeded)
        ));
    }

    #[test]
    fn diduse_undirty_balances_and_sync_clears_dirty() {
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        pool.diduse_space(root, 1024);
        assert_eq!(pool.dirty_space_used(), 1024);
        assert_eq!(pool.space_available(), pool.free_space() - 1024);
        // The dataset's accounting moved with the block birth.
        assert_eq!(pool.dataset(root).expect("root").prop_used(), 1024);
        pool.undirty_space(1024);
        assert_eq!(pool.dirty_space_used(), 0);
        assert_eq!(pool.space_available(), pool.free_space());
        pool.diduse_space(root, 512);
        pool.sync(TXG).expect("sync");
        assert_eq!(pool.dirty_space_used(), 0);
        assert_eq!(pool.last_sync_txg(), TXG);
    }

    #[test]
    fn inconsistent_dataset_is_swept_on_open() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("broken", TXG).expect("broken");
        let dsobj = pool.dataset_by_name("tank/broken").expect("broken").dsobj;
        // A crash mid-create/destroy leaves the flag set (C
        // `DS_IS_INCONSISTENT`) and the dataset persisted.
        pool.dataset_mut(dsobj).expect("broken").ds.ds_flags |= DS_FLAG_INCONSISTENT;
        pool.write_dataset(dsobj, TXG).expect("persist");
        let used_before = pool.used_space();
        let _sb = pool.close();

        let mut pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        assert!(pool2.dataset_by_name("tank/broken").is_none());
        assert_eq!(pool2.used_space(), used_before - DSL_DATASET_SPACE);
        assert_eq!(
            pool2.name_lookup("tank/broken", TXG).expect("name map"),
            None
        );
    }

    // -- ZIL wiring (Layer 6, the P0.2 gate) ------------------------------

    /// A consumer-seam replay vector (C `zl_replayfunc` table stand-in):
    /// records the txtype of every record it is asked to re-apply. The real
    /// ABI record bytes flow through — no test fakes.
    struct RecordingReplay {
        applied: Arc<Mutex<Vec<u64>>>,
    }

    impl Replay for RecordingReplay {
        fn replay(
            &self,
            txtype: u64,
            _lr: &[u8],
            _data: Option<&[u8]>,
            _byteswap: bool,
        ) -> OxideResult<()> {
            self.applied.lock().push(txtype);
            Ok(())
        }
    }

    /// One `TX_TRUNCATE` itx, built from the real on-disk record types
    /// (C `zfs_replay_truncate`'s input shape).
    fn truncate_itx(foid: u64, newsize: u64) -> Itx {
        use crate::zil::abi::{Lr, LrTruncate, TX_TRUNCATE};
        let lr = LrTruncate {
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
        let mut itx = Itx::new(TX_TRUNCATE, LrTruncate::SIZE);
        itx.lr = lr.to_bytes();
        itx
    }

    #[test]
    fn dsl_crash_before_sync_replays_on_reset() {
        // P0.2 (the open path, C `zil_reset` / `zil_replay` at the consumer
        // mount): a record committed but never pool-synced is replayed —
        // in order, through the consumer's replay vector — on `reset_zils`,
        // and the replayed log block is freed back to the pool.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        let root = pool.root_dsobj();
        let applied = Arc::new(Mutex::new(Vec::new()));
        pool.dataset_mut(root)
            .expect("root")
            .zil
            .lock()
            .set_replay(Box::new(RecordingReplay {
                applied: applied.clone(),
            }));
        // A sync-required record, committed durably (the LWB is allocated
        // from the pool's superblock), then the superblock + the dataset's
        // ZIL header are persisted — a crash before the pool's txg sync.
        // (Disjoint field borrows, staged first: the kernel `MutexGuard`
        // keeps its borrow live across the drop that ends the record work.)
        let mut sb = pool.sb.clone();
        {
            let ds = pool.datasets.get_mut(&root).expect("root");
            let mut zil = ds.zil.lock();
            zil.itx_assign(truncate_itx(5, 4096), TXG.to_u64());
            zil.commit(&mut sb, &pool.exec, TXG.to_u64(), 0, true)
                .expect("commit");
        }
        pool.sb = sb;
        pool.write_dataset(root, TXG).expect("persist header");
        assert!(applied.lock().is_empty(), "no replay before the crash");
        drop(pool); // crash — the ZIL is unsynced, `ZIL_REPLAY_NEEDED` set

        // Open + mount: the consumer installs its replay vector, then
        // `reset_zils` re-applies the pending record and crash-cleans.
        let mut pool = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        pool.dataset_mut(root)
            .expect("root")
            .zil
            .lock()
            .set_replay(Box::new(RecordingReplay {
                applied: applied.clone(),
            }));
        pool.reset_zils(TXG).expect("reset");
        assert_eq!(
            *applied.lock(),
            vec![crate::zil::TX_TRUNCATE],
            "the unsynced record was replayed in order"
        );
        assert!(
            pool.dataset(root)
                .expect("root")
                .zil
                .lock()
                .header
                .log()
                .is_hole(),
            "crash_clean re-pointed the chain at a hole"
        );
    }

    #[test]
    fn dsl_sync_reclaims_lwb_and_remount_is_a_noop() {
        // P0.2 (the txg-sync hook, C `zil_sync` + `zil_clean` from
        // `dsl_pool_sync_done`): a pool `sync` frees the synced log blocks
        // back to the pool and persists the dataset's (cleaned) ZIL header —
        // so a crash + reopen + `reset_zils` replays nothing.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        let root = pool.root_dsobj();
        let applied = Arc::new(Mutex::new(Vec::new()));
        pool.dataset_mut(root)
            .expect("root")
            .zil
            .lock()
            .set_replay(Box::new(RecordingReplay {
                applied: applied.clone(),
            }));
        let mut sb = pool.sb.clone();
        {
            let ds = pool.datasets.get_mut(&root).expect("root");
            let mut zil = ds.zil.lock();
            zil.itx_assign(truncate_itx(5, 4096), TXG.to_u64());
            zil.commit(&mut sb, &pool.exec, TXG.to_u64(), 0, true)
                .expect("commit");
        }
        pool.sb = sb;
        pool.write_dataset(root, TXG).expect("persist header");
        let free_after_commit = pool.free_space();
        pool.sync(TXG).expect("sync");
        assert!(
            pool.free_space() > free_after_commit,
            "sync + clean freed the synced log block"
        );
        assert!(
            pool.dataset(root)
                .expect("root")
                .zil
                .lock()
                .header
                .log()
                .is_hole(),
            "clean re-pointed the chain at a hole"
        );
        assert!(applied.lock().is_empty(), "no replay before the crash");
        drop(pool); // crash — after a clean sync

        let mut pool = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        pool.dataset_mut(root)
            .expect("root")
            .zil
            .lock()
            .set_replay(Box::new(RecordingReplay {
                applied: applied.clone(),
            }));
        pool.reset_zils(TXG).expect("reset");
        assert!(
            applied.lock().is_empty(),
            "a synced ZIL has nothing left to replay"
        );
        assert!(pool
            .dataset(root)
            .expect("root")
            .zil
            .lock()
            .header
            .log()
            .is_hole());
    }
}
