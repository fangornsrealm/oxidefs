// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: `AnyPool` dispatch (SPA vs engine).

use super::*;
use super::common::*;

/// D5 — `AnyPool::open` dispatch: an engine pool + SPA pools in one root.
/// A name present in **both** registries stays on the SPA path (C's
/// `zfs_open` consults the import first, so the import wins the name
/// space); an engine-only / SPA-only name dispatches to its own backend;
/// a name in neither registry is the `cannot open … dataset does not
/// exist` failure.
#[test]
pub(super) fn any_pool_open_dispatches_spa_first() {
    let root = temp_root("eng_anypool");
    let root = root.path();

    // The name in BOTH registries: the engine pool (`pools.json`) and
    // the C-compatible SPA pool (`spa_pools.json`). Distinct vdev files
    // (the engine pool owns `<root>/<name>.vdev`; the SPA pool takes an
    // explicit path).
    Pool::create(root, "shared", VDEV_SIZE, TXG).expect("engine pool 'shared'");
    let dev = root.join("shared.spa.vdev");
    fs::File::create(&dev)
        .expect("create the spa vdev file")
        .set_len(VDEV_SIZE)
        .expect("size the spa vdev file");
    SpaPool::create(root, "shared", &[dev.clone()]).expect("spa pool 'shared'");

    // An engine-only name and an SPA-only name dispatch to their backend.
    Pool::create(root, "engineonly", VDEV_SIZE, TXG).expect("engine pool 'engineonly'");
    let dev2 = root.join("spaonly.vdev");
    fs::File::create(&dev2)
        .expect("create the spa vdev file 2")
        .set_len(VDEV_SIZE)
        .expect("size the spa vdev file 2");
    SpaPool::create(root, "spaonly", &[dev2.clone()]).expect("spa pool 'spaonly'");

    let shared = AnyPool::open(root, "shared").expect("open 'shared'");
    assert!(
        matches!(shared, AnyPool::Spa(_)),
        "a name in both registries stays on the SPA path"
    );

    let eng = AnyPool::open(root, "engineonly").expect("open 'engineonly'");
    assert!(
        matches!(eng, AnyPool::Engine(_)),
        "an engine-only name resolves to the engine pool"
    );

    let spa = AnyPool::open(root, "spaonly").expect("open 'spaonly'");
    assert!(
        matches!(spa, AnyPool::Spa(_)),
        "an SPA-only name resolves to the SPA pool"
    );

    // A name in neither registry is `cannot open … dataset does not exist`.
    assert!(
        matches!(AnyPool::open(root, "missing"), Err(Error::PoolNotFound)),
        "expected PoolNotFound for a name in neither registry"
    );
}

/// L4 pin — `ofs snapshot` on an SPA pool (AnyPool dispatch + K4
/// commit): a snapshot on the SPA backend must (1) be created and
/// committed, (2) appear in the `zfs list --snaps` rows, (3) **survive
/// a re-import** — C `dsl_dataset_snapshot_sync` names the snapshot in
/// the head's `ds_snapnames_zapobj` (the name map the import walk reads);
/// wiring it into the head dir's child map instead made it invisible on
/// re-import — and (4) report `AlreadyExists` on a repeat; the engine
/// backend keeps its own dispatch and the same persistence contract.
#[test]
pub(super) fn any_pool_snapshot_dispatches_and_persists() {
    let root = temp_root("eng_anypool_snap");
    let root = root.path();

    // -- the SPA arm -----------------------------------------------------
    let dev = root.join("snapspa.vdev");
    fs::File::create(&dev)
        .expect("create the spa vdev")
        .set_len(64 << 20)
        .expect("size the spa vdev");
    SpaPool::create(root, "snapspa", &[dev.clone()]).expect("spa pool 'snapspa'");
    {
        let mut pool = SpaPool::open(root, "snapspa").expect("open 'snapspa'");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("snapspa/data");
        pool.spa
            .create_dataset("data/sub", &crate::spa_engine::RealTime)
            .expect("snapspa/data/sub");
        pool.sync().expect("commit the children");
    }
    let mut pool = AnyPool::open(root, "snapspa").expect("open via AnyPool");
    assert!(
        matches!(pool, AnyPool::Spa(_)),
        "'snapspa' is the SPA backend"
    );
    pool.snapshot("snapspa", "s0").expect("snap the root head");
    pool.snapshot("snapspa/data", "s1")
        .expect("snap the child head");
    match pool.snapshot_recursive("snapspa/data", "r") {
        Ok(RecursiveSnapshot::Created) => {}
        other => panic!("expected Created from snapshot_recursive, got {other:?}"),
    }
    assert!(
        pool.dataset_rows(true)
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .contains(&"snapspa/data@r"),
        "the recursive snapshot is listed"
    );
    // A repeat is `AlreadyExists` (single and recursive, all-or-nothing
    // reporting the existing nodes).
    assert!(
        matches!(
            pool.snapshot("snapspa/data", "s1"),
            Err(Error::AlreadyExists)
        ),
        "a repeat single snapshot is AlreadyExists"
    );
    match pool.snapshot_recursive("snapspa/data", "r") {
        Ok(RecursiveSnapshot::AlreadyExists(snapshots)) => {
            assert!(snapshots.contains(&"snapspa/data@r".to_string()));
            assert!(snapshots.contains(&"snapspa/data/sub@r".to_string()));
        }
        other => panic!("expected AlreadyExists, got {other:?}"),
    }
    drop(pool);
    // The persistence contract: a fresh import (a new process's `ofs
    // list`/`snapshot`) must still see every snapshot.
    let reopened = AnyPool::open(root, "snapspa").expect("re-import 'snapspa'");
    let rows = reopened.dataset_rows(true);
    for snap in [
        "snapspa@s0",
        "snapspa/data@s1",
        "snapspa/data@r",
        "snapspa/data/sub@r",
    ] {
        assert!(
            rows.iter().any(|r| r.name == snap),
            "'{snap}' survives the re-import"
        );
    }

    // -- the engine arm --------------------------------------------------
    Pool::create(root, "snapeng", VDEV_SIZE, TXG).expect("engine pool 'snapeng'");
    {
        let mut pool = Pool::open(root, "snapeng", TXG).expect("open 'snapeng'");
        pool.create_dataset("data", TXG).expect("snapeng/data");
    }
    let mut pool = AnyPool::open(root, "snapeng").expect("open via AnyPool");
    assert!(
        matches!(pool, AnyPool::Engine(_)),
        "'snapeng' is the engine backend"
    );
    pool.snapshot("snapeng/data", "s1")
        .expect("snap the engine child head");
    assert!(
        matches!(
            pool.snapshot("snapeng/data", "s1"),
            Err(Error::AlreadyExists)
        ),
        "a repeat single snapshot is AlreadyExists (engine)"
    );
    drop(pool);
    let reopened = AnyPool::open(root, "snapeng").expect("re-open 'snapeng'");
    assert!(
        reopened
            .dataset_rows(true)
            .iter()
            .any(|r| r.name == "snapeng/data@s1"),
        "the engine snapshot survives the reopen"
    );
}
