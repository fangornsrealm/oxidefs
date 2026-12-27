// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool layout constants and the on-disk bonus / key encodings.

use super::*;

use oxidefs_kernel::{EntropyError, EntropySource, SplitMixEntropy};

/// The name ZAP's object in MOS (C `dp_names`).
pub(super) const NAME_ZAP_OBJ: u64 = 1;

/// The MOS objset's default data block size (the objset-record blocksize —
/// `Objset::create`'s `blocksize`, and the `dn_datablksz` fallback for an
/// object that carries no explicit per-object size): 4096. Distinct from the
/// per-object block sizes this engine writes — 512 B micro, 128 KiB BPOBJ /
/// history / space-map, 16 KiB config / sync-bpobj — and from the **default a
/// C `zap_create` object gets** (512, C `dnode_allocate`'s `blocksize == 0`
/// branch, `dnode.c:733`): C's per-object block sizes are the finding #4 table,
/// not this objset default.
pub(super) const MOS_BLOCKSIZE: u64 = 4096;

/// The history / `ms_unflushed` block size (C `SPA_OLD_MAXBLOCKSIZE` = 128 KiB).
/// Distinct from the 1 MiB `SPA_MAXBLOCKSIZE` the data path uses — the D1/D2
/// objects (the `history` log and the `ms_unflushed` array) are `128 << 10`,
/// **not** `SPA_MAXBLOCKSIZE`.
pub(super) const OLD_MAXBLOCKSIZE: u64 = 128 << 10;

/// The deferred-sync bplist's block size (C `spa.c:7302`: `bpobj_alloc(
/// spa->spa_meta_objset, 1 << 14, ...)`): 16 KiB — smaller than the other
/// MOS BPOBJs' `SPA_OLD_MAXBLOCKSIZE` (128 KiB).
pub(super) const SYNC_BPOBJ_BLOCKSIZE: u64 = 1 << 14;

/// The data-objset root's bookmark **level** (K9 G3.1): the `objset_phys_t`
/// sits above the meta-dnode's block tree, so it must key **above** the
/// dnode-tree levels (0..=[`MAX_NLEVELS`]-1) — the MOS root's same
/// distinct-level convention (the MOS root keys at level 2, above its level-1
/// interior and level-0 array blocks). Keying the data root at level 0 would
/// alias dnode-array block 0 (`(dsobj, 0, 0, 0)`) under one ARC key: the ARC
/// serves hits by key alone, so a read of array block 0 would return the
/// cached 4096-byte root instead of the 16 KiB dnode array.
pub(super) const DATA_ROOT_LV: u64 = MAX_NLEVELS as u64;

/// The volume data object's bonus length (C "ZVOL" SA layout: `volsize` +
/// `volblocksize`, 8 bytes each — the MVP's raw bonus, FINDINGS D2).
pub(super) const ZVOL_BONUS_LEN: usize = 16;

/// The userref entry object's bonus length (C `sizeof(dsl_userref_phys_t)`
/// = 128, `dsl_userhold.c`): `dr_time` (seconds since epoch) at offset 0.
pub(super) const DSL_USERREF_PHYS_SIZE: usize = 128;

/// The pool config object's data block size (C `SPA_CONFIG_BLOCKSIZE`,
/// `include/sys/spa.h` = 1 << 14): the config is written as full 16 KiB blocks.
pub(super) const SPA_CONFIG_BLOCKSIZE: u64 = 1 << 14;

/// The space-map object's data block size (C `space_map.c`:
/// `sm->sm_datablksz = 1 << 17`): the entry-word body is written as full
/// 128 KiB blocks (the oracle `dblksz`).
pub(super) const SPACE_MAP_BLOCKSIZE: u64 = 1 << 17;

/// The space-map dnodes' interior-block shift (C `space_map_ibs = 14`,
/// `space_map.c:61` — `space_map_alloc` allocates them via
/// `dmu_object_alloc_ibs(..., space_map_ibs, ...)`), instead of the
/// `zfs_default_ibs = 17` every other dnode carries.
pub(super) const SPACE_MAP_IBS: u8 = 14;

/// The metaslab-array object's data block size (C: the object array is the
/// default `MIN_BLKSIZE`; the body is one LE u64 per metaslab, padded).
pub(super) const METASLAB_ARRAY_BLOCKSIZE: u64 = MIN_BLKSIZE;

/// The space-map body's encode→write fixed-point cap (K9 item 4): a space map
/// records its **own** body-block allocations, so each write grows the body a
/// little until the reused blocks stop adding new entries — with in-place
/// reuse this converges in a couple of passes (C `space_map_sync` re-syncs the
/// txg until no new space is allocated). The cap guards against a runaway map.
pub(super) const SYNC_SPACE_MAP_MAX_PASSES: usize = 8;

/// The free bpobj's bonus length (C `BPOBJ_SIZE_V2` — the 2.4.4 oracle value;
/// `bpo_havefreed` stays false at this size, so no free-entry table is needed).
pub(super) const FREE_BPOBJ_BONUS_LEN: usize = 48;

/// The deadlist's bonus length (C `sizeof(dsl_deadlist_phys_t)` = 320).
pub(super) const DEADLIST_BONUS_LEN: usize = 320;

/// The on-disk layout a pool was written with (K2a Step 2): the OLD name-ZAP
/// layout (C `dp_names`, the K2 MVP) or the NEW C-importable dir-tree layout
/// (the `create_with_config` object graph). [`DslPool::open`] detects which
/// the pool carries and reconstructs accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DslLayout {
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
#[must_use]
pub(super) fn zvol_bonus(volsize: u64, volblocksize: u64) -> [u8; ZVOL_BONUS_LEN] {
    let mut b = [0u8; ZVOL_BONUS_LEN];
    b[0..8].copy_from_slice(&volsize.to_le_bytes());
    b[8..16].copy_from_slice(&volblocksize.to_le_bytes());
    b
}

/// The userref entry object's bonus bytes (C `dsl_userref_phys_t`,
/// `dsl_userhold.c` — a 128-byte record whose only field is `dr_time`):
/// `dr_time` (seconds since epoch) LE in the first 8 bytes, the rest pad.
#[must_use]
pub(super) fn dsl_userref_bonus(time: u64) -> [u8; DSL_USERREF_PHYS_SIZE] {
    let mut b = [0u8; DSL_USERREF_PHYS_SIZE];
    b[0..8].copy_from_slice(&time.to_le_bytes());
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
///
/// `creation_time` is the dir's `dd_creation_time` (C `dsl_dir.c:974`
/// `ddphys->dd_creation_time = gethrestime_sec()`): the wall-clock seconds
/// at creation (Finding #3 — C pools carry the per-run create time, not 0).
///
/// Returns a heap buffer: the record is a 256 B value, and the create path
/// calls this ~5× in one function — by-value `[u8; 256]` returns gave the
/// `create_with_config` frame a per-call-site ~512 B stack cost (the
/// 16 KiB kernel stack budget, M3 blocker).
#[must_use]
#[inline(never)]
pub(super) fn dsl_dir_bonus(
    creation_time: u64,
    head: u64,
    parent: u64,
    childmap: u64,
    props: u64,
    flags: u64,
    origin: u64,
    clones: u64,
) -> Vec<u8> {
    let rec = DslDirPhys {
        dd_creation_time: creation_time,
        dd_head_dataset_obj: head,
        dd_parent_obj: parent,
        dd_child_dir_zapobj: childmap,
        dd_props_zapobj: props,
        dd_flags: flags,
        dd_origin_obj: origin,
        dd_clones: clones,
        ..DslDirPhys::zeroed()
    };
    let mut out = vec![0u8; DSL_DIR_PHYS_SIZE];
    out[..DSL_DIR_PHYS_SIZE].copy_from_slice(&rec.to_bytes());
    out
}

/// C `UNIQUE_MASK` (include/sys/unique.h, `UNIQUE_BITS 56`): the
/// `unique_create()` space a `ds_fsid_guid` is drawn from — a **mutable**
/// 56-bit id, versus the immutable 64-bit `ds_guid` (C
/// `dsl_dataset.c:1202-1204` assigns the two independently).
pub(super) const UNIQUE_MASK: u64 = (1u64 << 56) - 1;

/// One non-zero 64-bit random draw (C `random_get_pseudo_bytes(&x, 8)` /
/// `spa_generate_guid`), with a no-panics fallback for the (effectively dead)
/// entropy-error path: a deterministic SplitMix64 draw over a fixed seed.
/// `getrandom` is infallible on Linux, so the fallback is a safety net, not a
/// source (the no-panics kernel invariant).
pub(super) fn draw_guid(entropy: &Arc<dyn EntropySource>) -> u64 {
    loop {
        let v = entropy
            .u64()
            .unwrap_or_else(|_| SplitMixEntropy::default().u64().unwrap_or(1));
        if v != 0 {
            return v;
        }
    }
}

/// A 56-bit random value distinct from `guid` (C `unique_create()`,
/// dsl_dataset.c:1202 — the `ds_fsid_guid`).
pub(super) fn draw_fsid(entropy: &Arc<dyn EntropySource>, guid: u64) -> u64 {
    loop {
        let v = draw_guid(entropy) & UNIQUE_MASK;
        if v != guid {
            return v;
        }
    }
}

/// An odd, non-zero ZAP micro-header salt (C `mz_salt = (db ^ tx ^
/// (obj << 1)) | 1`, zap_micro.c:846).
pub(super) fn draw_zap_salt(entropy: &Arc<dyn EntropySource>) -> u64 {
    draw_guid(entropy) | 1
}

/// `n` random bytes (C `random_get_pseudo_bytes(buf, n)`) — the pool-dir
/// `checksum_salt` (32 bytes, `intlen = 1`).
///
/// # Errors
///
/// [`Error::Io`] / [`Error::NotSupported`] on an entropy draw failure.
pub(super) fn draw_bytes(entropy: &Arc<dyn EntropySource>, n: usize) -> OxideResult<Vec<u8>> {
    let mut buf = vec![0u8; n];
    entropy.fill(&mut buf).map_err(|e| match e {
        EntropyError::Io => Error::Io,
        EntropyError::Unavailable => Error::NotSupported,
    })?;
    Ok(buf)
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
///
/// Returns a heap buffer: the record is a 336 B value, and the create path
/// calls this ~6× in one function — by-value `[u8; 336]` returns gave the
/// `create_with_config` frame a per-call-site ~672 B stack cost (the
/// 16 KiB kernel stack budget, M3 blocker).
#[must_use]
#[inline(never)]
pub(super) fn dsl_dataset_bonus(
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
    bp: BlkPtrRaw,
) -> Vec<u8> {
    let rec = DslDatasetPhys {
        ds_dir_obj: dir,
        ds_prev_snap_obj: prev,
        ds_prev_snap_txg: prev_txg,
        ds_next_snap_obj: next,
        ds_next_clones_obj: next_clones,
        ds_snapnames_zapobj: snapmap,
        ds_num_children: num_children,
        ds_creation_time: creation_time,
        // C dsl_dataset.c:1209 — a dataset born at TXG_INITIAL is stored as 1.
        ds_creation_txg: crate::dsl::dataset::ondisk_txg(creation_txg),
        ds_deadlist_obj: deadlist,
        ds_fsid_guid: fsid,
        ds_guid: guid,
        ds_flags: flags,
        ds_bp: bp,
        ..DslDatasetPhys::zeroed()
    };
    let mut out = vec![0u8; DSL_DATASET_PHYS_SIZE];
    out[..DSL_DATASET_PHYS_SIZE].copy_from_slice(&rec.to_bytes());
    out
}

/// A ZAP's block 0: a fresh (entry-less) micro header (with salt `salt`)
/// padded to `blocksize` (C `mzap_create_impl` — the inline entries follow
/// the 64-byte header).
pub(super) fn zap_block0(blocksize: u64, salt: u64) -> Vec<u8> {
    let header = MzapHeader::micro(salt, 0).to_bytes();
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
pub(super) fn deadlist_key(txg: u64) -> [u8; 8] {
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
pub(super) fn zap_map_key(zapobj: u64) -> [u8; 8] {
    deadlist_key(zapobj)
}

/// The `EMPTY_BPOBJ` feature's on-disk GUID (C `SPA_FEATURE_EMPTY_BPOBJ`'s
/// `fi_guid`, `zfeature_common.c`) — the `features_for_write` ZAP key that
/// carries its refcount (B1, 99.08; C `spa_feature_decr` →
/// `feature_do_action` reads / writes exactly this key).
pub(super) const EMPTY_BPOBJ_GUID: &[u8] = b"com.delphix:empty_bpobj";

/// A crrd `rrd_t` table (C `zfs_crrd.h`): 515 little-endian u64 —
/// `head, tail, length` + 256 × `{rrdd_time, rrdd_txg}`.
///
/// `fresh` (a pool created this txg): the single entry lands in the **months**
/// table only (C `dbrrd_add` — `curtime` since epoch exceeds the 30-day
/// threshold), as `{rrdd_time = now, rrdd_txg = txg}` at entry 0 with
/// `head = 0`, `tail = 1`, `length = 1`; minutes and days stay all-zero.
#[must_use]
pub(super) fn txg_log_time_table(now: u64, txg: u64, months: bool) -> Vec<u8> {
    // Heap words (the 515-word record is a 4 KiB value — never on the kernel
    // task stack, the M3 blocker).
    let mut words = vec![0u64; 515];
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

/// The ditto replicas of a blkptr in DVA order (C `BP_GET_NDVAS` — the
/// non-empty `blk_dva` slots), each as `(vdev, offset + 1)`; unused replicas
/// are `(0, 0)`. A C MOS block carries the block at three distinct offsets (C
/// `spa_max_replication` triplication on the mirror); a single-copy block
/// (dataset data, C `os_copies == 1`) carries one. The offset is stored `+1`
/// so a live replica at **offset 0** (C allocates from asize 0 up) stays
/// distinguishable from the `(0, 0)` sentinel; consumers decode with `-1`.
pub(super) fn replica_offsets(bp: &BlkPtr) -> [(u64, u64); 3] {
    let mut offs = [(0u64, 0u64); 3];
    let mut i = 0;
    for dva in bp.blk_dva.iter() {
        if !dva.is_empty() {
            offs[i] = (dva.vdev, dva.offset + 1);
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
pub(super) struct MosBlock {
    /// The ditto-replica `(vdev, offset + 1)` pairs (unused replicas are
    /// `(0, 0)`; the `+1` keeps a live replica at offset 0 distinct from the
    /// sentinel).
    pub(super) offs: [(u64, u64); 3],
    /// The block's **stored psize** the `offs` were allocated at (C
    /// `BP_GET_PSIZE`). Both consumers assume psize units: the
    /// `assemble_mos_root` in-place guard compares it against this pass's
    /// `stored`, and `free_block_replicas` scales it to the RAID-Z
    /// reservation internally (`psize_to_asize`) before hitting the space
    /// map — the same scale the `alloc_block_replicas` side applies. (The
    /// DVA `asize` is that reservation; it is not this field.)
    pub(super) asize: u64,
    /// OX made this reservation (freeable); `false` = C-owned (leak, never
    /// free).
    pub(super) ours: bool,
}

/// One on-disk block pointer (C `blkptr_t`, 128 bytes).
pub(super) const BP_SIZE: usize = mem::size_of::<BlkPtrRaw>();

/// Overwrite one 128-byte block-pointer slot of a fixture block's bytes
/// with `bp`'s on-disk form (the re-point: the parent's bp bytes are what
/// the C reader follows, so its DVA / sizes / digest / fill must match the
/// freshly written child).
pub(super) fn zpl_patch_bp(buf: &mut [u8], offset: usize, bp: &BlkPtr) {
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
pub(super) fn write_full_blocks(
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
