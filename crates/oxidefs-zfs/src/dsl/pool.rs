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
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Arc;
use oxidefs_nvpair::Nvlist;

use crate::arc::ArcCache;
use crate::compress::{lz4_stored_size, ZioCompress};
use crate::dmu::dnode::{arc_write_replicas, ot, zio_err, SPA_MAXBLOCKSIZE};
use crate::dmu::objset::Objset;
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, ObjsetPhys, DNODE_MIN_SIZE,
    DN_MAX_NBLKPTR, OBJSET_PHYS_SIZE_V3,
};
use crate::dmu::space::{
    DmuSuperblock, DATA_START, DNODE_BYTES, MAX_NLEVELS, MIN_BLKSIZE, SUPERBLOCK_OFFSET,
};
use crate::dmu::spacemap::{decode_entries, DecodedEntry, MapType, SpaceMapEntry, SpaceMapPhys};
use crate::io::api::{zio_read_phys, zio_write_phys};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::{Zio, ZioExecutor};
use crate::metaslab::{array_from_bytes, array_to_bytes, MetaslabGroup};
use crate::vdev::label::{system_hostname, VdevZapLayout};
use crate::vdev::{metaslab_shift_for, ASHIFT_MAX, ASHIFT_MIN};
use crate::zap::abi::MzapHeader;
use crate::zap::core::{Zap, ZapIo};
use crate::zfsfs::Zfs;

use super::abi::{
    DslDatasetPhys, DslDirPhys, DD_FLAG_USED_BREAKDOWN, DD_USED_CHILD, DD_USED_CHILD_RSRV,
    DD_USED_HEAD, DD_USED_REFRSRV, DD_USED_SNAP, DSL_DATASET_PHYS_SIZE, DSL_DIR_PHYS_SIZE,
    DS_FLAG_DEFER_DESTROY, DS_FLAG_INCONSISTENT, DS_FLAG_UNIQUE_ACCURATE,
};
use super::dataset::{DslDataset, DSL_DATASET_SPACE};
use super::feature::{POOL_FEATURES, POOL_FEATURE_ENABLED_TXG};
use super::prop::{
    prop_desc, DslPropKind, DslPropSource, DslPropValue, DslProps, PropZapSource, HAS_RECVD,
    INHERIT_SUFFIX, IUV_SUFFIX, RECVD_SUFFIX,
};
use super::synctask::SyncJob;
use super::userhold::{busy_message, user_hold_check};

/// C `zap_remove` with the ENOENT tolerance of
/// `dsl_prop_set_sync_impl` (C's `ASSERT(err == 0 || err == ENOENT)`
/// on every removal in the switch).
fn zap_remove_tolerant(zap: &mut Zap, io: &ZapIo<DslExecutor>, name: &[u8]) -> OxideResult<()> {
    match zap.remove(name, io) {
        Ok(()) => Ok(()),
        Err(Error::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Layout constants
// ─────────────────────────────────────────────────────────────────────

/// The MOS objset id (C `dp_mos` — the pool's metadata objset, id 1);
/// the canonical definition lives in the DMU layer (the objset's record
/// sync needs it without a DSL import).
pub const MOS_OBJSET_ID: u64 = crate::dmu::space::DMU_MOS_OBJSET_ID;
/// The name ZAP's object in MOS (C `dp_names`).
const NAME_ZAP_OBJ: u64 = 1;
/// The name ZAP's hash salt (non-zero; fixed so pools interoperate).
const NAME_ZAP_SALT: u64 = 0x603d95c6a909b2e5;
/// The MOS block size (C `SPA_OLD_MAXBLOCKSIZE`).
const MOS_BLOCKSIZE: u64 = 4096;
/// The history / `ms_unflushed` block size (C `SPA_OLD_MAXBLOCKSIZE` = 128 KiB).
/// Distinct from the 1 MiB `SPA_MAXBLOCKSIZE` the data path uses — the D1/D2
/// objects (the `history` log and the `ms_unflushed` array) are `128 << 10`,
/// **not** `SPA_MAXBLOCKSIZE`.
const OLD_MAXBLOCKSIZE: u64 = 128 << 10;
/// The data-objset root's bookmark **level** (K9 G3.1): the `objset_phys_t`
/// sits above the meta-dnode's block tree, so it must key **above** the
/// dnode-tree levels (0..=[`MAX_NLEVELS`]-1) — the MOS root's same
/// distinct-level convention (the MOS root keys at level 2, above its level-1
/// interior and level-0 array blocks). Keying the data root at level 0 would
/// alias dnode-array block 0 (`(dsobj, 0, 0, 0)`) under one ARC key: the ARC
/// serves hits by key alone, so a read of array block 0 would return the
/// cached 4096-byte root instead of the 16 KiB dnode array.
const DATA_ROOT_LV: u64 = MAX_NLEVELS as u64;
/// The volume data object's bonus length (C "ZVOL" SA layout: `volsize` +
/// `volblocksize`, 8 bytes each — the MVP's raw bonus, FINDINGS D2).
const ZVOL_BONUS_LEN: usize = 16;
/// The pool config object's data block size (C `SPA_CONFIG_BLOCKSIZE`,
/// `include/sys/spa.h` = 1 << 14): the config is written as full 16 KiB blocks.
const SPA_CONFIG_BLOCKSIZE: u64 = 1 << 14;
/// The MOS config object (C `DMU_POOL_CONFIG`) — object 23 in
/// [`Self::create_with_config`]'s fixed allocation order (C looks it up by
/// name in the pool-dir ZAP, so its number is not a parity pin; ours is
/// stable with the create sequence).
const MOS_CONFIG_OBJ: u64 = 23;
/// The space-map object's data block size (C `space_map.c`:
/// `sm->sm_datablksz = 1 << 17`): the entry-word body is written as full
/// 128 KiB blocks (the oracle `dblksz`).
const SPACE_MAP_BLOCKSIZE: u64 = 1 << 17;
/// The metaslab-array object's data block size (C: the object array is the
/// default `MIN_BLKSIZE`; the body is one LE u64 per metaslab, padded).
const METASLAB_ARRAY_BLOCKSIZE: u64 = MIN_BLKSIZE;
/// The space-map body's encode→write fixed-point cap (K9 item 4): a space map
/// records its **own** body-block allocations, so each write grows the body a
/// little until the reused blocks stop adding new entries — with in-place
/// reuse this converges in a couple of passes (C `space_map_sync` re-syncs the
/// txg until no new space is allocated). The cap guards against a runaway map.
const SYNC_SPACE_MAP_MAX_PASSES: usize = 8;
/// The free bpobj's bonus length (C `BPOBJ_SIZE_V2` — the 2.4.4 oracle value;
/// `bpo_havefreed` stays false at this size, so no free-entry table is needed).
const FREE_BPOBJ_BONUS_LEN: usize = 48;
/// The deadlist's bonus length (C `sizeof(dsl_deadlist_phys_t)` = 320).
const DEADLIST_BONUS_LEN: usize = 320;

/// The on-disk layout a pool was written with (K2a Step 2): the OLD name-ZAP
/// layout (C `dp_names`, the K2 MVP) or the NEW C-importable dir-tree layout
/// (the `create_with_config` object graph). [`DslPool::open`] detects which
/// the pool carries and reconstructs accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DslLayout {
    /// The OLD name-ZAP layout: object 1 = `dp_names` (full name → dsobj);
    /// each dataset's record is its block 0 (the combined header).
    Old,
    /// The NEW C-importable layout: object 1 = the pool dir (`root_dataset` →
    /// the root dir); datasets' records live in their dnode bonuses, wired
    /// through the dir-tree child maps.
    New,
}

/// The volume data object's bonus bytes: `{volsize, volblocksize}`, LE
/// (FINDINGS D2 — the C-parity payload without the `sa_handle_phys_t`
/// prefix this engine has no `sa` layout for).
fn zvol_bonus(volsize: u64, volblocksize: u64) -> [u8; ZVOL_BONUS_LEN] {
    let mut b = [0u8; ZVOL_BONUS_LEN];
    b[0..8].copy_from_slice(&volsize.to_le_bytes());
    b[8..16].copy_from_slice(&volblocksize.to_le_bytes());
    b
}

/// The C `dsl_dir_phys_t` bonus bytes for a special / root dir (K2a Step 2):
/// the head dataset, the parent dir, the child-map and props ZAPs, and the
/// dir flags. `dd_head_dataset_obj` is 0 for the `$MOS` / `$FREE` dirs (no
/// head dataset — C treats a type-12 dir with `head == 0` as an ordinary
/// non-zapified dir, so the head is simply not held on import).
///
/// `origin` / `clones` are the D5 clone bookkeeping (C `dsl_dataset_
/// create_sync_dd`, dsl_dataset.c:1271-1285): `dd_origin_obj` names the
/// clone's origin dataset (the root dir: the `$ORIGIN` origin snap), and
/// `dd_clones` names the origin dir's `DSL_CLONES` ZAP (type 52, seeded with
/// each clone's dsobj — C `zap_add_int`).
#[must_use]
fn dsl_dir_bonus(
    head: u64,
    parent: u64,
    childmap: u64,
    props: u64,
    flags: u64,
    origin: u64,
    clones: u64,
) -> [u8; DSL_DIR_PHYS_SIZE] {
    DslDirPhys {
        dd_head_dataset_obj: head,
        dd_parent_obj: parent,
        dd_child_dir_zapobj: childmap,
        dd_props_zapobj: props,
        dd_flags: flags,
        dd_origin_obj: origin,
        dd_clones: clones,
        ..DslDirPhys::zeroed()
    }
    .to_bytes()
}

/// C `UNIQUE_MASK` (include/sys/unique.h, `UNIQUE_BITS 56`): the
/// `unique_create()` space a `ds_fsid_guid` is drawn from — a **mutable**
/// 56-bit id, versus the immutable 64-bit `ds_guid` (C
/// `dsl_dataset.c:1202-1204` assigns the two independently).
const UNIQUE_MASK: u64 = (1u64 << 56) - 1;

/// The dataset's `ds_fsid_guid` (C `unique_create()` at create, dsl_dataset.c:1202):
/// a 56-bit value distinct from the immutable `ds_guid`. C draws the two from
/// independent random sources; OX derives the fsid deterministically (a
/// splitmix64 mix of the guid masked to 56 bits — a bijection per input, so the
/// pair is stable across re-creates) and re-seeds until it differs from the
/// guid (guaranteeing the `ds_fsid_guid != ds_guid` shape C produces).
#[must_use]
fn fsid_from_guid(guid: u64) -> u64 {
    const RESEED: u64 = 0x9e37_79b9_7f4a_7c15; // the splitmix64 golden increment
    let mut seed = guid;
    loop {
        let mut v = seed;
        v ^= v >> 30;
        v = v.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        v ^= v >> 27;
        v = v.wrapping_mul(0x94d0_49bb_1331_11eb);
        v ^= v >> 31;
        let fsid = v & UNIQUE_MASK;
        if fsid != guid {
            return fsid;
        }
        seed = seed.wrapping_add(RESEED);
    }
}

/// The C `dsl_dataset_phys_t` bonus bytes (K2a Step 2): the owning dir, the
/// prev / next snapshot chain, the snap-name map, the child count, the
/// creation **time** (wall-clock seconds, C `gethrestime_sec()`) and txg, the
/// deadlist object, the (non-zero) fsid + dataset guids (the *independent*
/// `ds_fsid_guid` / `ds_guid` pair, C dsl_dataset.c:1202-1204), and the
/// `DS_FLAG_*` bits. Everything else is zeroed (`ds_bp` / `ds_props_obj` /
/// `ds_userrefs_obj` = 0 — no data objset or props ZAP is needed for import).
///
/// `next_clones` is the D5 clone bookkeeping (C `dsl_dataset_create_sync_dd`,
/// dsl_dataset.c:1256-1266): the origin snapshot's `next_clones` ZAP
/// (`DMU_OT_NEXT_CLONES`, type 37, seeded with each clone's dsobj — C
/// `zap_add_int`).
#[must_use]
fn dsl_dataset_bonus(
    dir: u64,
    prev: u64,
    prev_txg: u64,
    next: u64,
    next_clones: u64,
    snapmap: u64,
    num_children: u64,
    creation_txg: u64,
    creation_time: u64,
    deadlist: u64,
    fsid: u64,
    guid: u64,
    flags: u64,
) -> [u8; DSL_DATASET_PHYS_SIZE] {
    DslDatasetPhys {
        ds_dir_obj: dir,
        ds_prev_snap_obj: prev,
        ds_prev_snap_txg: prev_txg,
        ds_next_snap_obj: next,
        ds_next_clones_obj: next_clones,
        ds_snapnames_zapobj: snapmap,
        ds_num_children: num_children,
        ds_creation_time: creation_time,
        ds_creation_txg: creation_txg,
        ds_deadlist_obj: deadlist,
        ds_fsid_guid: fsid,
        ds_guid: guid,
        ds_flags: flags,
        ..DslDatasetPhys::zeroed()
    }
    .to_bytes()
}

/// A ZAP's block 0: a fresh (entry-less) micro header padded to `blocksize`
/// (C `mzap_create_impl` — the inline entries follow the 64-byte header).
fn zap_block0(blocksize: u64) -> Vec<u8> {
    let header = MzapHeader::micro(NAME_ZAP_SALT, 0).to_bytes();
    let mut block = vec![0u8; blocksize as usize];
    block[..header.len()].copy_from_slice(&header);
    block
}

/// A deadlist ZAP key in C's `zap_add_int_key` byte form: the txg as ASCII
/// hex, NUL-padded to 8 bytes (`snprintf(name, 20, "%llx", key)` +
/// `zap_add(..., name, 8, ...)`; C reads it back base-16 with
/// `zfs_strtonum`). C pools carry the seed key `0` (the origin snapshot's
/// `ds_prev_snap_txg`) — strictly below every blkptr birth (>= 1), which
/// `dsl_deadlist_insert` requires as the entry *before* the birth.
#[must_use]
fn deadlist_key(txg: u64) -> [u8; 8] {
    let mut key = [0u8; 8];
    for (slot, byte) in format!("{:x}", txg).bytes().take(8).enumerate() {
        key[slot] = byte;
    }
    key
}

/// A deadlist-style ZAP key (C `zap_add_int`): the object id as ASCII hex,
/// NUL-padded to 8 bytes — the exact form C's `snprintf(name, "%llx", zapobj)`
/// + `zap_add(..., name, 8, 1, ...)` produces. Reuses [`deadlist_key`] (the
/// same `"%llx"` encoding) so the `vdev_zap_map` `{zapobj: zapobj}` entries a
/// C `zpool import` walks back match byte-for-byte.
#[must_use]
fn zap_map_key(zapobj: u64) -> [u8; 8] {
    deadlist_key(zapobj)
}

/// The `EMPTY_BPOBJ` feature's on-disk GUID (C `SPA_FEATURE_EMPTY_BPOBJ`'s
/// `fi_guid`, `zfeature_common.c`) — the `features_for_write` ZAP key that
/// carries its refcount (B1, 99.08; C `spa_feature_decr` →
/// `feature_do_action` reads / writes exactly this key).
const EMPTY_BPOBJ_GUID: &[u8] = b"com.delphix:empty_bpobj";

/// The pool's checksum salt (C `spa_ld_get_props` / the `zap_add` at
/// spa.c:10593 — 32 random bytes, `intlen = 1` / `numints = 32`). C's value
/// is random (`random_get_pseudo_bytes`), so its bytes are volatile; a
/// deterministic FNV-1a over the pool name (seeded, expanded to 32 bytes) keeps
/// ours stable across re-creates while matching the required shape.
#[must_use]
fn checksum_salt(name: &str) -> [u8; 32] {
    const FNV_PRIME: u64 = 0x1_000_0000_01b3;
    const FNV_OFFSET: u64 = 0xcbf_29ce4_8422_2325;
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let mut h = FNV_OFFSET ^ ((i / 8) as u64);
        h = h.wrapping_mul(FNV_PRIME);
        for b in name.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        *slot = (h >> (8 * (i % 8))) as u8;
    }
    out
}

/// A crrd `rrd_t` table (C `zfs_crrd.h`): 515 little-endian u64 —
/// `head, tail, length` + 256 × `{rrdd_time, rrdd_txg}`.
///
/// `fresh` (a pool created this txg): the single entry lands in the **months**
/// table only (C `dbrrd_add` — `curtime` since epoch exceeds the 30-day
/// threshold), as `{rrdd_time = now, rrdd_txg = txg}` at entry 0 with
/// `head = 0`, `tail = 1`, `length = 1`; minutes and days stay all-zero.
#[must_use]
fn txg_log_time_table(now: u64, txg: u64, months: bool) -> Vec<u8> {
    let mut words = [0u64; 515];
    if months {
        words[0] = 0; // head
        words[1] = 1; // tail
        words[2] = 1; // length
        words[3] = now; // entries[0].rrdd_time
        words[4] = txg; // entries[0].rrdd_txg
    }
    let mut buf = Vec::with_capacity(515 * 8);
    for w in words {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    buf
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
    inner: Arc<dyn ZioExecutor + Send + Sync>,
}

impl core::fmt::Debug for DslExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `Arc<dyn ZioExecutor>` is not `Debug`; describe the wrapper by name.
        f.debug_struct("DslExecutor").finish_non_exhaustive()
    }
}

impl Clone for DslExecutor {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl DslExecutor {
    /// Wrap any executor.
    ///
    /// The kernel [`Arc`] has no `CoerceUnsized` (that would need nightly
    /// `coerce_unsized` + `unsize`), so the concrete executor is coerced to
    /// the `dyn ZioExecutor` object via the layout-safe raw-pointer hand-off
    /// — the same pattern as `space_sink_from_concrete` and
    /// `blockio::Arc<dyn BlockIo>::from_concrete`. The fixed-size prefix
    /// fields (`count`, `weak`, `layout`) sit at identical offsets in
    /// `ArcInner<T>` and `ArcInner<dyn ZioExecutor + Send + Sync>`, so
    /// `Arc::drop` — which only touches those prefix fields and deallocates
    /// with the stored `layout` — is well-formed for the trait-object type.
    #[must_use]
    pub fn new(executor: impl ZioExecutor + Send + Sync + 'static) -> Self {
        let raw = Arc::new(executor).into_raw();
        let coerced = raw as *const oxidefs_kernel::sync::ArcInner<dyn ZioExecutor + Send + Sync>;
        Self {
            inner: unsafe { Arc::from_raw(coerced) },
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
    /// The pool's D5-protocol datasets: the `$ORIGIN` origin pair (the head +
    /// the origin snap) plus — at import — every record carrying a live
    /// `ds_next_clones_obj` ZAP (a C-parity clone origin, `open_impl`). Two
    /// consumers:
    ///
    /// - **the O1 hole-filling exemption**: C's own pools carry the `$ORIGIN`
    ///   pair's `ds_bp` **HOLE** (empty datasets: a C `zfs create` copies the
    ///   HOLE into the new dataset and allocates a fresh data objset of its
    ///   own, C `dmu_objset.c:1074`), so the sync's hole-filling sweep must
    ///   never wire them (O1: wiring them made a C `zfs create` COW the
    ///   origin's OX-written chain and oops in `dbuf_write`,
    ///   `module/zfs/dbuf.c:5411`);
    /// - **the D5/O13 clone-bookkeeping dispatch** (via
    ///   [`Self::clone_bookkeeping_is_d5`] — this set **plus** any C
    ///   snapshot, one with `ds_num_children != 0`): a D5 origin's clone
    ///   set is its `ds_num_children` counter + `ds_next_clones_obj` /
    ///   `dd_clones` ZAPs (the C protocol), not the O13 `dd_clones` count —
    ///   see [`Self::destroy_clone_bookkeeping`] / [`Self::snap_clone_count`].
    ///
    /// The G6 `dd_clones` free in [`Self::free_dataset_new`] stays
    /// set-gated (not the dispatch predicate): its candidate is the
    /// destroyed dataset's own dir, whose `dd_clones` is a ZAP id only for a
    /// D5 origin — an OX head's `dd_clones` is the O13 count and its
    /// `ds_num_children` is the snapshot count, so the record-based half of
    /// the predicate must not reach it (freeing a count as an object id is
    /// a corruption).
    origin_datasets: BTreeSet<u64>,
    /// The datasets: `dsobj → dataset` (C `dp_map`).
    datasets: BTreeMap<u64, DslDataset>,
    /// The on-disk layout (OLD name-ZAP vs NEW C-importable dir-tree);
    /// drives the dataset create / free dispatch and the open reconstruction.
    layout: DslLayout,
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
    /// The wall-clock seconds a dataset created on this pool stamps as its
    /// `ds_creation_time` (C `dsl_dataset_create`'s `gethrestime_sec()`,
    /// dsl_dataset.c:1208). The kernel-free no_std rule: the pool never
    /// touches a clock itself — the composition root seeds it via
    /// [`Self::set_now`] (or the pool's own `now` at create); `0` until
    /// first set (the `DslPool::create` / `open_impl` paths).
    creation_clock: u64,
    /// C-MOS refresh state (K4, C `spa_sync`'s rootbp update): the offsets
    /// of the last-assembled C-visible blocks, so a re-assembly at sync
    /// rewrites them **in place** — a stale label's `ub_rootbp` stays valid
    /// across a crash, and the allocator cursor does not advance.
    data_root_offs: BTreeMap<u64, u64>,
    /// The last-assembled MOS dnode-array block offsets (level 0), per ditto
    /// replica (C `zp_copies` copies; unused replicas are 0).
    mos_array_offs: Vec<MosBlock>,
    /// The last-assembled MOS interior block (the `nlevels == 2`
    /// case) — ditto offsets + stored asize (unused replicas are 0).
    mos_ind_off: Option<MosBlock>,
    /// The last-assembled `objset_phys_t` (the MOS root) — ditto offsets +
    /// stored asize (unused replicas are 0).
    mos_root_off: Option<MosBlock>,
    /// The C-visible MOS is stale (the dataset graph changed, or a record /
    /// body was rewritten in place since the last assembly) — repack it at
    /// the next [`Self::sync`].
    mos_dirty: bool,
    /// The root [`BlkPtr`] of the last-assembled C-visible MOS (`None`
    /// until the first assembly) — the `ub_rootbp` refresh the `Spa` sync
    /// path reads after [`Self::sync`].
    last_mos_root: Option<BlkPtr>,
    /// The (root dir, $MOS dir) MOS obj ids for the used-space seed (C
    /// `dp_mos_used_delta`, applied at [`Self::sync`]): `Some` only for a
    /// B→A pool created by [`Self::create_with_config`] (whose dir obj ids are
    /// fixed), `None` for OLD-layout and imported (A→B) pools (whose ids
    /// differ and whose bonuses C already seeded) — so the seed never rewrites
    /// the wrong records.
    dir_used_seed: Option<(u64, u64)>,
    /// K9 item 4 (B→A sync write-back): the space-map object per metaslab
    /// (`space_map_objs[m]` = the space-map object id for metaslab `m`,
    /// `None` = still all-free — the C lazy-open contract: entry `0`), and
    /// the `metaslab_array` object itself (C `vd->vdev_ms_array` — the
    /// `DMU_OT_OBJECT_ARRAY` whose body is the entries).
    space_map_objs: Vec<Option<u64>>,
    /// K9 G3.3 (A→B import): the C **log** space-map objects (the
    /// `com.delphix:log_spacemap` ZAP's non-empty entries) that were replayed
    /// onto this pool's metaslabs at import — pending **neutralization** at
    /// the first [`Self::sync`]: their bodies are emptied (`smp_length → 0`)
    /// so a later C import replays nothing, while the ZAP entries and the
    /// `ms_unflushed` array are left in place (C's import invariant demands
    /// both).
    log_sm_objs: Vec<u64>,
    metaslab_array_obj: Option<u64>,
    /// K9 item 4: the last-written space-map state per metaslab
    /// (`(header bytes, entry body)`), the `sync_space_maps` skip / fixed-
    /// point comparison (C `space_map_sync` re-syncs the txg until no new
    /// space is allocated — an unchanged map is never re-written).
    space_map_state: Vec<Option<(Vec<u8>, Vec<u8>)>>,
    /// K9 G3.2: the last-written `metaslab_array` body bytes (the padded
    /// entry words). A stable `sync_space_maps` pass re-writes this body
    /// through `write_full_blocks` → `sync_dnode_record` → `sync_c_view_in_
    /// place`, which rewrites the packed MOS dnode-array block **in place**
    /// and changes its checksum; if that is the pass where the loop converges
    /// (`added`/`wrote` both false) the root's blkptr still carries the pre-
    /// rewrite checksum and the import fails `BadChecksum`. Skipping the write
    /// when the body is unchanged (C `space_map_sync`'s "an unchanged map is
    /// never re-written" contract) keeps the last `assemble_mos_root`'s parent
    /// checksum authoritative.
    metaslab_array_body: Option<Vec<u8>>,
    /// K9 G3.1 (A→B write path): the per-dataset data-objset block offsets
    /// recorded at [`Self::open_dataset_objset`] (from the C root), so
    /// [`Self::assemble_data_root`] re-writes them **in place** where C
    /// reserved full blocks — the same K4 in-place intent as `mos_*_off*`
    /// (a re-pack at sync keeps the `ds_bp` C's label carries valid).
    data_offs: BTreeMap<u64, DataObjsetOffs>,
    /// K9 G3.1: the datasets whose data-objset records / bodies changed
    /// since the last pack ([`Self::close_dataset_objset`] marks them) —
    /// [`Self::assemble_data_root`] re-packs them at [`Self::sync`].
    data_dirty: BTreeSet<u64>,
    /// B1 (99.08 P1.1): the pool's shared `empty_bpobj` (C `dp_empty_bpobj`) —
    /// the object id of the one pool-shared bpobj every deadlist seed names
    /// (C `bpobj_alloc_empty`), loaded from the pool dir (MOS obj 1) key
    /// `empty_bpobj` at open. `None` for a B→A pool that created private
    /// per-dataset seeds (no key) or once the last user drops it — the
    /// no-decrement path (the deadlist seed is then freed like any bpobj).
    empty_bpobj: Option<u64>,
    /// B1 (99.08 P1.1): the `features_for_write` ZAP's object id (C
    /// `spa_feat_for_write_obj`, pool dir key `features_for_write`) — it holds
    /// the `EMPTY_BPOBJ` feature refcount (keyed by the `com.delphix:empty_bpobj`
    /// GUID) that [`Self::bpobj_decr_empty`] decrements. `None` if absent.
    features_write_obj: Option<u64>,
    /// B5 (99.08 P1.5): the pool's `head_errlog` top ZAPs (C
    /// `spa_errlog_scrub` / `spa_errlog_last`, pool dir keys
    /// `errlog_scrub` / `errlog_last`) — each maps a head dsobj (the C
    /// `zap_update_int_key` hex form) to that head's per-dataset errlog ZAP.
    /// [`Self::delete_dataset_errlog`] removes the destroyed head's entry +
    /// frees its per-ds ZAP (C `spa_delete_dataset_errlog`, spa_errlog.c
    /// 1367-1371, the LAST object of C's destroy). `None` on a B→A pool (OX
    /// create lays down no errlogs) — C creates its own lazily on import.
    errlog_scrub: Option<u64>,
    errlog_last: Option<u64>,
}

/// The ditto replicas of a blkptr in DVA order (C `BP_GET_NDVAS` — the
/// non-empty `blk_dva` slots), each as a plain offset; unused replicas are
/// 0. A C MOS block carries the block at three distinct offsets (C
/// `spa_max_replication` triplication on the mirror); a single-copy block
/// (dataset data, C `os_copies == 1`) carries one.
fn replica_offsets(bp: &BlkPtr) -> [u64; 3] {
    let mut offs = [0u64; 3];
    let mut i = 0;
    for dva in bp.blk_dva.iter() {
        if !dva.is_empty() {
            offs[i] = dva.offset;
            i += 1;
        }
    }
    offs
}

/// A reserved MOS block: its ditto-replica offsets and the **stored** asize
/// the allocator reserved them at. C allocates a MOS block at its *stored*
/// (compressed, alloc-unit-rounded) size — `zio_write_compress` compresses
/// **before** `zio_dva_allocate` — so `asize` is the DVA `asize`, not the
/// logical block size. The tracked `asize` lets a re-assembly reuse the
/// reservation only while it still holds the (possibly re-sized) block, and
/// free it at exactly the size it was allocated (C `metaslab_free` takes the
/// allocation's asize).
///
/// `ours` distinguishes a reservation OX made (freeable) from one C made and
/// OX adopted on import (A→B): a C-owned reservation must **never** be freed
/// (its bytes live in C's on-disk space map — freeing it would let the
/// allocator re-hand it out, a double-allocation). An oversized-but-C-owned
/// reservation is safe to *reuse* (a stored write fits inside it), only to
/// free is unsafe.
#[derive(Debug, Clone, Copy)]
struct MosBlock {
    /// The ditto-replica offsets (unused replicas are 0).
    offs: [u64; 3],
    /// The stored asize the `offs` were allocated at (the DVA `asize`).
    asize: u64,
    /// OX made this reservation (freeable); `false` = C-owned (leak, never
    /// free).
    ours: bool,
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
            origin_datasets: BTreeSet::new(),
            datasets: BTreeMap::from([(root_dsobj, root)]),
            layout: DslLayout::Old,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            guid_counter: 1,
            creation_clock: 0,
            data_root_offs: BTreeMap::new(),
            mos_array_offs: Vec::new(),
            mos_ind_off: None,
            mos_root_off: None,
            mos_dirty: false,
            last_mos_root: None,
            dir_used_seed: None,
            space_map_objs: Vec::new(),
            log_sm_objs: Vec::new(),
            metaslab_array_obj: None,
            space_map_state: Vec::new(),
            metaslab_array_body: None,
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
        })
    }

    /// Create a **C-importable** pool (C `dsl_pool_create` + `dsl_dataset_create`
    /// for the root dataset and the `$ORIGIN` origin snap / head — K2a Step 2):
    /// lays down the full C-compatible MOS object graph so a C `zpool import`
    /// reaches `CLASS=IMPORTED`. Every object carries the exact C object type
    /// and bonus the real 2.4.4 oracle (`zdb -dddd`) has — the K2 FUSE `create`
    /// above uses the default (type 19) dnodes, which a C import rejects.
    ///
    /// The object graph (object ids are allocated in order — the base graph
    /// is 1..=29, then the per-vdev ZAPs (D1/D2), the `ms_unflushed` object,
    /// and the two D5 clone-bookkeeping ZAPs):
    /// the **pool dir** (obj 1) holds `root_dataset` → the root *dir*,
    /// `config`, `features_for_read` / `_write` / `_descriptions`,
    /// `free_bpobj`, and the deferred-free `sync_bplist` bpobj (obj 27,
    /// required by the C import — `spa_ld_get_props` reads it, spa.c:5342);
    /// the **root dir** (obj 2) holds the child map naming `$MOS` / `$ORIGIN`
    /// / `$FREE`; the **`$ORIGIN` dir** (obj 12) holds the
    /// `$ORIGIN` head (obj 18) and, through it, the `$ORIGIN` origin snap
    /// (obj 19). The three datasets (root obj 15, head obj 18, snap obj 19)
    /// are all clones of the origin snap (`prev_snap = obj 19`), so the C
    /// `dsl_dataset.c:774` invariant holds for all of them. The root ds is
    /// additionally **zapified** (D5): dnode type `DMU_OTN_ZAP_METADATA`
    /// (196) with a per-dataset feature micro-ZAP seeded with the two
    /// `PER_DATASET` features (`userobj_accounting` / `project_quota`, value
    /// `0` — C `dsl_dataset_activate_feature`, dsl_dataset.c:1124-1152), and
    /// the clone bookkeeping the C oracle carries (C
    /// `dsl_dataset_create_sync_dd`, dsl_dataset.c:1253-1280): the origin
    /// snap's `NEXT_CLONES` ZAP (type 37) and the origin dir's `DSL_CLONES`
    /// ZAP (type 52), each seeded with exactly the root dsobj
    /// (`zap_add_int`), plus `dd_origin_obj` on the root dir. Each
    /// dataset's
    /// deadlist ZAP (obj 17 / 21 / 22); the root's and `$ORIGIN` head's
    /// carry the C `dsl_deadlist_add_key` seed entry (`mintxg 0 -> empty
    /// bpobj`, obj 28 / 29 — strictly below any blkptr birth, the entry
    /// *before* the birth that C's `dsl_deadlist_insert` requires), and the
    /// origin snap's stays an empty ZAP (C allocates no bpobj for it).
    /// `config` is the
    /// XDR-packed pool config nvlist (C `nvlist_pack(..., NV_ENCODE_XDR)`),
    /// the payload of the config object's block 0.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed pool name;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the MOS;
    /// - the mapped ZIO error on a write failure.
    pub fn create_with_config(
        name: &str,
        config: &[u8],
        vdev_size: u64,
        ashift: u64,
        raidz: Option<crate::vdev::raidz::RaidzScale>,
        vdev_zaps: &VdevZapLayout,
        now: u64,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
    ) -> OxideResult<Self> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let mut mos = Objset::create(vdev_size, MOS_BLOCKSIZE)?;

        // RAID-Z psize→asize reservation (C `vdev_psize_to_asize` at the
        // metaslab layer): installed before any DMU allocation below (the MOS
        // object graph) reserves space, so the space maps account for parity
        // overhead from the first allocation. `None` = identity (the
        // non-RAID-Z default).
        if let Some(scale) = raidz {
            mos.set_raidz_scale(Some(scale));
        }

        // K9 Work Item E (B→A seeding): install the C-compatible space
        // allocator as the pool's source of truth for space. The geometry is
        // the C one, in the C **asize** space (C allocates from asize 0 up —
        // `data_start = 0`, `asize = vdev_size` = C `asize`), metaslabs of
        // `2^metaslab_shift_for(vdev_size)` (the C `vdev_metaslab_init` shift)
        // and unit `2^ashift` (`sm_shift = vdev_ashift`). From here on every
        // MOS / ZIL / dataset allocation routes through the group's space maps
        // (C policy + `2^ashift` rounding), and the legacy [`DmuSpace`] bump
        // allocator (and the superblock blob at [`SUPERBLOCK_OFFSET`]) are
        // inert — a C-model pool must not write that blob, or it would clobber
        // C-managed space at offset 0 (`DmuSuperblock::persist` no-ops it).
        let group = MetaslabGroup::from_geometry(
            None,
            ashift,
            metaslab_shift_for(vdev_size),
            0,         // data_start: the C asize space (C allocates from 0 up)
            vdev_size, // asize
        )?;
        // Reserve the pool's **front unit** (asize 0) permanently: OX's
        // replica arrays (`[u64; 3]`, `mos_root_off`, `mos_array_offs`) use
        // offset 0 as the "no replica" sentinel, so the allocator must never
        // hand asize 0 back out as a live ditto slot — a replica at offset 0
        // is silently dropped by `arc_write_replicas` (a 2-DVA blkptr where
        // C's reads `nv_dva == 3`) and its reservation leaks. On this B→A path
        // the group is freshly all-free, so the first allocation is exactly
        // the front unit. (A C pool imported on the A→B path may instead leave
        // unit 0 *free* — the O9 D2 pool did — so `c_root_superblock` performs
        // the same reservation there once the decoded space map is installed.)
        let front = group.alloc(1 << ashift).ok_or(Error::NoSpaceLeft)?;
        debug_assert_eq!(front, 0, "the front unit is the first allocation");
        // The per-metaslab bookkeeping arrays (K9 item 4) are sized to the
        // group's metaslab count — the `metaslab_array` entry count C
        // checks on import.
        let ms_count = group.metaslab_count() as usize;
        mos.set_c_space(Arc::new(group));

        // MOS metadata blocks are triplicated (C `os_copies =
        // spa_max_replication(spa)` = 3 for this fork's enabled ditto-blocks
        // feature): every non-embedded block the DMU writes now reserves three
        // distinct allocations and carries three DVAs — the O1 L1
        // `selection.rootbp.nv_dva == 3` shape. Installed before the object
        // ids below are handed out so the first DMU allocation already reserves
        // the replicas. Dataset-data blocks (a separate objset's
        // `os_copies == 1`) are not triplicated and never read this field.
        mos.set_mos_copies(3);

        // Allocate the MOS object ids in order (C `dmu_objset_next_object`).
        let pool_dir = mos.next_object(); // 1
        let root_dir = mos.next_object(); // 2
        let root_childmap = mos.next_object(); // 3
        let root_props = mos.next_object(); // 4
        let mos_dir = mos.next_object(); // 5
        let mos_childmap = mos.next_object(); // 6
        let mos_props = mos.next_object(); // 7
        let free_dir = mos.next_object(); // 8
        let free_childmap = mos.next_object(); // 9
        let free_props = mos.next_object(); // 10
        let free_bpobj = mos.next_object(); // 11
        let origin_dir = mos.next_object(); // 12
        let origin_childmap = mos.next_object(); // 13
        let origin_props = mos.next_object(); // 14
        let root_ds = mos.next_object(); // 15
        let root_snapmap = mos.next_object(); // 16
        let root_deadlist = mos.next_object(); // 17
        let origin_head = mos.next_object(); // 18 ($ORIGIN head)
        let origin_snap = mos.next_object(); // 19 ($ORIGIN origin snap)
        let head_snapmap = mos.next_object(); // 20 ($ORIGIN head snap map)
        let head_deadlist = mos.next_object(); // 21
        let snap_deadlist = mos.next_object(); // 22
        let config_obj = mos.next_object(); // 23
        let feat_read = mos.next_object(); // 24
        let feat_write = mos.next_object(); // 25
        let feat_desc = mos.next_object(); // 26
                                           // The deferred-free bpobj (C `sync_bplist`, obj 27). Required by the
                                           // C import, not optional: `spa_ld_get_props` (spa.c:5342) does
                                           // `spa_dir_prop(spa, DMU_POOL_SYNC_BPOBJ, &obj, B_TRUE)` — required,
                                           // unlike the ENOENT-tolerated optional pool-dir entries — and
                                           // `bpobj_open`s it as the pool's deferred-frees bpobj; a missing
                                           // `sync_bplist` aborts the import with EIO ("error opening
                                           // deferred-frees bpobj"). C's create-time shape (spa.c:7304): a
                                           // `bpobj_alloc` (16 KiB, compression off) wired into the pool dir.
        let sync_bpobj = mos.next_object(); // 27
                                            // The root's and `$ORIGIN` head's deadlist seed bpobjs (C
                                            // `dsl_deadlist_add_key` → `bpobj_alloc_empty`: this pool does
                                            // not claim the `empty_bpobj` feature, so C allocates one fresh
                                            // empty bpobj per seeded key — `bpobj_alloc`, the `free_bpobj`
                                            // / `sync_bpobj` shape below). C allocates none for the origin
                                            // snap's deadlist — it stays an empty ZAP.
        let root_dl_bpobj = mos.next_object(); // 28
        let head_dl_bpobj = mos.next_object(); // 29
                                               // The `feature_enabled_txg` ZAP (C `feature_enable_sync`: allocated via
                                               // `zap_create_link` when the `enabled_txg` feature is enabled at pool
                                               // create — it is, so a fresh pool always carries it). Object 30: the
                                               // id is allocation-class (C's own lands wherever its allocator puts
                                               // it), only the contents and the pool-dir wiring matter for parity.
        let feat_enabled_txg = mos.next_object(); // 30

        // The D1/D2 objects (C `spa_history_create_obj` / `vdev_construct_zaps`
        // / `metaslab_update_ondisk_flush_data`): the `history` object (type
        // 29), the per-vdev ZAPs (type 196) — `vdev_zap_map`, `log_spacemap_`
        // `zap`, and the root/top/leaf ZAPs — and the `ms_unflushed` object
        // (type 195). Allocated in the [`VdevZapLayout`] order; a C `zpool
        // import` looks each up by name / entry, never by number, so the ids
        // themselves are allocation-class (the layout just fixes *our* order so
        // the config keys and the pool-dir entries reference the same objects).
        let history = mos.next_object();
        let vdev_zap_map = mos.next_object();
        let log_spacemap_zap = mos.next_object();
        let root_zap = mos.next_object();
        let top_zap = mos.next_object();
        let leaf_zaps: Vec<u64> = (0..vdev_zaps.leaf_zaps.len())
            .map(|_| mos.next_object())
            .collect();
        let ms_unflushed = mos.next_object();
        // The D5 clone-bookkeeping ZAPs (C `dsl_dataset_create_sync_dd`,
        // dsl_dataset.c:1253-1280): the origin snap's `ds_next_clones_obj`
        // (`DMU_OT_NEXT_CLONES`, type 37) and the origin dir's `dd_clones`
        // (`DMU_OT_DSL_CLONES`, type 52) — both seeded with the clone's dsobj
        // (the root ds) via `zap_add_int`. Allocated after `ms_unflushed` so
        // the D1/D2 vdev / feature ids above are unchanged; a C import looks
        // these up through the dataset / dir bonus, never by id.
        let next_clones = mos.next_object();
        let clones = mos.next_object();
        debug_assert_eq!(history, vdev_zaps.history);
        debug_assert_eq!(vdev_zap_map, vdev_zaps.vdev_zap_map);
        debug_assert_eq!(log_spacemap_zap, vdev_zaps.log_spacemap_zap);
        debug_assert_eq!(root_zap, vdev_zaps.root_zap);
        debug_assert_eq!(top_zap, vdev_zaps.top_zap);
        debug_assert_eq!(leaf_zaps, vdev_zaps.leaf_zaps);
        debug_assert_eq!(ms_unflushed, vdev_zaps.ms_unflushed);

        // The pool directory (C `dsl_pool_create`: `zap_create_claim(
        // DMU_POOL_DIRECTORY_OBJECT = 1, DMU_OT_OBJECT_DIRECTORY,
        // DMU_OT_NONE, 0)` — MOS object 1; holds `root_dataset`, `config`,
        // the feature tables, and `free_bpobj`).
        mos.create_object(
            pool_dir,
            MOS_BLOCKSIZE,
            ot::OBJECT_DIRECTORY,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(pool_dir, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;

        // The four dirs (C `dsl_dir_create`: type 12, 256-byte bonus). The
        // root dir's head is the root dataset; `$MOS` / `$FREE` have no head;
        // the `$ORIGIN` dir's head is the `$ORIGIN` head dataset.
        mos.create_object(
            root_dir,
            MOS_BLOCKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                root_ds,
                0,
                root_childmap,
                root_props,
                DD_FLAG_USED_BREAKDOWN,
                origin_snap, // `dd_origin_obj` — the root ds is a clone of the origin snap (D5)
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            mos_dir,
            MOS_BLOCKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                0,
                root_dir,
                mos_childmap,
                mos_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            free_dir,
            MOS_BLOCKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                0,
                root_dir,
                free_childmap,
                free_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            origin_dir,
            MOS_BLOCKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                origin_head,
                root_dir,
                origin_childmap,
                origin_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                clones, // `dd_clones` — the origin's DSL_CLONES ZAP (D5)
            ),
            txg,
            &exec,
        )?;

        // The dir child-map ZAPs (type 13) and props ZAPs (type 15), empty:
        // each needs a real ZAP type + a micro block 0 (never the default 19).
        for zobj in [root_childmap, mos_childmap, free_childmap, origin_childmap] {
            mos.create_object(
                zobj,
                MOS_BLOCKSIZE,
                ot::DSL_DIR_CHILD_MAP,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(zobj, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        }
        for pobj in [root_props, mos_props, free_props, origin_props] {
            mos.create_object(
                pobj,
                MOS_BLOCKSIZE,
                ot::DSL_PROPS,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(pobj, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        }

        // The free bpobj (C `free_bpobj` — type 5, 48-byte bonus, the 2.4.4
        // oracle value; the record lives in the bonus, so no data block).
        mos.create_object(
            free_bpobj,
            MOS_BLOCKSIZE,
            ot::BPOBJ,
            ot::BPOBJ_HDR,
            &[0u8; FREE_BPOBJ_BONUS_LEN],
            txg,
            &exec,
        )?;

        // The `sync_bplist` bpobj (required by the C import — see the
        // `sync_bpobj` allocation above): identical shape to `free_bpobj`
        // (type 5, 48-byte bonus, the record lives in the bonus, so no data
        // block).
        mos.create_object(
            sync_bpobj,
            MOS_BLOCKSIZE,
            ot::BPOBJ,
            ot::BPOBJ_HDR,
            &[0u8; FREE_BPOBJ_BONUS_LEN],
            txg,
            &exec,
        )?;

        // The deadlists' seed bpobjs (C `dsl_deadlist_add_key`'s value —
        // `bpobj_alloc_empty` → `bpobj_alloc` fallback): identical shape to
        // `free_bpobj` (type 5, the 48-byte `bpobj_phys_t` bonus, no data
        // block — an empty bpobj's record lives entirely in the bonus). The
        // origin snap's deadlist gets none (C leaves it an empty ZAP).
        for dlbp in [root_dl_bpobj, head_dl_bpobj] {
            mos.create_object(
                dlbp,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &exec,
            )?;
        }

        // The three datasets' deadlists. C `dsl_deadlist_alloc` is
        // `zap_create(os, DMU_OT_DEADLIST, DMU_OT_DEADLIST_HDR,
        // sizeof(dsl_deadlist_phys_t), tx)`: a **ZAP** — a dnode with the
        // 320-byte `dsl_deadlist_phys_t` bonus AND a block-0 micro-ZAP header.
        // C's `dsl_deadlist_load_tree` (dsl_deadlist.c:183) iterates the
        // deadlist via `zap_cursor_retrieve` and `VERIFY3U(error, ==, ENOENT)`;
        // a bonus-only dnode (no block 0) makes that read EIO (5) instead of
        // ENOENT (2), so the empty micro header must be written exactly like
        // every other ZAP in this pool (child map, props, snap map, pool dir).
        for dlist in [root_deadlist, head_deadlist, snap_deadlist] {
            mos.create_object(
                dlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &exec,
            )?;
            mos.write(dlist, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        }

        // The snap-name map ZAPs (type 14): the root's is empty, the `$ORIGIN`
        // head's holds `"$ORIGIN" -> origin_snap` (wired below).
        mos.create_object(
            root_snapmap,
            MOS_BLOCKSIZE,
            ot::DSL_DS_SNAP_MAP,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(root_snapmap, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        mos.create_object(
            head_snapmap,
            MOS_BLOCKSIZE,
            ot::DSL_DS_SNAP_MAP,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(head_snapmap, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;

        // The D5 clone-bookkeeping ZAPs (C `dsl_dataset_create_sync_dd`,
        // dsl_dataset.c:1253-1280): the origin snap's `ds_next_clones_obj`
        // (`DMU_OT_NEXT_CLONES`, type 37) and the origin dir's `dd_clones`
        // (`DMU_OT_DSL_CLONES`, type 52). Each is a micro-ZAP seeded with
        // exactly the clone's dsobj (the root ds) — C `zap_add_int(dsobj)` =
        // `{"<hex dsobj>" -> dsobj}` — wired below once the objects exist.
        mos.create_object(
            next_clones,
            MOS_BLOCKSIZE,
            ot::NEXT_CLONES,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(next_clones, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        mos.create_object(
            clones,
            MOS_BLOCKSIZE,
            ot::DSL_CLONES,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(clones, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;

        // The three datasets (C `dsl_dataset_create_sync_dd`: type 16, 320-byte
        // bonus). Both heads (the root ds and the `$ORIGIN` head) are `HEAD`s
        // with `prev_snap = origin_snap` and `num_children = 0` — in this fork a
        // dataset is a *snapshot* iff `ds_num_children != 0`, and a HEAD is never
        // a snapshot. Only the origin snap itself carries `num_children = 2`
        // (the two datasets cloned from it). `ds_flags` is `DS_FLAG_UNIQUE_ACCURATE`
        // (bit 2) — NOT `DS_FLAG_INCONSISTENT` (bit 0) (which would be swept on
        // import).
        //
        // The `$ORIGIN` head + snap carry a **HOLE `ds_bp`** (empty datasets —
        // C's own pools carry them zero too: a C `zfs create` copies the HOLE
        // into the new dataset and allocates a fresh data objset of its own,
        // C `dmu_objset.c:1074`). The sync's K4 hole-filling sweep exempts
        // them (`origin_datasets`, O1) — wiring them made a C `zfs create`
        // COW the origin's chain and oops in `dbuf_write`.
        //
        // The root ds is **zapified** (D5): its dnode type is
        // `DMU_OTN_ZAP_METADATA` (196, C `dsl_dataset_activate_feature` →
        // `dmu_object_zapify`, dmu_object.c:459) — NOT the plain `DSL_DATASET`
        // (16) its two `$ORIGIN` siblings carry — and it carries a per-dataset
        // feature micro-ZAP block 0 (the `userobj_accounting` / `project_quota`
        // seed entries, wired below). A type-196 dnode with no block 0 reads
        // EIO in C, so the empty micro header must be written exactly like
        // every other ZAP here. The bonus type stays `DSL_DATASET` (16) — C
        // reads the `dsl_dataset_phys_t` out of the bonus in either case.
        mos.create_object(
            root_ds,
            MOS_BLOCKSIZE,
            ot::ZAP_METADATA,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                root_dir,
                origin_snap,
                txg.to_u64(),
                0,
                0, // ds_next_clones_obj — the root ds has no clones (D5)
                root_snapmap,
                0,
                txg.to_u64(),
                0, // ds_creation_time — the O1 pool-create path stamps none
                root_deadlist,
                1,
                1,
                DS_FLAG_UNIQUE_ACCURATE,
            ),
            txg,
            &exec,
        )?;
        mos.write(root_ds, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        mos.create_object(
            origin_head,
            MOS_BLOCKSIZE,
            ot::DSL_DATASET,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                origin_dir,
                origin_snap,
                txg.to_u64(),
                0,
                0, // ds_next_clones_obj — the $ORIGIN head has no clones (D5)
                head_snapmap,
                0,
                txg.to_u64(),
                0, // ds_creation_time — the O1 pool-create path stamps none
                head_deadlist,
                0,
                2,
                DS_FLAG_UNIQUE_ACCURATE,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            origin_snap,
            MOS_BLOCKSIZE,
            ot::DSL_DATASET,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                origin_dir,
                0,
                0,
                origin_head,
                next_clones, // ds_next_clones_obj — the origin snap's NEXT_CLONES ZAP (D5)
                0,
                2,
                txg.to_u64(),
                0, // ds_creation_time — the O1 pool-create path stamps none
                snap_deadlist,
                3,
                3,
                DS_FLAG_UNIQUE_ACCURATE,
            ),
            txg,
            &exec,
        )?;

        // The pool config object (C `spa_sync_nvlist` / `load_nvlist`: type 3,
        // 8-byte bonus = the packed size, 16 KiB data blocks). Block 0 is the
        // XDR-packed nvlist, zero-padded to a full `SPA_CONFIG_BLOCKSIZE` block.
        let nvsize = config.len() as u64;
        mos.create_object(
            config_obj,
            SPA_CONFIG_BLOCKSIZE,
            ot::PACKED_NVLIST,
            ot::PACKED_NVLIST_SIZE,
            &nvsize.to_le_bytes(),
            txg,
            &exec,
        )?;
        let mut config_block = vec![0u8; SPA_CONFIG_BLOCKSIZE as usize];
        config_block[..config.len()].copy_from_slice(config);
        mos.write(config_obj, 0, config_block, txg, &arc, &exec)?;

        // The feature ZAPs (C `spa_feature_create_zap_objects`:
        // `zap_create_link(..., DMU_OTN_ZAP_METADATA, ...)` — dnode type
        // **196**, not the generic object directory): `features_for_read`,
        // `features_for_write`, `feature_descriptions`, and
        // `feature_enabled_txg`. C stamps every module-supported feature
        // into them at pool create (`feature_enable_sync` / `feature_sync`);
        // an empty table makes C's import flag the pool with
        // `ZPOOL_STATUS_FEAT_DISABLED` ("Some supported and requested
        // features are not enabled on the pool"), and C's `spa_ld_check_
        // features` requires the `features_for_read` / `_write` /
        // `feature_descriptions` entries on import — so all three are
        // non-optional, and `feature_enabled_txg` becomes non-optional too
        // the moment the `enabled_txg` refcount is non-zero (spa.c).
        for fobj in [feat_read, feat_write, feat_desc, feat_enabled_txg] {
            mos.create_object(
                fobj,
                MOS_BLOCKSIZE,
                ot::ZAP_METADATA,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(fobj, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        }

        // The D1/D2 objects (C `spa_history_create_obj` / `vdev_create_link_`
        // `zap` / `metaslab_update_ondisk_flush_data`). Their dnodes — the type
        // histogram — are what the L1 parity diff pins; the pool-dir and ZAP
        // wiring below gives a C `zpool import` the entries it reads back.
        // The six vdev ZAPs (type 196, empty micro): the `vdev_zap_map`, the
        // `log_spacemap_zap`, and the root / top / one-per-leaf ZAPs (C
        // `vdev_construct_zaps`: `zap_create(..., DMU_OTN_ZAP_METADATA, ...)`).
        for fobj in [vdev_zap_map, log_spacemap_zap, root_zap, top_zap]
            .into_iter()
            .chain(leaf_zaps.iter().copied())
        {
            mos.create_object(
                fobj,
                MOS_BLOCKSIZE,
                ot::ZAP_METADATA,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(fobj, 0, zap_block0(MOS_BLOCKSIZE), txg, &arc, &exec)?;
        }
        // The `ms_unflushed` object (C `metaslab_update_ondisk_flush_data`:
        // type 195, `SPA_OLD_MAXBLOCKSIZE` block, `DMU_OT_NONE` bonus). A fresh
        // pool has no unflushed txgs, so block 0 is all-zero (C writes the
        // `ms_id * 8` entry — here id 0 — as a zero u64).
        mos.create_object(
            ms_unflushed,
            OLD_MAXBLOCKSIZE,
            ot::UINT64_METADATA,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            ms_unflushed,
            0,
            vec![0u8; OLD_MAXBLOCKSIZE as usize],
            txg,
            &arc,
            &exec,
        )?;
        // The `history` object (C `spa_history_create_obj`: type 29,
        // `SPA_OLD_MAXBLOCKSIZE` block, `DMU_OT_SPA_HISTORY_OFFSETS` bonus =
        // the 40-byte `spa_history_phys_t`). The single create record sits at
        // block 0 (`LE64(reclen)` + the native-packed nvlist, C
        // `spa_history_log_sync`); the bonus names the record's span
        // (`sh_pool_create_len = sh_bof = sh_eof = 8 + reclen`,
        // `sh_phys_max_off` = the 128 KiB floor, `sh_records_lost = 0`).
        {
            let hostname = system_hostname();
            let mut hist = Nvlist::new();
            hist.set_string(
                "history internal str",
                &format!(
                    "pool version 5000; software version zfs-2.4.4; uts {}",
                    hostname
                ),
            );
            hist.set_string("internal_name", "create");
            hist.set_u64("history txg", txg.to_u64());
            hist.set_u64("history time", now);
            hist.set_string("history hostname", &hostname);
            let record = hist.pack();
            let reclen = record.len() as u64;
            let create_len = 8 + reclen;
            let mut bonus = Vec::with_capacity(40);
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_pool_create_len
            bonus.extend_from_slice(&OLD_MAXBLOCKSIZE.to_le_bytes()); // sh_phys_max_off
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_bof
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_eof
            bonus.extend_from_slice(&0u64.to_le_bytes()); // sh_records_lost
            mos.create_object(
                history,
                OLD_MAXBLOCKSIZE,
                ot::SPA_HISTORY,
                ot::SPA_HISTORY_OFFSETS,
                &bonus,
                txg,
                &exec,
            )?;
            let mut block0 = vec![0u8; OLD_MAXBLOCKSIZE as usize];
            block0[..8].copy_from_slice(&reclen.to_le_bytes());
            block0[8..8 + record.len()].copy_from_slice(&record);
            mos.write(history, 0, block0, txg, &arc, &exec)?;
        }

        let mut sb = mos.close();

        // Wire the three non-empty ZAPs (C `zap_update`).
        let io = ZapIo::new(txg, &arc, &exec);
        // The root dir's child map: $MOS / $ORIGIN / $FREE -> their dirs.
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, root_childmap, &io)?;
        zap.update(b"$MOS", mos_dir, &io)?;
        zap.update(b"$ORIGIN", origin_dir, &io)?;
        zap.update(b"$FREE", free_dir, &io)?;
        sb = zap.close();
        // The $ORIGIN head's snap map: "$ORIGIN" -> the origin snap.
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, head_snapmap, &io)?;
        zap.update(b"$ORIGIN", origin_snap, &io)?;
        sb = zap.close();
        // The pool dir: root_dataset -> root dir, config, features, free_bpobj.
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, pool_dir, &io)?;
        zap.update(b"root_dataset", root_dir, &io)?;
        zap.update(b"config", config_obj, &io)?;
        zap.update(b"features_for_read", feat_read, &io)?;
        zap.update(b"features_for_write", feat_write, &io)?;
        zap.update(b"feature_descriptions", feat_desc, &io)?;
        zap.update(b"feature_enabled_txg", feat_enabled_txg, &io)?;
        // The pool's creation version and compression method (C `zpool
        // create` writes both into the pool dir — `spa.c` L7281–7297: `5000`
        // = `SPA_VERSION_FEATURES`, `1` = `ZFS_NO_COMPRESS`).
        zap.update(b"creation_version", 5000, &io)?;
        zap.update(b"deflate", 1, &io)?;
        zap.update(b"free_bpobj", free_bpobj, &io)?;
        // The `sync_bplist` entry (C `spa_ld_get_props` reads it as the pool's
        // deferred-frees bpobj — required on import, spa.c:5342).
        zap.update(b"sync_bplist", sync_bpobj, &io)?;
        // The D1 pool-dir object pointers (C `spa_history_create_obj` / the
        // log-spacemap wiring: `zap_add` u64 entries). The `vdev_zap_map` entry
        // is the import gate the `has_per_vdev_zaps` config sentinel couples to
        // (sentinel + missing map = C `VERIFY` panic), so it must land here the
        // same create that stamps the sentinel in the MOS config.
        zap.update(b"history", history, &io)?;
        zap.update(b"com.delphix:vdev_zap_map", vdev_zap_map, &io)?;
        zap.update(b"com.delphix:log_spacemap_zap", log_spacemap_zap, &io)?;
        sb = zap.close();

        // The D1 multi-byte pool-dir entries. A micro ZAP holds u64 values
        // only, so the first of these upgrades the table to fat, re-driving the
        // u64 entries above (C `mzap_upgrade`); the rest then land in the fat
        // table. The checksum salt (C `zap_add(..., DMU_POOL_CHECKSUM_SALT, 1,
        // 32, ...)` — 32 bytes) and the three crrd `txg_log_time` tables (each
        // an `rrd_t` = 515 u64, C `spa_sync_time_logger`).
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, pool_dir, &io)?;
        zap.update_raw(
            b"org.illumos:checksum_salt",
            &checksum_salt(name),
            1,
            32,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:minutes",
            &txg_log_time_table(now, txg.to_u64(), false),
            8,
            515,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:days",
            &txg_log_time_table(now, txg.to_u64(), false),
            8,
            515,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:months",
            &txg_log_time_table(now, txg.to_u64(), true),
            8,
            515,
            &io,
        )?;
        sb = zap.close();

        // The `vdev_zap_map` contents (C `vdev_create_link_zap` → `zap_add_`
        // `int`: `{zapobj: zapobj}` for the root / top / one-per-leaf ZAPs) —
        // the set a C `zpool import` walks to reopen the per-vdev ZAPs.
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, vdev_zap_map, &io)?;
        for z in [root_zap, top_zap]
            .into_iter()
            .chain(leaf_zaps.iter().copied())
        {
            zap.update(&zap_map_key(z), z, &io)?;
        }
        sb = zap.close();
        // The top vdev's ZAP carries the `ms_unflushed` object pointer (C
        // `metaslab_update_ondisk_flush_data`: `zap_add(vd->vdev_top_zap,
        // VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS, ..., &object)`).
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, top_zap, &io)?;
        zap.update(b"com.delphix:ms_unflushed_phys_txgs", ms_unflushed, &io)?;
        sb = zap.close();

        // The D5 clone-bookkeeping ZAPs' contents (C `dsl_dataset_create_
        // sync_dd` → `zap_add_int(dsobj)`, dsl_dataset.c:1256-1285 —
        // `{"<hex dsobj>" -> dsobj}`): each holds exactly the clone's dsobj
        // (the root ds). A C `zpool import` walks the origin snap's
        // `ds_next_clones_obj` (type 37) and the origin dir's `dd_clones`
        // (type 52) to find the clone, so both must name it.
        for zobj in [next_clones, clones] {
            let mut zap = Zap::open(sb, MOS_OBJSET_ID, zobj, &io)?;
            zap.update(&zap_map_key(root_ds), root_ds, &io)?;
            sb = zap.close();
        }
        // The root ds's per-dataset feature ZAP (C `dsl_dataset_activate_
        // feature` → `zap_add(mos, dsobj, fi_guid, 8, 1, &zero)`,
        // dsl_dataset.c:1124-1152): the two per-dataset features active on a
        // fresh unencrypted pool — `userobj_accounting` and `project_quota`
        // (`zfeature_common.c:617-662`, `ZFEATURE_FLAG_PER_DATASET`) — seeded
        // with value `0` (the oracle image's root-ds ZAP entries).
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, root_ds, &io)?;
        zap.update(b"org.zfsonlinux:userobj_accounting", 0, &io)?;
        zap.update(b"org.zfsonlinux:project_quota", 0, &io)?;
        sb = zap.close();

        // The feature ZAP contents (C `feature_enable_sync` + `feature_sync`):
        // every module-supported feature appears in its `for_read` /
        // `for_write` ZAP with the fresh-pool refcount — a u64, C
        // `zap_update(zh, fi_guid, sizeof (uint64_t), 1, &refcount)` — in
        // `feature_descriptions` with its C NUL-terminated description (a
        // byte string, `zap_update(zh, fi_guid, 1, strlen(desc) + 1, desc)`
        // — `intlen = 1`, which `update_bytes` cannot express and
        // `update_raw` stores exactly), and in `feature_enabled_txg` with
        // the enabling txg for every feature enabled *after* `enabled_txg`
        // itself was (the five registered before it do not).
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, feat_read, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| !f.for_write) {
            zap.update(f.guid.as_bytes(), f.refcount, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, feat_write, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| f.for_write) {
            zap.update(f.guid.as_bytes(), f.refcount, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, feat_enabled_txg, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| f.enabled_txg) {
            zap.update(f.guid.as_bytes(), POOL_FEATURE_ENABLED_TXG, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(sb, MOS_OBJSET_ID, feat_desc, &io)?;
        for f in POOL_FEATURES {
            let mut value = f.desc.as_bytes().to_vec();
            value.push(0); // C stores the NUL (numints = strlen + 1)
            zap.update_raw(f.guid.as_bytes(), &value, 1, value.len() as u64, &io)?;
        }
        sb = zap.close();
        // Seed the root's and the `$ORIGIN` head's deadlist ZAPs with C's
        // `dsl_deadlist_add_key` entry — `mintxg 0 -> empty bpobj` (C
        // `zap_add_int_key`: the key is the txg as ASCII hex, NUL-padded to
        // 8 bytes; the value is the seed bpobj's object id). The seed key
        // is `0`, NOT the creation txg: C's `dsl_deadlist_insert`
        // (dsl_deadlist.c:496-508) needs the entry *strictly before* the
        // blkptr's birth txg — on an exact `avl_find` match it takes
        // `AVL_PREV`, so a lone entry AT the birth still panics ("blkptr at
        // ... has invalid BLK_BIRTH") and wedges C's `txg_sync` on the
        // first block kill. C seeds `0` at the origin snapshot
        // (`dsl_dataset.c:1837`: `add_key(ds_prev_snap_txg = 0)`); since C
        // txgs start at 1, entry `0` is strictly below every insertable
        // blkptr's birth (>= 1). The origin snap's deadlist (obj 22) stays
        // an **empty** ZAP — the snapshot inherits the head's pre-snapshot
        // (empty) deadlist and C allocates no bpobj for it.
        let seed_key = deadlist_key(0);
        for (dlist, dlbp) in [
            (root_deadlist, root_dl_bpobj),
            (head_deadlist, head_dl_bpobj),
        ] {
            let mut zap = Zap::open(sb, MOS_OBJSET_ID, dlist, &io)?;
            zap.update(&seed_key, dlbp, &io)?;
            sb = zap.close();
        }

        // The in-memory dataset map (C `dp_map`): the root dataset plus the
        // `$ORIGIN` head and origin snap, each with `.ds` / `.dd` matching the
        // on-disk bonus written above (the import path is served by C, but the
        // mirror stays coherent).
        let mut datasets = BTreeMap::new();
        let mut root = DslDataset::new(root_ds, name.to_string(), 0, txg, 1);
        root.ds = DslDatasetPhys {
            ds_dir_obj: root_dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: txg.to_u64(),
            ds_snapnames_zapobj: root_snapmap,
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: root_deadlist,
            ds_fsid_guid: 1,
            ds_guid: 1,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        root.dd = DslDirPhys {
            dd_head_dataset_obj: root_ds,
            dd_parent_obj: 0,
            dd_child_dir_zapobj: root_childmap,
            dd_props_zapobj: root_props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: origin_snap, // the root ds is a clone of the origin snap (D5)
            ..DslDirPhys::zeroed()
        };
        datasets.insert(root_ds, root);
        let mut head = DslDataset::new(origin_head, "$ORIGIN".to_string(), 0, txg, 2);
        head.ds = DslDatasetPhys {
            ds_dir_obj: origin_dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: txg.to_u64(),
            ds_snapnames_zapobj: head_snapmap,
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: head_deadlist,
            ds_fsid_guid: 2,
            ds_guid: 2,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        // The shared `$ORIGIN` dir's bonus (D5): `write_dataset` re-writes
        // the dir from `dd` (a zeroed `dd` would wipe the on-disk record —
        // the head's `dd_head_dataset_obj` among them — and the D5
        // create/destroy bookkeeping reads the dir's `dd_clones` ZAP from
        // here), so the in-memory record must mirror the on-disk bonus.
        let origin_dir_phys = DslDirPhys {
            dd_head_dataset_obj: origin_head,
            dd_parent_obj: root_dir,
            dd_child_dir_zapobj: origin_childmap,
            dd_props_zapobj: origin_props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_clones: clones,
            ..DslDirPhys::zeroed()
        };
        head.dd = origin_dir_phys;
        datasets.insert(origin_head, head);
        let mut snap = DslDataset::new(origin_snap, "$ORIGIN@$ORIGIN".to_string(), 0, txg, 3);
        snap.ds = DslDatasetPhys {
            ds_dir_obj: origin_dir,
            ds_next_snap_obj: origin_head,
            ds_next_clones_obj: next_clones, // the origin snap's NEXT_CLONES ZAP (D5)
            ds_num_children: 2,
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: snap_deadlist,
            ds_fsid_guid: 3,
            ds_guid: 3,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        snap.dd = origin_dir_phys; // the shared `$ORIGIN` dir (see above)
        datasets.insert(origin_snap, snap);

        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // — the sync's hole-filling sweep exempts them (see the field's
        // doc; O1).
        let mut origin_datasets = BTreeSet::new();
        origin_datasets.insert(origin_head);
        origin_datasets.insert(origin_snap);

        Ok(Self {
            sb,
            name: name.to_string(),
            root_dsobj: root_ds,
            origin_datasets,
            datasets,
            layout: DslLayout::New,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            guid_counter: 3,
            creation_clock: now,
            data_root_offs: BTreeMap::new(),
            mos_array_offs: Vec::new(),
            mos_ind_off: None,
            mos_root_off: None,
            mos_dirty: false,
            last_mos_root: None,
            dir_used_seed: Some((root_dir, mos_dir)),
            space_map_objs: alloc::vec![None; ms_count],
            log_sm_objs: Vec::new(),
            metaslab_array_obj: None,
            space_map_state: alloc::vec![None; ms_count],
            metaslab_array_body: None,
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
        })
    }

    /// Install the pool top's RAID-Z geometry for psize→asize reservation
    /// (see [`crate::dmu::space::DmuSuperblock::set_raidz_scale`]): call on
    /// an opened / imported pool **before** the first DMU allocation it makes
    /// (C `vdev_psize_to_asize` — the metaslab reservation scale), so the
    /// space maps account for parity overhead. `None` = identity.
    pub fn set_raidz_scale(&mut self, scale: Option<crate::vdev::raidz::RaidzScale>) {
        self.sb.set_raidz_scale(scale);
    }

    /// Open an existing pool (C `dsl_pool_open`): read the superblock, detect
    /// the on-disk layout (K2a Step 2 — the NEW C-importable dir-tree vs the
    /// OLD name-ZAP MVP), and reconstruct the dataset map from the durable
    /// state (the dir-tree walk for NEW, the name ZAP + block-0 headers for
    /// OLD). A crashed create / destroy is swept on the way in (C
    /// `dsl_destroy_inconsistent`).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no dataset is named `name` (the wrong
    ///   pool for this device);
    /// - [`Error::Corrupt`] — a bad superblock, dir / dataset bonus, or
    ///   dataset block;
    /// - the mapped ZIO error on a read failure.
    pub fn open(name: &str, arc: ArcCache, exec: DslExecutor, txg: Txg) -> OxideResult<Self> {
        Self::open_impl(name, arc, exec, txg, None)
    }

    /// Open a pool whose durable state is the **C on-disk model** (the A→B
    /// import, K9 Work Item C): there is no OxideFS superblock, so the MOS is
    /// reconstructed from the label's `ub_rootbp` (the C `objset_phys_t` root
    /// — [`c_root_superblock`]), and the C space allocator is seeded from the
    /// pool's space maps (K9 Work Item D / item 3). `vdev_size` bounds the
    /// geometry. `ashift_hint` / `ms_shift_hint` are the label config's
    /// top-vdev `ashift` / `metaslab_shift` (C persists its own
    /// `vd->vdev_ashift` / `vd->vdev_ms_shift` there) — **hints**, not
    /// decode re-derives them from the pool's own data: `ashift` from the
    /// space maps' `smp_alloc` ([`resolve_ashift`]); `ms_shift` is a
    /// deterministic function of the vdev size ([`metaslab_shift_for`]), so the
    /// label hint (the same value C stored) only breaks the absent case.
    /// `metaslab_array = None` (or `0`) means a fresh pool — the group is
    /// all-free and lazy (C `vdev_metaslab_create`), otherwise its
    /// `metaslab_array` object's entries name each metaslab's space-map
    /// object. `top_zap = None` (or `0`) means no C log-spacemap state is
    /// addressable — the pool's unflushed txg array and log ZAP are skipped
    /// (all-free deltas, the B→A / no-crash state); otherwise the label's
    /// top-node `com.delphix:vdev_zap_top` object is opened for the
    /// `ms_unflushed_phys_txgs` array and the C log space maps (the
    /// `com.delphix:log_spacemap` ZAP, named by the pool dir) are replayed
    /// onto the group (C `spa_ld_log_sm_cb`).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — the root is a hole (no C MOS on disk);
    /// - [`Error::Corrupt`] — a bad `objset_phys_t` / dnode array, or a C
    ///   log-spacemap invariant violation (an unflushed txg with no log);
    /// - the mapped ZIO error on a read / verify failure.
    pub fn open_from_c_root(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        root: BlkPtr,
        vdev_size: u64,
        ashift_hint: Option<u64>,
        ms_shift_hint: Option<u64>,
        metaslab_array: Option<u64>,
        top_zap: Option<u64>,
    ) -> OxideResult<Self> {
        Self::open_impl(
            name,
            arc,
            exec,
            txg,
            Some((
                root,
                vdev_size,
                ashift_hint,
                ms_shift_hint,
                metaslab_array.filter(|&a| a != 0),
                top_zap.filter(|&t| t != 0),
            )),
        )
    }

    /// [`Self::open`] with an optional A→B C-state fallback (`c_state` = the
    /// label's `ub_rootbp` + `vdev_size` + `ashift` hint + `metaslab_shift`
    /// hint + `metaslab_array` + `top_zap`): when the OxideFS superblock is
    /// absent / corrupt, the durable state is rebuilt from the C MOS root.
    fn open_impl(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        c_state: Option<(
            BlkPtr,
            u64,
            Option<u64>,
            Option<u64>,
            Option<u64>,
            Option<u64>,
        )>,
    ) -> OxideResult<Self> {
        if name.is_empty() {
            return Err(Error::InvalidArgument);
        }
        // The durable state: the OxideFS superblock, or (A→B) the C MOS root.
        // A C pool has no OxideFS superblock at `SUPERBLOCK_OFFSET` (its magic
        // check fails), so the legacy read falls through to the C path.
        let (mut sb, space_map_objs, metaslab_array_obj, log_sm_objs) =
            match read_superblock(&exec, txg) {
                Ok(sb) => (sb, Vec::new(), None, Vec::new()),
                Err(_) => {
                    let (root, vdev_size, ashift_hint, ms_shift_hint, metaslab_array, top_zap) =
                        c_state.ok_or(Error::PoolNotFound)?;
                    let r = c_root_superblock(
                        &arc,
                        &exec,
                        txg,
                        root,
                        vdev_size,
                        ashift_hint,
                        ms_shift_hint,
                        metaslab_array,
                        top_zap,
                    );
                    match r {
                        Ok(v) => v,
                        Err(e) => return Err(e),
                    }
                }
            };

        // Layout detection (K2a Step 2): the NEW C-importable layout names
        // `root_dataset` in the pool dir (MOS object 1); the OLD name-ZAP
        // layout (the K2 MVP) has no such key, so it falls through to the
        // name-map reconstruction.
        let is_new = {
            let io = ZapIo::new(txg, &arc, &exec);
            let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).map_err(|e| {
                crate::p07ab!("P07AB_OI Zap::open failed: {e:?}");
                e
            })?;
            let present = matches!(zap.lookup(b"root_dataset", &io), Ok(_));
            sb = zap.close();
            present
        };

        let (mut datasets, root_dsobj) = if is_new {
            open_new_layout(sb.clone(), &arc, &exec, txg, name).map_err(|e| {
                crate::p07ab!("P07AB_OI open_new_layout failed: {e:?}");
                e
            })?
        } else {
            open_old_layout(sb.clone(), &arc, &exec, txg, name).map_err(|e| {
                crate::p07ab!("P07AB_OI open_old_layout failed: {e:?}");
                e
            })?
        };
        let layout = if is_new {
            DslLayout::New
        } else {
            DslLayout::Old
        };

        // Derive each clone's origin name (C `dsl_dataset_origin_snapname`):
        // `dd_origin_obj` is the durable record, the name is derived from the
        // pool's name map at open — `origin_name` is not a wire field (see
        // [`DslDataset::origin_name`]), so it does not survive a reopen unless
        // resolved here.
        let obj_to_name: BTreeMap<u64, String> = datasets
            .iter()
            .map(|(obj, d)| (*obj, d.name.clone()))
            .collect();
        // The pool's `$ORIGIN` origin snap (C `dp_origin_snap`): a dataset whose
        // `dd_origin_obj` is this snap is NOT a clone (C `dsl_dir_is_clone`,
        // dsl_dir.c:994), so its `origin` property is empty (`-` in the
        // display). C sets `dd_origin_obj = dp->dp_origin_snap` on every
        // created dataset, so this must be suppressed or every row shows the
        // `$ORIGIN` snap. The root dir's `dd_origin_obj` names it.
        let origin_snap_obj = datasets
            .get(&root_dsobj)
            .map(|d| d.dd.dd_origin_obj)
            .unwrap_or(0);
        for ds in datasets.values_mut() {
            if ds.dd.dd_origin_obj != 0 && ds.dd.dd_origin_obj != origin_snap_obj {
                if let Some(name) = obj_to_name.get(&ds.dd.dd_origin_obj) {
                    ds.origin_name = name.clone();
                }
            }
        }

        let guid_counter = datasets.values().map(|d| d.ds.ds_guid).max().unwrap_or(1);
        let space_map_len = space_map_objs.len();
        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // — recovered from the durable records so the sync's hole-filling
        // sweep exempts them across a reopen too (O1): the root dir's
        // `dd_origin_obj` names the origin snap (C `dsl_dir_phys_t`), and
        // the head is the other dataset of the snap's `$ORIGIN` dir.
        let mut origin_datasets = BTreeSet::new();
        if layout == DslLayout::New {
            if let Some(root_ds) = datasets.get(&root_dsobj) {
                let snap_obj = root_ds.dd.dd_origin_obj;
                if snap_obj != 0 {
                    if let Some(snap_ds) = datasets.get(&snap_obj) {
                        origin_datasets.insert(snap_obj);
                        let origin_dir = snap_ds.ds.ds_dir_obj;
                        for (obj, ds) in &datasets {
                            if *obj != snap_obj && ds.ds.ds_dir_obj == origin_dir {
                                origin_datasets.insert(*obj);
                                break;
                            }
                        }
                    }
                }
            }
            // C-parity clone origins beyond the `$ORIGIN` pair: every record
            // carrying a live `ds_next_clones_obj` ZAP (C
            // `dsl_dataset_create_sync_dd` allocates it on the first clone,
            // dsl_dataset.c:1257-1264, and never frees it while the snapshot
            // lives — the `l3x` pool's `data@o` record, `next_clones = 395`,
            // among them). Such an origin uses the D5 protocol — the
            // `ds_num_children` counter plus the `ds_next_clones_obj` /
            // `dd_clones` ZAPs — not the O13 `dd_clones` count, so it must be
            // registered: the clone destroy (`destroy_clone_bookkeeping`),
            // the `snap_clone_count` gate, and the G6 `dd_clones` free all
            // dispatch on [`Self::clone_bookkeeping_is_d5`] (this set **or**
            // a `ds_num_children != 0` record — the latter half covers a C
            // snapshot that has never carried a clone, both ZAP ids still 0)
            // (C `dsl_destroy_head_sync_impl`, dsl_destroy.c:1049-1099 — a
            // clone whose origin took the O13 path instead left the origin's
            // count and both ZAP entries dangling, the
            // `l3x_clone_destroy.sh` failure signature).
            // The predicate here is the ZAP, not `ds_num_children`: an OX
            // head counts its snapshots in `ds_num_children` (see
            // [`Self::snapshot`]), which a count-based filter would
            // mis-register in this set (the set also feeds the O1
            // hole-filling exemption and the G6 free, where a head member is
            // significant).
            for (obj, d) in &datasets {
                if d.ds.ds_next_clones_obj != 0 {
                    origin_datasets.insert(*obj);
                }
            }
        }
        let mut pool = Self {
            sb,
            name: name.to_string(),
            root_dsobj,
            origin_datasets,
            datasets,
            layout,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            guid_counter,
            creation_clock: 0,
            data_root_offs: BTreeMap::new(),
            mos_array_offs: Vec::new(),
            mos_ind_off: None,
            mos_root_off: None,
            mos_dirty: false,
            last_mos_root: None,
            dir_used_seed: None,
            space_map_objs,
            log_sm_objs,
            metaslab_array_obj,
            space_map_state: alloc::vec![None; space_map_len],
            metaslab_array_body: None,
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
        };
        // K4: recover the recorded data-objset root offsets from the on-disk
        // `ds_bp`s (the in-memory `data_root_offs` was reset above) so a
        // re-wire at [`Self::sync`] reuses them in place. The MOS root's
        // offsets (`mos_root_off` / `mos_array_offs`) need the label's
        // `ub_rootbp`, which only the `Spa` layer holds — it calls
        // [`Self::restore_mos_offsets`] after this.
        if layout == DslLayout::New {
            for (dsobj, ds) in &pool.datasets {
                let bp = BlkPtr::from_raw(ds.ds.ds_bp);
                if !bp.is_hole() {
                    pool.data_root_offs.insert(*dsobj, bp.blk_dva[0].offset);
                }
            }
        }
        // B1 (99.08 P1.1): the pool's shared `empty_bpobj` + the
        // `features_for_write` ZAP (the `EMPTY_BPOBJ` refcount). C's
        // `dsl_pool_open` loads `dp_empty_bpobj` from the pool dir (MOS obj 1)
        // key `empty_bpobj` (bpobj.c, dmu.h:408); the refcount lives in the
        // `features_for_write` ZAP keyed by the `com.delphix:empty_bpobj` GUID
        // (zfeature.c). A B→A pool that created private per-dataset seeds has
        // no `empty_bpobj` key → `None` (the no-decrement path).
        // B5 (99.08 P1.5): the `head_errlog` top ZAPs (C `spa_errlog_init`'s
        // pool dir keys `errlog_scrub` / `errlog_last`) — absent on a B→A
        // pool (OX create writes no errlogs; C creates its own lazily).
        if layout == DslLayout::New {
            if let Ok((empty, fw, scrub, last)) = pool.with_zap(txg, NAME_ZAP_OBJ, |zap, io| {
                let empty = zap.lookup(b"empty_bpobj", io).unwrap_or(0);
                let fw = zap.lookup(b"features_for_write", io).unwrap_or(0);
                let scrub = zap.lookup(b"errlog_scrub", io).unwrap_or(0);
                let last = zap.lookup(b"errlog_last", io).unwrap_or(0);
                Ok((empty, fw, scrub, last))
            }) {
                if empty != 0 {
                    pool.empty_bpobj = Some(empty);
                }
                if fw != 0 {
                    pool.features_write_obj = Some(fw);
                }
                if scrub != 0 {
                    pool.errlog_scrub = Some(scrub);
                }
                if last != 0 {
                    pool.errlog_last = Some(last);
                }
            }
        }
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

    /// Whether the pool carries the NEW C-importable dir-tree layout (the
    /// OLD layout's mountpoint storage is OX-internal — `zfs list`'s
    /// mountpoint cell renders it with the legacy name-based rules — and it
    /// is not readable by C).
    pub fn layout_is_new(&self) -> bool {
        self.layout == DslLayout::New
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

    /// K5 §8 — the head `name` plus every nested descendant **filesystem** in
    /// name order (C `zfs_iter_filesystems_v2`): the shared prerequisite for
    /// the recursive verbs (`hold -r` / `release -r` / `snapshot -r` /
    /// `holds -r`). Snapshots (`…@tag`) are excluded — only writable
    /// filesystems / clones are iterated.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed `name`, or a `name` that is
    ///   itself a snapshot;
    /// - [`Error::DatasetNotFound`] — the head does not exist (C `lzc_exists`
    ///   on the head).
    pub fn descendants_of(&self, name: &str) -> OxideResult<Vec<String>> {
        let head = self.resolve_name(name)?;
        if head.contains('@') {
            return Err(Error::InvalidArgument);
        }
        if !self.datasets.values().any(|d| d.name == head) {
            return Err(Error::DatasetNotFound);
        }
        let mut children: Vec<String> = self
            .datasets
            .values()
            .filter(|d| d.name.len() > head.len())
            .filter(|d| d.name.as_bytes().starts_with(head.as_bytes()))
            .filter(|d| d.name.as_bytes()[head.len()] == b'/')
            .filter(|d| !d.name.contains('@'))
            .map(|d| d.name.clone())
            .collect();
        children.sort();
        children.insert(0, head);
        Ok(children)
    }

    /// The dataset by full name (C `dsl_dataset_name_search`): the plain
    /// name scan first (a snapshot is a `datasets` entry named
    /// `pool/head@tag`, so the scan already finds it), then the `head@tag`
    /// fallback through the head's snap-name map (C
    /// `dsl_dataset_name_search`'s `dsl_dataset_snap_lookup` path) for a
    /// name whose snapshot entry is missing from the map.
    #[must_use]
    pub fn dataset_by_name(&self, name: &str) -> Option<&DslDataset> {
        if let Some(ds) = self.datasets.values().find(|d| d.name == name) {
            return Some(ds);
        }
        // `head@tag` fallback: `name` is `.../head@tag`, and the head is in
        // the map (with its snapshot record) under its own dsobj.
        let (head_name, tag) = name.rsplit_once('@')?;
        let head = self.datasets.values().find(|d| d.name == head_name)?;
        let snap_obj = head.snap_lookup(tag)?;
        self.datasets.get(&snap_obj)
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

    // -- the pool's feature statistics (C `spa_feature_stats_from_disk`) ---

    /// The pool's `feature_stats` (C `spa_feature_stats_from_disk`, `spa.c`):
    /// the **union** of the MOS pool dir's `features_for_read` and
    /// `features_for_write` ZAPs — `feature GUID -> refcount (u64)`.
    ///
    /// The `zpool status` `FEAT_DISABLED` gate (libzfs `zpool_status_reason`)
    /// consumes this key; a healthy pool carries all module-supported
    /// features, so the block is suppressed. C's own invariant (`zfeature.c`)
    /// — every enabled feature appears in exactly one of the two ZAPs — means
    /// the union has no key collisions.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the pool dir or a feature ZAP is missing;
    /// - [`Error::Corrupt`] — a feature ZAP is not a valid table.
    pub fn feature_stats(&self, txg: Txg) -> OxideResult<Nvlist> {
        let io = ZapIo::new(txg, self.arc(), self.exec());
        // The pool dir (MOS object 1; C `DMU_POOL_DIRECTORY_OBJECT`) holds
        // the two feature ZAP's object ids (C `spa_feat_for_read_obj` /
        // `_write_obj`).
        let mut dir = Zap::open(self.sb().clone(), MOS_OBJSET_ID, 1, &io)?;
        let for_read = dir.lookup(b"features_for_read", &io)?;
        let for_write = dir.lookup(b"features_for_write", &io)?;
        dir.close();

        let mut features = Nvlist::new();
        for zap_obj in [for_read, for_write] {
            let mut zap = Zap::open(self.sb().clone(), MOS_OBJSET_ID, zap_obj, &io)?;
            let mut cursor = zap.cursor_init(&io)?;
            while let Some(attr) = cursor.next() {
                let guid = String::from_utf8_lossy(&attr.name).into_owned();
                features.set_u64(&guid, attr.value);
            }
            zap.close();
        }
        Ok(features)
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
    /// `objset_phys_t`). The root (and its dnode-array / interior blocks) are
    /// written **LZ4-compressed** (C `os_compress = ON` → LZ4,
    /// `dmu_objset.c:648`, the MOS-branch-only assignment) and stored at the
    /// C-exact stored size (Fletcher4 over the stored bytes) — so the raw
    /// bytes at the root are a decodable LZ4 block that expands to an
    /// `objset_phys_t` (C reads it back through the ARC decompress path).
    /// Dataset data blocks stay `ZIO_COMPRESS_OFF` (C leaves a dataset at the
    /// pool default, which is `off`).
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
        // Seed the dir used-space bonuses with the pool's allocated space
        // (C `dp_mos_used_delta`) **before** the records are packed — the
        // seed rewrites the raw dnode records in place, and this pack carries
        // them into the C-visible array. Runs only for a B→A pool (the known
        // dir obj ids); the last pack of the create sequence sees the final
        // `used_space()`, so the durable bonus equals the pool's used space.
        if self.dir_used_seed.is_some() {
            self.seed_dir_used_space(txg)?;
        }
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

        // The RAW records (standalone staging / COW fresh-homes) packed this
        // pass, so we can free their working-copy allocations and converge the
        // registry to the array slots. In C the MOS dnode *lives* in the
        // array (no standalone staging), so a working copy is redundant once
        // packed: `dnode_sync_free` zeroes the in-array slot and the array is
        // the durable truth. Freeing the working copy here (not at
        // `free_object`) is what makes a create→write→free→destroy cycle
        // return the allocator to its pre-create baseline (K9 G3.2) — a
        // COW fresh-home (A→B) or a standalone (B→A) left in the registry
        // after its record is packed would otherwise leak one unit each.
        let mut raw_free: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        let mut raw_converge: Vec<(u64, usize, u64)> = Vec::new(); // (objid, block_idx, slot)

        // The dnode-array data-block size (the C meta-dnode's `dn_datablkszsec`
        // == 32 → 16 KiB; 32 dnode slots per block).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB
        let slots_per_block = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
                                                                       // Object 0 is in the `objset_phys_t`; the array still reserves its slot,
                                                                       // so objects 0..=max_objid need `ceil((max_objid+1)/32)` blocks.
        let n_blocks = (max_objid + 1).div_ceil(slots_per_block).max(1);

        // 1) The level-0 dnode-array block(s), child-before-parent. Each
        //    block packs the dnode records whose object id falls in its
        //    slot range. Offsets are reused across re-assemblies (K4):
        //    a re-pack at sync rewrites the same blocks, so a stale
        //    label's `ub_rootbp` stays valid and the cursor does not
        //    advance.
        let mut level0: Vec<BlkPtr> = Vec::with_capacity(n_blocks as usize);
        for i in 0..n_blocks {
            let mut block = vec![0u8; DNODE_ARRAY_BLK as usize];
            for (objid, offset) in &objects {
                let slot = *objid as usize;
                if (slot / slots_per_block as usize) as u64 == i {
                    let rec =
                        self.read_record_for_pack(MOS_OBJSET_ID, *objid, *offset, i as u64, txg)?;
                    let within = (slot % slots_per_block as usize) * DNODE_MIN_SIZE;
                    block[within..within + DNODE_MIN_SIZE].copy_from_slice(&rec);
                    // A RAW record (not yet a C-view) was just copied into the
                    // array: the array slot now owns the bytes, so remember the
                    // working copy for freeing + the slot for convergence below.
                    // C-view records (already in an array) are re-packed in
                    // place and must not be freed (the array block is their
                    // owner). COW'd working copies (`cow_homes` — the
                    // data-objset record-sync branch) are kept too: their
                    // fresh raw home is the registry's authoritative location
                    // and [`Objset::free_object`] returns it on object free —
                    // converging them would move the registry onto the shared
                    // array slot (a free would then miss its 512-byte charge
                    // or double-free the slot).
                    if !self.sb.c_views.contains_key(&(MOS_OBJSET_ID, *objid))
                        && !self.sb.cow_homes.contains(&(MOS_OBJSET_ID, *objid))
                    {
                        raw_free.insert(*offset);
                        raw_converge.push((
                            *objid,
                            i as usize,
                            (slot % slots_per_block as usize) as u64,
                        ));
                    }
                }
            }
            // C compresses the block **before** allocating its reservation
            // (`zio_write_compress`), so the reservation — and the DVA `asize` —
            // is the *stored* size (the alloc-unit-rounded compressed size),
            // not the logical block size; a block that does not reach the 12.5%
            // savings is stored uncompressed at its full size. Reserve (or
            // reuse) a block at exactly that stored size.
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            let prev = self.mos_array_offs.get(i as usize).copied();
            let res = match prev {
                // The reservation already holds the stored block: rewrite in
                // place (K4 — a stale label's `ub_rootbp` stays valid and the
                // cursor does not advance).
                Some(m) if m.asize >= stored => m,
                // The data re-sized the stored block: give the old reservation
                // back (only OX-owned ones are freeable — a C-owned reservation
                // lives in C's space map, freeing it would double-allocate) and
                // reserve a fresh one at the new stored size.
                Some(m) => {
                    if m.ours {
                        self.sb.free_block_replicas(&m.offs, m.asize);
                    }
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
                None => {
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
            };
            if (i as usize) < self.mos_array_offs.len() {
                self.mos_array_offs[i as usize] = res;
            } else {
                self.mos_array_offs.push(res);
            }
            // The leaf's `fill` is the number of live dnodes packed into it
            // (C `dbuf_write_ready` counts each `dn_type != OT_NONE` slot).
            // Object 0 (the meta-dnode) is never packed — it lives in the
            // `objset_phys_t` — and is not in the registry's `objects` map, so
            // the packed count is the live MOS-object count. `zdb` asserts the
            // root `fill` equals the walked object count (see below).
            let leaf_fill = objects
                .iter()
                .filter(|(objid, _)| (*objid as usize) / slots_per_block as usize == i as usize)
                .count() as u64;
            let mut lbp = self.write_mos_block(
                DNODE_ARRAY_BLK,
                res.offs,
                ot::DNODE,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, i),
                &block,
                txg,
            )?;
            lbp.fill = leaf_fill;
            level0.push(lbp);
        }
        // The array shrank (a dataset's max id was destroyed): give the
        // surplus blocks back to the allocator (each at the stored size it was
        // reserved at — only OX-owned ones are freeable; a C-owned reservation
        // stays in C's space map).
        let excess = self.mos_array_offs.len().saturating_sub(n_blocks as usize);
        if excess > 0 {
            for m in self.mos_array_offs.split_off(n_blocks as usize) {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize);
                }
            }
        }

        // Converge the RAW records to the array slots (the registry now names
        // the durable slot, and `c_views` names it for the ARC), then free the
        // working copies. Convergence first: a later write to the record takes
        // the COW branch (fresh home) instead of a raw write into a freed
        // offset. Freeing after convergence cannot double-free — the array
        // block (the slot's owner) is a distinct allocation.
        for (objid, block_idx, slot) in raw_converge {
            let bp = level0[block_idx];
            let base = bp.blk_dva[0].offset;
            self.sb
                .objset_mut(MOS_OBJSET_ID)
                .expect("MOS objset present")
                .objects
                .insert(objid, base + slot * DNODE_MIN_SIZE as u64);
            self.sb.c_views.insert((MOS_OBJSET_ID, objid), (bp, slot));
        }
        // Zero each raw working copy BEFORE returning it to the allocator
        // (C `dnode_sync_free`'s `memset(dn_phys, 0)`): a stale non-zero
        // `dn_type` left in a re-hand-out slot skips C's `dnode_sync`
        // first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
        // equal-level `dnode_increase_indirection` oops (NOTES §8.4).
        // A never-live Zbookmark keeps the zero-write out of any real
        // object's ARC buffer.
        let zero_zb = Zbookmark::from_parts(MOS_OBJSET_ID, u64::MAX, 0, 0);
        for off in raw_free {
            // A working copy at offset 0 is object 1's pre-convergence raw
            // record (the C-space group allocates from asize 0 up, so the
            // first dnode record lands there). It is a real allocation that
            // must be returned to the allocator, but the zero write is
            // skipped: a C-model pool must not write C-managed front space,
            // and the stale record bytes are inert (the registry converged
            // to the array slot, and any re-hand-out of the unit is written
            // before use).
            if off != 0 {
                self.write_plain_block(
                    DNODE_BYTES,
                    [off, 0, 0],
                    ot::DNODE,
                    0,
                    zero_zb,
                    &[0u8; DNODE_BYTES as usize],
                    txg,
                )?;
            }
            self.sb.free_block(off, DNODE_BYTES);
        }

        // 2) The meta-dnode (object 0): type 10, interior shift 17, 16 KiB data.
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.dn_indblkshift = 17; // 128 KiB interior blocks (C `DN_MAX_INDBLKSHIFT`)
        meta.set_dblksz(DNODE_ARRAY_BLK); // 16 KiB data blocks
        meta.dn_maxblkid = n_blocks - 1;
        meta.dn_used = used;

        if n_blocks as usize <= DN_MAX_NBLKPTR {
            // One level: the dnode tail carries the level-0 blkptrs directly
            // (≤ `DN_MAX_NBLKPTR` == 3, matching C's `dn_blkptr[3]`).
            meta.dn_nlevels = 1;
            meta.dn_nblkptr = n_blocks as u8;
            for (i, bp) in level0.iter().enumerate() {
                meta.set_blkptr(i, *bp);
            }
            // Demoted past two levels: the interior block is surplus (give it
            // back at its stored size — only OX-owned ones are freeable).
            if let Some(m) = self.mos_ind_off.take() {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize);
                }
            }
        } else {
            // Two levels: one interior block holds the level-0 blkptrs (the C
            // `dn_nlevels == 2` case once the array outgrows the tail).
            const IND_BLK: u64 = 1 << 17; // 128 KiB
            let mut ind = vec![0u8; IND_BLK as usize];
            for (i, bp) in level0.iter().enumerate() {
                let raw = blkptr_raw_to_bytes(&bp.to_raw());
                let off = i * mem::size_of::<BlkPtrRaw>();
                ind[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
            }
            // C compresses the interior before reserving it too
            // (`zio_write_compress`): reserve/reuse at the stored size.
            let stored = lz4_stored_size(&ind).unwrap_or(ind.len()) as u64;
            let prev = self.mos_ind_off.take();
            let res = match prev {
                Some(m) if m.asize >= stored => m,
                Some(m) => {
                    if m.ours {
                        self.sb.free_block_replicas(&m.offs, m.asize);
                    }
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
                None => {
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
            };
            self.mos_ind_off = Some(res);
            let mut ind_bp = self.write_mos_block(
                IND_BLK,
                res.offs,
                ot::DNODE,
                1,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, 0),
                &ind,
                txg,
            )?;
            // The interior's `fill` is the sum of its children's fills (C
            // `dbuf_write_ready`): the level-0 live-dnode total it points at.
            ind_bp.fill = level0.iter().map(|b| b.fill).sum::<u64>();
            meta.dn_nlevels = 2;
            meta.dn_nblkptr = 1;
            meta.set_blkptr(0, ind_bp);
        }

        // 3) The `objset_phys_t` (the root): the meta-dnode first, the rest
        //    zero. The reservation is reused across re-assemblies (K4, see the
        //    dnode-array reuse above) so the `ub_rootbp` a stale label carries
        //    stays valid.
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        os_phys.os_type = 1; // DMU_OST_META — the MOS is a meta objset (not a dataset)
        let os_bytes = os_phys.to_bytes();
        // C compresses the root before reserving it too (`zio_write_compress`):
        // reserve/reuse at the stored size.
        let stored = lz4_stored_size(&os_bytes).unwrap_or(os_bytes.len()) as u64;
        let prev = self.mos_root_off.take();
        let res = match prev {
            Some(m) if m.asize >= stored => m,
            Some(m) => {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize);
                }
                let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                MosBlock {
                    offs,
                    asize: stored,
                    ours: true,
                }
            }
            None => {
                let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                MosBlock {
                    offs,
                    asize: stored,
                    ours: true,
                }
            }
        };
        self.mos_root_off = Some(res);
        // The root's `fill` is the sum of the meta-dnode's immediate
        // children's fills (C `dmu_objset_write_ready`): the level-0
        // leaf-fill total for a level-1 meta dnode, or the (equal) interior
        // total above for a level-2 one — i.e. the pool's live MOS object
        // count. `zdb` asserts this equals the walked object count.
        let root_fill: u64 = level0.iter().map(|b| b.fill).sum();
        let mut root_bp = self.write_mos_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            res.offs,
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_bytes,
            txg,
        )?;
        root_bp.fill = root_fill;

        // The sync path's `ub_rootbp` refresh reads this (K4).
        self.last_mos_root = Some(root_bp);
        self.mos_dirty = false;
        Ok(root_bp)
    }

    /// Seed the root dir's and $MOS dir's used-space bonuses to the pool's
    /// allocated space — the C `dp_mos_used_delta` a healthy pool carries
    /// after `dsl_pool_sync`. A fresh pool writes `dd_used_bytes` = 0, and C's
    /// `dsl_dir_diduse_space_impl` (dsl_dir.c:1556) applies *signed* deltas to
    /// it with `ASSERT(used >= 0 || ddp->dd_used_bytes >= -used)` — stripped in
    /// release, so the first negative delta underflows the 0-seed into
    /// `0xFFFF…F` (`used=16.0E` / `available=0B`). Seeding to the real used
    /// space removes the underflow and makes `available = size - used` sane.
    /// Each dir's `dd_used_breakdown` is a single class carrying the whole
    /// `used` (so it sums to `dd_used_bytes`, C's `ZFS_DEBUG` assert): the
    /// root dir's class is `DD_USED_CHILD` (the $MOS child) and the $MOS dir's
    /// is `DD_USED_HEAD` (its own footprint) — the healthy-C-pool pattern
    /// (`zdb -dddd`: root dir `used` = head REFER + $MOS child; $MOS dir
    /// `used` = its footprint).
    fn seed_dir_used_space(&mut self, txg: Txg) -> OxideResult<()> {
        let (root_dir, mos_dir) = self.dir_used_seed.expect("dir seed is set");
        let used = self.used_space();
        if used != 0 {
            self.seed_dir_bonus(root_dir, DD_USED_CHILD, used, txg)?;
            self.seed_dir_bonus(mos_dir, DD_USED_HEAD, used, txg)?;
        }
        // Keep the in-memory mirror coherent (C `dp_map`) so `prop_used()` and
        // the final-pack re-read agree with the durable bonus.
        if let Some(ds) = self.datasets.get_mut(&self.root_dsobj) {
            ds.dd.dd_used_bytes = used;
            ds.dd.dd_compressed_bytes = used;
            ds.dd.dd_uncompressed_bytes = used;
            ds.dd.dd_flags |= DD_FLAG_USED_BREAKDOWN;
            ds.dd.dd_used_breakdown[DD_USED_CHILD] = used;
        }
        Ok(())
    }

    /// Set one dir record's used-space bonus fields to `used` (the
    /// `breakdown_idx` class carrying the whole `used` so the breakdown sums
    /// to `dd_used_bytes`), preserving the record's other fields (the head /
    /// parent / child-map / props wiring from [`Self::create_with_config`]).
    /// The dnode record is rewritten in place (no new space is allocated and
    /// the value is not invalidated), and the next [`Self::assemble_mos_root`]
    /// pack carries it into the C-visible dnode array. A **C-view** record
    /// (a slot in the packed array block) is rewritten through the ARC (the
    /// [`Self::wire_dataset_bp`] pattern): a raw write there would bypass the
    /// ARC cache, and the pack's `read_record_for_pack` would then re-pack
    /// the stale cached block, clobbering the seeded bonus.
    fn seed_dir_bonus(
        &mut self,
        dir_obj: u64,
        breakdown_idx: usize,
        used: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let offset = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .get(&dir_obj)
            .copied()
            .ok_or(Error::Corrupt)?;
        // The record's array-block index (32 dnodes per 16 KiB block) for
        // the C-view ARC keying (`(MOS, 0, 0, block-index)`).
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        let record = self.read_record_for_pack(
            MOS_OBJSET_ID,
            dir_obj,
            offset,
            dir_obj / SLOTS_PER_BLOCK,
            txg,
        )?;
        let mut dn = DnodePhys::from_bytes(&record);
        let bonuslen = dn.dn_bonuslen as usize;
        // The dir record's bonus must hold exactly one `DslDirPhys` (seeded
        // with `dn_bonuslen == DSL_DIR_PHYS_SIZE`). A corrupt `dn_bonuslen`
        // (a bit-flip, a torn dnode write) would otherwise make the
        // `&dn.bonus()[..bonuslen]` slice or the `copy_from_slice` below panic
        // (an out-of-bounds read or a length-mismatched write) — a kernel oops
        // on a storage path. Reject the record as corrupt instead.
        if bonuslen != DSL_DIR_PHYS_SIZE {
            return Err(Error::Corrupt);
        }
        let mut dd = DslDirPhys::from_bytes(&dn.bonus()[..bonuslen]);
        dd.dd_used_bytes = used;
        dd.dd_compressed_bytes = used;
        dd.dd_uncompressed_bytes = used;
        dd.dd_flags |= DD_FLAG_USED_BREAKDOWN;
        dd.dd_used_breakdown[breakdown_idx] = used;
        dn.bonus_mut()[..bonuslen].copy_from_slice(&dd.to_bytes());
        if let Some((bp_arr, slot)) = self.sb.c_views.get(&(MOS_OBJSET_ID, dir_obj)).copied() {
            // In-place slot rewrite through the ARC (see above): the cache
            // entry is refreshed in place, and `c_views` keeps the final
            // blkptr (fresh checksum), so the pack reads the seeded record.
            // The in-place write is legal while the block's stored (LZ4) size
            // fits the reservation's charged units (C compresses before
            // allocating — a grown write within the reserved units is what C
            // re-writes in place); only a write past the units itself would
            // spill into adjacent live space, and then the record COWs to a
            // fresh raw home (the pack carries it with its size-safe
            // reserve/reuse).
            let zb = Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, dir_obj / SLOTS_PER_BLOCK);
            let mut block = self
                .arc
                .read(zb, &bp_arr, txg, &self.exec)
                .map_err(zio_err)?;
            let off = (slot as usize) * DNODE_MIN_SIZE;
            block.splice(off..off + DNODE_MIN_SIZE, dn.to_bytes().iter().copied());
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            if stored > self.sb.reserved_bytes(bp_arr.blk_dva[0].asize) {
                self.sb
                    .cow_c_view(MOS_OBJSET_ID, dir_obj, &dn.to_bytes(), txg, &self.exec)?;
            } else {
                let final_bp = self
                    .arc
                    .write(zb, &bp_arr, &block, txg, &self.exec)
                    .map_err(zio_err)?;
                self.sb
                    .refresh_c_view_block(MOS_OBJSET_ID, dir_obj / SLOTS_PER_BLOCK, final_bp);
            }
        } else {
            self.write_dnode_record(offset, &dn.to_bytes(), txg)?;
        }
        Ok(())
    }

    /// Allocate + write the root dataset's data objset — the **golden ZPL
    /// tree** (C `dmu_objset_create_impl_dnstats` fresh-dataset shape, taken
    /// byte-for-byte from a C-created pool and re-pointed at this pool's
    /// fresh allocations, [`super::zpl_fixture`]) — returning its root [`BlkPtr`].
    /// A fresh pool has a second, per-dataset objset (not just the MOS):
    /// an `objset_phys_t` with `os_type == 2` (DMU_OST_ZFS) and the 6-level
    /// meta-dnode tree holding the ZPL skeleton objects (obj 1 master node,
    /// objs 32..36 SA / unlinked / root-znode). Without the full tree a C
    /// `zfs list` / `zfs mount` reads the empty-meta objset and fails (the
    /// Defect #3 gate: the B→A `zfs mount` / I-O matrix).
    ///
    /// The blocks are written **plain** (`comp == 0`) — the C-legal form of
    /// a `compression=off` pool — with C's `fill` / `type` / `level` fields
    /// carried verbatim; the ARC path recomputes the fletcher4 digests over
    /// the (re-pointed) bytes. Crash-consistent order: the four bodies,
    /// then the two leaves, then the level blocks bottom-up (L1→L5), and
    /// the objset root **last** (referencing them all) at the recorded
    /// offset (K4), so a later re-assembly rewrites the root in place.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the ZPL tree;
    /// - the mapped ZIO error on a write failure.
    pub fn assemble_data_objset_root(&mut self, txg: Txg) -> OxideResult<BlkPtr> {
        let os_off = self.sb.alloc_block(OBJSET_PHYS_SIZE_V3 as u64)?;
        self.data_root_offs.insert(self.root_dsobj, os_off);
        self.write_data_objset_root_at(self.root_dsobj, os_off, txg)
    }

    /// Assemble `dsobj`'s data objset (the [`super::zpl_fixture`] golden ZPL tree)
    /// at `offset`, returning the root [`BlkPtr`] (an `ot::OBJSET` level-0
    /// block, `fill == 6` — C's value for this tree).
    fn write_data_objset_root_at(
        &mut self,
        dsobj: u64,
        offset: u64,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        use super::zpl_fixture as z;

        // The four body blocks (no bps inside — written as-is).
        let b1 = self.zpl_block(dsobj, 1, z::OBJ1, ot::MASTER_NODE, 0, z::BODY_FILL, txg)?;
        let b35 = self.zpl_block(
            dsobj,
            2,
            z::OBJ35,
            ot::SA_ATTR_REGISTRATION,
            0,
            z::BODY_FILL,
            txg,
        )?;
        let b36a = self.zpl_block(
            dsobj,
            3,
            z::OBJ36_0,
            ot::SA_ATTR_LAYOUTS,
            0,
            z::BODY_FILL,
            txg,
        )?;
        let b36b = self.zpl_block(
            dsobj,
            4,
            z::OBJ36_1,
            ot::SA_ATTR_LAYOUTS,
            0,
            z::BODY_FILL,
            txg,
        )?;

        // The two leaves (re-point their dnode slot bps; the embedded
        // payloads of objs 32/33/34 travel verbatim in the leaf bytes).
        let mut l0a = z::L0A.to_vec();
        zpl_patch_bp(&mut l0a, z::L0A_OBJ1_SLOT0, &b1);
        let bl0a = self.zpl_block(dsobj, 5, &l0a, ot::DNODE, 0, z::L0A_FILL, txg)?;

        let mut l0b = z::L0B.to_vec();
        zpl_patch_bp(&mut l0b, z::L0B_OBJ35_SLOT0, &b35);
        zpl_patch_bp(&mut l0b, z::L0B_OBJ36_SLOT0, &b36a);
        zpl_patch_bp(&mut l0b, z::L0B_OBJ36_SLOT1, &b36b);
        let bl0b = self.zpl_block(dsobj, 6, &l0b, ot::DNODE, 0, z::L0B_FILL, txg)?;

        // The level blocks bottom-up (re-point slot 0 / slots 0-1).
        let mut l1 = z::L1.to_vec();
        zpl_patch_bp(&mut l1, 0, &bl0a);
        zpl_patch_bp(&mut l1, BP_SIZE, &bl0b);
        let bl1 = self.zpl_block(dsobj, 7, &l1, ot::DNODE, 1, z::LEVEL_FILL, txg)?;

        let mut l2 = z::L2.to_vec();
        zpl_patch_bp(&mut l2, 0, &bl1);
        let bl2 = self.zpl_block(dsobj, 8, &l2, ot::DNODE, 2, z::LEVEL_FILL, txg)?;

        let mut l3 = z::L3.to_vec();
        zpl_patch_bp(&mut l3, 0, &bl2);
        let bl3 = self.zpl_block(dsobj, 9, &l3, ot::DNODE, 3, z::LEVEL_FILL, txg)?;

        let mut l4 = z::L4.to_vec();
        zpl_patch_bp(&mut l4, 0, &bl3);
        let bl4 = self.zpl_block(dsobj, 10, &l4, ot::DNODE, 4, z::LEVEL_FILL, txg)?;

        let mut l5 = z::L5.to_vec();
        zpl_patch_bp(&mut l5, 0, &bl4);
        let bl5 = self.zpl_block(dsobj, 11, &l5, ot::DNODE, 5, z::LEVEL_FILL, txg)?;

        // The objset root last (at the recorded offset — in place on
        // re-assembly): re-point the meta-dnode's slot 0 at L5.
        let mut root = z::ROOT.to_vec();
        zpl_patch_bp(&mut root, z::ROOT_META_SLOT0, &bl5);
        let zb = Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0);
        let mut bp = self.write_plain_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            [offset, 0, 0],
            ot::OBJSET,
            0,
            zb,
            &root,
            txg,
        )?;
        bp.fill = z::ROOT_FILL;
        Ok(bp)
    }

    /// Allocate + write one plain (uncompressed, fletcher4) block of the
    /// golden ZPL tree, returning the block pointer that references it
    /// (C's `fill` carried verbatim; the ARC path fills the digest).
    fn zpl_block(
        &mut self,
        dsobj: u64,
        slot: u64,
        data: &[u8],
        type_: u8,
        level: u8,
        fill: u64,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        let off = self.sb.alloc_block(data.len() as u64)?;
        // The data objset's id is the dataset's dnode id in the MOS (C
        // `dp_map` key) — the ARC key space of its blocks (unique per
        // (dataset, slot)).
        let zb = Zbookmark::from_parts(dsobj, slot, 0, 0);
        let mut bp =
            self.write_plain_block(data.len() as u64, [off, 0, 0], type_, level, zb, data, txg)?;
        bp.fill = fill;
        Ok(bp)
    }

    /// Allocate (or reuse the recorded offset of) `dsobj`'s data-objset
    /// root and point `ds.ds_bp` at it (K4): a C-visible child dataset
    /// must carry a real `ds_bp` — a C `zfs list` aborts on the zero one a
    /// freshly created [`Self::create_dataset_new`] leaves behind. The
    /// commit order is the crash-consistent one: the objset root block,
    /// then the dataset dnode record referencing it, then (at sync) the MOS
    /// dnode array that packs that record.
    ///
    /// The pool's `$ORIGIN` origin datasets are **refused** (O1): C's own
    /// pools carry them with a HOLE `ds_bp` (empty datasets), and wiring
    /// them makes a C `zfs create` COW the origin's chain and oops in
    /// `dbuf_write` (`module/zfs/dbuf.c:5411`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `dsobj` is one of the pool's `$ORIGIN`
    ///   origin datasets (its `ds_bp` must stay a HOLE);
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the root;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_dataset_data_root(&mut self, dsobj: u64, txg: Txg) -> OxideResult<BlkPtr> {
        if self.origin_datasets.contains(&dsobj) {
            return Err(Error::InvalidArgument);
        }
        let off = match self.data_root_offs.get(&dsobj).copied() {
            Some(o) => o,
            None => {
                let o = self.sb.alloc_block(OBJSET_PHYS_SIZE_V3 as u64)?;
                self.data_root_offs.insert(dsobj, o);
                o
            }
        };
        let bp = self.write_data_objset_root_at(dsobj, off, txg)?;
        self.wire_dataset_bp(dsobj, txg, bp)?;
        Ok(bp)
    }

    /// Point the root dataset's (obj 15) `ds_bp` at the data-objset root `bp`
    /// (C `dsl_dataset_create_sync_dd`'s `ds->ds_bp`) — the root's case of
    /// [`Self::wire_dataset_bp`]. Call **before** [`Self::assemble_mos_root`]
    /// so the patched bonus is the one packed into the MOS dnode array C
    /// reads.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the root dataset's dnode record is missing;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_root_dataset_bp(&mut self, txg: Txg, bp: BlkPtr) -> OxideResult<()> {
        self.wire_dataset_bp(self.root_dsobj, txg, bp)
    }

    /// Point `dsobj`'s `ds_bp` at the data-objset root `bp` (C
    /// `dsl_dataset_create_sync_dd`'s `ds->ds_bp`) by rewriting the
    /// dataset's dnode-record bonus on the vdev — so a C `zpool import` +
    /// `dmu_objset_hold(…)`` finds the per-dataset objset instead of a zero
    /// one. Call **before** [`Self::assemble_mos_root`] so the patched
    /// record is the one packed into the MOS dnode array C reads.
    ///
    /// A **C-view** record (an A→B imported pool — the record is a slot in
    /// the packed, possibly LZ4-compressed MOS dnode array) is rewritten
    /// **in place** through the ARC (G3.2): the array block is read
    /// (decompress + verify), the 512-byte slot is patched, and the whole
    /// block is written back under the same blkptr — while the block's
    /// stored (LZ4) size still fits the reservation's charged units (C
    /// compresses before allocating, so a C-owned reservation is sized for
    /// the then-stored size; the reservation occupies whole allocation
    /// units, so a grown write within those units is legal — C re-writes in
    /// place exactly there). No allocation happens in that common case, so a
    /// sync pass cannot oscillate (a COW-to-fresh would allocate after the
    /// space-map pass, changing the map's encoding every pass), and the slot
    /// is already where the next [`Self::assemble_mos_root`] packs from.
    /// `c_views` keeps the same slot with the **final** blkptr (fresh
    /// checksum), so a later cache-miss read verifies. A raw record is
    /// written in place at its registry offset. Either way the pool
    /// superblock state changed, hence `mos_dirty`.
    ///
    /// Only when the stored size outgrows **the reserved units themselves**
    /// would the write spill into adjacent live space (clobbering a
    /// separately allocated record); in that case the rewrite COWs the
    /// record to a fresh raw home (one allocation, kept by the re-pack's
    /// converge+free — `cow_homes`), and the re-pack carries it into the
    /// array with its size-safe reserve/reuse growth path.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the dataset's dnode record is missing;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_dataset_bp(&mut self, dsobj: u64, txg: Txg, bp: BlkPtr) -> OxideResult<()> {
        let ds_offset = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .get(&dsobj)
            .copied()
            .ok_or(Error::Corrupt)?;
        // The record's array-block index (32 dnodes per 16 KiB block) for
        // the C-view ARC keying (`(MOS, 0, 0, block-index)`).
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        let record = self.read_record_for_pack(
            MOS_OBJSET_ID,
            dsobj,
            ds_offset,
            dsobj / SLOTS_PER_BLOCK,
            txg,
        )?;
        let mut dn = DnodePhys::from_bytes(&record);
        let mut ds = DslDatasetPhys::from_bytes(dn.bonus());
        ds.ds_bp = bp.to_raw();
        dn.bonus_mut().copy_from_slice(&ds.to_bytes());
        if let Some((bp_arr, slot)) = self.sb.c_views.get(&(MOS_OBJSET_ID, dsobj)).copied() {
            // In-place slot rewrite through the ARC (see above): read the
            // array block, patch the 512-byte slot, write the whole block
            // back under the same blkptr — the cache entry is refreshed in
            // place, so the rewrite stays coherent with `c_views` (the
            // final blkptr carries the fresh checksum). The in-place write
            // is legal while the block's stored (LZ4) size fits the
            // reservation's charged units (C compresses before allocating —
            // a grown write within the reserved units is what C re-writes in
            // place); only a write past the units itself would spill into
            // adjacent live space, and then the record COWs to a fresh raw
            // home (the pack carries it with its size-safe reserve/reuse).
            let zb = Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, dsobj / SLOTS_PER_BLOCK);
            let mut block = self
                .arc
                .read(zb, &bp_arr, txg, &self.exec)
                .map_err(zio_err)?;
            let off = (slot as usize) * DNODE_MIN_SIZE;
            block.splice(off..off + DNODE_MIN_SIZE, dn.to_bytes().iter().copied());
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            if stored > self.sb.reserved_bytes(bp_arr.blk_dva[0].asize) {
                self.sb
                    .cow_c_view(MOS_OBJSET_ID, dsobj, &dn.to_bytes(), txg, &self.exec)?;
            } else {
                let final_bp = self
                    .arc
                    .write(zb, &bp_arr, &block, txg, &self.exec)
                    .map_err(zio_err)?;
                self.sb
                    .refresh_c_view_block(MOS_OBJSET_ID, dsobj / SLOTS_PER_BLOCK, final_bp);
            }
        } else {
            self.write_dnode_record(ds_offset, &dn.to_bytes(), txg)?;
        }
        // The packed C-MOS is stale (the record changed after the last
        // pack) — it must be re-packed before it is referenced.
        self.mos_dirty = true;
        // Keep the in-memory mirror coherent (C `dp_map`).
        if let Some(ds_rec) = self.datasets.get_mut(&dsobj) {
            ds_rec.ds.ds_bp = bp.to_raw();
        }
        Ok(())
    }

    /// Persist the pool superblock (the durable state's commit point, the
    /// crash-consistent order's last data step: an old superblock never
    /// references a missing record).
    ///
    /// A C-model pool's [`DmuSuperblock::persist`] is a no-op — the legacy
    /// blob at [`SUPERBLOCK_OFFSET`] must not exist (C allocates from asize 0
    /// up); a legacy (Old-layout) pool writes it to [`SUPERBLOCK_OFFSET`].
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure (legacy pools only).
    pub(crate) fn persist_superblock(&self, txg: Txg) -> OxideResult<()> {
        self.sb.persist(txg, &self.exec)
    }

    /// The root [`BlkPtr`] of the last-assembled C-visible MOS (`None` until
    /// the first assembly) — the `ub_rootbp` refresh the `Spa` sync / export
    /// paths apply after [`Self::sync`] (K4, C `spa_sync`'s rootbp update).
    #[must_use]
    pub(crate) const fn last_mos_root(&self) -> Option<BlkPtr> {
        self.last_mos_root
    }

    /// The `metaslab_array` object id (C `vd->vdev_ms_array`; `None` until
    /// the first [`Self::sync`] that persisted the space maps) — the value
    /// the `Spa` create/sync paths stamp into the vdev config (K9 item 5).
    #[must_use]
    pub fn metaslab_array_obj(&self) -> Option<u64> {
        self.metaslab_array_obj
    }

    /// Rewrite the MOS config object (C `DMU_POOL_CONFIG`)'s body with a new
    /// XDR-packed nvlist, refreshing the 8-byte `nvsize` bonus (K9 item 5):
    /// after the first [`Self::sync`] creates the `metaslab_array` object,
    /// the trusted config a C `zpool import` reads must carry its id — a
    /// stale `0` makes C re-seed all-free space maps and double-allocate.
    ///
    /// Crash-consistent order: the body block first, then the bonus (the
    /// dnode record) as the commit point — the inverse of
    /// [`Self::create_with_config`]'s config-object write.
    ///
    /// Both writes land on blocks already packed into the C-MOS (the
    /// record's bytes and its body block change after the last pack), so
    /// the packed array's checksums are stale until the next
    /// [`Self::assemble_mos_root`] — the caller re-packs (in place) before
    /// committing any label that references this C-MOS.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `config` exceeds the 16 KiB block;
    /// - the MOS write error.
    pub(crate) fn rewrite_mos_config(&mut self, config: &[u8], txg: Txg) -> OxideResult<()> {
        if config.len() > SPA_CONFIG_BLOCKSIZE as usize {
            return Err(Error::InvalidArgument);
        }
        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        let mut config_block = vec![0u8; SPA_CONFIG_BLOCKSIZE as usize];
        config_block[..config.len()].copy_from_slice(config);
        mos.write(MOS_CONFIG_OBJ, 0, config_block, txg, &self.arc, &self.exec)?;
        mos.set_bonus(
            MOS_CONFIG_OBJ,
            &(config.len() as u64).to_le_bytes(),
            &self.arc,
            txg,
            &self.exec,
        )?;
        // The packed C-MOS is stale (the record + body changed after the
        // last pack) — the C-visible MOS must be re-packed before it is
        // referenced by any label.
        self.mos_dirty = true;
        self.sb = mos.close();
        Ok(())
    }

    /// Recover the last-assembled C-visible MOS block offsets (K4):
    /// [`Self::open`] resets the offset tracking, so without this the first
    /// re-assembly at [`Self::sync`] would allocate **fresh** blocks and
    /// orphan the previous ones — defeating the in-place intent of
    /// [`Self::assemble_mos_root`] (a stale label's `ub_rootbp` stays valid
    /// across a crash, and the allocator cursor does not advance). `root` is
    /// the caller's durable record of the last assembly (C `spa_load`'s
    /// `ub_rootbp`); a HOLE root (a pool without a C-MOS) or an OLD-layout
    /// pool is a no-op.
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a read failure.
    pub(crate) fn restore_mos_offsets(&mut self, root: BlkPtr, txg: Txg) -> OxideResult<()> {
        if self.layout != DslLayout::New || root.is_hole() {
            return Ok(());
        }
        // Restore the root reservation on any real allocation (`asize`
        // above the 512-byte minimum alloc). Both C and oxide store the
        // `objset_phys_t` LZ4-compressed (a few hundred bytes `asize` against
        // the 4 KiB logical size), so the reservation is smaller than the
        // logical block by design. Whether the reservation is big enough for
        // *this* pass's stored bytes is decided authoritatively in
        // [`Self::assemble_mos_root`] (`m.asize >= stored` — it allocates a
        // fresh block instead of overflowing the reservation), and a C-owned
        // reservation is never freed (leaked into C's space map rather than
        // double-allocated), so restoring it unconditionally is safe.
        const MIN_ALLOC: u64 = 1 << 9;
        if root.blk_dva[0].asize >= MIN_ALLOC {
            self.mos_root_off = Some(MosBlock {
                offs: replica_offsets(&root),
                asize: root.blk_dva[0].asize,
                ours: false,
            });
        }
        // The `objset_phys_t` and the interior block go through the ARC
        // (decompress + checksum-verify — the A→B C pools carry LZ4-compressed
        // roots, whose raw bytes are not a parseable `objset_phys_t`; the
        // same bookmark keying as [`c_root_superblock`] / the B→A writer).
        let root_bytes = self
            .arc
            .read(
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &root,
                txg,
                &self.exec,
            )
            .map_err(zio_err)?;
        if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
            return Err(Error::Corrupt);
        }
        let os = ObjsetPhys::from_bytes(&root_bytes);
        let mdn = os.os_meta_dnode;
        if (mdn.dn_nlevels as usize) <= 1 {
            // One level: the level-0 blocks are the meta-dnode tail. Restore
            // every real reservation (a compressed dnode-array block's `asize`
            // is well below the 16 KiB logical size — see the root guard
            // above for the safety argument).
            const MIN_ALLOC: u64 = 1 << 9;
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if bp.is_hole() {
                    continue;
                }
                if bp.blk_dva[0].asize >= MIN_ALLOC {
                    self.mos_array_offs.push(MosBlock {
                        offs: replica_offsets(&bp),
                        asize: bp.blk_dva[0].asize,
                        ours: false,
                    });
                }
            }
        } else {
            // Two levels: `dn_nblkptr > 1` means several interior blocks
            // (C `dn_blkptr[3]`) — their level-0 blkptrs concatenate in
            // blkptr order, so walk them all. Only the **first** non-hole
            // interior can be reused by [`Self::assemble_mos_root`] (it writes
            // a single 128 KiB interior block); the rest are already accounted
            // as allocated in the C space map, so leaving them in place is safe
            // (no double-allocation, a little space left behind). The bookmark
            // matches [`c_root_superblock`] / the B→A writer keying `(MOS,0,1,i)`.
            //
            const MIN_ALLOC: u64 = 1 << 9;
            for i in 0..mdn.dn_nblkptr as usize {
                let ind = mdn.blkptr(i);
                if ind.is_hole() {
                    continue;
                }
                if self.mos_ind_off.is_none() && ind.blk_dva[0].asize >= MIN_ALLOC {
                    self.mos_ind_off = Some(MosBlock {
                        offs: replica_offsets(&ind),
                        asize: ind.blk_dva[0].asize,
                        ours: false,
                    });
                }
                let bytes = self
                    .arc
                    .read(
                        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, i as u64),
                        &ind,
                        txg,
                        &self.exec,
                    )
                    .map_err(zio_err)?;
                for chunk in bytes.chunks_exact(mem::size_of::<BlkPtrRaw>()) {
                    let bp = BlkPtr::from_raw(blkptr_raw_from_bytes(chunk));
                    if bp.is_hole() {
                        // C frees a level-0 block without shifting the rest, so
                        // the interior carries interior holes — skip them and
                        // keep walking (a `break` here dropped every later
                        // block, desyncing `mos_array_offs`).
                        continue;
                    }
                    // Restore every real reservation (see the root guard above
                    // — the size check against this pass's stored bytes lives in
                    // [`Self::assemble_mos_root`]).
                    if bp.blk_dva[0].asize >= MIN_ALLOC {
                        self.mos_array_offs.push(MosBlock {
                            offs: replica_offsets(&bp),
                            asize: bp.blk_dva[0].asize,
                            ours: false,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Open `dsobj`'s **data objset** (C `dmu_objset_open` over the pool's
    /// `dp_map` entry, K9 G3.1): a B→A pool already has the record (created
    /// with the pool), so the open is direct; an A→B imported pool does not
    /// — the dataset's data objset lives only in the C root (`ds.ds_bp`), so
    /// its registry is built on demand ([`c_data_objset`]), the C-view slots
    /// are registered (per-dataset keying, [`DmuSuperblock::c_views`]), and
    /// the reusable offsets recorded before the open.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::Corrupt`] — a hole `ds_bp`, or a bad data-objset root;
    /// - [`Error::NotSupported`] — a non-ZFS objset, or a meta-dnode shape
    ///   the walk does not cover;
    /// - the mapped ZIO / load error on a read failure.
    pub fn open_dataset_objset(&mut self, dsobj: u64, txg: Txg) -> OxideResult<Objset> {
        if self.sb.objsets.get(&dsobj).is_none() {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let bp = BlkPtr::from_raw(ds.ds.ds_bp);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            let (rec, c_views, offs) = c_data_objset(&self.arc, &self.exec, txg, dsobj, bp)?;
            self.sb.objsets.insert(dsobj, rec);
            self.sb.c_views.extend(c_views);
            self.data_offs.insert(dsobj, offs);
        }
        Objset::open(self.sb.clone(), &self.arc, dsobj, txg, &self.exec)
    }

    /// The read-only twin of [`Self::open_dataset_objset`] for a `&self`
    /// caller (K7 scrub traversal): the same record construction (a B→A
    /// dataset's data-objset record is built lazily — the pool superblock
    /// never carries it), but the record is installed on a **cloned**
    /// superblock, so the pool state is untouched (a scrub must not mark
    /// datasets dirty or re-pack).
    ///
    /// # Errors
    ///
    /// As [`Self::open_dataset_objset`].
    pub(crate) fn open_objset_for_scan(&self, id: u64, txg: Txg) -> OxideResult<Objset> {
        let mut sb = self.sb.clone();
        if sb.objsets.get(&id).is_none() {
            let ds = self.datasets.get(&id).ok_or(Error::DatasetNotFound)?;
            let bp = BlkPtr::from_raw(ds.ds.ds_bp);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            let (rec, c_views, _offs) = c_data_objset(&self.arc, &self.exec, txg, id, bp)?;
            sb.objsets.insert(id, rec);
            sb.c_views.extend(c_views);
        }
        Objset::open(sb, &self.arc, id, txg, &self.exec)
    }

    /// Close `dsobj`'s data objset and adopt its superblock (C
    /// `dmu_objset_close`'s hand-off, the [`Self::rewrite_mos_config`]
    /// pattern), marking the dataset's data objset dirty so the next
    /// [`Self::sync`] re-packs it into the C-visible dnode array
    /// ([`Self::assemble_data_root`]) — a dirty dataset is never durable
    /// until the pack has run (the records may sit in fresh raw homes a
    /// packed array does not yet reference).
    pub fn close_dataset_objset(&mut self, dsobj: u64, os: Objset) {
        self.sb = os.close();
        self.data_dirty.insert(dsobj);
    }

    /// Mount a C-layout ZPL dataset for the VFS data plane (K9 G3.3
    /// follow-up): register the data-objset's `c_views` in the pool
    /// superblock (an A→B import does not carry them), then hand a
    /// [`Zfs`] engine over the pool's sb + executor, so the front-end's
    /// C read/write translation (I2/I3) drives this in-pool dataset. The
    /// returned [`Zfs`] opens its own `Objset` over the same sb (the
    /// executor is shared, so its I/O reaches the pool's devices); when the
    /// front-end is done, [`Self::adopt_dataset_objset_sb`] the sb
    /// [`Zfs::close`] hands back and [`Self::sync`] (via the `Spa` sync) to
    /// re-pack the writes into the C-visible dnode array.
    ///
    /// # Errors
    ///
    /// As [`Self::open_dataset_objset`].
    pub fn zpl_mount_c(&mut self, dsobj: u64, txg: Txg) -> OxideResult<Zfs> {
        // Register the data-objset's `c_views` in `self.sb` (the returned
        // `Objset` is discarded — `Zfs::mount_c` opens its own over the
        // same sb, and the registry is what the write path keys off).
        self.open_dataset_objset(dsobj, txg)?;
        Zfs::mount_c(
            self.arc.clone(),
            self.exec.clone(),
            self.sb.clone(),
            dsobj,
            txg,
        )
    }

    /// Adopt the superblock a [`Zfs`] engine closed over this dataset's data
    /// objset (the [`Self::close_dataset_objset`] hand-off for an already-
    /// closed sb), marking the dataset dirty so the next [`Self::sync`] re-
    /// packs its records into the C-visible dnode array.
    pub fn adopt_dataset_objset_sb(&mut self, dsobj: u64, sb: DmuSuperblock) {
        self.sb = sb;
        self.data_dirty.insert(dsobj);
    }

    /// Re-pack `dsobj`'s data objset into the C-visible dnode array (the
    /// per-dataset mirror of [`Self::assemble_mos_root`], K9 G3.1): the
    /// level-0 array blocks are re-packed (C-view records read through the
    /// ARC, rewritten records from their raw homes — [`Self::read_record_
    /// for_pack`]), the interior chain is re-pointed **bottom-up** (level 1
    /// first, then each level carrying its single child's fresh blkptr — a
    /// rewrite below invalidates the parent's old one), and the
    /// `objset_phys_t` is rewritten with the refreshed meta-dnode (its other
    /// fields — `os_type`, `os_flags`, the ZIL header — preserved from C).
    ///
    /// Offsets recorded at [`Self::open_dataset_objset`] are reused in place
    /// where C reserved full blocks (the g9 guard); a smaller (compressed)
    /// reservation is allocated fresh, and every level above a fresh block
    /// is rewritten to carry the new blkptrs. A fresh **root** also re-wires
    /// the MOS record's `ds_bp` ([`Self::wire_dataset_bp`]) and marks the
    /// MOS dirty (the packed MOS array must carry the new `ds_bp`).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the dataset's objset record / recorded
    ///   offsets / current root are missing or unreadable;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for a fresh block;
    /// - [`Error::NotSupported`] — the array outgrew the single-chain
    ///   interior's capacity;
    /// - the mapped ZIO error on a read / write failure.
    pub fn assemble_data_root(&mut self, dsobj: u64, txg: Txg) -> OxideResult<BlkPtr> {
        let used = self
            .sb
            .objset(dsobj)
            .expect("the dataset's objset record")
            .used;
        let objects: Vec<(u64, u64)> = {
            let rec = self.sb.objset(dsobj).expect("the dataset's objset record");
            rec.objects.iter().map(|(k, v)| (*k, *v)).collect()
        };
        let max_objid = objects.iter().map(|(k, _)| *k).max().unwrap_or(0);

        // The dnode-array data-block size (the C meta-dnode's
        // `dn_datablkszsec == 32` → 16 KiB; 32 dnode slots per block).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB
        let slots_per_block = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
                                                                       // Object 0 is in the `objset_phys_t`; the array still reserves its
                                                                       // slot, so objects 0..=max_objid need `ceil((max_objid+1)/32)`
                                                                       // blocks.
        let n_blocks = (max_objid + 1).div_ceil(slots_per_block).max(1);

        let mut offs = self.data_offs.get(&dsobj).ok_or(Error::Corrupt)?.clone();
        let ind_size = 1u64 << offs.indblkshift;
        if offs.nlevels == 1 {
            if n_blocks as usize > DN_MAX_NBLKPTR {
                return Err(Error::NotSupported);
            }
        } else if (n_blocks as u64) * mem::size_of::<BlkPtrRaw>() as u64 > ind_size {
            return Err(Error::NotSupported);
        }

        // The RAW records (standalone staging / COW fresh-homes) packed this
        // pass, so we can free their working-copy allocations and converge
        // the registry to the array slots — the data-objset mirror of
        // [`Self::assemble_mos_root`]'s converge+free (K9 G3.2). COW'd
        // working copies (`cow_homes`) are **kept**: their fresh raw home is
        // the registry's authoritative location and
        // [`Objset::free_object`] returns it on object free — converging
        // them would move the registry onto the shared array slot, whose
        // bytes the array block owns (a free would then miss its 512-byte
        // charge or double-free the slot).
        let mut raw_free: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        let mut raw_converge: Vec<(u64, usize, u64)> = Vec::new(); // (objid, block_idx, slot)

        // 1) The level-0 dnode-array block(s), child-before-parent. Each
        //    block packs the dnode records whose object id falls in its
        //    slot range; offsets are reused in place where recorded (K4).
        let mut level0: Vec<BlkPtr> = Vec::with_capacity(n_blocks as usize);
        for i in 0..n_blocks {
            let off = match offs.level0.get(i as usize).copied().flatten() {
                Some(o) => o,
                None => self.sb.alloc_block(DNODE_ARRAY_BLK)?,
            };
            if (i as usize) < offs.level0.len() {
                offs.level0[i as usize] = Some(off);
            } else {
                offs.level0.push(Some(off));
            }
            let mut block = vec![0u8; DNODE_ARRAY_BLK as usize];
            for (objid, offset) in &objects {
                let slot = *objid as usize;
                if (slot / slots_per_block as usize) as u64 == i {
                    let rec = self.read_record_for_pack(dsobj, *objid, *offset, i as u64, txg)?;
                    let within = (slot % slots_per_block as usize) * DNODE_MIN_SIZE;
                    block[within..within + DNODE_MIN_SIZE].copy_from_slice(&rec);
                    // A RAW record (not yet a C-view) was just copied into
                    // the array: the array slot now owns the bytes, so
                    // remember the working copy for freeing + the slot for
                    // convergence below. C-view records (already in an
                    // array) are re-packed in place and must not be freed
                    // (the array block is their owner); COW'd working
                    // copies are kept (see above).
                    if !self.sb.c_views.contains_key(&(dsobj, *objid))
                        && !self.sb.cow_homes.contains(&(dsobj, *objid))
                    {
                        raw_free.insert(*offset);
                        raw_converge.push((
                            *objid,
                            i as usize,
                            (slot % slots_per_block as usize) as u64,
                        ));
                    }
                }
            }
            // The leaf's `fill` is the number of live dnodes packed into it
            // (C `dmu_objset_write_ready` sums the leaf fills into the root
            // `fill`, and `zdb` asserts that root fill equals the walked
            // object count). Object 0 is never packed — it lives in the
            // `objset_phys_t` — so the packed count is the live count.
            let leaf_fill = objects
                .iter()
                .filter(|(objid, _)| (*objid as usize) / slots_per_block as usize == i as usize)
                .count() as u64;
            let mut lbp = self.write_plain_block(
                DNODE_ARRAY_BLK,
                [off, 0, 0],
                ot::DNODE,
                0,
                Zbookmark::from_parts(dsobj, 0, 0, i),
                &block,
                txg,
            )?;
            lbp.fill = leaf_fill;
            level0.push(lbp);
        }
        // The array shrank (objects destroyed past the old `dn_maxblkid`):
        // give the surplus blocks back to the allocator.
        let excess = offs.level0.len().saturating_sub(n_blocks as usize);
        if excess > 0 {
            for off in offs.level0.split_off(n_blocks as usize) {
                if let Some(o) = off {
                    self.sb.free_block(o, DNODE_ARRAY_BLK);
                }
            }
        }

        // Converge the RAW records to the array slots (the registry now
        // names the durable slot, and `c_views` names it for the ARC),
        // then free the working copies. Convergence first: a later write
        // to the record takes the in-place / COW branch instead of a raw
        // write into a freed offset. Freeing after convergence cannot
        // double-free — the array block (the slot's owner) is a distinct
        // allocation.
        for (objid, block_idx, slot) in raw_converge {
            let bp = level0[block_idx];
            let base = bp.blk_dva[0].offset;
            self.sb
                .objset_mut(dsobj)
                .expect("the dataset's objset record")
                .objects
                .insert(objid, base + slot * DNODE_MIN_SIZE as u64);
            self.sb.c_views.insert((dsobj, objid), (bp, slot));
        }
        // Zero each raw working copy BEFORE returning it to the allocator
        // (C `dnode_sync_free`'s `memset(dn_phys, 0)`): a stale non-zero
        // `dn_type` left in a re-hand-out slot skips C's `dnode_sync`
        // first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
        // equal-level `dnode_increase_indirection` oops (NOTES §8.4).
        let zero_zb = Zbookmark::from_parts(dsobj, u64::MAX, 0, 0);
        for off in raw_free {
            // A working copy at offset 0 is the objset's first dnode record
            // (the C-space group allocates from asize 0 up). Return it to
            // the allocator, but skip the zero write (C-managed front space;
            // the stale bytes are inert — see the MOS `assemble_mos_root`
            // twin).
            if off != 0 {
                self.write_plain_block(
                    DNODE_BYTES,
                    [off, 0, 0],
                    ot::DNODE,
                    0,
                    zero_zb,
                    &[0u8; DNODE_BYTES as usize],
                    txg,
                )?;
            }
            self.sb.free_block(off, DNODE_BYTES);
        }

        // 2) The meta-dnode chain, bottom-up: level 1 re-points at the
        //    (new) level-0 blkptrs; each level above carries the single
        //    child blkptr (the chain shape). Each rewrite reuses the
        //    recorded offset in place, else allocates fresh. A
        //    `dn_nlevels == 1` dnode has no interior — its tail carries the
        //    level-0 blkptrs directly (handled in step 3).
        let top_bp = if offs.nlevels > 1 {
            let mut top = level0.clone();
            // Each interior block's `fill` is the sum of its children's fills
            // (C `dmu_objset_write_ready`); the single chain carries the
            // level-0 live-dnode total up to the top block.
            let mut top_bp = self.write_data_interior(
                dsobj,
                &mut offs,
                1,
                &top,
                top.iter().map(|b| b.fill).sum::<u64>(),
                ind_size,
                txg,
            )?;
            for lvl in 2..offs.nlevels {
                top = alloc::vec![top_bp];
                top_bp = self.write_data_interior(
                    dsobj,
                    &mut offs,
                    lvl as u64,
                    &top,
                    top_bp.fill,
                    ind_size,
                    txg,
                )?;
            }
            top_bp
        } else {
            BlkPtr::ZERO
        };

        // 3) The `objset_phys_t` (the root): re-read the current one
        //    (preserving its non-meta-dnode fields), refresh the
        //    meta-dnode's bps / accounting, and rewrite it at the recorded
        //    offset (fresh if C's reservation was too small — the g9 guard).
        //
        // The re-read must verify under the checksum the block was last
        // written with — the one the dataset's current `ds_bp` carries
        // (C `arc_read` verifies the block pointer's digest). A zero blkptr
        // verifies the computed digest against the zero digest and fails
        // `BadChecksum` on **every** ARC miss: the root was then only
        // "readable" while the same-process `open_dataset_objset` cache
        // entry survived, and a large write (enough ARC pressure to evict
        // the 4 KiB root buffer) turned the commit into a spurious
        // `Corrupt`. Reading under `ds_bp` also serves the fresh-offset
        // case (C's reservation too small to rewrite in place): the old —
        // possibly LZ4-compressed — block still holds the non-meta fields
        // to preserve, while a fresh allocation holds unallocated space.
        let (root_off, root_fresh) = match offs.root {
            Some(o) => (o, false),
            None => (self.sb.alloc_block(OBJSET_PHYS_SIZE_V3 as u64)?, true),
        };
        let cur_bp = BlkPtr::from_raw(self.datasets.get(&dsobj).ok_or(Error::Corrupt)?.ds.ds_bp);
        if cur_bp.is_hole() {
            return Err(Error::Corrupt);
        }
        let root_bytes = self
            .arc
            .read(
                Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
                &cur_bp,
                txg,
                &self.exec,
            )
            .map_err(zio_err)?;
        if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
            return Err(Error::Corrupt);
        }
        let mut os_phys = ObjsetPhys::from_bytes(&root_bytes);
        let mut meta = os_phys.os_meta_dnode;
        meta.dn_maxblkid = n_blocks - 1;
        meta.dn_used = used;
        if offs.nlevels == 1 {
            meta.dn_nblkptr = n_blocks as u8;
            for (i, bp) in level0.iter().enumerate() {
                meta.set_blkptr(i, *bp);
            }
        } else {
            meta.set_blkptr(0, top_bp);
        }
        os_phys.os_meta_dnode = meta;
        // The root's `fill` is the sum of its immediate children's fills (C
        // `dmu_objset_write_ready`): the level-0 leaf-fill total for a
        // level-1 meta dnode, or the (equal) top interior block's total
        // above — i.e. the dataset's live object count. `zdb` asserts this
        // equals the walked object count, and `dsl_dataset_space` reads it
        // back as the "used objects" count.
        let root_fill: u64 = if offs.nlevels == 1 {
            level0.iter().map(|b| b.fill).sum()
        } else {
            top_bp.fill
        };
        let mut root_bp = self.write_plain_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            [root_off, 0, 0],
            ot::OBJSET,
            0,
            Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
            &os_phys.to_bytes(),
            txg,
        )?;
        root_bp.fill = root_fill;

        // 4) The recorded state (the in-place intent). The root was
        //    **re-written** (in place or fresh) with a fresh checksum, so the
        //    MOS record's `ds_bp` must carry the new blkptr — the packed C
        //    array still carries the old one, which would fail the re-import's
        //    checksum verify (the A→B→A→B roundtrip's checksum gate).
        //    A fresh root additionally records its new offset.
        offs.root = Some(root_off);
        self.data_offs.insert(dsobj, offs);
        self.wire_dataset_bp(dsobj, txg, root_bp)?;
        self.mos_dirty = true;
        if root_fresh {
            self.data_root_offs.insert(dsobj, root_off);
        }
        self.data_dirty.remove(&dsobj);
        Ok(root_bp)
    }

    /// Re-write one interior (level `lvl` ≥ 1) block of `dsobj`'s
    /// data-objset chain — `child_bps` at the head, the rest holes — at the
    /// recorded offset (in place) or a fresh allocation: the
    /// child-before-parent step of [`Self::assemble_data_root`]. The
    /// bookmark keying `(dsobj, 0, lvl, 0)` matches [`c_data_objset`]'s
    /// reader.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a level past the recorded chain;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small;
    /// - the mapped ZIO error on a write failure.
    fn write_data_interior(
        &mut self,
        dsobj: u64,
        offs: &mut DataObjsetOffs,
        lvl: u64,
        child_bps: &[BlkPtr],
        fill: u64,
        ind_size: u64,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        if (lvl as usize) > offs.interior.len() {
            return Err(Error::Corrupt);
        }
        let off = match offs.interior[(lvl as usize) - 1] {
            Some(o) => o,
            None => self.sb.alloc_block(ind_size)?,
        };
        offs.interior[(lvl as usize) - 1] = Some(off);
        let mut block = vec![0u8; ind_size as usize];
        let bp_raw_len = mem::size_of::<BlkPtrRaw>();
        for (i, bp) in child_bps.iter().enumerate() {
            let raw = blkptr_raw_to_bytes(&bp.to_raw());
            let off8 = i * bp_raw_len;
            block[off8..off8 + bp_raw_len].copy_from_slice(&raw);
        }
        let mut bp = self.write_plain_block(
            ind_size,
            [off, 0, 0],
            ot::DNODE,
            lvl as u8,
            Zbookmark::from_parts(dsobj, 0, lvl, 0),
            &block,
            txg,
        )?;
        bp.fill = fill;
        Ok(bp)
    }

    /// Read one dnode record for the MOS / per-dataset array pack. A
    /// **C-view** record (an A→B imported C pool — the record is a slot in a
    /// packed, possibly LZ4-compressed dnode-array block, named by
    /// [`DmuSuperblock::c_views`]) must be read through the ARC (decompress +
    /// checksum-verify) and sliced out: a raw 512-byte read there would
    /// capture the block's *compressed payload*, not the record. A **raw**
    /// record (B→A / legacy — a standalone 512-byte allocation, or a C-view
    /// record just rewritten to one by [`crate::dmu::Objset::write`]) is
    /// read verbatim. The bookmark matches the reader/writer keying
    /// (`(os_id, 0, 0, block-index)`, with `os_id` = MOS or the dataset).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a truncated array block;
    /// - the mapped ZIO error on a read failure.
    fn read_record_for_pack(
        &self,
        os_id: u64,
        objid: u64,
        offset: u64,
        block_index: u64,
        txg: Txg,
    ) -> OxideResult<[u8; DNODE_MIN_SIZE]> {
        if let Some((bp, slot)) = self.sb.c_views.get(&(os_id, objid)) {
            let block = self
                .arc
                .read(
                    Zbookmark::from_parts(os_id, 0, 0, block_index),
                    bp,
                    txg,
                    &self.exec,
                )
                .map_err(zio_err)?;
            let off = (*slot as usize) * DNODE_MIN_SIZE;
            let rec = block.get(off..off + DNODE_MIN_SIZE).ok_or(Error::Corrupt)?;
            let mut out = [0u8; DNODE_MIN_SIZE];
            out.copy_from_slice(rec);
            return Ok(out);
        }
        self.read_dnode_record(offset, txg)
    }

    /// Read `len` raw bytes at `offset` (a raw physical read — the region is
    /// not a checksummed data block).
    fn read_raw(&self, offset: u64, len: u64, txg: Txg) -> OxideResult<Vec<u8>> {
        let zio = zio_read_phys(txg, ZioPriority::SyncRead, offset, len);
        let err: ZioError = zio.execute(&self.exec);
        if !err.is_ok() {
            return Err(zio_err(err));
        }
        Ok(zio.data_slice())
    }

    /// Read one 512-byte dnode record verbatim from the vdev (a raw physical
    /// read — the dnode record is not a checksummed data block).
    fn read_dnode_record(&self, offset: u64, txg: Txg) -> OxideResult<[u8; DNODE_MIN_SIZE]> {
        let bytes = self.read_raw(offset, DNODE_MIN_SIZE as u64, txg)?;
        if bytes.len() < DNODE_MIN_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut out = [0u8; DNODE_MIN_SIZE];
        out.copy_from_slice(&bytes[..DNODE_MIN_SIZE]);
        Ok(out)
    }

    /// Write one 512-byte dnode record verbatim to the vdev (a raw physical
    /// write — the dnode record is not a checksummed data block; the inverse
    /// of [`Self::read_dnode_record`]).
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure.
    fn write_dnode_record(
        &self,
        offset: u64,
        record: &[u8; DNODE_MIN_SIZE],
        txg: Txg,
    ) -> OxideResult<()> {
        let zio = zio_write_phys(txg, ZioPriority::SyncWrite, offset, DNODE_MIN_SIZE as u64);
        zio.set_data(record);
        let err: ZioError = zio.execute(&self.exec);
        if !err.is_ok() {
            return Err(zio_err(err));
        }
        Ok(())
    }

    /// Allocate-free write of a MOS root-layer block through the ARC (a
    /// Fletcher4-verified block of `size` bytes at each ditto replica, block
    /// `type_` and `level`), **LZ4-compressed** (C `os_compress = ON` → LZ4,
    /// `dmu_objset.c:648`) and stored at the C-exact stored size
    /// (`arc_write_replicas` → `lz4_stored_size`: round the compressed size up
    /// to the vdev alloc unit, zero the tail, fall back to uncompressed when
    /// it does not reach the 12.5% savings). Returns the final [`BlkPtr`]
    /// (DVAs in replica order, `asize` = the stored size; C `nv_dva` = the
    /// non-zero replica count).
    /// `offs` must carry at least one non-zero offset.
    fn write_mos_block(
        &mut self,
        size: u64,
        offs: [u64; 3],
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        arc_write_replicas(
            zb,
            size,
            &offs,
            type_,
            level,
            ZioCompress::Lz4,
            data,
            txg,
            &self.arc,
            &self.exec,
        )
    }

    /// Allocate-free write of a MOS / dataset block through the ARC, stored
    /// **uncompressed** (C `ZIO_COMPRESS_OFF`): a dataset data block (C leaves
    /// a dataset at the pool default, `off`) or a small block that C stores
    /// uncompressed (a 512-byte record — its compressed size rounds up to the
    /// min alloc == the logical size, so `OFF`). The same write as
    /// [`Self::write_mos_block`] with the compression request `Off`.
    fn write_plain_block(
        &mut self,
        size: u64,
        offs: [u64; 3],
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        arc_write_replicas(
            zb,
            size,
            &offs,
            type_,
            level,
            ZioCompress::Off,
            data,
            txg,
            &self.arc,
            &self.exec,
        )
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

    /// Seed the wall-clock seconds the next dataset created on this pool
    /// stamps as its `ds_creation_time` (C `dsl_dataset_create`'s
    /// `gethrestime_sec()`, dsl_dataset.c:1208). The composition root calls
    /// this with `time.wallclock_ns() / 1_000_000_000` (the kernel-free
    /// no_std rule — the pool never touches `std::time` itself); see the
    /// [`Self::creation_clock`] field.
    pub fn set_now(&mut self, now: u64) {
        self.creation_clock = now;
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

    /// Run `f` against the ZAP at MOS object `zap_obj` (the NEW-layout child
    /// maps), refreshing the superblock with the ZAP's durable state when
    /// done (same open→use→close dance as [`Self::with_name_zap`]).
    fn with_zap<R>(
        &mut self,
        txg: Txg,
        zap_obj: u64,
        f: impl FnOnce(&mut Zap, &ZapIo<DslExecutor>) -> OxideResult<R>,
    ) -> OxideResult<R> {
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let mut zap = Zap::open(self.sb.clone(), MOS_OBJSET_ID, zap_obj, &io)?;
        let r = f(&mut zap, &io)?;
        self.sb = zap.close();
        Ok(r)
    }

    /// C `dsl_prop_set_sync_impl` (dsl_prop.c:726) — the props-ZAP half of a
    /// property write: apply `source` to the dataset's props ZAP. C keeps
    /// the property values **only** in this ZAP (the dataset dnode bonus
    /// carries only the ZAP id — `dd_props_zapobj` for a head,
    /// `ds_props_obj` for a snapshot), so without this write a fresh open
    /// re-reads every property at its default (the O9 D2 persistence gap).
    ///
    /// The ZAP object is the head's `dd_props_zapobj` (C
    /// `dsl_dir_phys(dd)->dd_props_zapobj`), a snapshot's `ds_props_obj`
    /// (C `dsl_dataset_phys(ds)->ds_props_obj`; the MVP detects a snapshot
    /// by name — C's `ds_is_snapshot`). C's `zapobj == 0` early return: no
    /// props ZAP → nothing to write (C would `zap_create` one for a
    /// snapshot — the MVP skips the create; C's
    /// `zfs_valid_proplist` gates non-user props off snapshots anyway).
    ///
    /// Per-source effects (C `dsl_prop_set_sync_impl`'s switch, the
    /// non-`$iuv` branches — C's two `$iuv` specials,
    /// `snapdir=disabled` and `redundant_metadata=some|none`, ride the
    /// generic branch in the MVP, whose `Str` value model has no index
    /// table, a documented divergence):
    ///
    /// - **LOCAL** — `zap_remove(<name>$inherit)` (C tolerates ENOENT),
    ///   `zap_update(<name>, value)` (a registry integer as the 8-byte
    ///   little-endian value; a string value as C's NUL-terminated
    ///   `intsz=1` sequence, `dsl_props_set_sync_impl`'s
    ///   `intsz=1, numints=strlen+1`), then C `dsl_prop_set_iuv`'s generic
    ///   branch (`zap_remove(<name>$iuv)`, ENOENT tolerated);
    /// - **INHERITED** — `zap_remove(<name>)` + `zap_remove(<name>$iuv)`
    ///   (ENOENT tolerated), and — once the dataset has received properties
    ///   (C `dsl_prop_get_int_ds(ds, ZPROP_HAS_RECVD)`) — the
    ///   explicit-inherit marker `<name>$inherit` (C writes a throwaway 0);
    /// - **NONE** — `zap_remove(<name>)` + `zap_remove(<name>$inherit)`
    ///   (ENOENT tolerated).
    ///
    /// The write dirties the MOS (ZAP blocks / dnode array) — the
    /// C-visible MOS is re-packed at the next sync (K4, `mos_dirty`).
    ///
    /// An OLD-layout pool is a no-op (its properties live inline in the
    /// dataset's block 0, which the caller's [`Self::write_dataset`]
    /// persists).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::Internal`] — `Local` without a value;
    /// - the mapped ZAP error.
    pub fn write_prop_zap(
        &mut self,
        dsobj: u64,
        name: &str,
        source: PropZapSource,
        value: Option<DslPropValue>,
        txg: Txg,
    ) -> OxideResult<()> {
        if self.layout != DslLayout::New {
            return Ok(());
        }
        let (zapobj, hasrecvd) = {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let zapobj = if ds.name.contains('@') {
                // A snapshot (the C `ds_is_snapshot` proxy; C stores its
                // props in `ds_props_obj`, not the dir's ZAP).
                ds.ds.ds_props_obj
            } else {
                ds.dd.dd_props_zapobj
            };
            (zapobj, ds.props.hasrecvd())
        };
        // C: "If we are removing objects from a non-existent ZAP just
        // return" (the snapshot `zap_create` is the MVP gap above).
        if zapobj == 0 {
            return Ok(());
        }
        match source {
            PropZapSource::Local => {
                let value = value.ok_or(Error::Internal)?;
                self.with_zap(txg, zapobj, |zap, io| {
                    let inherit = format!("{name}{INHERIT_SUFFIX}");
                    zap_remove_tolerant(zap, io, inherit.as_bytes())?;
                    match value {
                        DslPropValue::Int(v) => zap.update(name.as_bytes(), v, io),
                        DslPropValue::Str(s) => {
                            // C `dsl_props_set_sync_impl`'s string branch:
                            // `intsz=1, numints=strlen+1` (NUL-terminated).
                            let mut bytes = s.into_bytes();
                            bytes.push(0);
                            zap.update_raw(name.as_bytes(), &bytes, 1, bytes.len() as u64, io)
                        }
                    }?;
                    let iuv = format!("{name}{IUV_SUFFIX}");
                    zap_remove_tolerant(zap, io, iuv.as_bytes())
                })?
            }
            PropZapSource::Inherited => {
                self.with_zap(txg, zapobj, |zap, io| {
                    zap_remove_tolerant(zap, io, name.as_bytes())?;
                    let iuv = format!("{name}{IUV_SUFFIX}");
                    zap_remove_tolerant(zap, io, iuv.as_bytes())?;
                    if hasrecvd {
                        // C: the explicit-inherit marker (a throwaway 0).
                        let inherit = format!("{name}{INHERIT_SUFFIX}");
                        return zap.update(inherit.as_bytes(), 0, io);
                    }
                    Ok(())
                })?
            }
            PropZapSource::None => self.with_zap(txg, zapobj, |zap, io| {
                zap_remove_tolerant(zap, io, name.as_bytes())?;
                let inherit = format!("{name}{INHERIT_SUFFIX}");
                zap_remove_tolerant(zap, io, inherit.as_bytes())
            })?,
        };
        // The ZAP write dirtied the MOS (dnode array / blocks): refresh the
        // C-visible MOS at the next sync (K4).
        self.mos_dirty = true;
        Ok(())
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
    pub(crate) fn name_add(&mut self, name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.add(name.as_bytes(), dsobj, io))
    }

    /// Remove `name` from the map (C `zap_remove` on `dp_names`).
    pub(crate) fn name_remove(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.remove(name.as_bytes(), io))
    }

    /// Persist the dataset's record (C: the dataset's dnode sync through the
    /// MOS). Layout-aware:
    ///
    /// - **OLD layout** — the record is the object's block 0 (the combined
    ///   header + props + holds + snaps + deadlist); write it.
    /// - **NEW layout** — the record is the dnode **bonus** (C
    ///   `dsl_dataset_phys_t` on the dataset object, `dsl_dir_phys_t` on its
    ///   dir object); rewrite both bonuses (the in-memory `props` /
    ///   `userholds` / `snapnames` / `deadlist` live in their own ZAP objects,
    ///   written separately — only the two phys records are refreshed here).
    ///
    /// A bonus rewrite mutates the MOS dnode array, so the C-visible MOS must
    /// be re-packed at the next sync (K4, C `spa_sync`'s `ub_rootbp` refresh).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - the mapped ZIO error on a write failure.
    pub fn write_dataset(&mut self, dsobj: u64, txg: Txg) -> OxideResult<()> {
        if self.layout == DslLayout::New {
            let (ds_bytes, dd_bytes, dir_obj) = {
                let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
                (ds.ds.to_bytes(), ds.dd.to_bytes(), ds.ds.ds_dir_obj)
            };
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.set_bonus(dsobj, &ds_bytes, &self.arc, txg, &self.exec)?;
            mos.set_bonus(dir_obj, &dd_bytes, &self.arc, txg, &self.exec)?;
            // The dnode array carries the bonus: refresh the C-visible MOS at
            // the next sync (K4), per the `rewrite_mos_config` precedent.
            self.mos_dirty = true;
            self.sb = mos.close();
            return Ok(());
        }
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
        // K2a Step 2: the C-importable layout wires the dataset into the
        // parent dir's child map (not the name ZAP) — a dir + dataset +
        // childmap + props + snapmap + deadlist object set, C-parity.
        if self.layout == DslLayout::New {
            return self.create_dataset_new(&full_name, txg);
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
        // C charges the dataset-creation overhead (the MOS-object footprint)
        // to the pool root; the MVP lands it on the direct parent's
        // `usedchild` (one `DSL_DATASET_SPACE`), so `available` reflects the
        // creation and a destroy releases it exactly (D03).
        self.charge_creation(parent_dsobj, 0, txg)?;
        Ok(())
    }

    /// Create a dataset on the NEW C-importable layout (K2a Step 2, C
    /// `dsl_dataset_create_sync_dd`): a dir (type 12, 256 B bonus) holding the
    /// dataset's head + child map + props, the dataset (type 16, 320 B bonus)
    /// cloned from the origin snap (`ds_prev_snap_obj = {pool}`'s
    /// `prev_snap`), an empty child-map ZAP (type 13), props ZAP (type 15),
    /// snap-name ZAP (type 14), and a deadlist (type 50). The segment is then
    /// wired into the parent dir's child map (the commit point). `dd_parent_obj`
    /// is the parent's **dir** object (C convention, not the dsobj).
    fn create_dataset_new(&mut self, full_name: &str, txg: Txg) -> OxideResult<()> {
        let (parent_name, segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string();
        // The parent's dir + child map, captured before the `&mut self` I/O
        // below (NLL: don't hold the `datasets` borrow across the open→close).
        let (parent_dsobj, parent_dir, parent_childmap) = {
            let parent = self
                .datasets
                .values()
                .find(|d| d.name == parent_name)
                .ok_or(Error::DatasetNotFound)?;
            (
                parent.dsobj,
                parent.ds.ds_dir_obj,
                parent.dd.dd_child_dir_zapobj,
            )
        };
        if parent_dir == 0 || parent_childmap == 0 {
            return Err(Error::DatasetNotFound);
        }
        // Every non-origin dataset is a clone of the origin snap (the C
        // `dsl_dataset.c:774` invariant). C stamps
        // `ds_prev_snap_txg = dsl_dataset_phys(origin)->ds_creation_txg`
        // (dsl_dataset.c:1217) — the snapshot's *creation* txg (1 for the
        // origin snap), not the child's create txg.
        let origin_snap = self
            .dataset(self.root_dsobj)
            .map(|d| d.ds.ds_prev_snap_obj)
            .unwrap_or(0);
        let origin_creation_txg = self
            .dataset(origin_snap)
            .map(|d| d.ds.ds_creation_txg)
            .unwrap_or(0);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: `ds_fsid_guid = unique_create()` (a
        // 56-bit id) and `ds_guid = random_get_pseudo_bytes(...)` are two
        // **independent** values (O4 D3) — ours derive the fsid from the
        // guid, 56 bits, never equal to it.
        let fsid = fsid_from_guid(guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent: the ZAPs + deadlist + seed bpobj +
        // dataset before the child-map wiring below references the dir).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            // The deadlist's seed bpobj (C `dsl_deadlist_add_key`'s value —
            // `bpobj_alloc_empty` → `bpobj_alloc` fallback: the pool does not
            // claim the `empty_bpobj` feature, so the seed key names a fresh
            // empty bpobj).
            let dl_bpobj = mos.next_object();

            // The dir (type 12, 256-byte bonus): head + parent + child map +
            // props.
            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    dsobj,
                    parent_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    origin_snap, // `dd_origin_obj` — a clone of the origin snap (D5)
                    0,
                ),
                txg,
                &self.exec,
            )?;
            // The empty ZAPs: child map (type 13), props (type 15), snap-name
            // map (type 14) — each with a real ZAP type + a micro block 0.
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            // The deadlist (type 50, 320-byte bonus + a micro-ZAP header block
            // 0): C `dsl_deadlist_alloc` is `zap_create`, so the dnode carries
            // the `dsl_deadlist_phys_t` bonus AND a block-0 micro header; C's
            // `dsl_deadlist_load_tree` iterates the deadlist as a ZAP.
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE),
                txg,
                &self.arc,
                &self.exec,
            )?;
            // The seed bpobj (type 5, the 48-byte `bpobj_phys_t` bonus, no
            // data block — an empty bpobj's record lives in the bonus).
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset (type 16, 320-byte bonus): a clone of the origin
            // snap, `DS_FLAG_UNIQUE_ACCURATE` (not `DS_FLAG_INCONSISTENT`).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    origin_snap,
                    origin_creation_txg,
                    0,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire the segment into the parent dir's child map (the commit point;
        // C `zap_update` on the parent's `dd_child_dir_zapobj`).
        self.with_zap(txg, parent_childmap, |zap, io| {
            zap.update(segment.as_bytes(), dir, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry —
        // `mintxg 0 -> empty bpobj`, strictly below any blkptr birth (>= 1),
        // the entry *before* the birth C's `dsl_deadlist_insert` needs (a
        // lone key AT a blkptr's birth still panics — see
        // `create_with_config`).
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // D5 (O10): the clone bookkeeping (C `dsl_dataset_create_sync_dd`,
        // dsl_dataset.c:1256-1285): the clone's dsobj into BOTH the
        // origin snap's `ds_next_clones_obj` ZAP and the origin dir's
        // `dd_clones` ZAP (`zap_add_int` — hex key, dsobj value), plus the
        // origin snap's `ds_num_children++` (C `dsl_dataset.c:1266`). A C
        // `zfs destroy` of this dataset removes both entries and
        // decrements the count (dsl_destroy.c:1050-1101). C lazily
        // `zap_create`s each absent ZAP (an origin with zero clones has
        // both ids 0) — the `dd_clones` removal on the C side is
        // `VERIFY0`'d, so a missing ZAP is a kernel PANIC (the O10 L2
        // `l2o` panic class).
        if origin_snap != 0
            && self.datasets.contains_key(&origin_snap)
            && self.clone_bookkeeping_is_d5(origin_snap)
        {
            let (next_clones_zap, clones_zap) =
                self.ensure_clone_bookkeeping_zaps(origin_snap, txg)?;
            self.with_zap(txg, next_clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.with_zap(txg, clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.datasets
                .get_mut(&origin_snap)
                .expect("checked above")
                .ds
                .ds_num_children += 1;
            self.write_dataset(origin_snap, txg)?;
        }

        // The in-memory map (C `dp_map`), mirroring the on-disk records.
        let mut ds = DslDataset::new(dsobj, full_name.to_string(), self.creation_clock, txg, guid);
        ds.ds = DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: origin_creation_txg,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        ds.dd = DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: parent_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: origin_snap, // D5 (O10): a clone of the origin snap
            ..DslDirPhys::zeroed()
        };
        self.datasets.insert(dsobj, ds);
        // C charges the dataset-creation overhead to the pool root; the MVP
        // lands it on the direct parent's `usedchild` (one `DSL_DATASET_SPACE`).
        self.charge_creation(parent_dsobj, 0, txg)?;
        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array + the child's `ds_bp` wiring) at the next sync (K4).
        self.mos_dirty = true;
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
        // C counts the volume's whole `volsize` in the parent's `usedchild`
        // (upstream reserves it up front); the MVP lands both the `volsize`
        // and the creation overhead on the direct parent.
        self.charge_creation(parent_dsobj, volsize, txg)?;
        Ok(dsobj)
    }

    /// Resolve a caller name to its full form (C `zfs_dataset_*`'s name
    /// handling): the pool name and anything under it is taken as-is;
    /// anything else is relative to the pool root.
    pub fn resolve_name(&self, name: &str) -> OxideResult<String> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        if name == self.name
            || name.starts_with(&format!("{}/", self.name))
            || name.starts_with(&format!("{}@", self.name))
        {
            return Ok(name.to_string());
        }
        Ok(format!("{}/{}", self.name, name))
    }

    /// Destroy a dataset (C `dsl_dataset_destroy`, dsl_dataset.c:647): the
    /// pool root is refused (C `zfs destroy` → `EPERM`), a held dataset is
    /// refused (C `dsl_destroy_head_check` → `EBUSY`), a non-empty dataset
    /// is refused without `recursive` (C `zfs_dataset_destroy`'s
    /// "has children" check → `EBUSY`), a head with snapshots is refused
    /// without `recursive` (C `zfs destroy head` → `EBUSY`, the
    /// `busy_message` wording); otherwise the snapshots and the children
    /// are freed deepest-first and the dataset itself is reclaimed (the
    /// name-map entry first, then the MOS object — the C `dsl_destroy_sync`
    /// order).
    ///
    /// A `head@tag` name routes to the snapshot destroy (C `zfs destroy
    /// head@tag` → `dsl_dataset_destroy`'s snapshot path) — the head's
    /// unchain + charge-back ride on it.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotPermitted`] — the pool root;
    /// - [`Error::NotSupported`] — a `head@tag` name on a snapshot head;
    /// - [`Error::TemporarilyUnavailable`] — held, or children / snapshots
    ///   without `recursive` (all EBUSY in C);
    /// - the mapped ZIO error on a failure.
    pub fn destroy_dataset(
        &mut self,
        name: &str,
        txg: Txg,
        recursive: bool,
        defer: bool,
    ) -> OxideResult<()> {
        let full_name = self.resolve_name(name)?;
        // `zfs destroy head@tag` — the snapshot path (C routes `@`-names to
        // the snapshot destroy; the head's chain + charge-back ride on it).
        // C's `-d` is snapshot-only (`type = ZFS_TYPE_SNAPSHOT`), so only
        // this branch honors `defer`.
        if let Some((head, tag)) = full_name.rsplit_once('@') {
            return self.destroy_snaps(head, vec![tag.to_string()], txg, defer);
        }
        let dsobj = self
            .dataset_by_name(&full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        if dsobj == self.root_dsobj {
            return Err(Error::NotPermitted);
        }
        user_hold_check(self, dsobj)?;

        // The head's snapshots (C `zfs destroy head` → `EBUSY` without `-r`;
        // with `-r`, destroyed before the head).
        let snap_tags: Vec<String> = self
            .datasets
            .values()
            .find(|d| d.name == full_name)
            .map(|h| h.snapnames.keys().cloned().collect())
            .unwrap_or_default();
        if !snap_tags.is_empty() && !recursive {
            let _ = busy_message("destroy", &full_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }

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
            // The snapshots first (direct children of the head — destroyed
            // before the head itself), then the dataset children.
            for tag in snap_tags {
                self.destroy_one_snap(dsobj, &tag, txg, false)?;
            }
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

    // -- D5/O13 clone-bookkeeping protocol dispatch -------------------------

    /// Whether `origin_dsobj`'s clone bookkeeping uses the **D5**
    /// (C-parity) protocol — the `ds_num_children` counter plus the
    /// `ds_next_clones_obj` / `dd_clones` ZAPs — instead of the **O13**
    /// `dd_clones` count (the sites: [`Self::snap_clone_count`],
    /// [`Self::destroy_clone_bookkeeping`], the create-side half of
    /// [`Self::clone_dataset_new`] / [`Self::create_dataset_new`]).
    ///
    /// A member of [`Self::origin_datasets`] (the `$ORIGIN` pair and the
    /// imported snapshots carrying a `ds_next_clones_obj` ZAP) always does.
    /// So does any record with `ds_num_children != 0`: the fork stamps
    /// `ds_num_children = 1` on every snapshot it creates (the head counts
    /// as its first child, C `dsl_dataset.c:1773`) and a fork snapshot's
    /// `dd_clones` field is a `DSL_CLONES` ZAP id (type 52), never a count —
    /// so a non-zero `ds_num_children` unambiguously marks the C protocol,
    /// including an imported C snapshot that has never carried a clone
    /// (both ZAP ids still 0 — its D5 bookkeeping must lazily create them,
    /// C `dsl_dataset_create_sync_dd`). OX-native snapshots keep
    /// `ds_num_children == 0` (their O13 clone count lives in `dd_clones`).
    ///
    /// **Callers must pass a snapshot dsobj** (a clone origin — the sites
    /// above all do): an OX *head* counts its snapshots in
    /// `ds_num_children` too, but a head is never a clone origin, so it
    /// never reaches this predicate.
    fn clone_bookkeeping_is_d5(&self, origin_dsobj: u64) -> bool {
        self.origin_datasets.contains(&origin_dsobj)
            || self
                .datasets
                .get(&origin_dsobj)
                .is_some_and(|d| d.ds.ds_num_children != 0)
    }

    /// Ensure the origin snapshot's two clone-bookkeeping ZAPs exist, lazily
    /// creating each absent one (C `dsl_dataset_create_sync_dd`,
    /// dsl_dataset.c:1257-1274, `zap_create`s each on the first clone), and
    /// return the two ids. The record's `ds_next_clones_obj` / `dd_clones`
    /// fields are updated in memory; the caller persists them with
    /// [`Self::write_dataset`] **after** seeding the entries — the record
    /// referencing the ZAPs is the final write, so a crash before it leaves
    /// C's pre-state (plus at most leaked ZAPs), never a record pointing at
    /// a ZAP C cannot find.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `origin_dsobj`;
    /// - the mapped ZIO error on a create/write failure.
    fn ensure_clone_bookkeeping_zaps(
        &mut self,
        origin_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<(u64, u64)> {
        let mut next_clones_zap = self
            .datasets
            .get(&origin_dsobj)
            .ok_or(Error::DatasetNotFound)?
            .ds
            .ds_next_clones_obj;
        let mut clones_zap = self
            .datasets
            .get(&origin_dsobj)
            .ok_or(Error::DatasetNotFound)?
            .dd
            .dd_clones;
        if next_clones_zap != 0 && clones_zap != 0 {
            return Ok((next_clones_zap, clones_zap));
        }
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if next_clones_zap == 0 {
                let z = mos.next_object();
                mos.create_object(
                    z,
                    MOS_BLOCKSIZE,
                    ot::NEXT_CLONES,
                    ot::NONE,
                    &[],
                    txg,
                    &self.exec,
                )?;
                mos.write(z, 0, zap_block0(MOS_BLOCKSIZE), txg, &self.arc, &self.exec)?;
                next_clones_zap = z;
            }
            if clones_zap == 0 {
                let z = mos.next_object();
                mos.create_object(
                    z,
                    MOS_BLOCKSIZE,
                    ot::DSL_CLONES,
                    ot::NONE,
                    &[],
                    txg,
                    &self.exec,
                )?;
                mos.write(z, 0, zap_block0(MOS_BLOCKSIZE), txg, &self.arc, &self.exec)?;
                clones_zap = z;
            }
            self.sb = mos.close();
        }
        if let Some(snap) = self.datasets.get_mut(&origin_dsobj) {
            snap.ds.ds_next_clones_obj = next_clones_zap;
            snap.dd.dd_clones = clones_zap;
        }
        Ok((next_clones_zap, clones_zap))
    }

    /// Count the live clones of an origin snapshot (protocol-dispatched —
    /// the OX read-side of C `dsl_dataset_phys(ds)->ds_num_children > 1`,
    /// the "has clones" test):
    ///
    /// - **D5** (a C-parity origin — [`Self::clone_bookkeeping_is_d5`]: the
    ///   `$ORIGIN` pair, any imported snapshot carrying a
    ///   `ds_next_clones_obj` ZAP, or any C snapshot with
    ///   `ds_num_children != 0`): the
    ///   `ds_next_clones_obj` ZAP's entry count (C `zap_count`; the ZAP is
    ///   lazily allocated, so a non-zero id with count 0 means the last
    ///   clone's entry was already removed — and a zero id, a C snapshot
    ///   with no clones, reads 0);
    /// - **O13** (an OX snapshot's clone counter): the `dd_clones` count
    ///   field.
    ///
    /// Feeds the [`Self::destroy_one_snap`] gate and the
    /// [`Self::free_dataset_new`] rmorigin "last clone" predicate.
    fn snap_clone_count(&mut self, snap_dsobj: u64, txg: Txg) -> OxideResult<u64> {
        let (is_d5, next_clones, dd_clones) = {
            let d = self
                .datasets
                .get(&snap_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            (
                self.clone_bookkeeping_is_d5(snap_dsobj),
                d.ds.ds_next_clones_obj,
                d.dd.dd_clones,
            )
        };
        if is_d5 {
            if next_clones == 0 {
                Ok(0)
            } else {
                self.with_zap(txg, next_clones, |zap, io| zap.count(io))
            }
        } else {
            Ok(dd_clones)
        }
    }

    /// Release one clone ref from the origin snapshot (C
    /// `dsl_destroy_head_sync_impl`'s clone bookkeeping, dsl_destroy.c:1050-1101).
    /// Two protocols share this spot (the [`Self::origin_datasets`] dispatch):
    ///
    /// - **D5** (a C-parity origin, [`Self::clone_bookkeeping_is_d5`]):
    ///   the origin snap's
    ///   `ds_num_children--` plus a `zap_remove` from BOTH the origin snap's
    ///   `ds_next_clones_obj` ZAP and the origin dir's `dd_clones` ZAP (C
    ///   tolerates `ENOENT` on the removal — the upgrade path).
    /// - **O13** (an OX snapshot's clone counter): the `dd_clones` count
    ///   decrement.
    ///
    /// The origin may already be gone (a deferred destroy freed it first);
    /// the write is guarded by the same lookup (`write_dataset` would
    /// otherwise error `DatasetNotFound` on the freed dsobj).
    fn destroy_clone_bookkeeping(
        &mut self,
        origin_snap_dsobj: u64,
        clone_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if origin_snap_dsobj == 0 || !self.datasets.contains_key(&origin_snap_dsobj) {
            return Ok(());
        }
        if self.clone_bookkeeping_is_d5(origin_snap_dsobj) {
            let (next_clones_zap, clones_zap) = self
                .datasets
                .get(&origin_snap_dsobj)
                .map(|o| (o.ds.ds_next_clones_obj, o.dd.dd_clones))
                .unwrap_or((0, 0));
            if let Some(snap) = self.datasets.get_mut(&origin_snap_dsobj) {
                snap.ds.ds_num_children = snap.ds.ds_num_children.saturating_sub(1);
            }
            self.write_dataset(origin_snap_dsobj, txg)?;
            for zobj in [next_clones_zap, clones_zap] {
                if zobj == 0 {
                    continue;
                }
                match self.with_zap(txg, zobj, |zap, io| {
                    zap.remove(&zap_map_key(clone_dsobj), io)
                }) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(snap) = self.datasets.get_mut(&origin_snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_sub(1);
            self.write_dataset(origin_snap_dsobj, txg)?;
        }
        Ok(())
    }

    /// Reclaim a snapshot record + unchain it from its head (the free +
    /// unchain half of [`Self::destroy_one_snap`]; the gates — the defer-park
    /// and the EBUSY clone/hold checks — stay in `destroy_one_snap`). Also
    /// called by the [`Self::free_dataset_new`] rmorigin (C
    /// `dsl_destroy_head_sync_impl`'s `dsl_destroy_snapshot_sync_impl(prev,
    /// B_FALSE, tx)` after the dir destroy, dsl_destroy.c:1169-1175).
    fn free_snap_and_unchain(&mut self, head_dsobj: u64, tag: &str, txg: Txg) -> OxideResult<()> {
        // Capture the snap's identity + the chain links before any `mut self`
        // I/O (NLL: don't hold the `datasets` borrow).
        let (snap_name, snap_dsobj, next_snap_obj, prev_snap_obj, prev_snap_txg) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{}@{}", head.name, tag);
            let (next_snap_obj, prev_snap_obj, prev_snap_txg) = self
                .datasets
                .get(&snap_dsobj)
                .map(|s| {
                    (
                        s.ds.ds_next_snap_obj,
                        s.ds.ds_prev_snap_obj,
                        s.ds.ds_prev_snap_txg,
                    )
                })
                .unwrap_or((0, 0, 0));
            (
                snap_name,
                snap_dsobj,
                next_snap_obj,
                prev_snap_obj,
                prev_snap_txg,
            )
        };
        // The record reclaim (layout-dispatched, child before parent).
        if self.layout == DslLayout::New {
            self.free_snapshot_new(&snap_name, snap_dsobj, txg)?;
        } else {
            self.name_remove(&snap_name, txg)?;
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(snap_dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.datasets.remove(&snap_dsobj);
        }
        // The head: unchain + the charge-back (C `dsl_dataset_destroy_snap_sync`
        // prev/next rewiring + dir-undirty). The OX chain is newest-first via
        // `ds_next_snap_obj`, so the head's `ds_next_snap_obj` (when it
        // pointed at the freed record) and every surviving link into it skip
        // to the record's successor.
        {
            let head = self
                .datasets
                .get_mut(&head_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            head.ds.ds_num_children = head.ds.ds_num_children.saturating_sub(1);
            if head.ds.ds_next_snap_obj == snap_dsobj {
                head.ds.ds_next_snap_obj = next_snap_obj;
            }
            // G5 (C `dsl_destroy.c:465-467`): the C-convention two-way chain
            // also rewires the head's `ds_prev_snap_obj` (its newest-snap
            // link) — for a head's only snap this clears it to the snap's own
            // (older) link (0). Mutually exclusive with the OX
            // `ds_next_snap_obj` guard above (the C-shape head's
            // `ds_next_snap_obj` is 0).
            if head.ds.ds_prev_snap_obj == snap_dsobj {
                head.ds.ds_prev_snap_obj = prev_snap_obj;
                head.ds.ds_prev_snap_txg = prev_snap_txg;
            }
            let _ = head.snapnames.remove(tag);
        }
        let survivors: Vec<u64> = self
            .dataset(head_dsobj)
            .map(|h| h.snapnames.values().copied().collect())
            .unwrap_or_default();
        for survivor in survivors {
            if let Some(snap) = self.datasets.get_mut(&survivor) {
                if snap.ds.ds_next_snap_obj == snap_dsobj {
                    snap.ds.ds_next_snap_obj = next_snap_obj;
                    self.write_dataset(survivor, txg)?;
                }
            }
        }
        self.snapshot_unduse_space(head_dsobj, DSL_DATASET_SPACE);
        self.write_dataset(head_dsobj, txg)?;
        Ok(())
    }

    /// Reclaim one dataset (C `dsl_destroy_sync`'s durable order). The
    /// destroyed dataset's holds are released to its parent **first** (C
    /// reserves early — `dsl_destroy.c:1037`), then the record is reclaimed
    /// (layout-dispatched, child before parent): on the NEW C-importable
    /// layout via [`Self::free_dataset_new`] (which carries the clone
    /// bookkeeping + rmorigin), on the OLD name-ZAP layout the name-map
    /// entry + the volume / dataset objects are freed, then the clone
    /// bookkeeping.
    ///
    /// A destroyed **clone** releases one clone ref from its origin
    /// snapshot ([`Self::destroy_clone_bookkeeping`], protocol-dispatched):
    /// the pool's origin snap (D5, O10) gets the C-parity `ds_num_children--`
    /// and `zap_remove` bookkeeping; a non-origin snap (O13) gets the
    /// `dd_clones` counter decrement. Either way a formerly-cloned snapshot
    /// becomes destroyable again (the [`Self::destroy_one_snap`] gate).
    fn free_dataset(&mut self, full_name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        // The destroyed dataset's holds + parent, captured before the record
        // goes (NLL: the free below removes it from `self.datasets`, and
        // `dataset_chain` is empty afterwards). The parent's dsobj falls
        // back to the name prefix for OLD-layout clones (which leave
        // `dd_parent_obj` 0).
        let (
            origin_snap_dsobj,
            origin_head_dsobj,
            parent_dsobj,
            extra,
            referenced,
            refr_excess,
            rsrv_excess,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let origin_snap_dsobj = d.dd.dd_origin_obj;
            let parent_dsobj = self.parent_dataset_of(d).map(|p| p.dsobj).or_else(|| {
                d.name.rsplit_once('/').and_then(|(prefix, _)| {
                    self.datasets
                        .values()
                        .find(|x| x.name == prefix)
                        .map(|x| x.dsobj)
                })
            });
            // The volume's `volsize` (charged to the parent at create), else 0.
            let extra = if d.vol_obj != 0 {
                d.props
                    .get("volsize")
                    .ok()
                    .and_then(|v| match v {
                        DslPropValue::Int(i) => Some(i),
                        _ => None,
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let referenced = d.ds.ds_referenced_bytes;
            let reservation = d
                .props
                .get("reservation")
                .ok()
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            let refreservation = d
                .props
                .get("refreservation")
                .ok()
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            let used = d.dd.dd_used_bytes;
            // C destroy release: `refreservation` excess over the unique space
            // (MVP proxy: `referenced`), and the `reservation` excess over the
            // used space — both were rolled into the parent at set time.
            let refr_excess = (i128::from(refreservation) - i128::from(referenced)).max(0) as u64;
            let rsrv_excess = (i128::from(reservation) - i128::from(used)).max(0) as u64;
            // The clone's origin head (K5 D3.3) — captured before the record
            // goes, so the clone-space release below can charge it.
            let origin_head_dsobj = self.origin_head_of(dsobj).unwrap_or(0);
            (
                origin_snap_dsobj,
                origin_head_dsobj,
                parent_dsobj,
                extra,
                referenced,
                refr_excess,
                rsrv_excess,
            )
        };
        // Release the destroyed dataset's holds to its parent (C
        // `dsl_destroy.c`'s reservation release — C does this EARLY, before
        // the data/deadlist frees, dsl_destroy.c:1037): the creation overhead
        // + `volsize` + the `refreservation` excess under `DD_USED_CHILD`, the
        // `reservation` excess under `DD_USED_CHILD_RSRV`. Charged to the
        // parent directly (never routed through the child, whose own
        // reservation floor would zero the release).
        if let Some(parent) = parent_dsobj {
            self.release_destruction(parent, extra, refr_excess, rsrv_excess, txg)?;
        }
        // The record reclaim (layout-dispatched, child before parent).
        if self.layout == DslLayout::New {
            // The NEW layout's clone bookkeeping (G3) + rmorigin (G2) live
            // inside `free_dataset_new` (C interleaves the bookkeeping
            // between the data free and the snapnames free —
            // dsl_destroy.c:1087-1099).
            self.free_dataset_new(full_name, dsobj, txg)?;
        } else {
            let vol_obj = self.datasets.get(&dsobj).map(|d| d.vol_obj).unwrap_or(0);
            self.name_remove(full_name, txg)?;
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if vol_obj != 0 {
                mos.free_object(vol_obj, txg, &self.arc, &self.exec)?;
            }
            mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.datasets.remove(&dsobj);
            // The OLD layout's clone bookkeeping (G3): release this clone's
            // ref from the origin snap (protocol-dispatched — the O13
            // `dd_clones` decrement, since the OLD layout has no D5 origin).
            self.destroy_clone_bookkeeping(origin_snap_dsobj, dsobj, txg)?;
        }
        // A destroyed **clone** releases the space it used against its own
        // dir (K5 D3.3 — the inverse of [`Self::diduse_block`]'s charge):
        // its `referenced` (its unique space) already left its own
        // `dd_used_bytes` at block-kill time, so only the pool's dirty
        // space is released here. The origin itself is untouched (C model —
        // a clone's writes never charged the head's `usedrefreserv`).
        if origin_head_dsobj != 0 && referenced > 0 {
            self.dirty_space = self.dirty_space.saturating_sub(referenced);
        }
        Ok(())
    }

    /// C `bpobj_decr_empty` (bpobj.c:60-75): decrement the `EMPTY_BPOBJ`
    /// feature refcount in the `features_for_write` ZAP (keyed by the
    /// `com.delphix:empty_bpobj` GUID), then — on reaching 0 — `zap_remove`
    /// the pool dir's `empty_bpobj` key **and** free the shared bpobj object
    /// (C order: the key first, then the object), dropping the pool's cached
    /// id (`dp_empty_bpobj = 0`).
    ///
    /// This is the B1 (99.08) fix: the M1 corruption was the unconditional
    /// `free_object` of a pool-**shared** bpobj on the first dataset's
    /// destroy — the second destroy then freed an already-freed object
    /// (`Objset::free_object` → `NotFound` → "dataset does not exist"). C
    /// never frees the shared object until the last refcount drops; a
    /// double-free of it is even a C panic (`bpobj_free`'s
    /// `ASSERT(obj != dp_empty_bpobj)`).
    ///
    /// The refcount semantics are C `feature_do_action` / `feature_sync`
    /// (zfeature.c): `VERIFY refcount != 0`, decrement, and `zap_update` the
    /// **new** count — the entry **stays** in the ZAP (even at 0; the next
    /// `bpobj_alloc_empty` re-activates the feature on a fresh object).
    ///
    /// A B→A pool that created private per-dataset seeds has `empty_bpobj =
    /// None` (no pool dir key): nothing to decrement — the caller only
    /// reaches this when a deadlist entry names the cached shared id, so the
    /// `None` guard is belt-and-braces.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the `EMPTY_BPOBJ` refcount entry is missing or
    ///   already 0 (C's `VERIFY3U(refcount, !=, 0)` panic, mapped);
    /// - the mapped ZIO error on a ZAP / object-free failure.
    fn bpobj_decr_empty(&mut self, txg: Txg) -> OxideResult<()> {
        let empty = match self.empty_bpobj {
            Some(e) => e,
            None => return Ok(()),
        };
        let fw = match self.features_write_obj {
            Some(f) => f,
            // A live `empty_bpobj` key implies a C-origin pool, which always
            // carries the `features_for_write` ZAP (C pool create stamps every
            // feature into it); the guard covers the unmodeled shape only.
            None => return Ok(()),
        };
        let new_count = self.with_zap(txg, fw, |zap, io| {
            let cur = zap
                .lookup(EMPTY_BPOBJ_GUID, io)
                .map_err(|_| Error::Corrupt)?; // C VERIFY: the entry exists
            if cur == 0 {
                return Err(Error::Corrupt); // C `VERIFY3U(refcount, !=, 0)`
            }
            let next = cur - 1;
            zap.update(EMPTY_BPOBJ_GUID, next, io)?; // C `feature_sync`
            Ok(next)
        })?;
        if new_count == 0 {
            // C `bpobj_decr_empty`'s inactive branch: the pool dir key goes
            // first, then the object (`dp->dp_empty_bpobj = 0`).
            self.with_zap(txg, NAME_ZAP_OBJ, |zap, io| zap.remove(b"empty_bpobj", io))?;
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(empty, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.empty_bpobj = None;
        }
        Ok(())
    }

    /// C `dsl_deadlist_free` (dsl_deadlist.c:388-415): iterate **all** of the
    /// deadlist ZAP's entries; each value names a bpobj — the pool's shared
    /// `empty_bpobj` (the `com.delphix:empty_bpobj` feature) is
    /// refcount-decremented ([`Self::bpobj_decr_empty`], B1 99.08), every
    /// other bpobj is freed; finally the deadlist ZAP object itself is freed
    /// (C line 414).
    ///
    /// The OLD `deadlist_seed_bpobj` path read only the `mintxg 0` seed entry
    /// and freed it unconditionally — the M1 bug on a C-origin pool's shared
    /// bpobj. This iterates the whole table (C `zap_cursor_retrieve` loop),
    /// which is also the shape for deadlists that accumulated entries before
    /// the destroy.
    ///
    /// NEW-layout deadlists are always a ZAP (C `dsl_deadlist_alloc` is
    /// `zap_create`; C's `doi_type == DMU_OT_BPOBJ` early return covers legacy
    /// pools OX never writes).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a refcount violation in the shared-bpobj case
    ///   (see [`Self::bpobj_decr_empty`]);
    /// - [`Error::NotFound`] — a deadlist entry names an object that is not
    ///   in the MOS registry (a crashed create); the C cursor loop would
    ///   `VERIFY0(bpobj_open)`-panic on it;
    /// - the mapped ZIO error on a ZAP / object-free failure.
    fn destroy_deadlist(&mut self, deadlist: u64, txg: Txg) -> OxideResult<()> {
        if deadlist == 0 {
            return Ok(());
        }
        let objs: Vec<u64> = self.with_zap(txg, deadlist, |zap, io| {
            let mut cursor = zap.cursor_init(io)?;
            let mut objs = Vec::new();
            while let Some(attr) = cursor.next() {
                objs.push(attr.value);
            }
            Ok(objs)
        })?;
        for obj in objs {
            if self.empty_bpobj == Some(obj) {
                self.bpobj_decr_empty(txg)?;
            } else if obj != 0 {
                let mut mos =
                    Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
                mos.free_object(obj, txg, &self.arc, &self.exec)?;
                self.sb = mos.close();
            }
        }
        // The deadlist ZAP itself (C `dmu_object_free(os, dlobj)`, line 414).
        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.free_object(deadlist, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        Ok(())
    }

    /// C `delete_dataset_errlog` (spa_errlog.c:1342-1365) over one top ZAP:
    /// find the entry whose key decodes to `dsobj` (C `zap_update_int_key` —
    /// the same `"%llx"` hex form as [`zap_map_key`], decoded by C
    /// `name_to_object`'s base-16 `zfs_strtonum`), `zap_remove` it, and free
    /// the per-dataset errlog ZAP it names.
    ///
    /// B5 (99.08): the `head_errlog` leak — C frees the destroyed head's
    /// per-ds errlog ZAP as the **last** object of the destroy (`spa_delete_
    /// dataset_errlog`, dsl_destroy.c:1177, after the dir record). Without
    /// this, a C-origin pool accumulates an unbounded per-destroy leak (the
    /// top ZAP's entry outlives every destroy of its head).
    ///
    /// A top ZAP with no matching entry is a no-op (C `break`s on the match;
    /// a fresh C pool's top ZAPs are empty). `top_obj == 0` / absent key is a
    /// B→A pool (no errlogs on disk) — the C `spa_err_obj == 0` early return.
    ///
    /// # Errors
    ///
    /// - the mapped ZIO error on a ZAP / object-free failure.
    fn delete_dataset_errlog(&mut self, top_obj: u64, dsobj: u64, txg: Txg) -> OxideResult<()> {
        if top_obj == 0 {
            return Ok(());
        }
        let (name, per_ds): (Vec<u8>, u64) = self.with_zap(txg, top_obj, |zap, io| {
            let mut cursor = zap.cursor_init(io)?;
            while let Some(attr) = cursor.next() {
                // The key is C `zap_add_int_key`'s hex ASCII (NUL-padded to
                // 8); decode base-16 (C `name_to_object` → `zfs_strtonum`).
                let end = attr
                    .name
                    .iter()
                    .position(|b| *b == 0)
                    .unwrap_or(attr.name.len());
                let head_ds = match core::str::from_utf8(&attr.name[..end]) {
                    Ok(s) => match u64::from_str_radix(s, 16) {
                        Ok(v) => v,
                        Err(_) => continue, // not an int key (pre-HEAD_ERRLOG name)
                    },
                    Err(_) => continue,
                };
                if head_ds == dsobj {
                    return Ok((attr.name, attr.value));
                }
            }
            Ok((Vec::new(), 0))
        })?;
        if name.is_empty() {
            return Ok(());
        }
        // C order: the entry goes first, then the per-ds ZAP object.
        self.with_zap(txg, top_obj, |zap, io| zap.remove(&name, io))?;
        if per_ds != 0 {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(per_ds, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        Ok(())
    }

    /// Return `dsobj`'s entire data-objset to the pool's allocator (C
    /// `dsl_dataset_destroy_sync`'s data half). Blocks are freed **with the
    /// C birth gate** (`free_object_gated`): only blocks born strictly after
    /// `snap_txg` (the dataset's `ds_prev_snap_txg`) are released — the shared
    /// blocks (born `<= snap_txg`) that a snapshot / origin still references
    /// survive (B2, 99.08; C `traverse_dataset(ds, ds_prev_snap_txg, …)`).
    /// For a dataset whose data is all unique (born after its origin — the
    /// normal C case), this is the full free the "no leak" invariants expect.
    ///
    /// Each object's data blocks (the dnode's full bptree — `load_dnode`'s
    /// `load_blocks` walks the interior levels, so `free_object` returns them
    /// too; the C-view branch of [`Objset::free_object_gated`] leaves the
    /// shared-array record to the array block's own free below), the dnode-
    /// array level-0 blocks, the interior chain, and the `objset_phys_t` root.
    ///
    /// A hole `ds_bp` (a created-but-never-synced dataset) allocates no
    /// data blocks — the free is a no-op (C: the root was never written).
    ///
    /// Must run **before** the dataset record and the objset's registry go
    /// ([`Self::free_dataset_new`]'s `datasets.remove` / the object frees)
    /// and before the next [`Self::sync`] (a destroyed dataset left in
    /// `data_dirty` would re-pack — and re-wire a `ds_bp` for — a dataset
    /// whose MOS record is gone).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj` and no
    ///   registered objset either;
    /// - [`Error::Corrupt`] — a hole `ds_bp` on a registered objset, or a
    ///   bad data-objset root / dnode array;
    /// - the mapped ZIO error on a read / free failure.
    fn free_data_objset_blocks(&mut self, dsobj: u64, txg: Txg, snap_txg: Txg) -> OxideResult<()> {
        let root_bp = match self.datasets.get(&dsobj) {
            Some(ds) => BlkPtr::from_raw(ds.ds.ds_bp),
            None => return Ok(()),
        };
        if root_bp.is_hole() {
            return Ok(());
        }
        // 1) Each object's data blocks (the full bptree, child-before-parent
        //    order is irrelevant — the frees are allocator bookkeeping only,
        //    the durable step is the space-map pass at the next sync). The
        //    birth gate (`free_object_gated`) keeps the shared blocks that a
        //    snapshot / origin still references (B2).
        let mut os = self.open_dataset_objset(dsobj, txg)?;
        let objects: Vec<u64> = self
            .sb
            .objset(dsobj)
            .expect("the objset just registered")
            .objects
            .keys()
            .copied()
            .collect();
        for objid in objects {
            os.free_object_gated(objid, txg, snap_txg, &self.arc, &self.exec)?;
        }
        self.sb = os.close();
        // 2) The structural blocks: the level-0 dnode-array blocks, the
        //    interior chain, and the objset root (deduped by offset — a
        //    valid C tree references each exactly once, but the guard is
        //    cheap insurance against a corrupted double reference).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
        if let Some(offs) = self.data_offs.get(&dsobj) {
            let ind_size = 1u64 << offs.indblkshift;
            let mut freed = BTreeSet::new();
            for off in offs.level0.iter().flatten() {
                if freed.insert(*off) {
                    self.sb.free_block(*off, DNODE_ARRAY_BLK);
                }
            }
            for off in offs.interior.iter().flatten() {
                if freed.insert(*off) {
                    self.sb.free_block(*off, ind_size);
                }
            }
            if let Some(off) = offs.root {
                if freed.insert(off) {
                    self.sb.free_block(off, OBJSET_PHYS_SIZE_V3 as u64);
                }
            }
        }
        Ok(())
    }

    /// Reclaim one dataset on the NEW C-importable layout, in C's commit
    /// order (B4, 99.08): birth-gated data free (B2) → deadlist (B1) →
    /// clone bookkeeping (G3) → snapnames ZAP → ds record → childmap ZAP →
    /// props ZAP → the head's own `dd_clones` ZAP (G6) → **name `zap_remove`
    /// from the parent childmap (the LAST durable write — the commit
    /// point)** → dir record → rmorigin (G2) → the head errlog (B5, the
    /// LAST object of C's destroy, dsl_destroy.c:1177).
    ///
    /// C's order (dsl_destroy.c:1074 data/deadlist → 1087-1099 clone
    /// bookkeeping → 1157 snapnames → 1165 ds record → `dsl_dir_destroy_sync`
    /// 868 childmap → 869 props → 870-871 `dd_clones` → 874 name → 879 dir →
    /// 1169-1175 rmorigin → 1177 errlog) is the **only** order whose
    /// mid-sequence failure is retryable: the name (the destroy's identity
    /// in C's `dsl_dataset_hold_name` / `dp_map`) survives until the commit
    /// point, so a crashed destroy is re-openable and a fresh destroy
    /// completes it (C `dsl_destroy_inconsistent` sweeps the remainder). OX
    /// is write-through (no atomic tx), so the ordering — not a transaction —
    /// is the retry guarantee.
    ///
    /// The clone bookkeeping (G3) moves here from the outer
    /// [`Self::free_dataset`] (C interleaves it between the data free and
    /// the snapnames free — dsl_destroy.c:1087-1099). The **rmorigin** (G2)
    /// fires when this destroy is the LAST clone of a parked (deferred)
    /// origin snap: the snap is reclaimed after the dir record (C
    /// `dsl_destroy_head_sync_impl`'s `dsl_destroy_snapshot_sync_impl(prev,
    /// B_FALSE, tx)`, dsl_destroy.c:1169-1175) — reachable only for OX-shape
    /// origin snaps (the C-shape pool root is a NotPermitted remaining clone).
    fn free_dataset_new(&mut self, full_name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        // Capture the dataset's seven objects + the parent's child map + the
        // birth-gate threshold (`ds_prev_snap_txg`) + the clone/origin
        // bookkeeping before any `mut self` I/O (NLL: don't hold the
        // `datasets` borrow).
        let (
            dir,
            childmap,
            props,
            snapmap,
            deadlist,
            parent_childmap,
            snap_txg,
            origin_dd_clones,
            origin_snap_dsobj,
            origin_snap_name,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let dir = d.ds.ds_dir_obj;
            let childmap = d.dd.dd_child_dir_zapobj;
            let props = d.dd.dd_props_zapobj;
            let snapmap = d.ds.ds_snapnames_zapobj;
            let deadlist = d.ds.ds_deadlist_obj;
            // The C birth-gate threshold (B2, 99.08): blocks born <= this are
            // shared with the dataset's origin / previous snapshot and survive
            // the destroy (C `traverse_dataset(ds, ds_prev_snap_txg, …)`).
            let snap_txg = Txg::from_u64(d.ds.ds_prev_snap_txg);
            let parent_childmap = full_name
                .rsplit_once('/')
                .and_then(|(prefix, _)| self.datasets.values().find(|p| p.name == prefix))
                .map(|p| p.dd.dd_child_dir_zapobj)
                .unwrap_or(0);
            // G6: the destroyed dataset's own `dd_clones` (a ZAP id in the D5
            // C-parity origin; the O13 clone count otherwise).
            let origin_dd_clones = d.dd.dd_clones;
            // G2: this dataset's origin snapshot (if it is a clone) + its
            // name (for the rmorigin's head/tag resolution).
            let origin_snap_dsobj = d.dd.dd_origin_obj;
            let origin_snap_name = (origin_snap_dsobj != 0)
                .then(|| {
                    self.datasets
                        .get(&origin_snap_dsobj)
                        .map(|s| s.name.clone())
                })
                .flatten();
            (
                dir,
                childmap,
                props,
                snapmap,
                deadlist,
                parent_childmap,
                snap_txg,
                origin_dd_clones,
                origin_snap_dsobj,
                origin_snap_name,
            )
        };

        // G2 (C `dsl_destroy.c:1029-1033`): rmorigin = this destroy is the
        // LAST clone of a parked (deferred) origin snap. Computed BEFORE the
        // clone bookkeeping below (which decrements the clone count) — the
        // "last clone" predicate reads the pre-decrement count.
        let rmorigin = origin_snap_dsobj != 0
            && self.datasets.get(&origin_snap_dsobj).is_some_and(|s| {
                s.ds.ds_flags & DS_FLAG_DEFER_DESTROY != 0 && s.userholds.is_empty()
            })
            && matches!(self.snap_clone_count(origin_snap_dsobj, txg), Ok(1));

        // 1) The dataset's data-objset blocks, birth-gated (B2): the unique
        //    blocks (born after `snap_txg`) go back to the allocator, the
        //    shared blocks a snapshot / origin still references survive
        //    (C `dsl_destroy_head_sync_impl`'s data half — C frees the
        //    deadlist a hair earlier; the two are independent frees, and the
        //    name removal below is the only order a retry depends on).
        self.free_data_objset_blocks(dsobj, txg, snap_txg)?;

        // 2) The deadlist (B1: the pool-shared `empty_bpobj` is
        //    refcount-decremented — never double-freed — the rest freed;
        //    the deadlist ZAP freed last, C dsl_deadlist.c:414).
        self.destroy_deadlist(deadlist, txg)?;

        // 2.5) G3 (C dsl_destroy.c:1087-1099): release this clone's ref from
        //      the origin snap (the `ds_num_children--` / `dd_clones--` +
        //      the `zap_remove` bookkeeping, protocol-dispatched).
        self.destroy_clone_bookkeeping(origin_snap_dsobj, dsobj, txg)?;

        // 3) The snapnames ZAP (C dsl_destroy.c:1157) + the ds record
        //    (C 1165) + the childmap ZAP (C 868) + the props ZAP (C 869) +
        //    the head's own `dd_clones` ZAP (G6, C 870-871) — freed **by
        //    slot** (the C-view branch of `Objset::free_object` skips the
        //    record free — the shared array block is re-packed, not freed,
        //    by the `assemble_mos_root` at the next sync).
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            for obj in [snapmap, dsobj, childmap, props] {
                if obj != 0 {
                    mos.free_object(obj, txg, &self.arc, &self.exec)?;
                }
            }
            // G6 (C `dsl_dir_destroy_sync`, dsl_destroy.c:870-871): the
            // head's own `dd_clones` ZAP. Only for a D5 C-parity origin
            // (where `dd_clones` is a ZAP id, not the O13 clone count —
            // freeing a count would be a corruption).
            if self.origin_datasets.contains(&dsobj) && origin_dd_clones != 0 {
                mos.free_object(origin_dd_clones, txg, &self.arc, &self.exec)?;
            }
            self.sb = mos.close();
        }

        // 4) **The commit point (the LAST durable write, B4)**: unwire the
        //    segment from the parent's child map (C `zap_remove` on the
        //    parent's `dd_child_dir_zapobj`, dsl_destroy.c:874). A failure
        //    before this leaves the name present — the dataset is still
        //    visible, still named, and a fresh destroy completes it.
        if parent_childmap != 0 {
            if let Some((_, segment)) = full_name.rsplit_once('/') {
                self.with_zap(txg, parent_childmap, |zap, io| {
                    zap.remove(segment.as_bytes(), io)
                })?;
            }
        }

        // 5) The dir record (C dsl_destroy.c:879 — after the name removal).
        if dir != 0 {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(dir, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }

        // 5.5) G2 (C dsl_destroy.c:1169-1175): rmorigin — the last clone of
        //      a parked origin snap triggers the snap's destroy (after the
        //      dir record, before the errlog). Resolve the head + tag from
        //      the origin snap's name (`head@tag`).
        if rmorigin {
            if let Some((head_name, tag)) =
                origin_snap_name.as_deref().and_then(|n| n.rsplit_once('@'))
            {
                let head_name = head_name.to_string();
                let tag = tag.to_string();
                if let Some(head_dsobj) = self
                    .datasets
                    .values()
                    .find(|d| d.name == head_name)
                    .map(|d| d.dsobj)
                {
                    self.free_snap_and_unchain(head_dsobj, &tag, txg)?;
                }
            }
            // The origin snap is gone (freed above); drop it from the O1
            // hole-filling exemption set. The origin HEAD stays (it still
            // needs the exemption).
            self.origin_datasets.remove(&origin_snap_dsobj);
        }

        // 6) The head errlog — the LAST object of C's destroy (B5,
        //    dsl_destroy.c:1177): the head's entry in each `head_errlog`
        //    top ZAP + its per-ds errlog ZAP (a no-op on a B→A pool — OX
        //    create writes no errlogs).
        if let Some(scrub) = self.errlog_scrub {
            self.delete_dataset_errlog(scrub, dsobj, txg)?;
        }
        if let Some(last) = self.errlog_last {
            self.delete_dataset_errlog(last, dsobj, txg)?;
        }

        // 7) In-memory cleanup.
        self.datasets.remove(&dsobj);
        // The freed dataset's data-objset root is no longer referenced
        // (the re-packed dnode array drops its slots) and the dataset
        // graph changed: refresh the C-visible MOS at the next sync (K4).
        self.data_root_offs.remove(&dsobj);
        // The destroyed dataset's per-dataset state must not outlive it:
        // a lingering `data_dirty` entry would re-pack (and re-wire a
        // `ds_bp` for — `assemble_data_root` → `wire_dataset_bp` →
        // `Corrupt`) a dataset whose MOS record is gone, and a lingering
        // registry / view would answer `open_dataset_objset` for a dead id.
        self.data_offs.remove(&dsobj);
        self.data_dirty.remove(&dsobj);
        self.sb.objsets.remove(&dsobj);
        self.sb.c_views.retain(|(os_id, _), _| *os_id != dsobj);
        self.mos_dirty = true;
        Ok(())
    }

    // -- snapshots (C `zfs snapshot` / `zfs destroy head@*`) ---------------

    /// Create a snapshot (C `zfs snapshot` → `dsl_dataset_create_snapshot`
    /// → `dsl_dataset_snapshot_sync`): the head exists and is not itself a
    /// snapshot, the tag is unique among the head's snapshots, and the head
    /// passes the space gate. The snapshot is a **record**, not data: the
    /// MVP persists the snapshot's own record object(s) (OLD layout: one
    /// MOS object + the name-ZAP entry `pool/head@tag`; NEW layout: the
    /// full dir + dataset + ZAPs object set, named in the head's
    /// `ds_snapnames_zapobj` under the `tag`) — all data blocks stay in the
    /// head's dnode (the COW'd-out blocks are the K6 deadlist/bpobj territory).
    ///
    /// Space: the record's [`DSL_DATASET_SPACE`] is charged to the **head's**
    /// dir (`dd_used_bytes` + `dd_used_breakdown[DD_USED_SNAP]` + the pool's
    /// dirty space — not `block_born`, which would also bump the head's
    /// `referenced_bytes`, which a snapshot (all shared) does not), and to
    /// the snapshot's own dir under `DD_USED_HEAD` (its own record).
    ///
    /// Chain: the new record takes the head's position in the snapshot
    /// chain (newest-first: `snap.ds_prev_snap_obj/txg` = the head's, `snap.
    /// ds_next_snap_obj` = the head's old next) and the head's
    /// `ds_next_snap_obj` advances to the new record (C
    /// `dsl_dataset_snapshot_sync`'s prev/next wiring); the head's
    /// `ds_num_children` counts the new snapshot.
    ///
    /// Returns the snapshot's dsobj.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag (empty, `/`,
    ///   `@`, `*`);
    /// - [`Error::DatasetNotFound`] — no such head;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists;
    /// - [`Error::QuotaExceeded`] / [`Error::NoSpaceLeft`] — the space gate;
    /// - the mapped ZIO error on a write failure.
    pub fn snapshot(&mut self, head_name: &str, tag: &str, txg: Txg) -> OxideResult<u64> {
        // -- check phase (C `dsl_dataset_create_snapshot`'s checks) --------
        if tag.is_empty() || tag.contains('/') || tag.contains('@') || tag.contains('*') {
            return Err(Error::InvalidArgument);
        }
        let head_full = self.resolve_name(head_name)?;
        if head_full.contains('@') {
            // A snapshot of a snapshot (C: "cannot create snapshot ... "
            // with the `@`-name rejected at the libzfs layer).
            return Err(Error::NotSupported);
        }
        let head_dsobj = self
            .datasets
            .values()
            .find(|d| d.name == head_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        if self
            .dataset(head_dsobj)
            .is_some_and(|d| d.snap_lookup(tag).is_some())
        {
            return Err(Error::AlreadyExists);
        }
        self.willuse_space(head_dsobj, DSL_DATASET_SPACE)?;

        // The head's chain + dir + snapname map, captured before the
        // `&mut self` I/O (NLL).
        let (head_dir, head_snapmap, prev_snap_obj, prev_snap_txg, next_snap_obj) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .expect("the head is in the map");
            (
                head.ds.ds_dir_obj,
                head.ds.ds_snapnames_zapobj,
                head.ds.ds_prev_snap_obj,
                head.ds.ds_prev_snap_txg,
                head.ds.ds_next_snap_obj,
            )
        };
        let tag = tag.to_string();
        let snap_name = format!("{head_full}@{tag}");

        // -- sync phase (C `dsl_dataset_snapshot_sync`) ---------------------
        let snap_dsobj = if self.layout == DslLayout::New {
            self.snapshot_new(
                &snap_name,
                head_dir,
                head_snapmap,
                prev_snap_obj,
                prev_snap_txg,
                next_snap_obj,
                txg,
            )?
        } else {
            self.snapshot_old(
                &snap_name,
                head_dsobj,
                prev_snap_obj,
                prev_snap_txg,
                next_snap_obj,
                txg,
            )?
        };

        // The head: the snap-name entry + the chain advance + the charge,
        // persisted (C `dsl_dataset_snapshot_sync`'s dir-bump +
        // `dsl_dataset_snap_add`).
        {
            let head = self
                .datasets
                .get_mut(&head_dsobj)
                .expect("the head is still in the map");
            head.ds.ds_next_snap_obj = snap_dsobj;
            head.ds.ds_num_children += 1;
            head.snapnames.insert(tag, snap_dsobj);
        }
        self.snapshot_diduse_space(head_dsobj, DSL_DATASET_SPACE);
        self.write_dataset(head_dsobj, txg)?;
        Ok(snap_dsobj)
    }

    /// The OLD name-ZAP layout's snapshot record (C `dsl_dataset_create_sync`
    /// over `dp_names`): one MOS object, block 0 = the combined header, then
    /// the name-map entry (C durability order: record before name). The
    /// parent link is the head's dsobj (C `dd_parent_obj` = the head's
    /// dnode), so the snapshot chains to its head ([`Self::dataset_chain`]).
    fn snapshot_old(
        &mut self,
        snap_name: &str,
        head_dsobj: u64,
        prev_snap_obj: u64,
        prev_snap_txg: u64,
        next_snap_obj: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        let dsobj = self.mos_next_object();
        let guid = self.next_guid();
        let mut snap = DslDataset::new(dsobj, snap_name.to_string(), 0, txg, guid);
        snap.dd.dd_parent_obj = head_dsobj;
        snap.ds.ds_prev_snap_obj = prev_snap_obj;
        snap.ds.ds_prev_snap_txg = prev_snap_txg;
        snap.ds.ds_next_snap_obj = next_snap_obj;
        // Its own record's charge: the snapshot's dir `used` = its own
        // [`DSL_DATASET_SPACE`] (the record object), under `DD_USED_HEAD`.
        snap.dd.dd_used_bytes = DSL_DATASET_SPACE;
        snap.dd.dd_used_breakdown[DD_USED_HEAD] = DSL_DATASET_SPACE;
        snap.dd.dd_flags = DD_FLAG_USED_BREAKDOWN;
        // Durability: the record object, then the name-map entry.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, snap.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(snap_name, dsobj, txg)?;
        self.datasets.insert(dsobj, snap);
        Ok(dsobj)
    }

    /// The NEW C-importable layout's snapshot record (C
    /// `dsl_dataset_create_sync_dd` + `dsl_dataset_snapshot_sync`): the full
    /// dir + dataset + ZAPs object set, the dir's head = the snapshot's own
    /// dsobj (parent = the head's dir), and the `tag → dsobj` entry wired
    /// into the head's `ds_snapnames_zapobj` (the commit point — the name
    /// map the import walk and C `zfs list` read; the head dir's child map
    /// holds child *datasets* only, never snapshots).
    fn snapshot_new(
        &mut self,
        snap_name: &str,
        head_dir: u64,
        head_snapmap: u64,
        prev_snap_obj: u64,
        prev_snap_txg: u64,
        next_snap_obj: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        if head_snapmap == 0 || head_dir == 0 {
            return Err(Error::DatasetNotFound);
        }
        let tag = snap_name
            .rsplit_once('@')
            .map(|(_, t)| t)
            .unwrap_or(snap_name);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: the snapshot's `ds_fsid_guid` /
        // `ds_guid` are independent (O4 D3) — same derivation as a head's.
        let fsid = fsid_from_guid(guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent: the ZAPs + deadlist + seed bpobj +
        // dataset before the child-map wiring below references the dir).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            let dl_bpobj = mos.next_object();

            // The dir (type 12, 256-byte bonus): the head = the snapshot's
            // own dsobj, the parent = the head's dir, the child-map and
            // props ZAPs.
            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    dsobj,
                    head_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    0,
                    0,
                ),
                txg,
                &self.exec,
            )?;
            // The empty ZAPs: child map (type 13), props (type 15), snap-name
            // map (type 14) — each with a real ZAP type + a micro block 0.
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            // The deadlist (type 50, 320-byte bonus + a micro-ZAP header
            // block 0) — the MVP's empty deadlist; C `dsl_deadlist_clone` of
            // the head's is the D5/K6 work.
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE),
                txg,
                &self.arc,
                &self.exec,
            )?;
            // The seed bpobj (type 5, the 48-byte `bpobj_phys_t` bonus, no
            // data block — an empty bpobj's record lives in the bonus).
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset (type 16, 320-byte bonus): the chain link at the
            // head's position, `DS_FLAG_UNIQUE_ACCURATE` (not
            // `DS_FLAG_INCONSISTENT`).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    prev_snap_obj,
                    prev_snap_txg,
                    next_snap_obj,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire `tag → snapshot dsobj` into the head's
        // `ds_snapnames_zapobj` (the commit point; C `zap_add` on the
        // head's `ds_snapnames_zapobj` in `dsl_dataset_snapshot_sync` —
        // the entry `materialize_snaps` reads on re-import).
        self.with_zap(txg, head_snapmap, |zap, io| {
            zap.update(tag.as_bytes(), dsobj, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry
        // (`mintxg 0 -> empty bpobj`), as `create_dataset_new` does.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // The in-memory record (C `dp_map`), mirroring the on-disk records.
        let mut snap =
            DslDataset::new(dsobj, snap_name.to_string(), self.creation_clock, txg, guid);
        snap.ds = DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: prev_snap_obj,
            ds_prev_snap_txg: prev_snap_txg,
            ds_next_snap_obj: next_snap_obj,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        snap.dd = DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: head_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_used_bytes: DSL_DATASET_SPACE,
            dd_used_breakdown: [DSL_DATASET_SPACE, 0, 0, 0, 0],
            ..DslDirPhys::zeroed()
        };
        self.datasets.insert(dsobj, snap);
        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array) at the next sync (K4).
        self.mos_dirty = true;
        Ok(dsobj)
    }

    /// Destroy the head's snapshots (C `zfs destroy head@tag` /
    /// `zfs destroy head@*`): `tags` empty (or containing `*`) = all of the
    /// head's snapshots. Each destroy runs through the snapshot path (the
    /// unchain + charge-back the head depends on); the per-tag destroys are
    /// independent (S03's order-independence — each snapshot carries its
    /// own charge, so the convergent end-state does not depend on order).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such head, or a tag the head does
    ///   not have;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::TemporarilyUnavailable`] — a held or cloned snapshot
    ///   (EBUSY, [`busy_message`]'s wording);
    /// - the mapped ZIO error on a failure.
    pub fn destroy_snaps(
        &mut self,
        head_name: &str,
        tags: Vec<String>,
        txg: Txg,
        defer: bool,
    ) -> OxideResult<()> {
        let head_full = self.resolve_name(head_name)?;
        if head_full.contains('@') {
            return Err(Error::NotSupported);
        }
        let head_dsobj = self
            .datasets
            .values()
            .find(|d| d.name == head_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        let doomed: Vec<String> = if tags.is_empty() || tags.iter().any(|t| t == "*") {
            self.dataset(head_dsobj)
                .expect("the head is in the map")
                .snapnames
                .keys()
                .cloned()
                .collect()
        } else {
            for tag in &tags {
                if self
                    .dataset(head_dsobj)
                    .is_some_and(|h| h.snap_lookup(tag).is_some())
                {
                    continue;
                }
                return Err(Error::DatasetNotFound);
            }
            tags
        };
        for tag in doomed {
            self.destroy_one_snap(head_dsobj, &tag, txg, defer)?;
        }
        Ok(())
    }

    /// Destroy one snapshot of the head (C `zfs destroy head@tag` →
    /// `dsl_dataset_destroy`'s snapshot path): the gates, the
    /// layout-dispatched record reclaim, and the head's unchain + charge-back
    /// (C `dsl_dataset_destroy_snap_sync`).
    ///
    /// `defer` (C `zfs destroy -d` → `lzc_destroy_snaps(nv, defer, &err)`,
    /// the park branch at `dsl_destroy.c:323-333`): a deferred destroy of a
    /// snapshot that has a hold or a live clone **parks** it — the
    /// `DS_FLAG_DEFER_DESTROY` flag is set and the record **survives**
    /// (nothing is freed; the last clone's later destroy reclaims it via the
    /// [`Self::free_dataset_new`] rmorigin). A deferred destroy of a snap
    /// with **no** holds and **no** clones is freed inline (C frees it at
    /// once). The non-defer path refuses a held or cloned snap with EBUSY
    /// (C reports the clone case as `EEXIST`; OX reports both as EBUSY +
    /// [`busy_message`] — the documented O11 divergence).
    fn destroy_one_snap(
        &mut self,
        head_dsobj: u64,
        tag: &str,
        txg: Txg,
        defer: bool,
    ) -> OxideResult<()> {
        // Capture the snap's identity + its hold state before any `mut self`
        // I/O (NLL: don't hold the `datasets` borrow).
        let (snap_name, snap_dsobj, has_holds) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{}@{}", head.name, tag);
            let has_holds = self
                .datasets
                .get(&snap_dsobj)
                .is_some_and(|s| !s.userholds.is_empty());
            (snap_name, snap_dsobj, has_holds)
        };
        // The "has clones" gate (C `dsl_destroy.c:86-90`'s
        // `ds_num_children > 1`), protocol-dispatched ([`Self::snap_clone_count`]).
        let has_clones = self.snap_clone_count(snap_dsobj, txg)? > 0;
        if defer {
            // G1 (C `dsl_destroy.c:323-333`): a deferred destroy of a held or
            // cloned snap parks it — set `DS_FLAG_DEFER_DESTROY`, persist, and
            // leave the record in place (the clone's destroy later reclaims it).
            if has_holds || has_clones {
                let snap = self
                    .datasets
                    .get_mut(&snap_dsobj)
                    .ok_or(Error::DatasetNotFound)?;
                snap.ds.ds_flags |= DS_FLAG_DEFER_DESTROY;
                self.write_dataset(snap_dsobj, txg)?;
                return Ok(());
            }
            // defer + no holds + no clones: C frees it now — fall through to
            // the inline reclaim.
        } else if has_holds || has_clones {
            // The gates (C `EBUSY` for a hold; the clone case is `EEXIST` in
            // C, `EBUSY` in OX — the documented O11 divergence).
            let _ = busy_message("destroy", &snap_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }
        // The record reclaim + unchain (the shared helper).
        self.free_snap_and_unchain(head_dsobj, tag, txg)
    }

    /// Reclaim one NEW-layout snapshot record (C `dsl_dataset_destroy_snap_
    /// sync`, dsl_destroy.c:390-567): free the deadlist (B1: the pool-shared
    /// `empty_bpobj` is refcount-decremented, never double-freed), unwire the
    /// `tag` entry from the head's `ds_snapnames_zapobj` (the commit point),
    /// free the snapshot's own `ds_next_clones_obj` (C's G7 `ASSERT0(
    /// zap_count == 0)` guard), the `ds_props_obj` / `ds_userrefs_obj`, and
    /// the dataset record.
    ///
    /// **G4** — the dir, child map, dir-props, and `ds_snapnames_zapobj`
    /// belong to the **dir**, not the snapshot: an OX-created snapshot
    /// ([`Self::snapshot_new`]) owns its dir, so those go too; a C-shape
    /// origin snapshot **shares** the head's dir and C `dsl_dir_rele`s it
    /// (dsl_destroy.c:565) — it is never freed. Freeing the shared dir's
    /// objects here would free the head's live child map / props.
    fn free_snapshot_new(&mut self, snap_name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        // Capture the snapshot's objects + the head's snapname map + the
        // shared-dir discriminator before any `mut self` I/O (NLL: don't
        // hold the `datasets` borrow).
        let (
            dir,
            childmap,
            dir_props,
            snapmap,
            deadlist,
            head_snapmap,
            next_clones,
            ds_props,
            ds_userrefs,
            shared_dir,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let dir = d.ds.ds_dir_obj;
            let childmap = d.dd.dd_child_dir_zapobj;
            let dir_props = d.dd.dd_props_zapobj;
            let snapmap = d.ds.ds_snapnames_zapobj;
            let deadlist = d.ds.ds_deadlist_obj;
            let next_clones = d.ds.ds_next_clones_obj;
            let ds_props = d.ds.ds_props_obj;
            let ds_userrefs = d.ds.ds_userrefs_obj;
            // The head (`snap_name` is `head@tag`) — its dir (G4) + snapname
            // map (the commit-point unwire).
            let (head_dir, head_snapmap) = snap_name
                .rsplit_once('@')
                .and_then(|(head, _)| {
                    self.datasets
                        .values()
                        .find(|p| p.name == head)
                        .map(|p| (p.ds.ds_dir_obj, p.ds.ds_snapnames_zapobj))
                })
                .unwrap_or((0, 0));
            // G4: the snapshot **shares** the head's dir (a C-shape origin
            // snapshot) iff both `ds_dir_obj` agree and are non-zero — an
            // OX-created snapshot owns a distinct dir.
            let shared_dir = dir != 0 && dir == head_dir;
            (
                dir,
                childmap,
                dir_props,
                snapmap,
                deadlist,
                head_snapmap,
                next_clones,
                ds_props,
                ds_userrefs,
                shared_dir,
            )
        };

        // Unwire the `tag` entry from the head's `ds_snapnames_zapobj` (C
        // `dsl_dataset_snap_remove`, dsl_destroy.c:530-535).
        if head_snapmap != 0 {
            let tag = snap_name
                .rsplit_once('@')
                .map(|(_, t)| t)
                .unwrap_or(snap_name);
            self.with_zap(txg, head_snapmap, |zap, io| zap.remove(tag.as_bytes(), io))?;
        }

        // The deadlist (C `dsl_deadlist_free`, dsl_destroy.c:437; B1: the
        // pool-shared `empty_bpobj` is refcount-decremented, never
        // double-freed).
        self.destroy_deadlist(deadlist, txg)?;

        // G7 (C `dsl_destroy.c:550-558`): the snapshot's `ds_next_clones_obj`
        // ZAP must be **empty** before it is freed — C
        // `ASSERT0(zap_count(..., dsl_dataset_phys(ds)->ds_next_clones_obj,
        // &count) && count == 0)` (a live clone would be a C panic). A
        // non-empty ZAP is the mapped `Corrupt`. Checked before the `mos`
        // session below (a `with_zap` reassigns `self.sb`; don't straddle it
        // with an open `mos`).
        let free_next_clones = if next_clones != 0 {
            let count = self.with_zap(txg, next_clones, |zap, io| zap.count(io))?;
            if count != 0 {
                return Err(Error::Corrupt);
            }
            true
        } else {
            false
        };

        // Free the remaining objects (child before parent, C order). G4:
        // the dir / child map / dir-props / `ds_snapnames_zapobj` go **only
        // when the snapshot owns its dir** (OX-shape); a C-shape snapshot's
        // dir is the head's and must survive.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if !shared_dir {
                for obj in [childmap, dir_props, snapmap, dir] {
                    if obj != 0 {
                        mos.free_object(obj, txg, &self.arc, &self.exec)?;
                    }
                }
            }
            if free_next_clones {
                mos.free_object(next_clones, txg, &self.arc, &self.exec)?;
            }
            if ds_props != 0 {
                mos.free_object(ds_props, txg, &self.arc, &self.exec)?;
            }
            if ds_userrefs != 0 {
                mos.free_object(ds_userrefs, txg, &self.arc, &self.exec)?;
            }
            // The dataset record (C `dmu_object_free_zapified`, dsl_destroy.c:567).
            mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.datasets.remove(&dsobj);
        // The dataset graph changed: refresh the C-visible MOS at the next
        // sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// The snapshot-creation charge to the head's dir (C
    /// `dsl_dataset_diduse_space` on the snapshot's record, accounted under
    /// the head's `DD_USED_SNAP`): `dd_used_bytes` + the breakdown + the
    /// pool's dirty space. Not [`DslDataset::block_born`] — that would also
    /// bump the head's `referenced_bytes`, which a snapshot (all shared) does
    /// not.
    fn snapshot_diduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if let Some(head) = self.datasets.get_mut(&head_dsobj) {
            head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_add(delta);
            head.dd.dd_used_breakdown[DD_USED_SNAP] =
                head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(delta);
        }
        self.dirty_space = self.dirty_space.saturating_add(delta);
    }

    /// Cancel a [`Self::snapshot_diduse_space`] (the snapshot destroy path —
    /// C `dsl_dataset_undirty_space` on the head's dir).
    fn snapshot_unduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if let Some(head) = self.datasets.get_mut(&head_dsobj) {
            head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_sub(delta);
            head.dd.dd_used_breakdown[DD_USED_SNAP] =
                head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_sub(delta);
        }
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }

    // -- clones + promote (C `zfs clone` / `zfs promote`) ------------------

    /// Create a clone of a snapshot (C `zfs clone` → `zfs_do_clone` →
    /// `zfs_ioc_clone` → `dsl_dataset_create_sync_dd` over the origin):
    /// `origin` is a `head@tag` snapshot (C `ENOTSUP`: "cannot clone, it is
    /// not a snapshot"), `target` is the new writable dataset's name (C
    /// `EEXIST`: "already exists"), and the target's parent must exist (C
    /// `ENOENT`). The clone is a **record**, not data: the MVP lays down the
    /// clone's own object set (NEW layout) or block-0 record (OLD layout),
    /// stamp `dd_origin_obj` = the snapshot's dsobj (the `origin` property),
    /// links `ds_prev_snap_obj/txg` to the snapshot, and books the clone on
    /// the origin — protocol-dispatched ([`Self::origin_datasets`]): a
    /// C-parity origin gets the D5 `ds_num_children++` + both clone
    /// bookkeeping ZAP entries, an OX snapshot the `dd_clones` count (the
    /// [`Self::destroy_one_snap`] gate reads it, so a cloned snapshot is
    /// `EBUSY`). C does **not** charge the head
    /// on clone create (the live probe pinned `usedrefreserv == 0` — that
    /// breakdown slot is the `refreservation` property, not clone space).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::NotSupported`] — the origin is not a `head@tag` snapshot;
    /// - [`Error::AlreadyExists`] — the target exists;
    /// - [`Error::DatasetNotFound`] — the origin snapshot, or the target's
    ///   parent, does not exist;
    /// - the mapped ZIO error on a write failure.
    pub fn clone_dataset(
        &mut self,
        origin_snap_name: &str,
        target_name: &str,
        txg: Txg,
    ) -> OxideResult<()> {
        // -- check phase (C `zfs_do_clone`'s checks) ----------------------
        let origin_full = self.resolve_name(origin_snap_name)?;
        let (origin_head, tag) = origin_full.rsplit_once('@').ok_or(Error::NotSupported)?;
        let target_full = self.resolve_name(target_name)?;
        if self.datasets.values().any(|d| d.name == target_full) {
            return Err(Error::AlreadyExists);
        }
        let (parent_name, segment) = target_full
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string();
        // Capture the origin snapshot + the target's parent before any
        // `&mut self` I/O (NLL: don't hold the `datasets` borrow).
        let (snap_dsobj, snap_name, parent_dsobj, parent_dir, parent_childmap) = {
            let head = self
                .datasets
                .values()
                .find(|d| d.name == origin_head)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{origin_head}@{tag}");
            let parent = self
                .datasets
                .values()
                .find(|d| d.name == parent_name)
                .ok_or(Error::DatasetNotFound)?;
            (
                snap_dsobj,
                snap_name,
                parent.dsobj,
                parent.ds.ds_dir_obj,
                parent.dd.dd_child_dir_zapobj,
            )
        };

        // -- sync phase (C `dsl_dataset_create_sync_dd` over the origin) ---
        if self.layout == DslLayout::New {
            self.clone_dataset_new(
                &target_full,
                &segment,
                &snap_name,
                snap_dsobj,
                parent_dsobj,
                parent_dir,
                parent_childmap,
                txg,
            )
        } else {
            self.clone_dataset_old(&target_full, &snap_name, snap_dsobj, parent_dsobj, txg)
        }
    }

    /// The NEW C-importable layout's clone record (C
    /// `dsl_dataset_create_sync_dd` with `origin` set): the full dir +
    /// dataset + ZAPs object set, the dir's `dd_origin_obj` = the snapshot's
    /// dsobj, the dataset's `ds_prev_snap_obj/txg` = the snapshot's, and the
    /// segment wired into the parent dir's child map (the commit point).
    fn clone_dataset_new(
        &mut self,
        target_full: &str,
        segment: &str,
        snap_name: &str,
        snap_dsobj: u64,
        parent_dsobj: u64,
        parent_dir: u64,
        parent_childmap: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if parent_dir == 0 || parent_childmap == 0 {
            return Err(Error::DatasetNotFound);
        }
        // The snapshot's creation txg (C `dsl_dataset.c:1217` — the origin's
        // `ds_creation_txg`, not the clone's create txg).
        let origin_creation_txg = self
            .dataset(snap_dsobj)
            .map(|s| s.ds.ds_creation_txg)
            .unwrap_or(0);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: the clone's `ds_fsid_guid` / `ds_guid`
        // are independent (O4 D3) — same derivation as a head's.
        let fsid = fsid_from_guid(guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent), exactly as `create_dataset_new` does —
        // but the dir carries the origin (the 6th `dsl_dir_bonus` arg).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            let dl_bpobj = mos.next_object();

            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    dsobj,
                    parent_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    snap_dsobj, // `dd_origin_obj` — the clone's origin
                    0,
                ),
                txg,
                &self.exec,
            )?;
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE),
                txg,
                &self.arc,
                &self.exec,
            )?;
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset: a clone of the origin snapshot (`ds_prev_snap_obj`
            // = the snapshot's dsobj, `ds_prev_snap_txg` = its creation txg).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    snap_dsobj,
                    origin_creation_txg,
                    0,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire the segment into the parent dir's child map (the commit point;
        // C `zap_update` on the parent's `dd_child_dir_zapobj`).
        self.with_zap(txg, parent_childmap, |zap, io| {
            zap.update(segment.as_bytes(), dir, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // The in-memory record (C `dp_map`), mirroring the on-disk records.
        let mut clone = DslDataset::new(
            dsobj,
            target_full.to_string(),
            self.creation_clock,
            txg,
            guid,
        );
        clone.ds = DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: snap_dsobj,
            ds_prev_snap_txg: origin_creation_txg,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        clone.dd = DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: parent_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: snap_dsobj,
            ..DslDirPhys::zeroed()
        };
        clone.origin_name = snap_name.to_string();
        self.datasets.insert(dsobj, clone);
        // C charges the clone's creation overhead to the pool root; the MVP
        // lands it on the direct parent's `usedchild` (symmetric with the
        // `free_dataset` release).
        self.charge_creation(parent_dsobj, 0, txg)?;

        // The origin snapshot gains a clone. Protocol-dispatched on
        // [`Self::clone_bookkeeping_is_d5`] (symmetric with
        // [`Self::destroy_clone_bookkeeping`] and the D5 half of
        // [`Self::create_dataset_new`], which this mirrors):
        //
        // - **D5** (a C-parity origin): the `ds_num_children++` plus the
        //   clone's dsobj into BOTH the origin snap's `ds_next_clones_obj`
        //   ZAP and the origin dir's `dd_clones` ZAP (C
        //   `dsl_dataset_create_sync_dd`, dsl_dataset.c:1244-1285 — the
        //   O13 count would land in the `dd_clones` ZAP-id field and
        //   corrupt it, and a C `zfs destroy` of the clone would then trip
        //   the `ASSERT(ds_num_children >= 2)` / `zap_count` invariants in
        //   `dsl_dataset_remove_from_next_clones` and the unguarded
        //   `VERIFY0(zap_remove_int(dd_clones))`, dsl_destroy.c:1096-1098);
        // - **O13** (an OX snapshot): the `dd_clones` count (the
        //   `destroy_one_snap` gate reads it, so a cloned snapshot is
        //   `EBUSY`).
        if self.clone_bookkeeping_is_d5(snap_dsobj) {
            // C lazily `zap_create`s each absent bookkeeping ZAP before
            // seeding (dsl_dataset.c:1257-1274) — an origin with zero
            // clones has both ids 0, and a C `zfs destroy` of this clone
            // would then trip the unguarded
            // `VERIFY0(zap_remove_int(dd_clones))` (dsl_destroy.c:
            // 1096-1098): a kernel PANIC. The record's new ZAP ids go
            // durable in the `write_dataset` below (after the seeding),
            // the final write.
            let (next_clones_zap, clones_zap) =
                self.ensure_clone_bookkeeping_zaps(snap_dsobj, txg)?;
            self.with_zap(txg, next_clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.with_zap(txg, clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
                snap.ds.ds_num_children = snap.ds.ds_num_children.saturating_add(1);
            }
        } else if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_add(1);
        }
        self.write_dataset(snap_dsobj, txg)?;

        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array) at the next sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// The OLD name-ZAP layout's clone record (C `dsl_dataset_create_sync`
    /// over `dp_names`): one MOS object, block 0 = the combined header with
    /// `dd_origin_obj` set, then the name-map entry (C durability order).
    fn clone_dataset_old(
        &mut self,
        target_full: &str,
        snap_name: &str,
        snap_dsobj: u64,
        parent_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.mos_next_object();
        let guid = self.next_guid();
        let mut clone = DslDataset::new(dsobj, target_full.to_string(), 0, txg, guid);
        clone.ds.ds_prev_snap_obj = snap_dsobj;
        clone.ds.ds_prev_snap_txg = self
            .dataset(snap_dsobj)
            .map(|s| s.ds.ds_creation_txg)
            .unwrap_or(0);
        clone.dd.dd_origin_obj = snap_dsobj;
        clone.origin_name = snap_name.to_string();
        // Durability: the record object, then the name-map entry.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, clone.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(target_full, dsobj, txg)?;
        self.datasets.insert(dsobj, clone);
        // C charges the clone's creation overhead to the pool root; the MVP
        // lands it on the direct parent's `usedchild` (symmetric with the
        // `free_dataset` release).
        self.charge_creation(parent_dsobj, 0, txg)?;
        // The origin snapshot gains a clone (same gate as the NEW layout).
        if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_add(1);
        }
        self.write_dataset(snap_dsobj, txg)?;
        Ok(())
    }

    /// Promote a clone (C `zfs promote` → `zfs_do_promote` →
    /// `dsl_dataset_promote_check`/`_sync`): the clone is a clone (C `EXDEV`:
    /// "cannot promote 'NAME': not a cloned filesystem"), a **swap** of roles
    /// — the clone becomes the head, the origin head becomes a clone of the
    /// (renamed) snapshot, and the snapshot moves from the origin head's
    /// `snapnames`/`ds_snapnames_zapobj` to the clone's (so `prop_type` /
    /// `dataset_by_name` / `--snaps` listing follow it). The snapshot's name
    /// changes from `origin_head@tag` to `clone@tag` (C: the snap name is
    /// derived from the containing dir — the promoted clone is now the
    /// containing head). `dd_clones` on the snapshot is unchanged (it still
    /// counts one live clone — now the old head).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::NotSupported`] — the target is a snapshot, or not a clone
    ///   (both `cannot promote 'NAME': ...` in C);
    /// - [`Error::DatasetNotFound`] — the clone's origin snapshot is gone;
    /// - the mapped ZIO error on a write failure.
    pub fn promote_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        let clone_full = self.resolve_name(name)?;
        if clone_full.contains('@') {
            // A snapshot can not be promoted (C
            // "cannot promote 'NAME': snapshots can not be promoted").
            let _ = busy_message("promote", &clone_full);
            return Err(Error::NotSupported);
        }
        let clone_dsobj = self
            .dataset_by_name(&clone_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        // Capture the clone's origin + the origin head/snapshot before any
        // `&mut self` I/O (NLL).
        let (origin_snap_dsobj, origin_head_name) = {
            let clone = self
                .datasets
                .get(&clone_dsobj)
                .expect("the clone is in the map");
            let origin_snap_dsobj = clone.dd.dd_origin_obj;
            if origin_snap_dsobj == 0 {
                let _ = busy_message("promote", &clone_full);
                return Err(Error::NotSupported); // not a cloned filesystem
            }
            // The origin head is the snapshot's containing head: resolve it
            // from the snapshot's name (`origin_head@tag`).
            let origin_head_name = self
                .dataset(origin_snap_dsobj)
                .map(|s| s.name.rsplit_once('@').map(|(h, _)| h.to_string()))
                .flatten()
                .unwrap_or_default();
            (origin_snap_dsobj, origin_head_name)
        };
        let origin_head_dsobj = self
            .dataset_by_name(&origin_head_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        let (tag, snap_next) = {
            let head = self
                .datasets
                .get(&origin_head_dsobj)
                .expect("the origin head is in the map");
            let (tag, snap_next) = head
                .snapnames
                .iter()
                .find(|(_, o)| **o == origin_snap_dsobj)
                .map(|(t, _)| (t.clone(), 0))
                .unwrap_or_else(|| (String::new(), 0));
            (tag, snap_next)
        };
        if tag.is_empty() {
            return Err(Error::DatasetNotFound);
        }
        // (K5 D3.4, C model) The used-accounting is promotion-neutral: under
        // C's model (`dsl_dataset_apply_deltas` / `dsl_dir_diduse_transfer_space`)
        // each dir already holds its own space — the clone charged its own
        // `DD_USED_HEAD`, the head is untouched — so promoting merely swaps
        // roles and moves no space. The pre-refactor "flip" (clone's space
        // ← the head's, and vice versa) is gone with the divergent model.

        // -- the swap (C `dsl_dataset_promote_sync`) ----------------------
        // (1) Swap the origin bookkeeping: the clone takes the origin head's
        //     old origin (usually 0 → the new head is a "root"); the origin
        //     head becomes a clone of the (renamed) snapshot.
        let clone_old_origin = {
            let clone = self.datasets.get_mut(&clone_dsobj).expect("the clone");
            let old = clone.dd.dd_origin_obj;
            clone.dd.dd_origin_obj = 0;
            clone.origin_name.clear();
            old
        };
        let new_snap_name = format!("{clone_full}@{tag}");
        {
            let head = self.datasets.get_mut(&origin_head_dsobj).expect("the head");
            head.dd.dd_origin_obj = origin_snap_dsobj;
            head.origin_name = new_snap_name.clone();
        }
        let _ = clone_old_origin; // C: the clone inherits the head's old origin; MVP: 0

        // (2) Move the snapshot record from the origin head to the clone.
        {
            let head = self.datasets.get_mut(&origin_head_dsobj).expect("the head");
            let _ = head.snapnames.remove(&tag);
            head.ds.ds_num_children = head.ds.ds_num_children.saturating_sub(1);
            if head.ds.ds_next_snap_obj == origin_snap_dsobj {
                head.ds.ds_next_snap_obj = snap_next;
            }
            let clone = self.datasets.get_mut(&clone_dsobj).expect("the clone");
            clone.snapnames.insert(tag.clone(), origin_snap_dsobj);
            clone.ds.ds_num_children = clone.ds.ds_num_children.saturating_add(1);
            clone.ds.ds_next_snap_obj = origin_snap_dsobj;
        }
        // (3) Rename the snapshot + repoint its containing dir (the clone).
        let clone_dir = self
            .dataset(clone_dsobj)
            .map(|c| c.ds.ds_dir_obj)
            .unwrap_or(0);
        {
            let snap = self
                .datasets
                .get_mut(&origin_snap_dsobj)
                .expect("the snapshot");
            snap.name = new_snap_name.clone();
            if self.layout == DslLayout::New {
                snap.dd.dd_parent_obj = clone_dir;
            }
        }

        // (4) Move the snap-name entry (C `dsl_dataset_promote_sync`:
        //     `dsl_dataset_snap_remove` from the origin head's
        //     `ds_snapnames_zapobj` + `zap_add` into the clone's — both
        //     created empty at dataset creation; layout-dispatched).
        if self.layout == DslLayout::New {
            let (head_snapmap, clone_snapmap) = {
                let head = self.datasets.get(&origin_head_dsobj).expect("the head");
                let clone = self.datasets.get(&clone_dsobj).expect("the clone");
                (head.ds.ds_snapnames_zapobj, clone.ds.ds_snapnames_zapobj)
            };
            if head_snapmap != 0 {
                self.with_zap(txg, head_snapmap, |zap, io| {
                    match zap.remove(tag.as_bytes(), io) {
                        Ok(()) => Ok(()),
                        // C: a missing entry is tolerated (the count adjust is
                        // the observable half of `dsl_dataset_snap_remove`).
                        Err(Error::NotFound) => Ok(()),
                        Err(e) => Err(e),
                    }
                })?;
            }
            if clone_snapmap != 0 {
                self.with_zap(txg, clone_snapmap, |zap, io| {
                    zap.update(tag.as_bytes(), origin_snap_dsobj, io)
                })?;
            }
        } else {
            let old_snap_name = format!("{origin_head_name}@{tag}");
            self.name_remove(&old_snap_name, txg)?;
            self.name_add(&new_snap_name, origin_snap_dsobj, txg)?;
        }

        // (5) Persist all three records + the graph change.
        self.write_dataset(clone_dsobj, txg)?;
        self.write_dataset(origin_head_dsobj, txg)?;
        self.write_dataset(origin_snap_dsobj, txg)?;
        self.mos_dirty = true;
        Ok(())
    }

    /// The pool-open sweep (C `dsl_destroy_inconsistent`, dsl_pool.c:930):
    /// a crashed create / destroy leaves `DS_FLAG_INCONSISTENT` datasets
    /// behind; reclaim them. The pool root is never swept (it cannot be
    /// inconsistent in the MVP; a root failure is a pool failure).
    ///
    /// A `DS_FLAG_INCONSISTENT` dataset that carries a resumable-receive
    /// state is **kept**, not reclaimed (C `dsl_destroy_inconsistent`:
    /// `if (dsl_dataset_has_resume_receive_state(ds)) need_destroy = B_FALSE;`)
    /// — it is a resumable receive paused mid-stream (K6-7), not a crashed
    /// create / destroy, and `zfs send -t` + `zfs receive` resume it.
    pub fn destroy_inconsistent(&mut self, txg: Txg) -> OxideResult<()> {
        let doomed: Vec<(u64, String)> = self
            .datasets
            .values()
            .filter(|d| {
                d.ds.ds_flags & DS_FLAG_INCONSISTENT != 0
                    && d.dsobj != self.root_dsobj
                    && !d.has_resume_receive_state()
            })
            .map(|d| (d.dsobj, d.name.clone()))
            .collect();
        // C: `(void) dsl_destroy_head_sync(dp, ds, NULL, txg)` — the sweep
        // stops at (and reports) the first hard failure.
        let mut first_err: Option<Error> = None;
        if !doomed.is_empty() {
            crate::p07ab!("P07AB_DI doomed datasets: {doomed:?}");
        }
        for (dsobj, name) in doomed {
            if first_err.is_some() {
                continue;
            }
            if let Err(e) = self.free_dataset(&name, dsobj, txg) {
                crate::p07ab!("P07AB_DI free_dataset({dsobj}, {name:?}) failed: {e:?}");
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

    // -- K9 item 4: the space-map sync (C `space_map_sync`) ----------------

    /// The space-map sync (K9 item 4, B→A persistence — C `space_map_sync`
    /// and `vdev_sync`'s `metaslab_group_sync` / `vdev_metaslab_array_sync`):
    /// make a C-model pool's space allocator durable in the MOS —
    ///
    /// - one **space-map object** per metaslab that is not all-free (the C
    ///   lazy-open contract: an all-free metaslab has no object and its
    ///   `metaslab_array` entry stays `0`), with the 320-byte
    ///   `space_map_phys_t` bonus (the header) and the entry-word body
    ///   written as full 128 KiB blocks;
    /// - the **`metaslab_array` object** (a `DMU_OT_OBJECT_ARRAY`, one LE u64
    ///   per metaslab) written as full 512-byte blocks.
    ///
    /// The write is a **fixed point** (C re-syncs the txg until no new space
    /// is allocated): writing a map body — and the array body — allocates
    /// blocks from *this same* group, so every write dirties the maps until
    /// the allocations land on blocks the maps already record (in-place
    /// rewrites, converging in a couple of passes). A map whose encoding
    /// matches its last write is never re-written (C `space_map_sync` skips
    /// a stable map).
    ///
    /// Crash-consistent order per object: body blocks first, then the dnode
    /// record (the bonus header) as the commit point — a crash in between
    /// orphans body blocks, never leaves a header referencing a missing body.
    ///
    /// A legacy (non-C) pool (no `c_space`) is a no-op.
    ///
    /// Returns `(added, wrote)`: whether this call **created** new MOS
    /// objects (the `metaslab_array` or a space-map object), and whether it
    /// **(re)wrote** any map body / header — a pack that ran before those
    /// writes copied stale dnode records into the C-MOS array (the packed
    /// slot's blkptr checksum no longer verifies), so the pack must run
    /// again after the last write.
    ///
    /// # Errors
    ///
    /// - [`Error::Internal`] — the maps do not reach a fixed point within
    ///   [`SYNC_SPACE_MAP_MAX_PASSES`] passes (a runaway map);
    /// - the MOS write error.
    fn sync_space_maps(&mut self, txg: Txg) -> OxideResult<(bool, bool)> {
        let Some(group) = &self.sb.c_space else {
            return Ok((false, false));
        };
        if self.space_map_objs.is_empty() {
            return Ok((false, false));
        }

        let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        let mut added = false;
        let mut wrote = false;

        // The `metaslab_array` object (C `vd->vdev_ms_array`): ensure it
        // exists — a `DMU_OT_OBJECT_ARRAY`, no bonus, `MIN_BLKSIZE` blocks.
        let array_obj = match self.metaslab_array_obj {
            Some(objid) => objid,
            None => {
                let objid = mos.next_object();
                mos.create_object(
                    objid,
                    METASLAB_ARRAY_BLOCKSIZE,
                    ot::OBJECT_ARRAY,
                    ot::NONE,
                    &[],
                    txg,
                    &self.exec,
                )?;
                self.metaslab_array_obj = Some(objid);
                added = true;
                objid
            }
        };

        // The fixed point: each pass re-writes the `metaslab_array` body
        // (cheap, in-place once the blocks exist), then re-encodes every map;
        // a map whose encoding moved (its own body's first write, or the
        // array body's) is re-written, and a stable set ends the loop. A map
        // whose encoding matches its last write is skipped (C `space_map_sync`
        // never re-writes a map that allocated nothing new).
        let mut passes = 0;
        loop {
            passes += 1;

            // The `metaslab_array` body: entry `m` = the space-map object id
            // for metaslab `m` (`0` = still all-free), padded to full blocks.
            let entries: Vec<u64> = self.space_map_objs.iter().map(|o| o.unwrap_or(0)).collect();
            let mut array_body = array_to_bytes(&entries);
            let array_blksz = METASLAB_ARRAY_BLOCKSIZE as usize;
            if array_body.len() % array_blksz != 0 {
                array_body.resize(
                    ((array_body.len() + array_blksz - 1) / array_blksz) * array_blksz,
                    0,
                );
            }
            // Skip the array body write when the bytes are unchanged since
            // the last write (C `space_map_sync`'s "an unchanged map is never
            // re-written" contract). The write rewrites the `metaslab_array`
            // dnode record in place (`sync_dnode_record` →
            // `sync_c_view_in_place`), which rewrites the packed MOS dnode-
            // array block and changes its checksum; a stable pass is where the
            // sync loop converges (`added`/`wrote` both false), so a re-write
            // here would desync the root's level-0 blkptr (still carrying the
            // last `assemble_mos_root`'s checksum) and the import would fail
            // `BadChecksum`. Writing only on change keeps the last pack's
            // parent checksum authoritative.
            if self.metaslab_array_body.as_deref() != Some(array_body.as_slice()) {
                write_full_blocks(
                    &mut mos,
                    &self.arc,
                    &self.exec,
                    array_obj,
                    &array_body,
                    array_blksz,
                    txg,
                )?;
                self.metaslab_array_body = Some(array_body);
            }

            // The space-map objects (body blocks first, then the header as
            // the commit point).
            let mut changed = false;
            for (m, slot) in self.space_map_objs.iter_mut().enumerate() {
                let Some((mut phys, body)) = group
                    .encode_maps(SPACE_MAP_BLOCKSIZE)
                    .get(m)
                    .cloned()
                    .flatten()
                else {
                    continue; // still all-free — no object (C lazy-open)
                };
                // C `space_map_write` maintains `smp_object == the SM's
                // object id` ("for backwards compatibility"), so a
                // byte-compatible header names the object — stamp it
                // before serializing (the id is known or freshly handed
                // out; a fresh object is created below carrying the
                // stamped header).
                let fresh = slot.is_none();
                let objid = if fresh {
                    mos.next_object()
                } else {
                    slot.expect("an existing space-map object id")
                };
                phys.smp_object = objid;
                let header = phys.to_bytes_v0().to_vec();
                if !fresh
                    && self.space_map_state[m].as_ref() == Some(&(header.clone(), body.clone()))
                {
                    continue; // unchanged since the last write
                }
                changed = true;
                wrote = true;
                if fresh {
                    // The header is fully precomputable, so create the
                    // object carrying it; the loop corrects it later if
                    // the body grows. Registered after a successful
                    // create (a failed create must not leave a dangling
                    // slot).
                    mos.create_object(
                        objid,
                        SPACE_MAP_BLOCKSIZE,
                        ot::SPACE_MAP,
                        ot::SPACE_MAP_HEADER,
                        &header,
                        txg,
                        &self.exec,
                    )?;
                    *slot = Some(objid);
                    added = true;
                }
                // The body's entry words are zero-padded to full 128 KiB
                // blocks — `sync_block` allocates `data.len()` bytes, so an
                // unpadded (e.g. 16-byte) body would hand out a sub-512-byte
                // block (an underflowing blkptr) instead of the oracle
                // `dblksz` block.
                let body_blksz = SPACE_MAP_BLOCKSIZE as usize;
                let mut body_padded = body.clone();
                if body_padded.len() % body_blksz != 0 {
                    body_padded.resize(
                        ((body_padded.len() + body_blksz - 1) / body_blksz) * body_blksz,
                        0,
                    );
                }
                write_full_blocks(
                    &mut mos,
                    &self.arc,
                    &self.exec,
                    objid,
                    &body_padded,
                    body_blksz,
                    txg,
                )?;
                // Commit: the header (the dnode record) last.
                mos.set_bonus(objid, &header, &self.arc, txg, &self.exec)?;
                self.space_map_state[m] = Some((header, body));
            }

            if !changed {
                break;
            }
            if passes >= SYNC_SPACE_MAP_MAX_PASSES {
                self.sb = mos.close();
                return Err(Error::Internal);
            }
        }

        // A→B log-spacemap neutralization (one-shot, K9 G3.3): empty the
        // bodies of the C log space maps replayed at import so a later C
        // import has nothing to replay (its `spa_ld_log_sm_cb` applies only
        // `smp_length` bytes — zeroed out) while C's import *invariants*
        // still hold: the `log_spacemap_zap` ZAP entries and the
        // `ms_unflushed` array are left untouched (C fails the import —
        // ENOENT — if an unflushed txg has no log at it). C bumps its
        // unflushed txg at its next sync, so the old empty logs are then
        // skipped forever (`log_txg < unflushed_txg`). Body first, bonus as
        // the commit point (the same crash order as the map writes above);
        // the writes dirty the dnode records, so `wrote` forces the
        // `assemble_mos_root` re-pack that makes the root checksums cover
        // them (the G3.2 class of bug).
        if !self.log_sm_objs.is_empty() {
            for &log_obj in &self.log_sm_objs {
                // Zero the whole body (the original `smp_length` may span
                // several `dblksz` blocks; at least the first one).
                let bonus = mos.bonus(log_obj, &self.arc, txg, &self.exec)?;
                let orig_len = SpaceMapPhys::from_bytes(&bonus)
                    .map(|p| p.smp_length)
                    .unwrap_or(0) as usize;
                let body_blksz = SPACE_MAP_BLOCKSIZE as usize;
                let blocks = ((orig_len + body_blksz - 1) / body_blksz).max(1);
                let zeros = vec![0u8; blocks * body_blksz];
                write_full_blocks(
                    &mut mos, &self.arc, &self.exec, log_obj, &zeros, body_blksz, txg,
                )?;
                // Commit: the bonus (the dnode record) last, sized to the
                // dnode's actual bonuslen (`set_bonus` rejects longer),
                // with `smp_object = the id` and `smp_length = 0`.
                let mut header = vec![0u8; bonus.len()];
                if header.len() >= 8 {
                    header[0..8].copy_from_slice(&log_obj.to_le_bytes());
                }
                mos.set_bonus(log_obj, &header, &self.arc, txg, &self.exec)?;
            }
            wrote = true;
            self.log_sm_objs.clear();
        }

        self.sb = mos.close();
        Ok((added, wrote))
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

        // K4: the C-visible MOS refresh (C `spa_sync`'s `ub_rootbp`
        // update): datasets whose `ds_bp` is still a hole get a real
        // data-objset root (a C `zfs list` aborts on the zero one a fresh
        // [`Self::create_dataset_new`] leaves behind), and a changed
        // dataset graph (create / destroy) re-packs the MOS dnode array
        // and `objset_phys_t`. The rewrite is **in place** (the recorded
        // offsets), so a stale label's `ub_rootbp` stays valid across a
        // crash.
        //
        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // are **exempt** (O1): C's own pools carry them with a HOLE
        // `ds_bp` (empty datasets — a C `zfs create` copies the HOLE into
        // the new dataset and allocates a fresh data objset of its own,
        // C `dmu_objset.c:1074`); wiring them instead makes C COW the
        // origin's OX-written chain on `zfs create` and oops in
        // `dbuf_write` (`module/zfs/dbuf.c:5411`).
        if self.layout == DslLayout::New {
            let holes: Vec<u64> = self
                .datasets
                .iter()
                .filter(|(dsobj, ds)| {
                    ds.ds.ds_bp == BlkPtrRaw::ZERO && !self.origin_datasets.contains(dsobj)
                })
                .map(|(dsobj, _)| *dsobj)
                .collect();
            for dsobj in holes {
                self.wire_dataset_data_root(dsobj, txg)?;
            }
            // K9 item 4 (B→A persistence) + item 3 (A→B import): the
            // C-model pool's space allocator lives only in the space-map
            // objects, and the durable C-MOS (which the import reads) is
            // the *packed* dnode array — so the two must be reconciled:
            //
            //   map pass → pack → map pass → … until the maps are stable.
            //
            // The map pass may create objects (first sync) and may write
            // bodies after the pack (capturing the pack's own
            // allocations — C `vdev_sync` runs `space_map_sync` after all
            // `dmu`/`dsl` work, exactly this order). A pack that runs
            // before a map write copies stale dnode records into the
            // array (the packed slot's blkptr checksum no longer verifies
            // — the import's `BadChecksum`), so the pack re-runs after the
            // last write. Once a map pass writes nothing, the last pack
            // holds the final records and the loop ends. Each pack after
            // the first allocates nothing (recorded offsets are reused),
            // so the sequence converges; the guard is the runaway brake.
            let mut guard = 0;
            loop {
                guard += 1;
                // G3.1: the dirty datasets' data-objsets are re-packed
                // **before** the space-map pass — their fresh allocations (a
                // C block too small to rewrite in place) must land in this
                // pass's maps, and a re-wired `ds_bp` (mos_dirty) must be
                // packed into the MOS array in the same pass. A failed pack
                // leaves the flag for the next sync (the loop aborts on the
                // error).
                let data_dirty: Vec<u64> = self.data_dirty.iter().copied().collect();
                for dsobj in &data_dirty {
                    self.assemble_data_root(*dsobj, txg)?;
                }
                let (added, wrote) = self.sync_space_maps(txg)?;
                if self.mos_dirty || added || wrote || !data_dirty.is_empty() {
                    self.assemble_mos_root(txg)?;
                } else {
                    break;
                }
                if guard >= 4 {
                    return Err(Error::Internal);
                }
            }
        } else {
            // A legacy pool has no `c_space`; the call is a no-op, but keep
            // it so the space-map path is exercised identically everywhere.
            self.sync_space_maps(txg)?;
        }

        // Commit the durable state (the ZIL step above may have advanced
        // the allocator; the refresh just wrote new blocks) before the
        // labels — the crash-consistent order (data first, identity last).
        self.persist_superblock(txg)?;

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

    /// The pool's used space (C `dsl_pool_space_used`): the bytes held by
    /// objects. A C-model pool (`c_space` set) is its space map's allocated
    /// space — the allocator uses the full `asize`, from 0 up, so there is no
    /// `DATA_START` headroom to exclude. A legacy (Old-layout) pool is the free
    /// space subtracted from the allocatable region past `DATA_START`.
    #[must_use]
    pub fn used_space(&self) -> u64 {
        if let Some(group) = &self.sb.c_space {
            return group.alloc_space();
        }
        (self.sb.vdev_size - DATA_START).saturating_sub(self.sb.free_space())
    }

    /// Space dirtied since the last [`Self::sync`] (C `dp_dirty_sync`).
    #[must_use]
    pub const fn dirty_space_used(&self) -> u64 {
        self.dirty_space
    }

    /// Space a new write may still use (C `dsl_pool_space_available`): the
    /// free space, minus the dirty (sync-pending) portion, and minus the
    /// datasets' `reservation` holds (C `dsl_dataset_set_reservation` — a
    /// reservation stays charged against the pool's available space until
    /// it is lowered, so `zfs set reservation=X` over the available space
    /// is the C ENOSPC gate). This is the **set/write gate** — distinct
    /// from the `zfs list AVAIL` / `zfs get available` *reporting* surface
    /// ([`Self::dataset_available`]), the way C keeps
    /// `dsl_pool_space_available` (the gate) separate from
    /// `dsl_get_available` (the display).
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.sb
            .free_space()
            .saturating_sub(self.dirty_space)
            .saturating_sub(self.reservations_used())
    }

    /// The sum of the datasets' `reservation` and `refreservation` properties
    /// (C `dsl_dataset_space_reservation` across the pool): the guaranteed
    /// minimum the pool keeps free for those datasets. Both the directory
    /// reservation (C `dsl_dir_set_reservation`) and the referenced
    /// reservation (C `dsl_dataset_set_refreservation`) hold pool space, so
    /// both feed this single `space_available()` gate.
    #[must_use]
    pub fn reservations_used(&self) -> u64 {
        self.datasets.values().fold(0, |mut sum, ds| {
            for name in ["reservation", "refreservation"] {
                if let Ok(DslPropValue::Int(v)) = ds.props.get(name) {
                    sum = sum.saturating_add(v);
                }
            }
            sum
        })
    }

    // -- available-space reporting (C `dsl_get_available`) -----------------

    /// The pool's total allocatable space (free + used) — the MVP's
    /// `spa_get_dspace` (the allocator's whole capacity).
    #[must_use]
    pub fn pool_total_space(&self) -> u64 {
        self.free_space().saturating_add(self.used_space())
    }

    /// The pool's slop space (C `spa_get_slop_space`, spa_misc.c:1968):
    /// `MIN(total >> spa_slop_shift, spa_max_slop)`, floored at
    /// `MIN(total / 2, spa_min_slop)` — on small pools the slop is *half
    /// the pool*, which is why a freshly created C pool reports
    /// `zfs list AVAIL` ≈ size/2 − used. C's embedded-log term has no MVP
    /// counterpart (no slog), and the `ZFS_SPACE_CHECK_*` policy scaling of
    /// `dsl_pool_adjustedsize` is a write-gate concern (not this display
    /// surface, which is `ZFS_SPACE_CHECK_NORMAL`).
    #[must_use]
    pub fn slop_space(&self) -> u64 {
        const SPA_SLOP_SHIFT: u32 = 5; // C `spa_slop_shift` default
        const SPA_MIN_SLOP: u64 = 128 * 1024 * 1024;
        const SPA_MAX_SLOP: u64 = 128 * 1024 * 1024 * 1024;
        let space = self.pool_total_space();
        if space == 0 {
            return 0;
        }
        let slop = (space >> SPA_SLOP_SHIFT).min(SPA_MAX_SLOP);
        // C: `slop = MAX(slop, MIN(space >> 1, spa_min_slop))`.
        slop.max((space >> 1).min(SPA_MIN_SLOP))
    }

    /// C `dsl_pool_adjustedsize(dp, ZFS_SPACE_CHECK_NORMAL)` (dsl_pool.c:917):
    /// the pool's total space minus the slop (the MVP has no checkpoint or
    /// deferred-free space — the allocator has neither).
    #[must_use]
    pub fn pool_available_base(&self) -> u64 {
        self.pool_total_space().saturating_sub(self.slop_space())
    }

    /// The dataset owning `dir_obj`'s `dsl_dir` (C `dsl_dir_hold_obj`): the
    /// first dataset in dsobj order whose `ds_dir_obj` matches (for a shared
    /// head/snapshot dir, that is the head — the snapshots are created later).
    #[must_use]
    pub fn dataset_by_dir(&self, dir_obj: u64) -> Option<&DslDataset> {
        if dir_obj == 0 {
            return None;
        }
        self.datasets.values().find(|d| d.ds.ds_dir_obj == dir_obj)
    }

    /// `ds`'s parent dataset, resolved against **both** `dd_parent_obj`
    /// encodings: the legacy layout stores the parent's *dataset* object
    /// (a key of `self.datasets`), the C-importable layout the parent's
    /// *dir* object (object numbers are allocated contiguously and never
    /// reused, so a dir object is never a datasets-map key — the two lookups
    /// can't collide).
    #[must_use]
    pub fn parent_dataset_of(&self, ds: &DslDataset) -> Option<&DslDataset> {
        let p = ds.dd.dd_parent_obj;
        if p == 0 {
            return None;
        }
        self.datasets.get(&p).or_else(|| self.dataset_by_dir(p))
    }

    /// `dsobj` and its ancestors, self first (each via
    /// [`Self::parent_dataset_of`]).
    #[must_use]
    pub fn dataset_chain(&self, dsobj: u64) -> Vec<u64> {
        let mut chain = Vec::new();
        let mut cur = Some(dsobj);
        while let Some(obj) = cur {
            chain.push(obj);
            cur = self
                .datasets
                .get(&obj)
                .and_then(|d| self.parent_dataset_of(d).map(|p| p.dsobj));
        }
        chain
    }

    /// C `dsl_dir_space_available(dd, NULL, 0, TRUE)` (dsl_dir.c:1199) — the
    /// ondiskonly display walk up the parent chain: each level's space is
    /// `min(parentspace, quota - used)`; `quota` is the dataset's `quota`
    /// (`dd_quota`), capped by the pool's adjusted size at the pool root,
    /// and a `dd_reserved` hold above `used` adds its `dd_reserved - used`
    /// headroom to the parent's space (skipped at the root, where
    /// `parentspace` is unlimited — C-probed: a root reservation adds no
    /// headroom of its own).
    fn dir_available_of(&self, ds: &DslDataset) -> u64 {
        let parent = self.parent_dataset_of(ds);
        let mut quota = u64::MAX;
        let mut parent_space = u64::MAX;
        if let Some(parent_ds) = parent {
            parent_space = self.dir_available_of(parent_ds);
        }
        if ds.dd.dd_quota != 0 {
            quota = ds.dd.dd_quota;
        }
        let used = ds.dd.dd_used_bytes;
        if parent.is_none() {
            quota = quota.min(self.pool_available_base());
        }
        if ds.dd.dd_reserved > used && parent_space != u64::MAX {
            parent_space = parent_space.saturating_add(ds.dd.dd_reserved - used);
        }
        if used > quota {
            0
        } else {
            parent_space.min(quota - used)
        }
    }

    /// C `dsl_get_available(ds)` (dsl_dataset.c:2656) — the `zfs list AVAIL`
    /// / `zfs get available` value: the dir walk's space, plus the
    /// `refreservation` headroom (C `ds->ds_reserved - ds_unique_bytes`, applied
    /// when `refreservation > unique`; `ds->ds_reserved` is the `refreservation`
    /// property), and capped by `refquota` when set (`min(avail, refquota -
    /// referenced)`, or 0 once the quota is exhausted).
    ///
    /// The `refreservation` property is C's canonical headroom source, but the
    /// import path does not load the dir props ZAP into [`DslDataset::props`],
    /// so a C-imported volume (where C reserves `refreservation = volsize` at
    /// `zfs create -V`) carries the headroom only in the on-disk
    /// `dd_used_breakdown[DD_USED_REFRSRV]` charge. C keeps
    /// `usedbyrefreservation == refreservation - unique`, so that charge is the
    /// faithful headroom source for imported datasets; the larger of the two is
    /// the boost (covers both C-imported and OX-created volumes).
    #[must_use]
    pub fn dataset_available(&self, dsobj: u64) -> u64 {
        let Some(ds) = self.datasets.get(&dsobj) else {
            return 0;
        };
        let mut avail = self.dir_available_of(ds);
        let refreservation = match ds.props.get("refreservation") {
            Ok(DslPropValue::Int(v)) => v,
            _ => 0,
        };
        let unique = ds.ds.ds_referenced_bytes; // MVP proxy for `ds_unique_bytes`
        let boost_from_prop = if refreservation > unique {
            refreservation - unique
        } else {
            0
        };
        let boost_from_disk = ds.dd.dd_used_breakdown[DD_USED_REFRSRV];
        let boost = boost_from_prop.max(boost_from_disk);
        if boost != 0 {
            avail = avail.saturating_add(boost);
        }
        let refquota = match ds.props.get("refquota") {
            Ok(DslPropValue::Int(v)) => v,
            _ => 0,
        };
        if refquota != 0 {
            let refd = ds.ds.ds_referenced_bytes;
            if refd < refquota {
                avail = avail.min(refquota - refd);
            } else {
                avail = 0;
            }
        }
        avail
    }

    /// C `dsl_dir_diduse_space_impl` (dsl_dir.c:1573) + the
    /// `dsl_dir_diduse_transfer_space_impl` parent-propagation chain:
    /// charge a signed `delta` (a reservation release is negative) to
    /// `dsobj`'s dir under the `breakdown` class, then propagate the
    /// reservation-floor-aware delta (C `parent_delta`, dsl_dir.c:1156:
    /// `MAX(used + d, dd_reserved) - MAX(used, dd_reserved)`) up the parent
    /// chain, each level under `DD_USED_CHILD`. `dd_used_bytes` and the
    /// breakdown class move together, so the C `ZFS_DEBUG` sum invariant
    /// (`dd_used_bytes == Σ dd_used_breakdown`) holds at every level.
    pub fn dir_diduse_space(&mut self, dsobj: u64, breakdown: usize, delta: i64) {
        if delta == 0 {
            return;
        }
        let chain = self.dataset_chain(dsobj);
        let mut d = delta as i128;
        for (i, &obj) in chain.iter().enumerate() {
            let Some(ds) = self.datasets.get_mut(&obj) else {
                continue;
            };
            // C `parent_delta` for the level above (the floor is *this*
            // dir's `dd_reserved`, taken before the mutation).
            if i + 1 < chain.len() {
                let used = i128::from(ds.dd.dd_used_bytes);
                let reserved = i128::from(ds.dd.dd_reserved);
                d = (used + d).max(reserved) - used.max(reserved);
                if d == 0 {
                    break;
                }
            }
            let class = if i == 0 { breakdown } else { DD_USED_CHILD };
            let used = i128::from(ds.dd.dd_used_bytes) + d;
            ds.dd.dd_used_bytes = used.clamp(0, i128::from(u64::MAX)) as u64;
            let b = i128::from(ds.dd.dd_used_breakdown[class]) + d;
            ds.dd.dd_used_breakdown[class] = b.clamp(0, i128::from(u64::MAX)) as u64;
        }
    }

    /// Charge a dataset-creation overhead to `parent_dsobj` (the direct
    /// parent) and roll it up the chain, then persist the affected dirs.
    /// C lands the MOS-object creation overhead on the pool root (via the
    /// `$MOS` placeholder dir); the MVP simplifies that to one
    /// [`DSL_DATASET_SPACE`] on the direct parent's `usedchild` (plus
    /// `extra` — a volume's `volsize`), so `available` reflects the creation
    /// and [`Self::release_destruction`] releases it exactly (D03).
    fn charge_creation(&mut self, parent_dsobj: u64, extra: u64, txg: Txg) -> OxideResult<()> {
        let delta = (i128::from(DSL_DATASET_SPACE) + i128::from(extra))
            .clamp(0, i128::from(i64::MAX)) as i64;
        self.dir_diduse_space(parent_dsobj, DD_USED_CHILD, delta);
        for obj in self.dataset_chain(parent_dsobj) {
            self.write_dataset(obj, txg)?;
        }
        Ok(())
    }

    /// Release a destroyed dataset's holds to its parent (C `dsl_destroy.c`):
    /// the creation overhead + `volsize` (`extra`) + the `refreservation`
    /// excess under `DD_USED_CHILD`, and the `reservation` excess under
    /// `DD_USED_CHILD_RSRV`, then persist the affected dirs. The inverse of
    /// [`Self::charge_creation`] + the `prop_set_*reservation` rollups.
    fn release_destruction(
        &mut self,
        parent_dsobj: u64,
        extra: u64,
        refr_excess: u64,
        rsrv_excess: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let child_delta =
            i128::from(DSL_DATASET_SPACE) + i128::from(extra) + i128::from(refr_excess);
        let rsrv_delta = i128::from(rsrv_excess);
        if child_delta == 0 && rsrv_delta == 0 {
            return Ok(());
        }
        if child_delta > 0 {
            self.dir_diduse_space(
                parent_dsobj,
                DD_USED_CHILD,
                -(child_delta.clamp(0, i128::from(i64::MAX)) as i64),
            );
        }
        if rsrv_delta > 0 {
            self.dir_diduse_space(
                parent_dsobj,
                DD_USED_CHILD_RSRV,
                -(rsrv_delta.clamp(0, i128::from(i64::MAX)) as i64),
            );
        }
        for obj in self.dataset_chain(parent_dsobj) {
            self.write_dataset(obj, txg)?;
        }
        Ok(())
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
    /// (dirty until the next [`Self::sync`]). Delegates to
    /// [`Self::diduse_block`] (the volume path — `used == uncompressed`).
    pub fn diduse_space(&mut self, dsobj: u64, delta: u64) {
        self.diduse_block(dsobj, delta, delta);
    }

    /// The head containing `dsobj`'s origin snapshot, if `dsobj` is a
    /// clone (K5 D3.3): `dd_origin_obj` names the snapshot, and the
    /// snapshot's name `head@tag` names the head (the same resolution
    /// [`Self::promote_dataset] uses).
    #[must_use]
    pub fn origin_head_of(&self, dsobj: u64) -> Option<u64> {
        let snap_dsobj = self.datasets.get(&dsobj)?.dd.dd_origin_obj;
        if snap_dsobj == 0 {
            return None;
        }
        let head_name = self
            .dataset(snap_dsobj)?
            .name
            .rsplit_once('@')?
            .0
            .to_string();
        self.datasets
            .values()
            .find(|d| d.name == head_name)
            .map(|d| d.dsobj)
    }

    /// `dsl_dataset_diduse_space` over a born block (K5 D3.3): the
    /// dataset's `block_born` counters (referenced / uncompressed /
    /// `blocks_born`), its own dir's used under `DD_USED_HEAD` (C
    /// `dsl_dataset_apply_deltas` → `dsl_dir_diduse_transfer_space`: a
    /// born block's unique space grows the *writing* dataset's own dir —
    /// the same for a clone as for a head; the head's `usedrefreserv` is
    /// only ever charged by `set refreservation` / snapshot / clone-swap,
    /// which the MVP does not model), and the pool's dirty space.
    /// `dd_used_bytes` and the breakdown move together, so the
    /// C `ZFS_DEBUG` sum invariant (`dd_used_bytes == Σ dd_used_breakdown`)
    /// holds at every level.
    pub fn diduse_block(&mut self, dsobj: u64, used: u64, uncompressed: u64) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_born(used, uncompressed);
            ds.dd.dd_used_bytes = ds.dd.dd_used_bytes.saturating_add(used);
            ds.dd.dd_used_breakdown[DD_USED_HEAD] =
                ds.dd.dd_used_breakdown[DD_USED_HEAD].saturating_add(used);
        }
        self.dirty_space = self.dirty_space.saturating_add(used);
    }

    /// `dsl_dataset_unduse_space` over a killed block (K5 D3.3) — the
    /// inverse of [`Self::diduse_block`]. `shared` is `true` when a
    /// snapshot still references the block: the accounting then moves
    /// within the dataset's own dir from `DD_USED_HEAD` to
    /// `DD_USED_SNAP` (`dd_used_bytes` unchanged — the space is still
    /// referenced, now shared); otherwise it is released from the
    /// dataset's own `DD_USED_HEAD` (the slot `diduse_block` charged —
    /// a clone charges its own dir, as in C).
    pub fn unduse_block(&mut self, dsobj: u64, used: u64, uncompressed: u64, shared: bool) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_kill(used, uncompressed, shared);
        }
        if shared {
            // The block is still referenced (a snapshot holds it): the dir's
            // total used is unchanged, so the space merely moves
            // `DD_USED_HEAD` → `DD_USED_SNAP` within the dataset's own dir
            // and the pool's dirty space stays put — the block is not freed,
            // so no pool space is released (the inverse `diduse_block`
            // charged it once; the shared kill cancels nothing).
            if let Some(d) = self.datasets.get_mut(&dsobj) {
                d.dd.dd_used_breakdown[DD_USED_SNAP] =
                    d.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(used);
                d.dd.dd_used_breakdown[DD_USED_HEAD] =
                    d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
            }
        } else {
            // Unique: the block is freed — released from the dataset's own
            // `DD_USED_HEAD` (the slot `diduse_block` charged), and the
            // pool's dirty space with it.
            if let Some(d) = self.datasets.get_mut(&dsobj) {
                d.dd.dd_used_bytes = d.dd.dd_used_bytes.saturating_sub(used);
                d.dd.dd_used_breakdown[DD_USED_HEAD] =
                    d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
            }
            self.dirty_space = self.dirty_space.saturating_sub(used);
        }
    }

    /// `dsl_dataset_block_remapped` over `dsobj`'s space (K5 D3.3): its
    /// unique space has become shared (a snapshot was taken over it, or it
    /// was cloned) — the dir's accounting moves `DD_USED_HEAD` →
    /// `DD_USED_SNAP` (`dd_used_bytes` unchanged, so no pool dirty-space
    /// delta) and the dataset's referenced / uncompressed counters drop.
    /// The K6 send seam reads the born / remapped / killed counters.
    pub fn remap_block(&mut self, dsobj: u64, used: u64, uncompressed: u64) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_remapped(used, uncompressed);
        }
        if let Some(d) = self.datasets.get_mut(&dsobj) {
            d.dd.dd_used_breakdown[DD_USED_SNAP] =
                d.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(used);
            d.dd.dd_used_breakdown[DD_USED_HEAD] =
                d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
        }
    }

    /// `dsl_pool_undirty_space` — cancel a [`Self::diduse_space`] (the C
    /// undirty path on a rolled-back write).
    pub fn undirty_space(&mut self, delta: u64) {
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }
}

/// One on-disk block pointer (C `blkptr_t`, 128 bytes).
const BP_SIZE: usize = mem::size_of::<BlkPtrRaw>();

/// Overwrite one 128-byte block-pointer slot of a fixture block's bytes
/// with `bp`'s on-disk form (the re-point: the parent's bp bytes are what
/// the C reader follows, so its DVA / sizes / digest / fill must match the
/// freshly written child).
fn zpl_patch_bp(buf: &mut [u8], offset: usize, bp: &BlkPtr) {
    let raw = blkptr_raw_to_bytes(&bp.to_raw());
    buf[offset..offset + BP_SIZE].copy_from_slice(&raw);
}

/// Write `data` (a whole number of `blocksize` bytes) to object `objid` as
/// full blocks (block 0, 1, …) — the space-map / `metaslab_array` body
/// layout (K9 item 4). A rewrite of an existing block reuses its recorded
/// offset (in-place), so a stale label's block pointers stay valid across
/// a crash.
///
/// # Errors
///
/// The MOS write error (propagated from [`Objset::write`]).
fn write_full_blocks(
    mos: &mut Objset,
    arc: &ArcCache,
    exec: &DslExecutor,
    objid: u64,
    data: &[u8],
    blocksize: usize,
    txg: Txg,
) -> OxideResult<()> {
    let mut blkid: u64 = 0;
    for chunk in data.chunks(blocksize) {
        mos.write(objid, blkid, chunk.to_vec(), txg, arc, exec)?;
        blkid += 1;
    }
    Ok(())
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

/// The C-visible block offsets of one dataset's **data objset**, recorded at
/// import ([`c_data_objset`]) so [`DslPool::assemble_data_root`] re-writes
/// them **in place** where C reserved full blocks (the K4 in-place intent):
/// a re-pack at sync keeps the `ds_bp` the MOS record (and any stale C
/// label) carries valid, and the allocator cursor does not advance.
#[derive(Debug, Clone)]
struct DataObjsetOffs {
    /// The meta-dnode's `dn_nlevels` (1 = the dnode tail carries the level-0
    /// blkptrs; ≥ 2 = a single interior chain — C's `dn_nblkptr == 1`
    /// datasets).
    nlevels: u8,
    /// The meta-dnode's `dn_indblkshift` (interior size = `1 << shift`).
    indblkshift: u64,
    /// The `objset_phys_t` root offset (reusable — the `ds_bp` C wired).
    root: Option<u64>,
    /// The level-0 dnode-array block offsets, in blkid order (a `None` slot
    /// is a C block whose reservation is smaller than oxide re-writes —
    /// e.g. LZ4-compressed — and must be allocated fresh; C's block is left
    /// orphaned but accounted, the g9 guard from `restore_mos_offsets`).
    level0: Vec<Option<u64>>,
    /// The interior block offsets: `interior[i]` = level `i + 1` (C's
    /// interior levels run 1..=`dn_nlevels - 1`; empty for `dn_nlevels ==
    /// 1`). Same `None` guard as [`Self::level0`].
    interior: Vec<Option<u64>>,
}

/// Open a C-origin dataset's **data objset** (the A→B half of
/// `dmu_objset_open`, K9 G3.1): read the `objset_phys_t` (`os_type == 2`),
/// walk the meta-dnode's dnode-array chain (C's `dn_nblkptr == 1` datasets —
/// the 6-level tree a fresh C ZPL dataset carries), and reconstruct the
/// object registry as a **view** over the C dnode array — the per-dataset
/// mirror of [`c_root_superblock`] for the MOS.
///
/// The views are keyed `(dsobj, objid)` — object 1 in a dataset and object 1
/// in the MOS are different records, so the shared view map must be
/// per-objset. The returned [`DataObjsetOffs`] records which C blocks
/// [`DslPool::assemble_data_root`] may rewrite in place (the full-size
/// reservations); a smaller (compressed) reservation is `None` (allocate
/// fresh, leave C's block orphaned-but-accounted — the g9 guard).
///
/// # Errors
///
/// - [`Error::Corrupt`] — a hole root, a truncated `objset_phys_t`, a hole
///   where the chain must point, or an empty object set;
/// - [`Error::NotSupported`] — a non-ZFS objset type, or a meta-dnode shape
///   the walk does not cover (`dn_nblkptr > 1` multi-chain arrays);
/// - the mapped ZIO error on a read / verify failure.
fn c_data_objset(
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    dsobj: u64,
    root: BlkPtr,
) -> OxideResult<(
    crate::dmu::space::ObjsetRecord,
    BTreeMap<(u64, u64), (BlkPtr, u64)>,
    DataObjsetOffs,
)> {
    if root.is_hole() {
        return Err(Error::Corrupt);
    }
    // 1) The `objset_phys_t` (the ARC decompresses LZ4 + verifies
    //    Fletcher4), keyed at [`DATA_ROOT_LV`] — one level above the
    //    dnode-tree levels — so it never aliases a dnode-array block (block 0
    //    is `(dsobj, 0, 0, 0)`) under one ARC key.
    let root_bytes = arc
        .read(
            Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
            &root,
            txg,
            exec,
        )
        .map_err(zio_err)?;
    if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
        return Err(Error::Corrupt);
    }
    let os = ObjsetPhys::from_bytes(&root_bytes);
    // C `dmu_objset_open_impl` accepts a ZFS dataset objset here (the MOS,
    // type 1, is the pool's meta objset — not a dataset; zvols, type 3,
    // arrive with the data-plane work).
    if os.os_type != 2 {
        return Err(Error::NotSupported);
    }
    let meta = os.os_meta_dnode;
    if meta.dn_nlevels == 0 || meta.dn_nblkptr == 0 {
        return Err(Error::Corrupt);
    }

    const LEAF_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
    const SLOTS_PER_BLOCK: u64 = LEAF_BLK / DNODE_MIN_SIZE as u64; // 32
    let ind_size = 1u64 << meta.dn_indblkshift;
    let mut level0: Vec<BlkPtr> = Vec::new();
    let mut offs = DataObjsetOffs {
        nlevels: meta.dn_nlevels,
        indblkshift: meta.dn_indblkshift as u64,
        root: if root.blk_dva[0].asize >= OBJSET_PHYS_SIZE_V3 as u64 {
            Some(root.blk_dva[0].offset)
        } else {
            None
        },
        level0: Vec::new(),
        interior: if meta.dn_nlevels == 1 {
            Vec::new()
        } else {
            alloc::vec![None; (meta.dn_nlevels - 1) as usize]
        },
    };

    // 2) The dnode-array level-0 blocks. C's fresh datasets carry the
    //    single-chain shape (meta-dnode → L(N-1) → … → L1 → [leaves], slot 0
    //    live at each level); a `dn_nlevels == 1` dnode carries the leaves in
    //    its tail (≤ `DN_MAX_NBLKPTR`). C's `dn_nblkptr` is the **slot** count,
    //    not the live count (a fresh ZPL dataset carries `dn_nblkptr == 3`
    //    with only slot 0 live), so the single-chain guard is the number of
    //    live (non-hole) top-level pointers. The bookmark keying `(dsobj, 0,
    //    lvl, 0)` / `(dsobj, 0, 0, i)` is the meta-chain's key space —
    //    disjoint from the dnode-block keys (objid ≥ 1) and the B→A fixture
    //    writer's `(dsobj, 1..11, 0, 0)` slot keying.
    let n_top = (0..meta.dn_nblkptr as usize)
        .filter(|&i| !meta.blkptr(i).is_hole())
        .count();
    match (meta.dn_nlevels, n_top) {
        (1, _) => {
            // Keep the **dense** leaf indexing: object id = leaf-index * 32 +
            // slot, and a freed leaf is a hole at its original index (C frees
            // a leaf without shifting the rest). Dropping holes here would
            // collapse later leaves onto earlier indices (the O6 128→64 / 256→96
            // misregistration).
            for i in 0..meta.dn_nblkptr as usize {
                level0.push(meta.blkptr(i));
            }
        }
        (_, 1) => {
            let bp_raw_len = mem::size_of::<BlkPtrRaw>();
            let mut lvl = meta.dn_nlevels - 1;
            let mut bp = meta.blkptr(0);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            loop {
                // Record the reusable offset (the full-size-reservation
                // guard above), then descend: slot 0 of a chain interior is
                // its single child.
                if bp.blk_dva[0].asize >= ind_size {
                    offs.interior[(lvl - 1) as usize] = Some(bp.blk_dva[0].offset);
                }
                let bytes = arc
                    .read(
                        Zbookmark::from_parts(dsobj, 0, lvl as u64, 0),
                        &bp,
                        txg,
                        exec,
                    )
                    .map_err(zio_err)?;
                if lvl == 1 {
                    // The level-1 block: its blkptrs are the level-0 array
                    // blocks. Keep them **dense** (a freed leaf is a hole at its
                    // original index, C frees a leaf without shifting the rest), so
                    // the registry's `objid = leaf-index * 32 + slot` stays aligned —
                    // dropping holes here would collapse later leaves onto earlier
                    // indices (the O6 128→64 / 256→96 misregistration).
                    for chunk in bytes.chunks_exact(bp_raw_len) {
                        level0.push(BlkPtr::from_raw(blkptr_raw_from_bytes(chunk)));
                    }
                    break;
                }
                bp = BlkPtr::from_raw(blkptr_raw_from_bytes(&bytes[..bp_raw_len]));
                if bp.is_hole() {
                    return Err(Error::Corrupt);
                }
                lvl -= 1;
            }
        }
        _ => return Err(Error::NotSupported),
    }
    if level0.is_empty() {
        return Err(Error::Corrupt);
    }

    // 3) The object registry (a view over the C dnode array) + the C views
    //    (keyed `(dsobj, objid)` — object 1 here is a different record from
    //    the MOS's object 1).
    let mut objects = BTreeMap::new();
    let mut c_views = BTreeMap::new();
    for (bi, bp) in level0.iter().enumerate() {
        if bp.is_hole() {
            offs.level0.push(None);
            continue;
        }
        if (bi as u64) > meta.dn_maxblkid {
            // `dn_maxblkid` is the meta dnode's highest allocated level-0
            // block id — past it, no array block is live.
            break;
        }
        let block = arc
            .read(Zbookmark::from_parts(dsobj, 0, 0, bi as u64), bp, txg, exec)
            .map_err(zio_err)?;
        // Reuse only if C reserved the full 16 KiB oxide re-writes (a
        // compressed, smaller-`asize` block must not be — the g9 guard).
        if bp.blk_dva[0].asize >= LEAF_BLK {
            offs.level0.push(Some(bp.blk_dva[0].offset));
        } else {
            offs.level0.push(None);
        }
        let base = bp.blk_dva[0].offset;
        let n_slots = core::cmp::min(
            SLOTS_PER_BLOCK,
            (block.len() as u64) / DNODE_MIN_SIZE as u64,
        );
        // A live dnode with `dn_extra_slots == e` occupies `e + 1` slots
        // (C `dn_num_slots = dn_extra_slots + 1`) — skip its interior slots,
        // they are bonus bytes, not dnodes.
        let mut s = 0u64;
        while s < n_slots {
            let off = (s as usize) * DNODE_MIN_SIZE;
            let rec = &block[off..off + DNODE_MIN_SIZE];
            let phys = DnodePhys::from_bytes(rec);
            if phys.dn_type == 0 {
                s += 1; // a free slot (no record)
                continue;
            }
            let objid = (bi as u64) * SLOTS_PER_BLOCK + s;
            objects.insert(objid, base + s * DNODE_MIN_SIZE as u64);
            c_views.insert((dsobj, objid), (*bp, s));
            s += 1 + phys.dn_extra_slots as u64;
        }
    }
    if objects.is_empty() {
        return Err(Error::Corrupt);
    }

    // The record (C's default dataset block size is 4 KiB): `used` seeds
    // from the meta-dnode's `dn_used` (C `dmu_objset_open_impl` reads
    // `os_used` from there).
    let mut rec = crate::dmu::space::ObjsetRecord::new(MOS_BLOCKSIZE);
    rec.used = meta.dn_used;
    rec.objects = objects;
    Ok((rec, c_views, offs))
}

/// Rebuild a [`DmuSuperblock`] from a C-created pool's MOS root (the A→B
/// import fallback, K9 Work Item C): read the `objset_phys_t` (the `ub_rootbp`
/// block, decompressed + checksum-verified by the ARC), confirm it is a meta
/// objset (`os_type == DMU_OST_META == 1`), walk the meta-dnode's dnode-array
/// block(s), and reconstruct the object registry.
///
/// The registry is a **view** over the C on-disk layout, not a copy: each
/// object's 512-byte dnode record stays where C wrote it (in the dnode array,
/// 32 records per 16 KiB block), and [`Objset`] reads exactly those bytes — its
/// blkptrs already name the pool's data blocks at their C offsets, so no write
/// is needed to import. A zero slot is a free object id (no record).
///
/// The space allocator is seeded from the pool's space maps (K9 Work Item D /
/// item 3, A→B import): the geometry is the C one (`ashift = vdev_ashift`,
/// `ms_shift = metaslab_shift_for(vdev_size)`, `data_start = 0`,
/// `asize = vdev_size` — C allocates from asize 0 up). A `metaslab_array`
/// object names each metaslab's space-map object (entry `0` = all-free / no
/// map yet, the C lazy-open contract); with it the group is decoded from the
/// on-disk maps (so a re-import never re-hands-out already-allocated bytes —
/// the B→A clobber regression), and without it the group is all-free and lazy.
///
/// If `top_zap` is present (the label's `com.delphix:vdev_zap_top` object),
/// the C pool's **log spacemaps** are imported too (C `spa_ld_log_sm_*`):
/// the top ZAP's `ms_unflushed_phys_txgs` array gives each metaslab's
/// unflushed txg, the pool dir's `com.delphix:log_spacemap_zap` ZAP names the
/// per-txg log objects (keys are `zap_add_int_key`'s `%llx` hex strings),
/// and the non-empty logs are replayed onto the group (C `spa_ld_log_sm_cb`
/// skip rule + last-write-wins). The non-empty log object ids are returned so
/// the first [`DslPool::sync`] neutralizes them (bodies emptied; the ZAP
/// entries and the unflushed array stay — C's import invariants).
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — the root is a hole (no C MOS on disk);
/// - [`Error::Corrupt`] — a truncated / wrong-type `objset_phys_t`, a bad
///   dnode array, an empty object set, a space map that does not decode, or a
///   log-spacemap invariant violation (an unflushed txg with no log at it);
/// - the mapped ZIO error on a read / verify failure.
fn c_root_superblock(
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    root: BlkPtr,
    vdev_size: u64,
    ashift_hint: Option<u64>,
    ms_shift_hint: Option<u64>,
    metaslab_array: Option<u64>,
    top_zap: Option<u64>,
) -> OxideResult<(DmuSuperblock, Vec<Option<u64>>, Option<u64>, Vec<u64>)> {
    if root.is_hole() {
        return Err(Error::PoolNotFound);
    }
    // 1) The `objset_phys_t` (the ARC decompresses LZ4 + verifies Fletcher4).
    //    The bookmark matches the B→A writer's keying (`assemble_mos_root`
    //    writes the root as obj-0 level 2) so an ARC shared between the two
    //    paths never aliases the root with a dnode-array block (obj-0 level
    //    0) under the same key.
    let root_bytes = match arc.read(
        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
        &root,
        txg,
        exec,
    ) {
        Ok(b) => b,
        Err(e) => return Err(zio_err(e)),
    };
    if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
        crate::p07ab!(
            "P07AB_CRS root len={} != OBJSET_PHYS_SIZE_V3={}",
            root_bytes.len(),
            OBJSET_PHYS_SIZE_V3
        );
        return Err(Error::Corrupt);
    }
    let os_phys = ObjsetPhys::from_bytes(&root_bytes);
    // C `dmu_objset_open_impl` requires the MOS to be a meta objset.
    if os_phys.os_type != 1 {
        crate::p07ab!("P07AB_CRS os_type={}", os_phys.os_type);
        return Err(Error::Corrupt);
    }
    let meta = os_phys.os_meta_dnode;
    if meta.dn_nblkptr == 0 {
        crate::p07ab!("P07AB_CRS meta dn_nblkptr=0 nlevels={}", meta.dn_nlevels);
        return Err(Error::Corrupt);
    }
    // 2) The dnode-array level-0 blocks (the meta-dnode's `dn_nlevels`).
    //    `dn_nblkptr > 1` means several interior blocks (C `dn_blkptr[3]`):
    //    their level-0 blkptrs concatenate **in blkptr order** — walking
    //    only `blkptr(0)` drops the rest of the array (and its objects).
    const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
    const SLOTS_PER_BLOCK: u64 = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
    let mut level0: Vec<BlkPtr> = Vec::new();
    match meta.dn_nlevels {
        1 => {
            for i in 0..meta.dn_nblkptr as usize {
                level0.push(meta.blkptr(i));
            }
        }
        2 => {
            for i in 0..meta.dn_nblkptr as usize {
                let ind_bp = meta.blkptr(i);
                if ind_bp.is_hole() {
                    continue;
                }
                let ind_bytes = arc
                    .read(
                        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, i as u64),
                        &ind_bp,
                        txg,
                        exec,
                    )
                    .map_err(zio_err)?;
                let bs = mem::size_of::<BlkPtrRaw>();
                for chunk in ind_bytes.chunks_exact(bs) {
                    level0.push(BlkPtr::from_raw(blkptr_raw_from_bytes(chunk)));
                }
            }
        }
        _ => {
            crate::p07ab!(
                "P07AB_CRS meta nlevels={} nblkptr={} NOT IN {{1,2}}",
                meta.dn_nlevels,
                meta.dn_nblkptr
            );
            return Err(Error::Corrupt);
        }
    }
    if level0.iter().all(|bp| bp.is_hole()) {
        crate::p07ab!("P07AB_CRS level0 all holes");
        return Err(Error::Corrupt);
    }

    // 3) The object registry: `objid → device offset of its dnode record`
    //    (a view into the C dnode array) + the C-view itself (`objid →`
    //    array-block blkptr + slot) so [`Objset`] reads the record through
    //    the ARC (decompress + verify) instead of a raw 512-byte read.
    let mut objects = BTreeMap::new();
    let mut c_views = BTreeMap::new();
    for (bi, bp) in level0.iter().enumerate() {
        if bp.is_hole() {
            continue;
        }
        if (bi as u64) > meta.dn_maxblkid {
            // `dn_maxblkid` is the meta dnode's highest allocated **block** id
            // (a level-0 blkid), not an objid bound — past it, no array block
            // is live. (It bounds the *blocks*, so objids may run far past
            // it: 32 dnodes per block.)
            break;
        }
        let block = arc
            .read(
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, bi as u64),
                bp,
                txg,
                exec,
            )
            .map_err(zio_err)?;
        let base = bp.blk_dva[0].offset;
        let n_slots = core::cmp::min(
            SLOTS_PER_BLOCK,
            (block.len() as u64) / DNODE_MIN_SIZE as u64,
        );
        // A live dnode with `dn_extra_slots == e` occupies `e + 1` slots
        // (C `dn_num_slots = dn_extra_slots + 1`) — skip its interior slots,
        // they are bonus bytes, not dnodes.
        let mut s = 0u64;
        while s < n_slots {
            let off = (s as usize) * DNODE_MIN_SIZE;
            let rec = &block[off..off + DNODE_MIN_SIZE];
            let phys = DnodePhys::from_bytes(rec);
            if phys.dn_type == 0 {
                s += 1; // a free slot (no record)
                continue;
            }
            let objid = (bi as u64) * SLOTS_PER_BLOCK + s;
            objects.insert(objid, base + s * DNODE_MIN_SIZE as u64);
            c_views.insert((MOS_OBJSET_ID, objid), (*bp, s));
            s += 1 + phys.dn_extra_slots as u64;
        }
    }
    if objects.is_empty() {
        crate::p07ab!(
            "P07AB_CRS objects empty (level0 n={} maxblkid={})",
            level0.len(),
            meta.dn_maxblkid
        );
        return Err(Error::Corrupt);
    }
    // The next free id (C `dmu_object_alloc`'s lowest-free scan): the lowest
    // hole left by a freed object, or one past the highest used id when the
    // low range is contiguous (G4 — a `max + 1` seed is C-parity only in the
    // contiguous case, and would skip a reuseable hole otherwise).
    let used_ids: alloc::collections::BTreeSet<u64> = objects.keys().copied().collect();
    let next_objset_id = crate::dmu::space::next_free_id(&used_ids);

    let mut rec = crate::dmu::space::ObjsetRecord::new(MOS_BLOCKSIZE);
    rec.objects = objects;
    let mut sb = DmuSuperblock::new(vdev_size);
    sb.c_views = c_views;
    sb.objsets.insert(MOS_OBJSET_ID, rec);
    sb.next_objset_id = next_objset_id;

    // Seed the C space allocator from the pool's space maps (K9 Work Item D /
    // item 3, A→B import): decode each metaslab's space-map object (bonus
    // header + entry body) so a re-import never re-hands-out already-allocated
    // bytes — the B→A clobber regression. A fresh pool (no `metaslab_array`)
    // is all-free and lazy (C `vdev_metaslab_create`).
    //
    // `ashift` is a genuine install-time tunable (`vdev_file_logical_ashift`),
    // so it is re-derived from the space maps' `smp_alloc` (bytes vs. units) —
    // see [`resolve_ashift`]. `ms_shift` is **not** a user tunable: C computes
    // it from the vdev's allocatable size (`vdev_metaslab_init` →
    // [`metaslab_shift_for`]), so it is a deterministic function of `vdev_size`
    // (the label hint, if present, is the very same value C stored). The
    // `metaslab_array` body must **not** be used to infer it — C writes that
    // body in full blocks (padded to a multiple of 64 entries), so its length
    // is the block-padded width, not the metaslab count.
    let ms_shift = ms_shift_hint
        .unwrap_or_else(|| metaslab_shift_for(vdev_size))
        .clamp(MS_SHIFT_MIN, MS_SHIFT_MAX);
    #[cfg(not(feature = "no_std"))]
    crate::p07ab!(
        "P07AB_CRS space-map section: metaslab_array={metaslab_array:?} vdev_size={vdev_size} ms_shift={ms_shift} ashift_hint={ashift_hint:?} objects={}",
        sb.objsets.len()
    );
    let (group, space_map_objs, ashift) = match metaslab_array {
        Some(array_obj) => {
            let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec).map_err(|e| {
                crate::p07ab!("P07AB_CRS Objset::open failed: {e:?}");
                e
            })?;
            let body = mos.read(array_obj, 0, txg, arc, exec).map_err(|e| {
                crate::p07ab!("P07AB_CRS array body read obj={array_obj} failed: {e:?}");
                e
            })?;
            let mut entries = array_from_bytes(&body).map_err(|e| {
                crate::p07ab!(
                    "P07AB_CRS array_from_bytes body_len={} failed: {e:?}",
                    body.len()
                );
                e
            })?;
            // The real metaslab count (C `vdev_mscount = vdev_asize >>
            // vdev_ms_shift`); the block-padded body carries extra zero
            // entries beyond it, so keep exactly `count` (pad if the body was
            // somehow shorter than the geometry demands).
            let count = (vdev_size >> ms_shift).max(1) as usize;
            if entries.len() < count {
                entries.resize(count, 0);
            } else {
                entries.truncate(count);
            }
            // Fetch each non-zero map once; the ashift probe and the decode
            // both consume it.
            let mut fetched: BTreeMap<u64, (SpaceMapPhys, Vec<u8>)> = BTreeMap::new();
            for &object in &entries {
                if object == 0 {
                    continue;
                }
                let bonus = mos.bonus(object, arc, txg, exec).map_err(|e| {
                    crate::p07ab!("P07AB_CRS bonus read obj={object} failed: {e:?}");
                    e
                })?;
                let phys = SpaceMapPhys::from_bytes(&bonus).map_err(|e| {
                    crate::p07ab!("P07AB_CRS SpaceMapPhys::from_bytes obj={object} bonus_len={} failed: {e:?}", bonus.len());
                    e
                })?;
                let body = mos.read(object, 0, txg, arc, exec).map_err(|e| {
                    crate::p07ab!("P07AB_CRS map body read obj={object} failed: {e:?}");
                    e
                })?;
                fetched.insert(object, (phys, body));
            }
            let present: Vec<&(SpaceMapPhys, Vec<u8>)> = fetched.values().collect();
            let ashift = resolve_ashift(ashift_hint, &present);
            #[cfg(not(feature = "no_std"))]
            crate::p07ab!(
                "P07AB_CRS decode: count={} entries_len={} fetched={} ashift={ashift} ms_shift={ms_shift} vdev_size={vdev_size}",
                count, entries.len(), fetched.len()
            );
            #[cfg(not(feature = "no_std"))]
            dbg_dump_c_replay(&entries, &fetched, ashift, ms_shift);
            let group = MetaslabGroup::decode_from_array(
                None,
                ashift,
                ms_shift,
                0,
                vdev_size,
                &entries,
                |map_obj| fetched.get(&map_obj).cloned().ok_or(Error::Corrupt),
            )
            .map_err(|e| {
                crate::p07ab!("P07AB_CRS decode_from_array failed: {e:?}");
                e
            })?;
            let space_map_objs: Vec<Option<u64>> =
                entries.iter().map(|&e| (e != 0).then_some(e)).collect();
            (group, space_map_objs, ashift)
        }
        None => {
            let ashift = ashift_hint
                .filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX))
                .unwrap_or(ASHIFT_MIN);
            let group = MetaslabGroup::from_geometry(None, ashift, ms_shift, 0, vdev_size)?;
            let count = group.metaslab_count() as usize;
            (group, vec![None; count], ashift)
        }
    };

    // ── A→B log-spacemap import (C `spa_ld_log_sm_metadata` + `spa_ld_log_sm_
    // cb`) ── C's unflushed metaslab deltas live on disk in two places:
    // the top ZAP's `ms_unflushed_phys_txgs` array (per-metaslab txg) and the
    // pool dir's `com.delphix:log_spacemap_zap` ZAP (per-txg log space-map
    // objects). Replay the non-empty logs onto the base maps (ascending txg,
    // last write wins, skipping a log for a metaslab whose unflushed txg is
    // strictly greater — C's rule), and hand back the non-empty log object
    // ids so the first `DslPool::sync` empties their bodies (neutralization;
    // the ZAP entries and the unflushed array must stay for C's invariants).
    // A pool C has not crashed into (B→A pools, a clean C export) has an
    // empty log ZAP and an all-zero unflushed array: every step below is a
    // no-op for them.
    let io = ZapIo::new(txg, arc, exec);
    // 1) The per-metaslab unflushed txg array: the top ZAP's
    //    `ms_unflushed_phys_txgs` entry names a plain object (8 LE bytes per
    //    metaslab; a missing entry = all-zero, the C no-crash state).
    let unflushed_obj = match top_zap {
        Some(top_zap_obj) => {
            let mut top_zap =
                Zap::open(sb.clone(), MOS_OBJSET_ID, top_zap_obj, &io).map_err(|e| {
                    crate::p07ab!("P07AB_CRS top ZAP open obj={top_zap_obj} failed: {e:?}");
                    e
                })?;
            match top_zap.lookup(b"com.delphix:ms_unflushed_phys_txgs", &io) {
                Ok(objid) if objid != 0 => Some(objid),
                Ok(_) => None,
                Err(e) if matches!(e, Error::NotFound) => None,
                Err(e) => return Err(e),
            }
        }
        None => None,
    };
    // 2) The log ZAP (pool dir = MOS object 1 → `log_spacemap_zap`):
    //    `(txg, log object)` pairs, ascending txg. C's `zap_add_int_key`
    //    stores the txg as a `%llx` (lowercase hex) ASCII string key.
    //
    //    A pool dir that does not open as a ZAP (the synthetic minimal-MOS
    //    import fixtures; a real C pool's dir is validated by the dir-tree
    //    open long before this) means no log state to import — C only
    //    consults the key behind the `LOG_SPACEMAP` feature, and its
    //    `spa_ld_log_sm_metadata` treats a *missing key* (ENOENT) as
    //    "no logs".
    let log_zap_obj = match Zap::open(sb.clone(), MOS_OBJSET_ID, 1, &io) {
        Ok(mut dir) => match dir.lookup(b"com.delphix:log_spacemap_zap", &io) {
            Ok(objid) if objid != 0 => Some(objid),
            Ok(_) => None,
            Err(e) if matches!(e, Error::NotFound) => None,
            Err(e) => return Err(e),
        },
        Err(e) => {
            crate::p07ab!("P07AB_CRS pool dir not a ZAP ({e:?}) — no log ZAP");
            None
        }
    };
    let mut logs: Vec<(u64, u64)> = Vec::new();
    if let Some(zap_obj) = log_zap_obj {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, zap_obj, &io).map_err(|e| {
            crate::p07ab!("P07AB_CRS log ZAP open obj={zap_obj} failed: {e:?}");
            e
        })?;
        let mut cursor = zap.cursor_init(&io)?;
        while let Some(attr) = cursor.next() {
            let key: Vec<u8> = attr.name.iter().take_while(|&&b| b != 0).copied().collect();
            let key = core::str::from_utf8(&key).map_err(|_| Error::Corrupt)?;
            let log_txg = u64::from_str_radix(key, 16).map_err(|_| {
                crate::p07ab!("P07AB_CRS log ZAP key `{key}` is not a hex txg");
                Error::Corrupt
            })?;
            logs.push((log_txg, attr.value));
        }
    }
    logs.sort_unstable_by_key(|(t, _)| *t);
    // 3) The bodies: the unflushed array (8 LE bytes per metaslab, short /
    //    missing = zero) and each log's entry words (`smp_length` bytes,
    //    multi-block bodies read one block at a time). Hole blocks read as
    //    zeros, so a short array / body zero-fills (C `dmu_read` contract).
    let count = group.metaslab_count() as usize;
    let mut unflushed = vec![0u64; count];
    let mut log_entries: Vec<(u64, Vec<SpaceMapEntry>)> = Vec::new();
    let mut log_sm_objs = Vec::new();
    if unflushed_obj.is_some() || !logs.is_empty() {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_CRS Objset::open (log import) failed: {e:?}");
            e
        })?;
        if let Some(unflushed_obj) = unflushed_obj {
            let needed = count * 8;
            let mut body = Vec::new();
            let mut blkid = 0u64;
            while body.len() < needed {
                let chunk = mos
                    .read(unflushed_obj, blkid, txg, arc, exec)
                    .map_err(|e| {
                        crate::p07ab!(
                            "P07AB_CRS unflushed body read obj={unflushed_obj} blk={blkid} failed: {e:?}"
                        );
                        e
                    })?;
                body.extend_from_slice(&chunk);
                blkid += 1;
            }
            for (m, word) in unflushed.iter_mut().enumerate() {
                *word = u64::from_le_bytes(
                    body[m * 8..m * 8 + 8]
                        .try_into()
                        .expect("8-byte slice from a len-checked body"),
                );
            }
        }
        // The C import invariant (`spa_ld_log_sm_metadata`): every metaslab
        // whose unflushed txg is non-zero must have a log at exactly that
        // txg — C fails the import (ENOENT) without it.
        for m in 0..count {
            let t = unflushed[m];
            if t != 0 && !logs.iter().any(|(lt, _)| *lt == t) {
                crate::p07ab!(
                    "P07AB_CRS invariant: metaslab {m} unflushed_txg={t} but no log at txg {t}"
                );
                return Err(Error::Corrupt);
            }
        }
        for (log_txg, log_obj) in &logs {
            let bonus = mos.bonus(*log_obj, arc, txg, exec).map_err(|e| {
                crate::p07ab!("P07AB_CRS log bonus read obj={log_obj} failed: {e:?}");
                e
            })?;
            let phys = SpaceMapPhys::from_bytes(&bonus).map_err(|e| {
                crate::p07ab!(
                    "P07AB_CRS log SpaceMapPhys obj={log_obj} bonus_len={} failed: {e:?}",
                    bonus.len()
                );
                e
            })?;
            let len = phys.smp_length as usize;
            if len == 0 {
                continue; // an empty log — C's no-op replay
            }
            let mut body = Vec::with_capacity(len);
            let mut blkid = 0u64;
            while body.len() < len {
                let chunk = mos.read(*log_obj, blkid, txg, arc, exec).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_CRS log body read obj={log_obj} blk={blkid} failed: {e:?}"
                    );
                    e
                })?;
                body.extend_from_slice(&chunk);
                blkid += 1;
            }
            body.truncate(len);
            let entries: Vec<SpaceMapEntry> = decode_entries(&body)
                .into_iter()
                .filter_map(|de| match de {
                    DecodedEntry::Data(e) if e.run != 0 => Some(e),
                    _ => None, // debug pad words, zero runs
                })
                .collect();
            if entries.is_empty() {
                continue;
            }
            log_entries.push((*log_txg, entries));
            log_sm_objs.push(*log_obj);
        }
    }
    // 4) Replay onto the base maps (ascending txg, last write wins) and
    //    re-derive the group counters.
    group
        .replay_log_spacemaps(&unflushed, &log_entries)
        .map_err(|e| {
            crate::p07ab!("P07AB_CRS replay_log_spacemaps failed: {e:?}");
            e
        })?;
    // Reserve the pool's front unit (asize 0) permanently — the A→B import
    // half of the invariant `create_with_config` establishes on the B→A path:
    // OX's replica arrays (`[u64; 3]`, `mos_root_off`, `mos_array_offs`) use
    // offset 0 as the "no replica" sentinel, so the allocator must never hand
    // asize 0 back out as a live ditto slot (a replica at offset 0 is silently
    // dropped by `arc_write_replicas`). C's decoded space map may leave unit 0
    // free (a C-allocated-then-freed front unit — the O9 D2 pool) or already
    // allocated; reserving it here guarantees offset 0 stays allocated either
    // way. But only when it is **not** already allocated: `Metaslab::alloc`
    // hands out the lowest free unit, so when unit 0 is already claimed (the
    // B\u2192A-synced case \u2014 the pool's own space map has it) an unconditional
    // alloc would grab the *next* unit and double-charge one, drifting the
    // group counters against a re-import. When unit 0 is free it returns
    // exactly offset 0. Placed after the log-spacemap replay so it is the last
    // word on unit 0.
    if !group.is_allocated(0) {
        group.alloc(1 << ashift).ok_or(Error::NoSpaceLeft)?;
    }
    sb.set_c_space(Arc::new(group));
    Ok((sb, space_map_objs, metaslab_array, log_sm_objs))
}

/// P07AB debug: dump each space map's raw entry words (the exact delta log C
/// replays) and simulate C's `space_map_load_length(SM_FREE)` — start all-free,
/// ALLOC → remove (panic if not fully inside one free segment), FREE → add —
/// to find the overlapping ALLOC that wedges the kernel.
#[cfg(not(feature = "no_std"))]
fn dbg_dump_c_replay(
    entries: &[u64],
    fetched: &std::collections::BTreeMap<u64, (SpaceMapPhys, Vec<u8>)>,
    ashift: u64,
    ms_shift: u64,
) {
    let map_units: u64 = 1u64 << (ms_shift.saturating_sub(ashift));
    for (m, &obj) in entries.iter().enumerate() {
        if obj == 0 {
            continue;
        }
        let Some((phys, body)) = fetched.get(&obj) else {
            continue;
        };
        crate::p07ab!(
            "P07AB_RP ms={m} obj={obj} smp_length={} smp_alloc={} body_len={} map_units={map_units} (shift={ashift})",
            phys.smp_length, phys.smp_alloc, body.len()
        );
        let len = phys.smp_length as usize;
        let words: &[u8] = if body.len() >= len {
            &body[..len]
        } else {
            body.as_slice()
        };
        let mut hex = String::new();
        let mut wi = 0usize;
        while wi + 8 <= words.len() {
            let w = u64::from_le_bytes(words[wi..wi + 8].try_into().unwrap());
            hex.push_str(&format!("{w:#018x} "));
            wi += 8;
        }
        crate::p07ab!("P07AB_RP   raw words (ms={m}): {hex}");
        let dec = decode_entries(words);
        // Simulate C's replay over [0, map_units) in units.
        let mut free: Vec<(u64, u64)> = vec![(0, map_units)];
        let mut idx = 0usize;
        for (i, de) in dec.iter().enumerate() {
            let DecodedEntry::Data(e) = de else {
                continue;
            };
            if e.run == 0 {
                continue;
            }
            let s = e.offset;
            let en = e.offset.saturating_add(e.run);
            let typ = if e.typ == MapType::Alloc {
                "ALLOC"
            } else {
                "FREE"
            };
            crate::p07ab!(
                "P07AB_RP   [{i}] {typ} unit=[{s},{en}) bytes=[0x{:x},0x{:x}) vdev={}",
                s << ashift,
                en << ashift,
                e.vdev
            );
            if e.typ == MapType::Alloc {
                // Must be fully inside one free segment.
                let mut hit = false;
                for (fi, &(fs, fe)) in free.iter().enumerate() {
                    if fs <= s && en <= fe {
                        hit = true;
                        // split
                        let mut nf = Vec::with_capacity(free.len());
                        for (j, &(seg_s, seg_e)) in free.iter().enumerate() {
                            if j == fi {
                                if seg_s < s {
                                    nf.push((seg_s, s));
                                }
                                if en < seg_e {
                                    nf.push((en, seg_e));
                                }
                            } else {
                                nf.push((seg_s, seg_e));
                            }
                        }
                        free = nf;
                        idx = fi;
                        break;
                    }
                }
                if !hit {
                    crate::p07ab!(
                        "P07AB_RP   *** C PANIC at entry [{i}] ALLOC unit=[{s},{en}) bytes=[0x{:x},0x{:x}) — not fully inside any free segment (would be 'removing nonexistent segment')***",
                        s << ashift, en << ashift
                    );
                    crate::p07ab!("P07AB_RP   free segments now: {:?}", free);
                    break;
                }
                let _ = idx;
            } else {
                // FREE: add/merge [s,en)
                let mut nf: Vec<(u64, u64)> = Vec::new();
                let mut ns = s;
                let mut ne = en;
                for (fs, fe) in free.iter().copied() {
                    if fe <= ns || fs >= ne {
                        nf.push((fs, fe));
                        continue;
                    }
                    ns = ns.min(fs);
                    ne = ne.max(fe);
                }
                nf.push((ns, ne));
                nf.sort();
                let mut co: Vec<(u64, u64)> = Vec::new();
                for (a, b) in nf {
                    if let Some(last) = co.last_mut() {
                        if last.1 >= a {
                            last.1 = last.1.max(b);
                            continue;
                        }
                    }
                    co.push((a, b));
                }
                free = co;
            }
        }
    }
}

/// The valid C `metaslab_shift` range: `zfs_vdev_min_ms_shift` ..
/// `zfs_vdev_max_ms_shift` (16 .. 34 — see [`metaslab_shift_for`]).
const MS_SHIFT_MIN: u64 = 16;
const MS_SHIFT_MAX: u64 = 34;

/// The space-map unit shift (`vdev_ashift`) for a C pool. C writes `smp_alloc`
/// in **bytes** but the on-disk entries in units of `2^ashift` — exactly one
/// shift in `[9, 16]` satisfies `smp_alloc == alloc_units << ashift` for every
/// map with allocated space, so the on-disk data pins it. The label hint breaks
/// an all-free pool's ambiguity; C's default (`SPA_MINBLOCKSHIFT`) is the
/// fallback (the file/disk auto-ashift both default to it).
fn resolve_ashift(hint: Option<u64>, maps: &[&(SpaceMapPhys, Vec<u8>)]) -> u64 {
    const DEFAULT: u64 = ASHIFT_MIN;
    let hinted = hint.filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX));
    let mut matching: Vec<u64> = Vec::new();
    'candidate: for shift in ASHIFT_MIN..=ASHIFT_MAX {
        for (phys, body) in maps {
            if phys.smp_alloc == 0 {
                continue; // all-free: carries no unit-size information
            }
            let len = core::cmp::min(phys.smp_length as usize, body.len());
            if len % 8 != 0 {
                continue; // undecodable: skip this map's evidence
            }
            let alloc_units: u64 = decode_entries(&body[..len])
                .into_iter()
                .filter_map(|de| match de {
                    DecodedEntry::Data(e) if e.typ == MapType::Alloc => Some(e.run),
                    _ => None,
                })
                .sum();
            if alloc_units.checked_mul(1u64 << shift) != Some(phys.smp_alloc) {
                continue 'candidate;
            }
        }
        matching.push(shift);
    }
    match matching.len() {
        1 => matching[0],
        0 => hinted.unwrap_or(DEFAULT),
        _ => hinted
            .filter(|h| matching.contains(h))
            .unwrap_or(matching[0]),
    }
}

/// Reconstruct a pool from the OLD name-ZAP layout (the K2 MVP): full name →
/// dsobj, each dataset from its block 0 (the combined header).
fn open_old_layout(
    mut sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, DslDataset>, u64)> {
    let io = ZapIo::new(txg, arc, exec);
    // The name map (C `dp_names`): full name → dsobj.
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

    // Every dataset, from its block 0 (C `dsl_dataset_hold_obj`'s restore).
    let mut datasets = BTreeMap::new();
    let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
    for (dsname, dsobj) in entries {
        let block = mos.read(dsobj, 0, txg, arc, exec)?;
        datasets.insert(dsobj, DslDataset::from_block(dsobj, dsname, &block)?);
    }
    let _ = mos.close();

    let root_dsobj = datasets
        .values()
        .find(|d| d.name == name)
        .map(|d| d.dsobj)
        .ok_or(Error::PoolNotFound)?;
    Ok((datasets, root_dsobj))
}

/// Fold one C props-ZAP entry into [`DslProps`] (the C
/// `dsl_prop_get_ds_impl` ZAP layout): the local `<name>` record, the
/// received `<name>$recvd` record, the explicit-inherit marker
/// `<name>$inherit` (C stores a throwaway 0 value — `zap_update(…, 8, 1,
/// &dummy)`), the `$hasrecvd` sentinel, and the user properties (a C pool
/// may carry entries for properties the MVP registry does not know — C
/// gates on its own 81-property table, not this one).
fn c_props_zap_entry(props: &mut DslProps, name: &str, value: &[u8]) -> OxideResult<()> {
    if name == HAS_RECVD {
        props.set_hasrecvd();
        return Ok(());
    }
    if name.strip_suffix(INHERIT_SUFFIX).is_some() {
        props.insert_record(name, DslPropValue::Int(0), DslPropSource::Inherited);
        return Ok(());
    }
    if name.strip_suffix(IUV_SUFFIX).is_some() {
        // C `dsl_prop_set_iuv`'s fallback slot (old-ZFS compatibility): the
        // base entry carries the readable value (for C's two specials,
        // the default — the MVP's `Str` model has no index table to decode
        // the parked value, a documented divergence). Skip the phantom
        // record so it does not pollute the map.
        return Ok(());
    }
    let (base, source) = match name.strip_suffix(RECVD_SUFFIX) {
        Some(base) => (base, DslPropSource::Received),
        None => (name, DslPropSource::Local),
    };
    let value = c_props_zap_value(base, value)?;
    props.insert_record(name, value, source);
    Ok(())
}

/// A C props-ZAP value for property `base`: a registry integer property
/// keeps its 8-byte little-endian value, and so does an unknown 8-byte
/// value (C's index-type properties outside the MVP registry are stored as
/// 8-byte integers); everything else is the raw byte string, with C's
/// NUL terminator (C's string `zap_update` is `intsz=1, numints=strlen+1`)\
/// stripped — it is not part of the value (C reads it as a C string).
fn c_props_zap_value(base: &str, value: &[u8]) -> OxideResult<DslPropValue> {
    let is_int = match prop_desc(base) {
        Some(d) if d.kind == DslPropKind::Int => true,
        None => value.len() == 8,
        _ => false,
    };
    if is_int {
        let b: [u8; 8] = value.try_into().map_err(|_| Error::Corrupt)?;
        return Ok(DslPropValue::Int(u64::from_le_bytes(b)));
    }
    let s = String::from_utf8(value.to_vec()).map_err(|_| Error::Corrupt)?;
    // C's NUL terminator is not part of the value (C reads it as a C string);
    // our own writes carry it too (the same `intsz=1, numints=strlen+1` shape).
    let trimmed = s.strip_suffix('\0').unwrap_or(s.as_str());
    Ok(DslPropValue::Str(trimmed.to_string()))
}

/// Load a dataset's C props ZAP into [`DslProps`] (the C
/// `dsl_dataset_hold_obj` property restore: the head's
/// `dd->dd_props_zapobj`, a snapshot's `ds->ds_props_obj`). A `0` object
/// id is an empty map (C: no props ZAP → every property at its default).
fn load_dataset_props_zap(
    sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    zapobj: u64,
) -> OxideResult<(DmuSuperblock, DslProps)> {
    let mut props = DslProps::new();
    if zapobj == 0 {
        return Ok((sb, props));
    }
    let io = ZapIo::new(txg, arc, exec);
    let mut zap = Zap::open(sb, MOS_OBJSET_ID, zapobj, &io)?;
    let mut cursor = zap.cursor_init(&io)?;
    while let Some(attr) = cursor.next() {
        let name = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
        c_props_zap_entry(&mut props, name, &attr.value_bytes)?;
    }
    let sb = zap.close();
    Ok((sb, props))
}

/// Reconstruct a pool from the NEW C-importable dir-tree layout (K2a Step 2):
/// the root dataset (from the root dir's head), the `$ORIGIN` head + origin
/// snap (from the root's `prev_snap` chain), and every user dataset (walked
/// from the root dir's child map, names `{pool}/{...}`).
fn open_new_layout(
    mut sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, DslDataset>, u64)> {
    let io = ZapIo::new(txg, arc, exec);

    // The pool dir (MOS object 1): `root_dataset` → the root dir.
    let root_dir = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let rd = zap.lookup(b"root_dataset", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_dataset lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        rd
    };

    // The root dataset (one open→read→close pass over the MOS — the C
    // `dsl_dataset_hold_obj` restore, here over the dnode bonuses).
    let mut datasets = BTreeMap::new();
    let (root_ds, root_dir_phys, root_ds_phys, root_childmap) = {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let root_dir_phys = read_dir_bonus(&mut mos, root_dir, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_dir_bonus(root_dir={root_dir}) failed: {e:?}");
            e
        })?;
        let root_ds = root_dir_phys.dd_head_dataset_obj;
        let root_childmap = root_dir_phys.dd_child_dir_zapobj;
        let root_ds_phys = read_ds_bonus(&mut mos, root_ds, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_ds_bonus(root_ds={root_ds}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (root_ds, root_dir_phys, root_ds_phys, root_childmap)
    };
    {
        // The root dataset (name = the pool name). Its props come from the
        // dir's props ZAP (C `dsl_prop_get_ds` for a head dataset — the
        // pool's zpool properties live in the same ZAP, C
        // `dsl_pool_get_prop` → `dp_root_dir`'s props).
        let props_zapobj = root_dir_phys.dd_props_zapobj;
        let mut root = DslDataset::new(root_ds, name.to_string(), 0, txg, root_ds_phys.ds_guid);
        root.ds = root_ds_phys;
        root.dd = root_dir_phys;
        let (loaded_sb, props) =
            load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
                crate::p07ab!("P07AB_OINL load props (root) failed: {e:?}");
                e
            })?;
        root.props = props;
        datasets.insert(root_ds, root);
        sb = loaded_sb;
    }

    // The `$ORIGIN` head + origin snap. C (dsl_pool.c:288): the pool's
    // `$ORIGIN` dir is a child of the pool dir (keyed `$ORIGIN` in the
    // root's `dd_child_dir_zapobj`); the `$ORIGIN` head is that dir's
    // `dd_head_dataset_obj`, and the head's `ds_prev_snap_obj` is the origin
    // snap (C `dp_origin_snap`). Deriving these from the root's *own*
    // snapshot chain (the old way) is wrong: the root's first snapshot is a
    // real user snapshot, and where a pool's origin dsobj equals its root's
    // the lookup collides (the `$ORIGIN` head insert overwrites the root,
    // dropping it from the map). Reading the `$ORIGIN` dir is C-faithful.
    let origin_dir = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, root_childmap, &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_childmap open failed: {e:?}");
            e
        })?;
        let d = zap.lookup(b"$ORIGIN", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL $ORIGIN lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        d
    };
    {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let origin_dir_phys = read_dir_bonus(&mut mos, origin_dir, arc, txg, exec)?;
        let origin_head = origin_dir_phys.dd_head_dataset_obj;
        let origin_head_phys = read_ds_bonus(&mut mos, origin_head, arc, txg, exec)?;
        let origin_snap = origin_head_phys.ds_prev_snap_obj;
        let origin_snap_phys = read_ds_bonus(&mut mos, origin_snap, arc, txg, exec)?;
        sb = mos.close();
        // The `$ORIGIN` head + origin snap (the two specials sharing the
        // `$ORIGIN` dir; pool-prefix-free names, C `dp_map` convention).
        // Their props: the head's from the `$ORIGIN` dir's props ZAP, the
        // snap's from its `ds_props_obj` (C: snapshot props live in the
        // dataset record, not the dir's).
        let (loaded_sb, head_props) =
            load_dataset_props_zap(sb, arc, exec, txg, origin_dir_phys.dd_props_zapobj)?;
        let (loaded_sb, snap_props) =
            load_dataset_props_zap(loaded_sb, arc, exec, txg, origin_snap_phys.ds_props_obj)?;
        sb = loaded_sb;
        let mut head = DslDataset::new(
            origin_head,
            "$ORIGIN".to_string(),
            0,
            txg,
            origin_head_phys.ds_guid,
        );
        head.ds = origin_head_phys;
        head.dd = origin_dir_phys;
        head.props = head_props;
        datasets.insert(origin_head, head);
        let mut snap = DslDataset::new(
            origin_snap,
            "$ORIGIN@$ORIGIN".to_string(),
            0,
            txg,
            origin_snap_phys.ds_guid,
        );
        snap.ds = origin_snap_phys;
        snap.dd = origin_dir_phys;
        snap.props = snap_props;
        datasets.insert(origin_snap, snap);
    }

    // The root head's user snapshots (C `zfs list -t all` lists them right
    // after the head): a snapshot has no dir-tree entry (it is not in
    // `dd_child_dir_zapobj`), only the head's `ds_snapnames_zapobj` names it.
    sb = materialize_snaps(sb, root_ds, &name, &mut datasets, arc, exec, txg)?;

    // Walk the root dir's child map for the user datasets (the `$MOS` /
    // `$ORIGIN` / `$FREE` specials are skipped — the head/snap are above).
    let children = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, root_childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        if seg == b"$MOS" || seg == b"$ORIGIN" || seg == b"$FREE" {
            continue;
        }
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        sb = walk_new_dir(
            sb,
            child_dir,
            &format!("{name}/{seg}"),
            &mut datasets,
            arc,
            exec,
            txg,
        )
        .map_err(|e| {
            crate::p07ab!("P07AB_OINL walk_new_dir({seg:?}, dir={child_dir}) failed: {e:?}");
            e
        })?;
    }

    Ok((datasets, root_ds))
}

/// Walk one dir's head dataset + its child map (the NEW-layout open),
/// naming the dataset `{full_name}` and recursing over every child as
/// `{full_name}/{segment}`.
fn walk_new_dir(
    mut sb: DmuSuperblock,
    dir_obj: u64,
    full_name: &str,
    datasets: &mut BTreeMap<u64, DslDataset>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<DmuSuperblock> {
    let io = ZapIo::new(txg, arc, exec);
    // The dir's head (dataset) + both records + the child map (one
    // open→read→close pass over the MOS).
    let (head, ds_phys, dir_phys, childmap) = {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let dir_phys = read_dir_bonus(&mut mos, dir_obj, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_dir_bonus(dir={dir_obj}, {full_name}) failed: {e:?}");
            e
        })?;
        let head = dir_phys.dd_head_dataset_obj;
        let childmap = dir_phys.dd_child_dir_zapobj;
        let ds_phys = read_ds_bonus(&mut mos, head, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_ds_bonus(head={head}, {full_name}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (head, ds_phys, dir_phys, childmap)
    };
    let props_zapobj = dir_phys.dd_props_zapobj;
    let mut ds = DslDataset::new(head, full_name.to_string(), 0, txg, ds_phys.ds_guid);
    ds.ds = ds_phys;
    ds.dd = dir_phys;
    // The head's props (C `dsl_dataset_hold_obj` loading the props ZAP —
    // the `mountpoint` / `refquota` / `refreservation` records a C pool
    // carries; the empty-ZAP case stays at every default).
    let (loaded_sb, props) =
        load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
            crate::p07ab!("P07AB_WND load props ({full_name}) failed: {e:?}");
            e
        })?;
    sb = loaded_sb;
    ds.props = props;
    datasets.insert(head, ds);

    // The head's snapshots (C `dsl_dataset_snapmap`): named in the head's
    // `ds_snapnames_zapobj`, listed by C `zfs list -t all` right after the
    // head (a snapshot has no dir-tree entry of its own).
    sb = materialize_snaps(sb, head, full_name, datasets, arc, exec, txg)?;

    // Recurse into the child map (every child is a user dataset here).
    let children = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        sb = walk_new_dir(
            sb,
            child_dir,
            &format!("{full_name}/{seg}"),
            datasets,
            arc,
            exec,
            txg,
        )?;
    }
    Ok(sb)
}

/// Materialize one head's snapshots (C `dsl_dataset_snapmap`): read the
/// head's `ds_snapnames_zapobj` ZAP (`tag → snapshot dsobj`), read each
/// snapshot's ds + dir bonus records, and insert the map entry as
/// `{head_name}@{tag}` (the `DslPool::snapshot` convention). The head's
/// `snapnames` (`dsl_dataset_snap_lookup`) is filled from the same ZAP.
fn materialize_snaps(
    mut sb: DmuSuperblock,
    head_dsobj: u64,
    head_name: &str,
    datasets: &mut BTreeMap<u64, DslDataset>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<DmuSuperblock> {
    let snapmap_obj = datasets
        .get(&head_dsobj)
        .map(|d| d.ds.ds_snapnames_zapobj)
        .unwrap_or(0);
    if snapmap_obj == 0 {
        return Ok(sb);
    }
    let io = ZapIo::new(txg, arc, exec);
    let snaps = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, snapmap_obj, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    if snaps.is_empty() {
        return Ok(sb);
    }
    let mut new_snaps: Vec<(String, u64, DslDataset)> = Vec::new();
    {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        for (tag, snap_obj) in snaps {
            let tag = core::str::from_utf8(&tag).map_err(|_| Error::Corrupt)?;
            let snap_phys = read_ds_bonus(&mut mos, snap_obj, arc, txg, exec).map_err(|e| {
                crate::p07ab!(
                    "P07AB_MATSNAPS read_ds_bonus(snap={snap_obj}, {head_name}@{tag}) failed: {e:?}"
                );
                e
            })?;
            let snap_dir =
                read_dir_bonus(&mut mos, snap_phys.ds_dir_obj, arc, txg, exec).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_MATSNAPS read_dir_bonus(dir={:?}, {head_name}@{tag}) failed: {e:?}",
                        snap_phys.ds_dir_obj
                    );
                    e
                })?;
            let mut snap = DslDataset::new(
                snap_obj,
                format!("{head_name}@{tag}"),
                0,
                txg,
                snap_phys.ds_guid,
            );
            snap.ds = snap_phys;
            snap.dd = snap_dir;
            new_snaps.push((tag.to_string(), snap_obj, snap));
        }
        sb = mos.close();
    }
    if let Some(head) = datasets.get_mut(&head_dsobj) {
        for (tag, snap_obj, _) in &new_snaps {
            head.snapnames.insert(tag.clone(), *snap_obj);
        }
    }
    for (_tag, snap_obj, mut snap) in new_snaps {
        // The snap's own props (C: snapshots carry theirs in `ds_props_obj`,
        // not the head's dir props ZAP).
        let (loaded_sb, props) = load_dataset_props_zap(sb, arc, exec, txg, snap.ds.ds_props_obj)
            .map_err(|e| {
            crate::p07ab!("P07AB_MATSNAPS load props ({head_name}) failed: {e:?}");
            e
        })?;
        sb = loaded_sb;
        snap.props = props;
        datasets.insert(snap_obj, snap);
    }
    Ok(sb)
}

/// Read a dir's `dsl_dir_phys_t` bonus (the 256-byte record) from the MOS.
fn read_dir_bonus(
    mos: &mut Objset,
    dir_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<DslDirPhys> {
    let bonus = match mos.bonus(dir_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DIR_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(DslDirPhys::from_bytes(&bonus))
}

/// Read a dataset's `dsl_dataset_phys_t` bonus (the 320-byte record) from the MOS.
fn read_ds_bonus(
    mos: &mut Objset,
    ds_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<DslDatasetPhys> {
    let bonus = match mos.bonus(ds_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DATASET_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(DslDatasetPhys::from_bytes(&bonus))
}

// ─────────────────────────────────────────────────────────────────
// Tests (the PLAN §6 green gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::ZioChecksum;
    use crate::compress::{lz4_decompress, ZioCompress, LZ4_MIN_ALLOC};
    use crate::dsl::abi::{DD_USED_CHILD_RSRV, DD_USED_REFRSRV};
    use crate::dsl::dataset::DSL_DATASET_SPACE;
    use crate::dsl::userhold::{
        user_get_holds, user_hold, user_hold_many, user_release, user_release_many,
        validate_hold_tag,
    };
    use crate::io::blkptr::Dva;
    use crate::io::zio::MockExecutor;
    use crate::zil::{Itx, Replay};
    use oxidefs_kernel::sync::{Arc, Mutex};

    const VDEV: u64 = 8 << 20; // 8 MiB
    const ASHIFT: u64 = 12; // 4 KiB sectors (the mock device's ashift)
    const TXG: Txg = Txg::from_u64(1);
    /// The txg a dataset created **after** the pool (the origin) is stamped:
    /// C always creates a pool's datasets at a txg strictly after its
    /// `$ORIGIN` (pool create is txg 1; the first `zfs create` is a later
    /// txg), so the dataset's own data is born **after** its
    /// `ds_prev_snap_txg` and the destroy birth-gate (B2, 99.08 P1.2) frees it
    /// rather than keeping it as "shared". Tests that create + destroy a
    /// dataset must straddle this boundary (data at `TXG2`, origin at `TXG`).
    const TXG2: Txg = Txg::from_u64(2);
    const NOW: u64 = 1_700_000_000; // fixed epoch seconds (deterministic test input)
    /// The D1/D2 layout for the 2-leaf test pool (a single-disk `Disk`/`File`
    /// pair under one top), matching the leaf count `create_with_config` gets.
    fn test_zaps() -> VdevZapLayout {
        VdevZapLayout::new(2)
    }

    #[test]
    fn create_with_config_lays_down_the_c_object_graph() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");

        // All 29 objects of the graph exist (pool dir, 4 dirs + childmaps +
        // props, free bpobj + sync_bplist bpobj, 3 datasets + snapmaps +
        // deadlists + the 2 deadlist seed bpobjs, config, 3 feature tables).
        assert_eq!(pool.root_dsobj, 15);
        assert_eq!(pool.datasets.len(), 3);

        // The root dataset's dir is the root dir (obj 2) and the root is a
        // clone of the `$ORIGIN` origin snap (obj 19) — the C
        // `dsl_dataset.c:774` invariant chain: root.prev = snap 19,
        // head.prev = snap 19, snap.children = 2.
        let root = &pool.datasets[&15];
        assert_eq!(root.ds.ds_dir_obj, 2);
        assert_eq!(root.ds.ds_prev_snap_obj, 19);
        assert_eq!(root.ds.ds_flags, DS_FLAG_UNIQUE_ACCURATE);
        assert_ne!(root.ds.ds_guid, 0);
        assert_eq!(pool.datasets[&18].ds.ds_prev_snap_obj, 19);
        assert_eq!(pool.datasets[&19].ds.ds_num_children, 2);
        assert_eq!(pool.datasets[&19].ds.ds_next_snap_obj, 18);
    }

    // -- L4 parity pins: the D1 (pool-dir extras) / D2 (per-vdev ZAPs) --
    // on-disk shape, asserted object-by-object from a fresh create (99.01 /
    // 99.02; the L1 diff's DELTAs these close).

    /// A fresh 2-leaf test pool (the D1/D2 layout under [`test_zaps`]) — the
    /// shared fixture for the D1/D2 L4 pins below.
    fn create_tank() -> DslPool {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config")
    }

    // -- L4 parity pins: the O4 D2 (ds_creation_time) / D3 (fsid ≠ guid) --

    /// The O4 D2 pin (C `dsl_dataset.c:1208`): a child's `ds_creation_time`
    /// is the pool's wall clock at create (C `gethrestime_sec()`, epoch
    /// seconds — seeded here by `create_with_config`'s `now`) and is **not**
    /// 0. Pinned byte-for-byte at the C offset (the 7th field, offset 48)
    /// as well as through the decoded record, in both the on-disk 320-byte
    /// `dsl_dataset_phys_t` bonus and the in-memory `dp_map` record.
    #[test]
    fn parity_o4_d2_child_creation_time_is_the_pool_clock() {
        let mut pool = create_tank();
        pool.create_dataset("data", TXG).expect("create the child");
        let child = pool.dataset_by_name("tank/data").expect("tank/data");

        // The in-memory record (C `dp_map`).
        assert_eq!(
            child.ds.ds_creation_time, NOW,
            "the in-memory ds_creation_time"
        );

        // The on-disk bonus, byte-for-byte at the C offsets (the 320-byte
        // shape is pinned by the L1 layout diff; `ds_creation_txg` at 56).
        let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        let bonus = mos
            .bonus(child.dsobj, &pool.arc, TXG, &pool.exec)
            .expect("the bonus");
        assert_eq!(bonus.len(), DSL_DATASET_PHYS_SIZE, "the 320-byte record");
        let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
        assert_eq!(le(48), NOW, "ds_creation_time at offset 48");
        assert_eq!(le(56), TXG.to_u64(), "ds_creation_txg at offset 56");

        // And through the decoded record (the same layout, named fields).
        let phys = DslDatasetPhys::from_bytes(&bonus);
        assert_eq!(phys.ds_creation_time, NOW, "the decoded ds_creation_time");
    }

    /// The O4 D3 pin (C `dsl_dataset.c:1202-1204`): `ds_fsid_guid` (the
    /// mutable 56-bit `unique_create()` id) and `ds_guid` (the immutable
    /// 64-bit guid) are **independent** — the fsid never equals the guid and
    /// always fits the `UNIQUE_MASK` 56-bit space — pinned at the C offsets
    /// (104 / 112) in both the bonus and the in-memory record.
    #[test]
    fn parity_o4_d3_fsid_guid_independent_from_guid() {
        let mut pool = create_tank();
        pool.create_dataset("data", TXG).expect("create the child");
        let child = pool.dataset_by_name("tank/data").expect("tank/data");

        // The in-memory record: distinct, 56-bit, guid set.
        assert_ne!(child.ds.ds_fsid_guid, child.ds.ds_guid, "fsid != guid");
        assert!(
            child.ds.ds_fsid_guid <= UNIQUE_MASK,
            "fsid fits the 56-bit unique space"
        );
        assert_ne!(child.ds.ds_guid, 0, "the guid is set");

        // The on-disk bonus, byte-for-byte at the C offsets (fsid 104 / guid
        // 112) — the two values are distinct on disk, not just in memory.
        let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        let bonus = mos
            .bonus(child.dsobj, &pool.arc, TXG, &pool.exec)
            .expect("the bonus");
        let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
        assert_ne!(le(104), le(112), "the bonus fsid (104) != guid (112)");
        assert!(le(104) <= UNIQUE_MASK, "the bonus fsid fits 56 bits");
        let phys = DslDatasetPhys::from_bytes(&bonus);
        assert_ne!(phys.ds_fsid_guid, phys.ds_guid, "the decoded fsid != guid");
    }

    /// The O4 D2/D3 pins for the `snapshot_new` path (C dsl_dataset.c:1767/
    /// 1774): a snapshot's `ds_creation_time` and independent
    /// `ds_fsid_guid` / `ds_guid` carry the same shape as a head's.
    #[test]
    fn parity_o4_d2_d3_snapshot_carries_the_same_shape() {
        let mut pool = create_tank();
        pool.create_dataset("data", TXG).expect("create the child");
        pool.snapshot("data", "snap", TXG)
            .expect("snapshot the head");
        let snap = pool
            .dataset_by_name("tank/data@snap")
            .expect("tank/data@snap");

        assert_eq!(
            snap.ds.ds_creation_time, NOW,
            "the snapshot's ds_creation_time"
        );
        assert_ne!(snap.ds.ds_fsid_guid, snap.ds.ds_guid, "fsid != guid");
        assert!(
            snap.ds.ds_fsid_guid <= UNIQUE_MASK,
            "fsid fits the 56-bit unique space"
        );
    }

    /// The D1 `history` object (C `spa_history_create_obj`,
    /// `spa_history.c`): type 29 data / type 30 bonus / the 128 KiB
    /// `SPA_OLD_MAXBLOCKSIZE` block, the 40-byte `spa_history_phys_t`
    /// bonus, and the single create record at block 0 (`LE64(reclen)` +
    /// the native-packed nvlist — C `spa_history_log_sync`).
    #[test]
    fn parity_o1_d1_history_object_shape_and_record() {
        let pool = create_tank();
        let zaps = test_zaps();
        let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");

        // The dnode shape (the L1 type histogram pins this): data type 29
        // (`DMU_OT_SPA_HISTORY`), bonus type 30 (`DMU_OT_SPA_HISTORY_`
        // `OFFSETS`), the 128 KiB block floor.
        assert_eq!(
            mos.object_type(zaps.history),
            Some(ot::SPA_HISTORY),
            "the history object's data type"
        );
        assert_eq!(
            mos.object_bonus_type(zaps.history),
            Some(ot::SPA_HISTORY_OFFSETS),
            "the history object's bonus type"
        );
        assert_eq!(
            mos.object_blocksize(zaps.history),
            Some(OLD_MAXBLOCKSIZE),
            "the history object's block size (SPA_OLD_MAXBLOCKSIZE)"
        );

        // The bonus (C `spa_history_phys_t`, `spa_impl.h:77` — the field
        // order): `sh_pool_create_len = sh_bof = sh_eof = 8 + reclen` (the
        // create record's span, C `spa_history_log_sync` sets all three
        // equal on the first write), `sh_phys_max_off` at the 128 KiB
        // floor, `sh_records_lost = 0`.
        let bonus = mos
            .bonus(zaps.history, &pool.arc, TXG, &pool.exec)
            .expect("the bonus");
        assert_eq!(bonus.len(), 40, "the 40-byte spa_history_phys_t bonus");
        let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
        let (create_len, max_off, bof, eof, lost) = (le(0), le(8), le(16), le(24), le(32));
        assert_eq!(max_off, OLD_MAXBLOCKSIZE, "sh_phys_max_off");
        assert_eq!(lost, 0, "sh_records_lost");

        // Block 0: the single create record — the `LE64(reclen)` prefix,
        // then the record — within the span the bonus names.
        let block0 = mos
            .read(zaps.history, 0, TXG, &pool.arc, &pool.exec)
            .expect("block 0");
        assert_eq!(
            block0.len(),
            OLD_MAXBLOCKSIZE as usize,
            "a full 128 KiB block"
        );
        let reclen = u64::from_le_bytes(block0[..8].try_into().expect("8 bytes")) as usize;
        assert_eq!(
            create_len,
            8 + reclen as u64,
            "sh_pool_create_len = 8 + reclen"
        );
        assert_eq!(bof, create_len, "sh_bof = the create span");
        assert_eq!(eof, create_len, "sh_eof = the create span");

        // The record unpacks to **exactly** the five create keys (C
        // `ZPOOL_HIST_*`, `zfs.h:1744`): `internal_name = "create"`, the
        // `history internal str`, and the txg / time / hostname triple.
        let hist = Nvlist::unpack(&block0[8..8 + reclen]).expect("the record unpacks");
        assert_eq!(hist.len(), 5, "exactly the five create-record keys");
        assert_eq!(hist.get_string("internal_name"), Some("create"));
        let expected = format!(
            "pool version 5000; software version zfs-2.4.4; uts {}",
            system_hostname()
        );
        assert_eq!(
            hist.get_string("history internal str"),
            Some(expected.as_str())
        );
        assert_eq!(hist.get_u64("history txg"), Some(TXG.to_u64()));
        assert_eq!(hist.get_u64("history time"), Some(NOW));
        assert_eq!(
            hist.get_string("history hostname"),
            Some(system_hostname().as_str())
        );
    }

    /// The D1 pool-dir (obj 1) multi-byte entries — the `history` /
    /// `vdev_zap_map` / `log_spacemap_zap` pointers, the 32-byte
    /// `org.illumos:checksum_salt`, and the three crrd `txg_log_time`
    /// tables — plus the map / log-spacemap dnode shape (type 196).
    #[test]
    fn parity_o1_d1_pool_dir_salt_and_crrd() {
        let pool = create_tank();
        let zaps = test_zaps();

        // The pool-dir object pointers (C `zap_add` u64 entries) — the
        // `vdev_zap_map` is the import gate the config's
        // `has_per_vdev_zaps` sentinel couples to.
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap =
            Zap::open(pool.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        assert_eq!(
            zap.lookup(b"history", &io).expect("the history entry"),
            zaps.history,
            "the pool dir's `history` entry"
        );
        assert_eq!(
            zap.lookup(b"com.delphix:vdev_zap_map", &io)
                .expect("the map entry"),
            zaps.vdev_zap_map,
            "the pool dir's `com.delphix:vdev_zap_map` entry"
        );
        assert_eq!(
            zap.lookup(b"com.delphix:log_spacemap_zap", &io)
                .expect("the log_sm entry"),
            zaps.log_spacemap_zap,
            "the pool dir's `com.delphix:log_spacemap_zap` entry"
        );

        // The multi-byte entries (the ones that drive the micro→fat
        // upgrade): read back through the cursor's full `value_bytes`.
        let mut cursor = zap.cursor_init(&io).expect("the cursor");
        let mut entries = alloc::collections::BTreeMap::new();
        while let Some(attr) = cursor.next() {
            entries.insert(attr.name.clone(), attr.value_bytes.clone());
        }
        let want_salt = checksum_salt("tank").to_vec();
        let want_flat = txg_log_time_table(NOW, TXG.to_u64(), false);
        let want_months = txg_log_time_table(NOW, TXG.to_u64(), true);
        assert_eq!(
            entries.get(b"org.illumos:checksum_salt" as &[u8]),
            Some(&want_salt),
            "the 32-byte org.illumos:checksum_salt"
        );
        assert_eq!(
            entries.get(b"com.klarasystems:txg_log_time:minutes" as &[u8]),
            Some(&want_flat),
            "the crrd minutes table (all-zero for a fresh pool)"
        );
        assert_eq!(
            entries.get(b"com.klarasystems:txg_log_time:days" as &[u8]),
            Some(&want_flat),
            "the crrd days table (all-zero for a fresh pool)"
        );
        assert_eq!(
            entries.get(b"com.klarasystems:txg_log_time:months" as &[u8]),
            Some(&want_months),
            "the crrd months table (the single create entry)"
        );
        drop(zap);

        // The map and the log-spacemap ZAP's dnode shape (C
        // `vdev_create_link_zap`: `DMU_OTN_ZAP_METADATA`, the objset's 4 KiB
        // default block).
        let mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        for obj in [zaps.vdev_zap_map, zaps.log_spacemap_zap] {
            assert_eq!(
                mos.object_type(obj),
                Some(ot::ZAP_METADATA),
                "ZAP {obj}: type 196"
            );
            assert_eq!(
                mos.object_blocksize(obj),
                Some(MOS_BLOCKSIZE),
                "ZAP {obj}: 4 KiB blocks"
            );
        }
    }

    /// The D2 per-vdev ZAPs: the six type-196 ZAPs + the type-195
    /// `ms_unflushed` object (their dnode shapes), the top ZAP's single
    /// `ms_unflushed` pointer, the root / leaf ZAPs' emptiness, and the
    /// `vdev_zap_map`'s `{hex(z): z}` contents (count = 2 + nleaf).
    #[test]
    fn parity_o1_d2_per_vdev_zaps() {
        let pool = create_tank();
        let zaps = test_zaps();

        // The dnode shapes (the L1 type histogram pins these): the six vdev
        // ZAPs (C `vdev_construct_zaps` / `vdev_create_link_zap`:
        // `DMU_OTN_ZAP_METADATA`, the objset's 4 KiB default block) and the
        // `ms_unflushed` object (C `metaslab_update_ondisk_flush_data`:
        // `DMU_OTN_UINT64_METADATA`, the 128 KiB `SPA_OLD_MAXBLOCKSIZE`
        // block).
        let mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        for obj in [zaps.root_zap, zaps.top_zap]
            .into_iter()
            .chain(zaps.leaf_zaps.iter().copied())
        {
            assert_eq!(
                mos.object_type(obj),
                Some(ot::ZAP_METADATA),
                "ZAP {obj}: type 196"
            );
            assert_eq!(
                mos.object_blocksize(obj),
                Some(MOS_BLOCKSIZE),
                "ZAP {obj}: 4 KiB blocks"
            );
        }
        assert_eq!(
            mos.object_type(zaps.ms_unflushed),
            Some(ot::UINT64_METADATA),
            "ms_unflushed: type 195"
        );
        assert_eq!(
            mos.object_blocksize(zaps.ms_unflushed),
            Some(OLD_MAXBLOCKSIZE),
            "ms_unflushed: the 128 KiB block"
        );

        // The top ZAP carries exactly the `ms_unflushed` object pointer (C
        // `zap_add(vd->vdev_top_zap, VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS,`
        // `sizeof (uint64_t), 1, &object)`); the root and leaf ZAPs stay
        // empty (C `vdev_create_link_zap` creates them bare — no bias, no
        // other entries on a fresh pool).
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap =
            Zap::open(pool.sb.clone(), MOS_OBJSET_ID, zaps.top_zap, &io).expect("the top ZAP");
        let mut cursor = zap.cursor_init(&io).expect("the cursor");
        let mut top_entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            top_entries.push((attr.name, attr.value));
        }
        assert_eq!(
            top_entries.len(),
            1,
            "the top ZAP carries exactly the ms_unflushed pointer"
        );
        assert_eq!(
            top_entries[0].0,
            b"com.delphix:ms_unflushed_phys_txgs".to_vec(),
            "the top ZAP's key"
        );
        assert_eq!(
            top_entries[0].1, zaps.ms_unflushed,
            "the top ZAP's ms_unflushed entry"
        );
        drop(zap);
        for obj in core::iter::once(zaps.root_zap).chain(zaps.leaf_zaps.iter().copied()) {
            let mut zap = Zap::open(pool.sb.clone(), MOS_OBJSET_ID, obj, &io).expect("the ZAP");
            let mut cursor = zap.cursor_init(&io).expect("the cursor");
            assert!(
                cursor.next().is_none(),
                "ZAP {obj} is empty (C vdev_create_link_zap creates it bare)"
            );
        }

        // The `vdev_zap_map` contents (C `vdev_create_link_zap` →
        // `zap_add_int`: `{zapobj: zapobj}`, the key as the 8-byte hex
        // string C's `snprintf(name, "%llx", zapobj)` + `zap_add(..., 8,`
        // `...)` produces) — exactly the root + top + one-per-leaf set (count
        // = 2 + nleaf).
        let mut zap = Zap::open(pool.sb.clone(), MOS_OBJSET_ID, zaps.vdev_zap_map, &io)
            .expect("the vdev_zap_map");
        let mut cursor = zap.cursor_init(&io).expect("the cursor");
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        let mut want: Vec<(Vec<u8>, u64)> = [zaps.root_zap, zaps.top_zap]
            .into_iter()
            .chain(zaps.leaf_zaps.iter().copied())
            .map(|z| (alloc::format!("{:x}", z).into_bytes(), z))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        want.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            entries, want,
            "the vdev_zap_map is {{hex(z): z}} for the root/top/leaf ZAPs (count = 2 + nleaf)"
        );
    }

    /// The D2 config sentinel: the MOS config object (obj 23) carries the
    /// `com.delphix:has_per_vdev_zaps` sentinel and the per-vdev `vdev_zap_*`
    /// keys naming the [`VdevZapLayout`] objects — the import gate a C
    /// `zpool import` reads (the sentinel without the `vdev_zap_map` object
    /// is a C `VERIFY` panic, the map without the sentinel destroys the
    /// pool — so both land in this one create).
    #[test]
    fn parity_o1_d2_config_sentinel_and_per_vdev_keys() {
        use crate::vdev::label::{vdev_mos_config_generate, POOL_STATE_ACTIVE};
        use crate::vdev::Vdev;
        use core::num::NonZeroU64;

        // The vdev table the pin pool models (root → top → 2 leaves — the
        // shape [`test_zaps`] = `VdevZapLayout::new(2)` assumes), and the
        // MOS config generated from it exactly as `Spa::create_impl` does:
        // the `vd == rvd` flavor, the sentinel stamped from the same
        // layout.
        let mut root = Vdev::new_root().expect("root");
        root.guid = 1000;
        root.children = alloc::vec![NonZeroU64::new(2).expect("id 2")];
        let mut mirror = Vdev::new_mirror().expect("mirror");
        mirror.guid = 2000;
        mirror.top = Some(NonZeroU64::new(2).expect("id 2"));
        mirror.parent = Some(NonZeroU64::new(1).expect("id 1"));
        mirror.set_ashift(12);
        mirror.children = alloc::vec![
            NonZeroU64::new(3).expect("id 3"),
            NonZeroU64::new(4).expect("id 4"),
        ];
        let mut disk0 = Vdev::new_disk("/dev/d0", 3000).expect("disk 0");
        disk0.top = Some(NonZeroU64::new(2).expect("id 2"));
        disk0.parent = Some(NonZeroU64::new(2).expect("id 2"));
        disk0.set_ashift(12);
        let mut disk1 = Vdev::new_disk("/dev/d1", 4000).expect("disk 1");
        disk1.top = Some(NonZeroU64::new(2).expect("id 2"));
        disk1.parent = Some(NonZeroU64::new(2).expect("id 2"));
        disk1.set_ashift(12);
        let vdevs = alloc::vec![root, mirror, disk0, disk1];
        let zaps = test_zaps();
        let config = vdev_mos_config_generate(
            &vdevs,
            "tank",
            1000,
            TXG.to_u64(),
            POOL_STATE_ACTIVE,
            TXG.to_u64(),
            None,
            &zaps,
        );
        let config_bytes = config.pack_xdr();

        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let pool = DslPool::create_with_config(
            "tank",
            &config_bytes,
            VDEV,
            ASHIFT,
            None,
            &zaps,
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");

        let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");

        // The config object's dnode shape (C `spa_sync_nvlist`: type 3
        // `DMU_OT_PACKED_NVLIST`, the 8-byte `DMU_OT_PACKED_NVLIST_SIZE`
        // bonus = the packed size, 16 KiB `SPA_CONFIG_BLOCKSIZE` blocks).
        assert_eq!(
            mos.object_type(MOS_CONFIG_OBJ),
            Some(ot::PACKED_NVLIST),
            "the config object's data type"
        );
        assert_eq!(
            mos.object_blocksize(MOS_CONFIG_OBJ),
            Some(SPA_CONFIG_BLOCKSIZE),
            "the config object's block size"
        );
        let bonus = mos
            .bonus(MOS_CONFIG_OBJ, &pool.arc, TXG, &pool.exec)
            .expect("the bonus");
        assert_eq!(bonus.len(), 8, "the 8-byte packed-size bonus");
        let nvsize = u64::from_le_bytes(bonus.try_into().expect("8 bytes")) as usize;
        assert_eq!(
            nvsize,
            config_bytes.len(),
            "the bonus names the packed size"
        );

        // Block 0 is the XDR-packed nvlist (C `nvlist_pack(...,`
        // `NV_ENCODE_XDR)`), zero-padded to the 16 KiB block; it carries the
        // `has_per_vdev_zaps` sentinel and the `vdev_tree` that names the
        // layout's ZAPs.
        let block0 = mos
            .read(MOS_CONFIG_OBJ, 0, TXG, &pool.arc, &pool.exec)
            .expect("block 0");
        assert_eq!(
            block0.len(),
            SPA_CONFIG_BLOCKSIZE as usize,
            "a full 16 KiB block"
        );
        let cfg = Nvlist::unpack_xdr(&block0[..nvsize]).expect("the XDR config unpacks");
        assert_eq!(
            cfg.get_bool("com.delphix:has_per_vdev_zaps"),
            Some(true),
            "the per-vdev-zaps sentinel"
        );
        let tree = cfg.get_nvlist("vdev_tree").expect("the vdev_tree");
        let mut leaf = 0;
        let mut saw = [false, false]; // [root seen, top seen]
        pin_vdev_tree(tree, &zaps, &mut leaf, &mut saw);
        assert!(
            saw[0],
            "the root vdev carries com.klarasystems:vdev_zap_root"
        );
        assert!(saw[1], "the top vdev carries com.delphix:vdev_zap_top");
        assert_eq!(
            leaf,
            zaps.leaf_zaps.len(),
            "one com.delphix:vdev_zap_leaf per leaf, in pre-order"
        );
    }

    /// Recursively pin the config `vdev_tree`'s per-vdev ZAP keys to the
    /// [`VdevZapLayout`] ids (the `children` nvlist arrays are the tree's
    /// edges; the keys are stamped in `node_config`'s three independent
    /// `if`s — root, top, leaf).
    fn pin_vdev_tree(node: &Nvlist, zaps: &VdevZapLayout, leaf: &mut usize, saw: &mut [bool; 2]) {
        if let Some(root_zap) = node.get_u64("com.klarasystems:vdev_zap_root") {
            assert_eq!(root_zap, zaps.root_zap, "the root vdev names its root ZAP");
            saw[0] = true;
        }
        if let Some(top_zap) = node.get_u64("com.delphix:vdev_zap_top") {
            assert_eq!(top_zap, zaps.top_zap, "the top vdev names its top ZAP");
            saw[1] = true;
        }
        if let Some(leaf_zap) = node.get_u64("com.delphix:vdev_zap_leaf") {
            assert_eq!(
                leaf_zap, zaps.leaf_zaps[*leaf],
                "leaf {leaf} names its leaf ZAP"
            );
            *leaf += 1;
        }
        if let Some(children) = node.get_nvlist_array("children") {
            for child in children {
                pin_vdev_tree(child, zaps, leaf, saw);
            }
        }
    }

    // -- L4 parity pins: the D4 (3-DVA ditto blocks) on-disk shape ---------
    // (99.05; the L1 DELTA `selection.rootbp.nv_dva: A=1 B=3` this closes).

    /// The D4 ditto shape a non-embedded MOS blkptr must carry: exactly
    /// three populated DVAs (C `nv_dva == 3`), each on vdev 0 (OX replicates
    /// within the pool's first vdev — C's ditto slots come from one
    /// metaslab), un-ganged, and the three `(offset, asize)` spans distinct
    /// and non-overlapping (three separate allocations, C
    /// `metaslab_alloc(…, ndvas = zp_copies)`).
    fn assert_ditto_shape(bp: BlkPtr, ctx: &str) {
        assert_eq!(bp.n_dvas(), 3, "{ctx}: nv_dva == 3");
        let spans: Vec<(u64, u64)> = (0..3)
            .map(|i| {
                let dva = bp.blk_dva[i];
                assert_eq!(dva.vdev, 0, "{ctx}: DVA {i} on vdev 0");
                assert!(!dva.gang, "{ctx}: DVA {i} is not gang");
                (dva.offset, dva.asize)
            })
            .collect();
        let mut sorted = spans.clone();
        sorted.sort();
        for w in sorted.windows(2) {
            assert!(
                w[1].0 >= w[0].0 + w[0].1,
                "{ctx}: replica spans {spans:?} overlap"
            );
        }
    }

    /// D4: the MOS root block pointer (`ub_rootbp`) carries three DVAs, the
    /// three replicas are byte-identical (C's ditto invariant: one payload,
    /// three home slots), and the shape is exactly the ditto triple
    /// (C `os_copies = spa_max_replication = 3`, `dmu_objset.c:651`).
    #[test]
    fn parity_o1_d4_rootbp_nv_dva() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (pool, root) = new_layout_pool(mem.clone());
        assert_eq!(
            pool.last_mos_root().expect("the final root"),
            root,
            "last_mos_root names the committed root"
        );

        assert!(!root.is_hole(), "the root is non-HOLE");
        assert_ditto_shape(root, "rootbp");

        // All three replicas hold the same 4096-byte payload.
        let b0 = read_block(&mem, root.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
        for i in 1..3 {
            let b = read_block(&mem, root.blk_dva[i].offset, OBJSET_PHYS_SIZE_V3);
            assert_eq!(b, b0, "root replica {i} is byte-identical");
        }
    }

    /// D4: the meta-dnode's dnode-array blkptr — and every non-HOLE data
    /// blkptr of the objects packed in the array — carries the same ditto
    /// triple (the L1 `mos.meta_dnode` / `mos.objects[*].blkptrs[*]` rows),
    /// with byte-identical replicas. The MOS blocks are LZ4-compressed (D3),
    /// so the raw stored bytes are decompressed before the array is parsed.
    #[test]
    fn parity_o1_d4_mos_blkptrs_nv_dva() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (_pool, root) = new_layout_pool(mem.clone());

        let raw_root = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let mdn = os.os_meta_dnode;

        // The dnode-array blkptr (meta-dnode slot 0) carries the triple, and
        // its replicas are byte-identical (the stored, compressed bytes).
        let arr = mdn.blkptr(0);
        assert!(!arr.is_hole(), "the dnode-array blkptr is non-HOLE");
        assert_ditto_shape(arr, "meta_dnode array blkptr");
        let a0_raw = read_block(&mem, arr.blk_dva[0].offset, arr.psize as usize);
        for i in 1..3 {
            let a = read_block(&mem, arr.blk_dva[i].offset, arr.psize as usize);
            assert_eq!(a, a0_raw, "array replica {i} is byte-identical");
        }
        let a0 = lz4_decompress(&a0_raw, 1 << 14).expect("array decompresses");

        // Every non-HOLE top-level blkptr of every live object packed in the
        // array carries the same triple (object 0 lives in the `objset_phys_t`
        // and is not packed; its slot reads zeroed).
        let mut data_bps = 0;
        for objid in 0..32 {
            let slot = objid * DNODE_MIN_SIZE;
            let rec = DnodePhys::from_bytes(&a0[slot as usize..(slot + DNODE_MIN_SIZE) as usize]);
            if rec.dn_type == 0 {
                continue; // free slot (or object 0's reserved slot)
            }
            for i in 0..(rec.dn_nblkptr.min(DN_MAX_NBLKPTR as u8) as usize) {
                let bp = rec.blkptr(i);
                if bp.is_hole() {
                    continue;
                }
                assert_ditto_shape(bp, &alloc::format!("obj {objid} blkptr {i}"));
                data_bps += 1;
            }
        }
        assert!(
            data_bps >= 1,
            "at least one packed object carries a data blkptr"
        );
    }

    // -- L4 parity pins: the D3 (LZ4 MOS compression) on-disk shape --------
    // (the L1 DELTA `selection.rootbp.comp: A=2 (OFF) B=15 (LZ4)` this
    // closes — C compresses the MOS blocks, `dmu_objset.c:648`).

    /// D3: the MOS root blkptr is LZ4 (`comp == 15`), stored at the
    /// C-exact stored size (the C capture's `psize == 0x200` — the 4 KiB
    /// `objset_phys_t` is ~all zeros and compresses below the 512-byte min
    /// alloc, so C stores it at the min alloc, `zio.c:1784`/`1983`), and the
    /// stored bytes decode to a valid `objset_phys_t`.
    #[test]
    fn parity_o1_d3_rootbp_lz4() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (_pool, root) = new_layout_pool(mem.clone());

        assert!(!root.is_hole(), "the root is non-HOLE");
        assert_eq!(
            root.compress,
            ZioCompress::Lz4.as_u8(),
            "rootbp comp == 15 (LZ4)"
        );
        assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
        assert_eq!(
            root.psize, LZ4_MIN_ALLOC as u64,
            "psize == 512 (C capture 0x200)"
        );
        assert_eq!(
            root.psize % (LZ4_MIN_ALLOC as u64),
            0,
            "psize is an alloc-unit multiple"
        );

        // The stored bytes decode as an LZ4 block expanding to a valid
        // `objset_phys_t` (the shape C reads back through the ARC decompress
        // path).
        let raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        assert_eq!(os.os_type, 1, "os_type == DMU_OST_META (1)");
        assert_eq!(
            os.os_meta_dnode.dn_type,
            ot::DNODE,
            "os_meta_dnode type == DMU_OT_DNODE"
        );
    }

    /// D3: every level-0 dnode-array blkptr of the MOS meta-dnode is LZ4
    /// (`comp == 15`) at its 16 KiB logical size, stored at an alloc-unit
    /// multiple below the logical size, and the stored bytes decode to a 16
    /// KiB array holding live dnodes (C compresses every MOS block — the
    /// root, the dnode array, and the interior alike).
    #[test]
    fn parity_o1_d3_dnode_array_lz4() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (_pool, root) = new_layout_pool(mem.clone());

        let raw_root = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let mdn = os.os_meta_dnode;
        assert_eq!(
            mdn.dn_nlevels, 1,
            "this pool's meta-dnode is level 1 (the array lives in the tail)"
        );
        assert!(mdn.dn_nblkptr >= 1, "the meta-dnode has a level-0 blkptr");

        // The level-0 blocks are the dnode array; pin each of them.
        for i in 0..mdn.dn_nblkptr as usize {
            let bp = mdn.blkptr(i);
            assert!(!bp.is_hole(), "dnode-array blkptr {i} non-HOLE");
            assert_eq!(
                bp.compress,
                ZioCompress::Lz4.as_u8(),
                "dnode-array {i} comp == 15 (LZ4)"
            );
            assert_eq!(bp.lsize, 1 << 14, "dnode-array {i} lsize == 16 KiB");
            assert!(
                bp.psize > 0 && bp.psize < bp.lsize,
                "dnode-array {i}: 0 < psize < lsize (LZ4 stored)"
            );
            assert_eq!(
                bp.psize % (LZ4_MIN_ALLOC as u64),
                0,
                "dnode-array {i} psize is an alloc-unit multiple"
            );
            // The stored bytes decode to a 16 KiB array that holds live
            // dnodes (the packed MOS objects; the leaf's `fill` names the
            // live count).
            let raw = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
            let block = lz4_decompress(&raw, 1 << 14).expect("dnode-array decompresses");
            let live = (0..((1 << 14) / DNODE_MIN_SIZE))
                .filter(|&slot| {
                    DnodePhys::from_bytes(
                        &block[slot * DNODE_MIN_SIZE..(slot + 1) * DNODE_MIN_SIZE],
                    )
                    .dn_type
                        != ot::NONE
                })
                .count() as u64;
            assert_eq!(live, bp.fill, "dnode-array {i}: live slots == fill");
            assert!(live >= 1, "dnode-array {i} holds at least one live dnode");
        }
    }

    /// Walk the MOS meta-dnode's dnode array (level 1 or 2) into the raw
    /// on-disk type histogram — every live dnode as `(objid, dn_type,
    /// dn_bonustype)`. The array blocks are LZ4 (D3), so each is decompressed
    /// to its 16 KiB logical size before the 512-byte slots are read. This is
    /// exactly the set a C `zpool import` reads back for the type histogram.
    fn mos_dnodes(mem: &Arc<Mutex<Vec<u8>>>, root: &BlkPtr) -> Vec<(u64, u8, u8)> {
        const SLOTS: u64 = (1 << 14) / DNODE_MIN_SIZE as u64; // 32
        let raw_root = read_block(mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let mdn = os.os_meta_dnode;
        let mut arrays: Vec<BlkPtr> = Vec::new();
        if (mdn.dn_nlevels as usize) <= 1 {
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if !bp.is_hole() {
                    arrays.push(bp);
                }
            }
        } else {
            let ind = mdn.blkptr(0);
            let raw_ind = read_block(mem, ind.blk_dva[0].offset, ind.psize as usize);
            let bytes =
                lz4_decompress(&raw_ind, ind.lsize as usize).expect("interior decompresses");
            for chunk in bytes.chunks_exact(core::mem::size_of::<BlkPtrRaw>()) {
                let bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
                if bp.is_hole() {
                    break;
                }
                arrays.push(bp);
            }
        }
        let mut out = Vec::new();
        for (bi, a) in arrays.iter().enumerate() {
            let raw = read_block(mem, a.blk_dva[0].offset, a.psize as usize);
            let block = lz4_decompress(&raw, a.lsize as usize).expect("array decompresses");
            let slots = a.lsize as u64 / DNODE_MIN_SIZE as u64;
            for slot in 0..slots {
                let within = (slot as usize) * DNODE_MIN_SIZE;
                let dn = DnodePhys::from_bytes(&block[within..within + DNODE_MIN_SIZE]);
                if dn.dn_type != ot::NONE {
                    out.push(((bi as u64) * SLOTS + slot, dn.dn_type, dn.dn_bonustype));
                }
            }
        }
        out
    }

    /// D5: the root dataset is **zapified** — its dnode type is
    /// `DMU_OTN_ZAP_METADATA` (196, C `dsl_dataset_activate_feature` →
    /// `dmu_object_zapify`, dmu_object.c:459) with the `dsl_dataset_phys_t`
    /// bonus type (16) intact (the oracle image's obj 54) — and its
    /// per-dataset feature ZAP carries the two `PER_DATASET` seed entries
    /// (`userobj_accounting` / `project_quota`, C `zfeature_common.c:617-662`),
    /// both value `0`.
    #[test]
    fn parity_o1_d5_root_ds_zapified() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (pool, root) = new_layout_pool(mem.clone());
        let root_ds = pool.root_dsobj();

        let dn = mos_dnodes(&mem, &root)
            .into_iter()
            .find(|(id, _, _)| *id == root_ds)
            .expect("the root ds dnode is in the array");
        assert_eq!(
            dn.1,
            ot::ZAP_METADATA,
            "the root ds dnode type == 196 (zapified)"
        );
        assert_eq!(
            dn.2,
            ot::DSL_DATASET,
            "the root ds bonus type == 16 (dsl_dataset_phys)"
        );

        // Its per-dataset feature ZAP (the oracle's root-ds block 0) holds the
        // two `PER_DATASET` seed entries, both value `0` (C `zap_add(..., 8,
        // 1, &zero)`). The other per-dataset feature (`encryption`) is
        // inactive on a fresh unencrypted pool, so it is absent.
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap =
            Zap::open(pool.sb.clone(), MOS_OBJSET_ID, root_ds, &io).expect("the root ds ZAP opens");
        assert_eq!(
            zap.lookup(b"org.zfsonlinux:userobj_accounting", &io)
                .expect("userobj_accounting"),
            0,
            "userobj_accounting seed == 0"
        );
        assert_eq!(
            zap.lookup(b"org.zfsonlinux:project_quota", &io)
                .expect("project_quota"),
            0,
            "project_quota seed == 0"
        );
    }

    /// D5: the origin snapshot's clone bookkeeping — its
    /// `ds_next_clones_obj` (a `DMU_OT_NEXT_CLONES` ZAP, type 37) and the
    /// origin dir's `dd_clones` (a `DMU_OT_DSL_CLONES` ZAP, type 52) — each
    /// seeded with exactly the clone's dsobj (the root ds, C
    /// `zap_add_int(dsobj)`, dsl_dataset.c:1256-1285), and the root dir's
    /// `dd_origin_obj` naming the origin snap (the oracle image's obj 54/58/59
    /// wiring).
    #[test]
    fn parity_o1_d5_clone_zaps_seeded() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (pool, root) = new_layout_pool(mem.clone());
        let root_ds = pool.root_dsobj();

        let datasets = pool.datasets();
        let origin_head = datasets
            .iter()
            .find(|(_, d)| d.name == "$ORIGIN")
            .map(|(k, _)| *k)
            .expect("the $ORIGIN head dataset");
        let origin_snap = datasets
            .iter()
            .find(|(_, d)| d.name == "$ORIGIN@$ORIGIN")
            .map(|(k, _)| *k)
            .expect("the $ORIGIN origin snap");
        let origin_dir = datasets.get(&origin_head).expect("the head").ds.ds_dir_obj;
        let root_dir = datasets.get(&root_ds).expect("the root").ds.ds_dir_obj;

        // The on-disk wiring (read back through the MOS, not the in-memory
        // map): the origin snap's bonus names the NEXT_CLONES ZAP, the origin
        // dir's bonus names the DSL_CLONES ZAP, and the root dir's bonus names
        // the origin snap as its origin.
        let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        let snap_phys = DslDatasetPhys::from_bytes(
            &mos.bonus(origin_snap, &pool.arc, TXG, &pool.exec)
                .expect("origin snap bonus"),
        );
        let next_clones = snap_phys.ds_next_clones_obj;
        assert_ne!(next_clones, 0, "the origin snap names its NEXT_CLONES ZAP");
        let odir_phys = DslDirPhys::from_bytes(
            &mos.bonus(origin_dir, &pool.arc, TXG, &pool.exec)
                .expect("origin dir bonus"),
        );
        let clones = odir_phys.dd_clones;
        assert_ne!(clones, 0, "the origin dir names its DSL_CLONES ZAP");
        let rdir_phys = DslDirPhys::from_bytes(
            &mos.bonus(root_dir, &pool.arc, TXG, &pool.exec)
                .expect("root dir bonus"),
        );
        assert_eq!(
            rdir_phys.dd_origin_obj, origin_snap,
            "the root dir's origin is the origin snap"
        );

        // The two ZAPs' dnodes carry the exact C types (37 / 52)...
        let dnodes = mos_dnodes(&mem, &root);
        let nc_type = dnodes
            .iter()
            .find(|(id, _, _)| *id == next_clones)
            .map(|(_, t, _)| *t)
            .expect("the NEXT_CLONES ZAP is a dnode");
        assert_eq!(
            nc_type,
            ot::NEXT_CLONES,
            "the origin snap's next_clones is a type-37 ZAP"
        );
        let cl_type = dnodes
            .iter()
            .find(|(id, _, _)| *id == clones)
            .map(|(_, t, _)| *t)
            .expect("the DSL_CLONES ZAP is a dnode");
        assert_eq!(
            cl_type,
            ot::DSL_CLONES,
            "the origin dir's dd_clones is a type-52 ZAP"
        );

        // ...and each holds exactly one entry: `{hex(root_ds) -> root_ds}`
        // (C `zap_add_int(dsobj)` — `snprintf("%llx", dsobj)` + `zap_add(...,
        // name, 8, 1, &value)`).
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        for zobj in [next_clones, clones] {
            let mut zap =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, zobj, &io).expect("the clone ZAP opens");
            assert_eq!(
                zap.count(&io).expect("count"),
                1,
                "clone ZAP {zobj} holds exactly one entry"
            );
            let key = zap_map_key(root_ds);
            assert_eq!(
                zap.lookup(&key, &io).expect("the seed entry"),
                root_ds,
                "clone ZAP {zobj} names the clone (the root ds)"
            );
        }
    }

    /// D5: the raw on-disk type histogram closes the four L1 DELTAs against
    /// the C oracle — the root ds moves off `DSL_DATASET` (16) onto
    /// `ZAP_METADATA` (196), and the two clone ZAPs add `NEXT_CLONES` (37)
    /// and `DSL_CLONES` (52): 16×2, 37×1, 52×1, 196×11 (the zapified root ds
    /// + the four feature ZAPs + the four vdev ZAPs + the two leaf ZAPs).
    #[test]
    fn parity_o1_d5_type_histogram() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let (_pool, root) = new_layout_pool(mem.clone());
        let dnodes = mos_dnodes(&mem, &root);
        let count = |t: u8| dnodes.iter().filter(|(_, ty, _)| *ty == t).count();
        assert_eq!(
            count(ot::DSL_DATASET),
            2,
            "exactly 2 plain DSL_DATASET dnodes (the $ORIGIN head + snap)"
        );
        assert_eq!(
            count(ot::NEXT_CLONES),
            1,
            "exactly 1 NEXT_CLONES (type 37) ZAP"
        );
        assert_eq!(
            count(ot::DSL_CLONES),
            1,
            "exactly 1 DSL_CLONES (type 52) ZAP"
        );
        assert_eq!(
            count(ot::ZAP_METADATA),
            11,
            "11 ZAP-META (type 196) dnodes (the zapified root ds + the 10 ZAPs)"
        );
    }

    #[test]
    fn create_with_config_seeds_the_deadlists() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");

        // The root's and `$ORIGIN` head's deadlist ZAPs carry the C
        // `dsl_deadlist_add_key` seed entry — mintxg `0` (C `zap_add_int_key`:
        // ASCII hex, NUL-padded to 8 bytes) naming an empty bpobj (C
        // `bpobj_alloc` form: the 48-byte `bpobj_phys_t` bonus; a deadlist's
        // own would be 320). `0` (the origin snapshot's `ds_prev_snap_txg`)
        // is strictly below every blkptr birth (>= 1), which C's
        // `dsl_deadlist_insert` requires as the entry *before* the birth —
        // a lone key AT the birth still panics — so this entry is a C parity
        // pin.
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        for (dlist, dlbp) in [(17u64, 28u64), (21u64, 29u64)] {
            let mut zap = Zap::open(pool.sb.clone(), MOS_OBJSET_ID, dlist, &io)
                .expect("the deadlist ZAP opens");
            let key = deadlist_key(0);
            let value = zap
                .lookup(&key, &io)
                .unwrap_or_else(|_| panic!("deadlist {dlist} is missing the mintxg-0 seed key"));
            assert_eq!(
                value, dlbp,
                "deadlist {dlist}'s seed key names its empty bpobj"
            );
            let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
                .expect("the MOS");
            assert_eq!(
                mos.bonus(dlbp, &pool.arc, TXG, &pool.exec)
                    .map(|b| b.len())
                    .unwrap_or(0),
                FREE_BPOBJ_BONUS_LEN,
                "the seed value is a bpobj (48-byte bonus), not the deadlist ZAP (320)"
            );
        }

        // The origin snap's deadlist (obj 22) is the C-parity **empty** ZAP:
        // no seed entry at all (the snapshot inherits the head's
        // pre-snapshot, empty, deadlist — C allocates no bpobj for it).
        let mut zap = Zap::open(pool.sb.clone(), MOS_OBJSET_ID, 22, &io)
            .expect("the snap deadlist ZAP opens");
        assert!(
            zap.lookup(&deadlist_key(0), &io).is_err(),
            "the origin snap's deadlist stays empty (no seeded key)"
        );
    }

    fn arc() -> ArcCache {
        ArcCache::new(1 << 20)
    }

    // -- K9 Work Item E (B→A create seeding): the C space allocator ---------

    #[test]
    fn create_installs_the_c_space_allocator() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");

        // A B→A-created pool installs the C-compatible space allocator as the
        // pool's source of truth for space (K9 Work Item E), replacing the
        // legacy bump allocator and the superblock blob at `SUPERBLOCK_OFFSET`.
        let group = pool
            .sb()
            .c_space
            .as_ref()
            .expect("a B→A-created pool installs a C space allocator");

        // The MOS object graph (the dnode records + C-MOS blocks allocated
        // during create) consumed space — a created pool is NOT "entirely
        // free" (the C allocator hands out space from asize 0 up as the graph
        // is built, unlike the legacy bump allocator's 1 MiB `DATA_START`).
        assert!(group.num_metaslabs() >= 1, "at least one metaslab");
        assert!(
            group.alloc_space() > 0,
            "the MOS object graph consumed space"
        );
        // The front unit (asize 0) is the pool's permanent sentinel
        // reservation — the allocator must never hand offset 0 back out (it
        // is the "no replica" sentinel in every `[u64; 3]` replica array).
        assert!(
            group.is_allocated(0),
            "asize 0 is reserved (the 0-replica sentinel)"
        );

        // The space accounting is self-consistent: free + alloc == the pool's
        // total (the geometry's `asize`).
        assert_eq!(
            group.free_space() + group.alloc_space(),
            VDEV,
            "free + alloc == the pool's total space"
        );
    }

    #[test]
    fn create_allocates_via_the_c_map() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");
        let before = pool.free_space();

        // A new allocation routes to the C space map (not the legacy bump
        // allocator) and is marked allocated there.
        let off = pool.sb.alloc_block(4096).expect("the allocation");
        {
            let group = pool.sb().c_space.as_ref().expect("the C space allocator");
            assert!(
                group.is_allocated(off),
                "the allocated offset is marked in the C space map"
            );
        }
        assert_eq!(
            pool.free_space(),
            before - 4096,
            "the free space decreases by the allocated size"
        );

        // The metaslab holding the allocation is no longer all-free, so
        // `encode_maps` emits a space-map object for it (the lazy-open
        // contract: an all-free metaslab has no object, a dirty one does).
        {
            let group = pool.sb().c_space.as_ref().expect("the C space allocator");
            assert!(
                group.encode_maps(1 << 14).iter().any(|m| m.is_some()),
                "a dirty metaslab produces a space-map object"
            );
        }
    }

    #[test]
    fn create_alloc_free_roundtrip_is_consistent() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");
        let before = pool.free_space();

        // Allocate two blocks through the routing entry point; each lowers the
        // free space by exactly its (unit-rounded) size.
        let a = pool.sb.alloc_block(4096).expect("alloc a");
        let b = pool.sb.alloc_block(8192).expect("alloc b");
        assert_ne!(a, b, "distinct allocations land at distinct offsets");
        assert_eq!(
            pool.free_space(),
            before - 4096 - 8192,
            "the free space tracks the two allocations"
        );

        // Free one block: exactly its space returns (no leak, no double count).
        pool.sb.free_block(a, 4096);
        assert_eq!(
            pool.free_space(),
            before - 8192,
            "freeing one block restores exactly its space"
        );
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

    #[test]
    fn feature_stats_is_the_union_of_both_feature_zaps() {
        let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
        let pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");

        let stats = pool.feature_stats(TXG).expect("feature_stats");
        // A fresh OX pool enables all 47 module features (25 for_read + 22
        // for_write), so the union has exactly 47 GUID entries — the count
        // `zpool status`'s `FEAT_DISABLED` gate (libzfs `ZPOOL_FEATURE_STATS_
        // REQUIRED`) requires to suppress the block.
        assert_eq!(stats.len(), 47, "fresh pool carries all 47 module features");
        // Spot-check the union spans both ZAPs with their on-disk refcounts
        // (C `feature_sync`: `zap_update(zh, fi_guid, 8, 1, \u0026refcount)`).
        assert_eq!(
            stats.get_u64("org.illumos:lz4_compress"),
            Some(1),
            "a for_read feature is in the union with its refcount"
        );
        assert_eq!(
            stats.get_u64("com.delphix:spacemap_histogram"),
            Some(6),
            "a for_write feature is in the union with its refcount"
        );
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

        // The root blkptr (for `ub_rootbp`): a non-HOLE, LZ4-compressed,
        // Fletcher4-verified, level-0 `DMU_OT_OBJSET` block stored at its
        // alloc-unit-rounded compressed size (C `zio_write_compress`,
        // `dmu_objset.c:648` compress = ON for the MOS).
        assert!(!root.is_hole(), "root must be non-HOLE");
        assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
        assert_eq!(root.level, 0, "root is a level-0 block");
        assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
        assert_eq!(
            root.psize % (LZ4_MIN_ALLOC as u64),
            0,
            "psize is an alloc-unit multiple"
        );
        assert!(
            root.psize > 0 && root.psize < root.lsize,
            "0 < psize < lsize (LZ4 stored)"
        );
        assert_eq!(
            root.checksum,
            ZioChecksum::Fletcher4.as_u8(),
            "checksum == fletcher4"
        );
        assert_eq!(root.compress, ZioCompress::Lz4.as_u8(), "LZ4-compressed");

        // The stored bytes at the root DVA decode as an LZ4 block that
        // expands to an `objset_phys_t` whose `os_meta_dnode` is a valid
        // `DMU_OT_DNODE` dnode (the shape C's `dmu_objset_open_impl` →
        // `dnode_special_open` expects; C reads it back through the ARC
        // decompress path).
        let raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        assert_eq!(os.os_type, 1, "MOS os_type == DMU_OST_META (1)");
        let mdn = os.os_meta_dnode;
        assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
        assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
        assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
        assert_eq!(mdn.dn_datablkszsec, 32, "dn_datablkszsec == 32");
        assert_eq!(mdn.dn_nlevels, 1, "two MOS objects fit in one level");
        assert_eq!(mdn.dn_nblkptr, 1, "one level-0 block pointer");
        assert_eq!(
            mdn.dn_maxblkid, 0,
            "max array-block id (1 array block = index 0; C's dn_maxblkid \
             bounds level-0 block ids, not object ids)"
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
        assert_eq!(
            l0.compress,
            ZioCompress::Lz4.as_u8(),
            "dnode-array block LZ4-compressed (C compresses every MOS block)"
        );
        assert_eq!(
            l0.psize % (LZ4_MIN_ALLOC as u64),
            0,
            "dnode-array psize is an alloc-unit multiple"
        );
        assert!(
            l0.psize > 0 && l0.psize < l0.lsize,
            "0 < dnode-array psize < lsize (LZ4 stored)"
        );
        // The stored leaf decodes back to a full 16 KiB dnode-array block
        // (the legacy `DslPool::create` pool may pack zero live dnodes into it —
        // the shape pins, not a specific object count).
        let raw0 = read_block(&mem, l0.blk_dva[0].offset, l0.psize as usize);
        let leaf = lz4_decompress(&raw0, 1 << 14).expect("leaf decompresses");
        assert_eq!(leaf.len(), 1 << 14, "the leaf expands to the full 16 KiB");
    }

    #[test]
    fn data_objset_is_a_valid_zfs_objset_and_wired() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            VDEV,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create_with_config");
        let root = pool
            .assemble_data_objset_root(TXG)
            .expect("assemble data objset");
        pool.wire_root_dataset_bp(TXG, root).expect("wire ds_bp");

        // A non-HOLE, level-0, uncompressed `DMU_OT_OBJSET` block — the
        // per-dataset data objset (distinct from the MOS root).
        assert!(!root.is_hole(), "data objset root must be non-HOLE");
        assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
        assert_eq!(root.level, 0, "root is a level-0 block");
        assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");

        // The block parses as an `objset_phys_t` with `os_type == 2`
        // (DMU_OST_ZFS) and the golden ZPL meta-dnode (C's fresh-dataset
        // shape: `dn_nlevels == 6`, 128 KiB interiors, 16 KiB dnode arrays).
        let bytes = read_block(&mem, root.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
        let os = ObjsetPhys::from_bytes(&bytes);
        assert_eq!(os.os_type, 2, "data objset os_type == DMU_OST_ZFS (2)");
        assert_eq!(
            root.fill,
            crate::dsl::zpl_fixture::ROOT_FILL,
            "root fill == 6 (C's value for this tree)"
        );
        let mdn = os.os_meta_dnode;
        assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
        assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
        assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
        assert_eq!(mdn.dn_nlevels, 6, "golden ZPL tree: dn_nlevels == 6");
        // C's fresh meta-dnode exposes all `DN_MAX_NBLKPTR == 3` top-level
        // slots (slot 0 → L5, slots 1/2 holes); `0` trips C's open-path
        // `dn_nblkptr >= 1` check (the `zdb` `SIGABRT`).
        assert_eq!(
            mdn.dn_nblkptr, DN_MAX_NBLKPTR as u8,
            "DN_MAX_NBLKPTR top-level slots (C dnode_allocate)"
        );
        // Slot 0 is the level-5 block (C: `type == DNODE`, `level == 5`,
        // `fill == 6`); the other two slots are holes.
        let l5 = mdn.blkptr(0);
        assert!(!l5.is_hole(), "meta-dnode slot 0 (L5) non-HOLE");
        assert_eq!(l5.type_, ot::DNODE, "slot 0 type == DMU_OT_DNODE");
        assert_eq!(l5.level, 5, "slot 0 points at level 5");
        assert_eq!(
            l5.fill,
            crate::dsl::zpl_fixture::LEVEL_FILL,
            "slot 0 fill == 6"
        );
        assert!(mdn.blkptr(1).is_hole(), "slot 1 is a hole");
        assert!(mdn.blkptr(2).is_hole(), "slot 2 is a hole");

        // The root dataset's (obj 15) bonus now points at the data objset
        // (C `dmu_objset_hold` reads `ds_bp` to open the per-dataset objset
        // instead of a zero one — the SIGABRT fix).
        let root_ds = pool.root_dsobj();
        let ds = pool.dataset(root_ds).expect("root dataset");
        let bp = BlkPtr::from_raw(ds.ds.ds_bp);
        assert!(!bp.is_hole(), "ds_bp must be non-HOLE after wiring");
        assert_eq!(bp.blk_dva[0].offset, root.blk_dva[0].offset);
    }

    /// Defect #2 oracle — the used-space seed: after the full C-MOS commit +
    /// sync + final pack, the packed dnode-array block's root-dir (obj 2) and
    /// $MOS-dir (obj 5) records must byte-match the in-memory bonuses and
    /// carry the C `dp_mos_used_delta` seed (used/compressed/uncompressed ==
    /// the pool's `used_space()`, the `DD_USED_CHILD` breakdown class summing
    /// to it). Prints the exact divergent bonus-relative byte ranges on
    /// failure.
    #[test]
    fn oracle_root_and_mos_dir_records_match_in_memory() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.sync(TXG).expect("sync");
        pool.rewrite_mos_config(&[9, 9, 9, 9], TXG)
            .expect("config stamp");
        pool.assemble_mos_root(TXG).expect("final pack");
        let root = pool.last_mos_root().expect("final root");

        let root_raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&root_raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let arr_bp = os.os_meta_dnode.blkptr(0);
        assert!(!arr_bp.is_hole(), "the array blkptr is non-HOLE");
        let arr_raw = read_block(&mem, arr_bp.blk_dva[0].offset, arr_bp.psize as usize);
        let arr = lz4_decompress(&arr_raw, (1 << 14) as usize).expect("array decompresses");

        // The used-space seed (C `dp_mos_used_delta`): both dirs carry the
        // pool's allocated space, with a single-class breakdown that sums to
        // it (the root dir under `DD_USED_CHILD`, the $MOS dir under
        // `DD_USED_HEAD`).
        let used = pool.used_space();
        assert!(used > 0, "a fresh pool has allocated space");
        let used3: Vec<u8> = [used, used, used]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let used8 = used.to_le_bytes();
        let check = |objid: u64, expected: &DslDirPhys, label: &str| {
            let rec =
                &arr[(objid as usize) * DNODE_MIN_SIZE..(objid as usize + 1) * DNODE_MIN_SIZE];
            let phys = DnodePhys::from_bytes(rec);
            assert_eq!(phys.dn_type, ot::DSL_DIR, "{label}: type is dsl_dir");
            assert_eq!(
                phys.dn_bonuslen as usize, DSL_DIR_PHYS_SIZE,
                "{label}: bonuslen == 256"
            );
            assert_eq!(phys.dn_nblkptr, 1, "{label}: nblkptr == 1 (bonus)");
            let on_disk = &rec[192..192 + DSL_DIR_PHYS_SIZE];
            let in_mem = expected.to_bytes();
            if on_disk != in_mem.as_slice() {
                let mut ranges: Vec<(usize, usize)> = Vec::new();
                let mut i = 0;
                while i < on_disk.len() {
                    if on_disk[i] != in_mem[i] {
                        let start = i;
                        while i < on_disk.len() && on_disk[i] != in_mem[i] {
                            i += 1;
                        }
                        ranges.push((start, i));
                    } else {
                        i += 1;
                    }
                }
                panic!("{label}: bonus mismatch; divergent bonus-relative ranges: {ranges:?}");
            }
            // The used-space seed: used / compressed / uncompressed all carry
            // the pool's allocated space, and the root dir's `DD_USED_CHILD`
            // breakdown class (offset 120) sums to it.
            assert_eq!(
                &in_mem[40..64],
                used3.as_slice(),
                "{label}: used/compressed/uncompressed == used_space()"
            );
            assert_eq!(
                &in_mem[120..128],
                &used8,
                "{label}: breakdown[CHILD] == used_space()"
            );
            assert_eq!(
                &on_disk[40..64],
                used3.as_slice(),
                "{label}: on-disk used/compressed/uncompressed == used_space()"
            );
            assert_eq!(
                &on_disk[120..128],
                &used8,
                "{label}: on-disk breakdown[CHILD] == used_space()"
            );
        };

        check(
            2,
            &pool.dataset(pool.root_dsobj()).expect("root dataset").dd,
            "root dir (obj 2)",
        );
        // The $MOS dir (obj 5) has no head dataset (no `DslDataset` view),
        // but it carries the same used-space seed under `DD_USED_HEAD`
        // (its own footprint), so the packed on-disk bytes must match.
        let mos_rec = &arr[5 * DNODE_MIN_SIZE..6 * DNODE_MIN_SIZE];
        assert_eq!(
            DnodePhys::from_bytes(mos_rec).dn_type,
            ot::DSL_DIR,
            "obj 5 is dsl_dir"
        );
        let mos_bonus = &mos_rec[192..192 + DSL_DIR_PHYS_SIZE];
        assert_eq!(
            &mos_bonus[40..64],
            used3.as_slice(),
            "$MOS dir: on-disk used/compressed/uncompressed == used_space()"
        );
        assert_eq!(
            &mos_bonus[104..112],
            &used8,
            "$MOS dir: on-disk breakdown[HEAD] == used_space()"
        );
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

    // -- K4: the C-visible MOS refresh + the B→A clobber regression --------

    /// A C-importable (NEW-layout) pool with the full `Spa::create` C-MOS
    /// commit (data-objset root → root `ds_bp` wiring → MOS root assembly →
    /// durable superblock, the crash-consistent order), returning the pool
    /// and the last-assembled MOS root.
    fn new_layout_pool(mem: Arc<Mutex<Vec<u8>>>) -> (DslPool, BlkPtr) {
        new_layout_pool_of(mem, VDEV)
    }

    /// `new_layout_pool` with an explicit device size (the `8 MiB` `VDEV`
    /// is too small to leave free AVAIL after the pool's own metadata, so
    /// the `refquota`-cap test uses a larger pool where the cap is binding).
    fn new_layout_pool_of(mem: Arc<Mutex<Vec<u8>>>, size: u64) -> (DslPool, BlkPtr) {
        let mut pool = DslPool::create_with_config(
            "tank",
            &[1, 2, 3, 4],
            size,
            ASHIFT,
            None,
            &test_zaps(),
            NOW,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("create_with_config");
        let data_root = pool
            .assemble_data_objset_root(TXG)
            .expect("data objset root");
        pool.wire_root_dataset_bp(TXG, data_root)
            .expect("wire the root ds_bp");
        let mos_root = pool.assemble_mos_root(TXG).expect("assemble the MOS root");
        pool.persist_superblock(TXG)
            .expect("persist the superblock");
        (pool, mos_root)
    }

    /// The K4 invariants after a C-MOS commit (the `Spa::create` commit or a
    /// [`DslPool::sync`] refresh): (1) every C-MOS block is marked allocated in
    /// the C space map — a re-allocation can never hand those offsets out again
    /// (the B→A clobber, now via the space map instead of the bump cursor);
    /// (2) no MOS object's dnode record collides with a C-MOS block; (3) the
    /// C-MOS dnode array packs every checked dataset's record (the child is
    /// C-visible to a `zpool import` + `zfs list`).
    ///
    /// A C-model pool has no durable superblock blob (its space state lives in
    /// the space maps), so the in-memory [`DslPool::sb`] is the source of truth
    /// here — the same state a reopen would reconstruct from the space maps
    /// (K9 Work Item F / A→B import).
    ///
    /// The MOS blocks are LZ4-compressed (D3), so every structural read reads
    /// the stored `psize` bytes and decompresses them back to the logical size
    /// before parsing (a raw read would hit the compressed payload, not the
    /// `objset_phys_t` / dnode-array bytes).
    fn assert_cmos_consistent(
        mem: &Arc<Mutex<Vec<u8>>>,
        pool: &DslPool,
        root: &BlkPtr,
        checked_dsobjs: &[u64],
    ) {
        // Every C-MOS block offset: the `objset_phys` (root), the interior
        // block (the `dn_nlevels == 2` case), the level-0 dnode-array
        // blocks, and every dataset's data-objset root (the wired `ds_bp`s).
        let root_off = root.blk_dva[0].offset;
        let raw_root = read_block(mem, root_off, root.psize as usize);
        let os = ObjsetPhys::from_bytes(
            &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let mdn = os.os_meta_dnode;
        let mut cmos = vec![root_off];
        let mut arrays: Vec<BlkPtr> = Vec::new();
        if (mdn.dn_nlevels as usize) <= 1 {
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if !bp.is_hole() {
                    arrays.push(bp);
                }
            }
        } else {
            let ind = mdn.blkptr(0);
            cmos.push(ind.blk_dva[0].offset);
            let raw_ind = read_block(mem, ind.blk_dva[0].offset, ind.psize as usize);
            let bytes =
                lz4_decompress(&raw_ind, ind.lsize as usize).expect("interior decompresses");
            for chunk in bytes.chunks_exact(core::mem::size_of::<BlkPtrRaw>()) {
                let bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
                if bp.is_hole() {
                    break;
                }
                arrays.push(bp);
            }
        }
        cmos.extend(arrays.iter().map(|bp| bp.blk_dva[0].offset));
        for ds in pool.datasets().values() {
            let bp = BlkPtr::from_raw(ds.ds.ds_bp);
            if !bp.is_hole() {
                cmos.push(bp.blk_dva[0].offset);
            }
        }

        let recs = pool
            .sb()
            .objset(MOS_OBJSET_ID)
            .expect("the MOS objset")
            .objects
            .clone();

        // (1) Every C-MOS block is allocated in the C space map — a re-allocation
        //     can never hand those offsets out again (the B→A clobber
        //     regression, now via the space map instead of the bump cursor).
        let c_space = pool
            .sb()
            .c_space
            .as_ref()
            .expect("a C-model pool has a space allocator");
        for off in &cmos {
            assert!(
                c_space.is_allocated(*off),
                "the space map marks the C-MOS block {off:#x} allocated (no clobber)"
            );
        }

        // (2) No MOS object's dnode record collides with a C-MOS block.
        //     The one legitimate exception is the import layout (A→B,
        //     `c_root_superblock`): the registry is keyed at the packed
        //     array slot — inside the object's *own* array block — which is
        //     the record's durable home, not a collision.
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64; // 32
        for (objid, off) in &recs {
            let within = ((*objid % SLOTS_PER_BLOCK) as usize) * DNODE_MIN_SIZE;
            let own_slot = arrays
                .get((*objid / SLOTS_PER_BLOCK) as usize)
                .map_or(false, |a| *off == a.blk_dva[0].offset + within as u64);
            assert!(
                !cmos.contains(off) || own_slot,
                "MOS object {objid}'s dnode record at {off:#x} collides with a C-MOS block"
            );
        }

        // (3) The dnode array packs every checked dataset's record. The
        //     array block is LZ4-compressed, so decompress it and read the
        //     dataset's slot (it must be a live, non-zero dnode record).
        for dsobj in checked_dsobjs {
            recs.get(dsobj)
                .expect("the dataset's dnode record is in the registry");
            let array = arrays[(*dsobj / SLOTS_PER_BLOCK) as usize];
            let within = ((*dsobj % SLOTS_PER_BLOCK) as usize) * DNODE_MIN_SIZE;
            let raw_array = read_block(mem, array.blk_dva[0].offset, array.psize as usize);
            let block = lz4_decompress(&raw_array, array.lsize as usize)
                .expect("the array block decompresses");
            let slot = DnodePhys::from_bytes(&block[within..within + DNODE_MIN_SIZE]);
            assert_ne!(
                slot.dn_type,
                ot::NONE,
                "the dnode array packs the dataset {dsobj}'s record (a live dnode)"
            );
        }
    }

    #[test]
    fn create_then_sync_wires_ds_bp_and_packs_mos() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, root) = new_layout_pool(mem.clone());

        // A fresh child's `ds_bp` is still a hole until the sync commit.
        pool.create_dataset("data", TXG).expect("create the child");
        let child_dsobj = pool.dataset_by_name("tank/data").expect("the child").dsobj;
        assert_eq!(
            pool.dataset(child_dsobj).expect("the child").ds.ds_bp,
            BlkPtrRaw::ZERO,
            "the child ds_bp is a hole before sync"
        );

        pool.sync(TXG).expect("sync");

        // The sync committed the child's data-objset root (a C `zfs list`
        // aborts on the zero one) and re-packed the MOS dnode array.
        assert_ne!(
            pool.dataset(child_dsobj).expect("the child").ds.ds_bp,
            BlkPtrRaw::ZERO,
            "the child ds_bp is wired at sync"
        );
        let new_root = pool.last_mos_root().expect("the MOS root after sync");
        // In-place means the root's *offset* is stable (a stale label's
        // `ub_rootbp` stays valid across a crash); the blkptr checksum may
        // change — the array content legitimately did (the new child).
        assert_eq!(
            new_root.blk_dva[0].offset, root.blk_dva[0].offset,
            "the sync re-writes the C-MOS in place (a stale label's rootbp stays valid)"
        );
        assert_cmos_consistent(&mem, &pool, &new_root, &[child_dsobj]);
    }

    /// O1 root cause: the pool's `$ORIGIN` origin datasets (the head + the
    /// origin snap) keep a HOLE `ds_bp` after the sync's K4 sweep — C's own
    /// pools carry them zero (a C `zfs create` copies the HOLE into the new
    /// dataset and allocates a fresh data objset of its own, C
    /// `dmu_objset.c:1074`), while the root and user datasets take a real
    /// `ds_bp` (the K4 `zfs list` contract). Wiring the origin datasets (the
    /// pre-fix sweep) made a C `zfs create` COW the origin's chain and oops
    /// in `dbuf_write` (`module/zfs/dbuf.c:5411`). Pinned in memory **and**
    /// in the records C reads on import.
    #[test]
    fn sync_sweep_exempts_origin_datasets() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        // A user dataset takes the sweep's real root (the K4 contract).
        pool.create_dataset("data", TXG).expect("create the child");
        let child_dsobj = pool.dataset_by_name("tank/data").expect("the child").dsobj;

        pool.sync(TXG).expect("sync");

        let root_rec = pool.dataset(pool.root_dsobj()).expect("the root dataset");
        let snap_obj = root_rec.ds.ds_prev_snap_obj;
        let snap_rec = pool.dataset(snap_obj).expect("the origin snap");
        let head_obj = snap_rec.ds.ds_next_snap_obj;
        let head_rec = pool.dataset(head_obj).expect("the origin head");

        // In memory: the root + the user child carry a real `ds_bp`; the
        // `$ORIGIN` head + snap stay HOLE (C's own pools carry them zero).
        assert!(
            !BlkPtr::from_raw(root_rec.ds.ds_bp).is_hole(),
            "root ds_bp wired"
        );
        assert_ne!(
            pool.dataset(child_dsobj).expect("the child").ds.ds_bp,
            BlkPtrRaw::ZERO,
            "the user child's ds_bp is wired at sync (K4)"
        );
        assert_eq!(
            head_rec.ds.ds_bp,
            BlkPtrRaw::ZERO,
            "the $ORIGIN head's ds_bp stays a HOLE (C's own pools carry it zero)"
        );
        assert_eq!(
            snap_rec.ds.ds_bp,
            BlkPtrRaw::ZERO,
            "the origin snap's ds_bp stays a HOLE (C's own pools carry it zero)"
        );

        // On disk: the durable records C's import reads carry a zero
        // `ds_bp` in the `$ORIGIN` head/snap bonus.
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        for dsobj in [head_obj, snap_obj] {
            let off = pool
                .sb()
                .objset(MOS_OBJSET_ID)
                .expect("the MOS objset")
                .objects
                .get(&dsobj)
                .copied()
                .expect("the origin record's offset");
            let rec = pool
                .read_record_for_pack(MOS_OBJSET_ID, dsobj, off, dsobj / SLOTS_PER_BLOCK, TXG)
                .expect("read the origin record");
            let ds = DslDatasetPhys::from_bytes(DnodePhys::from_bytes(&rec).bonus());
            assert_eq!(
                ds.ds_bp,
                BlkPtrRaw::ZERO,
                "the durable record {dsobj}'s ds_bp is a HOLE (C's own pools carry it zero)"
            );
        }
    }

    /// D5 (O10): C-parity clone bookkeeping against the pool's origin
    /// snapshot — the create adds the clone's dsobj to **both** the origin
    /// snap's `ds_next_clones_obj` ZAP and the origin dir's `dd_clones`
    /// ZAP (C `zap_add_int`, dsl_dataset.c:1256-1285) and increments
    /// `ds_num_children`; the destroy removes both entries and restores the
    /// count (C `dsl_destroy_head_sync_impl`, dsl_destroy.c:1050-1101 — the
    /// `dd_clones` removal is VERIFY0'd there, so a missing entry is the
    /// kernel PANIC O10 L2 hit on `l2o`). The second half pins the
    /// `l3x_clone_destroy.sh` shape — the **standard snapshot-record model**
    /// (the clone's origin is a regular C snapshot, `data@o`, not the
    /// `$ORIGIN` snap): the import (reopen) must register every record
    /// carrying a live `ds_next_clones_obj` ZAP as a D5 origin, so both the
    /// destroy and the create bookkeeping take the D5 path there (the
    /// pre-fix import registered only the `$ORIGIN` pair, and the destroy
    /// took the O13 count-only path — leaving the origin's `ds_num_children`
    /// and both ZAP entries dangling, exactly the `l3x` failure).
    #[test]
    fn clone_destroy_updates_origin_clone_bookkeeping_c_parity() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        // The origin snap (C dsobj 48) and its two clone-bookkeeping ZAPs
        // (C `next_clones_obj = 58`, dir 42 `clones = 59`), both seeded at
        // pool create.
        let snap_obj = pool
            .dataset(pool.root_dsobj())
            .expect("the root dataset")
            .ds
            .ds_prev_snap_obj;
        let (next_clones_zap, clones_zap) = {
            let snap = pool.dataset(snap_obj).expect("the origin snap");
            (snap.ds.ds_next_clones_obj, snap.dd.dd_clones)
        };
        assert_ne!(
            next_clones_zap, 0,
            "the origin snap's next-clones ZAP is seeded at pool create"
        );
        assert_ne!(
            clones_zap, 0,
            "the origin dir's clones ZAP is seeded at pool create"
        );
        let children_before = pool
            .dataset(snap_obj)
            .expect("the origin snap")
            .ds
            .ds_num_children;

        // A child of the pool root is a clone of the origin snap (the C
        // `dsl_dataset.c:774` invariant).
        pool.create_dataset("data", TXG).expect("create the child");
        let child_dsobj = pool.dataset_by_name("tank/data").expect("the child").dsobj;

        // The create's bookkeeping: `ds_num_children++` and the clone's
        // dsobj into BOTH ZAPs (`zap_map_key` — hex-ASCII/NUL-padded, the
        // C `zap_add_int` key).
        assert_eq!(
            pool.dataset(snap_obj)
                .expect("the origin snap")
                .ds
                .ds_num_children,
            children_before + 1,
            "the origin snap's ds_num_children is incremented"
        );
        for zobj in [next_clones_zap, clones_zap] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap
                    .lookup(&zap_map_key(child_dsobj), io))
                    .expect("the clone entry"),
                child_dsobj,
                "the clone's dsobj is in the ZAP {zobj}"
            );
        }

        // The destroy's bookkeeping: the count restored and both ZAP
        // entries gone (the VERIFY0'd removal C does — a missing entry
        // panics the kernel).
        pool.destroy_dataset("tank/data", TXG, false, false)
            .expect("destroy the child");
        assert_eq!(
            pool.dataset(snap_obj)
                .expect("the origin snap")
                .ds
                .ds_num_children,
            children_before,
            "the origin snap's ds_num_children is restored"
        );
        for zobj in [next_clones_zap, clones_zap] {
            assert!(
                matches!(
                    pool.with_zap(TXG, zobj, |zap, io| zap
                        .lookup(&zap_map_key(child_dsobj), io)),
                    Err(Error::NotFound)
                ),
                "the clone entry is removed from the ZAP {zobj}"
            );
        }

        // -- L3x: the standard snapshot-record model (clone → `data@o`) ----
        //
        // The C on-disk shape of the clone's origin (`data@o`) is simulated
        // on the OX-built snapshot record: a C pool's `data@o` carries
        // `ds_num_children = 1 (the head) + 1 (the clone)` and the two
        // clone-bookkeeping ZAPs (type 37/52) naming the clone, where the
        // OX O13 count (the `dd_clones` = 1 the clone create wrote above)
        // does not live.
        pool.create_dataset("data", TXG)
            .expect("create the head data");
        let head_dsobj = pool
            .dataset_by_name("tank/data")
            .expect("the head data")
            .dsobj;
        let snap_dsobj = pool
            .snapshot("tank/data", "o", TXG)
            .expect("the snapshot data@o");
        pool.clone_dataset("tank/data@o", "tank/data/c", TXG)
            .expect("the clone data/c");
        let clone_dsobj = pool
            .dataset_by_name("tank/data/c")
            .expect("the clone data/c")
            .dsobj;

        // The two C clone-bookkeeping ZAPs (`DMU_OT_NEXT_CLONES` type 37,
        // `DMU_OT_DSL_CLONES` type 52), each seeded with the clone's dsobj
        // (C `zap_add_int`), + the record's D5 fields.
        let (l3x_next, l3x_clones) = {
            let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
                .expect("the MOS objset");
            let l3x_next = mos.next_object();
            let l3x_clones = mos.next_object();
            mos.create_object(
                l3x_next,
                MOS_BLOCKSIZE,
                ot::NEXT_CLONES,
                ot::NONE,
                &[],
                TXG,
                &pool.exec,
            )
            .expect("the next-clones ZAP");
            mos.write(
                l3x_next,
                0,
                zap_block0(MOS_BLOCKSIZE),
                TXG,
                &pool.arc,
                &pool.exec,
            )
            .expect("the next-clones micro header");
            mos.create_object(
                l3x_clones,
                MOS_BLOCKSIZE,
                ot::DSL_CLONES,
                ot::NONE,
                &[],
                TXG,
                &pool.exec,
            )
            .expect("the dir-clones ZAP");
            mos.write(
                l3x_clones,
                0,
                zap_block0(MOS_BLOCKSIZE),
                TXG,
                &pool.arc,
                &pool.exec,
            )
            .expect("the dir-clones micro header");
            pool.sb = mos.close();
            (l3x_next, l3x_clones)
        };
        for zobj in [l3x_next, l3x_clones] {
            pool.with_zap(TXG, zobj, |zap, io| {
                zap.update(&zap_map_key(clone_dsobj), clone_dsobj, io)
            })
            .expect("seed the clone entry");
        }
        {
            let snap = pool.dataset_mut(snap_dsobj).expect("data@o");
            snap.ds.ds_next_clones_obj = l3x_next;
            snap.ds.ds_num_children = 2; // C: 1 (the head) + 1 (the clone)
            snap.dd.dd_clones = l3x_clones;
        }
        pool.write_dataset(snap_dsobj, TXG)
            .expect("persist the C shape of data@o");

        // The import (`opool import` → the OX open): the reopen must
        // register `data@o` as a D5 origin (its `ds_next_clones_obj` ZAP is
        // live). The pre-fix open registered only the `$ORIGIN` pair, so
        // the destroy below would have taken the O13 path and left all
        // three dangling.
        pool.sync(TXG).expect("sync before the import");
        let ms_array = pool.metaslab_array_obj();
        let l3x_root = pool
            .last_mos_root()
            .expect("the MOS root before the import");
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            l3x_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("the import (the reopen)");
        pool.restore_mos_offsets(l3x_root, TXG)
            .expect("restore the C-MOS offsets");

        // The `snap_clone_count` gate: a live clone → `EBUSY` (the D5
        // ZAP-count read, not the O13 `dd_clones` count — which would have
        // read the ZAP id as a count).
        assert!(
            matches!(
                pool.destroy_one_snap(head_dsobj, "o", TXG, false),
                Err(Error::TemporarilyUnavailable)
            ),
            "a cloned snapshot is EBUSY (the D5 clone count, not the O13)"
        );

        // THE L3 OP (`ofs destroy l3x/data/c`): the D5 bookkeeping on the
        // `data@o` record — `ds_num_children--` plus both ZAP entries
        // removed; the O13 path would have left all three (the
        // `l3x_clone_destroy.sh` failure signature).
        pool.destroy_dataset("tank/data/c", TXG, false, false)
            .expect("destroy data/c");
        {
            let snap = pool.dataset(snap_dsobj).expect("data@o");
            assert_eq!(
                snap.ds.ds_num_children, 1,
                "ds_num_children 1 (the head) + 0 clones — the D5 decrement"
            );
            assert_eq!(
                snap.ds.ds_next_clones_obj, l3x_next,
                "the next-clones ZAP id is untouched (not the O13 count)"
            );
            assert_eq!(
                snap.dd.dd_clones, l3x_clones,
                "the dir-clones ZAP id is untouched (not decremented as a count)"
            );
        }
        for zobj in [l3x_next, l3x_clones] {
            assert!(
                matches!(
                    pool.with_zap(TXG, zobj, |zap, io| zap
                        .lookup(&zap_map_key(clone_dsobj), io)),
                    Err(Error::NotFound)
                ),
                "the clone entry is removed from the ZAP {zobj}"
            );
        }

        // The create-side dispatch: a clone from the now-registered
        // C-parity origin takes the D5 bookkeeping (`ds_num_children++`
        // + both ZAP entries), not the O13 count — which would have
        // landed in the `dd_clones` ZAP-id field and corrupted it.
        pool.clone_dataset("tank/data@o", "tank/data/c2", TXG)
            .expect("clone data/c2");
        let clone2_dsobj = pool.dataset_by_name("tank/data/c2").expect("data/c2").dsobj;
        {
            let snap = pool.dataset(snap_dsobj).expect("data@o");
            assert_eq!(
                snap.ds.ds_num_children, 2,
                "the D5 create increments ds_num_children (not the dd_clones count)"
            );
            assert_eq!(
                snap.dd.dd_clones, l3x_clones,
                "the dir-clones ZAP id is intact (the O13 would have made it + 1)"
            );
        }
        for zobj in [l3x_next, l3x_clones] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap
                    .lookup(&zap_map_key(clone2_dsobj), io))
                    .expect("the clone2 entry"),
                clone2_dsobj,
                "the clone2 dsobj is in the ZAP {zobj}"
            );
        }
        // ...and the destroy restores it.
        pool.destroy_dataset("tank/data/c2", TXG, false, false)
            .expect("destroy data/c2");
        assert_eq!(
            pool.dataset(snap_dsobj).expect("data@o").ds.ds_num_children,
            1,
            "the D5 destroy restores ds_num_children"
        );
    }

    /// D5 lazy ZAP creation (C `dsl_dataset_create_sync_dd`,
    /// dsl_dataset.c:1257-1274): a C snapshot that has **never** carried a
    /// clone — `ds_num_children = 1` (the head, C's first child), both
    /// bookkeeping ZAP ids 0 — is a D5 origin by the record's protocol
    /// ([`Self::clone_bookkeeping_is_d5`]: the fork's `dd_clones` field is
    /// a ZAP id, never the O13 count — and it is not in
    /// `origin_datasets`, which registers on the ZAP id). OX's clone
    /// create must lazily `zap_create` BOTH ZAPs, seed the clone's dsobj
    /// in each, and `ds_num_children++`; the clone's destroy then removes
    /// both entries, restores the count, and leaves the (now empty) ZAP ids
    /// intact for C to free at the snap's own destroy (dsl_destroy.c:
    /// 555-560 next-clones, 870-871 dir-clones). Pre-fix, the clone create
    /// took the O13 path (the snapshot was not registered), writing the
    /// clone count into the origin's `dd_clones` ZAP-id field — a C
    /// `zfs destroy` of that clone would then trip the unguarded
    /// `VERIFY0(zap_remove_int(dd_clones))` (dsl_destroy.c:1096-1098): a
    /// kernel PANIC (the O10 L2 `l2o` panic class).
    #[test]
    fn clone_bookkeeping_lazily_creates_the_origin_zaps_c_parity() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        // The head + the fresh snapshot (the C `data` / `data@o` of
        // `l3x_clone_destroy.sh`, before any clone exists).
        pool.create_dataset("data", TXG)
            .expect("create the head data");
        let snap_dsobj = pool
            .snapshot("tank/data", "o", TXG)
            .expect("the snapshot data@o");

        // The C shape of a never-cloned C snapshot: `ds_num_children = 1`
        // (C counts the head as the snap's first child, dsl_dataset.c:1773),
        // both ZAP ids still 0 (C lazily allocates them at the first clone).
        {
            let snap = pool.dataset_mut(snap_dsobj).expect("data@o");
            snap.ds.ds_num_children = 1;
        }
        pool.write_dataset(snap_dsobj, TXG)
            .expect("persist the C shape");

        // THE L1 OP (OX clones from the C snapshot): the D5 path must
        // lazily create both ZAPs (distinct ids), seed the clone's dsobj
        // in each, and `ds_num_children++` — not the O13 `dd_clones` count
        // (which would corrupt the ZAP-id field).
        pool.clone_dataset("tank/data@o", "tank/data/c", TXG)
            .expect("clone data/c");
        let clone_dsobj = pool
            .dataset_by_name("tank/data/c")
            .expect("the clone data/c")
            .dsobj;
        let (next_clones, clones) = {
            let snap = pool.dataset(snap_dsobj).expect("data@o");
            (snap.ds.ds_next_clones_obj, snap.dd.dd_clones)
        };
        assert_ne!(
            next_clones, 0,
            "the next-clones ZAP (type 37) is lazily created (C dsl_dataset.c:1257-1264)"
        );
        assert_ne!(
            clones, 0,
            "the dir-clones ZAP (type 52) is lazily created (C dsl_dataset.c:1265-1274)"
        );
        assert_ne!(
            next_clones, clones,
            "the two bookkeeping ZAPs are distinct objects"
        );
        assert_eq!(
            pool.dataset(snap_dsobj).expect("data@o").ds.ds_num_children,
            2,
            "ds_num_children = 1 (the head) + 1 (the clone)"
        );
        for zobj in [next_clones, clones] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap
                    .lookup(&zap_map_key(clone_dsobj), io))
                    .expect("the clone entry"),
                clone_dsobj,
                "the clone's dsobj is seeded in the ZAP {zobj}"
            );
        }

        // The gate reads the D5 ZAP count (not the O13 — which would have
        // read the ZAP id as a count): one live clone.
        assert_eq!(
            pool.snap_clone_count(snap_dsobj, TXG)
                .expect("the clone count"),
            1,
            "one live clone (the D5 ZAP count)"
        );

        // THE L3 OP (the clone's destroy): both entries removed, the count
        // restored, the ZAP ids intact (C frees them at the snap's own
        // destroy — dsl_destroy.c:555-560, 870-871).
        pool.destroy_dataset("tank/data/c", TXG, false, false)
            .expect("destroy data/c");
        {
            let snap = pool.dataset(snap_dsobj).expect("data@o");
            assert_eq!(
                snap.ds.ds_num_children, 1,
                "ds_num_children restored (the D5 decrement, not the O13 count)"
            );
            assert_eq!(
                snap.ds.ds_next_clones_obj, next_clones,
                "the next-clones ZAP id survives the clone destroy"
            );
            assert_eq!(
                snap.dd.dd_clones, clones,
                "the dir-clones ZAP id survives the clone destroy"
            );
        }
        for zobj in [next_clones, clones] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap.count(io))
                    .expect("the count"),
                0,
                "the ZAP {zobj} is empty after the clone destroy"
            );
        }
        assert_eq!(
            pool.snap_clone_count(snap_dsobj, TXG)
                .expect("the clone count"),
            0,
            "no live clones (the snapshot is destroyable again)"
        );
    }

    // -- P2.1 (O11) destroy-path C-parity: the G1–G7 deltas ---------------
    //
    // These close the clone/origin destroy-path deltas against the C oracle
    // (`zfs-2.4.4/module/zfs/dsl_destroy.c`). The C-shape cases run against
    // the `$ORIGIN` pool origin (head + snap share a dir; the pool root is the
    // origin snap's one clone); the OX-shape cases build a fresh head/snap/
    // clone on the NEW layout and drive the rmorigin.

    /// P2.1 (a) — C-shape defer-park (G1, C `dsl_destroy.c:323-333`): a
    /// deferred destroy of the `$ORIGIN` origin snap (which has a live clone,
    /// the pool root) **parks** it — the `DS_FLAG_DEFER_DESTROY` flag is set
    /// and **persisted**, the record survives (in-mem + on-disk), the head is
    /// untouched, and both clone-bookkeeping ZAPs are unmodified (nothing is
    /// freed; the last clone's later destroy reclaims the snap).
    #[test]
    fn c_shape_defer_parks_the_origin_snap() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        let root_dsobj = pool.root_dsobj();
        let snap_obj = pool
            .dataset(root_dsobj)
            .expect("the root")
            .ds
            .ds_prev_snap_obj;
        let head_obj = pool
            .dataset(snap_obj)
            .expect("the snap")
            .ds
            .ds_next_snap_obj;
        // The C-shape fixture leaves the head's in-memory `snapnames` empty
        // (the on-disk map names the snap); populate the mirror before the
        // destroy (the import walk C's `dsl_dataset_get_snapname` does).
        pool.dataset_mut(head_obj)
            .expect("the head")
            .snapnames
            .insert("$ORIGIN".to_string(), snap_obj);

        // Both clone-bookkeeping ZAPs name the pool root (the origin snap's
        // one clone) before the destroy.
        let (next_clones, clones) = {
            let snap = pool.dataset(snap_obj).expect("the snap");
            (snap.ds.ds_next_clones_obj, snap.dd.dd_clones)
        };
        for zobj in [next_clones, clones] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap
                    .lookup(&zap_map_key(root_dsobj), io))
                    .expect("the root's clone entry"),
                root_dsobj,
                "the clone {zobj} ZAP names the root"
            );
        }

        // defer + a live clone → park (G1). `destroy_one_snap` (the shared
        // gate) is driven directly: the C-shape head is named `$ORIGIN`
        // (no `tank/` prefix), which `resolve_name` cannot reproduce.
        pool.destroy_one_snap(head_obj, "$ORIGIN", TXG, true)
            .expect("the deferred destroy parks the snap");

        // The record survives (in-mem + on-disk) with the DEFER flag.
        assert!(
            pool.dataset(snap_obj).is_some(),
            "the parked snap is still in the map"
        );
        let snap = pool.dataset(snap_obj).expect("the parked snap");
        assert_eq!(
            snap.ds.ds_flags & DS_FLAG_DEFER_DESTROY,
            DS_FLAG_DEFER_DESTROY,
            "in-mem DS_FLAG_DEFER_DESTROY is set"
        );

        // On disk: read the durable bonus back (C `zfs list -t snapshot` / the
        // import walk reads it — a park that is not durable is a crash bug).
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        let off = pool
            .sb()
            .objset(MOS_OBJSET_ID)
            .expect("the MOS objset")
            .objects
            .get(&snap_obj)
            .copied()
            .expect("the snap record's offset");
        let rec = pool
            .read_record_for_pack(
                MOS_OBJSET_ID,
                snap_obj,
                off,
                snap_obj / SLOTS_PER_BLOCK,
                TXG,
            )
            .expect("read the snap record");
        let ds = DslDatasetPhys::from_bytes(DnodePhys::from_bytes(&rec).bonus());
        assert_eq!(
            ds.ds_flags & DS_FLAG_DEFER_DESTROY,
            DS_FLAG_DEFER_DESTROY,
            "the durable bonus carries DS_FLAG_DEFER_DESTROY"
        );

        // The head survives and both clone ZAPs are unmodified (no free ran).
        assert!(
            pool.dataset(head_obj).is_some(),
            "the head survives the park"
        );
        for zobj in [next_clones, clones] {
            assert_eq!(
                pool.with_zap(TXG, zobj, |zap, io| zap
                    .lookup(&zap_map_key(root_dsobj), io))
                    .expect("the root's clone entry"),
                root_dsobj,
                "the clone {zobj} ZAP is untouched by the park"
            );
        }
    }

    /// P2.1 (e) — C-shape EBUSY (the O11 divergence): a non-deferred destroy
    /// of the `$ORIGIN` origin snap (which has a live clone) is refused with
    /// `TemporarilyUnavailable` (C reports the clone case as `EEXIST`; OX
    /// reports both hold and clone as EBUSY), and the snap is untouched — no
    /// park, no free.
    #[test]
    fn c_shape_non_defer_refuses_a_cloned_origin_snap() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        let root_dsobj = pool.root_dsobj();
        let snap_obj = pool
            .dataset(root_dsobj)
            .expect("the root")
            .ds
            .ds_prev_snap_obj;
        let head_obj = pool
            .dataset(snap_obj)
            .expect("the snap")
            .ds
            .ds_next_snap_obj;
        pool.dataset_mut(head_obj)
            .expect("the head")
            .snapnames
            .insert("$ORIGIN".to_string(), snap_obj);

        // non-defer + a live clone → EBUSY (the documented O11 divergence).
        assert!(
            matches!(
                pool.destroy_one_snap(head_obj, "$ORIGIN", TXG, false),
                Err(Error::TemporarilyUnavailable)
            ),
            "a cloned origin snap is EBUSY on a non-deferred destroy"
        );

        // The snap is untouched (still present, no DEFER flag was set).
        let snap = pool.dataset(snap_obj).expect("the snap is untouched");
        assert_eq!(
            snap.ds.ds_flags & DS_FLAG_DEFER_DESTROY,
            0,
            "no DS_FLAG_DEFER_DESTROY was set on the refused destroy"
        );
        // Both clone ZAPs still name the root (nothing was freed).
        let next_clones = snap.ds.ds_next_clones_obj;
        assert_eq!(
            pool.with_zap(TXG, next_clones, |zap, io| zap
                .lookup(&zap_map_key(root_dsobj), io))
                .expect("the root's clone entry"),
            root_dsobj,
            "the next_clones ZAP is untouched by the refused destroy"
        );
    }

    /// P2.1 (b) — C-shape shared-dir free set (G4) + the G5 unchain: the
    /// `$ORIGIN` origin snap **shares** the head's dir, so a direct
    /// `free_snap_and_unchain` must free only the snap's own objects (its ds
    /// record + deadlist + the now-empty `ds_next_clones_obj` ZAP, guarded by
    /// the G7 `count == 0` check) and **keep** the shared dir / child map /
    /// props; the head's `ds_prev_snap_obj` unwires to the snap's (older)
    /// link (G5, C `dsl_destroy.c:465-467`) — for the head's only snap, 0.
    #[test]
    fn c_shape_free_keeps_the_shared_dir_and_unchains_the_head() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        let root_dsobj = pool.root_dsobj();
        let snap_obj = pool
            .dataset(root_dsobj)
            .expect("the root")
            .ds
            .ds_prev_snap_obj;
        let head_obj = pool
            .dataset(snap_obj)
            .expect("the snap")
            .ds
            .ds_next_snap_obj;

        // The snap shares the head's dir (G4's discriminator) and the head's
        // `ds_prev_snap_obj` points at the snap (the G5 link to rewire).
        let (shared_dir, head_childmap, head_props, next_clones, snap_deadlist) = {
            let head = pool.dataset(head_obj).expect("the head");
            let snap = pool.dataset(snap_obj).expect("the snap");
            assert_eq!(
                snap.ds.ds_dir_obj, head.ds.ds_dir_obj,
                "the origin snap shares the head's dir (G4)"
            );
            assert_eq!(
                head.ds.ds_prev_snap_obj, snap_obj,
                "the head's G5 link points at the snap"
            );
            (
                head.ds.ds_dir_obj,
                head.dd.dd_child_dir_zapobj,
                head.dd.dd_props_zapobj,
                snap.ds.ds_next_clones_obj,
                snap.ds.ds_deadlist_obj,
            )
        };

        // The root is the snap's only clone; remove it from the
        // `next_clones` ZAP so the G7 `count == 0` guard passes (a live clone
        // would be a C `ASSERT0` panic, mapped to `Corrupt`).
        pool.with_zap(TXG, next_clones, |zap, io| {
            zap.remove(&zap_map_key(root_dsobj), io)
        })
        .expect("remove the root's clone entry");

        // The head's in-memory snap map (the C-shape fixture leaves it empty).
        pool.dataset_mut(head_obj)
            .expect("the head")
            .snapnames
            .insert("$ORIGIN".to_string(), snap_obj);

        // The direct free + unchain (the rmorigin's reclaim path).
        pool.free_snap_and_unchain(head_obj, "$ORIGIN", TXG)
            .expect("free the origin snap");

        let mos = pool.sb().objset(MOS_OBJSET_ID).expect("the MOS objset");
        // The shared dir + the head's child map / props survive (G4: a C-shape
        // snapshot's dir is the head's, never freed).
        assert!(
            mos.objects.contains_key(&shared_dir),
            "the shared $ORIGIN dir survives"
        );
        assert!(
            mos.objects.contains_key(&head_childmap),
            "the head's child map survives"
        );
        assert!(
            mos.objects.contains_key(&head_props),
            "the head's props ZAP survives"
        );
        // The snap's own objects are freed.
        assert!(
            !mos.objects.contains_key(&snap_obj),
            "the snap's ds record is freed"
        );
        assert!(
            !mos.objects.contains_key(&snap_deadlist),
            "the snap's deadlist is freed"
        );
        assert!(
            !mos.objects.contains_key(&next_clones),
            "the emptied next_clones ZAP is freed (G7)"
        );

        // The head is unwired (G5: `ds_prev_snap_obj` → the snap's older link,
        // 0 for the head's only snap) and loses the snapname.
        let head = pool.dataset(head_obj).expect("the head survives");
        assert_eq!(
            head.ds.ds_prev_snap_obj, 0,
            "the head's ds_prev_snap_obj unwires (G5)"
        );
        assert!(
            head.snap_lookup("$ORIGIN").is_none(),
            "the head lost the snapname"
        );
        // The snap is gone (in-mem).
        assert!(
            pool.dataset(snap_obj).is_none(),
            "the snap is gone (in-mem)"
        );
    }

    /// P2.1 (d) — OX-shape full rmorigin (G2, C `dsl_destroy.c:1169-1175`):
    /// the last clone's destroy of a parked (deferred) origin snapshot
    /// reclaims the snapshot — the snap record + its own objects are freed
    /// (in-mem + MOS), the head unwires + loses the snapname, while the head's
    /// own dir / child map / props survive.
    #[test]
    fn ox_shape_last_clone_destroy_reclaims_parked_snapshot() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        pool.create_dataset("data", TXG).expect("create the head");
        let head_dsobj = pool.dataset_by_name("tank/data").expect("the head").dsobj;
        let snap_dsobj = pool.snapshot("tank/data", "s1", TXG).expect("the snapshot");
        pool.clone_dataset("tank/data@s1", "tank/dataclone", TXG)
            .expect("the clone");
        let clone_dsobj = pool
            .dataset_by_name("tank/dataclone")
            .expect("the clone")
            .dsobj;

        // The OX-shape snapshot owns its dir (G4: `shared_dir` is false, so
        // the full free set applies). Capture its objects + the head's.
        let snap_objs = {
            let snap = pool.dataset(snap_dsobj).expect("the snap");
            (
                snap.ds.ds_dir_obj,
                snap.dd.dd_child_dir_zapobj,
                snap.dd.dd_props_zapobj,
                snap.ds.ds_snapnames_zapobj,
                snap.ds.ds_deadlist_obj,
            )
        };
        let head_objs = {
            let head = pool.dataset(head_dsobj).expect("the head");
            (
                head.ds.ds_dir_obj,
                head.dd.dd_child_dir_zapobj,
                head.dd.dd_props_zapobj,
            )
        };

        // Park the cloned snapshot (G1: defer + a live clone).
        pool.destroy_snaps("tank/data", vec!["s1".to_string()], TXG, true)
            .expect("the deferred destroy parks the snap");
        assert_eq!(
            pool.dataset(snap_dsobj).expect("the snap").ds.ds_flags & DS_FLAG_DEFER_DESTROY,
            DS_FLAG_DEFER_DESTROY,
            "the snap is parked"
        );

        // The last clone's destroy triggers the rmorigin.
        pool.destroy_dataset("tank/dataclone", TXG, false, false)
            .expect("destroy the last clone");

        let mos = pool.sb().objset(MOS_OBJSET_ID).expect("the MOS objset");
        assert!(pool.dataset(clone_dsobj).is_none(), "the clone is gone");
        assert!(
            pool.dataset(snap_dsobj).is_none(),
            "the snap is gone (in-mem)"
        );
        assert!(
            !mos.objects.contains_key(&snap_dsobj),
            "the snap's ds record is freed"
        );
        // The snap's own objects are freed (OX-shape owns its dir).
        for obj in [
            snap_objs.0,
            snap_objs.1,
            snap_objs.2,
            snap_objs.3,
            snap_objs.4,
        ] {
            if obj != 0 {
                assert!(
                    !mos.objects.contains_key(&obj),
                    "the snap object {obj} is freed"
                );
            }
        }
        // The head's dir / child map / props survive.
        for obj in [head_objs.0, head_objs.1, head_objs.2] {
            assert!(
                mos.objects.contains_key(&obj),
                "the head object {obj} survives"
            );
        }
        // The head unwires + loses the snapname.
        let head = pool.dataset(head_dsobj).expect("the head survives");
        assert!(
            head.snap_lookup("s1").is_none(),
            "the head lost the snapname"
        );
        assert_ne!(head.ds.ds_next_snap_obj, snap_dsobj, "the head is unwired");
    }

    /// P2.1 (c) — two-clone O13 origin: with two clones of a parked snapshot,
    /// the **first** clone's destroy keeps the snap parked (a second clone
    /// still holds a ref — the rmorigin's `count == 1` predicate is false),
    /// and the **second** (last) clone's destroy triggers the rmorigin that
    /// reclaims the parked snap.
    #[test]
    fn ox_shape_two_clones_first_keeps_parked_second_reclaims() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());

        pool.create_dataset("data", TXG).expect("create the head");
        let head_dsobj = pool.dataset_by_name("tank/data").expect("the head").dsobj;
        let snap_dsobj = pool.snapshot("tank/data", "s1", TXG).expect("the snapshot");
        pool.clone_dataset("tank/data@s1", "tank/c1", TXG)
            .expect("clone c1");
        pool.clone_dataset("tank/data@s1", "tank/c2", TXG)
            .expect("clone c2");
        let c1 = pool.dataset_by_name("tank/c1").expect("c1").dsobj;
        let c2 = pool.dataset_by_name("tank/c2").expect("c2").dsobj;
        assert_eq!(
            pool.dataset(snap_dsobj).expect("the snap").dd.dd_clones,
            2,
            "two clone refs"
        );

        // Park the cloned snapshot (G1).
        pool.destroy_snaps("tank/data", vec!["s1".to_string()], TXG, true)
            .expect("the deferred destroy parks the snap");
        assert_eq!(
            pool.dataset(snap_dsobj).expect("the snap").ds.ds_flags & DS_FLAG_DEFER_DESTROY,
            DS_FLAG_DEFER_DESTROY,
            "the snap is parked"
        );

        // First clone's destroy: the second clone still holds a ref, so the
        // rmorigin is deferred (the `count == 1` predicate is false) and the
        // snap stays parked.
        pool.destroy_dataset("tank/c1", TXG, false, false)
            .expect("destroy c1");
        assert!(pool.dataset(c1).is_none(), "c1 is gone");
        assert!(
            pool.dataset(snap_dsobj).is_some(),
            "the snap survives the first clone's destroy"
        );
        assert_eq!(
            pool.dataset(snap_dsobj).expect("the snap").dd.dd_clones,
            1,
            "one clone ref remains"
        );

        // Second (last) clone's destroy: the rmorigin reclaims the parked snap.
        pool.destroy_dataset("tank/c2", TXG, false, false)
            .expect("destroy c2");
        assert!(pool.dataset(c2).is_none(), "c2 is gone");
        assert!(
            pool.dataset(snap_dsobj).is_none(),
            "the rmorigin reclaims the parked snap"
        );
        let head = pool.dataset(head_dsobj).expect("the head survives");
        assert!(
            head.snap_lookup("s1").is_none(),
            "the head lost the snapname"
        );
    }

    /// O1 (reopen): the `$ORIGIN` exemption survives a reopen — a second
    /// sync must not fill the origin head/snap `ds_bp`s either (the pre-fix
    /// sweep re-wired them on every sync, the second one after a reopen).
    #[test]
    fn reopen_then_sync_still_exempts_origin_datasets() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.sync(TXG).expect("the first sync");
        // Reopen from the label's committed root (the `Spa` import path),
        // as `reopen_then_create_twice_does_not_clobber_cmos` does.
        let ms_array = pool.metaslab_array_obj();
        let root = pool
            .last_mos_root()
            .expect("the MOS root after the first sync");
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("reopen the pool");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the C-MOS offsets");
        pool.sync(TXG).expect("the second sync");

        let root_rec = pool.dataset(pool.root_dsobj()).expect("the root dataset");
        let snap_obj = root_rec.ds.ds_prev_snap_obj;
        let snap_rec = pool.dataset(snap_obj).expect("the origin snap");
        let head_obj = snap_rec.ds.ds_next_snap_obj;
        let head_rec = pool.dataset(head_obj).expect("the origin head");

        assert!(
            !BlkPtr::from_raw(root_rec.ds.ds_bp).is_hole(),
            "root ds_bp wired"
        );
        assert_eq!(
            head_rec.ds.ds_bp,
            BlkPtrRaw::ZERO,
            "after a reopen + sync, the $ORIGIN head's ds_bp stays a HOLE"
        );
        assert_eq!(
            snap_rec.ds.ds_bp,
            BlkPtrRaw::ZERO,
            "after a reopen + sync, the origin snap's ds_bp stays a HOLE"
        );
    }

    #[test]
    fn reopen_then_create_twice_does_not_clobber_cmos() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.create_dataset("data", TXG)
            .expect("create the first child");
        pool.sync(TXG).expect("sync the first child");
        // The label's `ub_rootbp` is the **last committed** root: the first
        // sync re-wrote the C-MOS in place, so the pre-sync rootblkptr's
        // checksum no longer verifies against that offset (a stale label
        // rootbp is the C `zio_read` checksum-fail, exactly what a real
        // `zpool import` rejects).
        let root = pool
            .last_mos_root()
            .expect("the MOS root after the first sync");
        let child1_dsobj = pool
            .dataset_by_name("tank/data")
            .expect("the first child")
            .dsobj;
        let child1_bp = pool
            .dataset(child1_dsobj)
            .expect("the first child")
            .ds
            .ds_bp;
        assert_ne!(
            child1_bp,
            BlkPtrRaw::ZERO,
            "the first child's ds_bp is wired"
        );

        // Reopen from the same device (the CLI `ofs create pool/data` path),
        // restoring the C-MOS offsets the label records (the `Spa` import
        // path's `ub_rootbp`). A C-model pool is blob-less (`persist` is a
        // no-op), so the durable state is the C-MOS: open from the label's
        // root and seed the C space allocator from the space maps (item 3).
        let ms_array = pool.metaslab_array_obj();
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("reopen the pool");
        assert_eq!(
            pool.dataset(child1_dsobj)
                .expect("the first child")
                .ds
                .ds_bp,
            child1_bp,
            "the first child's ds_bp survives the reopen"
        );
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the C-MOS offsets");

        // The clobber regression: the second child's MOS objects (and the
        // re-packed C-MOS) must land past the first session's C-MOS zone,
        // never over it.
        pool.create_dataset("b", TXG)
            .expect("create the second child");
        let child2_dsobj = pool
            .dataset_by_name("tank/b")
            .expect("the second child")
            .dsobj;
        assert_ne!(
            child2_dsobj, child1_dsobj,
            "the second child is a distinct MOS object"
        );
        pool.sync(TXG).expect("sync the second child");
        let new_root = pool
            .last_mos_root()
            .expect("the MOS root after the second sync");
        // Offset stability is the in-place guarantee (the checksum changes
        // with the array content, as it should).
        assert_eq!(
            new_root.blk_dva[0].offset, root.blk_dva[0].offset,
            "the re-assembly re-writes the C-MOS in place across the reopen"
        );
        assert_cmos_consistent(&mem, &pool, &new_root, &[child1_dsobj, child2_dsobj]);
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
                pool2.destroy_dataset("tank/a", TXG, false, false),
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
            .destroy_dataset("tank/a", TXG, false, false)
            .expect("destroy after release");
    }

    // -- K5 §8 D12/D13 — recursive hold / release (_many verbs) ----------

    /// D17 — tag validation: non-empty, no `.` prefix, within the on-disk
    /// width (C `MAXNAMELEN` = 255; a wider tag is E2BIG → `TagTooLong`).
    #[test]
    fn validate_hold_tag_rejects_reserved_and_oversized() {
        assert!(validate_hold_tag("x").is_ok());
        assert!(validate_hold_tag("x.y-z_9").is_ok());
        assert!(matches!(validate_hold_tag(""), Err(Error::InvalidArgument)));
        assert!(matches!(
            validate_hold_tag(".x"),
            Err(Error::InvalidArgument)
        ));
        // 256 bytes is one past MAXNAMELEN → E2BIG (`TagTooLong`), a distinct
        // errno class from the `.`/empty `InvalidArgument` (C `EZFS_TAGTOOLONG`
        // renders `tag too long`).
        assert!(matches!(
            validate_hold_tag(&"a".repeat(256)),
            Err(Error::TagTooLong)
        ));
        // 255 is the width itself — accepted.
        assert!(validate_hold_tag(&"a".repeat(255)).is_ok());
    }

    /// D12 — `user_hold_many`: first-error-wins, head first (the head is the
    /// first entry); the later entries are untouched when the head fails.
    #[test]
    fn user_hold_many_first_error_wins_head_first() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("create a");
        pool.create_dataset("b", TXG).expect("create b");
        let a = pool.dataset_by_name("tank/a").expect("tank/a").dsobj;
        let b = pool.dataset_by_name("tank/b").expect("tank/b").dsobj;
        user_hold(&mut pool, a, "t", 1, TXG).expect("pre-hold a");

        // The head (first entry) is already held → `AlreadyExists` wins, and
        // the later entry (`b`) must not have been modified.
        let err = user_hold_many(&mut pool, &[a, b], "t", 2, TXG).unwrap_err();
        assert_eq!(err, Error::AlreadyExists);
        assert!(
            user_get_holds(&pool, b).expect("b holds").is_empty(),
            "first-error-wins: the later entry is untouched"
        );

        // A fresh tag lands on both.
        user_hold_many(&mut pool, &[a, b], "u", 3, TXG).expect("hold both");
        assert_eq!(user_get_holds(&pool, a).expect("a holds").len(), 2);
        assert_eq!(user_get_holds(&pool, b).expect("b holds").len(), 1);
    }

    /// D13 — `user_release_many`: each node is classified (missing snapshot
    /// → `DatasetNotFound`, not held → `NotFound`, held → released) and the
    /// iteration continues (C `zfs_release_one`); a non-empty release set
    /// releases all — silent, even when other nodes erred; an empty release
    /// set reports the **last** node's error (head first): not held →
    /// `NotFound` (C ESRCH), missing snapshot → `DatasetNotFound` (C
    /// ENOENT). No tag validation — a dot-tag is a plain (unheld) name (C
    /// `zfs_release` has no `.`-reserved check; that is hold-only).
    #[test]
    fn user_release_many_partial_and_last_error_wins() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("create a");
        pool.create_dataset("a/b", TXG).expect("create a/b");
        pool.snapshot("a", "s", TXG).expect("snap head");
        pool.snapshot("a/b", "s", TXG).expect("snap child");
        let head = pool.dataset_by_name("tank/a@s").expect("tank/a@s").dsobj;
        let child = pool
            .dataset_by_name("tank/a/b@s")
            .expect("tank/a/b@s")
            .dsobj;

        // 1. Partial release: the head is held, the child is not → the head
        //    releases silently, the child is untouched.
        user_hold(&mut pool, head, "t", 1, TXG).expect("hold head");
        user_release_many(&mut pool, "a", "s", "t", TXG).expect("partial release");
        assert!(
            user_get_holds(&pool, head).expect("head holds").is_empty(),
            "the held node is released"
        );
        assert!(
            user_get_holds(&pool, child)
                .expect("child holds")
                .is_empty(),
            "the unheld node is untouched"
        );

        // 2. Empty release set, both nodes present but not held → the last
        //    node's ESRCH.
        assert_eq!(
            user_release_many(&mut pool, "a", "s", "t", TXG),
            Err(Error::NotFound)
        );
        // A dot-tag is not validated on the release side — the same ESRCH.
        assert_eq!(
            user_release_many(&mut pool, "a", "s", ".x", TXG),
            Err(Error::NotFound)
        );

        // 3. Empty release set, the child lacks the snapshot → the child's
        //    ENOENT is the last node's error.
        pool.create_dataset("c", TXG).expect("create c");
        pool.create_dataset("c/d", TXG).expect("create c/d");
        pool.snapshot("c", "s", TXG).expect("snap c (head only)");
        assert_eq!(
            user_release_many(&mut pool, "c", "s", "t", TXG),
            Err(Error::DatasetNotFound)
        );

        // 4. A missing head is `DatasetNotFound`.
        assert_eq!(
            user_release_many(&mut pool, "nope", "s", "t", TXG),
            Err(Error::DatasetNotFound)
        );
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

        pool.destroy_dataset("vol", TXG, false, false)
            .expect("destroy");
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
            pool.destroy_dataset("tank", TXG, false, false),
            Err(Error::NotPermitted)
        ));
        assert!(matches!(
            pool.destroy_dataset("tank", TXG, true, false),
            Err(Error::NotPermitted)
        ));

        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;

        // A held dataset (C `dsl_destroy_head_check` → `EBUSY`), then the
        // release clears the gate.
        user_hold(&mut pool, dsobj, "h", 1, TXG).expect("hold");
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ));
        user_release(&mut pool, dsobj, "h", TXG).expect("release");

        // Children without `-r` (C `zfs_dataset_destroy` → `EBUSY`).
        pool.create_dataset("a/b", TXG).expect("a/b");
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert!(pool.dataset_by_name("tank/a/b").is_some());

        // Unknown / malformed.
        assert!(matches!(
            pool.destroy_dataset("nope", TXG, false, false),
            Err(Error::DatasetNotFound)
        ));
        assert!(matches!(
            pool.destroy_dataset("a//b", TXG, false, false),
            Err(Error::InvalidArgument)
        ));
        // The release cleared the hold, so now the leaf is destroyable.
        pool.destroy_dataset("a/b", TXG, false, false)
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
        pool.destroy_dataset("a", TXG, true, false)
            .expect("destroy -r");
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

    #[test]
    fn inconsistent_dataset_with_resume_state_is_kept_on_open() {
        // C `dsl_destroy_inconsistent`: a `DS_IS_INCONSISTENT` dataset that
        // carries a resumable-receive state is a resumable receive paused
        // mid-stream — it is kept (not reclaimed) so `zfs send -t` +
        // `zfs receive` can resume it. The sweep must not destroy it.
        use crate::resume::ResumeToken;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("partial", TXG).expect("partial");
        let dsobj = pool.dataset_by_name("tank/partial").expect("partial").dsobj;
        let ds = pool.dataset_mut(dsobj).expect("partial");
        ds.ds.set_inconsistent(true);
        ds.set_resume_state(ResumeToken {
            object: Some(777),
            offset: Some(512),
            bytes: Some(4096),
            to_guid: Some(1234),
            to_name: Some("tank/partial".to_string()),
            ..ResumeToken::default()
        });
        pool.write_dataset(dsobj, TXG).expect("persist");
        let _sb = pool.close();

        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        // The dataset survives the sweep, still inconsistent, still carrying
        // its resume state (the resumable-receive continuation point).
        let kept = pool2.dataset_by_name("tank/partial").expect("kept");
        assert!(kept.ds.is_inconsistent());
        assert!(kept.has_resume_receive_state());
        assert_eq!(kept.resume_state().map(|t| t.object), Some(Some(777)));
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

    // -- K9 Work Item C: the A→B import (C MOS root → superblock) --------

    #[test]
    fn c_root_superblock_reconstructs_the_object_registry() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (pool, root) = new_layout_pool(mem.clone());
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let (sb, _space_map_objs, _ms_array, _log_sm_objs) = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("c root sb");

        // The reconstructed object set is exactly the MOS registry the pool
        // wrote (the dnode array packs one slot per allocated object).
        let want = pool
            .sb()
            .objset(MOS_OBJSET_ID)
            .expect("the MOS")
            .objects
            .keys()
            .copied()
            .collect::<alloc::collections::BTreeSet<_>>();
        let got = sb
            .objset(MOS_OBJSET_ID)
            .expect("the MOS")
            .objects
            .keys()
            .copied()
            .collect::<alloc::collections::BTreeSet<_>>();
        assert_eq!(got, want);
        assert_eq!(sb.next_objset_id, *want.iter().max().unwrap() + 1);

        // The C view addresses every record inside its dnode-array block
        // (slot < 32, a non-hole block pointer).
        for objid in want.iter() {
            let (bp, slot) = *sb
                .c_views
                .get(&(MOS_OBJSET_ID, *objid))
                .expect("a c view per object");
            assert!(!bp.is_hole(), "obj {objid}: a live array block");
            assert!(slot < 32, "obj {objid}: slot within the 16 KiB block");
        }
    }

    #[test]
    fn import_seeds_next_id_from_holes() {
        // G4 (C `dmu_object_alloc` reuses holes left by freed objects): C
        // creates three objects (ids 1, 2, 3), frees the middle one (id 2) and
        // exports — the low run is now {1, 3} with a **hole** at 2. OxideFS's
        // import must seed the next id at that hole (2), not at `max + 1`
        // (4): the old `max + 1` seed skipped the id C would hand out.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));

        const L0: u64 = 1 << 14; // 16 KiB dnode-array block

        // One level-0 dnode-array block (flat id 0): live records at slots 1
        // and 3 (objids 1 and 3 — here `objid = flat_block_id * 32 + slot` =
        // slot); slot 2 (objid 2) is a free slot — the freed middle object.
        let off = pool
            .sb
            .alloc_block(L0)
            .expect("alloc the dnode-array block");
        let mut block = vec![0u8; L0 as usize];
        for slot in [1u64, 3] {
            let mut dn = DnodePhys::zeroed();
            dn.dn_type = ot::DNODE; // a live record (non-zero type)
            let rec = dn.to_bytes();
            let o = (slot as usize) * DNODE_MIN_SIZE;
            block[o..o + DNODE_MIN_SIZE].copy_from_slice(&rec);
        }
        let l0_bp = pool
            .write_plain_block(
                L0,
                [off, 0, 0],
                ot::DNODE,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, 0),
                &block,
                TXG,
            )
            .expect("write the dnode-array block");

        // Meta dnode: a single level-0 block (flat id 0), highest live block 0.
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.set_dblksz(L0);
        meta.dn_nlevels = 1;
        meta.dn_nblkptr = 1;
        meta.dn_maxblkid = 0;
        meta.set_blkptr(0, l0_bp);
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        os_phys.os_type = 1; // DMU_OST_META
        let root_off = pool
            .sb
            .alloc_block(OBJSET_PHYS_SIZE_V3 as u64)
            .expect("alloc the root");
        let root_bp = pool
            .write_plain_block(
                OBJSET_PHYS_SIZE_V3 as u64,
                [root_off, 0, 0],
                ot::OBJSET,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &os_phys.to_bytes(),
                TXG,
            )
            .expect("write the root");

        let (sb, _smos, _msa, _log_sm) = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            root_bp,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("the c root");
        let got: alloc::collections::BTreeSet<u64> = sb
            .objset(MOS_OBJSET_ID)
            .expect("the MOS")
            .objects
            .keys()
            .copied()
            .collect();
        assert_eq!(
            got,
            alloc::collections::BTreeSet::from([1u64, 3]),
            "the two live records, with the freed middle id (2) as a hole"
        );
        // G4: the next id is the **hole** (2), not `max + 1` (4).
        assert_eq!(
            sb.next_objset_id, 2,
            "the freed middle id is re-seeded (G4)"
        );
        assert_eq!(
            sb.next_objset_id,
            crate::dmu::space::next_free_id(&got),
            "lowest-free, matching C dmu_object_alloc"
        );
    }

    #[test]
    fn c_data_objset_registry_is_dense_over_sparse_leaves() {
        // O6 regression: a C dataset's dnode array is **sparse** — C frees a
        // level-0 leaf without shifting the rest, leaving holes between live
        // leaves. The registry must map `objid = leaf-index * 32 + slot` using
        // the leaf's *original* index, not its position in a hole-filtered
        // list. The O6 bar hit exactly this: leaves at indices 0/1/4/8 with
        // holes at 2/3/5/6/7 misregistered object 128 (block 4) as 64 and
        // object 256 (block 8) as 96, so `os.dnode(128)` / `os.dnode(256)`
        // returned `NotFound` ("no such file or directory") while the objects
        // in the first two contiguous blocks (2, 34) read fine.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));

        const DSOBJ: u64 = 100; // a synthetic data-objset id (distinct from the MOS)
        const LEAF: u64 = 1 << 14; // 16 KiB dnode-array block (32 slots)
        const L1: u64 = 1 << 14; // 16 KiB level-1 block (128 leaf slots)

        // Leaf block **index 0**: one live record at slot 1 (objid 0*32+1 = 1).
        let off0 = pool.sb.alloc_block(LEAF).expect("alloc leaf 0");
        let mut blk0 = vec![0u8; LEAF as usize];
        let mut d0 = DnodePhys::zeroed();
        d0.dn_type = ot::ZNODE; // a live record (non-zero type)
        blk0[DNODE_MIN_SIZE..2 * DNODE_MIN_SIZE].copy_from_slice(&d0.to_bytes());
        let bp0 = pool
            .write_plain_block(
                LEAF,
                [off0, 0, 0],
                ot::DNODE,
                0,
                Zbookmark::from_parts(DSOBJ, 0, 0, 0),
                &blk0,
                TXG,
            )
            .expect("write leaf 0");

        // Leaf block **index 4**: one live record at slot 0 (objid 4*32+0 = 128).
        let off4 = pool.sb.alloc_block(LEAF).expect("alloc leaf 4");
        let mut blk4 = vec![0u8; LEAF as usize];
        let mut d4 = DnodePhys::zeroed();
        d4.dn_type = ot::ZNODE;
        blk4[0..DNODE_MIN_SIZE].copy_from_slice(&d4.to_bytes());
        let bp4 = pool
            .write_plain_block(
                LEAF,
                [off4, 0, 0],
                ot::DNODE,
                0,
                Zbookmark::from_parts(DSOBJ, 0, 0, 4),
                &blk4,
                TXG,
            )
            .expect("write leaf 4");

        // Level-1 block: leaf blkptrs at indices 0 and 4 live, **holes at 1,2,3**
        // (and 5..127) — the sparse shape. A hole-filtered walk would collapse
        // leaf 4 onto index 1 and misregister its object as 32, not 128.
        let off1 = pool.sb.alloc_block(L1).expect("alloc level-1");
        let mut l1 = vec![0u8; L1 as usize];
        let bs = mem::size_of::<BlkPtrRaw>();
        l1[0..bs].copy_from_slice(&blkptr_raw_to_bytes(&bp0.to_raw()));
        l1[4 * bs..5 * bs].copy_from_slice(&blkptr_raw_to_bytes(&bp4.to_raw()));
        let l1_bp = pool
            .write_plain_block(
                L1,
                [off1, 0, 0],
                ot::DNODE,
                1,
                Zbookmark::from_parts(DSOBJ, 0, 1, 0),
                &l1,
                TXG,
            )
            .expect("write level-1");

        // Meta dnode: `dn_nlevels == 2` single chain (slot 0 → the level-1
        // block), `dn_maxblkid == 4` (leaf 4 is the highest live leaf).
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.dn_nlevels = 2;
        meta.dn_nblkptr = 1;
        meta.dn_maxblkid = 4;
        meta.dn_indblkshift = (L1.trailing_zeros()) as u8; // log2(16 KiB) = 14
        meta.set_blkptr(0, l1_bp);
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        os_phys.os_type = 2; // DMU_OST_ZFS
        let root_off = pool
            .sb
            .alloc_block(OBJSET_PHYS_SIZE_V3 as u64)
            .expect("alloc the data root");
        let root_bp = pool
            .write_plain_block(
                OBJSET_PHYS_SIZE_V3 as u64,
                [root_off, 0, 0],
                ot::OBJSET,
                0,
                Zbookmark::from_parts(DSOBJ, 0, DATA_ROOT_LV, 0),
                &os_phys.to_bytes(),
                TXG,
            )
            .expect("write the data root");

        // The registry is a view over the C dnode array: object ids at their
        // *true* leaf indices (dense), never the hole-filtered enumeration.
        let (rec, c_views, _offs) =
            c_data_objset(&arc(), &exec, TXG, DSOBJ, root_bp).expect("c_data_objset");
        let got: alloc::collections::BTreeSet<u64> = rec.objects.keys().copied().collect();
        assert_eq!(
            got,
            alloc::collections::BTreeSet::from([1u64, 128]),
            "leaf 4's object is 128 (4*32+0), not the collapsed 32 (1*32+0)"
        );
        assert!(
            c_views.contains_key(&(DSOBJ, 1)) && c_views.contains_key(&(DSOBJ, 128)),
            "a per-dataset C-view names each record's true array slot"
        );
    }

    #[test]
    fn c_import_accepts_a_log_spacemap_unflushed_object() {
        // G5 (C `log_spacemap` feature — the deferred `ms_unflushed_phys`
        // surface). When a C pool has the `log_spacemap` feature active it
        // carries extra MOS state OxideFS does not write or consume:
        //   (a) a log-space-map ZAP in the MOS (C `DMU_POOL_LOG_SPACEMAP_ZAP`,
        //       keyed `<txg, log-space-map object>`);
        //   (b) a per-vdev `ms_unflushed_phys` **object** — a
        //       `DMU_OTN_UINT64_METADATA` array holding each metaslab's
        //       `msp_unflushed_txg` — addressed from the vdev top ZAP (C
        //       `VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS`, `metaslab.c:
        //       metaslab_update_ondisk_flush_data`).
        // C flushes these into the main space maps on sync and **destroys**
        // them on export (`spa_unload_log_sm_flush_all`, `spa.c`), so the main
        // space maps remain the durable truth.
        //
        // OxideFS's A→B import reads the MOS dnode array to build the object
        // registry but **never decodes** the unflushed object's body (the
        // per-metaslab txg array) — it accepts the object by id alone. This
        // test pins that: a C MOS carrying the unflushed object (with a live
        // body block) imports cleanly, the object lands in the registry, and
        // the next-id seed is still the lowest-free hole (G4) — i.e. the
        // accepted-but-unread object does not perturb the allocator state.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));

        const L0: u64 = 1 << 14; // 16 KiB dnode-array block

        // The unflushed object's body — the per-metaslab `msp_unflushed_txg`
        // array (C: 8 bytes per metaslab, one LE u64 each). Two metaslabs,
        // last flushed at txg 5 and 7 respectively. OxideFS never reads this;
        // it is present to prove import accepts the object without decoding
        // its content (the `DMU_OTN_UINT64_METADATA` object's data block).
        const UNFLUSHED_BODY: u64 = MIN_BLKSIZE; // 512 (C `SPA_OLD_MAXBLOCKSIZE`)
        let body_off = pool
            .sb
            .alloc_block(UNFLUSHED_BODY)
            .expect("alloc the unflushed body block");
        let mut body = vec![0u8; UNFLUSHED_BODY as usize];
        body[0..8].copy_from_slice(&5u64.to_le_bytes()); // metaslab 0: txg 5
        body[8..16].copy_from_slice(&7u64.to_le_bytes()); // metaslab 1: txg 7
        let unflushed_body_bp = pool
            .write_plain_block(
                UNFLUSHED_BODY,
                [body_off, 0, 0],
                ot::OBJECT_ARRAY, // stands in for C `DMU_OTN_UINT64_METADATA`
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 4, 0, 0),
                &body,
                TXG,
            )
            .expect("write the unflushed body");

        // One level-0 dnode-array block (flat id 0):
        //   slot 1 — an ordinary MOS object (a live dnode record);
        //   slot 4 — the `ms_unflushed_phys` object (a live dnode record whose
        //            body block holds the per-metaslab txg array).
        // Slots 2 and 3 are free — the holes the next-id seed must see.
        let off = pool
            .sb
            .alloc_block(L0)
            .expect("alloc the dnode-array block");
        let mut block = vec![0u8; L0 as usize];

        // Slot 1: an ordinary object (the registry walk reads only the record,
        // not the body, so no data block is needed here).
        {
            let mut dn = DnodePhys::zeroed();
            dn.dn_type = ot::OBJECT_ARRAY; // a live record (non-zero type)
            let rec = dn.to_bytes();
            let o = (1usize) * DNODE_MIN_SIZE;
            block[o..o + DNODE_MIN_SIZE].copy_from_slice(&rec);
        }

        // Slot 4: the `ms_unflushed_phys` object — a valid dnode (body block
        // + blkptr) whose content OxideFS accepts but never decodes.
        {
            let mut dn = DnodePhys::zeroed();
            dn.dn_type = ot::OBJECT_ARRAY; // live record (C DMU_OTN_UINT64_METADATA)
            dn.set_dblksz(UNFLUSHED_BODY);
            dn.dn_nlevels = 1;
            dn.dn_nblkptr = 1;
            dn.dn_maxblkid = 0;
            dn.set_blkptr(0, unflushed_body_bp);
            let rec = dn.to_bytes();
            let o = (4usize) * DNODE_MIN_SIZE;
            block[o..o + DNODE_MIN_SIZE].copy_from_slice(&rec);
        }

        let l0_bp = pool
            .write_plain_block(
                L0,
                [off, 0, 0],
                ot::DNODE,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, 0),
                &block,
                TXG,
            )
            .expect("write the dnode-array block");

        // Meta dnode: a single level-0 block (flat id 0), highest live block 0.
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.set_dblksz(L0);
        meta.dn_nlevels = 1;
        meta.dn_nblkptr = 1;
        meta.dn_maxblkid = 0;
        meta.set_blkptr(0, l0_bp);
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        os_phys.os_type = 1; // DMU_OST_META
        let root_off = pool
            .sb
            .alloc_block(OBJSET_PHYS_SIZE_V3 as u64)
            .expect("alloc the root");
        let root_bp = pool
            .write_plain_block(
                OBJSET_PHYS_SIZE_V3 as u64,
                [root_off, 0, 0],
                ot::OBJSET,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &os_phys.to_bytes(),
                TXG,
            )
            .expect("write the root");

        // The A→B import: accepts the unflushed object without decoding it.
        let (sb, _smos, _msa, _log_sm) = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            root_bp,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("import accepts the unflushed object");
        let got: alloc::collections::BTreeSet<u64> = sb
            .objset(MOS_OBJSET_ID)
            .expect("the MOS")
            .objects
            .keys()
            .copied()
            .collect();
        assert_eq!(
            got,
            alloc::collections::BTreeSet::from([1u64, 4]),
            "the ordinary object (1) and the accepted unflushed object (4)"
        );
        // G4: the next id is the **lowest-free** hole (2), unaffected by the
        // accepted-but-unread unflushed object at 4 — the deferred state does
        // not perturb the allocator seed.
        assert_eq!(
            sb.next_objset_id, 2,
            "lowest-free, unchanged by the accepted unflushed object"
        );
        assert_eq!(
            sb.next_objset_id,
            crate::dmu::space::next_free_id(&got),
            "lowest-free, matching C dmu_object_alloc"
        );
    }

    #[test]
    fn open_from_c_root_roundtrips_the_datasets() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (_pool, root) = new_layout_pool(mem.clone());
        // A B→A-created pool has no OxideFS superblock blob (item 2: `persist`
        // is a no-op for a C-model pool), so the open's `read_superblock` fails
        // into the C fallback path naturally. (`kill_superblock` zeroing the
        // blob region is now harmful: the C data is allocated from asize 0 up,
        // so that region is live C-MOS, not an absent superblock.)

        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("open_from_c_root");
        let names = pool
            .datasets
            .values()
            .map(|d| d.name.clone())
            .collect::<alloc::collections::BTreeSet<_>>();
        // The full NEW-layout graph, read through the C dnode-array view:
        // the pool (root) + the $ORIGIN head + the origin snap.
        assert_eq!(
            names,
            alloc::collections::BTreeSet::from([
                "tank".to_string(),
                "$ORIGIN".to_string(),
                "$ORIGIN@$ORIGIN".to_string(),
            ])
        );
        assert!(pool.root_dsobj > 0, "the root dataset is found");
    }

    // -- A→B log-spacemap import (C `com.delphix:log_spacemap` replay) ------
    //
    // The A→B write-leg fix: a C-created pool carries per-txg log space maps
    // (the pool dir's `com.delphix:log_spacemap_zap` ZAP + the top ZAP's
    // `ms_unflushed` array) recording the deltas C had not yet folded into the
    // metaslab space maps. Importing such a pool must replay those logs (C
    // `spa_ld_log_sm_cb`); the old import ignored them and the first write
    // panicked `metaslab free: region must be allocated: NoSpaceLeft`.
    //
    // The B→A pool already names all three anchors (wired at create, K9 steps
    // 1–3): `log_spacemap_zap` (33), the top ZAP (35) and its `ms_unflushed`
    // object (38). These tests add log state to a real pool and exercise the
    // import plumbing end to end.

    /// Log run geometry in **bytes** (the unit-independent truth), derived
    /// from the pool's named parameters: one `2^ASHIFT` block at 4 MiB (the
    /// skip-rule test adds a second one at 6 MiB). The positions are
    /// 4 MiB multiples, so they stay valid for any ashift.
    const LOG_RUN: u64 = 1 << ASHIFT;
    const LOG_POS_A: u64 = 4 << 20;
    const LOG_POS_B: u64 = 6 << 20;
    /// C's log-space-map unit in bytes (`SPA_MINBLOCKSHIFT`, fixed by the
    /// on-disk entry encoding, independent of the metaslab's ashift).
    const LOG_UNIT: u64 = 1 << 9;

    /// Add C log-spacemap state to a B→A pool's durable MOS: one log space-map
    /// object per `logs` entry (the body is the packed one-word entries, the
    /// bonus is the `SpaceMapPhys` header), a `com.delphix:log_spacemap_zap`
    /// ZAP entry `{hex txg -> object}`, and the top ZAP's `ms_unflushed` array
    /// (metaslab 0's txg = `unflushed_txg`). Returns the log object ids.
    ///
    /// `logs` is `[(txg, [(offset_bytes, run_bytes, typ)])]` — the entry
    /// fields in bytes with absolute vdev offsets (the test-side truth),
    /// converted to 512-byte units (C's log-map `sm_shift = SPA_MINBLOCKSHIFT`)
    /// and packed into the one-word form
    /// `|0| offset(47)@16 | type(1)@15 | run-1(15)@0`.
    fn add_log_state(
        pool: &mut DslPool,
        unflushed_txg: u64,
        logs: &[(u64, Vec<(u64, u64, MapType)>)],
    ) -> Vec<u64> {
        // The log space-map objects (body + `SpaceMapPhys` bonus).
        let log_objs: Vec<u64> = {
            let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
                .expect("open the MOS (log objects)");
            let mut objs = Vec::new();
            for &(_txg, ref entries) in logs {
                let mut body = Vec::new();
                for &(offset, run, typ) in entries {
                    let off_units = offset / LOG_UNIT;
                    let run_units = run / LOG_UNIT;
                    let w = (off_units << 16) | (typ.bits() << 15) | (run_units - 1);
                    body.extend_from_slice(&w.to_le_bytes());
                }
                let id = mos.next_object();
                let phys = SpaceMapPhys {
                    smp_object: id,
                    smp_length: body.len() as u64,
                    ..SpaceMapPhys::zeroed()
                };
                let header = phys.to_bytes_v0();
                mos.create_object(
                    id,
                    SPACE_MAP_BLOCKSIZE,
                    ot::SPACE_MAP,
                    ot::SPACE_MAP_HEADER,
                    &header,
                    TXG,
                    &pool.exec,
                )
                .expect("create the log object");
                // The entry words, padded to the object's 128 KiB data block.
                let mut padded = vec![0u8; SPACE_MAP_BLOCKSIZE as usize];
                padded[..body.len()].copy_from_slice(&body);
                write_full_blocks(
                    &mut mos,
                    &pool.arc,
                    &pool.exec,
                    id,
                    &padded,
                    SPACE_MAP_BLOCKSIZE as usize,
                    TXG,
                )
                .expect("write the log body");
                objs.push(id);
            }
            pool.sb = mos.close();
            objs
        };
        // The log ZAP: `{hex txg -> log object}` (C `zap_add_int_key`).
        {
            let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
            let mut zap = Zap::open(
                pool.sb.clone(),
                MOS_OBJSET_ID,
                test_zaps().log_spacemap_zap,
                &io,
            )
            .expect("open the log ZAP");
            for (i, (log_txg, _)) in logs.iter().enumerate() {
                zap.update(format!("{:x}", log_txg).as_bytes(), log_objs[i], &io)
                    .expect("add the log ZAP entry");
            }
            pool.sb = zap.close();
        }
        // The `ms_unflushed` array: metaslab 0's txg = `unflushed_txg` (C
        // `metaslab_update_ondisk_flush_data` — one LE u64 per metaslab).
        {
            let mut mos = Objset::open(pool.sb.clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
                .expect("open the MOS (unflushed array)");
            let mut body = vec![0u8; OLD_MAXBLOCKSIZE as usize];
            body[0..8].copy_from_slice(&unflushed_txg.to_le_bytes());
            mos.write(
                test_zaps().ms_unflushed,
                0,
                body,
                TXG,
                &pool.arc,
                &pool.exec,
            )
            .expect("write the unflushed array");
            pool.sb = mos.close();
        }
        log_objs
    }

    /// A→B import of a C pool that carries log-spacemap state: importing the
    /// log pool (the top ZAP addressable) must replay the non-empty log onto
    /// the base maps (the A→B write-leg fix), whereas an identical pool C has
    /// not crashed into (no log state) imports with the same run free.
    #[test]
    fn import_replays_c_log_spacemaps() {
        // The baseline: an identical C pool with no log state (a clean C
        // export — an empty `log_spacemap_zap` and an all-zero `ms_unflushed`
        // array). Its 4 MiB run is free, so the contrast isolates the replay.
        let base_mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (base_pool, base_root) = new_layout_pool(base_mem.clone());
        let base_ms_array = base_pool.metaslab_array_obj();
        // The log pool: one `2^ashift` block ALLOC at 4 MiB, unflushed at
        // txg 2 (a log at txg 2 — applied by C's skip rule; `log_txg <
        // unflushed_txg` is the only skip, and 2 < 2 is false).
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _) = new_layout_pool(mem.clone());
        add_log_state(
            &mut pool,
            2,
            &[(2, vec![(LOG_POS_A, LOG_RUN, MapType::Alloc)])],
        );
        pool.mos_dirty = true;
        pool.sync(TXG).expect("sync (re-pack the C-visible MOS)");
        let new_root = pool.last_mos_root().expect("the re-packed root");
        let ms_array = pool.metaslab_array_obj();

        // Baseline import: the top ZAP is addressable, but the log ZAP is
        // empty and the unflushed array all-zero → no log to replay → the
        // 4 MiB run stays free.
        let base = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(base_mem.clone())),
            TXG,
            base_root,
            VDEV,
            Some(ASHIFT),
            None,
            base_ms_array,
            Some(test_zaps().top_zap),
        )
        .expect("baseline import (no log state)");
        let base_g = base
            .sb()
            .c_space
            .as_ref()
            .expect("a C-model pool installs a space allocator");
        assert!(
            !base_g.is_allocated(LOG_POS_A),
            "the no-log baseline's run stays free"
        );

        // Replayed import: the top ZAP names the log state → the 4 MiB ALLOC
        // is applied (the A→B import fix).
        let replay = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            Some(test_zaps().top_zap),
        )
        .expect("import (log replayed)");
        let g = replay
            .sb()
            .c_space
            .as_ref()
            .expect("a C-model pool installs a space allocator");
        assert!(
            g.is_allocated(LOG_POS_A),
            "the replayed run is now allocated (the A→B import fix)"
        );
    }

    /// The replay's skip rule (C `spa_ld_log_sm_cb`): a log strictly before a
    /// metaslab's unflushed txg is not re-applied (it is already folded into
    /// that metaslab's space map), but a log at the unflushed txg is. Without
    /// the unflushed array (top ZAP absent) there is nothing to skip, so every
    /// log is applied.
    #[test]
    fn import_skips_logs_before_unflushed_txg() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _) = new_layout_pool(mem.clone());
        // Unflushed txg 5: a log at txg 2 (4 MiB, before → skipped once the
        // unflushed array is read) and a log at txg 5 (6 MiB, at the unflushed
        // txg → applied either way).
        add_log_state(
            &mut pool,
            5,
            &[
                (2, vec![(LOG_POS_A, LOG_RUN, MapType::Alloc)]),
                (5, vec![(LOG_POS_B, LOG_RUN, MapType::Alloc)]),
            ],
        );
        pool.mos_dirty = true;
        pool.sync(TXG).expect("sync (re-pack the C-visible MOS)");
        let new_root = pool.last_mos_root().expect("the re-packed root");
        let ms_array = pool.metaslab_array_obj();

        // No unflushed array (top ZAP absent): every log is applied, so both
        // the txg-2 (4 MiB) and txg-5 (6 MiB) runs are allocated.
        let base = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("import (no unflushed array — all logs applied)");
        let base_g = base.sb().c_space.as_ref().expect("a space allocator");
        let base_alloc = base_g.alloc_space();
        assert!(
            base_g.is_allocated(LOG_POS_A),
            "the txg-2 run is applied (no unflushed array to skip it)"
        );
        assert!(base_g.is_allocated(LOG_POS_B), "the txg-5 run is applied");

        // Unflushed array present (top ZAP): the txg-2 log (before the
        // unflushed txg 5) is skipped, but the txg-5 log (at the unflushed
        // txg) is applied.
        let replay = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            Some(test_zaps().top_zap),
        )
        .expect("import (unflushed array read)");
        let g = replay.sb().c_space.as_ref().expect("a space allocator");
        assert!(
            !g.is_allocated(LOG_POS_A),
            "the txg-2 run (before the unflushed txg) stays free — C's skip rule"
        );
        assert!(
            g.is_allocated(LOG_POS_B),
            "the txg-5 run (at the unflushed txg) is applied"
        );
        assert_eq!(
            base_alloc - g.alloc_space(),
            LOG_RUN,
            "skipping the txg-2 run leaves exactly one 2^ashift block less allocated"
        );
    }

    /// The C import invariant (`spa_ld_log_sm_metadata`): a metaslab whose
    /// unflushed txg is non-zero but has no log at that txg fails the import.
    #[test]
    fn import_fails_when_unflushed_txg_has_no_log() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _) = new_layout_pool(mem.clone());
        // Unflushed txg 5, but the only log is at txg 2 → invariant violated.
        add_log_state(
            &mut pool,
            5,
            &[(2, vec![(LOG_POS_A, LOG_RUN, MapType::Alloc)])],
        );
        pool.mos_dirty = true;
        pool.sync(TXG).expect("sync (re-pack the C-visible MOS)");
        let new_root = pool.last_mos_root().expect("the re-packed root");
        let ms_array = pool.metaslab_array_obj();

        let res = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            Some(test_zaps().top_zap),
        );
        assert!(
            matches!(res, Err(Error::Corrupt)),
            "an unflushed txg with no matching log fails the import (C ENOENT)"
        );
    }

    /// After a replayed import, `sync` neutralizes the log (empties the body,
    /// zeros `smp_length`) and folds the replayed run into the base space maps
    /// exactly once — a re-import then reads the folded state and finds the
    /// (now empty) log to be a no-op: no double-apply of the run, and no
    /// re-handing-out of the bytes it occupies.
    #[test]
    fn sync_neutralizes_replayed_logs_and_reimport_is_stable() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _) = new_layout_pool(mem.clone());
        let log_obj = add_log_state(
            &mut pool,
            2,
            &[(2, vec![(LOG_POS_A, LOG_RUN, MapType::Alloc)])],
        )
        .into_iter()
        .next()
        .expect("one log object");
        pool.mos_dirty = true;
        pool.sync(TXG).expect("sync (re-pack the C-visible MOS)");
        let new_root = pool.last_mos_root().expect("the re-packed root");
        let ms_array = pool.metaslab_array_obj();

        // Replayed: the 4 MiB run is allocated.
        let mut replay = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            Some(test_zaps().top_zap),
        )
        .expect("replayed import");
        let replay_alloc = replay
            .sb()
            .c_space
            .as_ref()
            .expect("a space allocator")
            .alloc_space();
        assert!(
            replay
                .sb()
                .c_space
                .as_ref()
                .expect("a space allocator")
                .is_allocated(LOG_POS_A),
            "the replayed run is allocated"
        );

        // `sync` neutralizes the log (empty body, `smp_length == 0`) and folds
        // the run into the base space maps.
        replay
            .sync(TXG)
            .expect("sync (neutralize the replayed log)");

        // The log object's bonus now carries `smp_length == 0`.
        let bonus = {
            let mut mos = Objset::open(
                replay.sb.clone(),
                &replay.arc,
                MOS_OBJSET_ID,
                TXG,
                &replay.exec,
            )
            .expect("open the MOS (bonus check)");
            let b = mos
                .bonus(log_obj, &replay.arc, TXG, &replay.exec)
                .expect("read the log bonus");
            replay.sb = mos.close();
            b
        };
        let phys = SpaceMapPhys::from_bytes(&bonus).expect("parse the log bonus");
        assert_eq!(
            phys.smp_length, 0,
            "the neutralized log's body is emptied (smp_length == 0)"
        );

        // Re-import from the post-sync root: the (now empty) log is a no-op
        // and the run (folded into the base maps at sync) stays allocated —
        // applied exactly once, neither double-applied nor freed.
        let reimport = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            replay.last_mos_root().expect("the post-sync root"),
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            Some(test_zaps().top_zap),
        )
        .expect("re-import (post-sync)");
        let rg = reimport.sb().c_space.as_ref().expect("a space allocator");
        assert!(
            rg.is_allocated(LOG_POS_A),
            "the folded run stays allocated (applied exactly once, not freed)"
        );
        assert!(
            rg.alloc_space() >= replay_alloc,
            "the re-import is stable — no loss of the folded run"
        );
    }

    // -- C props-ZAP load (C `dsl_dataset_hold_obj` property restore) ------
    //
    // C keeps `mountpoint` / `refquota` / `refreservation` / `quota` / … in the
    // dataset's props ZAP (`dsl_dataset.c:688` → `dsl_prop_get_ds`), not in the
    // ds/dd bonuses. The import must load that ZAP into `DslDataset::props` —
    // this pins the `mountpoint` value, the `refquota` AVAIL cap, the
    // `$hasrecvd` sentinel, and the `Local` / `Received` / `Inherited` source
    // resolution that a C `zfs get` / `zfs list` reads.

    #[test]
    fn c_props_zap_loads_mountpoint_refquota_and_sources() {
        // The `8 MiB` `VDEV` leaves no free AVAIL after the pool's own
        // metadata (base ≈ size/2 < accounted used), so the `refquota` cap
        // would be trivially satisfied. A `64 MiB` pool leaves plenty of
        // headroom, making the cap genuinely binding.
        const BIG_VDEV: u64 = 64 << 20;
        let mem = Arc::new(Mutex::new(vec![0u8; BIG_VDEV as usize]));
        let (mut pool, _root) = new_layout_pool_of(mem.clone(), BIG_VDEV);
        pool.sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");

        // `data` carries the props; `data/child` only inherits; `norefcap` is
        // the AVAIL baseline (no `refquota`).
        pool.create_dataset("data", TXG)
            .expect("create the dataset");
        pool.create_dataset("data/child", TXG)
            .expect("create the child");
        pool.create_dataset("norefcap", TXG)
            .expect("create the baseline");
        let data_dsobj = pool
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;

        // A NEW-layout dataset allocates an (empty) props ZAP; write C-style
        // entries into it through the pool's ARC / executor (so the sync
        // below flushes them durably) — the shape C's `dsl_dataset_hold_obj`
        // restores on a `zpool import`.
        let props_zapobj = pool
            .dataset(data_dsobj)
            .expect("the dataset")
            .dd
            .dd_props_zapobj;
        assert_ne!(
            props_zapobj, 0,
            "a NEW-layout dataset allocates a props ZAP"
        );
        let refquota: u64 = 1u64 << 20; // 1 MiB — comfortably below the pool's free space
        pool.sb = {
            let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
            let mut zap =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, props_zapobj, &io).expect("open");
            // A local `mountpoint` (byte string, C's string-prop shape).
            zap.update_raw(b"mountpoint", b"/mnt/data", 1, 9, &io)
                .expect("local mountpoint");
            // `refquota` (8-byte LE int, C's integer-prop shape).
            zap.update_raw(b"refquota", &refquota.to_le_bytes(), 8, 1, &io)
                .expect("refquota");
            // A received `quota` (no local quota → the received value is effective).
            zap.update_raw(b"quota$recvd", &(8u64 << 20).to_le_bytes(), 8, 1, &io)
                .expect("received quota");
            // The `$hasrecvd` sentinel (a throwaway 8-byte 0, C `zfs receive`).
            zap.update_raw(b"$hasrecvd", &[0u8; 8], 8, 1, &io)
                .expect("$hasrecvd");
            zap.close()
        };
        pool.sync(TXG).expect("sync (persist the props ZAP)");
        let new_root = pool.last_mos_root().expect("a refreshed MOS root");

        // The re-import (C `zpool import` + `zfs list`): the props ZAP is
        // loaded into the datasets' `DslProps` (C `dsl_dataset_hold_obj`).
        let exec2 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec2,
            TXG,
            new_root,
            BIG_VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("open_from_c_root");

        let data_dsobj = pool2
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;
        let child_dsobj = pool2
            .dataset_by_name("tank/data/child")
            .expect("the child")
            .dsobj;
        let base_dsobj = pool2
            .dataset_by_name("tank/norefcap")
            .expect("the baseline")
            .dsobj;
        let data = pool2.dataset(data_dsobj).expect("the dataset");

        // (1) The local `mountpoint` (byte string) loaded from the ZAP.
        assert_eq!(
            data.props.get("mountpoint"),
            Ok(DslPropValue::Str("/mnt/data".to_string()))
        );
        // (2) `refquota` loaded as an integer.
        assert_eq!(data.props.get_integer("refquota"), Ok(refquota));
        // (3) The `$hasrecvd` sentinel is recognized (the dataset "has received").
        assert!(data.props.hasrecvd(), "the $hasrecvd sentinel is set");

        // (4) `refquota` caps the AVAIL (C `dsl_get_available`: `min(dir,
        // refquota - referenced)`); the baseline (no `refquota`) is strictly
        // higher, so the cap is binding.
        let capped = pool2.dataset_available(data_dsobj);
        let baseline = pool2.dataset_available(base_dsobj);
        assert!(
            capped <= refquota,
            "refquota caps the AVAIL (capped {capped} <= refquota {refquota})"
        );
        assert!(
            capped < baseline,
            "the refquota cap is binding (capped {capped} < baseline {baseline})"
        );

        // (5) Source resolution (C `dsl_prop_get_ds` / `dsl_prop_get_dd`):
        //     - `Local`: the target's own `mountpoint` record.
        let (value, source, origin) =
            crate::dsl::prop::prop_resolve_chain(&pool2, data_dsobj, "mountpoint")
                .expect("mountpoint");
        assert_eq!(value, DslPropValue::Str("/mnt/data".to_string()));
        assert_eq!(source, DslPropSource::Local);
        assert_eq!(origin, None);
        //     - `Received`: no local `quota`, a `quota$recvd` record.
        let (value, source, origin) =
            crate::dsl::prop::prop_resolve_chain(&pool2, data_dsobj, "quota").expect("quota");
        assert_eq!(value, DslPropValue::Int(8u64 << 20));
        assert_eq!(source, DslPropSource::Received);
        assert_eq!(origin, None);
        //     - `Inherited`: the child carries no `mountpoint` record, so it
        //       resolves to the parent's local `mountpoint`.
        let (value, source, origin) =
            crate::dsl::prop::prop_resolve_chain(&pool2, child_dsobj, "mountpoint")
                .expect("child mountpoint");
        assert_eq!(value, DslPropValue::Str("/mnt/data".to_string()));
        assert_eq!(source, DslPropSource::Inherited);
        assert_eq!(origin, Some("tank/data".to_string()));
    }

    // -- G3: the A→B write path (import → create → sync → C re-import) ----

    #[test]
    fn a_to_b_write_path_creates_and_syncs_a_dataset() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        // A C pool always carries its space maps + `metaslab_array` (C's
        // first sync materializes them); a B→A pool does the same on its
        // first sync. The A→B import must seed the space allocator from
        // them (C `metaslab_init`) — importing an existing pool as fresh
        // (all-free) makes the allocator re-hand-out C's own blocks.
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        // The sync re-packed the MOS (the $ORIGIN ds_bps got wired), so the
        // pre-sync root's blkptr (checksum) is stale — a C `zpool import`
        // reads the label's latest `ub_rootbp`, the refreshed one.
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        // The A→B import (K9 item 3): the superblock is rebuilt from the C
        // root, so every MOS record is a *view* into the packed dnode array
        // (`c_views`), not a standalone 512-byte allocation.
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");
        assert!(
            !pool.sb().c_views.is_empty(),
            "the import names every MOS record via its array slot"
        );
        let root_childmap = pool
            .dataset(pool.root_dsobj())
            .expect("the root dataset")
            .dd
            .dd_child_dir_zapobj;
        assert!(
            pool.sb()
                .c_views
                .contains_key(&(MOS_OBJSET_ID, root_childmap)),
            "the root child map is a C-view record"
        );

        // The A→B write path (G3): create a dataset on the imported pool.
        // The six new objects are raw records at fresh offsets; the parent
        // child map's C-view record is rewritten **in place** through the
        // ARC (the array block is read, the 512-byte slot patched, and the
        // whole block written back under the same blkptr — a raw slot write
        // into the possibly-compressed block would corrupt it) — the
        // `sync_dnode_record` MOS branch — by the ZAP update commit through
        // `Objset::write` (a C `zap_update` dirties the zap object, not the
        // parent dir).
        pool.create_dataset("data2", TXG)
            .expect("create the dataset");
        let data2_dsobj = pool
            .dataset_by_name("tank/data2")
            .expect("the new dataset")
            .dsobj;

        // The parent child map's record was rewritten **in place** (G3.2 —
        // the slot still holds it, so the sync cannot oscillate: no fresh
        // allocation after the space-map pass), and the new objects have
        // raw homes.
        assert!(
            pool.sb()
                .c_views
                .contains_key(&(MOS_OBJSET_ID, root_childmap)),
            "the rewritten record stays in the array slot (in-place ARC rewrite)"
        );
        assert!(
            !pool
                .sb()
                .c_views
                .contains_key(&(MOS_OBJSET_ID, data2_dsobj)),
            "the new dataset's record is a raw allocation"
        );

        // The txg sync: the space maps are reconciled with the new
        // allocations, the dnode array re-packs the mix of C-view (ARC
        // read, the G3 pack fix) and raw records in place, and the MOS
        // root is refreshed (`last_mos_root` — the `ub_rootbp` refresh).
        pool.sync(TXG).expect("sync the pool");
        let new_root = pool.last_mos_root().expect("a refreshed MOS root");
        assert!(!new_root.is_hole());
        // C-view records keep their array-slot identity across the pack
        // (untouched ones re-read through the ARC; the root child map's
        // in-place rewrite already landed in the array, and the raw
        // records converge into it at the pack). Creating `data2` charges
        // its `usedchild` (C `dsl_pool_mos_diduse_space`), so the root's
        // record is legitimately rewritten — in place (G3.2), not to a
        // raw home.
        let origin_dsobj = pool.dataset_by_name("$ORIGIN").expect("origin").dsobj;
        assert!(
            pool.sb()
                .c_views
                .contains_key(&(MOS_OBJSET_ID, origin_dsobj)),
            "an untouched C-view record stays a C-view"
        );

        // The re-import (the C `zpool import` + `zfs list` half): the new
        // dataset is C-visible (dir + dataset bonuses intact, the segment in
        // the root child map), and the pre-existing datasets are not
        // clobbered (their bonuses + the child map still decode).
        let exec2 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec2,
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("re-import after the A→B sync");
        let names2: alloc::collections::BTreeSet<_> =
            pool2.datasets().values().map(|d| d.name.clone()).collect();
        assert_eq!(
            names2,
            alloc::collections::BTreeSet::from([
                "tank".to_string(),
                "tank/data2".to_string(),
                "$ORIGIN".to_string(),
                "$ORIGIN@$ORIGIN".to_string(),
            ])
        );
        // A C `zfs list` aborts on a zero `ds_bp` — the new dataset's data
        // objset root must be wired (and the root's too — not clobbered).
        for name in ["tank/data2", "tank"] {
            let bp = BlkPtr::from_raw(pool2.dataset_by_name(name).expect("the dataset").ds.ds_bp);
            assert!(!bp.is_hole(), "{name}: the ds_bp is wired");
        }
    }

    // -- G3.1: the A→B data-objset open + dnode-array write-back -----------

    #[test]
    fn a_to_b_import_opens_a_dataset_objset_readonly() {
        use crate::dsl::zpl_fixture as z;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        // A C pool always carries its space maps (C's first sync
        // materializes them); the A→B import seeds the space allocator from
        // them.
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        // The G3.1 dataset: a C-visible child whose data objset is the
        // golden ZPL fixture (obj 1 master node, obj 35 SA registry, obj 36
        // SA layouts) — the sync wires its `ds_bp` (the K4 hole-fill) by
        // writing the fixture tree into the child's fresh data-objset root.
        pool1
            .create_dataset("data", TXG)
            .expect("create the dataset");
        let data_dsobj = pool1
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;
        pool1
            .sync(TXG)
            .expect("sync (wire the dataset's data objset)");
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        // The A→B import (K9 item 3): the child's data objset lives only in
        // the C root (`ds.ds_bp`), so its registry is built on demand — the
        // per-objset `c_views` (keyed `(dsobj, objid)`), not the MOS's.
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");

        // The G3.1 open: the data objset's registry is a view over the C
        // dnode array (per-objset keying), and the golden fixture objects
        // read back byte-exact through the objset data path.
        let mut os = pool
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open the dataset's data objset");
        assert!(
            pool.sb().objsets.contains_key(&data_dsobj),
            "the data objset is registered in the pool"
        );
        assert!(
            pool.sb().c_views.contains_key(&(data_dsobj, 1)),
            "object 1 is a per-dataset C-view (not the MOS's object 1)"
        );
        let arc = arc();
        assert_eq!(
            os.read(1, 0, TXG, &arc, &pool.exec).expect("obj 1"),
            z::OBJ1.to_vec()
        );
        assert_eq!(
            os.read(35, 0, TXG, &arc, &pool.exec).expect("obj 35"),
            z::OBJ35.to_vec()
        );
        assert_eq!(
            os.read(36, 0, TXG, &arc, &pool.exec).expect("obj 36 blk 0"),
            z::OBJ36_0.to_vec()
        );
        assert_eq!(
            os.read(36, 1, TXG, &arc, &pool.exec).expect("obj 36 blk 1"),
            z::OBJ36_1.to_vec()
        );
        pool.close_dataset_objset(data_dsobj, os);
    }

    #[test]
    fn a_to_b_write_path_writes_a_data_block_to_a_dataset() {
        use crate::dsl::zpl_fixture as z;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        pool1
            .create_dataset("data", TXG)
            .expect("create the dataset");
        let data_dsobj = pool1
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;
        pool1
            .sync(TXG)
            .expect("sync (wire the dataset's data objset)");
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");

        // The G3.1 write path: overwrite one body block (obj 36 blk 0)
        // through the objset data path. The written record leaves the C
        // array slot (a fresh raw home — `sync_dnode_record`'s C-view move);
        // the close adopts the superblock and marks the data objset dirty so
        // the next sync re-packs it into the C-visible dnode array.
        let mut os = pool
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open the dataset's data objset");
        let new_bytes = vec![0xABu8; z::OBJ36_0.len()];
        os.write(36, 0, new_bytes.clone(), TXG, &arc(), &pool.exec)
            .expect("write obj 36 blk 0");
        pool.close_dataset_objset(data_dsobj, os);

        // The sync re-packs the data objset (the written record from its raw
        // home, the untouched records through the ARC) and refreshes the MOS.
        pool.sync(TXG).expect("sync (re-pack the data objset)");
        let new_root = pool.last_mos_root().expect("a refreshed MOS root");
        assert!(!new_root.is_hole());

        // The re-import (the C `zfs list` + `zfs mount` half): the write is
        // C-visible, and the untouched C records are not clobbered (objs
        // 1/35/36-blk1 still read back byte-exact).
        let exec2 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec2,
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("re-import after the A→B sync");
        pool2
            .restore_mos_offsets(new_root, TXG)
            .expect("restore the mos offsets");
        let mut os2 = pool2
            .open_dataset_objset(data_dsobj, TXG)
            .expect("reopen the data objset");
        let arc = arc();
        assert_eq!(
            os2.read(36, 0, TXG, &arc, &pool2.exec)
                .expect("obj 36 blk 0 (written)"),
            new_bytes
        );
        assert_eq!(
            os2.read(1, 0, TXG, &arc, &pool2.exec)
                .expect("obj 1 (untouched)"),
            z::OBJ1.to_vec()
        );
        assert_eq!(
            os2.read(35, 0, TXG, &arc, &pool2.exec)
                .expect("obj 35 (untouched)"),
            z::OBJ35.to_vec()
        );
        assert_eq!(
            os2.read(36, 1, TXG, &arc, &pool2.exec)
                .expect("obj 36 blk 1 (untouched)"),
            z::OBJ36_1.to_vec()
        );
        pool2.close_dataset_objset(data_dsobj, os2);
    }

    #[test]
    fn a_to_b_write_path_re_reads_the_root_on_arc_miss() {
        // Regression: the "large write → cannot write … data corrupt or
        // checksum mismatch" bug. `assemble_data_root` re-reads the dataset's
        // `objset_phys_t` root through the ARC to refresh the meta-dnode
        // before the rewrite. That re-read must verify under the checksum the
        // block was last written with — the dataset's current `ds_bp` — not a
        // zero blkptr: a zero checksum decodes to `ZioChecksum::Inherit`
        // (still a valid request), so on an ARC **miss** the zio pipeline
        // verifies the computed digest against the zero digest and fails
        // `BadChecksum`. The read then "worked" only while the same-process
        // `open_dataset_objset` cache entry survived; a large write (enough
        // ARC pressure to evict the 4 KiB root buffer) turned the commit into
        // a spurious `Error::Corrupt`.
        //
        // This test forces that miss deterministically — evict the root
        // buffer right before the sync that re-packs — so it pins the fixed
        // path independent of ARC sizing (a plain large write is timing-
        // dependent on the eviction landing between the write and the sync).
        use crate::dsl::zpl_fixture as z;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        pool1
            .create_dataset("data", TXG)
            .expect("create the dataset");
        let data_dsobj = pool1
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;
        pool1
            .sync(TXG)
            .expect("sync (wire the dataset's data objset)");
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");

        // Write one body block (obj 36 blk 0) through the objset data path;
        // the close adopts the superblock and marks the data objset dirty so
        // the next sync re-packs it into the C-visible dnode array (and
        // re-reads its root).
        let mut os = pool
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open the dataset's data objset");
        let new_bytes = vec![0xABu8; z::OBJ36_0.len()];
        os.write(36, 0, new_bytes.clone(), TXG, &arc(), &pool.exec)
            .expect("write obj 36 blk 0");
        pool.close_dataset_objset(data_dsobj, os);

        // Force the ARC miss on the root re-read: drop the root buffer — the
        // dataset's `objset_phys_t`, zbookmark `(dsobj, 0, DATA_ROOT_LV, 0)`
        // — so the sync's `assemble_data_root` re-read is a guaranteed miss,
        // the exact path the large-write bug hit when ARC pressure evicted
        // the buffer between the write and the sync.
        let root_zb = Zbookmark::from_parts(data_dsobj, 0, DATA_ROOT_LV, 0);
        pool.arc
            .buf_free(root_zb)
            .expect("evict the root buffer (force a miss)");
        assert!(
            !pool.arc.has_data(root_zb),
            "the root buffer is evicted, so the re-read is a miss"
        );

        // The sync re-packs the data objset and re-reads the root — on the
        // (now forced) miss. Before the fix this was `Error::Corrupt`
        // (BadChecksum under the zero blkptr); reading under `ds_bp` it
        // verifies and succeeds.
        pool.sync(TXG)
            .expect("sync (root re-read on an ARC miss must not be Corrupt)");
        let new_root = pool.last_mos_root().expect("a refreshed MOS root");
        assert!(!new_root.is_hole());

        // The re-import: the write is C-visible and reads back byte-exact,
        // and the untouched C records are not clobbered.
        let exec2 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec2,
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("re-import after the A→B sync");
        pool2
            .restore_mos_offsets(new_root, TXG)
            .expect("restore the mos offsets");
        let mut os2 = pool2
            .open_dataset_objset(data_dsobj, TXG)
            .expect("reopen the data objset");
        let arc = arc();
        assert_eq!(
            os2.read(36, 0, TXG, &arc, &pool2.exec)
                .expect("obj 36 blk 0 (written)"),
            new_bytes
        );
        assert_eq!(
            os2.read(1, 0, TXG, &arc, &pool2.exec)
                .expect("obj 1 (untouched)"),
            z::OBJ1.to_vec()
        );
        pool2.close_dataset_objset(data_dsobj, os2);
    }

    #[test]
    fn a_to_b_write_path_repacts_the_data_root_fill_to_the_live_dnode_count() {
        // Regression: the B→A interop `fill` defect. C's `zdb`/`zfs mount`
        // contract is `object_count == BP_GET_FILL(os->os_rootbp)`
        // (zdb.c:4460), and `dsl_dataset_space` reads the root `fill` back as
        // the "used objects" count — so a repacked data-objset root's `fill`
        // MUST equal the dataset's live dnode count, with the leaf/interior
        // `fill`s summing to it (C `dmu_objset_write_ready`). `assemble_data_
        // root` previously left every `fill` at 0 (`write_mos_block`'s
        // default), so a dataset with live dnodes tripped C's `7 == 0` assert
        // and aborted `zdb`. Object 0 lives in the `objset_phys_t` (never a
        // dnode), so the live count is the registry's size — exactly C `zdb`
        // `object_count`. This pins the invariant, not a specific N.
        use crate::dsl::zpl_fixture as z;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        pool1
            .create_dataset("data", TXG)
            .expect("create the dataset");
        let data_dsobj = pool1
            .dataset_by_name("tank/data")
            .expect("the dataset")
            .dsobj;
        pool1
            .sync(TXG)
            .expect("sync (wire the dataset's data objset)");
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");

        // The exact repro path: a body write (obj 36 blk 0) through the
        // objset data path; the close marks the data objset dirty so the next
        // sync re-packs it into the C-visible dnode array (`assemble_data_root`).
        let mut os = pool
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open the dataset's data objset");
        let new_bytes = vec![0xABu8; z::OBJ36_0.len()];
        os.write(36, 0, new_bytes.clone(), TXG, &arc(), &pool.exec)
            .expect("write obj 36 blk 0");
        pool.close_dataset_objset(data_dsobj, os);

        // The sync re-packs the data objset — the path that must set `fill`.
        pool.sync(TXG).expect("sync (re-pack the data objset)");

        // The live-dnode count (C `zdb`'s `object_count`): object 0 is the
        // objset (in the `objset_phys_t`), so it is excluded — the registry's
        // size is exactly C's walked count.
        let live = pool
            .sb
            .objset(data_dsobj)
            .expect("the dataset objset record")
            .objects
            .len() as u64;
        assert!(live > 0, "the dataset has live dnodes");

        // The durable data-objset root (C's `ds_bp`) — the `os_rootbp` C's
        // `zdb`/`dsl_dataset_space` assert `== object_count` against. Before
        // the fix this `fill` was 0; now it equals the live-dnode count.
        let ds = pool.dataset(data_dsobj).expect("the dataset");
        let ds_bp = BlkPtr::from_raw(ds.ds.ds_bp);
        assert!(!ds_bp.is_hole(), "the dataset's ds_bp must be non-HOLE");
        assert_eq!(
            ds_bp.fill, live,
            "root fill == the live dnode count (C zdb / dsl_dataset_space)"
        );

        // The leaf/interior `fill`s sum to the root (C `dmu_objset_write_ready`
        // sums a block's children into it): walk the meta-dnode's dnode array
        // to its level-0 blocks and check their `fill`s.
        let bp_raw_len = mem::size_of::<BlkPtrRaw>();
        let root_bytes = read_block(&mem, ds_bp.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
        let os_phys = ObjsetPhys::from_bytes(&root_bytes);
        let mdn = os_phys.os_meta_dnode;
        assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");

        let ind_size = 1u64 << mdn.dn_indblkshift;
        let mut leaves: Vec<BlkPtr> = Vec::new();
        if mdn.dn_nlevels == 1 {
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if !bp.is_hole() {
                    leaves.push(bp);
                }
            }
        } else {
            // Descend slot-0 (each interior carries the total — C sums its
            // single child's `fill`) down to the level-1 block, whose
            // non-hole children are the level-0 array blocks (C's fresh ZPL
            // dataset spreads the live dnodes across several — e.g. object 1
            // in one, objects 32–36 in another — so a single chain is not the
            // shape; collect every live leaf).
            let mut bp = mdn.blkptr(0);
            let mut lvl = mdn.dn_nlevels as u64 - 1;
            while lvl > 1 {
                let b = read_block(&mem, bp.blk_dva[0].offset, ind_size as usize);
                bp = BlkPtr::from_raw(blkptr_raw_from_bytes(&b[..bp_raw_len]));
                lvl -= 1;
            }
            let l1 = read_block(&mem, bp.blk_dva[0].offset, ind_size as usize);
            for chunk in l1.chunks_exact(bp_raw_len) {
                let b = BlkPtr::from_raw(blkptr_raw_from_bytes(chunk));
                if !b.is_hole() {
                    leaves.push(b);
                }
            }
        }
        assert!(
            !leaves.is_empty(),
            "the data objset has at least one level-0 block"
        );

        let mut leaf_sum = 0u64;
        for leaf in &leaves {
            assert_eq!(leaf.level, 0, "leaf is a level-0 array block");
            assert_eq!(leaf.type_, ot::DNODE, "leaf block type == DMU_OT_DNODE");
            leaf_sum += leaf.fill;
        }
        assert_eq!(leaf_sum, ds_bp.fill, "leaf fills sum to the root fill");
        assert_eq!(leaf_sum, live, "leaf fills sum to the live dnode count");

        // The write itself still reads back byte-exact (the fix changed only
        // the `fill` fields; the data path is untouched).
        let mut os2 = pool
            .open_dataset_objset(data_dsobj, TXG)
            .expect("reopen the data objset");
        assert_eq!(
            os2.read(36, 0, TXG, &arc(), &pool.exec)
                .expect("obj 36 blk 0 (written)"),
            new_bytes
        );
        pool.close_dataset_objset(data_dsobj, os2);
    }

    // -- MOS-path `fill` regression (C `zdb` / meta-dnode interop) --------

    #[test]
    fn sync_repacks_the_mos_root_fill_to_the_live_mos_object_count() {
        // Regression: the MOS-path `fill` defect — the dataset-side twin is
        // pinned by the data-objset test above. C's `zdb` walks the MOS
        // meta-dnode's dnode array and compares the count against
        // `BP_GET_FILL(os->os_rootbp)`: C `dmu_objset_write_ready` sums the
        // meta-dnode's children's fills into the root, and C
        // `dbuf_write_ready` sets each level-0 block's `fill` to its
        // live-dnode count. `assemble_mos_root` previously left every
        // `fill` at 0 (`write_mos_block`'s default), so the MOS root
        // carried `fill = 0` with ~31 live objects. Object 0 lives in the
        // `objset_phys_t` (never a dnode, never in the registry's `objects`
        // map), so the live count is the registry's size — exactly C's
        // walked count. This pins the invariant, not a specific N.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        // The sync materializes the space maps (new MOS objects) and
        // re-assembles the root — the path that must set `fill` on the
        // leaf, interior, and root blkptrs.
        pool.sync(TXG).expect("sync (materialize the space maps)");
        let live = pool
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .len() as u64;
        assert!(live > 0, "the pool has live MOS objects");
        let root = pool.last_mos_root().expect("the refreshed MOS root");
        assert!(!root.is_hole(), "the MOS root must be non-HOLE");
        assert_eq!(
            root.fill, live,
            "root fill == the live MOS object count (C zdb)"
        );

        // Walk the meta-dnode's dnode array to its level-0 blocks (the
        // shape C's `dnode_sync` descends) and check the `fill` chain. Every
        // MOS block is LZ4-compressed (D3): read the stored `psize` bytes
        // and decompress to the logical size before parsing.
        let bp_raw_len = mem::size_of::<BlkPtrRaw>();
        let root_raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
        let os_phys = ObjsetPhys::from_bytes(
            &lz4_decompress(&root_raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
        );
        let mdn = os_phys.os_meta_dnode;
        assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");

        let ind_size = 1u64 << mdn.dn_indblkshift;
        let mut leaves: Vec<BlkPtr> = Vec::new();
        if mdn.dn_nlevels == 1 {
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if !bp.is_hole() {
                    leaves.push(bp);
                }
            }
        } else {
            // Descend slot-0 (each interior carries the total — C sums
            // its single child's `fill`) down to the level-1 block,
            // whose non-hole children are the level-0 array blocks.
            let mut bp = mdn.blkptr(0);
            let mut lvl = mdn.dn_nlevels as u64 - 1;
            while lvl > 1 {
                let raw = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
                let b = lz4_decompress(&raw, ind_size as usize).expect("interior decompresses");
                bp = BlkPtr::from_raw(blkptr_raw_from_bytes(&b[..bp_raw_len]));
                lvl -= 1;
            }
            let raw_l1 = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
            let l1 = lz4_decompress(&raw_l1, ind_size as usize).expect("interior decompresses");
            for chunk in l1.chunks_exact(bp_raw_len) {
                let b = BlkPtr::from_raw(blkptr_raw_from_bytes(chunk));
                if !b.is_hole() {
                    leaves.push(b);
                }
            }
        }
        assert!(!leaves.is_empty(), "the MOS has at least one level-0 block");

        // C's leaf rule (`dbuf_write_ready`): a dnode block's `fill`
        // counts its `dn_type != DMU_OT_NONE` slots — the live dnodes
        // packed into it.
        const SLOTS_PER_BLOCK: usize = 16384 / DNODE_MIN_SIZE; // 32
        let mut leaf_sum = 0u64;
        for leaf in &leaves {
            assert_eq!(leaf.level, 0, "leaf is a level-0 array block");
            assert_eq!(leaf.type_, ot::DNODE, "leaf block type == DMU_OT_DNODE");
            let raw_leaf = read_block(&mem, leaf.blk_dva[0].offset, leaf.psize as usize);
            let bytes = lz4_decompress(&raw_leaf, SLOTS_PER_BLOCK * DNODE_MIN_SIZE)
                .expect("leaf decompresses");
            let live_in_leaf = (0..SLOTS_PER_BLOCK)
                .filter(|&slot| {
                    let rec = &bytes[slot * DNODE_MIN_SIZE..(slot + 1) * DNODE_MIN_SIZE];
                    DnodePhys::from_bytes(rec).dn_type != ot::NONE
                })
                .count() as u64;
            assert_eq!(
                leaf.fill, live_in_leaf,
                "leaf fill == the live dnode slots (C dbuf_write_ready)"
            );
            leaf_sum += leaf.fill;
        }
        assert_eq!(leaf_sum, root.fill, "leaf fills sum to the root fill");
        assert_eq!(
            leaf_sum, live,
            "leaf fills sum to the live MOS object count"
        );
    }

    // -- space-map bonus regression (the histogram / refcount mismatch) ---

    #[test]
    fn space_map_dnodes_carry_the_v0_header_not_the_histogram() {
        // Regression: the space-map / feature-refcount mismatch (zdb's
        // `expected 0 != actual 1, metaslab: 1`). C `space_map_alloc`
        // writes the full 320-byte `space_map_phys_t` bonus — and
        // `spa_feature_incr(SPA_FEATURE_SPACEMAP_HISTOGRAM)` — only when
        // the feature is enabled; otherwise the 24-byte
        // `SPACE_MAP_SIZE_V0` bonus. `sync_space_maps` previously wrote
        // the 320-byte form, so the SM dnodes carried a histogram the
        // pool's feature ZAPs never referenced. Each SM dnode's bonus
        // must be the 24-byte V0 form so the on-disk state is
        // self-consistent (no histogram ⇔ no feature refcount).
        // Each SM dnode record (packed into the MOS dnode array — the
        // registry names the slot, `c_views` names the block + slot) carries
        // the V0 bonus: 24 bytes, not the 320-byte histogram form. The array
        // block is LZ4-compressed (D3), so decompress it to read the slot.
        use crate::dmu::spacemap::SPACE_MAP_SIZE_V0;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.sync(TXG).expect("sync (materialize the space maps)");

        let sm_objs: Vec<u64> = pool.space_map_objs.iter().filter_map(|o| *o).collect();
        assert!(!sm_objs.is_empty(), "the sync materialized a space map");

        let arrays: BTreeMap<u64, (BlkPtr, u64)> = pool
            .sb
            .c_views
            .iter()
            .filter(|((os_id, _), _)| *os_id == MOS_OBJSET_ID)
            .map(|((_, obj), v)| (*obj, *v))
            .collect();
        for sm_obj in sm_objs {
            let (bp, slot) = arrays.get(&sm_obj).expect("the SM object's array view");
            let raw = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
            let block = lz4_decompress(&raw, bp.lsize as usize).expect("array decompresses");
            let within = *slot as usize * DNODE_MIN_SIZE;
            let rec = block[within..within + DNODE_MIN_SIZE].to_vec();
            let dn = DnodePhys::from_bytes(&rec);
            assert_eq!(dn.dn_type, ot::SPACE_MAP, "obj {sm_obj} is a space map");
            assert_eq!(
                dn.dn_bonuslen as usize, SPACE_MAP_SIZE_V0,
                "obj {sm_obj}: the bonus is the 24-byte V0 header (no histogram)"
            );
            // The bonus decodes as a V0 `space_map_phys_t` naming the
            // object (its first word). The record's bonus starts after
            // the core (64) + one blkptr (128) = 192.
            let bonus = &rec[192..192 + SPACE_MAP_SIZE_V0];
            let smp = SpaceMapPhys::from_bytes(bonus).expect("the V0 header");
            assert_eq!(
                smp.smp_object, sm_obj,
                "obj {sm_obj}: smp_object names the SM"
            );
        }
    }

    // -- G3.2: object free + dataset destroy in C form --------------------

    #[test]
    fn a_to_b_write_path_frees_and_destroys_a_dataset() {
        use crate::dsl::zpl_fixture as z;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        // Two fixture child datasets: `data` is the untouched control
        // (the destroy must not clobber it), `data2` is the free/destroy
        // target. Both are created at `TXG2` — strictly **after** the pool's
        // `$ORIGIN` (txg `TXG`) — so each's data is born after its
        // `ds_prev_snap_txg` and the destroy birth-gate (B2) releases it as
        // unique rather than keeping it as shared (C creates a pool's datasets
        // at a later txg than the origin). The pre-target baseline (`f0`)
        // is captured **before** `data2` exists: C frees **all** of a
        // dataset's used space on destroy (`dsl_async_dataset_destroy` moves
        // the whole `DD_USED_HEAD` to the free dir), so the create→write→
        // free→destroy cycle must return the allocator to exactly this
        // level — no leak, no double-free.
        pool1
            .create_dataset("data", TXG2)
            .expect("create the control dataset");
        pool1
            .sync(TXG2)
            .expect("sync (wire the control's data objset)");
        let f0 = pool1.free_space();
        pool1
            .create_dataset("data2", TXG2)
            .expect("create the target dataset");
        pool1
            .sync(TXG2)
            .expect("sync (wire the target's data objset)");
        let data_dsobj = pool1
            .dataset_by_name("tank/data")
            .expect("the control dataset")
            .dsobj;
        let data2_dsobj = pool1
            .dataset_by_name("tank/data2")
            .expect("the target dataset")
            .dsobj;
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the refreshed MOS root");

        // The A→B import (K9 item 3): every record is a view over the C
        // dnode arrays (per-objset `c_views`).
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");
        assert_eq!(
            pool.free_space(),
            pool1.free_space(),
            "the re-import sees the same allocator state as the in-memory pool: the space maps round-trip (a decoded group counter is map-derived — any drift is a sync/decode bug, not an import allocation)"
        );

        // Baseline write (the G3.1 path): overwrite obj 36 blk 0 in place —
        // every C-view→fresh-home record move it triggers happens **before**
        // this sync, and the re-pack puts the records back into the arrays,
        // so after it all rewrites are in-place: the exact free-space
        // invariants below are measurable (leak → lower, double-free → higher).
        let mut os = pool
            .open_dataset_objset(data2_dsobj, TXG)
            .expect("open the target's data objset");
        os.write(
            36,
            0,
            vec![0xCDu8; z::OBJ36_0.len()],
            TXG,
            &arc(),
            &pool.exec,
        )
        .expect("write obj 36 blk 0");
        pool.close_dataset_objset(data2_dsobj, os);
        pool.sync(TXG).expect("sync (re-pack the data objset)");
        let f_setup = pool.free_space();

        // Part 1 (the C-form object free): `free_object` returns the freed
        // object's data blocks (obj 36's two 16 KiB bodies) **plus** its
        // 512-byte dnode record — the baseline write moved the record off the
        // shared dnode-array slot into a standalone allocation (a still-C-view
        // slot would *not* free its bytes: freeing it raw would double-free
        // the array block, so a C-view slot zeroes at the re-pack instead).
        let mut os = pool
            .open_dataset_objset(data2_dsobj, TXG)
            .expect("reopen the target's data objset");
        let freed = os
            .free_object(36, TXG, &arc(), &pool.exec)
            .expect("free obj 36");
        assert_eq!(
            freed,
            (z::OBJ36_0.len() + z::OBJ36_1.len()) as u64 + crate::dmu::space::DNODE_BYTES,
            "the freed bytes are obj 36's two body blocks + its dnode record — the baseline write moved the record off the array slot (a standalone allocation now, not the shared array's, so it frees; a still-C-view record would not)"
        );
        pool.close_dataset_objset(data2_dsobj, os);
        pool.sync(TXG).expect("sync (re-pack with the slot zeroed)");
        assert_eq!(
            pool.free_space(),
            f_setup + (z::OBJ36_0.len() + z::OBJ36_1.len()) as u64 + (1u64 << ASHIFT),
            "no double-free, no leak: the two 16 KiB bodies are unit-aligned, and the 512-byte dnode record reserves one full 4 KiB unit — C charges the unit-rounded size (metaslab_block_alloc verifies P2PHASE(size, 1 << vdev_ashift)), so the free returns that unit, not the raw 512"
        );

        // Re-import (the C `zfs list` + `zfs mount` half): the freed object
        // is gone (slot zeroed — `Error::NotFound`, not a zero read), the
        // remaining fixture objects are intact, and the registry holds the
        // live slots only (obj 35 is readable ⇒ array block 1 is live ⇒
        // `dn_maxblkid == 1`, so the walk stops exactly there).
        let new_root = pool.last_mos_root().expect("a refreshed MOS root");
        let exec2 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec2,
            TXG,
            new_root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("re-import after the free");
        pool2
            .restore_mos_offsets(new_root, TXG)
            .expect("restore the mos offsets");
        let mut os2 = pool2
            .open_dataset_objset(data2_dsobj, TXG)
            .expect("reopen the data objset");
        let arc2 = arc();
        assert_eq!(
            os2.read(36, 0, TXG, &arc2, &pool2.exec),
            Err(Error::NotFound),
            "obj 36 is gone (slot zeroed, not a zero read)"
        );
        assert_eq!(
            os2.read(1, 0, TXG, &arc2, &pool2.exec)
                .expect("obj 1 (untouched)"),
            z::OBJ1.to_vec()
        );
        assert_eq!(
            os2.read(35, 0, TXG, &arc2, &pool2.exec)
                .expect("obj 35 (untouched)"),
            z::OBJ35.to_vec()
        );
        let got: alloc::collections::BTreeSet<u64> = pool2
            .sb()
            .objset(data2_dsobj)
            .expect("the data objset registry")
            .objects
            .keys()
            .copied()
            .collect();
        assert_eq!(
            got,
            alloc::collections::BTreeSet::from([1u64, 32, 33, 34, 35]),
            "the live slots only (the zeroed obj 36 is not a registry hole)"
        );
        pool2.close_dataset_objset(data2_dsobj, os2);

        // Part 2 (the C-form dataset destroy): `free_dataset` returns
        // **all** of data2's space — the remaining objects' data blocks,
        // the dnode-array blocks, the objset root, and the MOS records (the
        // C-view branch skips their 512-byte slots — the re-pack owns those
        // array blocks) — and touches nothing else: the free space is
        // exactly back to the pre-target baseline (`f0`, captured before
        // `data2` existed) — C frees all of a dataset's used space on
        // destroy, so the create→write→free→destroy cycle is a no-op on
        // the allocator (leak → lower, double-free → higher).
        pool.destroy_dataset("data2", TXG, false, false)
            .expect("destroy the dataset");
        pool.sync(TXG)
            .expect("sync (re-pack the MOS + the space maps)");
        assert_eq!(
            pool.free_space(),
            f0,
            "C frees all of the dataset's space: the cycle returns the allocator to its pre-target level — no leak, no double-free"
        );

        // Re-import (the `zfs list` half): data2 is gone, the control
        // dataset is intact (the `ds_bp` wired, the fixture objects
        // byte-exact), and the persisted space maps match the in-memory
        // baseline (the disk-truth half).
        let root3 = pool.last_mos_root().expect("a refreshed MOS root");
        let exec3 = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool3 = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec3,
            TXG,
            root3,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("re-import after the destroy");
        pool3
            .restore_mos_offsets(root3, TXG)
            .expect("restore the mos offsets");
        let names3: alloc::collections::BTreeSet<_> =
            pool3.datasets().values().map(|d| d.name.clone()).collect();
        assert_eq!(
            names3,
            alloc::collections::BTreeSet::from([
                "tank".to_string(),
                "tank/data".to_string(),
                "$ORIGIN".to_string(),
                "$ORIGIN@$ORIGIN".to_string(),
            ])
        );
        for name in ["tank/data", "tank"] {
            let bp = BlkPtr::from_raw(pool3.dataset_by_name(name).expect("the dataset").ds.ds_bp);
            assert!(!bp.is_hole(), "{name}: the ds_bp is wired");
        }
        let mut os3 = pool3
            .open_dataset_objset(data_dsobj, TXG)
            .expect("reopen the control's data objset");
        assert_eq!(
            os3.read(1, 0, TXG, &arc2, &pool3.exec)
                .expect("obj 1 (control)"),
            z::OBJ1.to_vec()
        );
        assert_eq!(
            os3.read(35, 0, TXG, &arc2, &pool3.exec)
                .expect("obj 35 (control)"),
            z::OBJ35.to_vec()
        );
        assert_eq!(
            os3.read(36, 0, TXG, &arc2, &pool3.exec)
                .expect("obj 36 blk 0 (control)"),
            z::OBJ36_0.to_vec()
        );
        assert_eq!(
            os3.read(36, 1, TXG, &arc2, &pool3.exec)
                .expect("obj 36 blk 1 (control)"),
            z::OBJ36_1.to_vec()
        );
        pool3.close_dataset_objset(data_dsobj, os3);
        assert_eq!(
            pool3.free_space(),
            f0,
            "the persisted space maps reflect the frees (disk truth)"
        );
    }

    // -- O11 Phase 1 (99.08): destroy-path C-parity -------------------------
    // The handoff's pending unit tests: B1 (the shared `empty_bpobj`
    // refcount protocol), B4 (the name-removal commit order), and B5 (the
    // head-errlog free). Each wires the C-origin shape a C-created pool
    // carries, imports it (A→B), and asserts the destroy's C-parity.

    #[test]
    fn c_origin_shared_empty_bpobj_decrements_and_frees_only_at_zero() {
        // (1) A B→A pool + two datasets. C would claim the `empty_bpobj`
        //     feature as these are created (refcount 0→1→2), so their
        //     deadlist seeds all name the **one** shared object.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1
            .sync(TXG)
            .expect("sync the B→A pool (materialize the space maps)");
        pool1
            .create_dataset("data", TXG2)
            .expect("create the first dataset");
        pool1.sync(TXG2).expect("sync");
        pool1
            .create_dataset("data2", TXG2)
            .expect("create the second dataset");
        pool1.sync(TXG2).expect("sync");

        // (2) Wire the C-origin **shared** `empty_bpobj`: a pool-shared bpobj
        //     object `N` (C `bpobj_alloc_empty`), the pool dir's
        //     `empty_bpobj -> N` key, the `features_for_write` refcount
        //     `com.delphix:empty_bpobj -> 2` (one per seeded deadlist), and
        //     both datasets' deadlist seeds pointing at `N` (C
        //     `dsl_deadlist_add_key` names the shared object once the feature
        //     is active). The per-dataset private seeds it replaces are
        //     orphaned by the fixture and never freed — the test does not
        //     assert free space (B2's birth-gate test owns that invariant).
        let n = {
            let mut mos = Objset::open(
                pool1.sb.clone(),
                &pool1.arc,
                MOS_OBJSET_ID,
                TXG,
                &pool1.exec,
            )
            .expect("the MOS");
            let n = mos.next_object();
            mos.create_object(
                n,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                TXG,
                &pool1.exec,
            )
            .expect("the shared empty_bpobj");
            pool1.sb = mos.close();
            n
        };
        let feat_write = {
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap = Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)
                .expect("the pool dir");
            let fw = zap
                .lookup(b"features_for_write", &io)
                .expect("the `features_for_write` key");
            let _ = zap.close();
            fw
        };
        {
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap = Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)
                .expect("the pool dir");
            zap.update(b"empty_bpobj", n, &io)
                .expect("wire `empty_bpobj -> N`");
            pool1.sb = zap.close();
        }
        {
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap = Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, feat_write, &io)
                .expect("features_for_write");
            zap.update(EMPTY_BPOBJ_GUID, 2, &io)
                .expect("seed the refcount at 2");
            pool1.sb = zap.close();
        }
        for name in ["data", "data2"] {
            let dlist = pool1
                .dataset_by_name(&format!("tank/{name}"))
                .expect("the dataset")
                .ds
                .ds_deadlist_obj;
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap =
                Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, dlist, &io).expect("the deadlist");
            zap.update(&deadlist_key(0), n, &io)
                .expect("seed the deadlist at the shared bpobj");
            pool1.sb = zap.close();
        }
        pool1.sync(TXG).expect("sync (wire the shared bpobj)");

        // (3) A→B import: loads `empty_bpobj = N` + `features_write_obj`.
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the MOS root");
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");
        assert_eq!(
            pool.empty_bpobj,
            Some(n),
            "the import loads the pool's shared `empty_bpobj`"
        );

        // (4) Destroy #1: `N`'s refcount 2→1 — `N` **survives** (not freed),
        //     the pool dir key + the refcount entry stay. (The M1 bug was the
        //     unconditional free of `N` here, which made destroy #2
        //     `NotFound`.)
        pool.destroy_dataset("data", TXG2, false, false)
            .expect("destroy #1 (refcount 2→1; the M1 bug would free N here)");
        pool.sync(TXG2).expect("sync");
        assert!(
            pool.sb()
                .objset(MOS_OBJSET_ID)
                .expect("the MOS")
                .objects
                .contains_key(&n),
            "the shared bpobj survives the first destroy (refcount 1, not 0)"
        );
        {
            let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
            let mut dir =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
            assert_eq!(
                dir.lookup(b"empty_bpobj", &io)
                    .expect("the `empty_bpobj` key stays (refcount > 0)"),
                n
            );
            let fw = dir
                .lookup(b"features_for_write", &io)
                .expect("features_for_write");
            let _ = dir.close();
            let mut fzap =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, fw, &io).expect("features_for_write");
            assert_eq!(
                fzap.lookup(EMPTY_BPOBJ_GUID, &io),
                Ok(1),
                "the refcount is 1 after the first destroy (C `feature_sync` keeps the entry)"
            );
            let _ = fzap.close();
        }

        // (5) Destroy #2: the refcount 1→0 — `N` is freed **exactly once**,
        //     the pool dir key is removed, and the refcount entry is kept at
        //     0 (C `feature_sync` writes the new count; it never deletes the
        //     entry).
        pool.destroy_dataset("data2", TXG2, false, false)
            .expect("destroy #2 (refcount 1→0; N freed exactly once)");
        pool.sync(TXG2).expect("sync");
        assert!(
            !pool
                .sb()
                .objset(MOS_OBJSET_ID)
                .expect("the MOS")
                .objects
                .contains_key(&n),
            "the shared bpobj is freed on the last refcount drop (0)"
        );
        {
            let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
            let mut dir =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
            assert!(
                dir.lookup(b"empty_bpobj", &io).is_err(),
                "the `empty_bpobj` key is removed on refcount 0"
            );
            let fw = dir
                .lookup(b"features_for_write", &io)
                .expect("features_for_write");
            let _ = dir.close();
            let mut fzap =
                Zap::open(pool.sb.clone(), MOS_OBJSET_ID, fw, &io).expect("features_for_write");
            assert_eq!(
                fzap.lookup(EMPTY_BPOBJ_GUID, &io),
                Ok(0),
                "the refcount entry is kept at 0 (C `feature_sync` writes, never deletes, the count)"
            );
            let _ = fzap.close();
        }
    }

    #[test]
    fn c_origin_destroy_frees_the_deadlist_bpobj() {
        // The deadlist free (step 2 of [`Self::free_dataset_new`], C
        // `dsl_deadlist_free`) has two paths: a pool-shared `empty_bpobj`
        // (refcount-decremented — the M1/B1 invariant, covered by
        // [`c_origin_shared_empty_bpobj_decrements_and_frees_only_at_zero`])
        // and every **other** deadlist entry (freed outright via
        // `Objset::free_object`). This test wires a C-origin deadlist whose
        // single entry is a **plain** bpobj (not the pool's `empty_bpobj`) and
        // verifies the destroy frees it exactly once, frees the deadlist ZAP
        // itself last (C `dsl_deadlist.c:414`), and reaches the commit point
        // (the name `zap_remove`, step 4) — i.e. the whole destroy completes.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1.sync(TXG).expect("sync the B→A pool");
        pool1
            .create_dataset("data4", TXG2)
            .expect("create the target dataset");
        pool1.sync(TXG2).expect("sync");
        let dlist = pool1
            .dataset_by_name("tank/data4")
            .expect("the dataset")
            .ds
            .ds_deadlist_obj;
        // A plain bpobj (not the pool's `empty_bpobj`), so the destroy's deadlist
        // free takes the `free_object` path, not the refcount-decrement path.
        let n = {
            let mut mos = Objset::open(
                pool1.sb.clone(),
                &pool1.arc,
                MOS_OBJSET_ID,
                TXG,
                &pool1.exec,
            )
            .expect("the MOS");
            let n = mos.next_object();
            mos.create_object(
                n,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                TXG,
                &pool1.exec,
            )
            .expect("the plain deadlist bpobj");
            pool1.sb = mos.close();
            n
        };
        {
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap =
                Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, dlist, &io).expect("the deadlist");
            zap.update(&deadlist_key(0), n, &io)
                .expect("seed the deadlist at the plain bpobj");
            pool1.sb = zap.close();
        }
        pool1
            .sync(TXG)
            .expect("sync (wire the plain bpobj deadlist)");

        // A→B import: the deadlist carries a valid bpobj, so the import's
        // deadlist read succeeds (a non-bpobj entry would trip it — an
        // artificial corruption C never produces).
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the MOS root");
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");

        // The destroy completes: the plain bpobj is freed (the `free_object`
        // path), the deadlist ZAP is freed, and the commit point (the name
        // removal) is reached.
        pool.destroy_dataset("data4", TXG2, false, false)
            .expect("the destroy completes (frees the plain deadlist bpobj)");
        pool.sync(TXG2).expect("sync");

        // The plain bpobj is freed (gone from the MOS registry) — the
        // `free_object` path, not the refcount path (it is not the pool's
        // `empty_bpobj`, so `bpobj_decr_empty` is never taken).
        assert!(
            !pool
                .sb()
                .objset(MOS_OBJSET_ID)
                .expect("the MOS")
                .objects
                .contains_key(&n),
            "the plain deadlist bpobj is freed by the destroy's deadlist free"
        );
        // The deadlist ZAP itself is freed (C `dsl_deadlist.c:414`).
        assert!(
            !pool
                .sb()
                .objset(MOS_OBJSET_ID)
                .expect("the MOS")
                .objects
                .contains_key(&dlist),
            "the deadlist ZAP is freed (C `dsl_deadlist.c:414` — the last object)"
        );
        // The commit point was reached: the name is gone and the dataset is
        // no longer visible.
        assert!(
            pool.dataset_by_name("tank/data4").is_none(),
            "the commit point was reached (the name is removed, the dataset is gone)"
        );
        let names: alloc::collections::BTreeSet<_> =
            pool.datasets().values().map(|d| d.name.clone()).collect();
        assert!(
            !names.contains("tank/data4"),
            "the dataset is no longer named (the destroy completed)"
        );
    }

    #[test]
    fn c_origin_destroy_frees_the_head_errlog() {
        // The B5 invariant (99.08): the destroy's **last** object is the
        // head's errlog — its entry in each `head_errlog` top ZAP
        // (`errlog_scrub` / `errlog_last`) and the per-ds errlog ZAP that
        // entry names. C `spa_delete_dataset_errlog` frees the per-ds ZAP
        // named by **each** top ZAP (spa_errlog.c:1367-1371) — the scrub and
        // last per-ds ZAPs are **distinct** objects (a shared one would hit
        // C's `VERIFY0(dmu_object_free)` panic) — so the fixture carries the
        // two distinct per-ds ZAPs.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool1, _root) = new_layout_pool(mem.clone());
        pool1.sync(TXG).expect("sync the B→A pool");
        pool1
            .create_dataset("data5", TXG2)
            .expect("create the target dataset");
        pool1.sync(TXG2).expect("sync");
        let dsobj = pool1
            .dataset_by_name("tank/data5")
            .expect("the dataset")
            .dsobj;

        // Wire the C `head_errlog` top ZAPs: two top ZAPs (`errlog_scrub` /
        // `errlog_last`), each with an entry `zap_map_key(dsobj) -> per-ds`
        // (C `zap_update_int_key`), and the pool dir's `errlog_scrub` /
        // `errlog_last` keys. The two per-ds ZAPs are distinct (the C model
        // above).
        let (scrub, last, per_ds_scrub, per_ds_last) = {
            let mut mos = Objset::open(
                pool1.sb.clone(),
                &pool1.arc,
                MOS_OBJSET_ID,
                TXG,
                &pool1.exec,
            )
            .expect("the MOS");
            let scrub = mos.next_object();
            let last = mos.next_object();
            let per_ds_scrub = mos.next_object();
            let per_ds_last = mos.next_object();
            for z in [scrub, last, per_ds_scrub, per_ds_last] {
                mos.create_object(
                    z,
                    MOS_BLOCKSIZE,
                    ot::ZAP_METADATA,
                    ot::NONE,
                    &[],
                    TXG,
                    &pool1.exec,
                )
                .expect("the errlog ZAP");
                mos.write(
                    z,
                    0,
                    zap_block0(MOS_BLOCKSIZE),
                    TXG,
                    &pool1.arc,
                    &pool1.exec,
                )
                .expect("the ZAP header");
            }
            pool1.sb = mos.close();
            (scrub, last, per_ds_scrub, per_ds_last)
        };
        let key = zap_map_key(dsobj); // C `zap_add_int_key`'s hex form
        {
            let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
            let mut zap =
                Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, scrub, &io).expect("the scrub top ZAP");
            zap.update(&key, per_ds_scrub, &io)
                .expect("wire the scrub per-ds errlog");
            pool1.sb = zap.close();
            let mut zap =
                Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, last, &io).expect("the last top ZAP");
            zap.update(&key, per_ds_last, &io)
                .expect("wire the last per-ds errlog");
            pool1.sb = zap.close();
            let mut dir = Zap::open(pool1.sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)
                .expect("the pool dir");
            dir.update(b"errlog_scrub", scrub, &io)
                .expect("wire `errlog_scrub`");
            dir.update(b"errlog_last", last, &io)
                .expect("wire `errlog_last`");
            pool1.sb = dir.close();
        }
        pool1.sync(TXG).expect("sync (wire the head errlog)");

        // Import: loads `errlog_scrub` + `errlog_last` (B5 P1.5).
        let ms_array = pool1
            .metaslab_array_obj()
            .expect("the metaslab_array object");
        let root = pool1.last_mos_root().expect("the MOS root");
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            Some(ms_array),
            None,
        )
        .expect("open_from_c_root");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");
        assert_eq!(
            pool.errlog_scrub,
            Some(scrub),
            "the import loads `errlog_scrub`"
        );
        assert_eq!(
            pool.errlog_last,
            Some(last),
            "the import loads `errlog_last`"
        );

        // Destroy: frees the head's errlog (the entry + the per-ds ZAP, in
        // both top ZAPs).
        pool.destroy_dataset("data5", TXG2, false, false)
            .expect("destroy the dataset (frees the head errlog)");
        pool.sync(TXG2).expect("sync");

        // Both per-ds ZAPs are freed (gone from the MOS registry), and the
        // entries are removed from BOTH top ZAPs.
        for per_ds in [per_ds_scrub, per_ds_last] {
            assert!(
                !pool
                    .sb()
                    .objset(MOS_OBJSET_ID)
                    .expect("the MOS")
                    .objects
                    .contains_key(&per_ds),
                "the per-ds errlog ZAP {per_ds} is freed"
            );
        }
        {
            let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
            for top in [scrub, last] {
                let mut zap =
                    Zap::open(pool.sb.clone(), MOS_OBJSET_ID, top, &io).expect("the top ZAP");
                assert!(
                    zap.lookup(&key, &io).is_err(),
                    "the `{top}` top ZAP's entry is removed"
                );
                let _ = zap.close();
            }
        }
    }

    #[test]
    fn c_root_superblock_rejects_a_hole_root() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (_pool, _root) = new_layout_pool(mem.clone());
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let err = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            BlkPtr::ZERO,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err, Error::PoolNotFound);
    }

    #[test]
    fn c_root_superblock_rejects_a_non_meta_root() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, root) = new_layout_pool(mem.clone());
        // Rewrite the root as a ZFS objset (`os_type == 2`) — not a MOS.
        let bytes = read_block(&mem, root.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
        let mut bad = ObjsetPhys::from_bytes(&bytes);
        bad.os_type = 2; // DMU_OST_ZFS — the MOS must be DMU_OST_META (1)
        let off = root.blk_dva[0].offset;
        let bad_bp = pool
            .write_plain_block(
                OBJSET_PHYS_SIZE_V3 as u64,
                [off, 0, 0],
                ot::OBJSET,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &bad.to_bytes(),
                TXG,
            )
            .expect("rewrite the root");
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let err = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            bad_bp,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err, Error::Corrupt);
    }

    #[test]
    fn resolve_ashift_pinned_by_smp_alloc() {
        // A map written at ashift 12 (4 KiB units): `smp_alloc` is bytes while
        // the on-disk runs are units, so `alloc_units << ashift == smp_alloc`
        // holds for exactly one shift — the true one. On-disk evidence must
        // pin it and beat a wrong label hint.
        let mg = MetaslabGroup::from_geometry(None, 12, 24, 0, 1 << 24).expect("group");
        mg.alloc(1 << 12).expect("one 4 KiB unit");
        let (phys, body) = mg.encode_maps(1 << 14)[0]
            .clone()
            .expect("metaslab 0 is allocated");
        assert_ne!(phys.smp_alloc, 0, "the map carries allocated space");
        let maps = vec![(phys, body)];
        let refs: Vec<&(SpaceMapPhys, Vec<u8>)> = maps.iter().collect();
        assert_eq!(
            resolve_ashift(Some(12), &refs),
            12,
            "on-disk evidence pins 12"
        );
        assert_eq!(
            resolve_ashift(Some(9), &refs),
            12,
            "on-disk evidence beats a wrong hint"
        );

        // An all-free map has no unit-size information: the label hint decides,
        // and with no maps at all the C default (`SPA_MINBLOCKSHIFT`) applies.
        let free = vec![(SpaceMapPhys::zeroed(), Vec::new())];
        let free_refs: Vec<&(SpaceMapPhys, Vec<u8>)> = free.iter().collect();
        assert_eq!(
            resolve_ashift(Some(9), &free_refs),
            9,
            "all-free: the hint decides"
        );
        assert_eq!(
            resolve_ashift(None, &[]),
            ASHIFT_MIN,
            "no evidence: the C default"
        );
    }

    #[test]
    fn c_root_superblock_multi_interior_blocks() {
        // C's meta dnode outgrows the 3-blkptr tail into interior blocks
        // (`dn_nlevels == 2`). Each interior holds `1 << (indblkshift -
        // SPA_BLKPTRSHIFT)` level-0 blkptrs (128 KiB / 128 B = 1024), and the
        // level-0 dnode-array blocks are addressed by a **flat** block id:
        // `interior * 1024 + local` (C `dnode_new_blkid` / `dbuf_whichblock`).
        // `dn_maxblkid` is the highest flat block id, and a record's object id
        // is `flat_block_id * 32 + slot`. The reader must therefore walk
        // **every** interior (not just `blkptr(0)`) and key objects by the flat
        // id — a first-interior-only walk, or an objid keyed on the logical
        // block count, would drop or misaddress the second interior's records.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));

        const L0: u64 = 1 << 14; // 16 KiB dnode-array block
        const IND: u64 = 1 << 17; // 128 KiB interior block
        const SLOTS: u64 = L0 / DNODE_MIN_SIZE as u64; // 32 records per block

        // Two live level-0 blocks per interior. Flat ids: interior 0 = {0, 1},
        // interior 1 = {1024, 1025}. One dnode record per block, placed so a
        // record exists in BOTH interiors (a first-interior-only walk drops
        // the second interior's objects).
        let recs: [(u64, u64); 4] = [
            (0, 5),     // flat 0    (int0, local 0), slot 5  -> objid     5
            (1, 7),     // flat 1    (int0, local 1), slot 7  -> objid    39
            (1024, 11), // flat 1024 (int1, local 0), slot 11 -> objid 32779
            (1025, 2),  // flat 1025 (int1, local 1), slot 2  -> objid 32802
        ];

        // 1) The level-0 dnode-array blocks (one live record each), keyed by
        //    their flat block id (the reader's bookmark `blkid`).
        let mut l0_bps = [BlkPtr::ZERO; 4];
        for (i, &(flat, slot)) in recs.iter().enumerate() {
            let off = pool.sb.alloc_block(L0).expect("alloc a level-0 block");
            let mut block = vec![0u8; L0 as usize];
            let mut dn = DnodePhys::zeroed();
            dn.dn_type = ot::DNODE; // a live record (non-zero type)
            let rec = dn.to_bytes();
            let o = (slot as usize) * DNODE_MIN_SIZE;
            block[o..o + DNODE_MIN_SIZE].copy_from_slice(&rec);
            l0_bps[i] = pool
                .write_plain_block(
                    L0,
                    [off, 0, 0],
                    ot::DNODE,
                    0,
                    Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, flat),
                    &block,
                    TXG,
                )
                .expect("write a level-0 array block");
        }

        // 2) The two interior blocks (two live level-0 blkptrs each, at local
        //    slots 0 and 1; the rest of the 1024-slot block is a hole).
        let mut ind_bps = [BlkPtr::ZERO; 2];
        for i in 0..2usize {
            let off = pool.sb.alloc_block(IND).expect("alloc an interior block");
            let mut ind = vec![0u8; IND as usize];
            for (local, l0_bp) in [l0_bps[i * 2], l0_bps[i * 2 + 1]].iter().enumerate() {
                let raw = blkptr_raw_to_bytes(&l0_bp.to_raw());
                let o = local * mem::size_of::<BlkPtrRaw>();
                ind[o..o + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
            }
            ind_bps[i] = pool
                .write_plain_block(
                    IND,
                    [off, 0, 0],
                    ot::DNODE,
                    1,
                    Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, i as u64),
                    &ind,
                    TXG,
                )
                .expect("write an interior block");
        }

        // 3) The `objset_phys_t` root: `dn_nlevels == 2`, two interiors, and
        //    `dn_maxblkid` = the highest flat block id (1025) — C's extent
        //    bound (`dnode_new_blkid`).
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.dn_indblkshift = 17;
        meta.set_dblksz(L0);
        meta.dn_nlevels = 2;
        meta.dn_nblkptr = 2;
        meta.dn_maxblkid = 1025;
        meta.set_blkptr(0, ind_bps[0]);
        meta.set_blkptr(1, ind_bps[1]);
        let mut os_phys = ObjsetPhys::zeroed();
        os_phys.os_meta_dnode = meta;
        os_phys.os_type = 1; // DMU_OST_META
        let root_off = pool
            .sb
            .alloc_block(OBJSET_PHYS_SIZE_V3 as u64)
            .expect("alloc the root");
        let root_bp = pool
            .write_plain_block(
                OBJSET_PHYS_SIZE_V3 as u64,
                [root_off, 0, 0],
                ot::OBJSET,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &os_phys.to_bytes(),
                TXG,
            )
            .expect("write the root");

        // 4) The A→B import: the registry is keyed by the **flat** block id, so
        //    every interior's records land at their flat-addressed objids.
        let (sb, _smos, _msa, _log_sm) = c_root_superblock(
            &arc(),
            &exec,
            TXG,
            root_bp,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .expect("the c root");
        let got: alloc::collections::BTreeSet<u64> = sb
            .objset(MOS_OBJSET_ID)
            .expect("the MOS")
            .objects
            .keys()
            .copied()
            .collect();
        let want: alloc::collections::BTreeSet<u64> = recs
            .iter()
            .map(|&(flat, slot)| flat * SLOTS + slot)
            .collect();
        assert_eq!(
            got, want,
            "every interior's records, keyed by the flat block id"
        );
        // G4: the next id is the **lowest free** (this synthetic pool leaves
        // the low range — including id 1 — as holes), not `max + 1`. A
        // `max + 1` seed would skip the reusable holes C `dmu_object_alloc`
        // re-uses.
        assert_eq!(
            sb.next_objset_id,
            crate::dmu::space::next_free_id(&want),
            "next id reuses the lowest hole (G4)"
        );
    }

    #[test]
    fn open_from_c_root_rejects_a_hole_root() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (_pool, _root) = new_layout_pool(mem.clone());
        // No `kill_superblock`: a B→A-created pool has no superblock blob
        // (item 2), so `read_superblock` already fails into the C fallback.
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let err = DslPool::open_from_c_root(
            "tank",
            arc(),
            exec,
            TXG,
            BlkPtr::ZERO,
            VDEV,
            Some(ASHIFT),
            None,
            None,
            None,
        )
        .err()
        .expect("a hole root must fail");
        assert_eq!(err, Error::PoolNotFound);
    }

    // -- K5 D4/D6: snapshots (create / destroy / @tag / gates) ------------

    #[test]
    fn snapshot_create_charges_head_and_links_the_chain() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let free_before = pool.free_space();
        assert_eq!(
            pool.dataset(head_dsobj).expect("a").prop_used(),
            0,
            "a fresh head has no used space"
        );

        let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
        assert_ne!(s1, head_dsobj);

        // The head: the charge under `DD_USED_SNAP` (refer + 512K), the
        // chain advance, the snap-name entry, the child count.
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            head.prop_used(),
            DSL_DATASET_SPACE,
            "head used == refer + 512K"
        );
        assert_eq!(
            head.prop_refer(),
            0,
            "the snapshot adds no referenced bytes"
        );
        assert_eq!(
            head.dd.dd_used_breakdown[DD_USED_SNAP], DSL_DATASET_SPACE,
            "the charge is under DD_USED_SNAP"
        );
        assert_eq!(
            head.ds.ds_next_snap_obj, s1,
            "the head's chain advances to the new record"
        );
        assert_eq!(head.ds.ds_num_children, 1, "the head counts its snapshot");
        assert_eq!(head.snap_lookup("s1"), Some(s1));

        // The snapshot: its own record's charge under `DD_USED_HEAD`, zero
        // referenced (all shared with the head), the chain link at the
        // head's (empty) position. (`prop_used()` on a snapshot follows C
        // `dsl_get_used` — `ds_unique_bytes`, which is 0 here — so the
        // accounting is asserted on the dir record directly.)
        let snap = pool.dataset(s1).expect("the snapshot");
        assert_eq!(snap.name, "tank/a@s1");
        assert_eq!(
            snap.dd.dd_used_bytes, DSL_DATASET_SPACE,
            "the snapshot's own record"
        );
        assert_eq!(
            snap.prop_refer(),
            0,
            "a snapshot shares all data with the head"
        );
        assert_eq!(
            snap.ds.ds_prev_snap_obj, 0,
            "the head had no previous snapshot"
        );
        assert_eq!(snap.ds.ds_prev_snap_txg, 0);
        assert_eq!(snap.ds.ds_next_snap_obj, 0, "the head had no next snapshot");
        assert_eq!(snap.ds.ds_creation_txg, TXG.to_u64());

        // Resolvable by `@` name — both the in-memory map and the name ZAP.
        assert_eq!(pool.dataset_by_name("tank/a@s1").expect("@ name").dsobj, s1);
        assert_eq!(
            pool.name_lookup("tank/a@s1", TXG).expect("name map"),
            Some(s1),
            "the name ZAP carries the snapshot"
        );

        // The pool's free space: exactly one record object's worth.
        assert_eq!(free_before - pool.free_space(), DSL_DATASET_SPACE);

        // A second snapshot: the chain is newest-first — the head points to
        // the new one, which links to the old one.
        let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            head.ds.ds_next_snap_obj, s2,
            "the head's chain: newest first"
        );
        assert_eq!(head.ds.ds_num_children, 2);
        assert_eq!(
            pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
            s1,
            "s2 links to the previous snapshot"
        );
        assert_eq!(head.prop_used(), 2 * DSL_DATASET_SPACE, "both charges");
        assert_eq!(free_before - pool.free_space(), 2 * DSL_DATASET_SPACE);
    }

    #[test]
    fn snapshot_rejects_bad_tags_existing_and_snapshot_heads() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        pool.snapshot("a", "s1", TXG).expect("s1");

        // Already exists (C `zfs snapshot` → `EEXIST`).
        assert!(matches!(
            pool.snapshot("a", "s1", TXG),
            Err(Error::AlreadyExists)
        ));
        // Malformed tags.
        for tag in ["", "x/y", "a@b", "*"] {
            assert!(
                matches!(pool.snapshot("a", tag, TXG), Err(Error::InvalidArgument)),
                "tag {tag:?} must be rejected"
            );
        }
        // A snapshot of a snapshot (C: not a filesystem).
        assert!(matches!(
            pool.snapshot("a@s1", "x", TXG),
            Err(Error::NotSupported)
        ));
        assert!(matches!(
            pool.snapshot("tank/a@s1", "x", TXG),
            Err(Error::NotSupported)
        ));
        // No such head.
        assert!(matches!(
            pool.snapshot("nope", "s1", TXG),
            Err(Error::DatasetNotFound)
        ));
        // The gates left the pool unchanged.
        assert_eq!(pool.datasets().len(), 3, "root + a + a@s1");
    }

    #[test]
    fn snapshot_destroy_by_tag_unchains_and_returns_the_charge() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let free_before = pool.free_space();
        let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
        let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
        assert_ne!(s1, s2, "distinct snapshot objects");

        // Destroy the oldest (s1): the head's chain (newest-first) keeps
        // pointing at s2, and s2's link skips the freed record.
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
            .expect("destroy s1");
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            head.ds.ds_next_snap_obj, s2,
            "the head still points at the newest"
        );
        assert_eq!(
            pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
            0,
            "s2 skips s1"
        );
        assert_eq!(head.ds.ds_num_children, 1);
        assert_eq!(head.prop_used(), DSL_DATASET_SPACE, "s2's charge remains");
        assert_eq!(head.dd.dd_used_breakdown[DD_USED_SNAP], DSL_DATASET_SPACE);
        assert!(head.snap_lookup("s1").is_none(), "s1's name is gone");
        assert!(
            pool.dataset_by_name("tank/a@s1").is_none(),
            "no longer resolvable"
        );
        assert_eq!(
            pool.name_lookup("tank/a@s1", TXG).expect("name map"),
            None,
            "the name ZAP entry is gone"
        );
        assert_eq!(
            free_before - pool.free_space(),
            DSL_DATASET_SPACE,
            "exactly s2's record remains"
        );
        assert_eq!(pool.datasets().len(), 3, "root + a + a@s2");

        // Destroy of a missing tag (C `zfs destroy a@nope` → `ENOENT`), and
        // a partial failure does not touch the survivors.
        assert!(matches!(
            pool.destroy_snaps("a", vec!["nope".to_string()], TXG, false),
            Err(Error::DatasetNotFound)
        ));
        assert_eq!(pool.datasets().len(), 3, "nothing was freed");

        // Destroy the last one: the head is fully clean again.
        pool.destroy_snaps("a", vec!["s2".to_string()], TXG, false)
            .expect("destroy s2");
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(head.prop_used(), 0, "all charges back");
        assert_eq!(head.dd.dd_used_breakdown[DD_USED_SNAP], 0);
        assert_eq!(head.ds.ds_next_snap_obj, 0, "the chain is empty");
        assert_eq!(head.ds.ds_num_children, 0);
        assert_eq!(pool.free_space(), free_before, "the free space converged");
        assert_eq!(pool.datasets().len(), 2, "root + a");
    }

    #[test]
    fn snapshot_destroy_wildcard_and_at_name_routing() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let free_before = pool.free_space();
        for tag in ["s1", "s2", "s3"] {
            pool.snapshot("a", tag, TXG).expect(tag);
        }
        assert_eq!(pool.datasets().len(), 5, "root + a + 3 snapshots");

        // `@*` (wildcard) reclaims every snapshot.
        pool.destroy_snaps("a", vec!["*".to_string()], TXG, false)
            .expect("destroy @*");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        assert_eq!(pool.dataset(head_dsobj).expect("a").prop_used(), 0);
        assert_eq!(pool.free_space(), free_before, "all three charges back");
        assert_eq!(pool.datasets().len(), 2, "root + a");

        // `destroy_dataset` with an `@` name routes to the snapshot path.
        pool.snapshot("a", "s4", TXG).expect("s4");
        pool.destroy_dataset("a@s4", TXG, false, false)
            .expect("destroy via @");
        assert_eq!(pool.datasets().len(), 2);
        assert_eq!(pool.free_space(), free_before);

        // And an empty tag list is the wildcard too.
        pool.snapshot("a", "s5", TXG).expect("s5");
        pool.snapshot("a", "s6", TXG).expect("s6");
        pool.destroy_snaps("a", vec![], TXG, false)
            .expect("destroy (all)");
        assert_eq!(pool.datasets().len(), 2);
        assert_eq!(pool.free_space(), free_before);
    }

    #[test]
    fn snapshot_destroy_is_busy_for_holds_and_clones() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let s1 = pool.snapshot("a", "s1", TXG).expect("s1");

        // A user hold (C `EBUSY`: "cannot destroy 'NAME': dataset is busy").
        user_hold(&mut pool, s1, "h", 1, TXG).expect("hold");
        assert!(matches!(
            pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert_eq!(
            busy_message("destroy", "tank/a@s1"),
            "cannot destroy 'tank/a@s1': dataset is busy",
            "the OpenZFS EBUSY wording"
        );
        assert_eq!(pool.datasets().len(), 3, "the gate freed nothing");
        user_release(&mut pool, s1, "h", TXG).expect("release");

        // A clone (C `EBUSY` — `dd_clones` stays 0 until the D5 clone op).
        pool.dataset_mut(s1).expect("s1").dd.dd_clones = 1;
        assert!(matches!(
            pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert_eq!(pool.datasets().len(), 3);
        pool.dataset_mut(s1).expect("s1").dd.dd_clones = 0;

        // With both gates clear the destroy goes through.
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
            .expect("destroy after the gates clear");
        assert_eq!(pool.datasets().len(), 2, "root + a");
    }

    #[test]
    fn destroy_head_with_snapshots_is_busy_without_recursive() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let free_after_a = pool.free_space();
        pool.snapshot("a", "s1", TXG).expect("s1");
        pool.snapshot("a", "s2", TXG).expect("s2");

        // Without `-r` (C `zfs destroy tank/a` → `EBUSY`) — and the old bug
        // (the name-prefix scan not matching `head@tag`) would have orphaned
        // the snapshots; the gate refuses instead.
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert_eq!(pool.datasets().len(), 4, "root + a + a@s1 + a@s2");

        // With `-r`: the snapshots go first, then the head.
        pool.destroy_dataset("a", TXG, true, false)
            .expect("destroy -r");
        assert_eq!(pool.datasets().len(), 1, "only the root remains");
        assert_eq!(
            pool.free_space(),
            free_after_a + DSL_DATASET_SPACE,
            "the snapshots net out; the head's own record also returns"
        );
        assert_eq!(
            pool.name_lookup("tank/a@s2", TXG).expect("name map"),
            None,
            "no orphaned snapshot names"
        );
    }

    #[test]
    fn destroy_recursive_handles_snapshots_and_children_together() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        pool.create_dataset("a/b", TXG).expect("a/b");
        pool.snapshot("a", "s1", TXG).expect("s1");
        let free_after_a = pool.free_space();
        // No `-r`: busy (the snapshots gate first, then the children would).
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ));
        pool.destroy_dataset("a", TXG, true, false)
            .expect("destroy -r");
        assert_eq!(pool.datasets().len(), 1, "only the root remains");
        assert_eq!(
            pool.free_space(),
            free_after_a + 3 * DSL_DATASET_SPACE,
            "children + snapshots all reclaimed"
        );
        assert_eq!(pool.name_lookup("tank/a/b", TXG).expect("name map"), None);
        assert_eq!(pool.name_lookup("tank/a@s1", TXG).expect("name map"), None);
    }

    #[test]
    fn snapshot_destroy_is_order_independent() {
        // S03: destroying s1→s2 and s2→s1 must converge to the same
        // used / refer / chain / free-space state.
        let run = |order: (&str, &str)| {
            let mut pool = make_pool();
            pool.create_dataset("a", TXG).expect("a");
            let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
            pool.snapshot("a", "s1", TXG).expect("s1");
            pool.snapshot("a", "s2", TXG).expect("s2");
            pool.destroy_snaps("a", vec![order.0.to_string()], TXG, false)
                .expect(order.0);
            pool.destroy_snaps("a", vec![order.1.to_string()], TXG, false)
                .expect(order.1);
            let head = pool.dataset(head_dsobj).expect("a");
            (
                head.prop_used(),
                head.prop_refer(),
                head.ds.ds_next_snap_obj,
                head.ds.ds_num_children,
                pool.free_space(),
                pool.datasets().len(),
            )
        };
        assert_eq!(
            run(("s1", "s2")),
            run(("s2", "s1")),
            "S03: the destroy order must not change the convergent state"
        );
    }

    #[test]
    fn new_layout_snapshot_roundtrip() {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem);
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let free_after_a = pool.free_space();
        let head_dir = pool.dataset(head_dsobj).expect("a").ds.ds_dir_obj;

        let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(head.prop_used(), DSL_DATASET_SPACE, "the head's charge");
        assert_eq!(head.ds.ds_next_snap_obj, s1);
        assert_eq!(head.ds.ds_num_children, 1);
        let snap = pool.dataset(s1).expect("s1");
        assert_eq!(snap.name, "tank/a@s1");
        assert_eq!(
            snap.dd.dd_parent_obj, head_dir,
            "the head's dir is the parent"
        );
        assert_eq!(
            snap.dd.dd_head_dataset_obj, s1,
            "the snapshot's own dir head"
        );
        assert_eq!(pool.dataset_by_name("tank/a@s1").expect("@ name").dsobj, s1);
        assert!(
            pool.free_space() < free_after_a,
            "the seven record objects allocate space"
        );

        // `@`-name destroy routes through the snapshot path and converges
        // (the seed bpobj is freed with the rest).
        pool.destroy_dataset("a@s1", TXG, false, false)
            .expect("destroy via @");
        assert_eq!(pool.datasets().len(), 4, "base (root + $ORIGIN pair) + a");
        assert_eq!(pool.free_space(), free_after_a, "the space converged");
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(head.prop_used(), 0);
        assert_eq!(head.ds.ds_num_children, 0);
        assert_eq!(head.ds.ds_next_snap_obj, 0);

        // The head-with-snapshots gate holds on the NEW layout too, and the
        // full recursive destroy converges.
        pool.snapshot("a", "s2", TXG).expect("s2");
        assert!(matches!(
            pool.destroy_dataset("a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ));
        pool.destroy_dataset("a", TXG, true, false)
            .expect("destroy -r");
        assert_eq!(
            pool.datasets().len(),
            3,
            "only the base (root + $ORIGIN pair) remains"
        );
    }

    #[test]
    fn new_layout_snapshot_chain_survives_reopen() {
        // The K5 durability gate (the `write_dataset` fix's consequence 2):
        // the head's snapshot-chain fields are persisted to the dnode bonus
        // (not a dead block 0), so a reopen reconstructs the chain.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
        let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
        pool.sync(TXG).expect("sync");
        // Precondition: newest-first chain — head -> s2 -> s1 -> tail.
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            head.ds.ds_next_snap_obj, s2,
            "the head points at the newest"
        );
        assert_eq!(head.ds.ds_num_children, 2, "two snapshots");
        assert_eq!(
            pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
            s1,
            "the newest links to the older"
        );
        assert_eq!(
            pool.dataset(s1).expect("s1").ds.ds_next_snap_obj,
            0,
            "the oldest is the tail"
        );

        let root = pool.last_mos_root().expect("root");
        let ms_array = pool.metaslab_array_obj();
        let pool2 = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("reopen");

        // The chain survived the reopen (the bonus, not a dead block 0, is
        // the durable record — the consequence-2 regression this guards).
        let head2 = pool2.dataset(head_dsobj).expect("a");
        assert_eq!(
            head2.ds.ds_next_snap_obj, s2,
            "the head's newest link survives"
        );
        assert_eq!(head2.ds.ds_num_children, 2, "the child count survives");
        assert_eq!(
            pool2.dataset(s2).expect("s2").ds.ds_next_snap_obj,
            s1,
            "the newest still links to the older"
        );
        assert_eq!(
            pool2.dataset(s1).expect("s1").ds.ds_next_snap_obj,
            0,
            "the oldest is still the tail"
        );
    }

    // -- K5 clones + promote (the S02 gate) ----------------------------

    /// A shared setup: `tank/a` with a snapshot `tank/a@s1` and a clone
    /// `tank/a-clone` of that snapshot (OLD layout).
    fn clone_setup() -> (DslPool, u64, u64, u64) {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let snap_dsobj = pool.snapshot("a", "s1", TXG).expect("s1");
        pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
        let clone_dsobj = pool.dataset_by_name("tank/a-clone").expect("clone").dsobj;
        (pool, head_dsobj, snap_dsobj, clone_dsobj)
    }

    #[test]
    fn clone_create_sets_origin_and_gates_snapshot_destroy() {
        let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();

        // The clone's `origin` property + `dd_origin_obj` (C `dsl_dataset.c`
        // `dd_origin_obj = origin->ds_object`).
        let clone = pool.dataset(clone_dsobj).expect("clone");
        assert_eq!(
            clone.prop_origin(),
            "tank/a@s1",
            "the origin is the snapshot name"
        );
        assert_eq!(
            clone.dd.dd_origin_obj, snap_dsobj,
            "dd_origin_obj == the snapshot dsobj"
        );
        assert_eq!(
            clone.prop_type(),
            "filesystem",
            "a clone is a writable filesystem"
        );
        assert_eq!(
            clone.ds.ds_prev_snap_obj, snap_dsobj,
            "ds_prev_snap_obj links to the origin snapshot"
        );

        // The origin is a snapshot (type snapshot, the `@` name).
        let snap = pool.dataset(snap_dsobj).expect("snap");
        assert_eq!(snap.prop_type(), "snapshot");

        // The snapshot gains a clone ref — the `destroy_one_snap` gate.
        assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 1);
        assert!(
            matches!(
                pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
                Err(Error::TemporarilyUnavailable)
            ),
            "a cloned snapshot is EBUSY (the dd_clones gate)"
        );
        assert_eq!(pool.datasets().len(), 4, "root + a + a@s1 + a-clone");

        // The origin head is untouched (no usedrefreserv charge — the live
        // C probe pinned `usedrefreserv == 0` for clones; that slot is the
        // `refreservation` property, not clone space).
        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(head.prop_usedrefreserv(), 0, "no clone charge");
    }

    #[test]
    fn clone_create_rejects_bad_origin_and_existing_target() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");

        // The origin must be a `head@tag` snapshot (C `ENOTSUP`: "cannot
        // clone, it is not a snapshot").
        assert!(matches!(
            pool.clone_dataset("a", "a-clone", TXG),
            Err(Error::NotSupported)
        ));
        assert!(matches!(
            pool.clone_dataset("tank/a", "a-clone", TXG),
            Err(Error::NotSupported)
        ));

        // A missing parent (C `ENOENT`).
        assert!(matches!(
            pool.clone_dataset("a@s1", "nope/clone", TXG),
            Err(Error::DatasetNotFound)
        ));

        // Now with a real snapshot: the target must be absent (C `EEXIST`).
        pool.snapshot("a", "s1", TXG).expect("s1");
        pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
        assert!(matches!(
            pool.clone_dataset("a@s1", "a-clone", TXG),
            Err(Error::AlreadyExists)
        ));
    }

    #[test]
    fn clone_destroy_decrements_dd_clones_and_unblocks_snapshot() {
        let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();
        let _ = head_dsobj;
        assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 1);

        // Destroying the clone releases the snapshot's clone ref, so the
        // snapshot becomes destroyable (C `remove_clones_key` + the
        // `dd_clones` decrement).
        pool.destroy_dataset("a-clone", TXG, false, false)
            .expect("destroy the clone");
        assert!(pool.dataset(clone_dsobj).is_none(), "the clone is gone");
        assert_eq!(
            pool.dataset(snap_dsobj).expect("snap").dd.dd_clones,
            0,
            "the clone ref is released"
        );
        assert_eq!(pool.datasets().len(), 3, "root + a + a@s1");

        // The snapshot now destroys cleanly.
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
            .expect("destroy the snap");
        assert_eq!(pool.datasets().len(), 2, "root + a");
    }

    #[test]
    fn promote_swaps_roles_and_renames_the_snapshot() {
        let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();

        pool.promote_dataset("a-clone", TXG).expect("promote");

        // The clone is now the head: its origin clears.
        let new_head = pool.dataset(clone_dsobj).expect("clone");
        assert_eq!(
            new_head.prop_origin(),
            "",
            "the promoted clone's origin clears"
        );
        assert_eq!(new_head.dd.dd_origin_obj, 0);
        assert_eq!(new_head.prop_type(), "filesystem");

        // The origin head is now a clone of the (renamed) snapshot.
        let old_head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            old_head.prop_origin(),
            "tank/a-clone@s1",
            "the old head clones the renamed snap"
        );
        assert_eq!(
            old_head.dd.dd_origin_obj, snap_dsobj,
            "the old head's origin is the snap"
        );
        assert!(
            old_head.dd.dd_origin_obj != 0,
            "the old head is now a clone"
        );

        // The snapshot moved to the new head + was renamed `tank/a@s1` →
        // `tank/a-clone@s1` (C: the snap name is derived from the containing
        // head, which is now the promoted clone).
        assert!(
            pool.dataset_by_name("tank/a@s1").is_none(),
            "the old snapshot name is gone"
        );
        let new_snap = pool
            .dataset_by_name("tank/a-clone@s1")
            .expect("renamed snap");
        assert_eq!(new_snap.dsobj, snap_dsobj, "same snapshot record");
        assert_eq!(new_snap.name, "tank/a-clone@s1");
        assert_eq!(
            new_snap.dd.dd_clones, 1,
            "still one clone — now the old head"
        );

        // The snapshot now belongs to the promoted clone (the snapnames map).
        assert_eq!(
            new_head.snap_lookup("s1"),
            Some(snap_dsobj),
            "the promoted clone owns the snapshot"
        );
        assert!(old_head.snap_lookup("s1").is_none(), "the old head lost it");

        // The renamed snapshot is still destroyable only via its new head,
        // and is EBUSY while the old head (its clone) lives.
        assert!(matches!(
            pool.destroy_snaps("a-clone", vec!["s1".to_string()], TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));
        assert!(
            matches!(
                pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
                Err(Error::DatasetNotFound)
            ),
            "the old head no longer has the snapshot"
        );
    }

    #[test]
    fn promote_rejects_non_clone_and_snapshot() {
        let (mut pool, _head, _snap, _clone) = clone_setup();

        // Promoting a non-clone (C: "cannot promote 'NAME': not a cloned
        // filesystem").
        assert!(matches!(
            pool.promote_dataset("a", TXG),
            Err(Error::NotSupported)
        ));
        // Promoting a snapshot (C: "cannot promote 'NAME': snapshots can not
        // be promoted").
        assert!(matches!(
            pool.promote_dataset("a@s1", TXG),
            Err(Error::NotSupported)
        ));
        // A missing dataset.
        assert!(matches!(
            pool.promote_dataset("nope", TXG),
            Err(Error::DatasetNotFound)
        ));
        // The pool is unchanged.
        assert_eq!(pool.datasets().len(), 4);
    }

    // -- K5 D3.3/D3.4: block-level used / refer accounting --------------

    #[test]
    fn diduse_block_head_charges_own_head_and_refer() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        // A fresh head has no used space (the dataset record charge lives in
        // the pool's `used_space`, not the head's `dd_used_bytes`).
        assert_eq!(pool.dataset(dsobj).expect("a").prop_used(), 0);

        pool.diduse_block(dsobj, 4096, 8192);

        let a = pool.dataset(dsobj).expect("a");
        assert_eq!(a.prop_refer(), 4096, "referenced grew by the on-disk size");
        assert_eq!(
            a.ds.ds_uncompressed_bytes, 8192,
            "uncompressed grew by the logical size"
        );
        assert_eq!(a.prop_used(), 4096, "the head's own used grew");
        assert_eq!(
            a.dd.dd_used_breakdown[DD_USED_HEAD], 4096,
            "charged to the HEAD slot"
        );
        assert_eq!(a.blocks_born(), 4096, "the born counter moved");
        assert_eq!(pool.dirty_space_used(), 4096, "the pool's dirty space grew");
    }

    #[test]
    fn diduse_block_clone_charges_own_head() {
        let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
        let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
        let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
        let dirty_before = pool.dirty_space_used();
        assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_refer(), 0);

        pool.diduse_block(clone_dsobj, 4096, 8192);

        // C model (`dsl_dataset_apply_deltas`): the clone's born block
        // charges the *clone's own* dir; the origin head is untouched
        // (its `usedrefreserv` is only ever charged by
        // `set refreservation` / snapshot / clone-swap, which the MVP
        // does not model).
        let clone = pool.dataset(clone_dsobj).expect("clone");
        assert_eq!(clone.prop_refer(), 4096, "the clone's referenced grew");
        assert_eq!(
            clone.ds.ds_uncompressed_bytes, 8192,
            "the clone's uncompressed grew"
        );
        assert_eq!(clone.prop_used(), 4096, "the clone's own used grew");
        assert_eq!(
            clone.dd.dd_used_breakdown[DD_USED_HEAD], 4096,
            "charged to the clone's HEAD slot"
        );

        let head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(
            head.prop_used(),
            head_used_before,
            "the origin head's used is untouched"
        );
        assert_eq!(
            head.prop_usedrefreserv(),
            head_refr_before,
            "the origin head's usedrefreserv is untouched"
        );
        assert_eq!(
            pool.dirty_space_used(),
            dirty_before + 4096,
            "the pool's dirty space grew"
        );
    }

    #[test]
    fn unduse_block_unique_releases_the_charged_slot() {
        // Head: the block's space leaves the own `DD_USED_HEAD` slot.
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        pool.diduse_block(dsobj, 4096, 4096);
        assert_eq!(pool.dataset(dsobj).expect("a").prop_refer(), 4096);
        assert_eq!(pool.dataset(dsobj).expect("a").prop_used(), 4096);
        assert_eq!(pool.dirty_space_used(), 4096);

        pool.unduse_block(dsobj, 4096, 4096, false);
        assert_eq!(
            pool.dataset(dsobj).expect("a").prop_refer(),
            0,
            "referenced back"
        );
        assert_eq!(
            pool.dataset(dsobj).expect("a").prop_used(),
            0,
            "the head's used released"
        );
        assert_eq!(
            pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_HEAD],
            0
        );
        assert_eq!(pool.dirty_space_used(), 0, "the pool's dirty space cleared");

        // Clone: the block's space leaves the clone's own `DD_USED_HEAD`
        // (C model — the origin head is never touched by a clone's block).
        let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
        let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
        let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
        pool.diduse_block(clone_dsobj, 4096, 4096);
        assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_refer(), 4096);
        assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_used(), 4096);

        pool.unduse_block(clone_dsobj, 4096, 4096, false);
        assert_eq!(
            pool.dataset(clone_dsobj).expect("clone").prop_refer(),
            0,
            "the clone's referenced back"
        );
        assert_eq!(
            pool.dataset(clone_dsobj).expect("clone").prop_used(),
            0,
            "the clone's own used released"
        );
        assert_eq!(
            pool.dataset(clone_dsobj)
                .expect("clone")
                .dd
                .dd_used_breakdown[DD_USED_HEAD],
            0
        );
        assert_eq!(
            pool.dataset(head_dsobj).expect("a").prop_used(),
            head_used_before,
            "the origin head's used untouched"
        );
        assert_eq!(
            pool.dataset(head_dsobj).expect("a").prop_usedrefreserv(),
            head_refr_before,
            "the origin head's usedrefreserv untouched"
        );
    }

    #[test]
    fn remap_block_moves_used_head_to_snap_without_releasing_space() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        pool.diduse_block(dsobj, 4096, 4096);
        assert_eq!(
            pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_HEAD],
            4096
        );
        assert_eq!(
            pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_SNAP],
            0
        );
        let dirty_before = pool.dirty_space_used();

        // The block's space was unique to `a`; now a snapshot references it —
        // the dir's accounting moves `DD_USED_HEAD` → `DD_USED_SNAP` and the
        // dataset's referenced drops, but the pool's used space does not.
        pool.remap_block(dsobj, 4096, 4096);

        let a = pool.dataset(dsobj).expect("a");
        assert_eq!(
            a.dd.dd_used_breakdown[DD_USED_HEAD], 0,
            "the HEAD slot released"
        );
        assert_eq!(
            a.dd.dd_used_breakdown[DD_USED_SNAP], 4096,
            "the SNAP slot gained"
        );
        assert_eq!(
            a.prop_used(),
            4096,
            "dd_used_bytes unchanged (still referenced)"
        );
        assert_eq!(a.prop_refer(), 0, "referenced dropped (now shared)");
        assert_eq!(a.blocks_remapped(), 4096, "the remapped counter moved");
        assert_eq!(
            pool.dirty_space_used(),
            dirty_before,
            "no dirty delta (the space is still used)"
        );
    }

    #[test]
    fn promote_is_neutral_on_used() {
        let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
        // The clone owns some unique space, charged to its own dir (C model).
        pool.diduse_block(clone_dsobj, 4096, 4096);
        let clone_used_before = pool.dataset(clone_dsobj).expect("clone").prop_used();
        let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
        let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
        let dirty_before = pool.dirty_space_used();

        pool.promote_dataset("a-clone", TXG).expect("promote");

        let new_head = pool.dataset(clone_dsobj).expect("new head");
        let old_head = pool.dataset(head_dsobj).expect("old head");

        // C model: each dir already holds its own space, so promoting merely
        // swaps roles and moves no accounting — each dir keeps exactly what
        // it had, and the pool's dirty space is untouched (no block freed).
        assert_eq!(
            new_head.prop_used(),
            clone_used_before,
            "the promoted clone keeps its own used"
        );
        assert_eq!(
            old_head.prop_used(),
            head_used_before,
            "the old head keeps its own used"
        );
        assert_eq!(
            old_head.prop_usedrefreserv(),
            head_refr_before,
            "the old head's usedrefreserv untouched"
        );
        assert_eq!(
            pool.dirty_space_used(),
            dirty_before,
            "no dirty delta on promote"
        );
    }

    #[test]
    fn destroy_clone_releases_its_dirty_space() {
        let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();
        // The clone owns unique space, charged to its own dir (C model).
        pool.diduse_block(clone_dsobj, 4096, 4096);
        let clone_refer = pool.dataset(clone_dsobj).expect("clone").prop_refer();
        let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
        let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
        let dirty_before = pool.dirty_space_used();

        pool.destroy_dataset("a-clone", TXG, false, false)
            .expect("destroy the clone");
        assert!(pool.dataset(clone_dsobj).is_none(), "the clone is gone");

        // C model: the clone's unique space lived in its *own* dir (gone
        // with the record); only the pool's dirty space is released at
        // destroy — the origin head is untouched.
        assert_eq!(
            pool.dataset(head_dsobj).expect("a").prop_used(),
            head_used_before,
            "the origin head's used untouched"
        );
        assert_eq!(
            pool.dataset(head_dsobj).expect("a").prop_usedrefreserv(),
            head_refr_before,
            "the origin head's usedrefreserv untouched"
        );
        assert_eq!(
            pool.dirty_space_used(),
            dirty_before - clone_refer,
            "the pool's dirty space released the clone's space"
        );
        // The snapshot's clone ref is released (the `dd_clones` gate).
        assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 0);
    }

    #[test]
    fn new_layout_clone_and_promote_roundtrip() {
        // The NEW C-importable layout: the clone's `dd_origin_obj` lives in
        // the dir bonus, the child-map wiring + the promote swap + the
        // snapshot rename all ride on the dir tree.
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem);
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let snap_dsobj = pool.snapshot("a", "s1", TXG).expect("s1");
        pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
        let clone_dsobj = pool.dataset_by_name("tank/a-clone").expect("clone").dsobj;

        let clone = pool.dataset(clone_dsobj).expect("clone");
        assert_eq!(clone.prop_origin(), "tank/a@s1");
        assert_eq!(clone.dd.dd_origin_obj, snap_dsobj);
        assert_eq!(clone.prop_type(), "filesystem");
        assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 1);

        // The snapshot is EBUSY while cloned (the gate rides the NEW layout
        // record too).
        assert!(matches!(
            pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
            Err(Error::TemporarilyUnavailable)
        ));

        // Promote: the swap + the snapshot rename.
        pool.promote_dataset("a-clone", TXG).expect("promote");
        let new_head = pool.dataset(clone_dsobj).expect("clone");
        assert_eq!(new_head.prop_origin(), "");
        let old_head = pool.dataset(head_dsobj).expect("a");
        assert_eq!(old_head.prop_origin(), "tank/a-clone@s1");
        assert!(pool.dataset_by_name("tank/a@s1").is_none());
        let new_snap = pool
            .dataset_by_name("tank/a-clone@s1")
            .expect("renamed snap");
        assert_eq!(new_snap.dsobj, snap_dsobj);
        assert_eq!(new_snap.name, "tank/a-clone@s1");
        assert_eq!(new_snap.dd.dd_clones, 1);
    }

    #[test]
    fn new_layout_snapshot_survives_reopen() {
        // C `dsl_dataset_snapshot_sync` names the snapshot in the head's
        // `ds_snapnames_zapobj` (`tag → dsobj`); the re-import walk
        // (`materialize_snaps`) reads exactly that ZAP — so a snapshot must
        // be visible after a sync + reopen (root and child heads alike).
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let (mut pool, _root) = new_layout_pool(mem.clone());
        pool.create_dataset("a", TXG).expect("a");
        let root_snap = pool.snapshot("tank", "s1", TXG).expect("tank@s1");
        let child_snap = pool.snapshot("a", "b", TXG).expect("a@b");
        pool.sync(TXG).expect("the commit");

        // Reopen from the label's committed root (the `Spa` import path),
        // as `reopen_then_create_twice_does_not_clobber_cmos` does.
        let root = pool.last_mos_root().expect("the MOS root after the sync");
        let ms_array = pool.metaslab_array_obj();
        let mut pool = DslPool::open_from_c_root(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
            root,
            VDEV,
            Some(ASHIFT),
            None,
            ms_array,
            None,
        )
        .expect("reopen the pool");
        pool.restore_mos_offsets(root, TXG)
            .expect("restore the C-MOS offsets");

        assert_eq!(
            pool.dataset_by_name("tank")
                .expect("the root head")
                .snap_lookup("s1"),
            Some(root_snap),
            "the root's snap-name entry survives the reopen"
        );
        assert_eq!(
            pool.dataset_by_name("tank@s1").map(|d| d.dsobj),
            Some(root_snap),
            "the root snapshot is named after the reopen"
        );
        assert_eq!(
            pool.dataset_by_name("tank/a")
                .expect("the child head")
                .snap_lookup("b"),
            Some(child_snap),
            "the child's snap-name entry survives the reopen"
        );
        assert_eq!(
            pool.dataset_by_name("tank/a@b").map(|d| d.dsobj),
            Some(child_snap),
            "the child snapshot is named after the reopen"
        );
    }

    // -- dataset `reservation` (C `dsl_dataset_set_reservation`) ---------

    #[test]
    fn dataset_reservation_holds_pool_space() {
        use crate::dsl::prop::prop_set_reservation;
        let mut pool = make_pool();
        pool.create_dataset("data2", TXG).expect("create the child");
        let dsobj = pool.dataset_by_name("tank/data2").expect("dataset").dsobj;
        let avail0 = pool.space_available();
        // C `dsl_dataset_set_reservation`: the reservation stays charged
        // against the pool's available space.
        prop_set_reservation(&mut pool, dsobj, 1 << 20, TXG).expect("set 1 MiB");
        assert_eq!(pool.reservations_used(), 1 << 20);
        assert_eq!(pool.space_available(), avail0 - (1 << 20));
        // The C ENOSPC gate: a value past the available space is refused
        // (the old hold is already charged, so a raise needs the delta).
        let over = pool.space_available() + (1 << 20);
        assert!(
            matches!(
                prop_set_reservation(&mut pool, dsobj, over, TXG),
                Err(Error::NoSpaceLeft)
            ),
            "a reservation the pool cannot hold is refused"
        );
        // The record is stored locally (C `zfs get reservation` → `local`).
        let ds = pool.dataset(dsobj).expect("dataset");
        assert_eq!(
            ds.props.get("reservation").expect("reservation"),
            DslPropValue::Int(1 << 20)
        );
        assert!(matches!(
            ds.props.record("reservation").expect("record").source,
            crate::dsl::prop::DslPropSource::Local
        ));
        // The C `none` (0) releases the hold back to the pool.
        prop_set_reservation(&mut pool, dsobj, 0, TXG).expect("release");
        assert_eq!(pool.reservations_used(), 0);
        assert_eq!(pool.space_available(), avail0);
    }

    #[test]
    fn dataset_reservation_survives_a_reopen() {
        use crate::dsl::prop::prop_set_reservation;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("data2", TXG).expect("create the child");
        let dsobj = pool.dataset_by_name("tank/data2").expect("dataset").dsobj;
        prop_set_reservation(&mut pool, dsobj, 1 << 20, TXG).expect("set 1 MiB");
        let avail_held = pool.space_available();
        let _sb = pool.close();
        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        let ds2 = pool2
            .dataset_by_name("tank/data2")
            .expect("the dataset survives a reopen");
        assert_eq!(ds2.dsobj, dsobj);
        assert_eq!(
            ds2.props.get("reservation").expect("reservation"),
            DslPropValue::Int(1 << 20)
        );
        // The hold is charged on the reopened pool too (C: the reservation
        // is a durable dnode field, not a process-local hold).
        assert_eq!(pool2.reservations_used(), 1 << 20);
        assert_eq!(pool2.space_available(), avail_held);
    }

    // -- available-space reporting (C `dsl_get_available`) ------------------

    #[test]
    fn slop_floors_at_half_the_pool_on_small_pools() {
        let pool = make_pool();
        // The total space is the allocator's whole capacity (C
        // `spa_get_dspace`): free + used (the legacy layout keeps a
        // 1 MiB head, so this is the vdev size minus it).
        let total = pool.pool_total_space();
        assert!(total > 0);
        // C `spa_get_slop_space`: on a pool this small the `space >> 5`
        // term (256 KiB) loses to the floor `MIN(space / 2, 128 MiB)` —
        // the slop is HALF THE POOL, which is why a fresh C pool reports
        // `zfs list AVAIL` ≈ size/2.
        assert_eq!(pool.slop_space(), total / 2);
        // So the display base (C `dsl_pool_adjustedsize(NORMAL)`) is the
        // other half.
        assert_eq!(pool.pool_available_base(), total / 2);
    }

    #[test]
    fn available_root_is_pool_base_minus_root_used() {
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        let root_used = pool.dataset(root).expect("root").dd.dd_used_bytes;
        // C `dsl_dir_space_available` at the pool root: `quota` is capped
        // by the pool's adjusted size, so `available = base - used`.
        assert_eq!(
            pool.dataset_available(root),
            pool.pool_available_base() - root_used,
            "the root's available is the pool base minus its used"
        );
        // A quota-less child reports the parent's walk (the
        // `MIN(parentspace, quota - used)` with the unbounded quota —
        // the parent's space is the binding side here).
        pool.create_dataset("a", TXG).expect("a");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        assert_eq!(
            pool.dataset_available(a),
            pool.dataset_available(root),
            "a quota-less child walks up to its parent's space"
        );
    }

    #[test]
    fn child_available_bounded_by_parent_walk() {
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        pool.create_dataset("a", TXG).expect("a");
        pool.create_dataset("a/b", TXG).expect("a/b");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let b = pool.dataset_by_name("tank/a/b").expect("a/b").dsobj;
        let walk = pool
            .pool_available_base()
            .saturating_sub(pool.dataset(root).expect("root").dd.dd_used_bytes);
        // No quota anywhere: the whole chain reports the pool-root walk.
        assert_eq!(
            pool.dataset_available(a),
            walk,
            "a walks up to the pool base"
        );
        assert_eq!(pool.dataset_available(b), walk, "b walks up through a");
        // A quota on a bounds every level at and below it (C
        // `dsl_dir_set_quota` → `dd_quota`): b's `parentspace` is a's
        // bounded space.
        let q: u64 = 1 << 20;
        pool.dataset_mut(a).expect("a").dd.dd_quota = q;
        let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
        assert_eq!(
            pool.dataset_available(a),
            q - a_used,
            "a is capped at quota - used"
        );
        assert!(
            pool.dataset_available(a) < walk,
            "the quota binds below the pool walk"
        );
        assert_eq!(
            pool.dataset_available(b),
            pool.dataset_available(a),
            "b inherits a's bounded space"
        );
    }

    #[test]
    fn reservation_rollup_raises_parent_used_and_caps_available() {
        use crate::dsl::prop::prop_set_reservation;
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        pool.create_dataset("a", TXG).expect("a");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
        let used0 = pool.dataset(root).expect("root").dd.dd_used_bytes;
        let avail0 = pool.dataset_available(root);
        let a_avail0 = pool.dataset_available(a);
        const HOLD: u64 = 1 << 20;

        prop_set_reservation(&mut pool, a, HOLD, TXG).expect("set 1 MiB");

        // C `dsl_dir_set_reservation_sync_impl`'s delta: `MAX(used, new) -
        // MAX(used, old)` — the hold covers the used space, so the parent
        // takes `HOLD - a_used`.
        let delta = HOLD - a_used;
        let root_dd = &pool.dataset(root).expect("root").dd;
        assert_eq!(
            root_dd.dd_used_bytes,
            used0 + delta,
            "the rollup charges the parent's used"
        );
        assert_eq!(
            root_dd.dd_used_breakdown[DD_USED_CHILD_RSRV], delta,
            "the class is DD_USED_CHILD_RSRV"
        );
        // The C `ZFS_DEBUG` sum invariant: `dd_used_bytes == Σ breakdown`.
        assert_eq!(
            root_dd.dd_used_bytes,
            root_dd.dd_used_breakdown.iter().sum::<u64>(),
            "the breakdown sums to the used space"
        );
        assert_eq!(
            pool.dataset_available(root),
            avail0 - delta,
            "the same hold out of the root's available"
        );
        // The child's own available is UNCHANGED: its hold's excess over
        // the used space comes straight back as headroom (C
        // `dsl_dir_space_available`'s `dd_reserved` branch), exactly
        // offsetting the rollup.
        assert_eq!(
            pool.dataset_available(a),
            a_avail0,
            "the child's own hold is headroom, not a loss"
        );
        assert_eq!(pool.dataset(a).expect("a").dd.dd_reserved, HOLD);

        // `none` (0) rolls the hold back (C: the negative delta).
        prop_set_reservation(&mut pool, a, 0, TXG).expect("release");
        assert_eq!(
            pool.dataset(root).expect("root").dd.dd_used_bytes,
            used0,
            "the release restores the parent's used"
        );
        assert_eq!(
            pool.dataset_available(root),
            avail0,
            "the release restores the root's available"
        );
        assert_eq!(pool.dataset(a).expect("a").dd.dd_reserved, 0);
    }

    #[test]
    fn refreservation_rollup_and_headroom() {
        use crate::dsl::prop::prop_set_refreservation;
        let mut pool = make_pool();
        let root = pool.root_dsobj();
        pool.create_dataset("a", TXG).expect("a");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let unique = pool.dataset(a).expect("a").ds.ds_referenced_bytes;
        let a_used0 = pool.dataset(a).expect("a").dd.dd_used_bytes;
        let root_used0 = pool.dataset(root).expect("root").dd.dd_used_bytes;
        let a_avail0 = pool.dataset_available(a);
        const HOLD: u64 = 1 << 20;

        prop_set_refreservation(&mut pool, a, HOLD, TXG).expect("set 1 MiB");

        // C `dsl_dataset_set_refreservation_sync_impl`'s delta: `MAX(0,
        // new - unique) - MAX(0, old - unique)` — charged to the
        // dataset's OWN dir (the `usedrefreserv` class) and rolled up.
        let delta = (i128::from(HOLD) - i128::from(unique)).max(0) as u64;
        let a_dd = &pool.dataset(a).expect("a").dd;
        assert_eq!(
            a_dd.dd_used_breakdown[DD_USED_REFRSRV], delta,
            "the class is DD_USED_REFRSRV"
        );
        assert_eq!(
            a_dd.dd_used_bytes,
            a_used0 + delta,
            "the hold is charged to the dataset's own used (C usedrefreserv)"
        );
        assert_eq!(
            pool.dataset(root).expect("root").dd.dd_used_bytes,
            root_used0 + delta,
            "and rolled up into the parent"
        );
        // Net effect on the child's own available: unchanged — the rollup
        // is exactly offset by the `dsl_get_available` headroom (the
        // hold's excess over the unique space).
        assert_eq!(
            pool.dataset_available(a),
            a_avail0,
            "refreservation is headroom, not a loss"
        );

        // `none` (0) releases: the negative delta unwinds own + parent.
        prop_set_refreservation(&mut pool, a, 0, TXG).expect("release");
        assert_eq!(
            pool.dataset(a).expect("a").dd.dd_used_bytes,
            a_used0,
            "the release restores the dataset's used"
        );
        assert_eq!(
            pool.dataset(root).expect("root").dd.dd_used_bytes,
            root_used0,
            "and the parent's"
        );
    }

    #[test]
    fn refquota_caps_available() {
        use crate::dsl::prop::prop_set;
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        let walk = pool.dataset_available(a);
        // C `dsl_get_available`: a non-zero `refquota` caps the available
        // at `refquota - referenced` (0 once the referenced space reaches
        // the cap).
        const CAP: u64 = 1 << 20;
        prop_set(&mut pool, a, "refquota", DslPropValue::Int(CAP), TXG).expect("set refquota");
        assert_eq!(
            pool.dataset_available(a),
            CAP,
            "referenced is 0 — the cap is the full refquota"
        );
        assert!(
            pool.dataset_available(a) < walk,
            "the cap binds below the walk"
        );
        // Exhaustion: referenced space past the cap → 0.
        pool.dataset_mut(a).expect("a").ds.ds_referenced_bytes = CAP + 4096;
        assert_eq!(
            pool.dataset_available(a),
            0,
            "an exhausted refquota leaves no space"
        );
    }

    #[test]
    fn quota_caps_the_dir_walk() {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        // Charge used space (C `dsl_dataset_diduse_space`) so the
        // quota-exhaustion branch is reachable (a fresh dataset's dir is
        // zero-used).
        pool.diduse_space(a, 8192);
        let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
        assert_eq!(a_used, 8192);
        // C `dsl_dir_set_quota` → `dd_quota`: the dir walk caps the
        // dataset at `quota - used`.
        let q: u64 = 1 << 20;
        pool.dataset_mut(a).expect("a").dd.dd_quota = q;
        assert_eq!(
            pool.dataset_available(a),
            q - a_used,
            "a quota caps the walk at quota - used"
        );
        // C `dsl_dir_space_available`: `used > quota → 0`.
        pool.dataset_mut(a).expect("a").dd.dd_quota = 4096; // below a_used
        assert_eq!(
            pool.dataset_available(a),
            0,
            "past the quota, the walk is 0"
        );
    }

    #[test]
    fn reservation_rollup_survives_a_reopen() {
        use crate::dsl::prop::prop_set_reservation;
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let mut pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            TXG,
        )
        .expect("create");
        pool.create_dataset("a", TXG).expect("a");
        let root = pool.root_dsobj();
        let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
        prop_set_reservation(&mut pool, a, 1 << 20, TXG).expect("set 1 MiB");
        let used_held = pool.dataset(root).expect("root").dd.dd_used_bytes;
        let avail_held = pool.dataset_available(root);
        let _sb = pool.close();
        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
        )
        .expect("open");
        // The rollup is a dir-record fact (`dd_used_bytes` + the
        // `DD_USED_CHILD_RSRV` breakdown class), so it survives the
        // reopen: the root's used and available still reflect the hold.
        let dd = &pool2.dataset(root).expect("root").dd;
        assert_eq!(dd.dd_used_bytes, used_held, "the rollup survives a reopen");
        assert!(
            dd.dd_used_breakdown[DD_USED_CHILD_RSRV] > 0,
            "the DD_USED_CHILD_RSRV class carries the hold"
        );
        assert_eq!(
            pool2.dataset_available(root),
            avail_held,
            "the available still reflects the hold"
        );
    }
}
