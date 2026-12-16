// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: export + destroy.

use super::common::*;
use super::*;

#[test]
pub(super) fn export_closes_and_blocks_ops() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "exp",
        vec![("exp".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    spa.export(false, &FixedTime(T0)).unwrap();
    assert_eq!(spa.state, SpaState::Closed);
    assert_eq!(spa.vdevs[1].state(), crate::vdev::VdevState::Closed);
    assert!(matches!(spa.sync(&FixedTime(T1)), Err(Error::NotPermitted)));
    assert!(matches!(spa.destroy(false), Err(Error::NotPermitted)));

    // The pool can still be imported afterwards.
    let imported = Spa::import(vec![("exp".to_string(), dev, PSIZE)], entropy()).unwrap();
    assert_eq!(imported.state, SpaState::Open);
}

#[test]
pub(super) fn destroy_clears_labels() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "dst",
        vec![("dst".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    spa.destroy(false).unwrap();
    assert_eq!(spa.state, SpaState::Closed);

    // All four labels of the leaf are wiped.
    assert!(vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .is_none());
    assert!(vdev_uberblock_load(dev.as_ref(), PSIZE, 12)
        .unwrap()
        .is_none());

    // ...so the pool is gone.
    let gone = Spa::import(vec![("dst".to_string(), dev, PSIZE)], entropy());
    assert!(matches!(gone, Err(Error::PoolNotFound)));
}

/// C `zpool destroy`: refused with EBUSY ("must use -f") while non-root
/// datasets remain; with `force` they are reclaimed, the labels are
/// cleared, and the pool exported.
#[test]
pub(super) fn destroy_refuses_without_force_and_reclaims_with_force() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "dstds",
        vec![("dstds".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    spa.create_dataset("data", &FixedTime(T1)).unwrap();

    // C `zpool destroy` (no -f): EBUSY — the dataset must go first.
    assert!(matches!(
        spa.destroy(false),
        Err(Error::TemporarilyUnavailable)
    ));

    // The refusal left the pool untouched.
    assert_eq!(spa.state, SpaState::Open);
    assert!(spa.dsl().dataset_by_name("dstds/data").is_some());

    // C `zpool destroy -f`: reclaimed, unlabelled, exported.
    spa.destroy(true).unwrap();
    assert_eq!(spa.state, SpaState::Closed);
    assert!(vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .is_none());
    let gone = Spa::import(vec![("dstds".to_string(), dev, PSIZE)], entropy());
    assert!(matches!(gone, Err(Error::PoolNotFound)));
}

/// C `spa_export`: the labels end `POOL_STATE_EXPORTED` (C `spa_unload`
/// label sync, txg not advanced), and a second export is refused (C
/// `spa_lookup` ENOENT).
#[test]
pub(super) fn export_marks_labels_exported_and_refuses_reexport() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "exp2",
        vec![("exp2".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Before the export: the label says ACTIVE (the create state).
    let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_ACTIVE));

    spa.export(false, &FixedTime(T0)).unwrap();
    assert_eq!(spa.state, SpaState::Closed);
    // C `spa_lookup`: the namespace entry is gone → ENOENT surface.
    assert!(matches!(
        spa.export(false, &FixedTime(T0)),
        Err(Error::NotPermitted)
    ));

    // The label now says EXPORTED; the txg was not advanced.
    let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_EXPORTED));
    assert_eq!(cfg.get_u64("txg"), Some(crate::txg::TXG_INITIAL));

    // ...and the pool still imports (the plain fast path is check-free).
    let imported = Spa::import(vec![("exp2".to_string(), dev, PSIZE)], entropy()).unwrap();
    assert_eq!(imported.state, SpaState::Open);
}

/// Regression: the fuse `spa_export_pool` flow — create → re-import
/// (the re-open `spa_export_pool` performs) → export (on the re-imported
/// pool) → import. The intermediate reopen leaves C-view MOS records in
/// the pool being exported, so the export's space-map sync + MOS repack
/// must converge: the re-imported pool's space-map bodies verify cleanly.
#[test]
pub(super) fn export_import_round_trip_after_reopen() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    Spa::create(
        "rt",
        vec![("rt".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    // `spa_export_pool` re-opens the pool before exporting it.
    let mut spa2 = Spa::import(vec![("rt".to_string(), dev.clone(), PSIZE)], entropy()).unwrap();
    spa2.export(false, &FixedTime(T0)).unwrap();
    drop(spa2);
    let imported = Spa::import_opts(
        vec![("rt".to_string(), dev, PSIZE)],
        None,
        Some("rt2"),
        false,
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.dsl().name(), "rt");
}

/// C `zpool export` → `txg_wait_synced`: the export's flush commits
/// pending dataset work, so an un-synced dataset survives
/// export → import.
#[test]
pub(super) fn export_flushes_unsynced_datasets() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "flush",
        vec![("flush".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Create a dataset without an explicit `sync` (C `zpool export`
    // runs `txg_wait_synced` itself).
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);

    let imported = Spa::import(vec![("flush".to_string(), dev, PSIZE)], entropy()).unwrap();
    assert!(imported.dsl().dataset_by_name("flush/data").is_some());
}

// -- K7-4: vdev add (config / identity MVP) -----------------------------
