// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: dataset destruction + C-parity clone bookkeeping.

use super::common::*;
use super::*;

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
pub(super) fn clone_destroy_updates_origin_clone_bookkeeping_c_parity() {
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
        let mut mos = Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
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
            zap_block0(MOS_BLOCKSIZE, 0x603d95c6a909b2e5),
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
            zap_block0(MOS_BLOCKSIZE, 0x603d95c6a909b2e5),
            TXG,
            &pool.arc,
            &pool.exec,
        )
        .expect("the dir-clones micro header");
        (*pool.sb) = *mos.close();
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
        entropy(),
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
pub(super) fn clone_bookkeeping_lazily_creates_the_origin_zaps_c_parity() {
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
pub(super) fn c_shape_defer_parks_the_origin_snap() {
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
pub(super) fn c_shape_non_defer_refuses_a_cloned_origin_snap() {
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
pub(super) fn c_shape_free_keeps_the_shared_dir_and_unchains_the_head() {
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
pub(super) fn ox_shape_last_clone_destroy_reclaims_parked_snapshot() {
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
    let _head_objs = {
        let head = pool.dataset(head_dsobj).expect("the head");
        (
            head.ds.ds_dir_obj,
            head.dd.dd_child_dir_zapobj,
            head.dd.dd_props_zapobj,
        )
    };
    // The head's (re-cloned at snapshot create) deadlist — distinct from the
    // snap's (the head's OLD deadlist).
    let head_deadlist = pool
        .dataset(head_dsobj)
        .expect("the head")
        .ds
        .ds_deadlist_obj;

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
    // C-shape (G4: `shared_dir` is true): the snap SHARES the head's dir,
    // so the dir / child map / props belong to the head and **survive**;
    // only the snap's own ds record (freed above) + its deadlist (the
    // head's OLD deadlist) are freed.
    for obj in [
        snap_objs.0, // == head's dir (shared)
        snap_objs.1, // == head's child map (shared)
        snap_objs.2, // == head's props (shared)
    ] {
        if obj != 0 {
            assert!(
                mos.objects.contains_key(&obj),
                "the shared dir object {obj} survives (it is the head's)"
            );
        }
    }
    // The snap's deadlist (the head's OLD deadlist) is freed; the head's
    // NEW deadlist survives.
    assert!(
        !mos.objects.contains_key(&snap_objs.4),
        "the snap's deadlist (the head's OLD deadlist) is freed"
    );
    assert!(
        mos.objects.contains_key(&head_deadlist),
        "the head's (re-cloned) deadlist survives"
    );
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
pub(super) fn ox_shape_two_clones_first_keeps_parked_second_reclaims() {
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
        pool.snap_clone_count(snap_dsobj, TXG).expect("clone count"),
        2,
        "D5: two clone refs in the clones ZAP"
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
        pool.snap_clone_count(snap_dsobj, TXG).expect("clone count"),
        1,
        "D5: one clone ref remains"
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

#[test]
pub(super) fn destroy_refuses_root_held_and_nonrecursive() {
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
pub(super) fn destroy_recursive_reclaims_space() {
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
pub(super) fn a_to_b_write_path_frees_and_destroys_a_dataset() {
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
        entropy(),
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
    // Obj 36's two body blocks are stored exactly as C stores them: blk 0 is
    // the baseline rewrite through the **normal** write path — a dataset data
    // block at the pool's `compression=off` default, so plain (logical
    // 16 KiB); blk 1 is the fixture's **assembly-time** block, LZ4-compressed
    // (the C `dmu_write_policy`/`ismd` metadata form — every ZPL-tree block is
    // LZ4 even on an `off` pool), so it occupies only its `lz4_stored_size`.
    let blk1_stored = crate::compress::lz4_stored_size(z::OBJ36_1)
        .expect("the fixture's obj 36 blk 1 is LZ4-storable");
    assert_eq!(
        freed,
        (z::OBJ36_0.len() + blk1_stored) as u64 + crate::dmu::space::DNODE_BYTES,
        "the freed bytes are obj 36's two body blocks (blk 0 plain at the data-block `off` default, blk 1 its assembly-time LZ4 stored size) + its dnode record — the baseline write moved the record off the array slot (a standalone allocation now, not the shared array's, so it frees; a still-C-view record would not)"
    );
    pool.close_dataset_objset(data2_dsobj, os);
    pool.sync(TXG).expect("sync (re-pack with the slot zeroed)");
    assert_eq!(
        pool.free_space(),
        f_setup
            + pool.sb.reserved_bytes(z::OBJ36_0.len() as u64)
            + pool.sb.reserved_bytes(blk1_stored as u64)
            + pool.sb.reserved_bytes(crate::dmu::space::DNODE_BYTES),
        "no double-free, no leak: each freed block returns its **unit-rounded** reservation (the metaslab charges whole 4 KiB units — C `metaslab_block_alloc` verifies P2PHASE(size, 1 << vdev_ashift)), so the plain 16 KiB block returns 4 units while the LZ4-stored block and the 512-byte record each round up to one full unit — the free returns the reservation, not the raw stored size"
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
        entropy(),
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
        entropy(),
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
pub(super) fn c_origin_shared_empty_bpobj_decrements_and_frees_only_at_zero() {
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
            (*pool1.sb).clone(),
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
        (*pool1.sb) = *mos.close();
        n
    };
    let feat_write = {
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap =
            Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        let fw = zap
            .lookup(b"features_for_write", &io)
            .expect("the `features_for_write` key");
        let _ = zap.close();
        fw
    };
    {
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap =
            Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        zap.update(b"empty_bpobj", n, &io)
            .expect("wire `empty_bpobj -> N`");
        (*pool1.sb) = *zap.close();
    }
    {
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap = Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, feat_write, &io)
            .expect("features_for_write");
        zap.update(EMPTY_BPOBJ_GUID, 2, &io)
            .expect("seed the refcount at 2");
        (*pool1.sb) = *zap.close();
    }
    for name in ["data", "data2"] {
        let dlist = pool1
            .dataset_by_name(&format!("tank/{name}"))
            .expect("the dataset")
            .ds
            .ds_deadlist_obj;
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap = Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, dlist, &io).expect("the deadlist");
        zap.update(&deadlist_key(0), n, &io)
            .expect("seed the deadlist at the shared bpobj");
        (*pool1.sb) = *zap.close();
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
        entropy(),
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
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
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
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, fw, &io).expect("features_for_write");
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
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        assert!(
            dir.lookup(b"empty_bpobj", &io).is_err(),
            "the `empty_bpobj` key is removed on refcount 0"
        );
        let fw = dir
            .lookup(b"features_for_write", &io)
            .expect("features_for_write");
        let _ = dir.close();
        let mut fzap =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, fw, &io).expect("features_for_write");
        assert_eq!(
            fzap.lookup(EMPTY_BPOBJ_GUID, &io),
            Ok(0),
            "the refcount entry is kept at 0 (C `feature_sync` writes, never deletes, the count)"
        );
        let _ = fzap.close();
    }
}

#[test]
pub(super) fn c_origin_destroy_frees_the_deadlist_bpobj() {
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
            (*pool1.sb).clone(),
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
        (*pool1.sb) = *mos.close();
        n
    };
    {
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap = Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, dlist, &io).expect("the deadlist");
        zap.update(&deadlist_key(0), n, &io)
            .expect("seed the deadlist at the plain bpobj");
        (*pool1.sb) = *zap.close();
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
        entropy(),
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
pub(super) fn c_origin_destroy_frees_the_head_errlog() {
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
            (*pool1.sb).clone(),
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
                zap_block0(MOS_BLOCKSIZE, 0x603d95c6a909b2e5),
                TXG,
                &pool1.arc,
                &pool1.exec,
            )
            .expect("the ZAP header");
        }
        (*pool1.sb) = *mos.close();
        (scrub, last, per_ds_scrub, per_ds_last)
    };
    let key = zap_map_key(dsobj); // C `zap_add_int_key`'s hex form
    {
        let io = ZapIo::new(TXG, &pool1.arc, &pool1.exec);
        let mut zap =
            Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, scrub, &io).expect("the scrub top ZAP");
        zap.update(&key, per_ds_scrub, &io)
            .expect("wire the scrub per-ds errlog");
        (*pool1.sb) = *zap.close();
        let mut zap =
            Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, last, &io).expect("the last top ZAP");
        zap.update(&key, per_ds_last, &io)
            .expect("wire the last per-ds errlog");
        (*pool1.sb) = *zap.close();
        let mut dir =
            Zap::open((*pool1.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
        dir.update(b"errlog_scrub", scrub, &io)
            .expect("wire `errlog_scrub`");
        dir.update(b"errlog_last", last, &io)
            .expect("wire `errlog_last`");
        (*pool1.sb) = *dir.close();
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
        entropy(),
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
            let mut zap = Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, top, &io).expect("the top ZAP");
            assert!(
                zap.lookup(&key, &io).is_err(),
                "the `{top}` top ZAP's entry is removed"
            );
            let _ = zap.close();
        }
    }
}

#[test]
pub(super) fn destroy_head_with_snapshots_is_busy_without_recursive() {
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
pub(super) fn destroy_recursive_handles_snapshots_and_children_together() {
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
pub(super) fn destroy_clone_releases_its_dirty_space() {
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

/// `oxide-clone-destroy-broke-live-read` regression pin: the head, its
/// snapshot, and its clone share ONE data objset (byte-identical `ds_bp` —
/// C's model). Destroying the clone must leave the surviving head's live
/// data readable (C: the shared dnode records / structural blocks belong to
/// every survivor and are freed only when the LAST reference dies). This is
/// the NEW-layout (C-importable) shape — a `zfs mount` / `zfs list` after
/// `zfs destroy cl1` would hit exactly this.
#[test]
pub(super) fn clone_destroy_leaves_origin_live_file_readable() {
    use crate::dsl::zpl_fixture as z;
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    // A fresh `ofs` process: reopen from the durable MOS root (C root +
    // metaslab array) and restore the in-memory MOS offsets.
    let open = |mem: Arc<Mutex<Vec<u8>>>, root: BlkPtr, ms_array: u64| {
        let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
        let mut p = DslPool::open_from_c_root(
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
        .expect("reopen (fresh process)");
        p.restore_mos_offsets(root, TXG)
            .expect("restore the mos offsets");
        p
    };
    // 1) Create the head and write a live file object (born in the head's
    //    data objset — the head, its snapshot, and the clone will share it).
    let (mut pool1, _root) = new_layout_pool(mem.clone());
    pool1
        .sync(TXG)
        .expect("sync the B\u{2192}A pool (materialize the space maps)");
    pool1.create_dataset("data", TXG2).expect("create data");
    pool1.sync(TXG2).expect("sync (wire data's data objset)");
    let data_dsobj = pool1.dataset_by_name("tank/data").expect("data").dsobj;
    {
        let mut os = pool1
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open data's data objset");
        os.write(36, 0, z::OBJ36_0.to_vec(), TXG, &arc(), &pool1.exec)
            .expect("write obj 36");
        pool1.close_dataset_objset(data_dsobj, os);
    }
    pool1.sync(TXG).expect("sync (re-pack the data objset)");
    let root1 = pool1.last_mos_root().expect("the MOS root");
    let ms_array = pool1
        .metaslab_array_obj()
        .expect("the metaslab_array object");

    // 2) Snapshot (a fresh `ofs` process).
    let mut pool2 = open(mem.clone(), root1, ms_array);
    pool2.snapshot("data", "snap1", TXG).expect("snapshot");
    pool2.sync(TXG).expect("sync (wire the snapshot)");
    let root2 = pool2.last_mos_root().expect("the MOS root");

    // 3) Clone (a fresh `ofs` process) — the clone shares the head's
    //    data objset (`ds_bp`).
    let mut pool3 = open(mem.clone(), root2, ms_array);
    pool3
        .clone_dataset("data@snap1", "cl1", TXG)
        .expect("clone");
    pool3.sync(TXG).expect("sync (wire the clone)");
    let root3 = pool3.last_mos_root().expect("the MOS root");

    // 4) Pre-destroy control: the head's live object is intact.
    {
        let mut pool4 = open(mem.clone(), root3, ms_array);
        let mut os = pool4
            .open_dataset_objset(data_dsobj, TXG)
            .expect("open data's data objset (pre-destroy)");
        assert_eq!(
            os.read(36, 0, TXG, &arc(), &pool4.exec)
                .expect("read obj 36 pre-destroy"),
            z::OBJ36_0.to_vec()
        );
        pool4.close_dataset_objset(data_dsobj, os);
    }

    // 5) Destroy the clone (a fresh `ofs` process) — the defect corrupts the
    //    shared head's data objset here.
    let mut pool5 = open(mem.clone(), root3, ms_array);
    pool5
        .destroy_dataset("cl1", TXG, false, false)
        .expect("destroy the clone");
    pool5.sync(TXG).expect("sync after the destroy");
    assert!(
        pool5.dataset_by_name("tank/cl1").is_none(),
        "the clone is gone"
    );
    // The destroy sync re-packed the C-MOS root in place (K4): the offset is
    // stable but the blkptr checksum moved, and a fresh `ofs` process opens
    // from the label's *refreshed* `ub_rootbp` (the C `spa_sync` rootbp
    // update this `Spa::sync` applies) — not the pre-destroy one.
    let root5 = pool5.last_mos_root().expect("the refreshed MOS root");

    // 6) Tripwire: the head's live file must still be readable.
    let mut pool6 = open(mem.clone(), root5, ms_array);
    let mut os6 = pool6
        .open_dataset_objset(data_dsobj, TXG)
        .expect("open data's data objset (post-destroy)");
    assert_eq!(
        os6.read(36, 0, TXG, &arc(), &pool6.exec)
            .expect("the head's live object survives the clone destroy"),
        z::OBJ36_0.to_vec(),
        "clone destroy leaves the origin's live file readable"
    );
    pool6.close_dataset_objset(data_dsobj, os6);
}
