// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test fixtures for the `dsl::pool` tests.

use super::*;

/// The D1/D2 layout for the 2-leaf test pool (a single-disk `Disk`/`File`
/// pair under one top), matching the leaf count and metaslab count
/// (one — the 8 MiB test vdev tiles to a single 16 MiB metaslab at the
/// Klaras shift floor) `create_with_config` gets.
pub(super) fn test_zaps() -> VdevZapLayout {
    VdevZapLayout::new(2, 1)
}

/// A fresh 2-leaf test pool (the D1/D2 layout under [`test_zaps`]) — the
/// shared fixture for the D1/D2 L4 pins below.
pub(super) fn create_tank() -> DslPool {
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
        entropy(),
        TXG,
    )
    .expect("create_with_config")
}

// -- L4 parity pins: the O4 D2 (ds_creation_time) / D3 (fsid ≠ guid) --

/// Recursively pin the config `vdev_tree`'s per-vdev ZAP keys to the
/// [`VdevZapLayout`] ids (the `children` nvlist arrays are the tree's
/// edges; the keys are stamped in `node_config`'s three independent
/// `if`s — root, top, leaf).
pub(super) fn pin_vdev_tree(
    node: &Nvlist,
    zaps: &VdevZapLayout,
    leaf: &mut usize,
    saw: &mut [bool; 2],
) {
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
pub(super) fn assert_ditto_shape(bp: BlkPtr, ctx: &str) {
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

/// Walk the MOS meta-dnode's dnode array (level 1 or 2) into the raw
/// on-disk type histogram — every live dnode as `(objid, dn_type,
/// dn_bonustype)`. The array blocks are LZ4 (D3), so each is decompressed
/// to its 16 KiB logical size before the 512-byte slots are read. This is
/// exactly the set a C `zpool import` reads back for the type histogram.
pub(super) fn mos_dnodes(mem: &Arc<Mutex<Vec<u8>>>, root: &BlkPtr) -> Vec<(u64, u8, u8)> {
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
        let bytes = lz4_decompress(&raw_ind, ind.lsize as usize).expect("interior decompresses");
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

pub(super) fn arc() -> ArcCache {
    ArcCache::new(1 << 20)
}

/// The tests' entropy source (Component 4): a deterministic
/// `SplitMixEntropy` fixture with a per-instance seed — the `ds_guid` /
/// `ds_fsid_guid` / ZAP salt / `checksum_salt` draws the create path makes
/// are reproducible across runs (C draws them from `random_get_pseudo_bytes`;
/// the oracle masks the values, so shape is what the pins check), and two
/// pools in one test get distinct streams (no GUID collisions).
pub(super) fn entropy() -> oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource> {
    use core::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = 0x853c_49e6_748f_ea9b + NEXT.fetch_add(1, Ordering::Relaxed);
    oxidefs_kernel::entropy_arc(oxidefs_kernel::SplitMixEntropy::with_seed(seed))
}

// -- K9 Work Item E (B→A create seeding): the C space allocator ---------

pub(super) fn make_pool() -> DslPool {
    DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::new(VDEV as usize)),
        entropy(),
        TXG,
    )
    .expect("create pool")
}

/// Read a block at the data-region `offset` (a raw physical read) off
/// the shared in-memory device.
pub(super) fn read_block(mem: &Arc<Mutex<Vec<u8>>>, offset: u64, len: usize) -> Vec<u8> {
    let z = zio_read_phys(TXG, ZioPriority::SyncRead, offset, len as u64);
    let err = z.execute(&MockExecutor::with_memory(mem.clone()));
    assert!(err.is_ok(), "read at {offset}");
    z.data_slice()
}

/// A C-importable (NEW-layout) pool with the full `Spa::create` C-MOS
/// commit (data-objset root → root `ds_bp` wiring → MOS root assembly →
/// durable superblock, the crash-consistent order), returning the pool
/// and the last-assembled MOS root.
pub(super) fn new_layout_pool(mem: Arc<Mutex<Vec<u8>>>) -> (DslPool, BlkPtr) {
    new_layout_pool_of(mem, VDEV)
}

/// `new_layout_pool` with an explicit device size (the `8 MiB` `VDEV`
/// is too small to leave free AVAIL after the pool's own metadata, so
/// the `refquota`-cap test uses a larger pool where the cap is binding).
///
/// The D1/D2 layout's space-map set is sized by the group's geometry —
/// the same `(asize >> metaslab_shift_for(asize))` the production create
/// derives (`spa/create.rs`) — so a 64 MiB pool (KLARAS shift floor 24 →
/// 4 metaslabs) gets 4 space maps, not the 8 MiB pool's 1. The `2`
/// leaf count is the test device's shape and is independent of size.
pub(super) fn new_layout_pool_of(mem: Arc<Mutex<Vec<u8>>>, size: u64) -> (DslPool, BlkPtr) {
    let ms_count = (size >> metaslab_shift_for(size)).max(1) as usize;
    let zaps = VdevZapLayout::new(2, ms_count);
    let mut pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        size,
        ASHIFT,
        None,
        &zaps,
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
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
pub(super) fn assert_cmos_consistent(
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
        let bytes = lz4_decompress(&raw_ind, ind.lsize as usize).expect("interior decompresses");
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
        .and_then(|s| s.first())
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
        let block =
            lz4_decompress(&raw_array, array.lsize as usize).expect("the array block decompresses");
        let slot = DnodePhys::from_bytes(&block[within..within + DNODE_MIN_SIZE]);
        assert_ne!(
            slot.dn_type,
            ot::NONE,
            "the dnode array packs the dataset {dsobj}'s record (a live dnode)"
        );
    }
}

/// One `TX_TRUNCATE` itx, built from the real on-disk record types
/// (C `zfs_replay_truncate`'s input shape).
pub(super) fn truncate_itx(foid: u64, newsize: u64) -> Itx {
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
pub(super) fn add_log_state(
    pool: &mut DslPool,
    unflushed_txg: u64,
    logs: &[(u64, Vec<(u64, u64, MapType)>)],
) -> Vec<u64> {
    // The log space-map objects (body + `SpaceMapPhys` bonus).
    let log_objs: Vec<u64> = {
        let mut mos = Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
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
        (*pool.sb) = *mos.close();
        objs
    };
    // The log ZAP: `{hex txg -> log object}` (C `zap_add_int_key`).
    {
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap = Zap::open(
            (*pool.sb).clone(),
            MOS_OBJSET_ID,
            test_zaps().log_spacemap_zap,
            &io,
        )
        .expect("open the log ZAP");
        for (i, (log_txg, _)) in logs.iter().enumerate() {
            zap.update(format!("{:x}", log_txg).as_bytes(), log_objs[i], &io)
                .expect("add the log ZAP entry");
        }
        (*pool.sb) = *zap.close();
    }
    // The `ms_unflushed` array: metaslab 0's txg = `unflushed_txg` (C
    // `metaslab_update_ondisk_flush_data` — one LE u64 per metaslab).
    {
        let mut mos = Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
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
        (*pool.sb) = *mos.close();
    }
    log_objs
}

/// A shared setup: `tank/a` with a snapshot `tank/a@s1` and a clone
/// `tank/a-clone` of that snapshot (OLD layout).
pub(super) fn clone_setup() -> (DslPool, u64, u64, u64) {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let snap_dsobj = pool.snapshot("a", "s1", TXG).expect("s1");
    pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
    let clone_dsobj = pool.dataset_by_name("tank/a-clone").expect("clone").dsobj;
    (pool, head_dsobj, snap_dsobj, clone_dsobj)
}
