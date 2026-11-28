// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: the sync engine + the A→B write path.

use super::common::*;
use super::*;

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
pub(super) fn sync_sweep_exempts_origin_datasets() {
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

/// O1 (reopen): the `$ORIGIN` exemption survives a reopen — a second
/// sync must not fill the origin head/snap `ds_bp`s either (the pre-fix
/// sweep re-wired them on every sync, the second one after a reopen).
#[test]
pub(super) fn reopen_then_sync_still_exempts_origin_datasets() {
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
        entropy(),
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

/// K5 ds_bp parity: the C model shares ONE data-objset across a head, its
/// snapshots, and its clones (C `dsl_dataset.c`: a snapshot copies its
/// head's `ds_bp`, a clone copies its origin's — only a fresh head allocates
/// one, C `dmu_objset_create`). The K4 sweep must therefore point the
/// snapshot and the clone at the **head's** `ds_bp` (a single root), not
/// allocate a fresh objset per dataset: the pre-fix per-dataset wiring
/// (each of `data`, `data@o`, `data/c` getting its own root) made C resolve
/// three distinct objsets where it expects one. The head still takes a real
/// root and the `$ORIGIN` exemption is independent of that.
#[test]
pub(super) fn sync_sweep_shares_one_objset_over_head_snap_clone() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());

    // The L2 bar's dataset graph: `data` + snapshot `data@o` + clone
    // `data/c` (a clone of the snapshot — `dd_origin_obj` names a real,
    // non-origin snapshot, so the clone joins the head's objset group).
    pool.create_dataset("data", TXG).expect("create data");
    pool.snapshot("data", "o", TXG).expect("snapshot data@o");
    pool.clone_dataset("data@o", "data/c", TXG)
        .expect("clone data/c");
    let head = pool.dataset_by_name("tank/data").expect("data").dsobj;
    let snap = pool.dataset_by_name("tank/data@o").expect("data@o").dsobj;
    let clone = pool.dataset_by_name("tank/data/c").expect("data/c").dsobj;

    pool.sync(TXG).expect("sync");

    let head_bp = pool.dataset(head).expect("data").ds.ds_bp;
    let snap_bp = pool.dataset(snap).expect("data@o").ds.ds_bp;
    let clone_bp = pool.dataset(clone).expect("data/c").ds.ds_bp;

    // All three carry a real `ds_bp` (a C `zfs list` / `dmu_objset_hold` on
    // a HOLE aborts), and they are byte-identical (the shared objset root).
    assert_ne!(head_bp, BlkPtrRaw::ZERO, "the head's ds_bp is wired (K4)");
    assert_eq!(snap_bp, head_bp, "the snapshot shares the head's ds_bp");
    assert_eq!(clone_bp, head_bp, "the clone shares the origin's ds_bp");

    // The `$ORIGIN` head/snap stay HOLE (the O1 exemption is unaffected by
    // the shared-objset wiring) — the head's own `dd_origin_obj` names that
    // snap, so the walk must not sink the head into the `$ORIGIN` group.
    let root_rec = pool.dataset(pool.root_dsobj()).expect("the root dataset");
    let origin_snap = root_rec.ds.ds_prev_snap_obj;
    let origin_head = pool
        .dataset(origin_snap)
        .expect("the origin snap")
        .ds
        .ds_next_snap_obj;
    assert_eq!(
        pool.dataset(origin_head).expect("origin head").ds.ds_bp,
        BlkPtrRaw::ZERO,
        "the $ORIGIN head's ds_bp stays a HOLE"
    );
    assert_eq!(
        pool.dataset(origin_snap).expect("origin snap").ds.ds_bp,
        BlkPtrRaw::ZERO,
        "the origin snap's ds_bp stays a HOLE"
    );
}

#[test]
pub(super) fn sync_runs_early_first_then_fifo() {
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
pub(super) fn sync_stops_at_the_failing_job() {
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
pub(super) fn wait_tasks_run_inline() {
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
pub(super) fn dsl_crash_before_sync_replays_on_reset() {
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
        entropy(),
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
    let mut sb = (*pool.sb).clone();
    {
        let ds = pool.datasets.get_mut(&root).expect("root");
        let mut zil = ds.zil.lock();
        zil.itx_assign(truncate_itx(5, 4096), TXG.to_u64());
        zil.commit(&mut sb, &pool.exec, TXG.to_u64(), 0, true)
            .expect("commit");
    }
    (*pool.sb) = sb;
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
        entropy(),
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
pub(super) fn dsl_sync_reclaims_lwb_and_remount_is_a_noop() {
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
        entropy(),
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
    let mut sb = (*pool.sb).clone();
    {
        let ds = pool.datasets.get_mut(&root).expect("root");
        let mut zil = ds.zil.lock();
        zil.itx_assign(truncate_itx(5, 4096), TXG.to_u64());
        zil.commit(&mut sb, &pool.exec, TXG.to_u64(), 0, true)
            .expect("commit");
    }
    (*pool.sb) = sb;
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
        entropy(),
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

/// After a replayed import, `sync` neutralizes the log (empties the body,
/// zeros `smp_length`) and folds the replayed run into the base space maps
/// exactly once — a re-import then reads the folded state and finds the
/// (now empty) log to be a no-op: no double-apply of the run, and no
/// re-handing-out of the bytes it occupies.
#[test]
pub(super) fn sync_neutralizes_replayed_logs_and_reimport_is_stable() {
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
        entropy(),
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
            .first()
            .unwrap()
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
            (*replay.sb).clone(),
            &replay.arc,
            MOS_OBJSET_ID,
            TXG,
            &replay.exec,
        )
        .expect("open the MOS (bonus check)");
        let b = mos
            .bonus(log_obj, &replay.arc, TXG, &replay.exec)
            .expect("read the log bonus");
        (*replay.sb) = *mos.close();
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
        entropy(),
    )
    .expect("re-import (post-sync)");
    let rg = reimport.sb().c_space.as_ref().expect("a space allocator");
    assert!(
        rg.first().unwrap().is_allocated(LOG_POS_A),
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
pub(super) fn a_to_b_write_path_creates_and_syncs_a_dataset() {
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
        entropy(),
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
        entropy(),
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
pub(super) fn a_to_b_write_path_writes_a_data_block_to_a_dataset() {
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
        entropy(),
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
        entropy(),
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
pub(super) fn a_to_b_write_path_re_reads_the_root_on_arc_miss() {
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
        entropy(),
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
        entropy(),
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
pub(super) fn a_to_b_write_path_repacts_the_data_root_fill_to_the_live_dnode_count() {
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
        entropy(),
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
pub(super) fn sync_repacks_the_mos_root_fill_to_the_live_mos_object_count() {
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
        let bytes =
            lz4_decompress(&raw_leaf, SLOTS_PER_BLOCK * DNODE_MIN_SIZE).expect("leaf decompresses");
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

// -- space-map bonus (the histogram / refcount consistency) ---------

#[test]
pub(super) fn space_map_dnodes_carry_the_histogram_header() {
    // C `space_map_alloc` writes the full 320-byte `space_map_phys_t` bonus
    // (with the `smp_histogram`) **and** `spa_feature_incr(
    // SPA_FEATURE_SPACEMAP_HISTOGRAM)` together, only when the
    // `com.delphix:spacemap_histogram` feature is enabled; otherwise it
    // writes the 24-byte `SPACE_MAP_SIZE_V0` bonus. This pool **enables** the
    // feature (`POOL_FEATURES`: `spacemap_histogram`, `for_write: true`), so
    // its space maps must carry the full 320-byte header — and the on-disk
    // state is self-consistent (histogram present ⇔ feature referenced).
    //
    // Writing the short 24-byte V0 form while the histogram feature is on is
    // the C-inconsistency that made `metaslab_set_fragmentation` (metaslab.c:
    // 3172) see `db_size(24) != sizeof(space_map_phys_t)(320)` and force-
    // condense the map, whose `vdev_ms_array` write-back (over oxide's shared
    // array) is what panicked `metaslab_sync` (metaslab.c:4518). So each SM
    // dnode's bonus must be the full 320-byte form.
    // Each SM dnode record (packed into the MOS dnode array — the registry
    // names the slot, `c_views` names the block + slot) carries the 320-byte
    // bonus: the full `space_map_phys_t`, not the 24-byte V0 form. The array
    // block is LZ4-compressed (D3), so decompress it to read the slot.
    use crate::dmu::spacemap::SPACE_MAP_PHYS_SIZE;
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.sync(TXG).expect("sync (materialize the space maps)");

    let arrays: BTreeMap<u64, (BlkPtr, u64)> = pool
        .sb
        .c_views
        .iter()
        .filter(|((os_id, _), _)| *os_id == MOS_OBJSET_ID)
        .map(|((_, obj), v)| (*obj, *v))
        .collect();
    // The slots are pre-wired to the layout's canonical ids; a metaslab that
    // is still all-free keeps its reserved id with **no** dnode — only the
    // materialized ones are in the MOS array.
    let sm_objs: Vec<u64> = pool.top_space_maps[0]
        .space_map_objs
        .iter()
        .filter_map(|o| *o)
        .filter(|id| arrays.contains_key(id))
        .collect();
    assert!(!sm_objs.is_empty(), "the sync materialized a space map");

    for sm_obj in sm_objs {
        let (bp, slot) = arrays.get(&sm_obj).expect("the SM object's array view");
        let raw = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
        let block = lz4_decompress(&raw, bp.lsize as usize).expect("array decompresses");
        let within = *slot as usize * DNODE_MIN_SIZE;
        let rec = block[within..within + DNODE_MIN_SIZE].to_vec();
        let dn = DnodePhys::from_bytes(&rec);
        assert_eq!(dn.dn_type, ot::SPACE_MAP, "obj {sm_obj} is a space map");
        assert_eq!(
            dn.dn_bonuslen as usize, SPACE_MAP_PHYS_SIZE,
            "obj {sm_obj}: the bonus is the full 320-byte space_map_phys_t"
        );
        // The bonus decodes as a full `space_map_phys_t` naming the object
        // (its first word). The record's bonus starts after the core (64) +
        // one blkptr (128) = 192.
        let bonus = &rec[192..192 + SPACE_MAP_PHYS_SIZE];
        let smp = SpaceMapPhys::from_bytes(bonus).expect("the phys header");
        assert_eq!(
            smp.smp_object, sm_obj,
            "obj {sm_obj}: smp_object names the SM"
        );
    }
}

// -- G3.2: object free + dataset destroy in C form --------------------
