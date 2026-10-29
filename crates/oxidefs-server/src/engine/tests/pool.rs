// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: pool lifecycle (create / open / destroy / registry).

use super::*;
use super::common::*;

/// Create a pool, a dataset, and a volume — then reopen the pool and
/// verify all three survived (the registry + the durable state).
#[test]
pub(super) fn pool_roundtrip_datasets_survive_reopen() {
    let root = temp_root("eng_pool_rt");
    let root = root.path();

    // Create + populate.
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
    pool.create_dataset("data", TXG).expect("create dataset");
    let free_before = pool.pool.free_space();
    let vol = pool
        .create_volume("disk", 1 << 20, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
        .expect("create volume");
    assert_eq!(vol.volsize(), 1 << 20);
    assert!(pool.pool.free_space() < free_before);

    // Reopen: the registry + durable state must agree.
    let mut pool = Pool::open(root, "tank", TXG).expect("open pool");
    let ds = pool.dataset("data").expect("dataset survived");
    assert_eq!(ds.prop_type(), "filesystem");
    let vol = pool.dataset("disk").expect("volume survived");
    assert_eq!(vol.prop_type(), "volume");
    // A held dataset must refuse destruction (C EBUSY).
    pool.hold("data", "keep", TXG).expect("hold");
    let err = pool.destroy_dataset("data", TXG, false, false).unwrap_err();
    assert_eq!(err, Error::TemporarilyUnavailable);
    pool.release("data", "keep", TXG).expect("release");
    pool.destroy_dataset("data", TXG, false, false)
        .expect("destroy dataset");
    assert!(pool.dataset("data").is_none());
}

/// A duplicate pool name is refused (C `cannot create 'x': pool name
/// already exists`).
#[test]
pub(super) fn duplicate_pool_name_is_refused() {
    let root = temp_root("eng_pool_dup");
    let root = root.path();
    Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
    let err = Pool::create(root, "tank", VDEV_SIZE, TXG)
        .err()
        .expect("duplicate create fails");
    assert_eq!(err, Error::AlreadyExists);
}

/// The registry write is **atomic**: a concurrent reader must never
/// observe a truncated / empty `pools.json`. The pre-fix `fs::write`
/// (truncate→write) window let [`load_registry`] misread a torn file as
/// an empty registry → a spurious `PoolNotFound` ("no such pool") — the
/// X04 oxide `ofs receive` flake. Hammer [`save_registry`] in a thread
/// while the main thread reads; the stable pool must always be present.
#[test]
pub(super) fn registry_save_is_atomic_to_concurrent_reads() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let root = temp_root("eng_reg_atomic");
    let root = root.path();

    let make_reg = |root: &std::path::Path| -> Registry {
        let mut r = Registry::default();
        r.pools.insert(
            "tank".to_string(),
            PoolEntry {
                vdev: root.join("tank.vdev"),
                altroot: None,
            },
        );
        r
    };
    let reg = make_reg(root);

    // Seed the registry so the first read has a complete file to see.
    save_registry(root, &reg).expect("seed registry");

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let wstop = stop.clone();
        let wroot = root.to_path_buf();
        let wreg = make_reg(&wroot);
        thread::spawn(move || {
            while !wstop.load(Ordering::Relaxed) {
                save_registry(&wroot, &wreg).expect("save_registry");
            }
        })
    };

    // Reader: the stable pool must always be present (no torn reads).
    for _ in 0..2000 {
        let seen = load_registry(root);
        assert!(
            seen.pools.contains_key("tank"),
            "concurrent read saw a missing pool (torn registry?)"
        );
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread");
}

/// `destroy_pool` removes the registry entry and the vdev file.
#[test]
pub(super) fn destroy_pool_removes_registry_and_file() {
    let root = temp_root("eng_pool_dest");
    let root = root.path();
    let pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
    let vdev = pool.vdev.clone();
    assert!(vdev.is_file());
    Pool::destroy(root, "tank").expect("destroy");
    assert!(!vdev.is_file());
    assert!(!pool_registered(root, "tank"));
    let err = Pool::open(root, "tank", TXG).err().expect("open fails");
    assert_eq!(err, Error::PoolNotFound);
}

/// The EBUSY wording matches C OpenZFS (`zfs_destroy` stderr).
#[test]
pub(super) fn ebusy_wording_matches_openzfs() {
    assert_eq!(
        error_message("destroy", "tank/data", &Error::TemporarilyUnavailable),
        "cannot destroy 'tank/data': dataset is busy"
    );
    assert_eq!(
        error_message("create", "tank/data", &Error::AlreadyExists),
        "cannot create 'tank/data': dataset already exists"
    );
}

/// K8b: the pool-missing wording matches C `zfs` (probed from live
/// OpenZFS 2.4.4) — `create` names the missing pool (C `check_parents`);
/// the `zfs_open` family (`destroy` / `get` / `set`) reads a missing pool
/// the same way as a missing dataset (C ENOENT aux);
/// `hold` / `clone` / `allow` keep the generic fallback (distinct rules).
#[test]
pub(super) fn pool_notfound_wording_matches_openzfs() {
    assert_eq!(
        error_message("create", "tank/data", &Error::PoolNotFound),
        "cannot create 'tank/data': no such pool 'tank'"
    );
    assert_eq!(
        error_message("destroy", "tank/data", &Error::PoolNotFound),
        "cannot open 'tank/data': dataset does not exist"
    );
    assert_eq!(
        error_message("get", "tank/data", &Error::PoolNotFound),
        "cannot open 'tank/data': dataset does not exist"
    );
    assert_eq!(
        error_message("set property for", "tank/data", &Error::PoolNotFound),
        "cannot open 'tank/data': dataset does not exist"
    );
    assert_eq!(
        error_message("hold", "tank/data", &Error::PoolNotFound),
        "cannot hold 'tank/data': no such pool"
    );
}
