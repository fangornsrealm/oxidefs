//! # objset — the DMU address space (C `objset_t`)
//!
//! The bounded range of dnodes in one dataset (port of
//! `module/zfs/dmu_objset.c`): the entry points `dmu_objset_create` /
//! `dmu_objset_open` / `dmu_objset_close`, the used-space accounting
//! (`dmu_objset_space`), the object registry (`dmu_objset_next_object`), and
//! the wire statistics struct (`dmu_objset_stats` / `dmu_objset_stats_t`).
//!
//! ## The model (PLAN §4.5)
//!
//! An [`Objset`] is one dataset's address space bound to a pool
//! ([`DmuSuperblock`]), with a durable and an in-memory half:
//!
//! - **durable** — the [`ObjsetRecord`] in the superblock's registry
//!   (`blocksize`, `quota`, `used`, the `objid → dnode offset` object registry)
//!   + each dnode's 512-byte record on the vdev;
//! - **in-memory** — the `objid → Arc<Dnode>` map (C `os_dnodes`: one shared
//!   dnode per object — audit §3) with its B-tree block maps, rebuilt from
//!   disk on [`Self::open`].
//!
//! [`Self::create`] starts a fresh pool and registers the objset (an already
//! open handle); [`Self::open`] rebuilds the dnodes from the durable state
//! (the close→reopen round-trip); [`Self::close`] drops the in-memory dnodes
//! and hands back the pool.
//!
//! ## Space accounting (C `dmu_objset_space`)
//!
//! - **used** — the sum of every dnode's [`Dnode::space`] (data + interior
//!   blocks + bonus; the dnode records themselves are pool metadata, not data);
//! - **avail** — the pool's free space, or `min(free, quota − used)` when a
//!   quota is set.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the dnode map, `core::sync::atomic` for the
//! hold refcount — no `RefCell`, no `std`.

use alloc::boxed::Box;
use oxidefs_arena::AvlTree;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Arc;

use crate::arc::ArcCache;
use crate::compress::{lz4_decompress, ZioCompress};
use crate::dmu::dnode::{ot, zio_err, Dnode, SPA_MAXBLOCKSIZE};
use crate::dmu::phys::{DnodePhys, DNODES_PER_ARRAY_BLOCK, DNODE_MIN_SIZE};
use crate::dmu::space::{DmuSuperblock, ObjsetRecord, DMU_MOS_OBJSET_ID, DNODE_BYTES, MIN_BLKSIZE};
use crate::io::api::{zio_read_phys, zio_write_phys};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, BPE_PAYLOAD_SIZE};
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;

/// The DMU address space of one dataset (C `objset_t`).
pub struct Objset {
    /// The objset id (C `os_id`).
    id: u64,
    /// The pool superblock (single source of truth for the record + space).
    /// Heap-boxed (M3 kernel-stack budget): `DmuSuperblock` is 208 B by value;
    /// an `Objset` held by value on the open / destroy frames (a `mos` local,
    /// an `Objset::open` sret) otherwise carries the whole superblock inline.
    sb: Box<DmuSuperblock>,
    /// The in-memory dnodes: `objid → Arc<Dnode>` (C `os_dnodes`; the shared
    /// dnode every dbuf / tx of the object names — audit §3).
    dnodes: BTreeMap<u64, Arc<Dnode>>,
    /// Object ids handed out by [`Self::next_object`] but not yet materialized
    /// by a `create_object` / `write` — so a batch of claims is never
    /// re-handed before its owner commits (C `dmu_object_alloc` claims the id
    /// at hand-out time).
    claimed: BTreeSet<u64>,
    /// Open holds (C `os_hold`).
    holds: AtomicUsize,
}

/// The objset's statistics (C `dmu_objset_stats_t`, `include/sys/dmu.h`) — the
/// wire struct `ofs list` / `zfs list` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmuObjsetStats {
    /// The number of clones (C `dds_num_clones`).
    pub num_clones: u64,
    /// The txg the objset was created at (C `dds_creation_txg`).
    pub creation_txg: Txg,
    /// The objset's GUID (C `dds_guid`).
    pub guid: u64,
    /// The objset's type (`DMU_OT_*`; C `dds_type`).
    pub obj_type: u64,
    /// Whether the objset is a snapshot (C `dds_is_snapshot`).
    pub is_snapshot: bool,
    /// Whether the objset is inconsistent (C `dds_inconsistent`).
    pub inconsistent: bool,
    /// Whether the objset is redacted (C `dds_redacted`).
    pub redacted: bool,
    /// The origin dataset's name (C `dds_origin`, 256 bytes).
    pub origin: [u8; 256],
    /// The objset flags (C `dds_flags`).
    pub flags: u64,
}

impl Objset {
    // -- lifecycle (C `dmu_objset_create` / `_open` / `_close`) ---------

    /// Create a fresh pool and register the objset (C `dmu_objset_create` +
    /// `dmu_objset_open`): a new [`DmuSuperblock`] of `vdev_size`, the objset
    /// at id 1 with default block size `blocksize`, no objects yet.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `blocksize` is outside
    /// `[MIN_BLKSIZE, SPA_MAXBLOCKSIZE]`.
    pub fn create(vdev_size: u64, blocksize: u64) -> OxideResult<Self> {
        if blocksize < MIN_BLKSIZE || blocksize > SPA_MAXBLOCKSIZE {
            return Err(Error::InvalidArgument);
        }
        let mut sb = DmuSuperblock::new(vdev_size);
        let id = sb.alloc_objset();
        sb.objsets.insert(id, ObjsetRecord::new(blocksize));
        Ok(Self {
            id,
            sb: Box::new(sb),
            dnodes: BTreeMap::new(),
            claimed: BTreeSet::new(),
            holds: AtomicUsize::new(0),
        })
    }

    /// Create a fresh pool with the canonical C shape — a **MOS** at objset
    /// [`DMU_MOS_OBJSET_ID`] (id 1) and a **dataset** objset at id 2 — and
    /// return the **dataset** (C `dmu_objset_create` allocates the MOS first,
    /// then the dataset from the MOS's space; the dataset's id is therefore
    /// always `> DMU_MOS_OBJSET_ID`).
    ///
    /// [`Self::create`] hands out id 1 for the single objset — convenient for
    /// the non-encrypted C-layout tests, but it collides with the MOS id and
    /// so the `sync_block` dataset-encryption gate (`self.objset !=
    /// DMU_MOS_OBJSET_ID`) never sets `bp.crypt` on its blocks. A test that
    /// must exercise the **encrypted** data-block path needs the dataset at a
    /// non-MOS id, which this constructor provides: the MOS occupies id 1 and
    /// the dataset is handed id 2, so a level-0 block in the dataset carries
    /// `bp.crypt` when the dataset key is registered in the ARC.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `blocksize` is outside
    /// `[MIN_BLKSIZE, SPA_MAXBLOCKSIZE]`.
    pub fn create_with_mos(vdev_size: u64, blocksize: u64) -> OxideResult<Self> {
        if blocksize < MIN_BLKSIZE || blocksize > SPA_MAXBLOCKSIZE {
            return Err(Error::InvalidArgument);
        }
        let mut sb = DmuSuperblock::new(vdev_size);
        // The MOS claims id 1 (the canonical C position) so the dataset lands
        // on a non-MOS id — the `sync_block` encryption gate keys off exactly
        // this distinction.
        let mos = sb.alloc_objset();
        sb.objsets.insert(mos, ObjsetRecord::new(blocksize));
        let id = sb.alloc_objset();
        sb.objsets.insert(id, ObjsetRecord::new(blocksize));
        Ok(Self {
            id,
            sb: Box::new(sb),
            dnodes: BTreeMap::new(),
            claimed: BTreeSet::new(),
            holds: AtomicUsize::new(0),
        })
    }

    /// Open an existing objset in the pool (C `dmu_objset_open`): rebuild the
    /// in-memory dnodes from the durable state (each dnode's 512-byte record +
    /// its block map, read from the vdev).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `id` in the pool;
    /// - the mapped ZIO / load error on a read failure.
    ///
    /// Kept as its own stack frame (M3 blocker): inlined into the open-path
    /// callers its dnode-record / block-map temporaries would push the
    /// caller's frame past the 16 KiB kernel task stack.
    #[inline(never)]
    pub fn open(
        sb: DmuSuperblock,
        arc: &ArcCache,
        id: u64,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<Self> {
        if sb.objsets.get(&id).is_none() {
            return Err(Error::NotFound);
        }
        let mut os = Self {
            id,
            sb: Box::new(sb),
            dnodes: BTreeMap::new(),
            claimed: BTreeSet::new(),
            holds: AtomicUsize::new(0),
        };
        // The claim set is durable (the record's `claimed`): seed it so a
        // re-opened objset never re-hands an id already handed out but not
        // yet materialized (a lost in-memory-only claim set let a later
        // `next_object` collide with the pre-wired canonical space-map ids).
        os.claimed = os.record().claimed.clone();
        let objects = os.record().objects.clone();
        for (objid, offset) in objects {
            if let Err(e) = os.load_dnode(objid, offset, arc, txg, executor) {
                #[cfg(not(feature = "no_std"))]
                crate::p07ab!(
                    "P07AB_OS Objset::open id={} load_dnode objid={} offset={} failed: {e:?}",
                    id,
                    objid,
                    offset
                );
                return Err(e);
            }
        }
        // The hand-out is derived from the used set (C `dmu_object_alloc`
        // lowest-free scan), not a persisted cursor: holes left by freed
        // objects are reused before extending (G4), so nothing to resume here.
        Ok(os)
    }

    /// Close the objset (C `dmu_objset_close`): drop the in-memory dnodes and
    /// return the pool superblock (for a later reopen or hand-off). The durable
    /// state (record + dnode records + data) is unchanged.
    ///
    /// Heap-boxed (M3 kernel-stack budget): the 208-B `DmuSuperblock` is
    /// already held boxed here — returning it by value would put the sret
    /// heap slot (~208 B) in every caller's frame; the `Box` is a free hand-off.
    pub fn close(self) -> Box<DmuSuperblock> {
        self.sb
    }

    /// Install the C-compatible metaslab group as this pool's space allocator
    /// (K9 Work Item D, B→A creation seeding): from then on every allocation
    /// in this objset routes through the group's space maps (C policy and
    /// `2^ashift` unit rounding) instead of the legacy bump allocator. The
    /// handle is shared with the pool, so a group installed here is the same
    /// state the pool syncs / the labels reference.
    pub fn set_c_space(&mut self, group: Arc<crate::metaslab::MetaslabGroup>) {
        self.sb.set_c_space(group);
    }

    /// Install the pool top's RAID-Z geometry for psize→asize reservation
    /// (see [`crate::dmu::space::DmuSuperblock::set_raidz_scale`]): must be
    /// set before the first DMU allocation in this objset (a B→A create
    /// installs it right after object creation, before the MOS graph
    /// allocations reserve space).
    pub fn set_raidz_scale(&mut self, scale: Option<crate::vdev::raidz::RaidzScale>) {
        self.sb.set_raidz_scale(scale);
    }

    /// Set the number of ditto replicas a MOS metadata block in this pool is
    /// written with (see [`crate::dmu::space::DmuSuperblock::set_mos_copies`]):
    /// a C-model pool installs 3 (C `os_copies = spa_max_replication`, the
    /// fork's ditto-blocks shape) right after object creation, before the MOS
    /// graph allocations reserve space, so every non-embedded block the DMU
    /// writes carries three DVAs.
    pub fn set_mos_copies(&mut self, n: u8) {
        self.sb.set_mos_copies(n);
    }

    // -- object allocation (C `dmu_object_alloc`) -------------------------

    /// Create object `objid` with a **per-dnode** data block size and bonus
    /// (C `dmu_object_alloc` + `dnode_allocate` with a non-default `dblksz`):
    /// the dnode is allocated with `dblksz` (not the objset's default block
    /// size), type `ot`, and a `bonus.len()`-byte bonus of type `bonustype`,
    /// then made durable (dnode record, then superblock — the crash-
    /// consistent order, an old superblock never references a missing
    /// record). The object starts with no data blocks.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — the object is already allocated;
    /// - [`Error::InvalidArgument`] — a bad block size, type, or a bonus /
    ///   `bonustype` pairing the C `dnode_allocate` asserts reject;
    /// - [`Error::NoSpaceLeft`] — the pool is full for the dnode record;
    /// - the mapped ZIO error on a write failure.
    ///
    /// The signature takes only the `executor` (no ARC): creating an empty
    /// object is raw dnode-record I/O, no cached block passes through the
    /// cache.
    pub fn create_object(
        &mut self,
        objid: u64,
        dblksz: u64,
        ot: u8,
        bonustype: u8,
        bonus: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if self.dnodes.contains_key(&objid) {
            return Err(Error::AlreadyExists);
        }
        // The bonus / type pairing (the C `dnode_allocate` /
        // `dnode_reallocate` ASSERT, `module/zfs/dnode.c`): `NONE`, `SA`, and
        // `UINT64_METADATA` may carry an **empty** bonus; every other
        // (non-`NONE`) bonus type carries a **non-empty** one. A C ZPL
        // dataset's znode objects are exactly the latter — a `DMU_OT_SA` bonus
        // type with a non-empty SA attribute region (the znode's size / mtime /
        // ACL) — which a receive must accept verbatim.
        let paired = if bonus.is_empty() {
            matches!(bonustype, ot::NONE | ot::SA | ot::UINT64_METADATA)
        } else {
            bonustype != ot::NONE
        };
        if !paired {
            return Err(Error::InvalidArgument);
        }
        let dn = self.allocate_dnode_full(objid, dblksz, ot, bonustype, bonus, txg)?;
        self.dnodes.insert(objid, Arc::clone(&dn));

        // Durable: capture the dnode record and refresh `used`, then commit
        // the record before the superblock (the crash-consistent order).
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.refresh_used();
        self.sync_dnode_record(objid, &dnode_bytes, offset, None, txg, executor)?;
        Ok(())
    }

    /// Commit (persist) a loaded object's dnode record (K5 I2, C
    /// `dnode_sync` of a `dnode_sync_clone`d dnode): the durable half of a
    /// [`crate::dmu::dnode::Dnode::sync_clone`] — the data + interior blocks
    /// are **shared** with the origin (no fresh allocation), so only the
    /// clone's dnode record (the copied phys + block map) needs writing.
    /// The crash-consistent order (record → superblock) matches [`Self::write`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such (loaded) object;
    /// - the mapped ZIO error on a write failure.
    pub fn commit_dnode(
        &mut self,
        objid: u64,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let dn = self.dnode(objid).ok_or(Error::NotFound)?;
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.refresh_used();
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)?;
        Ok(())
    }

    /// Set the interior (indirect) block shift of a loaded object `objid`
    /// (C `dmu_object_alloc_ibs`'s `ibs` — the one seam C's `space_map_alloc`
    /// uses to give its dnodes `space_map_ibs = 14` instead of the
    /// `zfs_default_ibs = 17` [`Self::create_object`] leaves on them): it
    /// must run before the dnode record's first sync, so the 512-byte record
    /// on disk carries the shift (the interior blocks are not allocated yet).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such (loaded) object;
    /// - [`Error::NotSupported`] — an interior level is already allocated.
    pub fn set_indblkshift(&self, objid: u64, ibs: u8) -> OxideResult<()> {
        let dn = self.dnode(objid).ok_or(Error::NotFound)?;
        dn.set_indblkshift(ibs)
    }

    // -- data (C `dmu_write` / `dmu_read`) -------------------------------

    /// Write block `blkid` of object `objid` (C `dmu_write`), committing it
    /// durably in the crash-consistent order (data → interior → dnode record →
    /// superblock). An already-registered object's dnode is **loaded** (C
    /// `dnode_hold` — its bonus, type, and block map are preserved); a
    /// never-allocated object's dnode is allocated on first use (C
    /// `THT_NEWOBJECT`).
    ///
    /// The write runs against the **shared** dnode handle (C: the same
    /// `dnode_t *` the objset registry, the tx's holds, and every dbuf name)
    /// — no value copy is made (audit §3).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn write(
        &mut self,
        objid: u64,
        blkid: u64,
        data: Vec<u8>,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        // The shared dnode handle (C: the `os_dnodes` registry hands out the
        // same `dnode_t *`; the commit below is `dnode_t` methods on it).
        // An object a **prior** instance already allocated is registered in
        // the durable record — load it (C `dnode_hold`), keeping its bonus,
        // type, and block map; only a never-allocated object gets a fresh
        // dnode (C `THT_NEWOBJECT`). Re-allocating an existing one would
        // mint a bonus-less record at a new offset and orphan the registered
        // one — its bonus and earlier blocks are lost on the next sync.
        let dn = if let Some(dn) = self.dnodes.get(&objid) {
            Arc::clone(dn)
        } else {
            match self.record().objects.get(&objid) {
                Some(&offset) => {
                    self.load_dnode(objid, offset, arc, txg, executor)?;
                    Arc::clone(self.dnodes.get(&objid).expect("object just loaded"))
                }
                None => {
                    let dn = self.allocate_dnode(objid, txg)?;
                    self.dnodes.insert(objid, Arc::clone(&dn));
                    dn
                }
            }
        };

        // Reserve the block slot (C `dnode_alloc_block`), then make it durable.
        dn.alloc_block(0, blkid).map_err(|e| e)?;
        dn.sync_block(0, blkid, &data, &mut *self.sb, arc, txg, executor)
            .map_err(|e| e)?;

        // The dirty set (the C `dn_dirty_records`): the data block, and its
        // full ancestor chain (the interior blocks a two-level tree has, and
        // the deeper chain once the tree promotes past two levels).
        let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
        let _ = dirty.insert((0, blkid), ());
        for anc in dn.ancestor_chain(0, blkid) {
            let _ = dirty.insert(anc, ());
        }
        dn.dnode_sync(&dirty, &mut *self.sb, arc, txg, executor)
            .map_err(|e| e)?;
        crate::recv_dbg!(
            "TRC write phys obj={} blkid={} type={} blksz={} bonuslen={} nlvl={} nblk={} maxblkid={} used={} space={} top={} maxblk0={} bp0(lvl={}/off={}/lsize={}/hole={}) bp(0,0)(off={}/lsize={}/hole={})",
            objid, blkid, dn.phys().dn_type, dn.phys().dblksz(), dn.phys().dn_bonuslen,
            dn.phys().dn_nlevels, dn.phys().dn_nblkptr, dn.phys().dn_maxblkid, dn.phys().dn_used,
            dn.space(true), dn.top_level(), dn.level_maxblkid(0),
            dn.phys().blkptr(0).level, dn.phys().blkptr(0).blk_dva[0].offset, dn.phys().blkptr(0).lsize, dn.phys().blkptr(0).is_hole(),
            dn.block(0, 0).map(|b| b.blk_dva[0].offset).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.lsize).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.is_hole()).unwrap_or(true)
        );

        // Capture the dnode record, and refresh `used`, so the durable record
        // reflects the write.
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.refresh_used();

        // The dnode record, then the superblock (crash-consistent order).
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
            .map_err(|e| e)?;
        Ok(())
    }

    /// Copy-on-write object `objid`'s level-0 block `blkid` to a **fresh**
    /// allocation (K5 I1, C `dnode_block_remapped`): the block's current
    /// contents are read and written to a new block carrying the write's
    /// birth, and the shared block (the snapshot's copy) is left untouched —
    /// so the snapshot keeps its old bytes while the head's slot points at
    /// the fresh one. The zfsfs write path calls this before overwriting a
    /// snapshot-shared block (birth ≤ the newest snapshot's txg); the caller
    /// then [`Self::write`]s the new bytes onto the fresh block in place. A
    /// hole slot has nothing to copy (a no-op) and returns the hole.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not allocated;
    /// - [`Error::NoSpaceLeft`] — the pool is full for the fresh block;
    /// - the mapped ZIO error on a read / write failure.
    pub fn remap_block(
        &mut self,
        objid: u64,
        blkid: u64,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        dn.block_remapped(0, blkid, &mut *self.sb, arc, txg, executor)
    }

    /// Read block `blkid` of object `objid` (C `dmu_read`): a **staged**
    /// write (held on the shared dnode by a `Tx` or another dbuf) is
    /// returned without I/O — the C `dmu_read` → `db_dirty` write-coherence
    /// path (audit §3); an unallocated (hole) block reads as zeros of the
    /// objset's block size; otherwise the block is read through the ARC
    /// (device on a miss, checksum verified).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object was never written;
    /// - the mapped ZIO error on a read failure.
    pub fn read(
        &mut self,
        objid: u64,
        blkid: u64,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<Vec<u8>> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self.dnodes.get(&objid).expect("dnode just loaded").clone();
        if let Some(data) = dn.staged_data(0, blkid) {
            return Ok(data);
        }
        let bp = dn.block(0, blkid).unwrap_or(BlkPtr::ZERO);
        if bp.is_embedded() {
            // Embedded block pointer (`SPA_FEATURE_EMBEDDED_DATA`): the block's
            // data is carried inline in the block pointer (14 payload words),
            // optionally compressed — not on the vdev. Decode it here instead of
            // following the (nonsense) device address (C `decode_embedded_bp`).
            return Self::decode_embedded(&dn.phys(), blkid);
        }
        if bp.is_hole() && Self::tail_embedded_at(&dn.phys(), blkid) {
            // A C **embedded** dnode carries its (single) data block inline in
            // the dnode's own tail blkptr. Such a dnode has `dn_used == 0` (no
            // *allocated* data block), so `load_blocks` skips seeding the block
            // map and `dn.block` reports a hole — yet the embedded slot is only
            // visible in the raw tail. Detect it there and decode directly (C
            // `dmu_read` → `decode_embedded_bp` reads the dnode's inline data)
            // instead of misclassifying the object as all-zeros.
            return Self::decode_embedded(&dn.phys(), blkid);
        }
        if bp.is_hole() {
            return Ok(vec![0u8; dn.dblksz() as usize]);
        }
        match arc.read(dn.bookmark(0, blkid), &bp, txg, executor) {
            Ok(data) => Ok(data),
            Err(e) => {
                crate::recv_dbg!(
                    "TRC READ FAIL obj={} blkid={} os={} bp(off={}/lsize={}/lvl={}/hole={}) err={:?}",
                    objid, blkid, self.id, bp.blk_dva[0].offset, bp.lsize, bp.level, bp.is_hole(), e
                );
                Err(zio_err(e))
            }
        }
    }

    /// Decode an embedded block pointer (`SPA_FEATURE_EMBEDDED_DATA`) for a
    /// top-level (`dn_nlevels == 1`) block: the block's data is carried inline
    /// in the dnode's block pointer rather than pointing at a vdev block.
    ///
    /// In this port, embedded pointers occur only as a dnode's own top-level
    /// data block (a microzap's single block), so the raw 128-byte pointer is
    /// the dnode tail slot `blkid`; an embedded interior block (multi-level) is
    /// not supported by the read path.
    fn decode_embedded(phys: &DnodePhys, blkid: u64) -> OxideResult<Vec<u8>> {
        if phys.dn_nlevels != 1 || blkid >= phys.dn_nblkptr as u64 {
            return Err(Error::NotSupported);
        }
        Self::decode_embedded_blkptr(phys.blkptr_raw(blkid as usize))
    }

    /// Whether the dnode's raw tail carries an **embedded** top-level blkptr
    /// at `blkid` (C `SPA_FEATURE_EMBEDDED_DATA`, inline data in the dnode).
    ///
    /// `load_blocks` leaves the block map unseeded for such a dnode (its
    /// `dn_used == 0` — no *allocated* data block — so the top-level slots are
    /// never copied from the tail into the block map), which makes
    /// `Dnode::block` report a hole. This checks the raw tail directly (the
    /// same guard [`Self::decode_embedded`] applies) so the reader can recover
    /// the inline slot the map hides.
    fn tail_embedded_at(phys: &DnodePhys, blkid: u64) -> bool {
        phys.dn_nlevels == 1
            && blkid < phys.dn_nblkptr as u64
            && BlkPtr::from_raw(phys.blkptr_raw(blkid as usize)).is_embedded()
    }

    /// Decode one embedded block pointer (C `decode_embedded_bp`): extract the
    /// 14 payload words (112 bytes), take the first `PSIZE` stored bytes, and
    /// expand them to the `LSIZE` logical bytes — a plain copy when
    /// `compress == off`, a decompression (LZ4) otherwise.
    pub(crate) fn decode_embedded_blkptr(raw: BlkPtrRaw) -> OxideResult<Vec<u8>> {
        let lsize = raw.bpe_lsize() as usize;
        let psize = raw.bpe_psize() as usize;
        let comp = raw.bpe_compress();
        if lsize == 0 || psize > BPE_PAYLOAD_SIZE {
            return Err(Error::Corrupt);
        }
        let payload = raw.bpe_payload();
        match ZioCompress::from_u8(comp) {
            Some(ZioCompress::Off) => {
                // Uncompressed: the logical data is the first `lsize` stored
                // bytes (C asserts `lsize == psize`).
                if lsize > psize {
                    return Err(Error::Corrupt);
                }
                Ok(payload[..lsize].to_vec())
            }
            Some(ZioCompress::Lz4) => {
                // The `psize` stored bytes are `[4-byte BE length][LZ4 block]`.
                lz4_decompress(&payload[..psize], lsize).map_err(|_e| Error::Corrupt)
            }
            // `None` (unknown) or a recognized-but-unimplemented algorithm
            // (zle / lzjb / gzip / zstd) on an embedded block.
            other => {
                let _ = other;
                Err(Error::NotSupported)
            }
        }
    }

    /// Free object `objid` entirely (the C `dmu_free` / `dnode_free_long`
    /// path the DSL destroy rides on): the dnode's data + interior blocks are
    /// returned to the pool allocator, the 512-byte dnode record is freed
    /// (unless the record is a **C-view** — a slot in a shared dnode-array
    /// block, whose lifecycle the re-pack owns: it zeroes the slot and frees
    /// the surplus on shrink, so only the data blocks go here), and the
    /// object is unregistered. The pool superblock is re-synced so the state
    /// is durable (the freed blocks themselves need no write — the allocator
    /// record is the source of truth).
    ///
    /// Returns the number of bytes returned to the pool.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read / write failure.
    pub fn free_object(
        &mut self,
        objid: u64,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<u64> {
        crate::recv_dbg!("TRC free_object obj={} os={}", objid, self.id);
        // Ensure the dnode is in memory (load it if the object is durable but
        // not yet held).
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        let freed = dn.free_all(txg);
        let dnode_offset = dn.dnode_offset;
        // A C-view record (an A→B imported pool) is a slot inside a shared
        // dnode-array block (32 records per 16 KiB, possibly LZ4-compressed)
        // — not a standalone allocation: freeing "512 bytes" at the slot
        // would punch a hole inside C's still-allocated array block (a
        // double-free the moment the array block itself goes, or an alias if
        // the allocator re-hands-out the bytes). The array block's lifecycle
        // belongs to the re-pack (it zeroes the slot and frees the surplus
        // on shrink), so only the object's data blocks are returned (C
        // `dnode_sync_free`'s slot zeroing + the `metaslab_free` of the data
        // blocks — never the array block).
        let is_c_view = self.sb.c_views.contains_key(&(self.id, objid));
        crate::recv_dbg!(
            "TRC free_object obj={} c_view={} dnode_offset={} freed_blocks={}",
            objid,
            is_c_view,
            dnode_offset,
            freed.len()
        );
        let mut freed_bytes = 0u64;
        for (vdev, offset, size) in freed {
            self.sb.free_block(vdev, offset, size)?;
            freed_bytes += size;
        }
        if is_c_view {
            // Zero the array slot BEFORE dropping the C-view (C
            // `dnode_sync_free`'s `memset(dn_phys, 0)`): the re-pack does NOT
            // re-pack a freed record (it is gone from the registry's `objects`
            // map), so a stale `dn_type`/`dn_nlevels` left in the slot would
            // survive into a re-hand-out slot and skip C's `dnode_sync`
            // first-alloc reset (`dn_type == DMU_OT_NONE`), tripping the
            // equal-level `dnode_increase_indirection` oops (NOTES §8.4).
            // `sync_c_view_in_place` rewrites the (possibly compressed) array
            // block's slot with clean zeros under the same blkptr and refreshes
            // the sibling slots' checksums, then the view is dropped.
            self.sync_c_view_in_place(objid, &[0u8; DNODE_BYTES as usize], arc, txg, executor)?;
            self.sb.c_views.remove(&(self.id, objid));
        } else {
            // C `dnode_sync_free`: a freed raw record leaves clean bytes —
            // zero + persist it BEFORE returning the home to the space
            // allocator, or a re-hand-out block still carries the old
            // `dn_type`/`dn_nlevels` and C's `dnode_sync` first-alloc reset
            // (`dn_type == DMU_OT_NONE`) is skipped, tripping the equal-level
            // `dnode_increase_indirection` oops (NOTES_oxidefs_p07x.md §7).
            // `zero_phys_for_free` zeroes the record on the object-free path
            // (not `free_all`, which the reclaim / send-recv path re-allocates
            // straight after); `sync_dnode_record` writes it at the record's
            // authoritative home (the registry's offset) before the space-map
            // free below.
            dn.zero_phys_for_free();
            self.sync_dnode_record(
                objid,
                &dn.phys().to_bytes(),
                dnode_offset,
                Some(arc),
                txg,
                executor,
            )?;
            self.sb.free_block(0, dnode_offset, DNODE_BYTES)?;
            freed_bytes += DNODE_BYTES;
            // A COW'd working copy (the data-objset C-view branch of
            // `sync_dnode_record`): its fresh raw home is returned here, on
            // object free — the re-pack's converge+free keeps it by design
            // (`cow_homes` guard), so drop the claim now.
            self.sb.cow_homes.remove(&(self.id, objid));
        }

        // The record may be absent from the superblock (a cloned-sb open —
        // the `DslPool` destroy path, `free_dataset_objset_objects` — where
        // the record already went and only the in-memory registry is being
        // walked): drop the id from the in-memory claim set + dnode cache,
        // and from the durable record too when it is present.
        if let Some(rec) = self.sb.objset_mut(self.id) {
            rec.objects.remove(&objid);
            rec.claimed.remove(&objid);
        }
        self.dnodes.remove(&objid);
        self.claimed.remove(&objid);
        self.refresh_used();
        // NB: no `sb.persist` here (a cloned-sb open — the `DslPool` destroy
        // path, `free_dataset_objset_objects` — would write through that sb's
        // executor into the dataset's own objset; the caller adopts the
        // closed sb back instead).
        Ok(freed_bytes)
    }

    /// Free object `objid` **with sharing awareness** (C `dmu_free` over the
    /// `dnode_free_object` / `dnode_block_kill` gate, dsl_destroy.c:724-760):
    /// the dnode's data blocks are returned to the pool allocator **only if
    /// their birth txg is strictly after `snap_txg`** (the last snapshot /
    /// origin before the destroyed one). Blocks born `<= snap_txg` are shared
    /// with that snapshot / origin (which still references them) and survive —
    /// their slots are left in the block map. The dnode record free and the
    /// C-view handling are identical to [`Self::free_object`]: a C-view
    /// (shared-array) slot is zeroed in place, a raw record is zeroed + freed.
    ///
    /// This is the B2 (99.08) destroy-path gate: a C clone's data objset
    /// carries the origin's shared blocks (low birth) alongside its own unique
    /// blocks (high birth); only the latter may be freed, or the origin's
    /// referenced blocks are marked FREE and C's re-import checksums them
    /// away (the L3 "insufficient replicas" failure).
    ///
    /// Returns the number of bytes returned to the pool (shared blocks
    /// contribute nothing).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read / write failure.
    pub fn free_object_gated(
        &mut self,
        objid: u64,
        txg: Txg,
        snap_txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<u64> {
        // Ensure the dnode is in memory (load it if the object is durable but
        // not yet held). A cloned-sb open (the `DslPool` destroy path) may
        // carry a record whose `objects` map is empty (a claimed id the data
        // plane handed out but never materialized) — the `record()` panics
        // are avoided, and a missing dnode degrades to the empty state (no
        // blocks to free, no record to zero) rather than an error.
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .sb
                .objset(self.id)
                .and_then(|r| r.objects.get(&objid))
                .copied()
                .unwrap_or(0);
            if offset != 0 {
                // A C-view record (an A→B imported pool) is a slot inside a
                // shared dnode-array block — the `load_dnode` read path fails
                // loudly on a non-legacy (`large_dnode`) record, so a
                // large-dnode object's block free degrades to the no-record
                // path (the data blocks are not freed — a documented gap;
                // the record zeroing below is the C-view path that still
                // works). A raw (B→A) record loads without the check.
                if self.sb.c_views.contains_key(&(self.id, objid)) {
                    // C-view: degrade to the no-record path (offset 0).
                } else if let Err(e) = self.load_dnode(objid, offset, arc, txg, executor) {
                    return Err(e);
                }
            }
        }
        // A claimed id never materialized (no dnode, absent from the
        // registry) has no blocks to free — synthesize the empty state
        // (offset 0 marks the no-record path below).
        let dn = match self.dnodes.get(&objid).cloned() {
            Some(d) => d,
            None => {
                let d = Arc::new(*Dnode::from_phys(self.id, objid, 0, &DnodePhys::zeroed()));
                self.dnodes.insert(objid, Arc::clone(&d));
                d
            }
        };
        // The birth gate (C `dnode_free_object`): free only the blocks born
        // after `snap_txg`; the shared (born `<= snap_txg`) ones survive.
        let freed = dn.free_object(txg, snap_txg);
        let dnode_offset = dn.dnode_offset;
        let is_c_view = self.sb.c_views.contains_key(&(self.id, objid));
        let mut freed_bytes = 0u64;
        for (vdev, offset, size) in freed {
            self.sb.free_block(vdev, offset, size)?;
            freed_bytes += size;
        }
        // A C-view record is a slot in a shared dnode-array block (the
        // re-pack owns its lifecycle); zero the slot in place so a re-hand-out
        // slot carries no stale `dn_type` / `dn_nlevels` (C `dnode_sync_free`
        // `memset`), then drop the claim. A raw record is zeroed + its home
        // returned to the space allocator.
        if is_c_view {
            self.sync_c_view_in_place(objid, &[0u8; DNODE_BYTES as usize], arc, txg, executor)?;
            self.sb.c_views.remove(&(self.id, objid));
        } else if dnode_offset != 0 {
            // `dnode_offset == 0` = the synthesized no-record path (a claimed
            // id never materialized): nothing to zero, no home to return.
            dn.zero_phys_for_free();
            self.sync_dnode_record(
                objid,
                &dn.phys().to_bytes(),
                dnode_offset,
                Some(arc),
                txg,
                executor,
            )?;
            self.sb.free_block(0, dnode_offset, DNODE_BYTES)?;
            freed_bytes += DNODE_BYTES;
            self.sb.cow_homes.remove(&(self.id, objid));
        }

        // Same absent-record tolerance as `free_object` (a cloned-sb open's
        // record already went; the in-memory registry is what's walked).
        if let Some(rec) = self.sb.objset_mut(self.id) {
            rec.objects.remove(&objid);
            rec.claimed.remove(&objid);
        }
        self.dnodes.remove(&objid);
        self.claimed.remove(&objid);
        self.refresh_used();
        // NB: no `sb.persist` here (a cloned-sb open — the `DslPool` destroy
        // path, `free_dataset_objset_objects` — would write through that sb's
        // executor into the dataset's own objset; the caller adopts the
        // closed sb back instead).
        Ok(freed_bytes)
    }

    /// Claim object `objid`'s shared blocks (K5 I3, C `dnode_block_claim`'s
    /// promote path): every non-hole block born at or before `snap_txg` (the
    /// gate) has its birth moved to `txg` (the promote txg, never lowered),
    /// marking it owned by this objset's promoted head from `txg` on. Pure
    /// bookkeeping — the block contents and address are untouched (no data
    /// movement); the former origin (now a clone of this head) reads them
    /// unchanged. The claimed dnode record (the advanced birth words + the
    /// `CLONE` flag) is re-synced so the state is durable.
    ///
    /// Returns the number of blocks claimed (zero when the object carries no
    /// shared block — the record is not re-synced in that case).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read / write failure.
    pub fn claim_object(
        &mut self,
        objid: u64,
        txg: Txg,
        snap_txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<usize> {
        // Ensure the dnode is in memory (load it if the object is durable but
        // not yet held).
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        let claimed = dn.claim_shared_blocks(txg, snap_txg);
        // Durable: the claimed dnode record (the advanced birth words + the
        // `CLONE` flag) is re-synced (C `dnode_sync` of the claim). The
        // advanced births live in the in-memory block map — `dnode_sync`
        // copies them into the on-disk tail (bptree → `dn_phys`) before the
        // record is committed (the C `dnode_sync`-then-record-write order the
        // `write` / `free_range` paths use). The sync rewrites no interior
        // block (the claim allocates none): pure bookkeeping, no data movement.
        if claimed > 0 {
            let empty = AvlTree::new(oxidefs_arena::u64_pair_compare);
            dn.dnode_sync(&empty, &mut *self.sb, arc, txg, executor)?;
            self.commit_dnode(objid, txg, arc, executor)?;
        }
        Ok(claimed)
    }

    /// Probe object `objid`'s level-0 block `blkid` (a read-only COW / claim
    /// bookkeeping read): its logical birth txg and first DVA offset. A hole
    /// (or beyond-extent) block reports `(0, 0)`. The dnode is loaded on
    /// demand (a durable object not yet in the registry).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read failure.
    pub fn probe_block(
        &mut self,
        objid: u64,
        blkid: u64,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<(u64, u64)> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        match dn.block(0, blkid) {
            Some(bp) if !bp.is_hole() => Ok((bp.birth_word[1], bp.blk_dva[0].offset)),
            _ => Ok((0, 0)),
        }
    }

    /// Free the range `[off, off + len)` of object `objid` (C `dmu_free_long_range`),
    /// durable: the freed blocks are released to the pool and the dnode record +
    /// superblock re-written in the crash-consistent order. A range that covers
    /// no allocated block (a fresh object, or a past-EOF free) is a no-op.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a write failure.
    pub fn free_range(
        &mut self,
        objid: u64,
        off: u64,
        len: u64,
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        crate::recv_dbg!(
            "TRC free_range obj={} off={} len={} os={}",
            objid,
            off,
            len,
            self.id
        );
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        let freed = dn.free_range(off, len);
        if freed.is_empty() {
            // A free that freed nothing (a zero-length range, or a range
            // covering no allocated block) is a pure no-op in C:
            // `dmu_free_long_range_impl` runs its body only under
            // `while (length != 0)` (dmu.c:1056), and `dnode_free_range`
            // returns without dirtying the dnode when the range holds no
            // allocated block (dnode.c:2265) — so C performs no
            // `dnode_sync` and writes no dnode record. That distinction is
            // load-bearing: re-serializing a bonus-holding dnode whose
            // in-memory bptree is empty but whose on-disk record is not
            // (the SA master — `load_blocks` early-returns on
            // `dn_used == 0` and leaves the inline payload behind
            // `nblk > 0`) would rewrite the record into the "cleaned" empty
            // shape and destroy bytes C leaves untouched (X02-B).
            return Ok(());
        }
        // The dirty set for the sync (the C `dn_dirty_records`): the freed
        // level-0 blocks and their full ancestor chains (C `dnode_free_range`
        // marks the ancestor interiors for (re)serialization, then
        // `dnode_sync`). Without the sync the record keeps the stale
        // `dn_used` — C's `dn_used` is maintained incrementally
        // (`dnode_diduse_space` per freed block), so a fully freed
        // bonus-holding dnode (a drained space map) must read `dn_used == 0`
        // — and the stale interior blkptrs on a multi-level tree.
        let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
        {
            let blksz = dn.dblksz();
            if blksz != 0 && len > 0 {
                let first = off / blksz;
                let last = (off + len - 1) / blksz;
                for blkid in first..=last {
                    let _ = dirty.insert((0, blkid), ());
                    for anc in dn.ancestor_chain(0, blkid) {
                        let _ = dirty.insert(anc, ());
                    }
                }
            }
        }
        dn.dnode_sync(&dirty, &mut *self.sb, arc, txg, executor)
            .map_err(|e| e)?;
        crate::recv_dbg!(
            "TRC free_range phys obj={} type={} blksz={} bonuslen={} nlvl={} nblk={} maxblkid={} used={} space={} top={} maxblk0={} bp0(lvl={}/off={}/lsize={}/hole={}) bp(0,0)(off={}/lsize={}/hole={})",
            objid, dn.phys().dn_type, dn.phys().dblksz(), dn.phys().dn_bonuslen,
            dn.phys().dn_nlevels, dn.phys().dn_nblkptr, dn.phys().dn_maxblkid, dn.phys().dn_used,
            dn.space(true), dn.top_level(), dn.level_maxblkid(0),
            dn.phys().blkptr(0).level, dn.phys().blkptr(0).blk_dva[0].offset, dn.phys().blkptr(0).lsize, dn.phys().blkptr(0).is_hole(),
            dn.block(0, 0).map(|b| b.blk_dva[0].offset).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.lsize).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.is_hole()).unwrap_or(true)
        );
        for (vdev, offset, size) in freed {
            self.sb.free_block(vdev, offset, size)?;
        }
        self.refresh_used();
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)?;
        Ok(())
    }

    /// Write `data` as object `objid`'s spill block (C `dmu_recv_spill`, non-raw)
    /// and install it in the dnode's spill slot, durable (block, then record +
    /// superblock). The object must already be allocated (C `dmu_object_info`
    /// succeeds in `receive_spill`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not allocated;
    /// - [`Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn write_spill(
        &mut self,
        objid: u64,
        blksz: u64,
        data: &[u8],
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let dn = self.dnodes.get(&objid).cloned().ok_or(Error::NotFound)?;
        dn.sync_spill(blksz, data, &mut *self.sb, arc, txg, executor)?;
        self.refresh_used();
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)?;
        Ok(())
    }

    /// Re-claim an existing object's attributes (C `dmu_object_reclaim_dnsize`):
    /// free the object's data blocks (emptying the bptree — the `reallocate`
    /// precondition, C `do_free_range`), re-allocate the dnode with the
    /// received type / block size / bonus, and make the dnode record durable.
    /// The object keeps its id and registry entry (only its data and
    /// attributes are replaced).
    ///
    /// `keep_spill` (C `dnode_reallocate`'s last behavior flag): a reclaim
    /// that does not keep the spill frees the spill block's pool space and
    /// clears `DNODE_FLAG_SPILL_BLKPTR` (C `dnode_sync.c:818-821`'s kill
    /// path — `free_blocks` + flag clear); a keeping reclaim leaves the spill
    /// untouched.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not allocated;
    /// - [`Error::NotSupported`] — a constraint the `reallocate` asserts reject;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus;
    /// - the mapped ZIO error on a write failure.
    pub fn reclaim_object(
        &mut self,
        objid: u64,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonus: &[u8],
        keep_spill: bool,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        crate::recv_dbg!(
            "TRC reclaim_object obj={} ot={} dblksz={} bonustype={} bonuslen={} keep_spill={} os={}",
            objid,
            ot,
            dblksz,
            bonustype,
            bonus.len(),
            keep_spill,
            self.id
        );
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        // C `dnode_sync`'s kill path (dnode_sync.c:818-821): a reclaim that
        // does not keep the spill releases the spill block's pool space
        // (`free_blocks(dn, DN_SPILL_BLKPTR, 1, tx)`). Captured before
        // `reallocate` clears the flag; `None` when the dnode carries no
        // spill (no space movement).
        let spill = if keep_spill { None } else { dn.spill() };
        // Free the object's data blocks (emptying the bptree — the
        // `reallocate` precondition; C `do_free_range`'s `DMU_OBJECT_END` free).
        let freed = dn.free_all(txg);
        let freed_n = freed.len();
        for (vdev, offset, size) in freed {
            self.sb.free_block(vdev, offset, size)?;
        }
        if let Some(bp) = spill {
            self.sb
                .free_block(bp.blk_dva[0].vdev, bp.blk_dva[0].offset, bp.psize)?;
        }
        // Re-allocate the dnode's attributes (C `dnode_reallocate`).
        dn.reallocate(txg, ot, dblksz, bonustype, bonus.len() as u16, keep_spill)?;
        if !bonus.is_empty() {
            dn.set_bonus(bonus);
        }
        self.refresh_used();
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        crate::recv_dbg!(
            "TRC reclaim_object obj={} pre-sync dnode_offset={} c_view={} freed_blocks={}",
            objid,
            offset,
            self.sb.c_views.contains_key(&(self.id, objid)),
            freed_n
        );
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
    }

    /// Remove object `objid`'s spill block (C `dmu_object_rm_spill`) and make
    /// the dnode record durable. When the object carries a spill (the
    /// `DNODE_FLAG_SPILL_BLKPTR` flag is set), the spill block's pool space
    /// is released (C `dnode_sync`'s kill path: `free_blocks` + flag clear,
    /// `dnode_sync.c:818-821`); a dnode without the flag is a true no-op —
    /// no space movement, the slot bytes (bonus / padding) left untouched.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not allocated;
    /// - the mapped ZIO error on a write failure.
    pub fn rm_spill(
        &mut self,
        objid: u64,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self
            .dnodes
            .get(&objid)
            .expect("object present in the registry")
            .clone();
        // C `dnode_sync`'s kill path (dnode_sync.c:818-821): the kill frees
        // the spill block's pool space (`free_blocks(dn, DN_SPILL_BLKPTR, 1,
        // tx)`) — captured before the flag clear; `None` when the dnode
        // carries no spill (no space movement, byte-identical record).
        let spill = dn.spill();
        dn.rm_spill();
        if let Some(bp) = spill {
            self.sb
                .free_block(bp.blk_dva[0].vdev, bp.blk_dva[0].offset, bp.psize)?;
        }
        crate::recv_dbg!(
            "TRC rm_spill phys obj={} type={} blksz={} bonuslen={} nlvl={} nblk={} maxblkid={} used={} space={} top={} maxblk0={} bp0(lvl={}/off={}/lsize={}/hole={}) bp(0,0)(off={}/lsize={}/hole={})",
            objid, dn.phys().dn_type, dn.phys().dblksz(), dn.phys().dn_bonuslen,
            dn.phys().dn_nlevels, dn.phys().dn_nblkptr, dn.phys().dn_maxblkid, dn.phys().dn_used,
            dn.space(true), dn.top_level(), dn.level_maxblkid(0),
            dn.phys().blkptr(0).level, dn.phys().blkptr(0).blk_dva[0].offset, dn.phys().blkptr(0).lsize, dn.phys().blkptr(0).is_hole(),
            dn.block(0, 0).map(|b| b.blk_dva[0].offset).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.lsize).unwrap_or(u64::MAX), dn.block(0, 0).map(|b| b.is_hole()).unwrap_or(true)
        );
        self.refresh_used();
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
    }

    /// Write an embedded block for object `objid` at `offset` (C
    /// `dmu_recv_write_embedded` / `dmu_write_embedded`, non-raw): pack `data`
    /// into an embedded blkptr in the level-0 slot and install it — durable
    /// (record + superblock; no device block). `offset` must be block-aligned
    /// and the object must be allocated.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not allocated;
    /// - [`Error::InvalidArgument`] — a non-aligned `offset` or an over-size payload;
    /// - the mapped ZIO error on a write failure.
    pub fn write_embedded(
        &mut self,
        objid: u64,
        offset: u64,
        etype: u8,
        compression: u8,
        lsize: u64,
        psize: u64,
        data: &[u8],
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let dn = self.dnodes.get(&objid).cloned().ok_or(Error::NotFound)?;
        let dblksz = dn.dblksz();
        if dblksz == 0 || offset % dblksz != 0 {
            return Err(Error::InvalidArgument);
        }
        let blkid = offset / dblksz;
        dn.alloc_block(0, blkid)?;
        dn.set_embedded_block(blkid, etype, compression, lsize, psize, data, txg)?;

        // Serialize the block map into the dnode tail (C `dnode_sync`): the
        // embedded blkptr lives in the in-memory block map until this —
        // without it the durable record (`dn.phys()`) carries the old tail
        // and the block is lost on the next load.
        let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
        let _ = dirty.insert((0, blkid), ());
        for anc in dn.ancestor_chain(0, blkid) {
            let _ = dirty.insert(anc, ());
        }
        dn.dnode_sync(&dirty, &mut *self.sb, arc, txg, executor)?;

        let dnode_bytes = dn.phys().to_bytes();
        let offset_rec = dn.dnode_offset;
        self.refresh_used();
        self.sync_dnode_record(objid, &dnode_bytes, offset_rec, Some(arc), txg, executor)
    }

    // -- accounting (C `dmu_objset_space` / `_used`) ---------------------

    /// The objset's used and available space (C `dmu_objset_space`).
    #[must_use]
    pub fn space(&self) -> (u64, u64) {
        let rec = self.record();
        let used = rec.used;
        let avail = if rec.quota != 0 {
            self.sb.free_space().min(rec.quota.saturating_sub(used))
        } else {
            self.sb.free_space()
        };
        (used, avail)
    }

    /// The pool's free space (bytes).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.sb.free_space()
    }

    // -- object registry (C `dmu_objset_next_object`) --------------------

    /// The next free object id (C `dmu_objset_next_object` /
    /// `dmu_object_alloc`), following the C **chunk model** (parity plan
    /// §1.8-A/B, the 1→32 mechanism):
    ///
    /// - **obj 0 is reserved** (the meta-dnode) and obj 1 is the objset's
    ///   reserved skeleton object (e.g. the pool dir / master node); neither is
    ///   handed out here;
    /// - on a **fresh** objset (no dnode-array block yet) the first
    ///   allocation is **32** — C's `dn_nlevels==0 → ESRCH` + obj-0-`EINVAL`
    ///   + `P2ROUNDUP(candidate+1, 32)` fallback (§1.8-A), so ids 2–31 are
    ///   never allocated;
    /// - the **first chunk** is 32–63 (the create thread's per-CPU slot, 32
    ///   slots): allocations are dense within it (33, 34, …, 63);
    /// - after the first chunk is exhausted (obj 63) the next allocation
    ///   **jumps to 128** (a different CPU's empty slot triggers a chunk fetch,
    ///   §1.8-B) and continues **dense within the 128-chunk** (128, 129, …,
    ///   255); the ids 64–127 are never allocated (the per-CPU slot-migration
    ///   gap, §1.8-B);
    /// - the cursor is **monotonic** — a freed id is *not* back-filled before
    ///   the cursor extends (the per-CPU slot never rewinds; §1.8-B). This is
    ///   why C's live set is gapped `{1, 32–63, 128–133, 135–140, 258}`
    ///   rather than dense.
    ///
    /// Ids already handed out but not yet materialized are never re-handed
    /// (claim set).
    #[must_use]
    pub fn next_object(&mut self) -> u64 {
        let mut max_used = 0u64;
        for &obj in self.record().objects.keys() {
            max_used = max_used.max(obj);
        }
        for &obj in self.dnodes.keys() {
            max_used = max_used.max(obj);
        }
        for &obj in self.claimed.iter() {
            max_used = max_used.max(obj);
        }
        // Chunk model (parity plan §1.8-A/B):
        // - fresh objset (nothing used): first hand-out is 32 (the 1→32
        //   boundary, §1.8-A);
        // - first chunk (32–63): dense (the create phase);
        // - after the first chunk (obj 63): jump to 128 (the 63→128 boundary,
        //   §1.8-B), then dense within the 128-chunk (the sync phase);
        // - the cursor is monotonic: a freed id is never back-filled.
        let id = if max_used < 32 {
            32
        } else if max_used < 63 {
            max_used + 1 // 32..62 → 33..63 (first chunk, dense)
        } else if max_used < 128 {
            128 // 63 (first chunk exhausted) or 64..127 (gap) → jump to 128
        } else {
            max_used + 1 // 128..255 → 129..256 (second chunk+, dense)
        };
        self.claimed.insert(id);
        // Durable too: the claim must survive a close/reopen, or a re-opened
        // objset re-hands the id (the record is the only claim state that
        // outlives this instance).
        self.record_mut().claimed.insert(id);
        id
    }

    /// The next ZPL zoid to allocate on a C-layout dataset (K9 G3.3): one
    /// above the highest in-use object id. C zoids extend past the reserved
    /// skeleton (the master node, the SA objects, and the root znode) rather
    /// than reusing a low hole — a golden C layout (skeleton objs 1, 32–36)
    /// hands out 37, never the zfsfs-conventional 2, and a layout whose root
    /// is obj 2 hands out 3. The id is claimed (like [`Self::next_object`])
    /// so a batch of claims on one instance is never re-handed before its
    /// owner materializes it.
    #[must_use]
    pub fn next_zoid(&mut self) -> u64 {
        let mut max_obj = 1u64; // object 1 is reserved (the master node)
        for &obj in self.record().objects.keys() {
            max_obj = max_obj.max(obj);
        }
        for &obj in self.dnodes.keys() {
            max_obj = max_obj.max(obj);
        }
        for &obj in self.claimed.iter() {
            max_obj = max_obj.max(obj);
        }
        let id = max_obj.wrapping_add(1);
        self.claimed.insert(id);
        // Durable too (see `next_object` above).
        self.record_mut().claimed.insert(id);
        id
    }

    /// The objset's data object ids (K5 I2, C `dsl_dataset_clone_sync`'s
    /// object walk): the allocated objects at or past the first ZPL zoid (5).
    /// The reserved 1–4 zfsfs objects — the znode table, root ZAP, header,
    /// FUID — are shared with the head and never materialized by a clone.
    /// Sorted (the registry is a `BTreeMap`).
    #[must_use]
    pub fn data_object_ids(&self) -> alloc::vec::Vec<u64> {
        self.record()
            .objects
            .keys()
            .copied()
            .filter(|&o| o >= 5)
            .collect()
    }

    /// Whether object `objid` exists in this objset — held in memory or
    /// registered in the durable record (the existence half of C
    /// `dmu_objset_next_object` bookkeeping; used by `zap_create_claim`).
    #[must_use]
    pub fn contains_object(&self, objid: u64) -> bool {
        self.dnodes.contains_key(&objid) || self.record().objects.contains_key(&objid)
    }

    /// Read object `objid`'s bonus bytes (C `dnode_get_bonus` — the `sa` read
    /// the DSL layer's dir / dataset records live in): the `dn_bonuslen` valid
    /// bytes, loaded into memory first if the object is durable but not yet
    /// held.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read failure.
    pub fn bonus(
        &mut self,
        objid: u64,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<Vec<u8>> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self.dnodes.get(&objid).expect("dnode present").clone();
        let phys = dn.phys();
        let len = phys.dn_bonuslen as usize;
        // A corrupt `dn_bonuslen` (a bit-flip, a torn dnode write) can exceed
        // the bonus area; slicing `phys.bonus()[..len]` with such a value is an
        // out-of-bounds read — a kernel oops on a storage path. Reject the
        // record as corrupt instead (the write path already bounds it, but the
        // value read back from disk is untrusted).
        if len > phys.bonus().len() {
            return Err(Error::Corrupt);
        }
        Ok(phys.bonus()[..len].to_vec())
    }

    /// Rewrite object `objid`'s bonus in place and make the dnode record
    /// durable (C: the `sa` rewrite + the record sync): the space-map
    /// header update (K9 item 4) — `dn_bonuslen` already covers `data`
    /// (the header size is fixed at object creation), so this only
    /// refreshes the bytes and the record.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::InvalidArgument`] — `data` exceeds the dnode's bonuslen;
    /// - the mapped ZIO error on a write failure.
    pub fn set_bonus(
        &mut self,
        objid: u64,
        data: &[u8],
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self.dnodes.get(&objid).expect("dnode present").clone();
        if data.len() > dn.phys().dn_bonuslen as usize {
            return Err(Error::InvalidArgument);
        }
        dn.set_bonus(data);
        // Durable: the dnode record (bonus) is the commit point — the
        // crash-consistent order (the body blocks, if any, are written
        // before the caller invokes this).
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
    }

    /// Resize the bonus region (C `dmu_set_bonus` → `dnode_setbonuslen`): set
    /// the used bonus length to `len` (a grow or shrink), zeroing the dropped
    /// tail on a shrink. The SA engine calls this before [`Self::set_bonus`]
    /// to size a dedicated `DMU_OT_SA` object's bonus (created empty, per the
    /// C `dnode_allocate` pairing assertion) to fit its attributes.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::InvalidArgument`] — `len` exceeds the bonus region
    ///   ([`crate::dmu::phys::DN_OLD_MAX_BONUSLEN`]);
    /// - the mapped ZIO error on a write failure.
    pub fn set_bonuslen(
        &mut self,
        objid: u64,
        len: u16,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if !self.dnodes.contains_key(&objid) {
            let offset = self
                .record()
                .objects
                .get(&objid)
                .copied()
                .ok_or(Error::NotFound)?;
            self.load_dnode(objid, offset, arc, txg, executor)?;
        }
        let dn = self.dnodes.get(&objid).expect("dnode present").clone();
        dn.set_bonuslen(len)?;
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
    }

    /// Sync a loaded dnode's in-memory block map into its 512-byte record
    /// and persist it (C `dnode_sync` + the record commit):
    /// serialize the block map (the top-level blkptrs into the dnode tail;
    /// the `dirty` interior blocks re-written first) and then write the
    /// record + superblock in the crash-consistent order.
    ///
    /// The seam for mutations that touch the block map **directly** —
    /// [`crate::dmu::dnode::Dnode::set_block`] with an object-pointer blkptr
    /// (the C `dmu_set_object` form: a dnode's data-0 slot naming another
    /// object, as a C ZPL dir znode names its child ZAP) — rather than
    /// through [`Self::write`] (which syncs the dnode on its own).
    /// The named blocks / objects must already be durable (an object pointer
    /// names an existing object; a data block was written first).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the dnode is not loaded in this objset;
    /// - [`Error::NotSupported`] — the block tree exceeds the level limit;
    /// - [`Error::NoSpaceLeft`] — the pool is full for a record / interior
    ///   block;
    /// - the mapped ZIO error on a write failure.
    pub fn sync_dnode(
        &mut self,
        objid: u64,
        dirty: &AvlTree<(u64, u64), ()>,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let dn = self.dnodes.get(&objid).cloned().ok_or(Error::NotFound)?;
        dn.dnode_sync(dirty, &mut *self.sb, arc, txg, executor)?;
        self.refresh_used();
        let dnode_bytes = dn.phys().to_bytes();
        let offset = dn.dnode_offset;
        self.sync_dnode_record(objid, &dnode_bytes, offset, Some(arc), txg, executor)
    }

    // -- statistics (C `dmu_objset_stats`) -------------------------------

    /// The objset's statistics (C `dmu_objset_stats`), mostly defaults for the
    /// MVP (no clones, snapshots, or redaction).
    #[must_use]
    pub fn stats(&self) -> DmuObjsetStats {
        DmuObjsetStats {
            num_clones: 0,
            creation_txg: Txg::MINIMUM,
            guid: 0,
            obj_type: ot::OBJSET as u64,
            is_snapshot: false,
            inconsistent: false,
            redacted: false,
            origin: [0u8; 256],
            flags: 0,
        }
    }

    // -- holds / refcounts (C `dmu_objset_hold` / `_rele`) ---------------

    /// Take an open hold (C `dmu_objset_hold`).
    pub fn hold(&self) {
        self.holds.fetch_add(1, Ordering::SeqCst);
    }

    /// Release an open hold (C `dmu_objset_rele`).
    ///
    /// # Panics
    ///
    /// On a double release (a programming error).
    pub fn rele(&self) {
        let prev = self.holds.fetch_sub(1, Ordering::SeqCst);
        assert!(prev >= 1, "objset {} double rele", self.id);
    }

    /// The open hold count.
    #[must_use]
    pub fn holds(&self) -> usize {
        self.holds.load(Ordering::SeqCst)
    }

    // -- accessors -------------------------------------------------------

    /// The objset id (C `os_id`).
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// The objset's default data block size.
    #[must_use]
    pub fn blocksize(&self) -> u64 {
        self.record().blocksize
    }

    /// The per-object data block size of `objid` (C `dn_get_dblksize` — the
    /// dnode's `dn_datablkszsec << 9`): the size the object's blocks actually
    /// use.
    ///
    /// Unlike [`Self::blocksize`] (the objset's *default* block size), this
    /// reflects a specific object — which is what a ZAP's geometry
    /// (pointer-table offset, leaf layout) depends on. Returns `None` if the
    /// object is not loaded or carries no explicit block size
    /// (`dn_datablkszsec == 0`).
    #[must_use]
    pub fn object_blocksize(&self, objid: u64) -> Option<u64> {
        self.dnodes
            .get(&objid)
            .map(|dn| dn.dblksz())
            .filter(|&b| b != 0)
    }

    /// Set the object's data block size (C `dmu_object_set_blocksize` →
    /// `dnode_set_blksz`): the dnode's per-object block size is updated in the
    /// dnode record (the next dnode-record write makes it durable). A block 0
    /// already allocated — the ZAP micro→fat case — is re-sized to the new
    /// size when it is next written (C `dbuf_new_size`); blocks past it must
    /// not exist.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is not loaded;
    /// - [`Error::InvalidArgument`] — a bad size;
    /// - [`Error::NotSupported`] — a block past block 0 is already allocated.
    pub fn set_object_blocksize(&mut self, objid: u64, size: u64) -> OxideResult<()> {
        let dn = self.dnodes.get(&objid).cloned().ok_or(Error::NotFound)?;
        dn.set_dblksz(size)
    }

    /// The object's data type (C `dmu_object_info`'s `doi_type`, i.e. the
    /// dnode's `dn_type` — a `DMU_OT_*` constant): the type the object's
    /// data blocks carry (a ZAP for a directory, `PLAIN_FILE_CONTENTS` for
    /// a file, ...), distinct from its bonus type. `None` if the object is
    /// not loaded.
    #[must_use]
    pub fn object_type(&self, objid: u64) -> Option<u8> {
        self.dnodes.get(&objid).map(|dn| dn.phys().dn_type)
    }

    /// The object's bonus type (C `dmu_object_info`'s `doi_bonustype`, i.e.
    /// the dnode's `dn_bonustype` — a `DMU_OT_*` constant): the type the
    /// object's bonus carries, distinct from the data type. `None` if the
    /// object is not loaded.
    ///
    /// Unlike [`Self::object_type`] (the data type), this is the bonus's own
    /// `DMU_OT_*` — e.g. the `history` object's data type is
    /// `DMU_OT_SPA_HISTORY` (29) while its bonus type is
    /// `DMU_OT_SPA_HISTORY_OFFSETS` (30).
    #[must_use]
    pub fn object_bonus_type(&self, objid: u64) -> Option<u8> {
        self.dnodes.get(&objid).map(|dn| dn.phys().dn_bonustype)
    }

    /// The number of in-memory objects (the C `os_dnodes` count, MVP).
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.dnodes.len()
    }

    /// The full set of allocated object ids in ascending order — the union of
    /// the durable `objid → dnode offset` registry, the in-memory dnodes, and
    /// any claimed-but-unmaterialized ids (the K6-3 send seam).
    ///
    /// The send driver walks this to enumerate a full send's objects (C
    /// `dnode_traverse`); object 0 (the DMU meta dnode) is excluded by the
    /// caller, and any gap between two allocated ids becomes a `DRR_FREEOBJECTS`
    /// run (C `dump_dnode` with `dnp == NULL`).
    #[must_use]
    pub fn object_ids(&self) -> Vec<u64> {
        // Insert-per-element (not `.collect()`): the std `FromIterator`
        // fast path stable-sorts a drained `Vec` (a 4 KiB `driftsort_main`
        // stack frame past 20 elements) — the kernel's 16 KiB task stack
        // cannot absorb that (M3 blocker). `record().objects` is a
        // `BTreeMap`, so its keys already arrive in ascending order.
        let mut used: BTreeSet<u64> = BTreeSet::new();
        for objid in self.record().objects.keys() {
            used.insert(*objid);
        }
        used.extend(self.dnodes.keys().copied());
        used.extend(self.claimed.iter().copied());
        used.into_iter().collect()
    }

    /// The shared in-memory dnode handle for `objid`, if it is loaded
    /// (C `os_dnodes` lookup) — the K6-3 send seam. A prior [`Self::bonus`]
    /// / [`Self::read`] / [`Self::write`] loads the dnode, after which this
    /// hands back the shared handle so the send driver can read the object's
    /// attributes and walk its level-0 blocks.
    #[must_use]
    pub fn dnode(&self, objid: u64) -> Option<Arc<Dnode>> {
        self.dnodes.get(&objid).cloned()
    }

    /// The logical birth txg of the C dnode-array block containing
    /// `[firstobj, firstobj + numobjs)` — the C `zfs send -i` inclusion gate
    /// (`BP_GET_LOGICAL_BIRTH(bp) <= from_txg`, `traverse_visitbp` in
    /// `dmu_traverse.c`). In a C-shape pool every allocated slot of the
    /// block carries a [`DmuSuperblock::c_views`] entry naming the block's
    /// blkptr (kept current by the sync re-pack), so one entry inside the
    /// range names the shared block. `None` = no allocated C-view dnode in
    /// the range (a raw-model pool, or a fully-free block).
    #[must_use]
    pub fn c_view_block_birth(&self, firstobj: u64, numobjs: u64) -> Option<u64> {
        if numobjs == 0 {
            return None;
        }
        let hi = firstobj.saturating_add(numobjs.saturating_sub(1));
        self.sb
            .c_views
            .range((self.id, firstobj)..=(self.id, hi))
            .next()
            .map(|(_, (bp, _))| bp.birth_word[1])
    }

    /// Whether this objset's dnode records live inside C dnode-array blocks
    /// (a C-shape pool — `c_views` carries entries for this objset), as
    /// opposed to a raw-model pool where each dnode is an in-place 512-byte
    /// region with no array block and no `c_views` entry.
    #[must_use]
    pub fn has_c_views(&self) -> bool {
        self.sb
            .c_views
            .range((self.id, 0)..)
            .next()
            .is_some_and(|((oid, _), _)| *oid == self.id)
    }

    // -- internals -------------------------------------------------------

    /// The durable record for this objset (panics if absent — an invariant).
    fn record(&self) -> &ObjsetRecord {
        self.sb.objset(self.id).expect("objset record present")
    }

    /// Mutable access to the durable record (panics if absent).
    fn record_mut(&mut self) -> &mut ObjsetRecord {
        self.sb.objset_mut(self.id).expect("objset record present")
    }

    /// Recompute the durable `used` as the sum of every dnode's space.
    fn refresh_used(&mut self) {
        let used = self.dnodes.values().map(|dn| dn.space(true)).sum::<u64>();
        if let Some(rec) = self.sb.objset_mut(self.id) {
            rec.used = used;
        }
    }

    /// Allocate a fresh dnode for `objid` (C `dnode_allocate`): reserve pool
    /// space for its 512-byte record and register it in the durable record,
    /// behind the shared handle every holder of the object will name.
    fn allocate_dnode(&mut self, objid: u64, txg: Txg) -> OxideResult<Arc<Dnode>> {
        self.allocate_dnode_full(
            objid,
            self.record().blocksize,
            ot::PLAIN_FILE_CONTENTS,
            ot::NONE,
            &[],
            txg,
        )
    }

    /// [`Self::allocate_dnode`] with explicit attributes (the
    /// [`Self::create_object`] half — a per-dnode block size and bonus).
    fn allocate_dnode_full(
        &mut self,
        objid: u64,
        dblksz: u64,
        ot: u8,
        bonustype: u8,
        bonus: &[u8],
        txg: Txg,
    ) -> OxideResult<Arc<Dnode>> {
        // The dnode home is a standalone 512-byte record named by its **bare**
        // offset in the registry: it must live on the first top (the RAW sync
        // path writes it at that offset on the top-0 fall-through and a free
        // returns it to vdev 0) — never on a rotor pick of a later top.
        let offset = self.sb.alloc_block_top0(DNODE_BYTES)?;
        let dn = Dnode::new(self.id, objid, offset);
        dn.allocate(txg, ot, dblksz, bonustype, bonus.len() as u16)?;
        if !bonus.is_empty() {
            dn.set_bonus(bonus);
        }
        self.record_mut().objects.insert(objid, offset);
        Ok(Arc::new(dn))
    }

    /// Persist a dnode's 512-byte record (the commit point of
    /// [`Self::create_object`] / [`Self::write`] / [`Self::set_bonus`]) and
    /// the superblock, in the crash-consistent order (record, then pool
    /// state).
    ///
    /// A **C-view** dnode (an A→B imported C pool — the record is a slot in a
    /// packed, possibly LZ4-compressed dnode-array block, `sb.c_views` names
    /// it) must **not** be written as a raw 512-byte slot slice: the on-disk
    /// bytes at that offset are the block's *compressed payload*, so a raw
    /// write corrupts the whole block (and its checksum). Instead:
    ///
    /// - **MOS** (objset [`DMU_MOS_OBJSET_ID`]) — the slot is rewritten
    ///   **in place** through the ARC (`arc` must be `Some`): the array
    ///   block is read (decompress + verify), the 512-byte slot is patched,
    ///   and the whole block is written back under the same blkptr. No
    ///   allocation happens, so a sync pass cannot oscillate (a COW-to-fresh
    ///   would allocate after the space-map pass, changing the map's
    ///   encoding every pass — the G3.2 oscillation). The registry's
    ///   `objects` entry stays the array-slot offset (already slot-based),
    ///   and `c_views` keeps the same slot with the **final** blkptr (fresh
    ///   checksum) so a later cache-miss read verifies.
    /// - **data objsets** (or the MOS without an `arc`) — the record is
    ///   rewritten to a **fresh raw offset** and the registry moved to it,
    ///   recorded in `sb.cow_homes`: the re-pack's converge+free must keep
    ///   it (the record is now the registry's authoritative location and
    ///   [`Self::free_object`] returns it on object free).
    ///
    /// A **raw** dnode (B→A / legacy — the record already lives at a
    /// standalone 512-byte offset, `offset`) is written in place. "In
    /// place" is the **registry's** offset, not the caller's
    /// `dn.dnode_offset`: once a C-view rewrite above has moved the record
    /// to a fresh offset, the registry names it and the caller's offset is
    /// stale (the old array slot). `assemble_mos_root` packs from the same
    /// registry, so both must agree on which bytes are authoritative.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full for the record;
    /// - the mapped ZIO error on a write failure.
    fn sync_dnode_record(
        &mut self,
        objid: u64,
        dnode_bytes: &[u8],
        offset: u64,
        arc: Option<&ArcCache>,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        crate::recv_dbg!(
            "TRC sync_dnode_record obj={} c_view={} offset={} os={}",
            objid,
            self.sb.c_views.contains_key(&(self.id, objid)),
            offset,
            self.id
        );
        if self.sb.c_views.contains_key(&(self.id, objid)) {
            if self.id == DMU_MOS_OBJSET_ID {
                match arc {
                    Some(arc) => {
                        self.sync_c_view_in_place(objid, dnode_bytes, arc, txg, executor)?
                    }
                    None => self.cow_c_view(objid, dnode_bytes, txg, executor)?,
                }
            } else {
                self.cow_c_view(objid, dnode_bytes, txg, executor)?;
            }
        } else {
            // RAW: the registry is the authoritative record location. A prior
            // C-view rewrite (an earlier `sync_dnode_record` on this object,
            // the data-objset COW path) moved the record to a fresh offset
            // and updated the registry, while the caller's `dn.dnode_offset`
            // still names the original array slot. Writing there would leave
            // the fresh record stale — and clobber the original packed array
            // block, whose in-place repack then discards those bytes,
            // desyncing the packed record's checksum from the re-written
            // body (corrupt on re-import).
            let offset = self.record().objects.get(&objid).copied().unwrap_or(offset);
            write_raw(offset, dnode_bytes, txg, executor)?;
        }
        self.sb.persist(txg, executor)
    }

    /// Rewrite a **MOS C-view** record into its array block's slot in place
    /// through the ARC: read the (possibly compressed) array block, patch
    /// the 512-byte slot, write the whole block back under the same blkptr,
    /// and refresh `c_views` with the final blkptr (fresh checksum — a
    /// later cache-miss read verifies against it).
    ///
    /// **Size-safe within the reserved units**: the in-place write is legal
    /// while the block's *stored* (LZ4) size fits the block's reservation as
    /// the space map charges it — `asize` rounded up to whole allocation
    /// units ([`Self::sb`]'s [`crate::dmu::space::DmuSuperblock::reserved_bytes`])
    /// — because the reservation occupies those whole units and the allocator
    /// never hands any of them out. C compresses before allocating, so a
    /// C-owned reservation is sized for the block's *then*-stored size, which
    /// grows as more of the block's dnode slots become live; a grown write
    /// that still fits the reserved units is exactly what C re-writes in
    /// place (same DVA, nothing re-charged). Only when the stored size
    /// outgrows **the units themselves** would the write spill into adjacent
    /// live space (clobbering a separately allocated record), and then the
    /// rewrite falls back to the COW path ([`Self::cow_c_view`]): a fresh raw
    /// 512-byte home the re-pack (`DslPool::assemble_mos_root`) carries into
    /// the array with its size-safe reserve/reuse growth.
    ///
    /// **Durable-root contract**: this rewrite refreshes the array block's
    /// bytes (the primary replica) and the sibling `c_views` checksums, but it
    /// does **not** refresh the durable root's meta-dnode blkptr, whose
    /// checksum still names the pre-rewrite generation. The caller must mark
    /// the MOS dirty (`DslPool.mos_dirty`) so the next `DslPool::sync` re-runs
    /// `assemble_mos_root` and repoints the durable root at the fresh
    /// checksum; otherwise a re-import's ARC mirror-failover verifies the
    /// stale checksum against the untouched secondary replica and serves the
    /// stale record (the P3.1 gate refusal bug). This is why every
    /// `DslPool` method that rewrites a MOS C-view sets `mos_dirty = true`.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full for the record (COW path);
    /// - the mapped ZIO error on a read / write failure.
    /// Zero / rewrite a C-view record's array slot in place. `pub` so the
    /// `DslPool` destroy path (the in-pool data-plane space free,
    /// `free_dataset_objset_objects`) can zero a freed record directly —
    /// the re-pack does not re-pack freed records, so a stale
    /// `dn_type`/`dn_nlevels` would survive into a re-hand-out slot.
    /// Follow the durable-root contract in the docs above (a data-objset
    /// rewrite marks `data_dirty`, which the destroy's own `sync` honours).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no C-view for `(id, objid)` (not a C-view
    ///   record);
    /// - [`Error::NoSpaceLeft`] — the COW path's fresh home;
    /// - the mapped ZIO error on a read / write failure.
    ///
    /// # Panics
    ///
    /// Only if the ARC write fails in a way the ZIO layer reports as an
    /// invariant (the `expect` in `refresh_c_view_block`) — the same panic
    /// class as every other in-place C-view rewrite.
    #[track_caller]
    pub fn sync_c_view_in_place(
        &mut self,
        objid: u64,
        dnode_bytes: &[u8],
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let (bp, slot) = self
            .sb
            .c_views
            .get(&(self.id, objid))
            .copied()
            .ok_or(Error::NotFound)?;
        // The ARC key names the **array block** (index `objid /` DNODES_PER_ARRAY_BLOCK
        // `) — the same key `load_dnode` reads at.
        let zb = Zbookmark::from_parts(self.id, 0, 0, objid / DNODES_PER_ARRAY_BLOCK);
        let mut block = arc.read(zb, &bp, txg, executor).map_err(zio_err)?;
        let off = (slot as usize) * DNODE_MIN_SIZE;
        block.splice(off..off + DNODE_BYTES as usize, dnode_bytes.iter().copied());
        // In-place is legal while the stored block fits the reservation's
        // charged units (see the method docs): only a write past the units
        // itself would spill into adjacent live space, so COW to a fresh raw
        // home in that case.
        let stored = crate::compress::lz4_stored_size(&block).unwrap_or(block.len()) as u64;
        // On DRAID the physical write of a `stored`-byte block spans
        // `psize_to_asize(stored)` bytes (whole rows), which is LARGER than
        // `stored` (the row contains parity). The in-place guard must bound
        // the **physical** footprint, not just the stored size — otherwise a
        // block whose stored size fits the reserved units can still spill into
        // the next row and clobber a live allocation there (surfacing as the
        // neighbor's `BadChecksum`). C compresses before allocating, so a C
        // reservation is sized for the block's *then*-stored size; the guard
        // re-checks that the grown stored write's row footprint still fits the
        // reserved rows.
        let phys = self.sb.psize_to_asize(stored);
        let reserved = bp.blk_dva[0].asize;
        if phys > reserved {
            return self
                .sb
                .cow_c_view(self.id, objid, dnode_bytes, txg, executor);
        }
        let final_bp = arc.write(zb, &bp, &block, txg, executor).map_err(zio_err)?;
        // The block was rewritten in place: refresh every sibling slot in it
        // to the fresh checksum (not just this object), or a later cache-miss
        // read of a sibling verifies against the stale pre-rewrite checksum.
        self.sb
            .refresh_c_view_block(self.id, objid / DNODES_PER_ARRAY_BLOCK, *final_bp);
        Ok(())
    }

    /// Rewrite a C-view record to a **fresh raw offset** (COW) and move the
    /// registry to it, recording the fresh home in `sb.cow_homes` so the
    /// re-pack's converge+free keeps it.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full for the record;
    /// - the mapped ZIO error on a write failure.
    fn cow_c_view(
        &mut self,
        objid: u64,
        dnode_bytes: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        self.sb
            .cow_c_view(self.id, objid, dnode_bytes, txg, executor)
    }

    /// Load one dnode from disk (record + block map) into the map (C
    /// `dnode_hold`), behind the shared handle.
    ///
    /// A record may live in one of two places (K9 Work Item C): a raw
    /// 512-byte region at `offset` (a B→A pool — the inverse of
    /// [`write_raw`]), or **slot `c_views[objid]` inside a C dnode-array
    /// block** (an A→B imported C pool — the record is packed 32-per-16-KiB
    /// block, possibly LZ4-compressed, so it must be read through the ARC:
    /// device transfer + decompress + checksum verify, then sliced out).
    #[inline(never)]
    fn load_dnode(
        &mut self,
        objid: u64,
        offset: u64,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let bytes = match self.sb.c_views.get(&(self.id, objid)) {
            Some((bp, slot)) => {
                // The ARC key names the **array block** (index `objid /`
                // DNODES_PER_ARRAY_BLOCK`), not the slot: `c_root_superblock`
                // and the B→A writer (`assemble_mos_root`) key the same block
                // at `(objset, 0, 0, block-index)`, so a slot-based key would
                // alias a different array block already cached under that key
                // (the ARC serves hits by key alone, never checking the
                // blkptr).
                let block = match arc.read(
                    Zbookmark::from_parts(self.id, 0, 0, objid / DNODES_PER_ARRAY_BLOCK),
                    bp,
                    txg,
                    executor,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        return Err(zio_err(e));
                    }
                };
                let off = (*slot as usize) * DNODE_MIN_SIZE;
                block
                    .get(off..off + DNODE_MIN_SIZE)
                    .ok_or(Error::Corrupt)?
                    .to_vec()
            }
            None => read_raw(offset, DNODE_MIN_SIZE, txg, executor)?,
        };
        // Heap-boxed (M3 kernel-stack budget): a by-value `DnodePhys`
        // (512 B) would sit in this frame for the whole `load_blocks` /
        // `from_phys` span below; the `Box` keeps it off the kworker stack.
        let phys = Box::new(DnodePhys::from_bytes(&bytes));
        if !phys.is_legacy() {
            // A dnode larger than the legacy 512-byte record
            // (`dn_extra_slots != 0`, the `large_dnode` / `dnodesize` feature)
            // is not yet supported on the OxideFS read path: the array-block
            // slot math and record slicing above assume one 512-byte slot per
            // dnode. Detect it and fail loudly instead of silently misreading
            // the first half of a larger dnode (C oracle: `dn_num_slots =
            // dn_extra_slots + 1`, `dmu::geometry`).
            return Err(Error::NotSupported);
        }
        // Heap-boxed (M3 kernel-stack budget): a by-value `Dnode` (712 B)
        // would put the sret slot + local (~1.4 K) in this frame; the
        // `Box<Dnode>` return keeps both out.
        let dn = Dnode::from_phys(self.id, objid, offset, &phys);
        if let Err(e) = dn.load_blocks(arc, txg, executor) {
            return Err(e);
        }
        self.dnodes.insert(objid, Arc::new(*dn));
        Ok(())
    }
}

/// Read `size` bytes verbatim from the device at `offset` (a raw physical
/// read — the C `zio_read_phys`, the inverse of [`write_raw`]): the mechanism
/// for the dnode record (which is not a checksummed data block).
///
/// # Errors
///
/// The mapped ZIO error on a read failure.
fn read_raw(
    offset: u64,
    size: usize,
    txg: Txg,
    executor: &impl ZioExecutor,
) -> OxideResult<Vec<u8>> {
    let z = zio_read_phys(txg, ZioPriority::SyncRead, offset, size as u64);
    let err: ZioError = z.execute(executor);
    if !err.is_ok() {
        return Err(zio_err(err));
    }
    Ok(z.data_slice())
}

/// Write `data` verbatim to the device at `offset` (a raw physical write — the
/// C `zio_write_phys`): the mechanism for the dnode record and the superblock
/// (which are not checksummed data blocks).
///
/// # Errors
///
/// The mapped ZIO error on a write failure.
pub(crate) fn write_raw(
    offset: u64,
    data: &[u8],
    txg: Txg,
    executor: &impl ZioExecutor,
) -> OxideResult<()> {
    let z = zio_write_phys(txg, ZioPriority::SyncWrite, offset, data.len() as u64);
    z.set_data(data);
    let err: ZioError = z.execute(executor);
    if !err.is_ok() {
        return Err(zio_err(err));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};

    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device

    /// A plain in-memory device executor (the objset test stand-in for the
    /// pool's `spa` read/write path).
    struct Plain(MockExecutor);

    impl Plain {
        fn new(len: usize) -> Self {
            Self(MockExecutor::new(len))
        }
    }

    impl ZioExecutor for Plain {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.write(zio)
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.0.flush()
        }
    }

    fn arc() -> ArcCache {
        ArcCache::new(64 << 20)
    }

    fn dev() -> Plain {
        Plain::new(VDEV as usize)
    }

    #[test]
    fn create_registers_the_objset() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        assert_eq!(os.id(), 1);
        assert_eq!(os.blocksize(), DBLKSZ);
        assert_eq!(os.object_count(), 0);
        // §1.8-A: a fresh objset's first allocation is 32 (the 1→32
        // boundary), never 1 — ids 2–31 are C's never-allocated churn.
        assert_eq!(os.next_object(), 32);
    }

    #[test]
    fn create_rejects_a_bad_blocksize() {
        assert!(Objset::create(VDEV, 64).is_err(), "below MIN_BLKSIZE");
        assert!(
            Objset::create(VDEV, 2 << 20).is_err(),
            "above SPA_MAXBLOCKSIZE"
        );
    }

    #[test]
    fn write_then_read_roundtrip() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let data = vec![0xAB; DBLKSZ as usize];
        os.write(100, 0, data.clone(), TXG, &a, &dev)
            .expect("write");
        let back = os.read(100, 0, TXG, &a, &dev).expect("read");
        assert_eq!(back, data);
    }

    #[test]
    fn close_then_reopen_reads_from_a_fresh_arc() {
        let a1 = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let id = os.id();
        let data = vec![0xCD; DBLKSZ as usize];
        os.write(101, 0, data.clone(), TXG, &a1, &dev)
            .expect("write");
        let sb = os.close();

        // A fresh ARC: the read must come from the device, not the cache.
        let a2 = arc();
        let mut os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        let back = os2.read(101, 0, TXG, &a2, &dev).expect("read");
        assert_eq!(back, data);
    }

    #[test]
    fn three_level_object_roundtrips_through_close_open() {
        // A 100-block object exceeds the two-level extent (96 blocks), so it
        // is a three-level B-tree (C1 — the N-level generalization; C5 — the
        // parent-link/commit ordering at 3 levels). Each block carries its
        // own byte; the data must survive close → open (fresh ARC: reads come
        // from the device, through the reloaded interior blocks).
        let a1 = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let id = os.id();
        for blk in 0..100u64 {
            let data = vec![blk as u8 ^ 0x80; DBLKSZ as usize];
            os.write(101, blk, data, TXG, &a1, &dev).expect("write");
        }
        let sb = os.close();

        let a2 = arc();
        let mut os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        for blk in 0..100u64 {
            let want = vec![blk as u8 ^ 0x80; DBLKSZ as usize];
            let back = os2.read(101, blk, TXG, &a2, &dev).expect("read");
            assert_eq!(back, want, "block {blk}");
        }
    }

    #[test]
    fn hole_reads_as_zeros_of_blocksize() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.write(102, 0, vec![1u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        let hole = os.read(102, 1, TXG, &a, &dev).expect("read hole");
        assert_eq!(hole, vec![0u8; DBLKSZ as usize]);
    }

    // -- `create_object` (per-dnode block size + bonus) ---------------------

    #[test]
    fn create_object_roundtrips_dblksz_and_bonus() {
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let bonus = [0u8; 16];
        os.create_object(
            300,
            128 << 10,
            ot::ZVOL,
            ot::UINT64_OTHER,
            &bonus,
            TXG,
            &dev,
        )
        .expect("create_object");
        let dn = os.dnodes.get(&300).expect("object registered");
        assert_eq!(dn.dblksz(), 128 << 10, "per-dnode block size");
        assert_eq!(dn.phys().dn_type, ot::ZVOL);
        assert_eq!(dn.phys().dn_bonustype, ot::UINT64_OTHER);
        assert_eq!(dn.phys().dn_bonuslen as usize, 16);

        // Close → reopen: the attributes must survive on disk.
        let id = os.id();
        let sb = os.close();
        let a2 = arc();
        let os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        let dn2 = os2.dnodes.get(&300).expect("object durable");
        assert_eq!(dn2.dblksz(), 128 << 10);
        assert_eq!(dn2.phys().dn_type, ot::ZVOL);
        assert_eq!(dn2.phys().dn_bonuslen as usize, 16);
    }

    #[test]
    fn bonus_rejects_a_corrupt_on_disk_bonuslen() {
        // Audit Finding #14: a corrupt `dn_bonuslen` read back from disk that
        // exceeds the bonus area must be rejected as `Error::Corrupt`, not
        // OOB-sliced (`bonus()[..len]` with such a value panics — a kernel
        // oops on a storage path). Corrupt the durable record directly, then
        // re-open (the raw-record path — no checksum to mask the guard).
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            300,
            DBLKSZ,
            ot::ZVOL,
            ot::UINT64_OTHER,
            &[0u8; 16],
            TXG,
            &dev,
        )
        .expect("create_object");
        let id = os.id();
        let sb = os.close(); // the dnode record is durable at `objects[300]`
        let offset = sb.objsets[&id].objects[&300];

        // Corrupt the on-disk record: `dn_bonuslen` beyond the bonus area.
        let mem = dev.0.memory();
        {
            let mut mem = mem.lock().expect("mem");
            let rec = offset as usize..offset as usize + DNODE_MIN_SIZE;
            let mut phys = DnodePhys::from_bytes(&mem[rec.clone()]);
            assert!(
                phys.dn_bonuslen as usize <= phys.bonus().len(),
                "sanity: the bonus fits before the corruption"
            );
            phys.set_bonuslen(u16::MAX); // 65535 > the 320-byte bonus area
            let bad = phys.to_bytes();
            mem[rec].copy_from_slice(&bad);
        }

        // A fresh open (dnode reloaded from disk) + bonus read: the guard
        // must reject the record as corrupt, not panic.
        let a2 = arc();
        let mut os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        assert_eq!(
            os2.bonus(300, &a2, TXG, &dev),
            Err(Error::Corrupt),
            "a bonuslen beyond the bonus area is corrupt, not an OOB slice"
        );
    }

    #[test]
    fn create_object_rejects_bad_attributes() {
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        // A bonus with no type, and a type with no bonus, are both unpaired.
        assert!(
            matches!(
                os.create_object(301, 4096, ot::ZVOL, ot::NONE, &[0u8; 16], TXG, &dev),
                Err(Error::InvalidArgument)
            ),
            "bonus without a type is rejected"
        );
        assert!(
            matches!(
                os.create_object(301, 4096, ot::ZVOL, ot::UINT64_OTHER, &[], TXG, &dev),
                Err(Error::InvalidArgument)
            ),
            "a type without a bonus is rejected"
        );
        // A bad block size (the C `dnode_allocate` ASSERT).
        assert!(
            matches!(
                os.create_object(301, 64, ot::ZVOL, ot::UINT64_OTHER, &[0u8; 16], TXG, &dev),
                Err(Error::InvalidArgument)
            ),
            "a sub-512 block size is rejected"
        );
        // Create it once, then refuse the duplicate.
        os.create_object(301, 4096, ot::ZVOL, ot::UINT64_OTHER, &[0u8; 16], TXG, &dev)
            .expect("create_object");
        assert!(
            matches!(
                os.create_object(301, 4096, ot::ZVOL, ot::UINT64_OTHER, &[0u8; 16], TXG, &dev),
                Err(Error::AlreadyExists)
            ),
            "a duplicate object is rejected"
        );
    }

    #[test]
    fn create_object_writes_at_blocksize() {
        let a = arc();
        let dev = dev();
        let blksz: u64 = 128 << 10;
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            302,
            blksz,
            ot::ZVOL,
            ot::UINT64_OTHER,
            &[0u8; 16],
            TXG,
            &dev,
        )
        .expect("create_object");
        // A hole reads as `dblksz` zeros (the C `zvol_read` guarantee).
        let hole = os.read(302, 0, TXG, &a, &dev).expect("read hole");
        assert_eq!(hole, vec![0u8; blksz as usize]);
        // A full-block write round-trips byte-for-byte.
        let mut data = vec![0u8; blksz as usize];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        os.write(302, 0, data.clone(), TXG, &a, &dev)
            .expect("write");
        assert_eq!(os.read(302, 0, TXG, &a, &dev).expect("read"), data);
    }

    #[test]
    fn free_range_refreshes_the_dnode_record() {
        // C `dnode_free_range` → `dnode_sync`: a free must persist the
        // refreshed record — and a fully freed bonus-holding dnode (a
        // drained space map) reads `dn_used == 0` (the bonus is never
        // charged to `dn_used`) with the bonus preserved, across a reopen.
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            303,
            DBLKSZ,
            ot::SPACE_MAP,
            ot::SPACE_MAP_HEADER,
            &[0u8; 320],
            TXG,
            &dev,
        )
        .expect("create_object");
        os.write(303, 0, vec![0x5Au8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        let dn = os.dnodes.get(&303).expect("object");
        assert_eq!(dn.phys().dn_nblkptr, 1);
        assert!(!dn.phys().blkptr(0).is_hole());

        os.free_range(303, 0, DBLKSZ, TXG, &a, &dev)
            .expect("free_range");
        let dn = os.dnodes.get(&303).expect("object");
        assert_eq!(
            dn.phys().dn_used,
            0,
            "the refreshed record reads used = 0 (the bonus is never charged)"
        );
        assert_eq!(dn.phys().dn_nblkptr, 1, "the slot survives as a hole");
        assert!(dn.phys().blkptr(0).is_hole());
        assert_eq!(
            dn.phys().dn_bonuslen as usize,
            320,
            "the bonus is preserved"
        );

        // Durable across close → reopen (a fresh ARC, record reloaded).
        let id = os.id();
        let sb = os.close();
        let a2 = arc();
        let os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        let dn2 = os2.dnodes.get(&303).expect("object durable");
        assert_eq!(dn2.phys().dn_used, 0, "the refreshed record survives");
        assert_eq!(dn2.phys().dn_bonuslen as usize, 320);
        assert!(dn2.phys().blkptr(0).is_hole());
    }

    #[test]
    fn free_that_frees_nothing_does_not_rewrite_the_record() {
        // C `dmu_free_long_range_impl` runs its body under
        // `while (length != 0)` (dmu.c:1056), and `dnode_free_range` returns
        // without dirtying when the range holds no allocated block
        // (dnode.c:2265): a free that freed nothing does no `dnode_sync` and
        // writes no dnode record. That is load-bearing for a bonus-holding
        // dnode whose in-memory bptree is drained but whose record is not
        // (the C SA-master shape — `nblk > 0`, `dn_used == 0`, the inline
        // payload behind the bonus): re-serializing would rewrite the record
        // into the "cleaned" empty shape and destroy bytes C leaves
        // untouched (X02-B).
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            304,
            DBLKSZ,
            ot::SA_MASTER_NODE,
            ot::SA,
            &[0xABu8; 256],
            TXG,
            &dev,
        )
        .expect("create_object");
        // A drained, bonus-holding dnode (the C SA-master shape): the block
        // is freed — the record keeps the hole slot (`nblk > 0`, `used == 0`)
        // and the bonus.
        os.write(304, 0, vec![0x5Au8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        os.free_range(304, 0, DBLKSZ, TXG, &a, &dev).expect("drain");
        let dn = os.dnodes.get(&304).expect("object");
        assert_eq!(dn.phys().dn_nblkptr, 1, "the drained record keeps nblk");
        assert_eq!(dn.phys().dn_used, 0);
        assert_eq!(dn.phys().dn_bonuslen as usize, 256);
        let before = dn.phys().to_bytes();
        let free_before = os.free_space();

        // A zero-length free is a no-op (C `while (length != 0)`): the record
        // is byte-identical, and no pool space moves.
        os.free_range(304, 0, 0, TXG, &a, &dev)
            .expect("zero-length free");
        let dn = os.dnodes.get(&304).expect("object");
        assert_eq!(dn.phys().to_bytes(), before, "the record is byte-identical");
        assert_eq!(os.free_space(), free_before, "no space moved");

        // A past-EOF free (nothing to free) is a no-op too (C
        // `dnode_free_range` returns without dirtying).
        os.free_range(304, 2 * DBLKSZ, DBLKSZ, TXG, &a, &dev)
            .expect("past-EOF free");
        let dn = os.dnodes.get(&304).expect("object");
        assert_eq!(dn.phys().to_bytes(), before, "the record is byte-identical");
        assert_eq!(os.free_space(), free_before, "no space moved");

        // Durable: the record survives a close → reopen byte-identical.
        let id = os.id();
        let sb = os.close();
        let a2 = arc();
        let os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        let dn2 = os2.dnodes.get(&304).expect("object durable");
        assert_eq!(
            dn2.phys().to_bytes(),
            before,
            "the durable record is byte-identical"
        );
    }

    #[test]
    fn rm_spill_releases_the_spill_block_space() {
        // C `dmu_object_rm_spill` → `dnode_sync`'s kill path (dnode_sync.c:794-821):
        // a flagged spill is killed — `free_blocks` releases the block's pool
        // space and `DNODE_FLAG_SPILL_BLKPTR` is cleared. A dnode without the
        // flag is a true no-op — no space movement, byte-identical record
        // (the X02-B invariant), and the slot bytes (bonus / padding) left
        // untouched.
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            305,
            DBLKSZ,
            ot::SA_MASTER_NODE,
            ot::SA,
            &[0xCDu8; 256],
            TXG,
            &dev,
        )
        .expect("create_object");
        let free_base = os.free_space();

        // Install a spill (C `dmu_recv_spill`): the flag is set, and the pool
        // charges exactly the block's reservation.
        os.write_spill(305, DBLKSZ, &[0x7Eu8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write_spill");
        let dn = os.dnodes.get(&305).expect("object");
        assert!(dn.spill().is_some(), "the spill is installed");
        assert_eq!(
            dn.phys().dn_flags & crate::dmu::dnode::dnode_flags::SPILL_BLKPTR,
            crate::dmu::dnode::dnode_flags::SPILL_BLKPTR
        );
        assert_eq!(
            os.free_space(),
            free_base - DBLKSZ,
            "the spill block is charged"
        );

        // Kill the spill (C `dmu_object_rm_spill`): the flag is cleared, and
        // the block's space is released.
        os.rm_spill(305, &a, TXG, &dev).expect("rm_spill");
        let dn = os.dnodes.get(&305).expect("object");
        assert_eq!(dn.spill(), None, "the flag is cleared");
        assert_eq!(os.free_space(), free_base, "the spill space is released");

        // A second kill is a true no-op (C gates on the flag): no space
        // movement, byte-identical record.
        let before = dn.phys().to_bytes();
        os.rm_spill(305, &a, TXG, &dev).expect("rm_spill (no-op)");
        let dn = os.dnodes.get(&305).expect("object");
        assert_eq!(dn.phys().to_bytes(), before, "the record is byte-identical");
        assert_eq!(os.free_space(), free_base, "no space moved");

        // Durable: the flag stays cleared across close → reopen, and the
        // bonus bytes (which the old zero-slot implementation would have
        // clobbered) survive intact.
        let id = os.id();
        let sb = os.close();
        let a2 = arc();
        let os2 = Objset::open(*sb, &a2, id, TXG, &dev).expect("open");
        let dn2 = os2.dnodes.get(&305).expect("object durable");
        assert_eq!(dn2.spill(), None, "the flag stays cleared");
        assert_eq!(dn2.phys().dn_bonuslen as usize, 256, "the bonus survives");
    }

    #[test]
    fn reclaim_object_respects_keep_spill() {
        // C `dmu_recv.c:2075-2076`: the reclaim keeps the spill only when
        // the stream is a spill stream and the record declares it —
        // otherwise the object's existing spill is killed by the reclaim
        // itself (`dnode_reallocate`'s kill branch, dnode.c:864): the
        // block's space is released, the flag cleared. A keeping reclaim
        // leaves the spill untouched.
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.create_object(
            306,
            DBLKSZ,
            ot::PLAIN_FILE_CONTENTS,
            ot::NONE,
            &[],
            TXG,
            &dev,
        )
        .expect("create_object");
        let free_base = os.free_space();
        os.write_spill(306, DBLKSZ, &[0x1Fu8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write_spill");
        assert_eq!(os.free_space(), free_base - DBLKSZ, "the spill is charged");

        // keep_spill=false: the spill is killed — flag cleared, space
        // released (C `free_blocks(dn, DN_SPILL_BLKPTR, 1, tx)`).
        os.reclaim_object(
            306,
            ot::PLAIN_FILE_CONTENTS,
            DBLKSZ,
            ot::NONE,
            &[],
            false,
            &a,
            TXG,
            &dev,
        )
        .expect("reclaim (kill)");
        let dn = os.dnodes.get(&306).expect("object");
        assert_eq!(dn.spill(), None, "the flag is cleared");
        assert_eq!(os.free_space(), free_base, "the spill space is released");

        // keep_spill=true: the spill survives the reclaim — the same
        // blkptr, the flag still set (C's keep branch).
        os.write_spill(306, DBLKSZ, &[0x2Fu8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write_spill");
        let bp = os.dnodes.get(&306).expect("object").spill().expect("spill");
        let free_with_spill = os.free_space();
        os.reclaim_object(
            306,
            ot::PLAIN_FILE_CONTENTS,
            DBLKSZ,
            ot::NONE,
            &[],
            true,
            &a,
            TXG,
            &dev,
        )
        .expect("reclaim (keep)");
        let dn = os.dnodes.get(&306).expect("object");
        assert_eq!(dn.spill(), Some(bp), "the spill survives");
        assert_eq!(os.free_space(), free_with_spill, "no space moved");
    }

    #[test]
    fn space_accounting_is_consistent() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let free_before = os.free_space();
        os.write(103, 0, vec![2u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        let (used, avail) = os.space();
        assert_eq!(used, DBLKSZ, "used = the one data block");
        assert_eq!(
            avail,
            free_before - DBLKSZ - DNODE_BYTES,
            "pool lost the data block + the dnode record"
        );
    }

    #[test]
    fn multiple_objects_and_blocks() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        os.write(104, 0, vec![0x11; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w");
        os.write(104, 1, vec![0x22; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w");
        os.write(105, 0, vec![0x33; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w");
        assert_eq!(os.object_count(), 2);
        let (used, _) = os.space();
        assert_eq!(used, 3 * DBLKSZ, "three data blocks");
        assert_eq!(
            os.read(104, 0, TXG, &a, &dev).expect("r"),
            vec![0x11; DBLKSZ as usize]
        );
        assert_eq!(
            os.read(104, 1, TXG, &a, &dev).expect("r"),
            vec![0x22; DBLKSZ as usize]
        );
        assert_eq!(
            os.read(105, 0, TXG, &a, &dev).expect("r"),
            vec![0x33; DBLKSZ as usize]
        );
    }

    #[test]
    fn next_object_advances_past_allocated() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let first = os.next_object();
        os.write(first, 0, vec![3u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        assert_eq!(os.next_object(), first + 1);
    }

    #[test]
    fn next_object_is_monotonic_and_does_not_backfill_freed_holes() {
        // C's per-CPU allocation cursor is monotonic (§1.8-B): freeing an
        // object does *not* put its id back in the pool before the cursor
        // extends — the next hand-out is one past the highest, never the hole.
        // (This is why C's live set is gapped rather than dense.)
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let o1 = os.next_object();
        let o2 = os.next_object();
        let o3 = os.next_object();
        assert!(
            (o1 < o2) && (o2 < o3),
            "ids are handed out in ascending order"
        );
        os.write(o1, 0, vec![1u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w1");
        os.write(o2, 0, vec![2u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w2");
        os.write(o3, 0, vec![3u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w3");
        // Free the middle object → a hole at `o2`.
        os.free_object(o2, TXG, &a, &dev).expect("free the middle");
        // The cursor is monotonic: the next hand-out is one past `o3`, NOT the
        // freed hole `o2` (the old lowest-free G4 behavior back-filled it).
        assert_eq!(
            os.next_object(),
            o3 + 1,
            "monotonic cursor: the hole is not back-filled"
        );
    }

    #[test]
    fn next_object_jumps_from_the_first_chunk_to_128() {
        // The C chunk model (parity plan §1.8-A/B): the first chunk is 32–63
        // (the create thread's per-CPU slot), and after it is exhausted (obj
        // 63) the next allocation jumps to 128 (a different CPU's empty slot
        // triggers a chunk fetch). The ids 64–127 are never allocated (the
        // per-CPU slot-migration gap).
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        // The first chunk hands out 32..63 in order (32 objects).
        let mut expect = 32u64;
        for _ in 0..32 {
            assert_eq!(os.next_object(), expect, "first chunk, dense");
            expect += 1;
        }
        // Obj 63 (the first chunk's last slot) is now the highest; the next
        // hand-out jumps to 128, skipping the 64–127 gap entirely.
        assert_eq!(os.next_object(), 128, "the 63→128 chunk jump (§1.8-B)");
        // …and continues dense within the 128-chunk.
        assert_eq!(os.next_object(), 129);
    }

    #[test]
    fn next_zoid_extends_past_the_highest_skeleton_object() {
        // K9 G3.3: a C dataset's zoids extend past the reserved skeleton
        // (the master node + SA objects + root znode) rather than reusing a
        // low hole — so the first new zoid is `max(in-use) + 1`, never the
        // zfsfs-conventional 2. Contrast `next_object`'s lowest-free rule
        // (G4), which would hand out the colliding 2 on a golden layout.
        let a = arc();
        let dev = dev();

        // A fresh objset: nothing above the reserved object 1 -> hands out 2.
        let mut empty = Objset::create(VDEV, DBLKSZ).expect("create");
        assert_eq!(empty.next_zoid(), 2, "empty objset -> 2");

        // The I3 shape (root is obj 2): `{1, 2}` -> 3.
        let mut i3 = Objset::create(VDEV, DBLKSZ).expect("create");
        for obj in [1u64, 2] {
            i3.write(obj, 0, vec![0u8; DBLKSZ as usize], TXG, &a, &dev)
                .expect("seed skeleton object");
        }
        assert_eq!(i3.next_zoid(), 3, "root is obj 2 -> 3");

        // The golden C skeleton (master node + SA objects + root znode):
        // `{1, 32, 33, 34, 35, 36}` -> 37, never the colliding 2.
        let mut golden = Objset::create(VDEV, DBLKSZ).expect("create");
        for obj in [1u64, 32, 33, 34, 35, 36] {
            golden
                .write(obj, 0, vec![0u8; DBLKSZ as usize], TXG, &a, &dev)
                .expect("seed skeleton object");
        }
        assert_eq!(golden.next_zoid(), 37, "golden skeleton -> 37");
    }

    #[test]
    fn stats_reports_the_objset() {
        let os = Objset::create(VDEV, DBLKSZ).expect("create");
        let s = os.stats();
        assert_eq!(s.obj_type, ot::OBJSET as u64);
        assert!(!s.is_snapshot);
        assert_eq!(s.num_clones, 0);
        assert_eq!(s.origin, [0u8; 256]);
    }

    #[test]
    fn hold_rele_refcount() {
        let os = Objset::create(VDEV, DBLKSZ).expect("create");
        assert_eq!(os.holds(), 0);
        os.hold();
        os.hold();
        assert_eq!(os.holds(), 2);
        os.rele();
        assert_eq!(os.holds(), 1);
        os.rele();
        assert_eq!(os.holds(), 0);
    }

    #[test]
    fn open_missing_objset_is_not_found() {
        let a = arc();
        let dev = dev();
        let sb = DmuSuperblock::new(VDEV);
        assert!(
            matches!(Objset::open(sb, &a, 99, TXG, &dev), Err(Error::NotFound)),
            "opening an unregistered objset must fail"
        );
    }

    #[test]
    fn free_object_c_view_zeroes_the_array_slot() {
        // C `dnode_sync_free` zeroes a freed record's slot in the dnode-array
        // block (the `memset(dn_phys, 0)`). A stale `dn_type` left in a
        // re-hand-out slot skips C's `dnode_sync` first-alloc reset
        // (`dn_type == DMU_OT_NONE`) and trips the equal-level
        // `dnode_increase_indirection` oops (NOTES §8.4). This test verifies
        // the C-view free path zeroes the slot in place before dropping the
        // view — the re-pack does NOT re-pack a freed record (it is gone from
        // the registry), so the zero must happen at free time.
        use crate::chksum::ZioChecksum;
        use crate::dmu::phys::DNODE_ARRAY_BLOCK;
        use crate::io::blkptr::Dva;

        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let objid: u64 = 100;
        let slot = (objid % DNODES_PER_ARRAY_BLOCK) as usize;

        // A live dnode with data (so `free_all` has blocks to return).
        os.write(objid, 0, vec![0xAB; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");

        // The dnode-array block (16 KiB) at a known device offset, with the
        // object's record (type=DMU_OT_DNODE, nlevels=6 — the stale shape)
        // placed at its slot. Written **through the ARC** with the pool-default
        // Fletcher4 checksum (the production shape of a C-view array block,
        // `write_mos_block`): `sync_c_view_in_place`'s ARC read installs the
        // checksum transform (a C-view block's `checksum` byte is never `Off`),
        // so a bare `write_raw` (no valid digest) would verify as `Corrupt`.
        let array_off = 4u64 << 20;
        let mut block = vec![0u8; DNODE_ARRAY_BLOCK as usize];
        let mut rec = vec![0u8; DNODE_BYTES as usize];
        rec[0] = ot::DNODE; // dn_type = 10
        rec[2] = 6; // dn_nlevels = 6
        block[slot * DNODE_BYTES as usize..(slot + 1) * DNODE_BYTES as usize].copy_from_slice(&rec);

        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: DNODE_ARRAY_BLOCK,
            vdev: 0,
            offset: array_off,
            gang: false,
        };
        bp.lsize = DNODE_ARRAY_BLOCK;
        bp.psize = DNODE_ARRAY_BLOCK;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = ZioCompress::Off.as_u8();
        bp.birth_word = [0, 1]; // non-zero birth (C `buf_hash_insert` asserts it)
                                // The ARC key names the **array block** (index `objid /` DNODES_PER_ARRAY_BLOCK
                                // `) — the same key `sync_c_view_in_place` / `load_dnode` read at.
        let zb = Zbookmark::from_parts(os.id(), 0, 0, objid / DNODES_PER_ARRAY_BLOCK);
        let final_bp = a
            .write(zb, &bp, &block, TXG, &dev)
            .map_err(zio_err)
            .expect("arc write");

        // Register the C-view (the record now lives in the array slot).
        os.sb
            .c_views
            .insert((os.id(), objid), (*final_bp, slot as u64));

        // Free the object — the C-view branch must zero the slot in place.
        os.free_object(objid, TXG, &a, &dev)
            .expect("free_object (C-view)");

        // The slot in the on-disk array block is now clean zeros (the stale
        // dn_type/dn_nlevels are gone), while the block's other slots are
        // untouched.
        let block = read_raw(array_off, DNODE_ARRAY_BLOCK as usize, TXG, &dev).expect("read");
        let slot_bytes = &block[slot * DNODE_BYTES as usize..(slot + 1) * DNODE_BYTES as usize];
        assert!(
            slot_bytes.iter().all(|&b| b == 0),
            "freed C-view slot must be zeroed (stale dn_type would skip C's first-alloc reset)"
        );
        // The object is gone from the registry and the C-view is dropped.
        assert!(!os.sb.c_views.contains_key(&(os.id(), objid)));
    }

    // -- performance (write → read throughput on the shared-handle path) ----

    #[test]
    fn perf_write_read_throughput() {
        // 1000 sequential 4 KiB write+read round-trips through the shared
        // dnode (the audit §3 path: `Objset::write`/`read` against the
        // `Arc<Dnode>`). Objects hold up to 96 blocks (the C two-level
        // extent), so the writes spread across ~11 objects and exercise the
        // interior serialization too. Loose bound — this is a regression
        // detector (an O(N²) blowup or accidental re-copy), not a benchmark.
        const N: u64 = 1000;
        const PER_OBJ: u64 = 96; // the per-object block capacity
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let start = std::time::Instant::now();
        for i in 0..N {
            let objid = 200 + i / PER_OBJ;
            let blkid = i % PER_OBJ;
            os.write(objid, blkid, vec![i as u8; DBLKSZ as usize], TXG, &a, &dev)
                .unwrap_or_else(|e| panic!("write {objid}:{blkid}: {e:?}"));
        }
        for i in 0..N {
            let objid = 200 + i / PER_OBJ;
            let blkid = i % PER_OBJ;
            let back = os
                .read(objid, blkid, TXG, &a, &dev)
                .unwrap_or_else(|e| panic!("read {objid}:{blkid}: {e:?}"));
            assert_eq!(back[0], i as u8, "block content");
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{N} write+read pairs took {elapsed:?}"
        );
    }
}
