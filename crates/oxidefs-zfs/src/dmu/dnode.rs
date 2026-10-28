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
//! ## The block model (PLAN §4.4)
//!
//! A full B-tree, up to [`MAX_NLEVELS`] (10) levels:
//!
//! - **level 0** — data blocks (the object's `dblksz`);
//! - **levels 1…top** — interior blocks (`IND_BLOCKSIZE` = 4096 B = 32
//!   blkptrs each). The dnode tail holds the **top** level's blkptrs
//!   (`dn_blkptr[0..nblkptr]`); a bonus-holding dnode exposes only
//!   `blkptr[0]` there (see [`Dnode::tail_nblkptr`]).
//!
//! Level-0 blkids are *global*: the block under a level-1 slot `i`, child
//! slot `j` is blkid `i × 32 + j`, and in general a level-`L` block `i` owns
//! children `i × 32 + j` at level `L−1` (the C `dnode_next_offset_level`
//! `(blkid << epbs) + index` mapping, `epbs = 5`). A level-0 block's parent
//! slot is `blkid / 32` one level up (`Dnode::top_of`). Levels above
//! [`MAX_NLEVELS` − 1] are [`Error::NotSupported`].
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
//! ## Sharing (audit §3 — the C `dnode_t` model)
//!
//! A dnode is **one shared value per object** (C: every holder — the
//! objset's `os_dnodes`, the tx's `tx_holds`, each dbuf's `db_dnode` —
//! names the same `dnode_t *`). Its mutable state sits behind one kernel
//! spinlock ([`Inner`]), and every handle (an `Objset`, a `Tx`, a
//! `DmuBuf`) holds an `alloc::sync::Arc` to it. Staged writes and the
//! dirty-record list live on the shared node (C `db_dirty` / `db_data` /
//! `dn_dirty_records`), so a concurrent reader of the same block sees the
//! staged write before commit (the C `dmu_read` → `db_dirty` path).
//!
//! **Lock discipline:** non-reentrant (one lock per public method);
//! I/O (`sync_block` / `dnode_sync` / `load_blocks`) runs with the lock
//! released — snapshot → write → install (PLAN §4.7: I/O outside DMU
//! locks); lock order is pool → objset → dnode.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the block map, the kernel spinlock for the
//! shared state — no `RefCell`, no `std`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Mutex;

use crate::arc::ArcCache;
use crate::bptree::Bptree;
use crate::chksum::ZioChecksum;
use crate::compress::{lz4_compress, lz4_stored_size, ZioCompress};
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, DN_MAX_NBLKPTR, DN_OLD_MAX_BONUSLEN,
};
use crate::dmu::space::{DmuSuperblock, DNODE_BYTES, IND_BLOCKPTRS, MAX_NLEVELS, MIN_BLKSIZE};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, Dva, BPE_PAYLOAD_SIZE};
use crate::io::error::ZioError;
use crate::io::zio::ZioExecutor;

/// Write `data` through the ARC to **every** non-zero replica offset in
/// `offs`, returning a single merged blkptr that carries all the replicas
/// (`blk_dva[0..N]`) plus the resolved checksum / psize.
///
/// The ARC writes `bp.blk_dva[0].offset` per call (write-through, the bytes
/// are durable before it returns) and caches the bytes under `zb` — the cache
/// is byte-only (no DVA), so the last commit is authoritative and a later read
/// (hit or miss) serves the same bytes from any replica (the read path already
/// fails over across `blk_dva`). Each replica therefore gets its own
/// `arc.write` with the target offset in `blk_dva[0]`, and the merged ptr is
/// the first write's final blkptr (checksum / psize — identical across
/// replicas, since the bytes are identical) plus the later replicas' DVAs.
///
/// `type_` / `level` are set on every replica's blkptr (C `BP_SET_TYPE` /
/// `BP_SET_LEVEL`). `offs` must carry at least one non-zero offset.
///
/// `compress` is the requested compression (C `os_compress`): a MOS block is
/// `ZIO_COMPRESS_LZ4` (C `dmu_objset.c:648`, the MOS-branch-only assignment),
/// dataset data is `ZIO_COMPRESS_OFF` (C leaves a dataset at the pool default,
/// which is `off`). When it is `Lz4`, the stored size is the C-exact
/// `lz4_stored_size` (round the compressed size up to the vdev alloc unit) —
/// the DVA `asize` and `psize` carry that stored size (C compresses *before*
/// allocating, `zio_write_compress`), and the block is written LZ4; when the
/// block cannot reach the 12.5% savings it is stored uncompressed (`OFF`).
pub(crate) fn arc_write_replicas(
    zb: Zbookmark,
    lsize: u64,
    offs: &[u64; 3],
    type_: u8,
    level: u8,
    compress: ZioCompress,
    data: &[u8],
    txg: Txg,
    arc: &ArcCache,
    executor: &impl ZioExecutor,
) -> OxideResult<BlkPtr> {
    let replicas: Vec<u64> = offs.iter().copied().filter(|&o| o != 0).collect();
    core::debug_assert!(
        !replicas.is_empty(),
        "at least one replica offset is required"
    );
    let mut merged = BlkPtr::ZERO;
    // Resolve the stored size (and the effective on-disk compression) up front,
    // so the DVA `asize` matches the bytes the write transform will actually
    // store. `ZioCompress::Lz4` compresses (C `os_compress = ON` → LZ4); any
    // other value (dataset data: `Off`) is stored as-is at `lsize`.
    let (stored, effective) = match compress {
        ZioCompress::Lz4 => match lz4_stored_size(data) {
            Some(s) => (s, ZioCompress::Lz4),
            None => (lsize as usize, ZioCompress::Off),
        },
        _ => (lsize as usize, ZioCompress::Off),
    };
    let psize = stored as u64;
    for (i, &off) in replicas.iter().enumerate() {
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: psize,
            vdev: 0,
            offset: off,
            gang: false,
        };
        bp.lsize = lsize;
        bp.psize = psize;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = effective.as_u8();
        bp.type_ = type_;
        bp.level = level;
        // Klaras requires a non-zero birth on every non-embedded blkptr it
        // reads (`BP_GET_PHYSICAL_BIRTH` asserted `!= 0` in arc.c); a fresh
        // write carries the logical birth (txg) in `blk_birth_word[1]`.
        bp.birth_word = [0, txg.0.max(1)];
        let final_bp = arc.write(zb, &bp, data, txg, executor).map_err(zio_err)?;
        if i == 0 {
            merged = final_bp;
        } else {
            // The write's final bp carries this replica at `blk_dva[0]`; the
            // checksum / psize are identical across replicas (same bytes), so
            // only the DVA is merged in.
            merged.blk_dva[i] = final_bp.blk_dva[0];
        }
    }
    Ok(merged)
}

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
    /// `DMU_OT_NEWTYPE` — the high bit marking a `DMU_OTN_*` newtype encoding.
    pub const NEWTYPE: u8 = 0x80;
    /// `DMU_OT_BYTESWAP_MASK` — the byteswap-function field of a newtype.
    pub const BYTESWAP_MASK: u8 = 0x1f;
    /// `DMU_BSWAP_NUMFUNCS` — the byteswap count (C `dmu.h`: UINT8, UINT16,
    /// UINT32, UINT64, ZAP, DNODE, OBJSET, ZNODE, OLDACL, ACL) — the
    /// newtype byteswap field's bound.
    pub const BSWAP_NUMFUNCS: u8 = 10;
    // The `DMU_OTN_*` newtype encodings (C `dmu.h` `DMU_OT(byteswap,`
    // metadata, encrypted)` = `0x80 | (metadata ? 0x40 : 0) | (encrypted ?
    // 0x20 : 0) | byteswap`; `DMU_BSWAP_UINT64 = 3`, `DMU_BSWAP_ZAP = 4`).
    // The C create path allocates the MOS feature ZAPs with `DMU_OTN_ZAP_METADATA`
    // and the log-spacemap `ms_unflushed_phys_txgs` array with
    // `DMU_OTN_UINT64_METADATA` (the capture decodes them as types 196 / 195).
    /// `DMU_OTN_UINT64_METADATA` — a UINT64 metadata object (C type 195).
    pub const UINT64_METADATA: u8 = 195;
    /// `DMU_OTN_ZAP_METADATA` — a ZAP metadata object (C type 196).
    pub const ZAP_METADATA: u8 = 196;
}

/// `SPA_MAXBLOCKSIZE` — the largest data block (1 MiB, `include/sys/spa.h`).
pub const SPA_MAXBLOCKSIZE: u64 = 1 << 20;

/// The pseudo block id of a dnode's spill block (C `DMU_SPILL_BLKID ==
/// (-2ULL)`). The spill block is not in the level-0 block tree — it lives
/// only in the dnode's spill slot, and is addressed by this sentinel blkid
/// when it is read/written through the ARC.
pub const SPILL_BLKID: u64 = u64::MAX - 1;

/// The clone-tracking bits of `dn_flags` (C `include/sys/dnode.h` `DNODE_*`;
/// MVP placement: the dnode's stored phys block, the `dn_flags` field):
///
/// | Flag                 | Meaning                                          |
/// |----------------------|--------------------------------------------------|
/// | [`CLONE`]            | this dnode is a clone (its blocks COW on write)  |
/// | [`CLONED`]           | this dnode's blocks are shared with a clone      |
/// | [`CLONED_OBJECT`]    | the object (dataset) is a clone                  |
/// | [`CLONE_OBJECT`]     | the object (dataset) is the origin of a clone    |
pub mod dnode_flags {
    /// `DNODE_CLONE` — this dnode is a clone: its blocks are (partially)
    /// shared with the origin and are copy-on-written on write.
    pub const CLONE: u8 = 0x01;
    /// `DNODE_CLONED` — this dnode's blocks are shared with at least one
    /// clone (freeing must be birth-gated so the shared blocks survive).
    pub const CLONED: u8 = 0x02;
    /// `DNODE_CLONED_OBJECT` — the object (dataset) is a clone (the clone
    /// dataset's root dnode; C `dsl_dataset_clone`).
    pub const CLONED_OBJECT: u8 = 0x04;
    /// `DNODE_CLONE_OBJECT` — the object (dataset) is the origin of at least
    /// one clone (the origin dataset's root dnode; C `dsl_dataset_clone`).
    pub const CLONE_OBJECT: u8 = 0x08;
    /// `DNODE_FLAG_SPILL_BLKPTR` — the dnode references a spill block
    /// (`include/sys/dnode.h`; its `dn_spill` slot is a valid blkptr).
    pub const SPILL_BLKPTR: u8 = 0x04;
}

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
/// **One shared value per object** (C: the objset's `os_dnodes` registry,
/// a transaction's `tx_holds`, and each dbuf's `db_dnode` all name the
/// *same* `dnode_t *`). The mutable state sits behind one kernel spinlock
/// ([`Inner`]); handles ([`crate::dmu::objset::Objset`],
/// [`crate::dmu::tx::Tx`], [`crate::dmu::dbuf::DmuBuf`]) hold an
/// `alloc::sync::Arc` to it. `Send + Sync` — all state is lock-guarded
/// (PLAN §4.7 lock order: pool → objset → dnode; I/O runs outside the lock).
pub struct Dnode {
    /// The objset id (the C `dn_objset`, kept as an id for bookmarks).
    pub objset: u64,
    /// The object id (the C `dn_object`).
    pub objid: u64,
    /// The dnode's offset within the vdev (from the pool allocator).
    pub dnode_offset: u64,
    /// The mutable state (the C `dnode_t` fields past the identity, behind
    /// the dnode lock).
    inner: Mutex<Inner>,
}

/// The mutable dnode state (the C `dnode_t` fields past `dn_phys`), all
/// behind the one dnode lock.
///
/// # Lock discipline
///
/// - **Non-reentrant** (the kernel spinlock): a public method locks once
///   and works through unlocked helpers.
/// - **I/O outside the lock**: `sync_block` / `dnode_sync` / `load_blocks`
///   snapshot the state, run the executor with the lock released, and
///   install the result (PLAN §4.7).
/// - **`staged` + `dirty_records`** are the C `db_dirty` / `db_data` (the
///   dirty dbufs) and `dn_dirty_records` consolidated on the shared node —
///   the write-coherence point (audit §3): a staged write is visible to
///   every concurrent reader of the block.
struct Inner {
    /// The on-disk dnode (the C `dn_phys`).
    phys: DnodePhys,
    /// The in-memory `(level, blkid) → BlkPtr` block map (the C `dn_dbufs`
    /// tree, consolidated into the [`Bptree`]).
    bptree: Bptree,
    /// The txg that allocated / reallocated this dnode (the C
    /// `dn_allocated_txg`).
    allocated_txg: Txg,
    /// The txg the dnode is being freed at (the C `dn_free_txg`; the
    /// [`Txg::INITIAL`] = not freeing).
    free_txg: Txg,
    /// Open holds (the C `dn_holds` refcount).
    holds: usize,
    /// Transaction holds (the C `dn_tx_holds` refcount).
    tx_holds: usize,
    /// Dirty in the open context (the C `dn_dirtycnt != 0`).
    dirty: bool,
    /// Staged writes: `(level, blkid) → data` (C: the dirty dbufs' `db_dirty`
    /// + `db_data`).
    staged: BTreeMap<(u64, u64), Vec<u8>>,
    /// The blocks this txg dirtied and that must (re)serialize at sync
    /// (the C `dn_dirty_records`).
    dirty_records: BTreeSet<(u64, u64)>,
}

impl Inner {
    /// A fresh state (unallocated dnode) for `allocated_txg`.
    fn fresh(allocated_txg: Txg) -> Self {
        Self {
            phys: DnodePhys::zeroed(),
            bptree: Bptree::new(),
            allocated_txg,
            free_txg: Txg::INITIAL,
            holds: 0,
            tx_holds: 0,
            dirty: false,
            staged: BTreeMap::new(),
            dirty_records: BTreeSet::new(),
        }
    }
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
            dnode_offset,
            inner: Mutex::new(Inner::fresh(Txg::INITIAL)),
        }
    }

    /// Load an existing dnode from its on-disk record (C `dnode_create`).
    ///
    /// The block map starts **empty** — call [`Self::load_blocks`] (which
    /// reads the top-level blocks) before reading or writing data.
    #[must_use]
    pub fn from_phys(objset: u64, objid: u64, dnode_offset: u64, phys: DnodePhys) -> Self {
        let mut inner = Inner::fresh(Txg::MINIMUM);
        // A committed value: this dnode is *not* newly allocated in any
        // in-flight txg (the C `dn_allocated_txg` = the open txg).
        inner.phys = phys;
        Self {
            objset,
            objid,
            dnode_offset,
            inner: Mutex::new(inner),
        }
    }

    // -- holds / refcounts (C `dnode_add_ref` / `dnode_rele`) -----------

    /// Take an open hold (C `dnode_add_ref`).
    pub fn hold(&self) {
        let mut inner = self.inner.lock();
        inner.holds += 1;
    }

    /// Release an open hold (C `dnode_rele`).
    ///
    /// # Panics
    ///
    /// On a double release (a programming error — the C `del_reference`
    /// `PANIC`s too).
    pub fn rele(&self) {
        let mut inner = self.inner.lock();
        assert!(inner.holds >= 1, "dnode {} double rele", self.objid);
        inner.holds -= 1;
    }

    /// The open hold count (C `zfs_refcount_count(&dn->dn_holds)`).
    #[must_use]
    pub fn holds(&self) -> usize {
        self.inner.lock().holds
    }

    /// Take a transaction hold (C `dnode_add_ref` with a `dmu_tx_t` tag).
    pub fn tx_hold(&self) {
        let mut inner = self.inner.lock();
        inner.tx_holds += 1;
    }

    /// Release a transaction hold (C `dnode_remove_ref`).
    ///
    /// # Panics
    ///
    /// On a double release.
    pub fn tx_rele(&self) {
        let mut inner = self.inner.lock();
        assert!(inner.tx_holds >= 1, "dnode {} double tx_rele", self.objid);
        inner.tx_holds -= 1;
    }

    /// The transaction hold count.
    #[must_use]
    pub fn tx_holds(&self) -> usize {
        self.inner.lock().tx_holds
    }

    /// Whether the dnode may be evicted (C: no refs at all).
    #[must_use]
    pub fn can_evict(&self) -> bool {
        let inner = self.inner.lock();
        inner.holds == 0 && inner.tx_holds == 0
    }

    // -- dirty state (C `dnode_setdirty` / `dnode_is_dirty`) ------------

    /// Mark the dnode dirty in the open context (C `dnode_setdirty`).
    pub fn set_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.dirty = true;
    }

    /// Whether the dnode is dirty (C `dnode_is_dirty`).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.inner.lock().dirty
    }

    /// Clear the dirty state (C: after the txg's `dnode_sync`).
    pub fn clear_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.dirty = false;
    }

    // -- allocation (C `dnode_allocate` / `dnode_reallocate`) -----------

    /// Allocate a fresh dnode (C `dnode_allocate`): set the type, block
    /// the derived `dn_nblkptr` (1 for any bonus-holding dnode — C reads the
    /// bonus after exactly one blkptr — all `DN_MAX_NBLKPTR` slots otherwise).
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — the dnode is already allocated;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus.
    pub fn allocate(
        &self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
    ) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        if inner.phys.dn_type != ot::NONE {
            return Err(Error::AlreadyExists);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        inner.phys.dn_type = ot;
        inner.phys.set_dblksz(dblksz);
        inner.phys.dn_nlevels = 1; // corrected by `dnode_sync` as blocks land
        inner.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize) as u8;
        inner.phys.dn_bonustype = bonustype;
        inner.phys.set_bonuslen(bonuslen);
        inner.phys.dn_checksum = ZioChecksum::Inherit.as_u8();
        inner.phys.dn_compress = ZioCompress::Inherit.as_u8();
        inner.allocated_txg = txg;
        inner.dirty = true;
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
        &self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
    ) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        if inner.phys.dn_type == ot::NONE {
            return Err(Error::NotFound);
        }
        if !inner.bptree.is_empty() {
            return Err(Error::NotSupported);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        inner.phys.dn_type = ot;
        inner.phys.set_dblksz(dblksz);
        inner.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize) as u8;
        inner.phys.dn_bonustype = bonustype;
        inner.phys.set_bonuslen(bonuslen);
        inner.allocated_txg = txg;
        inner.dirty = true;
        Ok(())
    }

    fn validate_attributes(ot: u8, dblksz: u64, bonustype: u8, bonuslen: u16) -> OxideResult<()> {
        // The C `DMU_OT_IS_VALID` (dmu.h): a `DMU_OTN_*` newtype (the
        // `DMU_OT_NEWTYPE` high bit) is valid when its byteswap field is a
        // known byteswap function; an ordinary type must be under
        // `DMU_OT_NUMTYPES`. The newtypes have no `dmu_ot` table entries —
        // they are the C way to allocate an object whose type is not in the
        // table (the MOS feature ZAPs are `DMU_OTN_ZAP_METADATA`, 196).
        let valid = if ot & ot::NEWTYPE != 0 {
            ot & ot::BYTESWAP_MASK < ot::BSWAP_NUMFUNCS
        } else {
            ot < ot::NUMTYPES
        };
        if !valid {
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

    /// The on-disk `dn_nblkptr` a fresh (block-less) dnode must carry.
    ///
    /// C locates the bonus at `core(64) + dn_nblkptr * sizeof(blkptr_t)`
    /// (the `DN_BONUS` macro in `include/sys/dnode.h`): the bonus sits
    /// *after* `dn_nblkptr` top-level blkptrs. K2 anchors the bonus at a
    /// **fixed** tail offset — after exactly one blkptr ([`DnodePhys::bonus`])
    /// — so every bonus-holding dnode must serialize with `dn_nblkptr == 1`
    /// for C to read the bonus bytes at the right offset (any bonus
    /// `≤ DN_OLD_MAX_BONUSLEN` fits that one-blkptr layout). A bonus-less
    /// dnode exposes all `DN_MAX_NBLKPTR` top-level slots. Mirrors
    /// [`Self::tail_nblkptr`].
    const fn nblkptr_for_bonus(bonuslen: usize) -> usize {
        if bonuslen > 0 {
            1
        } else {
            DN_MAX_NBLKPTR
        }
    }

    /// The top-level blkptr slots a dnode may expose **in its tail**.
    ///
    /// The 448-byte tail is a C union of the block-pointer view and the
    /// bonus view: `blkptr[0]` (the tail's first `BlkPtrRaw` bytes) is always
    /// available, but the bonus is anchored immediately after it, so the
    /// bonus occupies the region that would hold `blkptr[1]`/`blkptr[2]`. A
    /// bonus-holding dnode therefore exposes only `blkptr[0]` in the tail —
    /// its data blocks live in an interior (level-1) block, pointed to by
    /// that single top-level slot. A bonus-less dnode exposes all
    /// `DN_MAX_NBLKPTR` slots. Reading past this cap (e.g. in
    /// [`Self::load_blocks`]) would decode bonus bytes as a blkptr.
    const fn tail_nblkptr(bonuslen: u16) -> u64 {
        if bonuslen > 0 {
            1
        } else {
            DN_MAX_NBLKPTR as u64
        }
    }

    /// The interior (indirect) block size in bytes for a dnode, derived from
    /// its own `dn_indblkshift` (C `1 << dn_indblkshift`).
    ///
    /// Oxide objects are always [`IND_BLOCKSIZE`] (shift 12), but a
    /// C-origin object may carry a **larger** shift (e.g. 17 → 128 KiB), so
    /// the read/write paths must honor the dnode's declared geometry rather
    /// than hardcode the oxide default.
    #[must_use]
    pub const fn indblksize(phys: &DnodePhys) -> u64 {
        1u64 << phys.dn_indblkshift
    }

    /// The number of block pointers one interior block of a dnode holds (C
    /// `(1 << dn_indblkshift) / sizeof(blkptr_t)`, where `sizeof(blkptr_t)`
    /// is 128): `dn_indblkshift` 12 → 32, 17 → 1024. The inverse of
    /// [`Self::indblksize`].
    #[must_use]
    pub const fn indblkptrs(phys: &DnodePhys) -> u64 {
        Self::indblksize(phys) / mem::size_of::<BlkPtrRaw>() as u64
    }

    // -- attribute setters (C `dnode_setbonuslen` / `_setbonus_type` /
    //     `dnode_setdblksz` / `dnode_rm_spill`) --------------------------

    /// Set the bonus length (C `dnode_setbonuslen`); the dropped tail is
    /// zeroed.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `len` exceeds [`DN_OLD_MAX_BONUSLEN`].
    pub fn set_bonuslen(&self, len: u16) -> OxideResult<()> {
        if len as usize > DN_OLD_MAX_BONUSLEN {
            return Err(Error::InvalidArgument);
        }
        let mut inner = self.inner.lock();
        if (len as usize) < inner.phys.dn_bonuslen as usize {
            for b in inner.phys.bonus_mut()[len as usize..].iter_mut() {
                *b = 0;
            }
        }
        inner.phys.set_bonuslen(len);
        inner.dirty = true;
        Ok(())
    }

    /// Set the bonus (`sa`) layout type (C `dnode_setbonus_type`).
    pub fn set_bonus_type(&self, typ: u8) {
        let mut inner = self.inner.lock();
        inner.phys.set_bonus_type(typ);
        inner.dirty = true;
    }

    /// Fill the bonus with `data` (C: the `dn_bonus` write through `sa`;
    /// copies the first `min(data.len(), dn_bonuslen)` bytes).
    pub fn set_bonus(&self, data: &[u8]) {
        let mut inner = self.inner.lock();
        // Bound the copy by the bonus area itself: a corrupt `dn_bonuslen`
        // (or a caller `data` longer than the bonus) must not push `n` past
        // the buffer, which would OOB-slice `bonus_mut()` / `data` (a kernel
        // oops on a storage path).
        let n = data
            .len()
            .min(inner.phys.dn_bonuslen as usize)
            .min(inner.phys.bonus_mut().len());
        inner.phys.bonus_mut()[..n].copy_from_slice(&data[..n]);
        inner.dirty = true;
    }

    /// Set the data block size (C `dnode_setdblksz` / `dnode_set_blksz`):
    /// gated like C on `dn_maxblkid == 0` — block 0 may already be allocated
    /// (the ZAP micro→fat upgrade re-sizes it in place on its next write, C
    /// `dnode_set_blksz` → `dbuf_new_size`), but no block past it and no
    /// interior level may exist.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad size;
    /// - [`Error::NotSupported`] — a block past block 0, or an interior
    ///   level, is already allocated.
    pub fn set_dblksz(&self, bytes: u64) -> OxideResult<()> {
        if bytes < MIN_BLKSIZE || bytes > SPA_MAXBLOCKSIZE || bytes % MIN_BLKSIZE != 0 {
            return Err(Error::InvalidArgument);
        }
        let mut inner = self.inner.lock();
        if inner.bptree.top_level() != 0 || inner.bptree.level_maxblkid(0) > 0 {
            return Err(Error::NotSupported);
        }
        inner.phys.set_dblksz(bytes);
        inner.dirty = true;
        Ok(())
    }

    /// Set the object's checksum algorithm (C `dmu_object_set_checksum` →
    /// `dnode_set_checksum`).
    pub fn set_checksum(&self, ck: u8) {
        let mut inner = self.inner.lock();
        inner.phys.dn_checksum = ck;
        inner.dirty = true;
    }

    /// Set the object's compression algorithm (C `dmu_object_set_compress` →
    /// `dnode_set_compress`).
    pub fn set_compress(&self, compress: u8) {
        let mut inner = self.inner.lock();
        inner.phys.dn_compress = compress;
        inner.dirty = true;
    }

    /// Remove the spill slot (C `dnode_rm_spill`).
    pub fn rm_spill(&self) {
        let mut inner = self.inner.lock();
        inner.phys.rm_spill();
        inner.dirty = true;
    }

    /// Install the spill slot (C `dnode_set_spill`): store `bp` in the
    /// dnode's `dn_spill` slot and set `DNODE_FLAG_SPILL_BLKPTR`.
    pub fn set_spill(&self, bp: BlkPtr) {
        let mut inner = self.inner.lock();
        inner.phys.set_spill(bp);
        inner.phys.dn_flags |= dnode_flags::SPILL_BLKPTR;
        inner.dirty = true;
    }

    // -- block map (C `dnode_alloc_block` / `dnode_free`) ---------------

    /// Reserve a block slot at `(level, blkid)` (C `dnode_alloc_block`),
    /// promoting the tree as needed (the C `dnode_increase_indirection`):
    ///
    /// - while the tree is one level (no interior), blkids `0..nblkptr` are
    ///   held **directly** in the dnode tail (level-0 slots only); a
    ///   bonus-holding dnode has `nblkptr = 1`, so it always promotes;
    /// - a level-0 blkid whose extent the current top can't hold promotes
    ///   the tree to the smallest height that does, inserting every ancestor
    ///   slot on the way (the coordinates are unchanged — the interior
    ///   blocks simply (re)serialize them).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — a level above the tree's top, or a level
    ///   above [`MAX_NLEVELS`];
    /// - [`Error::InvalidArgument`] — an interior blkid out of range.
    pub fn alloc_block(&self, level: u64, blkid: u64) -> OxideResult<()> {
        if level + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        let mut inner = self.inner.lock();
        Self::alloc_block_locked(&mut inner, level, blkid)
    }

    /// The [`Self::alloc_block`] body on a locked state (unlocked helper —
    /// no re-entrancy).
    fn alloc_block_locked(inner: &mut Inner, level: u64, blkid: u64) -> OxideResult<()> {
        let top = inner.bptree.top_level();
        let ntop = Self::tail_nblkptr(inner.phys.dn_bonuslen);
        if level > top {
            // A block above the tree's current top has nowhere to hang off
            // yet — a level-0 write below promotes first (the caller passes
            // `level <= top` for an explicit interior slot).
            return Err(Error::NotSupported);
        }
        match level {
            0 => {
                // One-level (direct) layout: valid only while there is no
                // interior level, no bonus, and the block fits a tail slot.
                if top == 0 && inner.phys.dn_bonuslen == 0 && blkid < ntop {
                    if !inner.bptree.contains(0, blkid) {
                        inner.bptree.insert(0, blkid, BlkPtr::ZERO);
                    }
                    return Ok(());
                }
                // Interior-block layout: promote to the smallest height that
                // holds this blkid, inserting every ancestor slot (C
                // `dnode_increase_indirection`).
                let t = Self::required_top(blkid, ntop);
                if t + 1 > MAX_NLEVELS as u64 {
                    return Err(Error::NotSupported);
                }
                for l in 1..=t {
                    let anc = Self::ancestor_of(blkid, 0, l);
                    if !inner.bptree.contains(l, anc) {
                        inner.bptree.insert(l, anc, BlkPtr::ZERO);
                    }
                }
                if !inner.bptree.contains(0, blkid) {
                    inner.bptree.insert(0, blkid, BlkPtr::ZERO);
                }
                Ok(())
            }
            _ => {
                // An explicit interior slot at `level` (≤ top): valid iff it
                // falls in the top level's span at this level —
                // `ntop × 32^(top − level)` slots.
                let mut span = ntop;
                for _ in 0..(top - level) {
                    span *= IND_BLOCKPTRS;
                }
                if blkid >= span {
                    return Err(Error::InvalidArgument);
                }
                if !inner.bptree.contains(level, blkid) {
                    inner.bptree.insert(level, blkid, BlkPtr::ZERO);
                }
                Ok(())
            }
        }
    }

    /// The C `dnode_next_offset_level` inverse: the slot at `top` that owns
    /// a level-`level` block `blkid` is `blkid / 32^(top − level)` (for
    /// `level = 0`, level 1's slot is `blkid / 32` = [`Self::top_of`]).
    const fn ancestor_of(blkid: u64, level: u64, top: u64) -> u64 {
        let mut shift = 1u64;
        let mut i = 0u64;
        while i < top - level {
            shift *= IND_BLOCKPTRS;
            i += 1;
        }
        blkid / shift
    }

    /// The top level (index) of the smallest tree that holds `blkid` level-0
    /// blocks given `ntop` top-level tail slots: the smallest `top` with
    /// `blkid < ntop × 32^top` (the C `dnode_increase_indirection` target).
    /// `ntop ≥ 1`; `top ≤ MAX_NLEVELS − 1` (`32^9 ≈ 5.5e11`, no u64 overflow).
    const fn required_top(blkid: u64, ntop: u64) -> u64 {
        let mut top = 0u64;
        let mut span = ntop;
        while span <= blkid {
            top += 1;
            span *= IND_BLOCKPTRS;
        }
        top
    }

    /// The ancestor interior slots of a level-`level` block `blkid` (from
    /// `level + 1` up to the tree's top) — the interior blocks a write/free
    /// of this block must (re)serialize at [`Self::dnode_sync`].
    #[must_use]
    pub fn ancestor_chain(&self, level: u64, blkid: u64) -> Vec<(u64, u64)> {
        let inner = self.inner.lock();
        let top = inner.bptree.top_level();
        let mut chain = Vec::new();
        for l in (level + 1)..=top {
            chain.push((l, Self::ancestor_of(blkid, level, l)));
        }
        chain
    }

    /// Mark the ancestor chain of level-`level` block `blkid` dirty on a
    /// locked state (unlocked helper): every interior slot from `level + 1`
    /// up to the top — inserting any that are missing so a freed child's
    /// state can be (re)serialized. Idempotent.
    fn mark_ancestors_locked(inner: &mut Inner, level: u64, blkid: u64) {
        let top = inner.bptree.top_level();
        for l in (level + 1)..=top {
            let anc = Self::ancestor_of(blkid, level, l);
            if !inner.bptree.contains(l, anc) {
                inner.bptree.insert(l, anc, BlkPtr::ZERO);
            }
            inner.dirty_records.insert((l, anc));
        }
    }

    // -- staged writes (C `dbuf_write` / `db_dirty` / `db_data`) --------

    /// Stage a write of block `(level, blkid)` (C `dbuf_write` on the dirty
    /// path): reserve the slot (C `dnode_alloc_block`), hold the data, and
    /// mark the block's ancestor interior chain for (re)serialization.
    /// The staged write is **immediately visible** to
    /// [`Self::staged_data`] on every handle to this dnode — the C
    /// `dmu_read` → `db_dirty` write-coherence path (audit §3).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad block id;
    /// - [`Error::NotSupported`] — above [`MAX_NLEVELS`].
    pub fn stage(&self, level: u64, blkid: u64, data: Vec<u8>) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        Self::alloc_block_locked(&mut inner, level, blkid)?;
        // The block sits under its ancestor interior slots (if the tree is
        // promoted): they must (re)serialize at sync (C `dnode_sync` walk).
        Self::mark_ancestors_locked(&mut inner, level, blkid);
        inner.staged.insert((level, blkid), data);
        inner.dirty = true;
        Ok(())
    }

    /// The staged write of block `(level, blkid)`, if any (C `db_dirty` +
    /// `db_data`) — the write-coherence point: a concurrent reader sees the
    /// staged write without I/O.
    #[must_use]
    pub fn staged_data(&self, level: u64, blkid: u64) -> Option<Vec<u8>> {
        self.inner.lock().staged.get(&(level, blkid)).cloned()
    }

    /// Whether the block has a staged write (C `db_dirty`).
    #[must_use]
    pub fn is_staged(&self, level: u64, blkid: u64) -> bool {
        self.inner.lock().staged.contains_key(&(level, blkid))
    }

    /// Drop the staged write of block `(level, blkid)` (C: after the
    /// `dbuf_sync` made it durable).
    pub fn unstage(&self, level: u64, blkid: u64) {
        let mut inner = self.inner.lock();
        inner.staged.remove(&(level, blkid));
    }

    /// Drop all staged writes (C: after the txg's `dnode_sync`).
    pub fn clear_staged(&self) {
        let mut inner = self.inner.lock();
        inner.staged.clear();
    }

    /// Mark block `(level, blkid)` dirty for the next [`Self::dnode_sync`]
    /// (C `dn_dirty_records` bookkeeping). Idempotent.
    pub fn mark_dirty_block(&self, level: u64, blkid: u64) {
        let mut inner = self.inner.lock();
        inner.dirty_records.insert((level, blkid));
    }

    /// The blocks marked dirty for the next sync (C `dn_dirty_records`).
    #[must_use]
    pub fn dirty_records(&self) -> BTreeSet<(u64, u64)> {
        self.inner.lock().dirty_records.clone()
    }

    /// Free every allocated block (C `dnode_free` + the `dnode_sync_free`
    /// collection): return the on-disk blocks to release to the pool and
    /// empty the block map. The caller (the tx) frees the space and marks
    /// the object's dnode record for the zeroed sync.
    pub fn free_all(&self, txg: Txg) -> Vec<(u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        for (_, _, bp) in inner.bptree.iter() {
            if !bp.is_hole() {
                // Embedded blocks (C `BP_IS_EMBEDDED`) carry their payload in
                // the blkptr itself — the DVA words are payload, not
                // addresses, so freeing them as offsets corrupts the space map
                // (C `kill_blkptr` skips them; the `block_kill` / `free_object`
                // gated paths already carry this guard — B3, 99.08 P1.3).
                if !bp.is_embedded() {
                    // Return every replica (a ditto block reserves one
                    // allocation per DVA, C `metaslab_free` per copy).
                    for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                        freed.push((dva.offset, Self::block_size(bp)));
                    }
                }
            }
        }
        inner.bptree.clear();
        inner.free_txg = txg;
        inner.dirty = true;
        freed
    }

    /// Zero the dnode's on-disk record (C `dnode_sync_free`'s
    /// `memset(dn_phys, 0)` → `dn_type = DMU_OT_NONE`). Call this on the
    /// object-free path — not in [`Self::free_all`], which the reclaim / send-
    /// recv path re-allocates straight after — so a raw/B→A free that returns
    /// the record's home to the space allocator leaves clean bytes: a stale
    /// non-zero `dn_type` / `dn_nlevels` in re-hand-out space skips C's
    /// `dnode_sync` first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
    /// equal-level `dnode_increase_indirection` oops (NOTES_oxidefs_p07x.md §7).
    pub fn zero_phys_for_free(&self) {
        let mut inner = self.inner.lock();
        inner.phys = DnodePhys::zeroed();
        inner.staged.clear();
        inner.dirty_records.clear();
    }

    /// Free the data blocks that fall in `[off, off + len)` (C
    /// `dnode_free_range`, MVP: whole blocks; the dmu layer zeroes the
    /// partial head/tail blocks through `dbuf` writes first). Returns the
    /// on-disk blocks to release and leaves the freed slots as holes (the
    /// extent — and any containing interior block — survives).
    pub fn free_range(&self, off: u64, len: u64) -> Vec<(u64, u64)> {
        let mut inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        let mut freed = Vec::new();
        if blksz == 0 || len == 0 {
            return freed;
        }
        let first = off / blksz;
        let last = (off + len - 1) / blksz;
        for blkid in first..=last.min(inner.bptree.level_maxblkid(0)) {
            if let Some(bp) = inner.bptree.get(0, blkid) {
                if !bp.is_hole() {
                    // Embedded blocks carry their payload in the blkptr — the
                    // DVA words are payload, not addresses (B3, 99.08 P1.3);
                    // the slot still becomes a hole, only the space free is
                    // skipped.
                    if !bp.is_embedded() {
                        // Return every replica (see `free_all`).
                        for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                            freed.push((dva.offset, Self::block_size(bp)));
                        }
                    }
                    inner.bptree.set(0, blkid, BlkPtr::ZERO);
                    // The freed slot sits under its ancestor interior slots:
                    // mark each for (re)serialization so `dnode_sync` re-writes
                    // them (C `dnode_free_range`).
                    Self::mark_ancestors_locked(&mut inner, 0, blkid);
                }
            }
        }
        inner.dirty = true;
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

    // -- clone mechanics (K5: C `dnode_sync_clone` / `dnode_block_*`) ----

    /// The dnode flags (C `dn_flags`).
    #[must_use]
    pub fn flags(&self) -> u8 {
        self.inner.lock().phys.dn_flags
    }

    /// Whether this dnode is a clone (C `DNODE_CLONE`).
    #[must_use]
    pub fn is_clone(&self) -> bool {
        self.flags() & dnode_flags::CLONE != 0
    }

    /// Whether this dnode's blocks are shared with a clone (C `DNODE_CLONED`).
    #[must_use]
    pub fn is_cloned(&self) -> bool {
        self.flags() & dnode_flags::CLONED != 0
    }

    /// Make this dnode a clone of `origin` (C `dnode_sync_clone`, driven by
    /// `dsl_dataset_clone_sync`): copy the origin's on-disk geometry (type /
    /// data block size / bonus / checksum / compress) and its block map —
    /// the **shared** blkptrs, birth included — and set the clone flags on
    /// both sides:
    ///
    /// - this dnode gains [`dnode_flags::CLONE`] | [`dnode_flags::CLONED_OBJECT`]
    ///   (it is a clone, and its object is a clone object);
    /// - `origin` gains [`dnode_flags::CLONED`] | [`dnode_flags::CLONE_OBJECT`]
    ///   (it has been cloned, and its object is a clone origin).
    ///
    /// The clone's block map is a **point-in-time snapshot** of the origin's
    /// (the C `dn_dnext` read-through equivalent): the clone sees exactly the
    /// origin's state at clone time, so blocks the origin allocates after
    /// the clone are outside the clone's extent and read as holes.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — this dnode is already allocated;
    /// - [`Error::NotFound`] — the origin is not allocated.
    pub fn sync_clone(&self, origin: &Dnode) -> OxideResult<()> {
        {
            let inner = self.inner.lock();
            if inner.phys.dn_type != ot::NONE {
                return Err(Error::AlreadyExists);
            }
        }
        let (op_phys, op_tree) = {
            let inner = origin.inner.lock();
            if inner.phys.dn_type == ot::NONE {
                return Err(Error::NotFound);
            }
            (inner.phys, inner.bptree.clone())
        };
        {
            let mut inner = self.inner.lock();
            // The whole phys (geometry + the tail's top-level blkptrs), then
            // the clone flags (the origin's flags — if any — are not a clone's).
            inner.phys = op_phys;
            inner.phys.dn_flags |= dnode_flags::CLONE | dnode_flags::CLONED_OBJECT;
            for (level, blkid, bp) in op_tree.iter() {
                if !bp.is_hole() {
                    inner.bptree.insert(level, blkid, *bp);
                }
            }
            inner.dirty = true;
        }
        {
            let mut inner = origin.inner.lock();
            inner.phys.dn_flags |= dnode_flags::CLONED | dnode_flags::CLONE_OBJECT;
            inner.dirty = true;
        }
        Ok(())
    }

    /// Copy-on-write a shared block into this dnode (C
    /// `dnode_block_remapped`): read the block's current contents — decoding
    /// an embedded payload (LZ4 included) or reading a regular block through
    /// the ARC — and write them to a **freshly allocated** block carrying the
    /// write's birth. The shared block (the origin's copy) is left untouched.
    ///
    /// A hole slot has nothing to copy: the write path allocates fresh
    /// anyway, so this is a no-op returning the hole.
    ///
    /// Callers should invoke this only for blocks shared with a snapshot or
    /// clone (birth ≤ the last snapshot's txg) — for an already-owned block
    /// the in-place [`Self::sync_block`] rewrite is cheaper.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] / [`Error::NotSupported`] — an embedded block
    ///   that cannot be decoded;
    /// - [`Error::NoSpaceLeft`] — the pool is exhausted for the fresh block;
    /// - the mapped ZIO error on a read / write failure.
    pub fn block_remapped(
        &self,
        level: u64,
        blkid: u64,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        let prev = self.block(level, blkid).unwrap_or(BlkPtr::ZERO);
        if prev.is_hole() {
            return Ok(BlkPtr::ZERO);
        }
        // The shared contents (the C `dbuf_read` of the block being remapped).
        let data = if prev.is_embedded() {
            crate::dmu::objset::Objset::decode_embedded_blkptr(prev.to_raw())
        } else {
            arc.read(self.bookmark(level, blkid), &prev, txg, executor)
                .map_err(zio_err)
        }?;
        // The slot no longer points at the shared block: the write below
        // allocates a fresh one and installs the new blkptr with the write's
        // birth (the C `dnode_block_remapped` new-bp install).
        self.set_block(level, blkid, BlkPtr::ZERO);
        self.sync_block(level, blkid, &data, sb, arc, txg, executor)
    }

    /// Adopt a shared block (C `dnode_block_claim`, the `promote` path): the
    /// block's contents are unchanged — claiming is pure bookkeeping. The
    /// block's logical birth moves to `txg` (the promotion txg), marking it
    /// as owned by this dnode from `txg` on, and [`dnode_flags::CLONE`] is
    /// set on this dnode (its blocks are shared with the former origin —
    /// which becomes a clone of this one on promotion).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] — the slot is not allocated (beyond the extent)
    /// or is a hole.
    pub fn block_claim(&self, level: u64, blkid: u64, txg: Txg) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        let bp = match inner.bptree.get(level, blkid).copied() {
            Some(bp) if !bp.is_hole() => bp,
            _ => return Err(Error::NotFound),
        };
        let mut bp = bp;
        bp.birth_word[1] = txg.0.max(1);
        inner.bptree.set(level, blkid, bp);
        inner.phys.dn_flags |= dnode_flags::CLONE;
        inner.dirty = true;
        Ok(())
    }

    /// Birth-gated free of one block (C `dnode_block_kill`): free the block
    /// only if it is not shared — i.e. its birth txg is strictly after
    /// `snap_txg` (the last snapshot before the destroyed one;
    /// [`Txg::INITIAL`] when there is no earlier snapshot). A shared block
    /// (birth ≤ `snap_txg`) survives on disk — the other holder still
    /// references it — and its slot is left untouched.
    ///
    /// Returns the on-disk blocks to release to the pool. Embedded blocks
    /// return nothing: their space lives in the dnode record, not on the
    /// device. The caller re-serializes the block's ancestor interior chain
    /// at sync and frees the returned space.
    pub fn block_kill(&self, level: u64, blkid: u64, snap_txg: Txg) -> Vec<(u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        let bp = match inner.bptree.get(level, blkid).copied() {
            Some(bp) if !bp.is_hole() => bp,
            _ => return freed, // a hole (or missing slot): nothing to free
        };
        if bp.birth_word[1] <= snap_txg.0 {
            return freed; // shared with a snapshot at/after this txg
        }
        if !bp.is_embedded() {
            // Return every replica (a ditto block reserves one allocation
            // per DVA, C `metaslab_free` per copy).
            for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                freed.push((dva.offset, Self::block_size(&bp)));
            }
        }
        inner.bptree.set(level, blkid, BlkPtr::ZERO);
        Self::mark_ancestors_locked(&mut inner, level, blkid);
        inner.dirty = true;
        freed
    }

    /// Free the object's blocks with sharing awareness (C
    /// `dnode_free_object` with the `dnode_block_kill` gate): each non-hole
    /// block is freed only if its birth txg is strictly after `snap_txg`
    /// (the last snapshot before the destroyed one; [`Txg::INITIAL`] when
    /// there is none earlier). Shared blocks (birth ≤ `snap_txg`) survive on
    /// disk — a snapshot, clone, or the origin still references them — and
    /// stay in the block map; unique blocks are holed out and returned.
    ///
    /// The caller (the objset / DSL destroy path) returns the freed blocks
    /// to the pool allocator, frees the 512-byte dnode record, and re-syncs
    /// the durable state (the shared blocks themselves need no write — the
    /// allocator record is the source of truth).
    pub fn free_object(&self, txg: Txg, snap_txg: Txg) -> Vec<(u64, u64)> {
        let mut inner = self.inner.lock();
        let mut freed = Vec::new();
        let slots: Vec<(u64, u64, BlkPtr)> =
            inner.bptree.iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        for (level, blkid, bp) in slots {
            if bp.is_hole() || bp.birth_word[1] <= snap_txg.0 {
                continue; // unallocated, or shared — the other holder keeps it
            }
            if !bp.is_embedded() {
                // Return every replica (a ditto block reserves one
                // allocation per DVA, C `metaslab_free` per copy).
                for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
                    freed.push((dva.offset, Self::block_size(&bp)));
                }
            }
            inner.bptree.set(level, blkid, BlkPtr::ZERO);
        }
        inner.free_txg = txg;
        inner.dirty = true;
        freed
    }

    // -- queries (C `dnode_next_offset` / `dnused`) ----------------------

    /// The object's used space (C `dnode_space`): the sum of the
    /// allocated (non-hole) blocks' physical sizes, plus the bonus.
    #[must_use]
    pub fn space(&self, include_children: bool) -> u64 {
        let inner = self.inner.lock();
        let mut s = 0u64;
        if include_children {
            for (_, _, bp) in inner.bptree.iter() {
                if !bp.is_hole() {
                    s += Self::block_size(bp);
                }
            }
        }
        s + inner.phys.dn_bonuslen as u64
    }

    // -- locked accessors (C `dn_phys` / `dn_dbufs` queries) -----------

    /// A copy of the on-disk dnode (the C `dn_phys`).
    #[must_use]
    pub fn phys(&self) -> DnodePhys {
        self.inner.lock().phys
    }

    /// The data block size (C `dn_get_dblksize`).
    #[must_use]
    pub fn dblksz(&self) -> u64 {
        self.inner.lock().phys.dblksz()
    }

    /// The blkptr of block `(level, blkid)`, if the slot is allocated
    /// (the C `dn_dbufs` lookup).
    #[must_use]
    pub fn block(&self, level: u64, blkid: u64) -> Option<BlkPtr> {
        self.inner.lock().bptree.get(level, blkid).copied()
    }

    /// Install the blkptr of block `(level, blkid)` (the C `dn_dbufs` update;
    /// the `sync_block` install after the write completes).
    pub fn set_block(&self, level: u64, blkid: u64, bp: BlkPtr) {
        let mut inner = self.inner.lock();
        inner.bptree.set(level, blkid, bp);
    }

    /// The highest allocated level of the tree (`0` = one-level; the C
    /// `dn_nlevels − 1`).
    #[must_use]
    pub fn top_level(&self) -> u64 {
        self.inner.lock().bptree.top_level()
    }

    /// The highest allocated blkid at `level` (the C `bptree_maxblkid`).
    #[must_use]
    pub fn level_maxblkid(&self, level: u64) -> u64 {
        self.inner.lock().bptree.level_maxblkid(level)
    }

    /// A snapshot of the whole block map (for queries that walk many
    /// blocks without holding the lock between steps).
    #[must_use]
    pub fn bptree(&self) -> Bptree {
        self.inner.lock().bptree.clone()
    }

    /// The next hole (unallocated or freed block) at or after `offset`
    /// (C `dnode_next_offset` with `DNODE_FIND_HOLE`; past the end returns
    /// the aligned offset).
    #[must_use]
    pub fn next_offset(&self, offset: u64) -> u64 {
        let inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        if blksz == 0 {
            return offset;
        }
        let maxblkid = inner.bptree.level_maxblkid(0);
        let mut blkid = offset / blksz;
        loop {
            if blkid > maxblkid {
                return blkid * blksz; // past the extent: a hole
            }
            match inner.bptree.get(0, blkid) {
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
        let inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        if blksz == 0 || inner.bptree.is_empty() {
            return 0;
        }
        (inner.bptree.level_maxblkid(0) + 1) * blksz
    }

    /// The next allocated blkid at `level` at or after `blkid` (C
    /// `dnode_get_next_blkid`, forward search).
    #[must_use]
    pub fn get_next_blkid(&self, level: u64, blkid: u64) -> Option<u64> {
        let inner = self.inner.lock();
        let mut found = None;
        inner.bptree.iterate(|lvl, id, _| {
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
        self.inner.lock().phys.dn_type != ot::NONE
    }

    /// Whether the dnode is being freed in an in-flight txg (C
    /// `dn_free_txg != 0`).
    #[must_use]
    pub fn is_freeing(&self) -> bool {
        self.inner.lock().free_txg != Txg::INITIAL
    }

    /// Whether this is a first-time allocation in the open context (C
    /// `dn_allocated_txg == tx->tx_txg` in `dnode_sync`).
    #[must_use]
    pub fn is_fresh_alloc(&self, txg: Txg) -> bool {
        self.inner.lock().allocated_txg == txg
    }

    /// The txg that allocated / reallocated this dnode (C `dn_allocated_txg`).
    #[must_use]
    pub fn allocated_txg(&self) -> Txg {
        self.inner.lock().allocated_txg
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
    /// A non-hole, non-embedded slot is re-written **in place** (C's DVA
    /// reused) only when the new block's physical size fits the old one
    /// (`lsize <= prev.psize`). This path always writes uncompressed
    /// (`compress=Off`, so `psize == lsize`); when C stored the slot
    /// compressed, its on-disk allocation is smaller than `lsize`, and an
    /// in-place write would overflow it into the next allocation and clobber
    /// a neighbor. In that case the block is re-allocated at a fresh offset
    /// and C's old allocation is released — mirroring C `dbuf_write` /
    /// `dnode_alloc_block` re-allocating on growth.
    ///
    /// The returned blkptr is the one to trust (resolved `psize` /
    /// checksum).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is exhausted; the mapped ZIO error
    /// otherwise (see [`zio_err`]).
    pub fn sync_block(
        &self,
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
        // Snapshot the previous blkptr — the I/O below runs with the dnode
        // lock released (snapshot → write → install, PLAN §4.7).
        let prev = self.block(level, blkid).unwrap_or(BlkPtr::ZERO);

        // -- Klaras embedded block (C `encode_embedded_bp_compressed`) ----
        // A slot that already holds an **embedded** block must be re-written
        // as an embedded block (the C `zio_compress` path): the compressed
        // payload is packed into the blkptr's 112 payload words — no device
        // I/O, no allocation. C reads the bytes back from the blkptr words
        // (`decode_embedded_bp_compressed`), and the dnode record (the tail
        // carrying this blkptr) is re-written by the caller (C `dnode_sync`
        // + the record write in `Objset::sync_dnode_record`). The encoding
        // mirrors C byte-for-byte: `memset(bp, 0)` → embedded/compress/
        // byteorder → `BPE_SET_LSIZE/PSIZE` → payload → etype 0 /
        // `BP_SET_TYPE` (the dnode type) / `BP_SET_LEVEL` → logical birth.
        // If LZ4 is unavailable or the on-disk form (4-byte BE length +
        // payload) exceeds the 112-byte payload, C falls back to a regular
        // block — the regular path below, which must *allocate* (the
        // embedded slot's `blk_dva` words are payload, not an address).
        if prev.is_embedded() {
            if let Some(compressed) = lz4_compress(data).filter(|c| c.len() <= BPE_PAYLOAD_SIZE) {
                let mut raw = BlkPtrRaw::ZERO; // C: `memset(bp, 0, sizeof (*bp))`
                raw.bpe_set_sizes(lsize, compressed.len() as u64);
                raw.blk_prop |= ((ZioCompress::Lz4.as_u8() as u64) & 0x7F) << 32;
                raw.blk_prop |= 1u64 << 39; // `BP_SET_EMBEDDED`
                raw.blk_prop |= 1u64 << 63; // `BP_SET_BYTEORDER(ZFS_HOST_BYTEORDER)` (LE)
                                            // `BPE_SET_ETYPE(bp, BP_EMBEDDED_TYPE_DATA)` — 0 (bits 40–47).
                raw.blk_prop |= (self.phys().dn_type as u64 & 0xFF) << 48; // `BP_SET_TYPE`
                raw.blk_prop |= ((level & 0x1F) as u64) << 56; // `BP_SET_LEVEL`
                                                               // `BP_SET_LOGICAL_BIRTH(bp, zio->io_txg)` — `blk_birth_word[1]`
                                                               // (a non-payload word; the physical birth stays 0 — C
                                                               // `BP_GET_PHYSICAL_BIRTH` falls back to the logical birth).
                raw.blk_birth_word[1] = txg.0.max(1);
                raw.bpe_set_payload(&compressed);
                let new_bp = BlkPtr::from_raw(raw);
                self.set_block(level, blkid, new_bp);
                return Ok(new_bp);
            }
            // Fallback: the slot is not a hole — but its DVA words are
            // payload, so a regular block must be freshly allocated (with the
            // pool's ditto replica count).
            let offs = sb.alloc_block_replicas(lsize, sb.mos_copies())?;
            return self.write_regular(zb, lsize, offs, level, data, txg, arc, executor);
        }

        let offs = if prev.is_hole() {
            sb.alloc_block_replicas(lsize, sb.mos_copies())?
        } else if lsize > prev.psize {
            // C stored this slot compressed, so its on-disk allocation is
            // `prev.psize < lsize` bytes. Re-writing it uncompressed
            // (`compress=Off`, `psize == lsize`) at C's offset would overflow
            // C's smaller allocation into the next allocation and clobber it
            // (surfacing as the neighbor's `BadChecksum` on the next read).
            // Re-allocate fresh replicas (C `dbuf_write` / `dnode_alloc_block`
            // re-allocate on growth), then release C's now-orphaned
            // allocation(s).
            // Allocate **before** freeing so a `NoSpaceLeft` leaves the pool
            // (and the still-referenced old block) untouched.
            let offs = sb.alloc_block_replicas(lsize, sb.mos_copies())?;
            // Release the old block's **every** replica (each reserved space,
            // C `metaslab_free` per copy) so a triplicated slot does not leak
            // two of its three allocations.
            let prev_offs = [
                prev.blk_dva[0].offset,
                prev.blk_dva[1].offset,
                prev.blk_dva[2].offset,
            ];
            sb.free_block_replicas(&prev_offs, prev.psize);
            offs
        } else {
            // In place: reuse the old block's existing replicas (however many
            // — 1 for a legacy pool, up to 3 for a ditto pool). C re-writes a
            // block in place over its current DVAs; it does not grow a
            // single-copy block into a triplicated one.
            [
                prev.blk_dva[0].offset,
                prev.blk_dva[1].offset,
                prev.blk_dva[2].offset,
            ]
        };
        self.write_regular(zb, lsize, offs, level, data, txg, arc, executor)
    }

    /// The regular (non-embedded) block write: drive the write-through ARC
    /// write for every replica (C `dbuf_write`), installing the merged final
    /// blkptr (all replicas) in the bptree. Split out so the embedded branch
    /// (above) can share it.
    fn write_regular(
        &self,
        zb: Zbookmark,
        lsize: u64,
        offs: [u64; 3],
        level: u64,
        data: &[u8],
        txg: Txg,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<BlkPtr> {
        // Every non-zero replica gets an independent ARC write and the merged
        // blkptr carries them all (C `zp_copies` replicas, see
        // [`arc_write_replicas`]). The block type stays the blkptr default
        // (0) — this path carries the object type in the dnode's `dn_type`,
        // not the block's `bp_type`.
        let final_bp = arc_write_replicas(
            zb,
            lsize,
            &offs,
            0,
            level as u8,
            ZioCompress::Off,
            data,
            txg,
            arc,
            executor,
        )?;
        self.set_block(level, zb.blkid, final_bp);
        Ok(final_bp)
    }

    /// Write a spill block (C `dnode_set_spill` + the spill dbuf write): allocate
    /// a device block, write `data` through the ARC at the spill bookmark
    /// ([`SPILL_BLKID`]), and install the resulting blkptr in the dnode's spill
    /// slot. The spill block is not in the level-0 tree — it is named only by
    /// the spill slot (C `dmu_recv_spill` / `dbuf_spill_set_blksz`).
    ///
    /// The dnode record (carrying the new spill slot) is re-written by the
    /// caller (C `dnode_sync` + the record write in `Objset::sync_dnode_record`).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn sync_spill(
        &self,
        blksz: u64,
        data: &[u8],
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let zb = self.bookmark(0, SPILL_BLKID);
        // The spill block is MOS metadata — it is written with the pool's
        // ditto replica count (C `os_copies`), like every other non-embedded
        // MOS block.
        let offs = sb.alloc_block_replicas(blksz, sb.mos_copies())?;
        let final_bp = arc_write_replicas(
            zb,
            blksz,
            &offs,
            0,
            0,
            ZioCompress::Off,
            data,
            txg,
            arc,
            executor,
        )?;
        self.set_spill(final_bp);
        Ok(())
    }

    /// Install an **embedded** block at level 0 / `blkid` (C `encode_embedded_bp`
    /// / `encode_embedded_bp_compressed`): pack `payload` into the blkptr's
    /// inline payload words — no device I/O, no allocation (the `blk_dva` words
    /// carry the payload, not an address). The caller allocates the slot first
    /// (C `dnode_alloc_block`) and re-writes the dnode record after (C
    /// `dnode_sync` + `Objset::sync_dnode_record`).
    ///
    /// `etype`, `compression`, `lsize` and `psize` are taken verbatim from the
    /// received `DRR_WRITE_EMBEDDED` record (C `dmu_write_embedded`), so a
    /// re-send of the reconstructed blkptr is byte-identical to the source.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `psize` exceeds the inline payload size.
    pub fn set_embedded_block(
        &self,
        blkid: u64,
        etype: u8,
        compression: u8,
        lsize: u64,
        psize: u64,
        payload: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        if psize as usize > BPE_PAYLOAD_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut raw = BlkPtrRaw::ZERO; // C: `memset(bp, 0, sizeof (*bp))`
        raw.bpe_set_sizes(lsize, psize);
        raw.blk_prop |= ((compression as u64) & 0x7F) << 32; // compress
        raw.blk_prop |= 1u64 << 39; // `BP_SET_EMBEDDED`
        raw.blk_prop |= ((etype as u64) & 0xFF) << 40; // `BPE_SET_ETYPE`
        raw.blk_prop |= ((self.phys().dn_type as u64) & 0xFF) << 48; // `BP_SET_TYPE`
        raw.blk_prop |= (0u64 & 0x1F) << 56; // `BP_SET_LEVEL(0)`
        raw.blk_prop |= 1u64 << 63; // `BP_SET_BYTEORDER(ZFS_HOST_BYTEORDER)` (LE)
        raw.blk_birth_word[1] = txg.0.max(1); // `BP_SET_LOGICAL_BIRTH(bp, zio->io_txg)`
        raw.bpe_set_payload(&payload[..(psize as usize).min(payload.len())]);
        self.set_block(0, blkid, BlkPtr::from_raw(raw));
        Ok(())
    }

    /// Serialize the block map into the on-disk dnode (C `dnode_sync`):
    ///
    /// 0. **free gate** (C `dnode_sync`: `freeing_dnode = dn_free_txg > 0 &&
    ///    dn_free_txg <= txg`): a dnode being freed in this (or an earlier)
    ///    txg never (re)serializes its blocks — `dnode_sync_free` zeroes the
    ///    record (`memset(dn_phys, 0)` → `dn_type = DMU_OT_NONE`) and drops
    ///    `dn_used` to the dnode record. The unique blocks were already
    ///    collected and released by the caller's free path; the shared ones
    ///    (birth ≤ the snapshot's txg) are holed out of the record, **not**
    ///    rewritten — the other holder still references them on disk;
    /// 1. re-write every **dirty** interior block (its 32 child blkptrs,
    ///    child level before parent — the data blocks were already written);
    /// 2. copy the top-level blkptrs into the dnode tail and refresh
    ///    `dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used`;
    ///
    /// A freshly allocated dnode (`dn_allocated_txg == txg`, C `dnode_sync`
    /// first-alloc path) needs no block (re)serialization: [`Self::allocate`]
    /// already wrote the type / bonus / blkptr count to the record, and a
    /// new dnode has no blocks to sync.
    ///
    /// The caller writes the dnode's 512-byte record (and the superblock)
    /// **after** this returns — never before.
    ///
    /// `dirty` is the set of `(level, blkid)` blocks this txg touched
    /// (the C `dn_dirty_records` list).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the tree exceeds [`MAX_NLEVELS`];
    /// - [`Error::NoSpaceLeft`] / the mapped ZIO error on a write failure.
    pub fn dnode_sync(
        &self,
        dirty: &BTreeSet<(u64, u64)>,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        // Free gate first (C `dnode_sync` → `dnode_sync_free`): a dnode being
        // freed in this (or an earlier) txg syncs to a fully zeroed record —
        // no block may be (re)written, not even a shared one still sitting
        // in the in-memory map (C `dnode_sync_free` memsets the phys, and
        // `dsl_dataset_block_kill` keeps the shared block *on disk* but out
        // of the record, and `dnode_diduse_space(-used)` drops it out of
        // `dn_used`).
        {
            let mut inner = self.inner.lock();
            if inner.free_txg != Txg::INITIAL && inner.free_txg <= txg {
                inner.phys.set_bonuslen(0);
                inner.phys.dn_type = ot::NONE;
                inner.phys.dn_bonustype = ot::NONE;
                inner.phys.dn_nlevels = 0;
                inner.phys.clear_blocks();
                inner.phys.dn_nblkptr = 0;
                inner.phys.dn_maxblkid = 0;
                inner.phys.dn_used = DNODE_BYTES;
                inner.staged.clear();
                inner.dirty_records.clear();
                return Ok(());
            }
        }

        // Snapshot the block map (I/O runs with the dnode lock released —
        // snapshot → write → install, PLAN §4.7). The map is only ever
        // *appended to / upgraded* during this sync, so the slot set is
        // stable across the walk.
        let tree = self.bptree();
        if tree.is_empty() {
            // No blocks: a zeroed extent (C: a freeing dnode syncs to
            // `dn_nlevels == 0`). A bonus-holding dnode must still carry
            // `dn_nblkptr == 1` so C reads the bonus at K2's fixed offset
            // (after exactly one blkptr), not at the core.
            let used = self.space(true);
            let mut inner = self.inner.lock();
            inner.phys.dn_nlevels = 0;
            inner.phys.clear_blocks();
            inner.phys.dn_nblkptr = if inner.phys.dn_bonuslen > 0 { 1 } else { 0 };
            inner.phys.dn_maxblkid = 0;
            inner.phys.dn_used = used;
            return Ok(());
        }

        let top = tree.top_level();
        if top + 1 > MAX_NLEVELS as u64 {
            return Err(Error::NotSupported);
        }
        // Honor the dnode's own interior-block geometry (C `dn_indblkshift`):
        // each interior block it (re)serializes carries `indblkptrs` child
        // blkptrs (oxide's 4 KiB default, shift 12 → 32; a C-origin object
        // may be larger, e.g. 17 → 1024).
        let indblkptrs = Self::indblkptrs(&self.phys()) as usize;
        if indblkptrs == 0 {
            return Err(Error::Corrupt);
        }
        let indblkptrs64 = indblkptrs as u64;

        // 1) the interior blocks, child level before parent. Each block's
        //    children are read from a *fresh* snapshot: a child level written
        //    earlier in this walk carries its just-installed blkptrs (C
        //    `dnode_sync` serializes on the live `dn_dbufs`).
        for level in 1..=top {
            let maxblk = tree.level_maxblkid(level);
            for i in 0..=maxblk {
                if !dirty.contains(&(level, i)) {
                    continue; // an untouched interior block stays on disk
                }
                let children = self.bptree();
                let mut buf = vec![0u8; indblkptrs * mem::size_of::<BlkPtrRaw>()];
                for j in 0..indblkptrs {
                    let cbid = i * indblkptrs64 + j as u64;
                    let cbp = children
                        .get(level - 1, cbid)
                        .copied()
                        .unwrap_or(BlkPtr::ZERO);
                    let raw = blkptr_raw_to_bytes(&cbp.to_raw());
                    let off = j * mem::size_of::<BlkPtrRaw>();
                    buf[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
                }
                self.sync_block(level, i, &buf, sb, arc, txg, executor)?;
            }
        }

        // 2) the top-level blkptrs into the dnode tail (the live map: a top
        //    block written in step 1 carries its final blkptr now). A
        //    bonus-holding dnode exposes only `blkptr[0]` in the tail.
        let ntop = (tree.level_maxblkid(top) + 1)
            .min(DN_MAX_NBLKPTR as u64)
            .min(Self::tail_nblkptr(self.phys().dn_bonuslen)) as usize;
        let mut top_bps = Vec::with_capacity(ntop);
        for i in 0..ntop {
            top_bps.push(self.block(top, i as u64).unwrap_or(BlkPtr::ZERO));
        }

        // 3) the accounting fields (C `dnode_sync`).
        let maxblkid = tree.level_maxblkid(0);
        let used = self.space(true);
        let mut inner = self.inner.lock();
        inner.phys.dn_nlevels = (top + 1) as u8;
        for (i, bp) in top_bps.iter().enumerate() {
            inner.phys.set_blkptr(i, *bp);
        }
        inner.phys.dn_nblkptr = ntop as u8;
        inner.phys.dn_maxblkid = maxblkid;
        inner.phys.dn_used = used;
        Ok(())
    }

    // -- load path (C `dnode_hold` + the `dbuf` reads) -------------------

    /// Load the block map from disk (C `dnode_hold_impl` + the interior-block
    /// `dbuf_read`s): materialize every `(level, blkid) → BlkPtr` the on-disk
    /// dnode references, expanding top-down. Must run right after
    /// [`Self::from_phys`], before any read/write.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — more than [`MAX_NLEVELS`] levels on disk;
    /// - [`Error::Corrupt`] — an interior block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn load_blocks(
        &self,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let phys = self.phys();
        if phys.dn_nlevels == 0 || phys.dn_nblkptr == 0 || phys.dn_used == 0 {
            // An empty object (no blocks), or a C **embedded** dnode whose
            // tail holds inline payload/bonus bytes (SA master, unlinked set,
            // root znode) rather than block pointers. Both carry
            // `dn_nlevels == 1` and `dn_nblkptr > 0`, so the level/pointer
            // checks alone don't distinguish them — but neither has any
            // allocated data block, which `dn_used == 0` captures (C
            // `dnode_diduse_space` keeps `dn_used` at 0 until a real block
            // lands). Reading such a tail as blkptrs would decode the inline
            // bytes into bogus sizes and over-free on the `free_all` path.
            return Ok(());
        }
        if phys.dn_nlevels > MAX_NLEVELS {
            return Err(Error::NotSupported);
        }
        // Honor the dnode's own interior-block geometry (C `dn_indblkshift`):
        // oxide objects are 4 KiB (shift 12, 32 blkptrs/block), but a C-origin
        // object may carry a larger shift (e.g. 17 → 128 KiB = 1024 blkptrs),
        // so both the block size and the children-per-block are derived from
        // the dnode, not the [`IND_BLOCKSIZE`] / [`IND_BLOCKPTRS`] defaults.
        let indblkptrs = Self::indblkptrs(&phys) as usize;
        if indblkptrs == 0 {
            // `dn_indblkshift < 7` would hold < 1 blkptr — malformed.
            return Err(Error::Corrupt);
        }
        let indblksize = indblkptrs * mem::size_of::<BlkPtrRaw>();
        let top = phys.dn_nlevels as u64 - 1;
        // A bonus-holding dnode exposes only `blkptr[0]` in the tail (the
        // interior-block pointer) — the bonus occupies the rest of the tail,
        // so never read the (overlapping) higher slots as blkptrs.
        let nblkptr = (phys.dn_nblkptr as usize).min(Self::tail_nblkptr(phys.dn_bonuslen) as usize);
        let maxblkid = phys.dn_maxblkid;

        // Expand top-down (a stack): seed with the dnode tail's top-level
        // slots, then each non-hole interior block decodes its level-(L−1)
        // children. Only slots inside the on-disk extent are kept — level 0
        // is bounded by `dn_maxblkid`, an intermediate level by its parent's
        // 32-slot window — the rest are beyond the extent and unallocated.
        // (The I/O runs with the dnode lock released — snapshot → read →
        // install, PLAN §4.7.)
        let mut blocks: Vec<(u64, u64, BlkPtr)> = Vec::new();
        let mut frontier: Vec<(u64, u64, BlkPtr)> = (0..nblkptr)
            .map(|i| (top, i as u64, phys.blkptr(i)))
            .collect();
        while let Some((lvl, id, bp)) = frontier.pop() {
            blocks.push((lvl, id, bp));
            if lvl == 0 || bp.is_hole() {
                continue; // a leaf, or a hole (nothing below it)
            }
            let zb = self.bookmark(lvl, id);
            let data = arc.read(zb, &bp, txg, executor).map_err(zio_err)?;
            if data.len() != indblksize {
                return Err(Error::Corrupt);
            }
            let indblkptrs64 = indblkptrs as u64;
            let child_max = if lvl - 1 == 0 {
                maxblkid
            } else {
                id * indblkptrs64 + (indblkptrs64 - 1)
            };
            for j in 0..indblkptrs {
                let cbid = id * indblkptrs64 + j as u64;
                if cbid > child_max {
                    continue; // beyond the on-disk extent: unallocated
                }
                let off = j * mem::size_of::<BlkPtrRaw>();
                let raw = blkptr_raw_from_bytes(&data[off..off + mem::size_of::<BlkPtrRaw>()]);
                frontier.push((lvl - 1, cbid, BlkPtr::from_raw(raw)));
            }
        }
        // Install the whole map at once (C `dnode_hold` populates `dn_dbufs`
        // after the reads complete).
        let mut inner = self.inner.lock();
        for (lvl, id, bp) in blocks {
            inner.bptree.insert(lvl, id, bp);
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
    use crate::dmu::space::{IND_BLOCKSIZE, MAX_DATA_BLOCKS};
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
        dn: &Dnode,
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
            // Every ancestor interior block (if the tree is promoted) must be
            // (re)serialized at sync — the full parent chain, not just level 1.
            for anc in dn.ancestor_chain(0, blkid) {
                dirty.insert(anc);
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
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert!(dn.is_allocated());
        assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);
        assert_eq!(dn.phys().dblksz(), DBLKSZ);
        assert_eq!(dn.phys().dn_nlevels, 1);
        assert_eq!(dn.phys().dn_nblkptr, DN_MAX_NBLKPTR as u8); // no bonus → 3
        assert!(dn.is_dirty());
        assert_eq!(dn.allocated_txg(), TXG);
        // C parity: double-allocate is rejected.
        assert_eq!(
            dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0),
            Err(Error::AlreadyExists)
        );
        assert_eq!(
            dn.allocate(TXG, ot::NONE, DBLKSZ, ot::NONE, 0),
            Err(Error::AlreadyExists)
        );

        let bad = Dnode::new(OS, OBJ, 4096);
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
    fn bonus_dnode_carries_exactly_one_blkptr() {
        // C locates the bonus at `core(64) + dn_nblkptr * sizeof(blkptr_t)`;
        // K2 anchors it after exactly one blkptr (fixed tail offset). So every
        // bonus-holding dnode must serialize with `dn_nblkptr == 1` (a bonus of
        // any length ≤ `DN_OLD_MAX_BONUSLEN` = 320 fits), and a bonus-less
        // dnode exposes all `DN_MAX_NBLKPTR` slots. A non-NONE bonus type with
        // length 0 is rejected by `validate_attributes`.
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert_eq!(dn.phys().dn_nblkptr, DN_MAX_NBLKPTR as u8); // no bonus → 3

        for bonuslen in [1usize, 56, 128, 192, 320] {
            let dn = Dnode::new(OS, OBJ, 4096);
            dn.allocate(
                TXG,
                ot::PLAIN_FILE_CONTENTS,
                DBLKSZ,
                ot::UINT64_OTHER,
                bonuslen as u16,
            )
            .unwrap();
            assert_eq!(dn.phys().dn_nblkptr, 1, "bonuslen {bonuslen}");
        }
    }

    #[test]
    fn setbonuslen_zeroes_the_dropped_tail() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 320)
            .unwrap();
        dn.set_bonus(&[0xAB; DN_OLD_MAX_BONUSLEN]);
        dn.set_bonuslen(128).unwrap();
        assert_eq!(dn.phys().dn_bonuslen, 128);
        assert_eq!(&dn.phys().bonus()[..128], &[0xAB; 128]);
        assert_eq!(&dn.phys().bonus()[128..], &[0u8; 192]); // tail zeroed
        assert_eq!(
            dn.set_bonuslen(DN_OLD_MAX_BONUSLEN as u16 + 1),
            Err(Error::InvalidArgument)
        );
    }

    #[test]
    fn set_bonus_caps_a_corrupt_bonuslen() {
        // Audit Finding #14: a dnode whose on-disk `dn_bonuslen` is corrupt
        // (beyond the bonus area) must not OOB-slice `bonus_mut()[..n]` /
        // `data[..n]` on `set_bonus` (a kernel oops on a storage path) — the
        // copy is capped by the bonus area itself.
        let dn0 = Dnode::new(OS, OBJ, 4096);
        dn0.allocate(TXG, ot::ZVOL, DBLKSZ, ot::UINT64_OTHER, 16)
            .unwrap();
        let mut phys = dn0.phys();
        phys.set_bonuslen(u16::MAX); // the corrupt on-disk value (raw setter)
        let dn = Dnode::from_phys(OS, OBJ, 4096, phys);
        let area = dn.phys().bonus().len();
        // `data` longer than the bonus area: pre-fix this sliced
        // `bonus_mut()[..n]` past the buffer (a panic).
        let data = vec![0xAB; area + 80];
        dn.set_bonus(&data);
        assert_eq!(
            dn.phys().bonus()[..],
            vec![0xAB; area],
            "the copy is capped by the bonus area"
        );
    }

    #[test]
    fn setdblksz_gated_on_maxblkid_zero() {
        // C `dnode_set_blksz` gates on `dn_maxblkid == 0`: block 0 may be
        // allocated (the ZAP micro→fat case re-sizes it in place), but a block
        // past it, or an interior level, must not be.
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        dn.set_dblksz(8192).unwrap(); // no blocks: allowed
        assert_eq!(dn.phys().dblksz(), 8192);
        dn.alloc_block(0, 0).unwrap(); // only block 0: still allowed (C)
        dn.set_dblksz(4096).unwrap();
        assert_eq!(dn.phys().dblksz(), 4096);
        dn.alloc_block(0, 1).unwrap(); // a block past 0: rejected (C)
        assert_eq!(dn.set_dblksz(512), Err(Error::NotSupported));
        assert_eq!(dn.set_dblksz(12345), Err(Error::InvalidArgument));
    }

    #[test]
    fn reallocate_requires_allocated_and_empty() {
        let dn = Dnode::new(OS, OBJ, 4096);
        assert_eq!(
            dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0),
            Err(Error::NotFound)
        );
        dn.allocate(TXG, ot::ZVOL, DBLKSZ, ot::NONE, 0).unwrap();
        dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0).unwrap();
        assert_eq!(dn.phys().dblksz(), 8192);
        dn.alloc_block(0, 0).unwrap();
        assert_eq!(
            dn.reallocate(TXG, ot::ZVOL, 512, ot::NONE, 0),
            Err(Error::NotSupported)
        );
    }

    // -- the block map ----------------------------------------------------

    #[test]
    fn alloc_block_maps_top_level_and_bounds() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        // Levels above the (empty) tree's top have no room to hang off yet
        // (a level-0 write below promotes first) — `NotSupported`, not a
        // blkid-bound error.
        assert_eq!(dn.alloc_block(1, 0), Err(Error::NotSupported));
        assert_eq!(
            dn.alloc_block(1, DN_MAX_NBLKPTR as u64),
            Err(Error::NotSupported)
        );
        assert_eq!(dn.alloc_block(2, 0), Err(Error::NotSupported));

        // While the tree is one level, data blocks are held directly in the
        // dnode tail — no interior slots at all.
        for blkid in 0..3 {
            dn.alloc_block(0, blkid).unwrap();
            assert!(dn.bptree().contains(0, blkid));
            assert!(!dn.bptree().contains(1, 0));
        }
        assert_eq!(dn.bptree().count(), 3);
        // Blkid 3 promotes the tree (C `dnode_increase_indirection`): the
        // top slot enters the map; the existing coordinates are unchanged.
        dn.alloc_block(0, 3).unwrap();
        assert!(dn.bptree().contains(0, 3));
        assert!(dn.bptree().contains(1, 0));
        assert!(!dn.bptree().contains(1, 1));
        assert_eq!(dn.bptree().count(), 5); // 4 data + 1 interior
                                            // Block 32 lands under top slot 1.
        dn.alloc_block(0, 32).unwrap();
        assert!(dn.bptree().contains(1, 1));
        // Re-allocation is idempotent.
        dn.alloc_block(0, 5).unwrap();
        assert!(dn.bptree().contains(0, 5));
        // Fill level 0 up to the two-level extent (96 blocks).
        for blkid in 33..MAX_DATA_BLOCKS {
            dn.alloc_block(0, blkid).unwrap();
        }
        assert_eq!(dn.level_maxblkid(0), MAX_DATA_BLOCKS - 1);
        assert!(dn.bptree().contains(1, 2));
        assert!(dn.bptree().contains(0, MAX_DATA_BLOCKS - 1));
        assert_eq!(dn.top_level(), 1);

        // Blkid 96 (one past the two-level extent) now PROMOTES the tree to
        // level 2 instead of failing — the N-level generalization: the
        // level-1 slot `96 / 32 = 3` and the top slot `(2, 0)` enter the map.
        assert_eq!(dn.alloc_block(0, MAX_DATA_BLOCKS), Ok(()));
        assert_eq!(dn.top_level(), 2);
        assert!(dn.bptree().contains(0, MAX_DATA_BLOCKS));
        assert!(dn.bptree().contains(1, MAX_DATA_BLOCKS / IND_BLOCKPTRS));
        assert!(dn.bptree().contains(2, 0));
    }

    // -- the commit path ---------------------------------------------------

    #[test]
    fn sync_one_level_serializes_top_blkptrs() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 2, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.phys().dn_nlevels, 1);
        assert_eq!(dn.phys().dn_nblkptr, 2);
        let bp0 = dn.phys().blkptr(0);
        let bp1 = dn.phys().blkptr(1);
        assert!(!bp0.is_hole() && !bp1.is_hole());
        assert_eq!(bp0.lsize, DBLKSZ);
        // The space allocator is first-fit from DATA_START.
        let expect0 = crate::dmu::space::DATA_START;
        assert_eq!(bp0.blk_dva[0].offset, expect0);
        assert_eq!(bp1.blk_dva[0].offset, expect0 + DBLKSZ);
        // The accounting fields.
        assert_eq!(dn.phys().dn_maxblkid, 1);
        assert_eq!(dn.phys().dn_used, 2 * DBLKSZ);
        assert_eq!(dn.space(true), 2 * DBLKSZ);
    }

    #[test]
    fn sync_two_levels_writes_data_then_interior() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        // 33 data blocks → 2 interior blocks (top slots 0 and 1).
        write_n_blocks(&dn, 33, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.phys().dn_nlevels, 2);
        assert_eq!(dn.phys().dn_nblkptr, 2);
        assert_eq!(dn.phys().dn_maxblkid, 32);
        assert_eq!(dn.phys().dn_used, 33 * DBLKSZ + 2 * IND_BLOCKSIZE);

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
        for (i, top_bp) in [dn.phys().blkptr(0), dn.phys().blkptr(1)]
            .iter()
            .enumerate()
        {
            let off = top_bp.blk_dva[0].offset as usize;
            for j in 0..IND_BLOCKPTRS as usize {
                let offb = mem::size_of::<BlkPtrRaw>();
                let raw = blkptr_raw_from_bytes(&mem[off + j * offb..off + (j + 1) * offb]);
                let cbp = BlkPtr::from_raw(raw);
                let blkid = i as u64 * IND_BLOCKPTRS + j as u64;
                if blkid <= 32 {
                    let want = dn.block(0, blkid).unwrap();
                    assert_eq!(cbp, want, "child blkid {blkid} in top {i}");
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
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 33, &mut sb, &arc, &rec).unwrap();
        let phys = dn.phys();
        let tree_before: Vec<(u64, u64, BlkPtr)> =
            dn.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();

        let dn2 = Dnode::from_phys(OS, OBJ, 8192, phys);
        assert!(dn2.bptree().is_empty());
        dn2.load_blocks(&arc, TXG, &rec).unwrap();

        let tree_after: Vec<(u64, u64, BlkPtr)> =
            dn2.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        assert_eq!(tree_before, tree_after);
        assert_eq!(dn2.phys(), phys);

        // And the data reads back through the ARC.
        let bp = dn2.block(0, 33 - 1).unwrap();
        let data = arc.read(dn2.bookmark(0, 32), &bp, TXG, &rec).unwrap();
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((32u64 * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(data, want);
    }

    #[test]
    fn sync_three_levels_writes_child_before_parent() {
        // 100 data blocks → a three-level tree: data (level 0), interior
        // (level 1), and the top interior (level 2).
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 100, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.top_level(), 2);
        assert_eq!(dn.phys().dn_nlevels, 3);
        assert_eq!(dn.phys().dn_nblkptr, 1); // one level-2 top slot
        assert_eq!(dn.phys().dn_maxblkid, 99);

        // Commit order: the 100 data writes first, then the 4 level-1 blocks,
        // then the 1 level-2 block; with first-fit allocation the offsets are
        // strictly ascending (child-before-parent, PLAN §4.7).
        let w = rec.writes();
        assert_eq!(w.len(), 105, "100 data + 4 level-1 + 1 level-2");
        for pair in w.windows(2) {
            assert!(pair[0] < pair[1], "write order violated: {w:?}");
        }

        // The level-2 tail slot points at a level-1 block whose content holds
        // the data blkptrs — the on-disk multi-level structure.
        let top2_bp = dn.phys().blkptr(0);
        assert!(!top2_bp.is_hole());
        let mem = rec.mem();
        let off = top2_bp.blk_dva[0].offset as usize;
        let offb = mem::size_of::<BlkPtrRaw>();
        for j in 0..IND_BLOCKPTRS as usize {
            let raw = blkptr_raw_from_bytes(&mem[off + j * offb..off + (j + 1) * offb]);
            let cbp = BlkPtr::from_raw(raw);
            let l1_block = dn.block(1, j as u64);
            if l1_block.map_or(false, |b| !b.is_hole()) {
                assert_eq!(
                    cbp,
                    l1_block.unwrap(),
                    "level-1 slot {j} in the level-2 block"
                );
            } else {
                assert!(cbp.is_hole(), "unallocated level-1 slot {j} is a hole");
            }
        }
    }

    #[test]
    fn load_roundtrip_three_levels() {
        // Write + commit a 100-block (3-level) object, then load a fresh
        // dnode from the committed phys and verify the data blocks
        // round-trip. (On-disk interior blocks expand the full 32-slot
        // window, so a loaded tree carries extra level-1 *holes* the in-memory
        // write path never materialized — assert non-hole data equality, not
        // full-map identity.)
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 100, &mut sb, &arc, &rec).unwrap();
        let phys = dn.phys();

        let dn2 = Dnode::from_phys(OS, OBJ, 16384, phys);
        assert!(dn2.bptree().is_empty());
        dn2.load_blocks(&arc, TXG, &rec).unwrap();
        assert_eq!(dn2.top_level(), 2);
        assert_eq!(dn2.phys(), phys);

        // Every data block is present, non-hole, at the same on-disk offset.
        for blkid in 0..100u64 {
            let bp1 = dn.block(0, blkid).expect("original data block");
            let bp2 = dn2.block(0, blkid).expect("loaded data block");
            assert!(!bp2.is_hole(), "block {blkid} loaded as a hole");
            assert_eq!(
                bp2.blk_dva[0].offset, bp1.blk_dva[0].offset,
                "block {blkid} offset mismatch"
            );
        }

        // And the data reads back through the ARC (spot-check the block
        // boundaries that cross level-1 slots).
        for blkid in [0u64, 31, 32, 63, 64, 99] {
            let bp = dn2.block(0, blkid).unwrap();
            let data = arc.read(dn2.bookmark(0, blkid), &bp, TXG, &rec).unwrap();
            let want: Vec<u8> = (0..DBLKSZ as u32)
                .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
                .collect();
            assert_eq!(data, want, "data for block {blkid}");
        }
    }

    #[test]
    fn load_blocks_honors_a_c_origin_interior_block_geometry() {
        // P07A: a C-origin file znode with `dn_indblkshift = 17` (128 KiB
        // interior blocks, 1024 blkptrs/block) must load. Pre-fix, the
        // hardcoded 4 KiB / 32-blkptr expectation in `load_blocks` rejected
        // the 131072-byte level-1 block as `Corrupt`, so the dataset's file
        // blocks never entered the scrub block set (the A→B scrub-repair gate
        // failed with nothing to repair — `opool scrub -w` rc=0, leg unrepaired).
        let shift: u8 = 17;
        let indblksize: u64 = 1 << shift; // 131072
        let indblkptrs: usize = (indblksize / mem::size_of::<BlkPtrRaw>() as u64) as usize;
        assert_eq!(indblkptrs, 1024, "128 KiB holds 1024 blkptrs");
        let nblocks = 6u64; // the object's dn_maxblkid is 5

        let (mut sb, arc, rec) = pool();

        // The level-1 interior block: 1024 blkptr slots, 6 valid (blkid 0..6)
        // each a 4 KiB data block, the rest holes.
        let mut buf = vec![0u8; indblksize as usize];
        for blkid in 0..nblocks {
            let mut cbp = BlkPtr::ZERO;
            cbp.blk_dva[0] = Dva {
                asize: DBLKSZ,
                vdev: 0,
                offset: 0x4000_0000 + blkid * DBLKSZ,
                gang: false,
            };
            cbp.lsize = DBLKSZ;
            cbp.psize = DBLKSZ;
            cbp.checksum = ZioChecksum::Fletcher4.as_u8();
            cbp.compress = ZioCompress::Off.as_u8();
            cbp.level = 0;
            let raw = blkptr_raw_to_bytes(&cbp.to_raw());
            let off = (blkid as usize) * mem::size_of::<BlkPtrRaw>();
            buf[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
        }

        // Write the interior block to the pool (a level-1 block, blkid 0),
        // the way the oxide write path's `write_regular` does.
        let offset = sb.alloc_block(indblksize).unwrap();
        let mut ibp = BlkPtr::ZERO;
        ibp.blk_dva[0] = Dva {
            asize: indblksize,
            vdev: 0,
            offset,
            gang: false,
        };
        ibp.lsize = indblksize;
        ibp.psize = indblksize;
        ibp.checksum = ZioChecksum::Fletcher4.as_u8();
        ibp.compress = ZioCompress::Off.as_u8();
        ibp.level = 1;
        ibp.birth_word = [0, TXG.0.max(1)];
        let final_ibp = arc
            .write(Zbookmark::from_parts(OS, OBJ, 1, 0), &ibp, &buf, TXG, &rec)
            .unwrap();

        // The dnode record: a 2-level tree, one top slot → the interior block,
        // 6 level-0 blocks (`dn_maxblkid` 5), and the C-origin 128 KiB shift.
        let mut phys = DnodePhys::zeroed();
        phys.dn_type = ot::PLAIN_FILE_CONTENTS;
        phys.dn_indblkshift = shift;
        phys.dn_nlevels = 2;
        phys.dn_nblkptr = 1;
        phys.dn_maxblkid = nblocks - 1;
        phys.dn_used = indblksize + nblocks * DBLKSZ;
        phys.set_blkptr(0, final_ibp);

        let dn = Dnode::from_phys(OS, OBJ, 4096, phys);
        assert!(dn.bptree().is_empty());
        dn.load_blocks(&arc, TXG, &rec).unwrap(); // pre-fix: Err(Error::Corrupt)

        assert_eq!(dn.top_level(), 1);
        for blkid in 0..nblocks {
            let bp = dn.block(0, blkid).unwrap_or(BlkPtr::ZERO);
            assert!(!bp.is_hole(), "level-0 block {blkid} should be present");
            assert_eq!(
                bp.blk_dva[0].offset,
                0x4000_0000 + blkid * DBLKSZ,
                "level-0 block {blkid} offset"
            );
        }
        // Beyond the on-disk extent (`dn_maxblkid`): not decoded (the parent's
        // 1024-slot window is bounded by the dnode extent, not materialized).
        assert!(
            dn.block(0, nblocks).map_or(true, |bp| bp.is_hole()),
            "blkid past dn_maxblkid must not be materialized"
        );
    }

    #[test]
    fn hole_block_reads_as_zeros() {
        let dn = Dnode::new(OS, OBJ, 4096);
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
    fn sync_block_rewrites_an_embedded_block_in_place() {
        // Klaras A→B (C writes, Rust re-writes): block 0 is an **embedded**
        // microzap (the live obj-34 shape: LSIZE 512, LZ4, type 13). The
        // rewrite must re-encode into the blkptr's payload words — no device
        // I/O, no allocation (C `encode_embedded_bp_compressed`).
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::DSL_DIR_CHILD_MAP, 512, ot::NONE, 0)
            .unwrap();
        dn.alloc_block(0, 0).unwrap();
        // Seed the on-disk embedded bp (what `load_blocks` installs from the
        // dnode tail).
        let mut prev = BlkPtrRaw::ZERO;
        prev.bpe_set_sizes(512, 94);
        prev.blk_prop |= (15u64 << 32) | (1u64 << 39) | (1u64 << 63); // lz4, embedded, LE
        prev.blk_prop |= (ot::DSL_DIR_CHILD_MAP as u64) << 48;
        dn.set_block(0, 0, BlkPtr::from_raw(prev));

        let (mut sb, arc, rec) = pool();
        let free_before = sb.free_space();
        let data = vec![0x5Au8; 512]; // a 512B microzap
        let bp = dn
            .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
            .unwrap();

        // No device I/O, no allocation: the write lands in the blkptr only.
        assert!(
            rec.writes().is_empty(),
            "an embedded rewrite must not write a device block"
        );
        assert_eq!(
            sb.free_space(),
            free_before,
            "an embedded block allocates nothing"
        );

        // The installed bp is the fresh embedded encoding (C byte layout).
        let raw = bp.to_raw();
        assert!(bp.is_embedded());
        assert_eq!(raw.bpe_lsize(), 512);
        assert!(raw.bpe_psize() <= BPE_PAYLOAD_SIZE as u64);
        assert_eq!(raw.bpe_compress(), ZioCompress::Lz4.as_u8());
        assert_eq!(
            (raw.blk_prop >> 48) & 0xFF,
            ot::DSL_DIR_CHILD_MAP as u64,
            "type = the dnode type"
        );
        assert_eq!((raw.blk_prop >> 56) & 0x1F, 0, "level 0");
        assert_eq!(raw.blk_prop >> 63, 1, "byteorder LE");
        assert_eq!(
            raw.blk_birth_word[1], TXG.0,
            "logical birth (C `BP_SET_LOGICAL_BIRTH`)"
        );
        assert_eq!(raw.blk_birth_word[0], 0, "physical birth stays 0");
        assert!(
            dn.block(0, 0).unwrap().is_embedded(),
            "the installed slot is embedded"
        );

        // The payload: [4B BE length][lz4 stream] expanding to the 512B data
        // (C `decode_embedded_bp_compressed` + `zfs_lz4_decompress` see the
        // exact mzap bytes).
        let payload = raw.bpe_payload();
        let plen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
        assert_eq!(plen + 4, raw.bpe_psize() as usize);
        let decoded = crate::compress::lz4_decompress(&payload[..plen + 4], 512).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn sync_block_falls_back_to_a_regular_block_when_the_payload_is_too_large() {
        // C's `zio_compress` fallback: the slot was embedded, but the
        // rewritten data cannot compress into the 112-byte payload — a
        // regular block is *freshly allocated* (the embedded slot's DVA
        // words are payload, never an address).
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        dn.alloc_block(0, 0).unwrap();
        let mut prev = BlkPtrRaw::ZERO;
        prev.bpe_set_sizes(DBLKSZ, 100);
        prev.blk_prop |= 1u64 << 39; // embedded
        prev.blk_prop |= (ot::PLAIN_FILE_CONTENTS as u64) << 48;
        dn.set_block(0, 0, BlkPtr::from_raw(prev));

        let (mut sb, arc, rec) = pool();
        // Randomish data: LZ4 cannot shrink a 4 KiB block into 112 bytes.
        let data: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| b.wrapping_mul(2654435761) as u8)
            .collect();
        let bp = dn
            .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
            .unwrap();
        assert!(!bp.is_embedded(), "the fallback is a regular block");
        assert!(
            !rec.writes().is_empty(),
            "a regular block is written to the device"
        );
        assert_eq!(dn.block(0, 0).unwrap().lsize, DBLKSZ);
    }

    #[test]
    fn sync_block_reallocates_a_grown_rewrite_instead_of_clobbering_the_neighbor() {
        // Klaras A→B: C stores a block **compressed** (on-disk `psize <
        // lsize`), immediately followed on the device by a regular block.
        // Re-writing the compressed block *uncompressed* (this path always
        // writes `compress=Off`, `psize == lsize`) at C's offset would
        // overflow C's smaller allocation into the neighbor and clobber it
        // (the neighbor's `BadChecksum` on the next read). The rewrite must
        // therefore re-allocate at a fresh offset and release C's old block.
        const COMPRESSED: u64 = 512; // C's on-disk size for the 4 KiB block
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();

        // C's layout: block 0 = compressed (512 B on disk) at DATA_START;
        // block 1 = a 4 KiB regular block right after it.
        let x0 = sb.alloc_block(COMPRESSED).unwrap(); // block 0's alloc
        let x1 = sb.alloc_block(DBLKSZ).unwrap(); // block 1's alloc
        assert_eq!(x1, x0 + COMPRESSED, "block 1 sits directly after block 0");
        let free_before = sb.free_space();
        dn.alloc_block(0, 0).unwrap();
        dn.alloc_block(0, 1).unwrap();

        // Block 1's on-disk bytes (C wrote them at x1).
        let data1: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b & 0xFF) as u8).collect();
        let mut bp1 = BlkPtr::ZERO;
        bp1.blk_dva[0] = Dva {
            asize: DBLKSZ,
            vdev: 0,
            offset: x1,
            gang: false,
        };
        bp1.lsize = DBLKSZ;
        bp1.psize = DBLKSZ;
        bp1.compress = ZioCompress::Off.as_u8();
        bp1.checksum = ZioChecksum::Fletcher4.as_u8();
        bp1.birth_word = [0, 1];
        let bp1 = arc
            .write(dn.bookmark(0, 1), &bp1, &data1, TXG, &rec)
            .unwrap();
        dn.set_block(0, 1, bp1);

        // Block 0's on-disk bp: C's compressed form (`psize 512 < lsize 4096`).
        let mut prev0 = BlkPtr::ZERO;
        prev0.blk_dva[0] = Dva {
            asize: COMPRESSED,
            vdev: 0,
            offset: x0,
            gang: false,
        };
        prev0.lsize = DBLKSZ;
        prev0.psize = COMPRESSED;
        prev0.compress = ZioCompress::Lz4.as_u8();
        prev0.checksum = ZioChecksum::Fletcher4.as_u8();
        prev0.birth_word = [0, 1];
        dn.set_block(0, 0, prev0);

        // Oxide re-rewrites block 0 with 4 KiB of uncompressed data.
        let data0: Vec<u8> = vec![0x5A; DBLKSZ as usize];
        let new0 = dn
            .sync_block(0, 0, &data0, &mut sb, &arc, TXG, &rec)
            .unwrap();

        // The grown rewrite goes to a **fresh** offset — never C's smaller
        // one — and lands after block 1 (the next free region).
        assert_ne!(
            new0.blk_dva[0].offset, x0,
            "a grown rewrite must not reuse C's compressed offset"
        );
        assert_eq!(new0.psize, DBLKSZ, "the re-written block is uncompressed");
        assert_eq!(
            new0.blk_dva[0].offset,
            x1 + DBLKSZ,
            "the fresh allocation follows block 1 (first-fit)"
        );

        // The neighbor's **on-disk** bytes survive the rewrite (the clobber
        // the old in-place write would have caused).
        let mem = rec.mem();
        let neighbor = &mem[x1 as usize..(x1 + DBLKSZ) as usize];
        assert_eq!(
            neighbor, data1,
            "the neighbor's on-disk bytes are not clobbered by block 0's rewrite"
        );

        // Block 0's new bytes are durable at the fresh offset and read back.
        let mem = rec.mem();
        let new0_dev =
            &mem[new0.blk_dva[0].offset as usize..(new0.blk_dva[0].offset + DBLKSZ) as usize];
        assert_eq!(new0_dev, data0, "block 0's new bytes are on the device");
        assert_eq!(
            arc.read(dn.bookmark(0, 0), &new0, TXG, &rec).unwrap(),
            data0
        );

        // Space accounting: allocated `DBLKSZ` fresh, freed the old
        // compressed allocation (net growth = DBLKSZ − COMPRESSED).
        assert_eq!(
            sb.free_space(),
            free_before - (DBLKSZ - COMPRESSED),
            "the grown block reallocated, releasing C's old allocation"
        );
    }

    #[test]
    fn free_all_collects_and_empties() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 3, &mut sb, &arc, &rec).unwrap();
        let free_after_write = sb.free_space();

        let freed = dn.free_all(TXG);
        assert!(dn.is_freeing());
        assert!(dn.bptree().is_empty());
        assert_eq!(freed.len(), 3);
        for (off, size) in &freed {
            sb.free_block(*off, *size);
        }
        assert_eq!(sb.free_space(), free_after_write + 3 * DBLKSZ); // everything back

        // The zeroed sync.
        let dirty: BTreeSet<(u64, u64)> = BTreeSet::new();
        dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
        assert_eq!(dn.phys().dn_nlevels, 0);
        assert_eq!(dn.phys().dn_nblkptr, 0);
        assert_eq!(dn.phys().dn_maxblkid, 0);
        assert!(dn.phys().blkptr(0).is_hole());
    }

    #[test]
    fn zero_phys_for_free_zeroes_the_record() {
        // C `dnode_sync_free` zeroes the whole record on free (`memset`
        // `dn_phys, 0` → `dn_type = DMU_OT_NONE`). A stale non-zero `dn_type`
        // left in a re-hand-out dnode slot skips C's `dnode_sync` first-alloc
        // reset (`dn_type == DMU_OT_NONE`) and trips the equal-level
        // `dnode_increase_indirection` oops (NOTES_oxidefs_p07x.md §7). The
        // object-free path (`Objset::free_object`) must zero the record via
        // `zero_phys_for_free` — not `free_all`, which the reclaim / send-recv
        // path re-allocates straight after — so a raw/B→A free that returns
        // the record's home to the space allocator leaves clean bytes for C to
        // re-use.
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);

        let _freed = dn.free_all(TXG);
        // `free_all` frees the blocks but keeps the record allocated (the
        // reclaim path re-allocates straight after) — `dn_type` survives.
        assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);

        dn.zero_phys_for_free();
        assert_eq!(dn.phys().dn_type, ot::NONE, "the freed record is zeroed");
        assert_eq!(dn.phys().dn_nlevels, 0);
        assert_eq!(dn.phys().dn_nblkptr, 0);
    }

    #[test]
    fn free_range_holes_the_middle_block() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 3, &mut sb, &arc, &rec).unwrap();

        // Free block 1 (bytes [4096, 8192)).
        let freed = dn.free_range(DBLKSZ, DBLKSZ);
        assert_eq!(freed.len(), 1);
        assert!(dn.block(0, 1).unwrap().is_hole());
        assert!(!dn.block(0, 0).unwrap().is_hole());
        assert!(!dn.block(0, 2).unwrap().is_hole());
        // The extent survives: blocks 0 and 2 are still allocated.
        assert_eq!(dn.phys().dn_maxblkid, 2); // after resync
        let dirty: BTreeSet<(u64, u64)> = BTreeSet::from([(0, 1)]);
        dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
        assert_eq!(dn.phys().dn_maxblkid, 2);
        assert!(dn.phys().blkptr(1).is_hole());
        assert!(!dn.phys().blkptr(0).is_hole());
        assert!(!dn.phys().blkptr(2).is_hole());
        sb.free_block(freed[0].0, freed[0].1);
    }

    #[test]
    fn dnode_sync_freed_dnode_skips_blocks_and_zeroes_the_record() {
        // C `dnode_sync`'s `freeing_dnode` gate (`dn_free_txg > 0 &&
        // dn_free_txg <= txg` → `dnode_sync_free`): a dnode being freed in
        // this txg never (re)serializes a block — not even the shared ones
        // still sitting in the in-memory map — and syncs to a fully zeroed
        // record (C `dnode_sync_free` memsets the phys; the shared blocks
        // stay *on disk*, holed out of the record).
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

        // The clone shares all three blocks (birth TXG).
        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();
        let writes_before = rec.writes().len();
        let free_before = sb.free_space();

        // Destroy the clone at TXG2, with the snapshot at TXG: every block
        // is shared → none is released, but all stay mapped in memory.
        let freed = clone.free_object(TXG2, TXG);
        assert!(freed.is_empty(), "all blocks are shared with the origin");
        assert!(clone.is_freeing());
        assert_eq!(
            clone.bptree().iter().count(),
            3,
            "shared blocks stay mapped"
        );

        // The sync (with a non-empty dirty set) must write nothing: the
        // record zeroes, the shared blocks survive on disk.
        let dirty = BTreeSet::from([(0, 0u64), (0, 1), (0, 2)]);
        clone.dnode_sync(&dirty, &mut sb, &arc, TXG2, &rec).unwrap();

        assert_eq!(
            rec.writes().len(),
            writes_before,
            "a freed dnode (re)serializes no blocks"
        );
        assert_eq!(sb.free_space(), free_before, "no space churn");
        assert_eq!(clone.phys().dn_type, ot::NONE, "the record zeroes");
        assert_eq!(clone.phys().dn_nlevels, 0);
        assert_eq!(clone.phys().dn_nblkptr, 0);
        assert_eq!(clone.phys().dn_maxblkid, 0);
        assert!(clone.phys().blkptr(0).is_hole());
        // The origin still owns every block on disk.
        for blkid in 0..3u64 {
            assert!(!origin.block(0, blkid).unwrap().is_hole());
        }
    }

    #[test]
    fn dnode_sync_fresh_alloc_writes_the_record_only() {
        // C `dnode_sync`'s first-alloc path (`dn_allocated_txg == txg`): a
        // dnode newly allocated in this txg has no blocks to sync; the
        // record carries the type / bonus (Rust `allocate` already wrote
        // them to the phys) and, for a bonus-holding dnode, exactly one
        // top-level blkptr slot (C `DN_BONUS` anchoring).
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::ZNODE, 256)
            .unwrap();
        assert!(dn.is_fresh_alloc(TXG));
        let (mut sb, arc, rec) = pool();
        let writes_before = rec.writes().len();
        let dirty: BTreeSet<(u64, u64)> = BTreeSet::new();
        dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
        assert_eq!(rec.writes().len(), writes_before, "no block I/O");
        assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);
        assert_eq!(dn.phys().dn_bonustype, ot::ZNODE);
        assert_eq!(dn.phys().dn_bonuslen, 256);
        assert_eq!(dn.phys().dn_nlevels, 0);
        assert_eq!(
            dn.phys().dn_nblkptr,
            1,
            "one blkptr slot for the bonus dnode"
        );
        assert!(dn.phys().blkptr(0).is_hole());
    }

    // -- queries -----------------------------------------------------------

    #[test]
    fn next_offset_skips_to_the_hole() {
        let dn = Dnode::new(OS, OBJ, 4096);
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
        let dn = Dnode::new(OS, OBJ, 4096);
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
        const BONUSLEN: usize = 128; // the allocated bonus length
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(
            TXG,
            ot::PLAIN_FILE_CONTENTS,
            DBLKSZ,
            ot::UINT64_OTHER,
            BONUSLEN as u16,
        )
        .unwrap();
        dn.set_bonus(&[0xCD; BONUSLEN]);
        let (mut sb, arc, rec) = pool();
        // One block: only blkptr[0] (tail[0..128)) is used, so the bonus
        // (tail[128..128+BONUSLEN)) is untouched — the C union overlaps the
        // extra top-level blkptrs with the bonus, so a bonus-holding dnode
        // uses fewer blkptrs (see the dnode.h tail diagram).
        write_n_blocks(&dn, 1, &mut sb, &arc, &rec).unwrap();
        let bytes = dn.phys().to_bytes();
        assert_eq!(bytes.len(), crate::dmu::phys::DNODE_MIN_SIZE);
        let back = DnodePhys::from_bytes(&bytes);
        assert_eq!(back, dn.phys()); // POD roundtrip identity
        assert_eq!(back.blkptr(0), dn.phys().blkptr(0));
        assert!(!back.blkptr(0).is_hole()); // the data block's pointer
                                            // Only `dn_bonuslen` bytes are valid bonus — the C write clips to it
                                            // (audit §3: the bonus lives in the shared dnode, sized by the sa).
        assert_eq!(&back.bonus()[..BONUSLEN], &[0xCD; BONUSLEN]); // bonus intact
    }

    #[test]
    fn bonus_dnode_routes_blocks_through_interior() {
        // Regression: the 448-byte tail is a union — `bonus` overlaps
        // `blkptr[1]`/`blkptr[2]`. A bonus-holding dnode exposes only
        // `blkptr[0]` (see [`Dnode::tail_nblkptr`]), so ≥2 data blocks must
        // go through an interior block. Previously, a 2nd block write exposed
        // the bonus bytes as a non-hole `blkptr[1]` (the ZVOL "32 MiB offset"
        // write was exactly this misdecode: `{volsize, volblocksize}` →
        // DVA offset `volblocksize << 9`).
        const BONUSLEN: usize = 16; // the ZVOL bonus: {volsize, volblocksize}
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::ZVOL, DBLKSZ, ot::UINT64_OTHER, BONUSLEN as u16)
            .unwrap();
        let bonus = [0xA5u8; BONUSLEN];
        dn.set_bonus(&bonus);
        let (mut sb, arc, rec) = pool();
        // Four blocks: a bonusless dnode would hold them one level (3 in the
        // tail + one promotion); with a bonus the tail holds only the interior
        // pointer, so the tree is two-level from the first block.
        write_n_blocks(&dn, 4, &mut sb, &arc, &rec).unwrap();

        assert_eq!(dn.phys().dn_nlevels, 2);
        assert_eq!(dn.phys().dn_nblkptr, 1); // the cap: only blkptr[0]
        assert!(!dn.phys().blkptr(0).is_hole()); // the interior pointer
        assert_eq!(&dn.phys().bonus()[..BONUSLEN], &bonus); // bonus intact

        // Round-trip: a fresh dnode loaded from the committed phys reads
        // exactly the capped slot (no bonus-byte blkptrs), and the data
        // comes back through the ARC.
        let phys = dn.phys();
        let tree_before: Vec<(u64, u64, BlkPtr)> =
            dn.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        let dn2 = Dnode::from_phys(OS, OBJ, 16384, phys);
        assert_eq!(&dn2.phys().bonus()[..BONUSLEN], &bonus);
        dn2.load_blocks(&arc, TXG, &rec).unwrap();
        let tree_after: Vec<(u64, u64, BlkPtr)> =
            dn2.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();
        assert_eq!(tree_before, tree_after);

        let bp = dn2.block(0, 3).unwrap();
        let data = arc.read(dn2.bookmark(0, 3), &bp, TXG, &rec).unwrap();
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((3u64 * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(data, want);
    }

    // -- shareability (audit §3) --------------------------------------------

    /// Compile-time: the shared node and its handles cross threads.
    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn dnode_and_its_handles_are_send_and_sync() {
        // The pre-refactor `Dnode` was `Send + Sync` by accident (atomic
        // refcounts); the shared design makes it *correctly* shareable:
        // one node behind a kernel spinlock, handles behind a kernel `Arc`.
        assert_send_sync::<Dnode>();
        assert_send_sync::<crate::dmu::dbuf::DmuBuf>();
        assert_send_sync::<crate::dmu::tx::Tx>();
        assert_send_sync::<crate::dmu::objset::Objset>();
    }

    // -- clone mechanics (K5 D1/D2: C `dnode_sync_clone` / `dnode_block_*`) --

    const TXG2: Txg = Txg::from_u64(2);

    #[test]
    fn sync_clone_maps_the_origin_blocks_and_reads_them() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();

        // Geometry copied: the clone dnode matches the origin's on-disk form.
        let cp = clone.phys();
        let op = origin.phys();
        assert_eq!(cp.dn_type, op.dn_type);
        assert_eq!(cp.dblksz(), op.dblksz());
        assert_eq!(cp.dn_bonuslen, op.dn_bonuslen);
        assert_eq!(clone.dblksz(), DBLKSZ);

        // The clone flags are set on both sides (C `dn_flags`).
        assert!(clone.is_clone());
        assert_ne!(clone.flags() & dnode_flags::CLONED_OBJECT, 0);
        assert!(origin.is_cloned());
        assert_ne!(origin.flags() & dnode_flags::CLONE_OBJECT, 0);

        // Shared blkptrs: the same address and birth on both sides.
        for blkid in 0..3u64 {
            let cb = clone.block(0, blkid).unwrap();
            let ob = origin.block(0, blkid).unwrap();
            assert!(!ob.is_hole());
            assert_eq!(cb.blk_dva[0].offset, ob.blk_dva[0].offset);
            assert_eq!(cb.lsize, ob.lsize);
            assert_eq!(cb.birth_word, ob.birth_word);
        }

        // The clone reads the shared data through its own bookmark.
        let bp = clone.block(0, 1).unwrap();
        let data = arc.read(clone.bookmark(0, 1), &bp, TXG, &rec).unwrap();
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((1u64 * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(data, want);

        // Round-trip: the committed phys (tail blkptrs + flags) loads into a
        // fresh dnode with the identical map (C `dnode_create` + `dnode_load`).
        let reloaded = Dnode::from_phys(OS, OBJ + 100, 0, cp);
        reloaded.load_blocks(&arc, TXG, &rec).unwrap();
        for blkid in 0..3u64 {
            assert_eq!(reloaded.block(0, blkid), clone.block(0, blkid));
        }
    }

    #[test]
    fn sync_clone_rejects_an_allocated_dnode_and_an_unallocated_origin() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();

        // An already-allocated dnode cannot be turned into a clone.
        let a = Dnode::new(OS, OBJ + 1, 4096);
        a.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        assert_eq!(a.sync_clone(&origin), Err(Error::AlreadyExists));

        // An unallocated origin has nothing to clone.
        let b = Dnode::new(OS, OBJ + 2, 4096);
        let empty = Dnode::new(OS, OBJ + 3, 4096);
        assert_eq!(b.sync_clone(&empty), Err(Error::NotFound));
    }

    #[test]
    fn block_remapped_cows_a_regular_block() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        let data_a: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b & 0xFF) as u8).collect();
        origin.alloc_block(0, 0).unwrap();
        origin
            .sync_block(0, 0, &data_a, &mut sb, &arc, TXG, &rec)
            .unwrap();
        origin
            .dnode_sync(&BTreeSet::from([(0, 0)]), &mut sb, &arc, TXG, &rec)
            .unwrap();
        let shared = origin.block(0, 0).unwrap();

        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();

        // COW at TXG2: the shared contents are copied to a fresh block.
        let new_bp = clone
            .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        assert_ne!(
            new_bp.blk_dva[0].offset, shared.blk_dva[0].offset,
            "the COW allocates a fresh block"
        );
        assert_eq!(new_bp.birth_word[1], TXG2.0.max(1));
        assert_eq!(
            arc.read(clone.bookmark(0, 0), &new_bp, TXG2, &rec).unwrap(),
            data_a,
            "the remapped block holds the shared contents"
        );

        // The new data lands in the same fresh block (in-place rewrite).
        let data_b: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| (b.wrapping_mul(31) & 0xFF) as u8)
            .collect();
        let final_bp = clone
            .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        assert_eq!(
            final_bp.blk_dva[0].offset, new_bp.blk_dva[0].offset,
            "the in-place rewrite keeps the COW'd block"
        );
        assert_eq!(final_bp.birth_word[1], TXG2.0.max(1));
        assert_eq!(
            arc.read(clone.bookmark(0, 0), &final_bp, TXG2, &rec)
                .unwrap(),
            data_b
        );

        // The origin's copy is untouched and still reads the original data.
        assert_eq!(
            origin.block(0, 0).unwrap().blk_dva[0].offset,
            shared.blk_dva[0].offset
        );
        assert_eq!(
            arc.read(origin.bookmark(0, 0), &shared, TXG, &rec).unwrap(),
            data_a
        );
    }

    #[test]
    fn block_remapped_cows_an_embedded_lz4_block() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, 512, ot::NONE, 0)
            .unwrap();
        origin.alloc_block(0, 0).unwrap();
        // Seed the on-disk embedded slot (the C `encode_embedded_bp_compressed`
        // form) so `sync_block` re-encodes it with the real LZ4 payload.
        let mut prev = BlkPtrRaw::ZERO;
        prev.bpe_set_sizes(512, 94);
        prev.blk_prop |= (15u64 << 32) | (1u64 << 39) | (1u64 << 63);
        prev.blk_prop |= (ot::PLAIN_FILE_CONTENTS as u64) << 48;
        origin.set_block(0, 0, BlkPtr::from_raw(prev));

        let (mut sb, arc, rec) = pool();
        let data_a = vec![0x5Au8; 512];
        let bp_a = origin
            .sync_block(0, 0, &data_a, &mut sb, &arc, TXG, &rec)
            .unwrap();
        assert!(bp_a.is_embedded(), "the origin's block is embedded LZ4");
        origin
            .dnode_sync(&BTreeSet::from([(0, 0)]), &mut sb, &arc, TXG, &rec)
            .unwrap();
        let origin_raw_before = origin.phys().blkptr(0).to_raw();

        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();
        assert!(
            clone.block(0, 0).unwrap().is_embedded(),
            "the clone slot is the shared embedded block"
        );

        // COW: decode the embedded LZ4 payload into a fresh regular block.
        let new_bp = clone
            .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        assert!(!new_bp.is_embedded(), "a COW'd block is a regular block");
        assert_eq!(new_bp.birth_word[1], TXG2.0.max(1));
        assert_eq!(
            arc.read(clone.bookmark(0, 0), &new_bp, TXG2, &rec).unwrap(),
            data_a,
            "the remapped block holds the decoded shared contents"
        );

        // The new data lands in the same fresh block.
        let data_b: Vec<u8> = (0..512u32)
            .map(|b| (b.wrapping_mul(131) & 0xFF) as u8)
            .collect();
        let final_bp = clone
            .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        assert_eq!(
            final_bp.blk_dva[0].offset, new_bp.blk_dva[0].offset,
            "the in-place rewrite keeps the COW'd block"
        );
        assert_eq!(final_bp.birth_word[1], TXG2.0.max(1));
        assert_eq!(
            arc.read(clone.bookmark(0, 0), &final_bp, TXG2, &rec)
                .unwrap(),
            data_b
        );

        // The origin's embedded block is byte-identical and still decodes.
        let origin_raw_after = origin.phys().blkptr(0).to_raw();
        assert_eq!(
            origin_raw_before, origin_raw_after,
            "the origin's tail blkptr is unchanged"
        );
        let payload = origin_raw_after.bpe_payload();
        let plen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
        let decoded = crate::compress::lz4_decompress(&payload[..plen + 4], 512).unwrap();
        assert_eq!(decoded, data_a);
    }

    #[test]
    fn block_kill_is_birth_gated() {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&dn, 2, &mut sb, &arc, &rec).unwrap();
        // Rewrite block 1 at TXG2 → birth 2 (in-place; no fresh allocation).
        let data: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((1u64 * 7 + b as u64) & 0xFF) as u8)
            .collect();
        dn.sync_block(0, 1, &data, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        assert_eq!(dn.block(0, 0).unwrap().birth_word[1], TXG.0.max(1));
        assert_eq!(dn.block(0, 1).unwrap().birth_word[1], TXG2.0.max(1));

        // Shared (birth ≤ snap_txg): the block survives on disk.
        assert!(dn.block_kill(0, 0, TXG).is_empty());
        assert!(!dn.block(0, 0).unwrap().is_hole());
        assert!(dn.block_kill(0, 1, TXG2).is_empty());
        assert!(!dn.block(0, 1).unwrap().is_hole());

        // A missing slot (beyond the extent): nothing to free, no error.
        assert!(dn.block_kill(0, 7, TXG).is_empty());

        // Unique (birth > snap_txg): freed and holed out.
        let freed0 = dn.block_kill(0, 0, Txg::INITIAL);
        assert_eq!(freed0.len(), 1);
        assert!(dn.block(0, 0).unwrap().is_hole());
        let freed1 = dn.block_kill(0, 1, TXG);
        assert_eq!(freed1.len(), 1);
        assert!(dn.block(0, 1).unwrap().is_hole());
        for (off, size) in freed0.iter().chain(freed1.iter()) {
            sb.free_block(*off, *size);
        }
    }

    #[test]
    fn block_claim_transfers_ownership() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&origin, 1, &mut sb, &arc, &rec).unwrap();
        let shared = origin.block(0, 0).unwrap();

        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();

        // Promote: adopt the shared block — same address, the birth moves.
        clone.block_claim(0, 0, TXG2).unwrap();
        let bp = clone.block(0, 0).unwrap();
        assert_eq!(bp.blk_dva[0].offset, shared.blk_dva[0].offset);
        assert_eq!(bp.birth_word[1], TXG2.0.max(1));
        assert!(clone.is_clone());

        // The claimed block survives a destroy up to its new birth…
        assert!(
            clone.block_kill(0, 0, TXG2).is_empty(),
            "birth ≤ snap_txg: still shared with the former origin"
        );
        // …and is freed once the last holding snapshot is gone.
        let freed = clone.block_kill(0, 0, TXG);
        assert_eq!(freed.len(), 1);
        assert!(clone.block(0, 0).unwrap().is_hole());
        for (off, size) in freed {
            sb.free_block(off, size);
        }

        // Claiming a hole (beyond the extent) is a no-such-block.
        assert_eq!(clone.block_claim(0, 7, TXG2), Err(Error::NotFound));
    }

    #[test]
    fn free_object_keeps_shared_blocks_and_reclaims_unique() {
        let origin = Dnode::new(OS, OBJ, 4096);
        origin
            .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .unwrap();
        let (mut sb, arc, rec) = pool();
        write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

        let clone = Dnode::new(OS, OBJ + 100, 4096);
        clone.sync_clone(&origin).unwrap();
        let free_before_cow = sb.free_space();

        // The clone COWs block 0 at TXG2 — its only unique block.
        let data_b: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| (b.wrapping_mul(211) & 0xFF) as u8)
            .collect();
        let new_bp = clone
            .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
            .unwrap();
        clone
            .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
            .unwrap();

        // Destroy the clone: only the unique (birth > TXG) block is freed.
        let freed = clone.free_object(TXG2, TXG);
        assert_eq!(freed.len(), 1, "only the COW block is unique");
        assert_eq!(freed[0].0, new_bp.blk_dva[0].offset);
        assert_ne!(
            freed[0].0,
            origin.block(0, 0).unwrap().blk_dva[0].offset,
            "the freed block is the clone's copy, not the origin's"
        );
        assert!(clone.is_freeing());
        assert!(clone.block(0, 0).unwrap().is_hole());
        assert!(
            !clone.block(0, 1).unwrap().is_hole(),
            "shared block 1 survives"
        );
        assert!(
            !clone.block(0, 2).unwrap().is_hole(),
            "shared block 2 survives"
        );

        for (off, size) in &freed {
            sb.free_block(*off, *size);
        }
        assert_eq!(
            sb.free_space(),
            free_before_cow,
            "only the unique block's space is reclaimed"
        );

        // The origin is fully intact: all three blocks read back correctly.
        for blkid in 0..3u64 {
            let bp = origin.block(0, blkid).unwrap();
            assert!(!bp.is_hole());
            let want: Vec<u8> = (0..DBLKSZ as u32)
                .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
                .collect();
            assert_eq!(
                arc.read(origin.bookmark(0, blkid), &bp, TXG, &rec).unwrap(),
                want
            );
        }
    }
}
