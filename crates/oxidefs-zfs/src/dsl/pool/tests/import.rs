// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: opening C-created pools (import) + C-replay.

use super::common::*;
use super::*;

#[test]
pub(super) fn reopen_then_create_twice_does_not_clobber_cmos() {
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
        entropy(),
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
pub(super) fn close_and_open_roundtrip_preserves_state() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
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
        entropy(),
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
pub(super) fn open_rejects_a_wrong_pool_name() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let pool = DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
        TXG,
    )
    .expect("create");
    let _sb = pool.close();
    let err = match DslPool::open(
        "other",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        TXG,
        entropy(),
    ) {
        Ok(_) => panic!("a wrong pool name must fail"),
        Err(e) => e,
    };
    assert_eq!(err, Error::PoolNotFound);
}

#[test]
pub(super) fn inconsistent_dataset_is_swept_on_open() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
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
        entropy(),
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
pub(super) fn inconsistent_dataset_with_resume_state_is_kept_on_open() {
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
        entropy(),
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
        entropy(),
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

#[test]
pub(super) fn c_root_superblock_reconstructs_the_object_registry() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (pool, root) = new_layout_pool(mem.clone());
    let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
    let (sb, _top_space_maps, _log_sm_objs) = c_root_superblock(
        &arc(),
        &exec,
        TXG,
        root,
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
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
    // G4 (C `dmu_object_alloc` reuses holes): the import seeds the next id
    // at the **lowest free** id, not one past the highest. Under the
    // chunk-model layout (obj 1 + 32–70; ids 2–31 are C's never-allocated
    // churn, parity plan §1.8-A) that lowest free id is the first churn
    // hole — exactly where C's post-import allocator lands (obj-0 rejected,
    // `dmu_object_next` finds hole 2 in block 0, §1.8-A steps 7–8).
    assert_eq!(
        sb.next_objset_id,
        crate::dmu::space::next_free_id(&want),
        "next id = lowest free (G4), not max + 1"
    );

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
pub(super) fn import_seeds_next_id_from_holes() {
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
            [(off.0, off.1 + 1), (0, 0), (0, 0)],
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
            [(root_off.0, root_off.1 + 1), (0, 0), (0, 0)],
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_phys.to_bytes(),
            TXG,
        )
        .expect("write the root");

    let (sb, _top_space_maps, _log_sm) = c_root_superblock(
        &arc(),
        &exec,
        TXG,
        root_bp,
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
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
pub(super) fn c_data_objset_registry_is_dense_over_sparse_leaves() {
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
            [(off0.0, off0.1 + 1), (0, 0), (0, 0)],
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
            [(off4.0, off4.1 + 1), (0, 0), (0, 0)],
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
            [(off1.0, off1.1 + 1), (0, 0), (0, 0)],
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
            [(root_off.0, root_off.1 + 1), (0, 0), (0, 0)],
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
pub(super) fn c_import_accepts_a_log_spacemap_unflushed_object() {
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
            [(body_off.0, body_off.1 + 1), (0, 0), (0, 0)],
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
            [(off.0, off.1 + 1), (0, 0), (0, 0)],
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
            [(root_off.0, root_off.1 + 1), (0, 0), (0, 0)],
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_phys.to_bytes(),
            TXG,
        )
        .expect("write the root");

    // The A→B import: accepts the unflushed object without decoding it.
    let (sb, _top_space_maps, _log_sm) = c_root_superblock(
        &arc(),
        &exec,
        TXG,
        root_bp,
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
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
pub(super) fn open_from_c_root_roundtrips_the_datasets() {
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
        entropy(),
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

/// A→B import of a C pool that carries log-spacemap state: importing the
/// log pool (the top ZAP addressable) must replay the non-empty log onto
/// the base maps (the A→B write-leg fix), whereas an identical pool C has
/// not crashed into (no log state) imports with the same run free.
#[test]
pub(super) fn import_replays_c_log_spacemaps() {
    // The baseline: an identical C pool with no log state (a clean C
    // export — an empty `log_spacemap_zap` and an all-zero `ms_unflushed`
    // array). Its 4 MiB run is free, so the contrast isolates the replay.
    //
    // The baseline is a **fresh** pool (no sync): C lazy-opens the space
    // maps and the `metaslab_array` (C `vdev_metaslab_create` /
    // `metaslab_array_alloc`), so a fresh pool has **no** `metaslab_array`
    // object on disk. The import's `metaslab_array = None` case is the
    // all-free / lazy group — exactly the fresh-pool state. (The log pool
    // below **does** sync, so its `metaslab_array` is materialized and is
    // passed through as-is.)
    let base_mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (_base_pool, base_root) = new_layout_pool(base_mem.clone());
    let base_ms_array: Option<u64> = None; // fresh pool → no metaslab array (C lazy-opens it)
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
        entropy(),
    )
    .expect("baseline import (no log state)");
    let base_g = base
        .sb()
        .c_space
        .as_ref()
        .expect("a C-model pool installs a space allocator");
    assert!(
        !base_g.first().unwrap().is_allocated(LOG_POS_A),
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
        entropy(),
    )
    .expect("import (log replayed)");
    let g = replay
        .sb()
        .c_space
        .as_ref()
        .expect("a C-model pool installs a space allocator");
    assert!(
        g.first().unwrap().is_allocated(LOG_POS_A),
        "the replayed run is now allocated (the A→B import fix)"
    );
}

/// The replay's skip rule (C `spa_ld_log_sm_cb`): a log strictly before a
/// metaslab's unflushed txg is not re-applied (it is already folded into
/// that metaslab's space map), but a log at the unflushed txg is. Without
/// the unflushed array (top ZAP absent) there is nothing to skip, so every
/// log is applied.
#[test]
pub(super) fn import_skips_logs_before_unflushed_txg() {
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
        entropy(),
    )
    .expect("import (no unflushed array — all logs applied)");
    let base_g = base.sb().c_space.as_ref().expect("a space allocator");
    let base_alloc = base_g.alloc_space();
    assert!(
        base_g.first().unwrap().is_allocated(LOG_POS_A),
        "the txg-2 run is applied (no unflushed array to skip it)"
    );
    assert!(
        base_g.first().unwrap().is_allocated(LOG_POS_B),
        "the txg-5 run is applied"
    );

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
        entropy(),
    )
    .expect("import (unflushed array read)");
    let g = replay.sb().c_space.as_ref().expect("a space allocator");
    assert!(
        !g.first().unwrap().is_allocated(LOG_POS_A),
        "the txg-2 run (before the unflushed txg) stays free — C's skip rule"
    );
    assert!(
        g.first().unwrap().is_allocated(LOG_POS_B),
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
pub(super) fn import_fails_when_unflushed_txg_has_no_log() {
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
        entropy(),
    );
    assert!(
        matches!(res, Err(Error::Corrupt)),
        "an unflushed txg with no matching log fails the import (C ENOENT)"
    );
}

#[test]
pub(super) fn c_props_zap_loads_mountpoint_refquota_and_sources() {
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
    (*pool.sb) = {
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap = Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, props_zapobj, &io).expect("open");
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
        *zap.close()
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
        entropy(),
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
        crate::dsl::prop::prop_resolve_chain(&pool2, data_dsobj, "mountpoint").expect("mountpoint");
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

// -- P3.1 (99.08): the refuse-never-corrupt gate (A→B open) -------------
//
// The gate is evaluated at [`DslPool::open_from_c_root`] over the pool's
// durable state (the feature ZAPs + the datasets' props records) and every
// mutating verb refuses with [`Error::NotSupported`] (C's "not supported"
// class) while the pool stays readable — meta-rule 3 (99.08 §0): refuse,
// never corrupt.

#[test]
pub(super) fn gate_refuses_an_unmodeled_active_feature() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.sync(TXG).expect("sync the B→A pool");

    // Activate a feature of the 47-feature table that is not in OX's
    // modeled active set (`com.delphix:bookmarks`: modeled-table, refcount
    // 0 at create) — the P3.1 feature-half violation (99.08 §2 P3.1):
    // a known GUID active (refcount > 0) outside the modeled set.
    (*pool.sb) = {
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut dir =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        let for_write = dir
            .lookup(b"features_for_write", &io)
            .expect("features_for_write");
        dir.close();
        let mut zap =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, for_write, &io).expect("the feature ZAP");
        zap.update(b"com.delphix:bookmarks", 1, &io)
            .expect("activate bookmarks (refcount 1)");
        *zap.close()
    };
    // The ZAP update rewrote the MOS dnode array in place (`sync_c_view_in_place`):
    // the durable root's meta-dnode blkptr is stale relative to the fresh
    // primary replica. Mark the MOS dirty so the sync re-runs
    // `assemble_mos_root` and refreshes the durable root (fixing the mirror
    // failover that would otherwise serve the stale secondary replica).
    pool.mos_dirty = true;
    pool.sync(TXG)
        .expect("sync (persist the feature activation)");
    let new_root = pool.last_mos_root().expect("a refreshed MOS root");

    // The A→B import: the gate evaluates the durable state and refuses.
    let mut pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        new_root,
        VDEV,
        Some(ASHIFT),
        None,
        None,
        None,
        entropy(),
    )
    .expect("open_from_c_root (the import itself is fine)");

    // Every mutating verb refuses with the C "not supported" class ...
    assert_eq!(
        pool2.create_dataset("x", TXG),
        Err(Error::NotSupported),
        "create refuses an unmodeled active feature"
    );
    assert_eq!(
        pool2.destroy_dataset("tank", TXG, false, false),
        Err(Error::NotSupported),
        "destroy refuses an unmodeled active feature"
    );
    assert_eq!(
        pool2.snapshot("tank", "s", TXG),
        Err(Error::NotSupported),
        "snapshot refuses an unmodeled active feature"
    );
    // ... while the read-only surface stays open (C imports and lists such
    // a pool without issue — only the mutating verbs are refused).
    let stats = pool2
        .feature_stats(TXG)
        .expect("feature_stats is read-only");
    assert_eq!(
        stats.get_u64("com.delphix:bookmarks"),
        Some(1),
        "the activation is visible to the read-only stats"
    );
}

#[test]
pub(super) fn gate_refuses_a_deduped_dataset() {
    // The `8 MiB` `VDEV` leaves no free AVAIL after the pool's own
    // metadata (see `c_props_zap_loads_mountpoint_refquota_and_sources`),
    // so the dataset create below needs the larger pool.
    const BIG_VDEV: u64 = 64 << 20;
    let mem = Arc::new(Mutex::new(vec![0u8; BIG_VDEV as usize]));
    let (mut pool, _root) = new_layout_pool_of(mem.clone(), BIG_VDEV);
    pool.create_dataset("data", TXG)
        .expect("create the dataset");

    // C's `zfs set dedup=on tank/data`: a props-ZAP record (C stores the
    // property only in the dataset's props ZAP — the dnode bonus carries
    // the ZAP id) — the P3.1 props-half violation: `dedup` off its modeled
    // `off` value.
    let props_zapobj = pool
        .dataset_by_name("tank/data")
        .expect("the dataset")
        .dd
        .dd_props_zapobj;
    assert_ne!(
        props_zapobj, 0,
        "a NEW-layout dataset allocates a props ZAP"
    );
    (*pool.sb) = {
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut zap =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, props_zapobj, &io).expect("open the ZAP");
        // `dedup` is a string property (intsz=1, NUL-terminated C string).
        zap.update_raw(b"dedup", b"on\0", 1, 3, &io)
            .expect("dedup=on");
        *zap.close()
    };
    pool.sync(TXG).expect("sync (persist the props ZAP)");
    let new_root = pool.last_mos_root().expect("a refreshed MOS root");

    let mut pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        new_root,
        BIG_VDEV,
        Some(ASHIFT),
        None,
        None,
        None,
        entropy(),
    )
    .expect("open_from_c_root (the import itself is fine)");

    // OX's free path cannot model dedup blocks — every mutating verb
    // refuses rather than risk a corruption (meta-rule 3).
    assert_eq!(
        pool2.create_dataset("x", TXG),
        Err(Error::NotSupported),
        "create refuses a deduped dataset"
    );
    assert_eq!(
        pool2.destroy_dataset("data", TXG, false, false),
        Err(Error::NotSupported),
        "destroy refuses a deduped dataset"
    );
    assert_eq!(
        pool2.snapshot("data", "s", TXG),
        Err(Error::NotSupported),
        "snapshot refuses a deduped dataset"
    );
}

#[test]
pub(super) fn gate_allows_the_modeled_fresh_pool() {
    // The fresh pool's active feature set (the twelve) + the clean dataset
    // props are inside OX's modeled set — the gate must stay open (the
    // 12 refcounts must not trip it) and the A→B write path works.
    const BIG_VDEV: u64 = 64 << 20;
    let mem = Arc::new(Mutex::new(vec![0u8; BIG_VDEV as usize]));
    let (mut pool, _root) = new_layout_pool_of(mem.clone(), BIG_VDEV);
    pool.sync(TXG).expect("sync (materialize the space maps)");
    let root = pool.last_mos_root().expect("the MOS root");
    let ms_array = pool.metaslab_array_obj();

    let mut pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        root,
        BIG_VDEV,
        Some(ASHIFT),
        None,
        ms_array,
        None,
        entropy(),
    )
    .expect("open_from_c_root");
    pool2
        .restore_mos_offsets(root, TXG)
        .expect("restore the C-MOS offsets");

    // The modeled pool accepts the mutating verbs (no refusal).
    pool2
        .create_dataset("data", TXG)
        .expect("the modeled pool accepts a create");
    pool2.sync(TXG).expect("sync the created dataset");
}

// -- G3: the A→B write path (import → create → sync → C re-import) ----

#[test]
pub(super) fn a_to_b_import_opens_a_dataset_objset_readonly() {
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
        entropy(),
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
pub(super) fn c_root_superblock_rejects_a_hole_root() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (_pool, _root) = new_layout_pool(mem.clone());
    let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
    let err = c_root_superblock(
        &arc(),
        &exec,
        TXG,
        BlkPtr::ZERO,
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
        None,
    )
    .unwrap_err();
    assert_eq!(err, Error::PoolNotFound);
}

#[test]
pub(super) fn c_root_superblock_rejects_a_non_meta_root() {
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
            [(0, off + 1), (0, 0), (0, 0)],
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
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
        None,
    )
    .unwrap_err();
    assert_eq!(err, Error::Corrupt);
}

#[test]
pub(super) fn resolve_ashift_pinned_by_smp_alloc() {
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
pub(super) fn c_root_superblock_multi_interior_blocks() {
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
                [(off.0, off.1 + 1), (0, 0), (0, 0)],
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
                [(off.0, off.1 + 1), (0, 0), (0, 0)],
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
            [(root_off.0, root_off.1 + 1), (0, 0), (0, 0)],
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_phys.to_bytes(),
            TXG,
        )
        .expect("write the root");

    // 4) The A→B import: the registry is keyed by the **flat** block id, so
    //    every interior's records land at their flat-addressed objids.
    let (sb, _top_space_maps, _log_sm) = c_root_superblock(
        &arc(),
        &exec,
        TXG,
        root_bp,
        &[TopSpaceImport {
            vdev_id: 0,
            vdev_size: VDEV,
            ashift_hint: Some(ASHIFT),
            ms_shift_hint: None,
            metaslab_array: None,
            noalloc: false,
            draid_row: 0, // non-dRAID test pools
        }],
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
pub(super) fn open_from_c_root_rejects_a_hole_root() {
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
        entropy(),
    )
    .err()
    .expect("a hole root must fail");
    assert_eq!(err, Error::PoolNotFound);
}

// -- K5 D4/D6: snapshots (create / destroy / @tag / gates) ------------
