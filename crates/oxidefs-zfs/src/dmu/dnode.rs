//! # dnode — the DMU's allocation unit (C `dnode_t`)
//!
//! The per-object allocation state the rest of the DMU builds on
//! (port of `module/zfs/dnode.c` + the `dnode_sync` half of
//! `module/zfs/dnode_sync.c`): the on-disk [`DnodePhys`] (512 B, Layer 4
//! `phys`), the in-memory [`Bptree`] block map (the C `dn_dbufs` tree,
//! consolidated to the `(level, blkid) → BlkPtr` map), the C `dn_holds` /
//! `dn_tx_holds` refcounts, and the `dn_allocated_txg` / `dn_free_txg` /
//! dirty state that drives `dmu_tx` commit.
//!
//! ## The block model (MVP, PLAN §4.4)
//!
//! A full B-tree, capped at two levels:
//!
//! - **level 0** — data blocks (the object's `dblksz`), at most
//!   [`MAX_DATA_BLOCKS`] (96);
//! - **level 1** — interior blocks (`IND_BLOCKSIZE` = 4096 B = 32 blkptrs
//!   each), at most [`DN_MAX_NBLKPTR`] (3); the dnode tail holds the
//!   top-level blkptrs (`dn_blkptr[0..nblkptr]`).
//!
//! Level-0 blkids are *global*: the block under top-level slot `i`, child
//! slot `j` is blkid `i × 32 + j` (the C `dnode_next_offset_level`
//! `(blkid << epbs) + index` mapping, `epbs = 5`). Levels above 1 are
//! [`Error::NotSupported`].
//!
//! ## Commit (`dnode_sync`)
//!
//! [`Dnode::dnode_sync`] is the durability serialization point, driven by
//! `dmu_tx` commit (the C `dnode_sync`), in the **child-before-parent**
//! order that keeps a partial write crash-consistent:
//!
//! 1. each dirty **interior** block is re-serialized (its 32 child blkptrs)
//!    and written — the data blocks it points at were already written by the
//!    commit that ran before it;
//! 2. the top-level blkptrs are copied into the dnode tail
//!    (`dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used` refreshed);
//! 3. the dnode's 512-byte record (and, by the caller, the superblock) is
//!    written **last** — an old parent can never point at a new child.
//!
//! Data blocks themselves are written by the commit through
//! [`Dnode::sync_block`] (allocate pool space if the slot is a hole →
//! write-through ARC write → store the *final* blkptr in the bptree) — the
//! C `dbuf_write` + `dnode_alloc_block` pair, consolidated.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the block map, `core::sync::atomic` for the
//! refcounts, the kernel mutexes for the shared `Dmu` state — no `RefCell`,
//! no `std`.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::mem;
use core::sync::atomic::{AtomicUsize, Ordering};

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};

use crate::arc::ArcCache;
use crate::bptree::Bptree;
use crate::chksum::ZioChecksum;
use crate::compress::ZioCompress;
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, DNODE_MIN_SIZE, DN_MAX_NBLKPTR,
    DN_OLD_MAX_BONUSLEN,
};
use crate::dmu::space::{
    DmuSuperblock, IND_BLOCKPTRS, IND_BLOCKSIZE, MAX_DATA_BLOCKS, MAX_NLEVELS, MIN_BLKSIZE,
};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, Dva};
use crate::io::error::ZioError;
use crate::io::zio::ZioExecutor;

// ─────────────────────────────────────────────────────────────────────
// Object types (include/sys/dmu.h `dmu_object_type_t`)
// ─────────────────────────────────────────────────────────────────────

/// The C `DMU_OT_*` object type values (the `dmu_object_type_t` enum;
/// stored in `dn_type` / `dn_bonustype` on disk).
pub mod ot {
    /// `DMU_OT_NONE` — unallocated.
    pub const NONE: u8 = 0;
    /// `DMU_OT_OBJECT_DIRECTORY` — ZAP.
    pub const OBJECT_DIRECTORY: u8 = 1;
    /// `DMU_OT_OBJECT_ARRAY` — UINT64.
    pub const OBJECT_ARRAY: u8 = 2;
    /// `DMU_OT_PACKED_NVLIST` — UINT8 (XDR by nvlist_pack/unpack).
    pub const PACKED_NVLIST: u8 = 3;
    /// `DMU_OT_PACKED_NVLIST_SIZE` — UINT64.
    pub const PACKED_NVLIST_SIZE: u8 = 4;
    /// `DMU_OT_BPOBJ` — UINT64.
    pub const BPOBJ: u8 = 5;
    /// `DMU_OT_BPOBJ_HDR` — UINT64.
    pub const BPOBJ_HDR: u8 = 6;
    /// `DMU_OT_SPACE_MAP_HEADER` — UINT64.
    pub const SPACE_MAP_HEADER: u8 = 7;
    /// `DMU_OT_SPACE_MAP` — UINT64.
    pub const SPACE_MAP: u8 = 8;
    /// `DMU_OT_INTENT_LOG` — UINT64.
    pub const INTENT_LOG: u8 = 9;
    /// `DMU_OT_DNODE` — DNODE.
    pub const DNODE: u8 = 10;
    /// `DMU_OT_OBJSET` — OBJSET.
    pub const OBJSET: u8 = 11;
    /// `DMU_OT_DSL_DIR` — UINT64.
    pub const DSL_DIR: u8 = 12;
    /// `DMU_OT_DSL_DIR_CHILD_MAP` — ZAP.
    pub const DSL_DIR_CHILD_MAP: u8 = 13;
    /// `DMU_OT_DSL_DS_SNAP_MAP` — ZAP.
    pub const DSL_DS_SNAP_MAP: u8 = 14;
    /// `DMU_OT_DSL_PROPS` — ZAP.
    pub const DSL_PROPS: u8 = 15;
    /// `DMU_OT_DSL_DATASET` — UINT64.
    pub const DSL_DATASET: u8 = 16;
    /// `DMU_OT_ZNODE` — ZNODE.
    pub const ZNODE: u8 = 17;
    /// `DMU_OT_OLDACL` — old ACL.
    pub const OLDACL: u8 = 18;
    /// `DMU_OT_PLAIN_FILE_CONTENTS` — UINT8.
    pub const PLAIN_FILE_CONTENTS: u8 = 19;
    /// `DMU_OT_DIRECTORY_CONTENTS` — ZAP.
    pub const DIRECTORY_CONTENTS: u8 = 20;
    /// `DMU_OT_MASTER_NODE` — ZAP.
    pub const MASTER_NODE: u8 = 21;
    /// `DMU_OT_UNLINKED_SET` — ZAP.
    pub const UNLINKED_SET: u8 = 22;
    /// `DMU_OT_ZVOL` — UINT8.
    pub const ZVOL: u8 = 23;
    /// `DMU_OT_ZVOL_PROP` — ZAP.
    pub const ZVOL_PROP: u8 = 24;
    /// `DMU_OT_PLAIN_OTHER` — UINT8.
    pub const PLAIN_OTHER: u8 = 25;
    /// `DMU_OT_UINT64_OTHER` — UINT64.
    pub const UINT64_OTHER: u8 = 26;
    /// `DMU_OT_ZAP_OTHER` — ZAP.
    pub const ZAP_OTHER: u8 = 27;
    /// `DMU_OT_ERROR_LOG` — ZAP.
    pub const ERROR_LOG: u8 = 28;
    /// `DMU_OT_SPA_HISTORY` — UINT8.
    pub const SPA_HISTORY: u8 = 29;
    /// `DMU_OT_SPA_HISTORY_OFFSETS` — spa_his_phys_t.
    pub const SPA_HISTORY_OFFSETS: u8 = 30;
    /// `DMU_OT_POOL_PROPS` — ZAP.
    pub const POOL_PROPS: u8 = 31;
    /// `DMU_OT_DSL_PERMS` — ZAP.
    pub const DSL_PERMS: u8 = 32;
    /// `DMU_OT_ACL` — ACL.
    pub const ACL: u8 = 33;
    /// `DMU_OT_SYSACL` — SYSACL.
    pub const SYSACL: u8 = 34;
    /// `DMU_OT_FUID` — FUID table (packed nvlist UINT8).
    pub const FUID: u8 = 35;
    /// `DMU_OT_FUID_SIZE` — FUID table size (UINT64).
    pub const FUID_SIZE: u8 = 36;
    /// `DMU_OT_NEXT_CLONES` — ZAP.
    pub const NEXT_CLONES: u8 = 37;
    /// `DMU_OT_SCAN_QUEUE` — ZAP.
    pub const SCAN_QUEUE: u8 = 38;
    /// `DMU_OT_USERGROUP_USED` — ZAP.
    pub const USERGROUP_USED: u8 = 39;
    /// `DMU_OT_USERGROUP_QUOTA` — ZAP.
    pub const USERGROUP_QUOTA: u8 = 40;
    /// `DMU_OT_USERREFS` — ZAP.
    pub const USERREFS: u8 = 41;
    /// `DMU_OT_DDT_ZAP` — ZAP.
    pub const DDT_ZAP: u8 = 42;
    /// `DMU_OT_DDT_STATS` — ZAP.
    pub const DDT_STATS: u8 = 43;
    /// `DMU_OT_SA` — system attribute layout.
    pub const SA: u8 = 44;
    /// `DMU_OT_SA_MASTER_NODE` — ZAP.
    pub const SA_MASTER_NODE: u8 = 45;
    /// `DMU_OT_SA_ATTR_REGISTRATION` — ZAP.
    pub const SA_ATTR_REGISTRATION: u8 = 46;
    /// `DMU_OT_SA_ATTR_LAYOUTS` — ZAP.
    pub const SA_ATTR_LAYOUTS: u8 = 47;
    /// `DMU_OT_SCAN_XLATE` — ZAP.
    pub const SCAN_XLATE: u8 = 48;
    /// `DMU_OT_DEDUP` — a fake dedup bp (ddt_bp_create).
    pub const DEDUP: u8 = 49;
    /// `DMU_OT_DEADLIST` — ZAP.
    pub const DEADLIST: u8 = 50;
    /// `DMU_OT_DEADLIST_HDR` — UINT64.
    pub const DEADLIST_HDR: u8 = 51;
    /// `DMU_OT_DSL_CLONES` — ZAP.
    pub const DSL_CLONES: u8 = 52;
    /// `DMU_OT_BPOBJ_SUBOBJ` — UINT64.
    pub const BPOBJ_SUBOBJ: u8 = 53;
    /// `DMU_OT_NUMTYPES` — the count (not a valid type).
    pub const NUMTYPES: u8 = 54;
}

/// `SPA_MAXBLOCKSIZE` — the largest data block (1 MiB, `include/sys/spa.h`).
pub const SPA_MAXBLOCKSIZE: u64 = 1 << 20;

/// Map a Layer-1 ZIO error onto the crate-wide error (the DMU's boundary:
/// the C `zio_error` → errno translation at `dmu_buf_write` /
/// `dbuf_read`).
pub(crate) fn zio_err(err: ZioError) -> Error {
    match err {
        ZioError::BadChecksum | ZioError::Redacted | ZioError::Stale => Error::Corrupt,
        ZioError::Io | ZioError::NoMem | ZioError::Intr | ZioError::NameTooLong => Error::Io,
        ZioError::Again => Error::TemporarilyUnavailable,
        ZioError::Faulted | ZioError::NoXio | ZioError::NoDev => Error::DeviceNotFound,
        // Unreachable via `?` (callers check `is_ok` first) — never a silent
        // success.
        ZioError::Ok => Error::Internal,
    }
}

// ─────────────────────────────────────────────────────────────────────
// Dnode — the C `dnode_t`
// ─────────────────────────────────────────────────────────────────────

/// The DMU allocation unit (the C `dnode_t`, `include/sys/dnode.h`): the
/// on-disk dnode plus its in-memory block map and refcounts.
///
/// One per object in an objset; held through the `Objset`'s object registry
/// (the C `os_dnodes` AVL tree). `Send + Sync`: the refcounts are atomics
/// and the rest is owned data guarded by the caller's locks (PLAN §4.7
/// lock order: pool → objset → dnode → dbuf).
pub struct Dnode {
    /// The objset id (the C `dn_objset`, kept as an id for bookmarks).
    pub objset: u64,
    /// The object id (the C `dn_object`).
    pub objid: u64,
    /// The on-disk dnode (the C `dn_phys`).
    pub phys: DnodePhys,
    /// The in-memory `(level, blkid) → BlkPtr` block map (the C `dn_dbufs`
    /// tree, consolidated into the [`Bptree`]).
    pub bptree: Bptree,
    /// The dnode's offset within the vdev (from the pool allocator).
    pub dnode_offset: u64,
    /// The txg that allocated / reallocated this dnode (the C
    /// `dn_allocated_txg`).
    pub allocated_txg: Txg,
    /// The txg the dnode is being freed at (the C `dn_free_txg`;
    /// [`Txg::INITIAL`] = not freeing).
    pub free_txg: Txg,
    /// Open holds (the C `dn_holds` refcount).
    holds: AtomicUsize,
    /// Transaction holds (the C `dn_tx_holds` refcount).
    tx_holds: AtomicUsize,
    /// Dirty in the open context (the C `dn_dirtycnt != 0`).
    dirty: bool,
}

impl Dnode {
    // -- construction (C `dnode_create`) --------------------------------

    /// A fresh, unallocated dnode (C `dnode_create`; [`Self::allocate`] not
    /// yet called).
    #[must_use]
    pub fn new(objset: u64, objid: u64, dnode_offset: u64) -> Self {
        Self {
            objset,
            objid,
            phys: DnodePhys::zeroed(),
            bptree: Bptree::new(),
            dnode_offset,
            allocated_txg: Txg::INITIAL,
            free_txg: Txg::INITIAL,
            holds: AtomicUsize::new(0),
            tx_holds: AtomicUsize::new(0),
            dirty: false,
        }
    }

    /// Load an existing dnode from its on-disk record (C `dnode_create`).
    ///
    /// The block map starts **empty** — call [`Self::load_blocks`] (which
    /// reads the top-level blocks) before reading or writing data.
    #[must_use]
    pub fn from_phys(objset: u64, objid: u64, dnode_offset: u64, phys: DnodePhys) -> Self {
        Self {
            objset,
            objid,
            phys,
            bptree: Bptree::new(),
            dnode_offset,
            // A committed value: this dnode is *not* newly allocated in any
            // in-flight txg (the C `dn_allocated_txg` = the open txg).
            allocated_txg: Txg::MINIMUM,
            free_txg: Txg::INITIAL,
            holds: AtomicUsize::new(0),
            tx_holds: AtomicUsize::new(0),
            dirty: false,
        }
    }

    // -- holds / refcounts (C `dnode_add_ref` / `dnode_rele`) -----------

    /// Take an open hold (C `dnode_add_ref`).
    pub fn hold(&self) {
        self.holds.fetch_add(1, Ordering::SeqCst);
    }

    /// Release an open hold (C `dnode_rele`).
    ///
    /// # Panics
    ///
    /// On a double release (a programming error — the C `del_reference`
    /// `PANIC`s too).
    pub fn rele(&self) {
        let prev = self.holds.fetch_sub(1, Ordering::SeqCst);
        assert!(prev >= 1, "dnode {} double rele", self.objid);
    }

    /// The open hold count (C `zfs_refcount_count(&dn->dn_holds)`).
    #[must_use]
    pub fn holds(&self) -> usize {
        self.holds.load(Ordering::SeqCst)
    }

    /// Take a transaction hold (C `dnode_add_ref` with a `dmu_tx_t` tag).
    pub fn tx_hold(&self) {
        self.tx_holds.fetch_add(1, Ordering::SeqCst);
    }

    /// Release a transaction hold (C `dnode_remove_ref`).
    ///
    /// # Panics
    ///
    /// On a double release.
    pub fn tx_rele(&self) {
        let prev = self.tx_holds.fetch_sub(1, Ordering::SeqCst);
        assert!(prev >= 1, "dnode {} double tx_rele", self.objid);
    }

    /// The transaction hold count.
    #[must_use]
    pub fn tx_holds(&self) -> usize {
        self.tx_holds.load(Ordering::SeqCst)
    }

    /// Whether the dnode may be evicted (C: no refs at all).
    #[must_use]
    pub fn can_evict(&self) -> bool {
        self.holds() == 0 && self.tx_holds() == 0
    }

    // -- dirty state (C `dnode_setdirty` / `dnode_is_dirty`) ------------

    /// Mark the dnode dirty in the open context (C `dnode_setdirty`).
    pub fn set_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether the dnode is dirty (C `dnode_is_dirty`).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Clear the dirty state (C: after the txg's `dnode_sync`).
    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    // -- allocation (C `dnode_allocate` / `dnode_reallocate`) -----------

    /// Allocate a fresh dnode (C `dnode_allocate`): set the type, block
    /// size, bonus, and the derived `dn_nblkptr` (the C formula
    /// `MIN(DN_MAX_NBLKPTR, 1 + (bonus_space − bonuslen) / sizeof(blkptr))`).
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — the dnode is already allocated;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus.
    pub fn allocate(
        &mut self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
    ) -> OxideResult<()> {
        if self.phys.dn_type != ot::NONE {
            return Err(Error::AlreadyExists);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        self.phys.dn_type = ot;
        self.phys.set_dblksz(dblksz);
        self.phys.dn_nlevels = 1; // corrected by `dnode_sync` as blocks land
        self.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize) as u8;
        self.phys.dn_bonustype = bonustype;
        self.phys.set_bonuslen(bonuslen);
        self.phys.dn_checksum = ZioChecksum::Inherit.as_u8();
        self.phys.dn_compress = ZioCompress::Inherit.as_u8();
        self.allocated_txg = txg;
        self.dirty = true;
        Ok(())
    }

    /// Reallocate a dnode's attributes (C `dnode_reallocate`).
    ///
    /// MVP: only while the object has **no** data blocks (the C constraint,
    /// minus its dirty-first-block tolerance).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the dnode is not allocated;
    /// - [`Error::NotSupported`] — it has data blocks;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus.
    pub fn reallocate(
        &mut self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
    ) -> OxideResult<()> {
        if self.phys.dn_type == ot::NONE {
            return Err(Error::NotFound);
        }
        if !self.bptree.is_empty() {
            return Err(Error::NotSupported);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        self.phys.dn_type = ot;
        self.phys.set_dblksz(dblksz);
        self.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize) as u8;
        self.phys.dn_bonustype = bonustype;
        self.phys.set_bonuslen(bonuslen);
        self.allocated_txg = txg;
        self.dirty = true;
        Ok(())
    }

    fn validate_attributes(ot: u8, dblksz: u64, bonustype: u8, bonuslen: u16) -> OxideResult<()> {
        if ot >= ot::NUMTYPES {
            return Err(Error::InvalidArgument);
        }
        if dblksz < MIN_BLKSIZE || dblksz > SPA_MAXBLOCKSIZE || dblksz % MIN_BLKSIZE != 0 {
            return Err(Error::InvalidArgument);
        }
        if bonuslen as usize > DN_OLD_MAX_BONUSLEN {
            return Err(Error::InvalidArgument);
        }
        // The C `dnode_allocate` ASSERT: the bonus type/length pairing.
        // (`SA` with zero length is the attribute-layout case; every other
        // bonus type carries a non-zero bonus.)
        let bonus_ok = bonustype == ot::NONE
            || (bonustype == ot::SA && bonuslen == 0)
            || (bonustype != ot::NONE && bonustype != ot::SA && bonuslen != 0);
        if !bonus_ok {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    /// The C `dn_nblkptr` formula: how many top-level blkptr slots a
    /// `bonuslen`-byte bonus leaves (a 512-byte dnode, no extra slots).
    const fn nblkptr_for_bonus(bonuslen: usize) -> usize {
        let bonus_space = DN_OLD_MAX_BONUSLEN;
        let extra = (bonus_space - bonuslen) / mem::size_of::<BlkPtrRaw>();
        if extra >= DN_MAX_NBLKPTR - 1 {
            DN_MAX_NBLKPTR
        } else {
            1 + extra
        }
    }

    // -- attribute setters (C `dnode_setbonuslen` / `_setbonus_type` /
    //     `dnode_setdblksz` / `dnode_rm_spill`) --------------------------

    /// Set the bonus length (C `dnode_setbonuslen`); the dropped tail is
    /// zeroed.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `len` exceeds [`DN_OLD_MAX_BONUSLEN`].
    pub fn set_bonuslen(&mut self, len: u16) -> OxideResult<()> {
        if len as usize > DN_OLD_MAX_BONUSLEN {
            return Err(Error::InvalidArgument);
        }
        if (len as usize) < self.phys.dn_bonuslen as usize {
            for b in self.phys.bonus_mut()[len as usize..].iter_mut() {
                *b = 0;
            }
        }
        self.phys.set_bonuslen(len);
        self.dirty = true;
        Ok(())
    }

    /// Set the bonus (`sa`) layout type (C `dnode_setbonus_type`).
    pub fn set_bonus_type(&mut self, typ: u8) {
        self.phys.set_bonus_type(typ);
        self.dirty = true;
    }

    /// Set the data block size (C `dnode_setdblksz`, gated like C
    /// `dnode_set_blksz`: no blocks allocated yet).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad size;
    /// - [`Error::NotSupported`] — blocks are already allocated.
    pub fn set_dblksz(&mut self, bytes: u64) -> OxideResult<()> {
        if bytes < MIN_BLKSIZE || bytes > SPA_MAXBLOCKSIZE || bytes % MIN_BLKSIZE != 0 {
            return Err(Error::InvalidArgument);
        }
        if !self.bptree.is_empty() {
            return Err(Error::NotSupported);
        }
        self.phys.set_dblksz(bytes);
        self.dirty = true;
        Ok(())
    }

    /// Remove the spill slot (C `dnode_rm_spill`).
    pub fn rm_spill(&mut self) {
        self.phys.rm_spill();
        self.dirty = true;
    }

    // -- block map (C `dnode_alloc_block` / `dnode_free`) ---------------

    /// Reserve a block slot at `(level, blkid)` (C `dnode_alloc_block`),
    /// promoting the tree to two levels when needed (the C
    /// `dnode_increase_indirection`):
    ///
    /// - while the tree is one level, blkids `0..DN_MAX_NBLKPTR` are held
    ///   **directly** in the dnode tail (level-0 slots only);
    /// - blkid `≥ DN_MAX_NBLKPTR` promotes the tree: its top-level ancestor
    ///   slot (`blkid / 32`) is added and the existing data blocks become
    ///   its children (the coordinates are unchanged — the interior block
    ///   simply re-serializes them).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — above level 1;
    /// - [`Error::InvalidArgument`] — the blkid is out of range;
    /// - [`Error::NoSpaceLeft`] — the two-level extent is full (96 blocks).
    pub fn alloc_block(&mut self, level: u64, blkid: u64) -> OxideResult<()> {
        if level + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        match level {
            0 => {
                if blkid >= MAX_DATA_BLOCKS {
                    return Err(Error::InvalidArgument);
                }
                let promoted = self.bptree.top_level() >= 1;
                if !promoted && blkid < DN_MAX_NBLKPTR as u64 {
                    // One-level tree: the dnode tail holds this blkptr
                    // directly (no interior block).
                    if !self.bptree.contains(0, blkid) {
                        self.bptree.insert(0, blkid, BlkPtr::ZERO);
                    }
                } else {
                    // Two-level tree (or the promotion just now): the top
                    // slot + the child.
                    let top = blkid / IND_BLOCKPTRS;
                    if top >= DN_MAX_NBLKPTR as u64 {
                        return Err(Error::NoSpaceLeft);
                    }
                    if !self.bptree.contains(1, top) {
                        self.bptree.insert(1, top, BlkPtr::ZERO);
                    }
                    if !self.bptree.contains(0, blkid) {
                        if self.bptree.level_maxblkid(0) + 1 >= MAX_DATA_BLOCKS {
                            return Err(Error::NoSpaceLeft);
                        }
                        self.bptree.insert(0, blkid, BlkPtr::ZERO);
                    }
                }
            }
            1 => {
                if blkid >= DN_MAX_NBLKPTR as u64 {
                    return Err(Error::InvalidArgument);
                }
                if !self.bptree.contains(1, blkid) {
                    self.bptree.insert(1, blkid, BlkPtr::ZERO);
                }
            }
            _ => return Err(Error::NotSupported),
        }
        Ok(())
    }

    /// Free every allocated block (C `dnode_free` + the `dnode_sync_free`
    /// collection): return the on-disk blocks to release to the pool and
    /// empty the block map. The caller (the tx) frees the space and marks
    /// the object's dnode record for the zeroed sync.
    pub fn free_all(&mut self, txg: Txg) -> Vec<(u64, u64)> {
        let mut freed = Vec::new();
        for (_, _, bp) in self.bptree.iter() {
            if !bp.is_hole() {
                freed.push((bp.blk_dva[0].offset, Self::block_size(bp)));
            }
        }
        self.bptree.clear();
        self.free_txg = txg;
        self.dirty = true;
        freed
    }

    /// Free the data blocks that fall in `[off, off + len)` (C
    /// `dnode_free_range`, MVP: whole blocks; the dmu layer zeroes the
    /// partial head/tail blocks through `dbuf` writes first). Returns the
    /// on-disk blocks to release and leaves the freed slots as holes (the
    /// extent — and any containing interior block — survives).
    pub fn free_range(&mut self, off: u64, len: u64) -> Vec<(u64, u64)> {
        let blksz = self.phys.dblksz();
        let mut freed = Vec::new();
        if blksz == 0 || len == 0 {
            return freed;
        }
        let first = off / blksz;
        let last = (off + len - 1) / blksz;
        for blkid in first..=last.min(self.bptree.level_maxblkid(0)) {
            if let Some(bp) = self.bptree.get(0, blkid) {
                if !bp.is_hole() {
                    freed.push((bp.blk_dva[0].offset, Self::block_size(bp)));
                    self.bptree.set(0, blkid, BlkPtr::ZERO);
                    // The containing interior block now needs a rewrite
                    // (its child slot became a hole) — make sure the slot
                    // exists as a hole for the (re)serialization (only in a
                    // two-level tree; a one-level dnode needs no interior).
                    let top = blkid / IND_BLOCKPTRS;
                    if self.bptree.top_level() >= 1 && !self.bptree.contains(1, top) {
                        self.bptree.insert(1, top, BlkPtr::ZERO);
                    }
                }
            }
        }
        self.dirty = true;
        freed
    }

    /// The physical size a blkptr occupies (C `bp_get_dsize`).
    const fn block_size(bp: &BlkPtr) -> u64 {
        if bp.psize != 0 {
            bp.psize
        } else {
            bp.lsize
        }
    }

    // -- queries (C `dnode_next_offset` / `dnused`) ----------------------

    /// The object's used space (C `dnode_space`): the sum of the
    /// allocated (non-hole) blocks' physical sizes, plus the bonus.
    #[must_use]
    pub fn space(&self, include_children: bool) -> u64 {
        let mut s = 0u64;
        if include_children {
            for (_, _, bp) in self.bptree.iter() {
                if !bp.is_hole() {
                    s += Self::block_size(bp);
                }
            }
        }
        s + self.phys.dn_bonuslen as u64
    }

    /// The next hole (unallocated or freed block) at or after `offset`
    /// (C `dnode_next_offset` with `DNODE_FIND_HOLE`; past the end returns
    /// the aligned offset).
    #[must_use]
    pub fn next_offset(&self, offset: u64) -> u64 {
        let blksz = self.phys.dblksz();
        if blksz == 0 {
            return offset;
        }
        let maxblkid = self.bptree.level_maxblkid(0);
        let mut blkid = offset / blksz;
        loop {
            if blkid > maxblkid {
                return blkid * blksz; // past the extent: a hole
            }
            match self.bptree.get(0, blkid) {
                Some(bp) if bp.is_hole() => return blkid * blksz,
                None => return blkid * blksz, // unallocated slot: a hole
                Some(_) => blkid += 1,
            }
        }
    }

    /// The object's extent in bytes: `maxblkid + 1` data blocks (C
    /// `dnode_max_offset`, 0 for an empty object).
    #[must_use]
    pub fn max_offset(&self) -> u64 {
        let blksz = self.phys.dblksz();
        if blksz == 0 || self.bptree.is_empty() {
            return 0;
        }
        (self.bptree.level_maxblkid(0) + 1) * blksz
    }

    /// The next allocated blkid at `level` at or after `blkid` (C
    /// `dnode_get_next_blkid`, forward search).
    #[must_use]
    pub fn get_next_blkid(&self, level: u64, blkid: u64) -> Option<u64> {
        let mut found = None;
        self.bptree.iterate(|lvl, id, _| {
            if lvl == level && id >= blkid {
                found = Some(id);
                false
            } else {
                true
            }
        });
        found
    }

    /// Whether the dnode is allocated (has a type) (C: `dn_type !=
    /// DMU_OT_NONE`).
    #[must_use]
    pub fn is_allocated(&self) -> bool {
        self.phys.dn_type != ot::NONE
    }

    /// Whether the dnode is being freed in an in-flight txg (C
    /// `dn_free_txg != 0`).
    #[must_use]
    pub fn is_freeing(&self) -> bool {
        self.free_txg != Txg::INITIAL
    }

    /// Whether this is a first-time allocation in the open context (C
    /// `dn_allocated_txg == tx->tx_txg` in `dnode_sync`).
    #[must_use]
    pub fn is_fresh_alloc(&self, txg: Txg) -> bool {
        self.allocated_txg == txg
    }

    /// The `Zbookmark` of block `(level, blkid)` of this object (the C
    /// `ZB(os, dn->dn_object, level, blkid)`).
    #[must_use]
    pub fn bookmark(&self, level: u64, blkid: u64) -> Zbookmark {
        Zbookmark::from_parts(self.objset, self.objid, level, blkid)
    }

    /// The top-level (`dn_blkptr` slot) that contains level-0 block `blkid`
    /// (the C `(blkid << epbs)` with `epbs = log2(32)`).
    #[must_use]
    pub const fn top_of(blkid: u64) -> u64 {
        blkid / IND_BLOCKPTRS
    }

    // -- the commit path (C `dnode_sync` + `dbuf_write`) ----------------

    /// Write a dirty block (C `dbuf_write` + `dnode_alloc_block`,
    /// consolidated): if the slot is a hole, allocate pool space for it;
    /// drive the write-through ARC write; store the **final** blkptr in the
    /// bptree. The caller passes the block's full bytes (a data block's
    /// `dblksz`, or an interior block's `IND_BLOCKSIZE`).
    ///
    /// The returned blkptr is the one to trust (resolved `psize` /
    /// checksum).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is exhausted; the mapped ZIO error
    /// otherwise (see [`zio_err`]).
    pub fn sync_block(
        &mut self,
        level: u64,
        blkid: u64,
        data: &[u8],
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        let lsize = data.len() as u64;
        let zb = self.bookmark(level, blkid);
        let prev = self
            .bptree
            .get(level, blkid)
            .copied()
            .unwrap_or(BlkPtr::ZERO);
        let offset = if prev.is_hole() {
            sb.alloc_block(lsize)?
        } else {
            prev.blk_dva[0].offset
        };
        // The MVP write blkptr: an uncompressible, Fletcher4-verified block
        // (the ARC's `install_transforms` must resolve both).
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: lsize,
            vdev: 0,
            offset,
            gang: false,
        };
        bp.lsize = lsize;
        bp.psize = lsize;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = ZioCompress::Off.as_u8();
        bp.level = level as u8;
        let final_bp = arc.write(zb, &bp, data, txg, executor).map_err(zio_err)?;
        self.bptree.set(level, blkid, final_bp);
        Ok(final_bp)
    }

    /// Serialize the block map into the on-disk dnode (C `dnode_sync`):
    ///
    /// 1. re-write every **dirty** interior block (its 32 child blkptrs,
    ///    child level before parent — the data blocks were already written);
    /// 2. copy the top-level blkptrs into the dnode tail and refresh
    ///    `dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used`;
    ///
    /// The caller writes the dnode's 512-byte record (and the superblock)
    /// **after** this returns — never before.
    ///
    /// `dirty` is the set of `(level, blkid)` blocks this txg touched
    /// (the C `dn_dirty_records` list).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the tree exceeds two levels;
    /// - [`Error::NoSpaceLeft`] / the mapped ZIO error on a write failure.
    pub fn dnode_sync(
        &mut self,
        dirty: &BTreeSet<(u64, u64)>,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if self.bptree.is_empty() {
            // No blocks: a zeroed extent (C: a freeing dnode syncs to
            // `dn_nlevels == 0`).
            self.phys.dn_nlevels = 0;
            self.phys.dn_nblkptr = 0;
            self.phys.clear_blocks();
            self.phys.dn_maxblkid = 0;
            self.phys.dn_used = self.space(true);
            return Ok(());
        }

        let top = self.bptree.top_level();
        if top + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }

        // 1) the interior blocks, child level before parent.
        for level in 1..=top {
            let maxblk = self.bptree.level_maxblkid(level);
            for i in 0..=maxblk {
                if !dirty.contains(&(level, i)) {
                    continue; // an untouched interior block stays on disk
                }
                let mut buf = [0u8; IND_BLOCKSIZE as usize];
                for j in 0..IND_BLOCKPTRS {
                    let cbid = i * IND_BLOCKPTRS + j;
                    let cbp = self
                        .bptree
                        .get(level - 1, cbid)
                        .copied()
                        .unwrap_or(BlkPtr::ZERO);
                    let raw = blkptr_raw_to_bytes(&cbp.to_raw());
                    let off = (j as usize) * mem::size_of::<BlkPtrRaw>();
                    buf[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
                }
                self.sync_block(level, i, &buf, sb, arc, txg, executor)?;
            }
        }

        // 2) the top-level blkptrs into the dnode tail.
        self.phys.dn_nlevels = (top + 1) as u8;
        let maxblk_top = self.bptree.level_maxblkid(top);
        let ntop = (maxblk_top + 1).min(DN_MAX_NBLKPTR as u64) as usize;
        for i in 0..ntop {
            let bp = self
                .bptree
                .get(top, i as u64)
                .copied()
                .unwrap_or(BlkPtr::ZERO);
            self.phys.set_blkptr(i, bp);
        }
        self.phys.dn_nblkptr = ntop as u8;

        // 3) the accounting fields (C `dnode_sync`).
        self.phys.dn_maxblkid = self.bptree.level_maxblkid(0);
        self.phys.dn_used = self.space(true);
        Ok(())
    }

    // -- load path (C `dnode_hold` + the `dbuf` reads) -------------------

    /// Load the block map from disk (C `dnode_hold_impl` + the top-level
    /// `dbuf_read`s): materialize every `(level, blkid) → BlkPtr` the
    /// on-disk dnode references. Must run right after [`Self::from_phys`],
    /// before any read/write.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — more than two levels on disk;
    /// - [`Error::Corrupt`] — a top-level block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn load_blocks(
        &mut self,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if self.phys.dn_nlevels == 0 || self.phys.dn_nblkptr == 0 {
            return Ok(()); // an empty object
        }
        if self.phys.dn_nlevels > MAX_NLEVELS {
            return Err(Error::NotSupported);
        }
        let top = self.phys.dn_nlevels as u64 - 1;
        let nblkptr = self.phys.dn_nblkptr as usize;
        let maxblkid = self.phys.dn_maxblkid;
        for i in 0..nblkptr {
            let bp = self.phys.blkptr(i);
            self.bptree.insert(top, i as u64, bp);
            if top > 0 && !bp.is_hole() {
                let zb = self.bookmark(top, i as u64);
                let data = arc.read(zb, &bp, txg, executor).map_err(zio_err)?;
                if data.len() != IND_BLOCKSIZE as usize {
                    return Err(Error::Corrupt);
                }
                for j in 0..IND_BLOCKPTRS as usize {
                    let cbid = i as u64 * IND_BLOCKPTRS + j as u64;
                    if cbid > maxblkid {
                        continue; // beyond the on-disk extent: unallocated
                    }
                    let off = j * mem::size_of::<BlkPtrRaw>();
                    let raw = blkptr_raw_from_bytes(&data[off..off + mem::size_of::<BlkPtrRaw>()]);
                    self.bptree.insert(0, cbid, BlkPtr::from_raw(raw));
                }
            }
        }
        Ok(())
    }
}

impl Dnode {
    /// Whether a `space`-byte write can be claimed from the dnode's
    /// already-allocated region (C `dnode_tryclaim`, MVP: the quota
    /// accounting is deferred, so the claim always succeeds — the check is
    /// whether the write is an *overwrite* (fits in the used space) or a
    /// large write (the C `2 × SPA_MAXBLOCKSIZE` shortcut)).
    #[must_use]
    pub fn try_claim(&self, space: u64) -> bool {
        if space == 0 {
            return true;
        }
        if space > 2 * SPA_MAXBLOCKSIZE {
            return true;
        }
        self.space(true) >= space
    }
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
    use oxidefs_core::Txg;

    const OS: u64 = 1;
    const OBJ: u64 = 10;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device

    /// A recording executor: the in-memory device (a [`MockExecutor`]) plus
    /// the write offsets in order (the commit-order assertions).
    struct Rec {
        inner: MockExecutor,
        writes: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    }

    impl Rec {
        fn new(len: usize) -> Self {
            Self {
                inner: MockExecutor::new(len),
                writes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        fn mem(&self) -> Vec<u8> {
            self.inner.memory().lock().clone()
        }
        fn writes(&self) -> Vec<u64> {
            self.writes.lock().expect("writes lock").clone()
        }
    }

    impl ZioExecutor for Rec {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.inner.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            let off = zio.offset();
            let res = self.inner.write(zio);
            if res.is_ok() {
                self.writes.lock().expect("writes lock").push(off);
            }
            res
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.inner.flush()
        }
    }

    /// A scratch pool: a superblock + ARC + executor (the test stand-in for
    /// the `Dmu` context).
    fn pool() -> (DmuSuperblock, ArcCache, Rec) {
        let sb = DmuSuperblock::new(VDEV);
        let arc = ArcCache::new(64 << 20);
        let rec = Rec::new(VDEV as usize);
        (sb, arc, rec)
    }

    /// Allocate + write `n` data blocks of `DBLKSZ` at blkids `0..n` (the
    /// tx commit body), then `dnode_sync`.
    fn write_n_blocks(
        dn: &mut Dnode,
        n: u64,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        rec: &Rec,
    ) -> OxideResult<()> {
        let mut dirty = BTreeSet::new();
        for blkid in 0..n {
            let data: Vec<u8> = (0..DBLKSZ as u32)
                .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
                .collect();
            dn.alloc_block(0, blkid)?;
            dirty.insert((0, blkid));
            // Only a two-level tree has interior blocks to rewrite.
            if dn.bptree.top_level() >= 1 {
                dirty.insert((1, Dnode::top_of(blkid)));
            }
            dn.sync_block(0, blkid, &data, sb, arc, TXG, rec)?;
        }
        dn.dnode_sync(&dirty, sb, arc, TXG, rec)
    }

    // -- refcounts -------------------------------------------------------

    #[test]
    fn refcounts_track_holds() {
        let dn = Dnode::new(OS, OBJ, 4096);
        assert_eq!(dn.holds(), 0);
        assert_eq!(dn.tx_holds(), 0);
        dn.hold();
        dn.hold();
        dn.tx_hold();
        assert_eq!(dn.holds(), 2);
        assert_eq!(dn.tx_holds(), 1);
        assert!(!dn.can_evict());
        dn.rele();
        dn.tx_rele();
        dn.rele();
        assert!(dn.can_evict());
    }

    #[test]
    #[should_panic(expected = "double rele")]
    fn double_rele_panics() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.hold();
        dn.rele();
        dn.rele();
    }

    // -- allocation / attributes -----------------------------------------

    #[test]
    fn allocate_validates_and_sets_phys() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert!(dn.is_allocated());
        assert_eq!(dn.phys.dn_type, ot::PLAIN_FILE_CONTENTS);
        assert_eq!(dn.phys.dblksz(), DBLKSZ);
        assert_eq!(dn.phys.dn_nlevels, 1);
        assert_eq!(dn.phys.dn_nblkptr, DN_MAX_NBLKPTR as u8); // no bonus → 3
        assert!(dn.is_dirty());
        assert_eq!(dn.allocated_txg, TXG);
        // C parity: double-allocate is rejected.
        assert_eq!(
            dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0),
            Err(Error::AlreadyExists)
        );
        assert_eq!(
            dn.allocate(TXG, ot::NONE, DBLKSZ, ot::NONE, 0),
            Err(Error::AlreadyExists)
        );

        let mut bad = Dnode::new(OS, OBJ, 4096);
        assert_eq!(
            bad.allocate(TXG, ot::PLAIN_FILE_CONTENTS, 256, ot::NONE, 0),
            Err(Error::InvalidArgument)
        ); // below the min block size
        assert_eq!(
            bad.allocate(TXG, 99, DBLKSZ, ot::NONE, 0),
            Err(Error::InvalidArgument)
        ); // bad type
        assert_eq!(
            bad.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 0),
            Err(Error::InvalidArgument)
        ); // non-SA bonus type needs a length
    }

    #[test]
    fn bonus_limits_nblkptr_like_c() {
        // The C formula: nblkptr = MIN(3, 1 + (320 − bonuslen) / 128).
        // A zero-length bonus means `bonustype == NONE` (a non-NONE bonus type
        // with length 0 is rejected by `validate_attributes`).
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert_eq!(dn.phys.dn_nblkptr, 3);

        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 128)
            .unwrap();
        assert_eq!(dn.phys.dn_nblkptr, 2);

        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 320)
            .unwrap();
        assert_eq!(dn.phys.dn_nblkptr, 1);
    }

    #[test]
    fn setbonuslen_zeroes_the_dropped_tail() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 320)
            .unwrap();
        dn.phys
            .bonus_mut()
            .copy_from_slice(&[0xAB; DN_OLD_MAX_BONUSLEN]);
        dn.set_bonuslen(128).unwrap();
        assert_eq!(dn.phys.dn_bonuslen, 128);
        assert_eq!(&dn.phys.bonus()[..128], &[0xAB; 128]);
        assert_eq!(&dn.phys.bonus()[128..], &[0u8; 192]); // tail zeroed
        assert_eq!(
            dn.set_bonuslen(DN_OLD_MAX_BONUSLEN as u16 + 1),
            Err(Error::InvalidArgument)
        );
    }

    #[test]
    fn setdblksz_gated_on_no_blocks() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        dn.set_dblksz(8192).unwrap();
        assert_eq!(dn.phys.dblksz(), 8192);
        dn.alloc_block(0, 0).unwrap();
        assert_eq!(dn.set_dblksz(512), Err(Error::NotSupported));
        assert_eq!(dn.set_dblksz(12345), Err(Error::InvalidArgument));
    }

    #[test]
    fn reallocate_requires_allocated_and_empty() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        assert_eq!(
            dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0),
            Err(Error::NotFound)
        );
        dn.allocate(TXG, ot::ZVOL, DBLKSZ, ot::NONE, 0).unwrap();
        dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0).unwrap();
        assert_eq!(dn.phys.dblksz(), 8192);
        dn.alloc_block(0, 0).unwrap();
        assert_eq!(
            dn.reallocate(TXG, ot::ZVOL, 512, ot::NONE, 0),
            Err(Error::NotSupported)
        );
    }

    // -- the block map ----------------------------------------------------

    #[test]
    fn alloc_block_maps_top_level_and_bounds() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        // Level 1 is out of the MVP.
        assert_eq!(dn.alloc_block(2, 0), Err(Error::NotSupported));
        // Blkid bounds.
        assert_eq!(
            dn.alloc_block(0, MAX_DATA_BLOCKS),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            dn.alloc_block(1, DN_MAX_NBLKPTR as u64),
            Err(Error::InvalidArgument)
        );
        // While the tree is one level, data blocks are held directly in the
        // dnode tail — no interior slots at all.
        for blkid in 0..3 {
            dn.alloc_block(0, blkid).unwrap();
            assert!(dn.bptree.contains(0, blkid));
            assert!(!dn.bptree.contains(1, 0));
        }
        assert_eq!(dn.bptree.count(), 3);
        // Blkid 3 promotes the tree (C `dnode_increase_indirection`): the
        // top slot enters the map; the existing coordinates are unchanged.
        dn.alloc_block(0, 3).unwrap();
        assert!(dn.bptree.contains(0, 3));
        assert!(dn.bptree.contains(1, 0));
        assert!(!dn.bptree.contains(1, 1));
        assert_eq!(dn.bptree.count(), 5); // 4 data + 1 interior
                                          // Block 32 lands under top slot 1.
        dn.alloc_block(0, 32).unwrap();
        assert!(dn.bptree.contains(1, 1));
        // Re-allocation is idempotent.
        dn.alloc_block(0, 5).unwrap();
        assert!(dn.bptree.contains(0, 5));
        // Fill level 0 up to the two-level extent (96 blocks).
        for blkid in 33..MAX_DATA_BLOCKS {
            dn.alloc_block(0, blkid).unwrap();
        }
        assert_eq!(dn.bptree.level_maxblkid(0), MAX_DATA_BLOCKS - 1);
        assert!(dn.bptree.contains(1, 2));
        assert!(dn.bptree.contains(0, MAX_DATA_BLOCKS - 1));
    }

    // -- the commit path ---------------------------------------------------

    #[test]
    fn sync_one_level_serializes_top_blkptrs() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&mut dn, 2, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.phys.dn_nlevels, 1);
        assert_eq!(dn.phys.dn_nblkptr, 2);
        let bp0 = dn.phys.blkptr(0);
        let bp1 = dn.phys.blkptr(1);
        assert!(!bp0.is_hole() && !bp1.is_hole());
        assert_eq!(bp0.lsize, DBLKSZ);
        // The space allocator is first-fit from DATA_START.
        let expect0 = crate::dmu::space::DATA_START;
        assert_eq!(bp0.blk_dva[0].offset, expect0);
        assert_eq!(bp1.blk_dva[0].offset, expect0 + DBLKSZ);
        // The accounting fields.
        assert_eq!(dn.phys.dn_maxblkid, 1);
        assert_eq!(dn.phys.dn_used, 2 * DBLKSZ);
        assert_eq!(dn.space(true), 2 * DBLKSZ);
    }

    #[test]
    fn sync_two_levels_writes_data_then_interior() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        // 33 data blocks → 2 interior blocks (top slots 0 and 1).
        write_n_blocks(&mut dn, 33, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.phys.dn_nlevels, 2);
        assert_eq!(dn.phys.dn_nblkptr, 2);
        assert_eq!(dn.phys.dn_maxblkid, 32);
        assert_eq!(dn.phys.dn_used, 33 * DBLKSZ + 2 * IND_BLOCKSIZE);

        // Commit order: the 33 data writes first, then the 2 interior
        // writes; with first-fit allocation the offsets are strictly
        // ascending (child-before-parent, PLAN §4.7).
        let w = rec.writes();
        assert_eq!(w.len(), 35);
        for pair in w.windows(2) {
            assert!(pair[0] < pair[1], "write order violated: {w:?}");
        }

        // The dnode tail points at the two interior blocks, whose on-disk
        // content holds the child blkptrs.
        let mem = rec.mem();
        for (i, top_bp) in [dn.phys.blkptr(0), dn.phys.blkptr(1)].iter().enumerate() {
            let off = top_bp.blk_dva[0].offset as usize;
            for j in 0..IND_BLOCKPTRS as usize {
                let offb = mem::size_of::<BlkPtrRaw>();
                let raw = blkptr_raw_from_bytes(&mem[off + j * offb..off + (j + 1) * offb]);
                let cbp = BlkPtr::from_raw(raw);
                let blkid = i as u64 * IND_BLOCKPTRS + j as u64;
                if blkid <= 32 {
                    let want = dn.bptree.get(0, blkid).unwrap();
                    assert_eq!(cbp, *want, "child blkid {blkid} in top {i}");
                } else {
                    assert!(cbp.is_hole());
                }
            }
        }
    }

    #[test]
    fn load_roundtrip_two_levels() {
        // Write + commit, then load a fresh dnode from the phys and check
        // the block map round-trips (the open path).
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&mut dn, 33, &mut sb, &arc, &rec).unwrap();
        let phys = dn.phys;
        let tree_before: Vec<(u64, u64, BlkPtr)> =
            dn.bptree.iter().map(|(l, b, bp)| (l, b, *bp)).collect();

        let mut dn2 = Dnode::from_phys(OS, OBJ, 8192, phys);
        assert!(dn2.bptree.is_empty());
        dn2.load_blocks(&arc, TXG, &rec).unwrap();

        let tree_after: Vec<(u64, u64, BlkPtr)> =
            dn2.bptree.iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        assert_eq!(tree_before, tree_after);
        assert_eq!(dn2.phys, phys);

        // And the data reads back through the ARC.
        let bp = dn2.bptree.get(0, 33 - 1).unwrap();
        let data = arc.read(dn2.bookmark(0, 32), bp, TXG, &rec).unwrap();
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((32u64 * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(data, want);
    }

    #[test]
    fn hole_block_reads_as_zeros() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        // Alloc block 1 (a hole), write block 0; block 1 must read as
        // zeros (the DMU hole contract).
        dn.alloc_block(0, 0).unwrap();
        dn.alloc_block(0, 1).unwrap();
        let data: Vec<u8> = vec![0x5A; DBLKSZ as usize];
        dn.sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
            .unwrap();
        let mut hole_bp = BlkPtr::ZERO;
        hole_bp.lsize = DBLKSZ; // the DMU hole contract: sized by the dnode's dblksz
        hole_bp.psize = DBLKSZ;
        let zeros = arc.read(dn.bookmark(0, 1), &hole_bp, TXG, &rec).unwrap();
        assert_eq!(zeros, vec![0u8; DBLKSZ as usize]);
    }

    #[test]
    fn free_all_collects_and_empties() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&mut dn, 3, &mut sb, &arc, &rec).unwrap();
        let free_after_write = sb.free_space();

        let freed = dn.free_all(TXG);
        assert!(dn.is_freeing());
        assert!(dn.bptree.is_empty());
        assert_eq!(freed.len(), 3);
        for (off, size) in &freed {
            sb.free_block(*off, *size);
        }
        assert_eq!(sb.free_space(), free_after_write + 3 * DBLKSZ); // everything back

        // The zeroed sync.
        let dirty: BTreeSet<(u64, u64)> = BTreeSet::new();
        dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
        assert_eq!(dn.phys.dn_nlevels, 0);
        assert_eq!(dn.phys.dn_nblkptr, 0);
        assert_eq!(dn.phys.dn_maxblkid, 0);
        assert!(dn.phys.blkptr(0).is_hole());
    }

    #[test]
    fn free_range_holes_the_middle_block() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&mut dn, 3, &mut sb, &arc, &rec).unwrap();

        // Free block 1 (bytes [4096, 8192)).
        let freed = dn.free_range(DBLKSZ, DBLKSZ);
        assert_eq!(freed.len(), 1);
        assert!(dn.bptree.get(0, 1).unwrap().is_hole());
        assert!(!dn.bptree.get(0, 0).unwrap().is_hole());
        assert!(!dn.bptree.get(0, 2).unwrap().is_hole());
        // The extent survives: blocks 0 and 2 are still allocated.
        assert_eq!(dn.phys.dn_maxblkid, 2); // after resync
        let dirty: BTreeSet<(u64, u64)> = BTreeSet::from([(0, 1)]);
        dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
        assert_eq!(dn.phys.dn_maxblkid, 2);
        assert!(dn.phys.blkptr(1).is_hole());
        assert!(!dn.phys.blkptr(0).is_hole());
        assert!(!dn.phys.blkptr(2).is_hole());
        sb.free_block(freed[0].0, freed[0].1);
    }

    // -- queries -----------------------------------------------------------

    #[test]
    fn next_offset_skips_to_the_hole() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        // Write blocks 0 and 2 (block 1 stays a hole).
        for blkid in [0u64, 2] {
            let data = vec![0x33u8; DBLKSZ as usize];
            dn.alloc_block(0, blkid).unwrap();
            dn.sync_block(0, blkid, &data, &mut sb, &arc, TXG, &rec)
                .unwrap();
        }
        assert_eq!(dn.next_offset(0), DBLKSZ); // block 0 full → next hole is 1
        assert_eq!(dn.next_offset(DBLKSZ), DBLKSZ); // the hole itself
        assert_eq!(dn.next_offset(DBLKSZ * 2), DBLKSZ * 3); // block 2 full → past it
        assert_eq!(dn.next_offset(DBLKSZ * 10), DBLKSZ * 10); // past the extent
        assert_eq!(dn.max_offset(), 3 * DBLKSZ);
        // Block 1 was never allocated: the next *allocated* blkid is 2.
        assert_eq!(dn.get_next_blkid(0, 1), Some(2));
        assert_eq!(dn.get_next_blkid(0, 3), None);
    }

    #[test]
    fn try_claim_semantics() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert!(dn.try_claim(0));
        assert!(dn.try_claim(2 * SPA_MAXBLOCKSIZE + 1)); // the C large-write shortcut
        assert!(!dn.try_claim(DBLKSZ)); // empty object, a normal write
        let (mut sb, arc, rec) = pool();
        let data = vec![0u8; DBLKSZ as usize];
        dn.alloc_block(0, 0).unwrap();
        dn.sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
            .unwrap();
        assert!(dn.try_claim(DBLKSZ)); // fits in the used space
    }

    // -- the phys serialization --------------------------------------------

    #[test]
    fn dnode_phys_bytes_roundtrip() {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 128)
            .unwrap();
        dn.phys
            .bonus_mut()
            .copy_from_slice(&[0xCD; DN_OLD_MAX_BONUSLEN]);
        let (mut sb, arc, rec) = pool();
        // One block: only blkptr[0] (tail[0..128)) is used, so the 320-byte
        // bonus (tail[128..448)) is untouched — the C union overlaps a second
        // top-level blkptr with the bonus, so a bonus-holding dnode uses just
        // blkptr[0] (see the dnode.h tail diagram).
        write_n_blocks(&mut dn, 1, &mut sb, &arc, &rec).unwrap();
        let bytes = dn.phys.to_bytes();
        assert_eq!(bytes.len(), DNODE_MIN_SIZE);
        let back = DnodePhys::from_bytes(&bytes);
        assert_eq!(back, dn.phys); // POD roundtrip identity
        assert_eq!(back.blkptr(0), dn.phys.blkptr(0));
        assert!(!back.blkptr(0).is_hole()); // the data block's pointer
        assert_eq!(&back.bonus(), &[0xCD; DN_OLD_MAX_BONUSLEN]); // bonus intact
    }
}
