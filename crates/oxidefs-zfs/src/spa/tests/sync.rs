// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: sync + freeze.

use super::common::*;
use super::*;

#[test]
pub(super) fn sync_retains_the_mos_rootbp() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "k8a-sync",
        vec![("k8a-sync0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let before = spa.uberblock.as_ref().unwrap().ub_rootbp;

    // Rotate to txg 2 and sync: the identity updates but the root is
    // retained (C `uberblock_update` does not touch `ub_rootbp`).
    spa.txg.lock().open();
    spa.sync(&FixedTime(T1)).unwrap();

    let after = spa.uberblock.as_ref().unwrap();
    assert_eq!(after.ub_rootbp, before, "sync retains ub_rootbp");
    let disk2 = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(disk2.ub_txg, crate::txg::TXG_INITIAL + 1, "the txg advanced");
    assert_eq!(disk2.ub_rootbp, before, "the on-disk rootbp is retained");
}

// -- K4: the C-visible MOS refresh across the reopen ------------------

#[test]
pub(super) fn freeze_stops_the_pool_and_is_idempotent() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "frozen",
        vec![("frozen0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(spa.state, SpaState::Open);

    // Freeze always succeeds (it is a safety action, not an I/O).
    spa.freeze(&FixedTime(T1), "test: simulated unrecoverable error")
        .unwrap();

    // Stopped: every mutating path is refused by its `state != Open`
    // guard (in production the caller maps this to EIO for the client).
    assert_eq!(spa.state, SpaState::Closed);
    assert!(spa.sync(&FixedTime(T1)).is_err());
    assert!(spa
        .vdev_add(
            vec![("more0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .is_err());
    assert!(spa.export(false, &FixedTime(T0)).is_err());
    assert!(spa.destroy(false).is_err());

    // Idempotent: a second freeze is a logged no-op, not an error.
    spa.freeze(&FixedTime(T1), "second freeze").unwrap();
    assert_eq!(spa.state, SpaState::Closed);

    // The last correct state is held: the on-disk identity (create txg
    // TXG_INITIAL = 4) is intact — freezing stops the pool, it does not
    // destroy it.
    let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(ub.ub_txg, crate::txg::TXG_INITIAL);
}

/// C parity: a synced txg is retired, so a second `sync` under one import
/// takes a *fresh* txg — landing its uberblock in a distinct ring slot
/// (`txg % count`) rather than clobbering the first sync's fallback.
///
/// This is the long-running (FUSE) path: one `open`, then repeated
/// create + sync rounds. Without the retired-txg guard, both rounds stamp
/// the import's txg and the second round overwrites the first's
/// uberblock, so there is no fallback to fall back to.
#[test]
pub(super) fn two_syncs_under_one_import_take_distinct_txgs() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "dualsync",
        vec![("dualsync0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    drop(spa);

    // One import, two create + sync rounds (no re-import between them).
    let mut imported = Spa::import(
        vec![("dualsync0".to_string(), dev.clone(), PSIZE)],
        entropy(),
    )
    .unwrap();
    imported.create_dataset("a", &FixedTime(T1)).unwrap();
    imported.sync(&FixedTime(T1)).unwrap();
    let first_txg = imported.uberblock.as_ref().unwrap().ub_txg;

    imported.create_dataset("b", &FixedTime(T1)).unwrap();
    imported.sync(&FixedTime(T1)).unwrap();
    let second_txg = imported.uberblock.as_ref().unwrap().ub_txg;

    assert!(
        second_txg > first_txg,
        "the second sync under one import takes a fresh txg ({} -> {}), \
         not a re-stamp of the first sync's slot",
        first_txg,
        second_txg
    );
    // The best-uberblock load (max `ub_txg`) must land on the second
    // round's root, so both fallbacks are recoverable and the newest
    // wins.
    let best = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(
        best.ub_txg, second_txg,
        "best-ub load picks the newest sync"
    );
}

#[test]
pub(super) fn sync_writes_current_txg() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "synctank",
        vec![("sync".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Rotate to txg TXG_INITIAL+1 (5), then sync at a later wall clock.
    spa.txg.lock().open();
    spa.sync(&FixedTime(T1)).unwrap();

    let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(ub.ub_txg, crate::txg::TXG_INITIAL + 1);
    assert_eq!(ub.ub_timestamp, T1 / NANOS_PER_SEC);
    assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);

    let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    assert_eq!(cfg.get_u64("txg").unwrap(), crate::txg::TXG_INITIAL + 1);
    assert_eq!(cfg.get_string("name").unwrap(), "synctank");
}

#[test]
pub(super) fn sync_with_active_scan_advances_and_finishes() {
    // A single-disk pool with data (a dataset + a sync).
    let mem = Arc::new(MemDevice::new(PSIZE));
    let dev = Arc::from_concrete(Arc::clone(&mem));
    let mut spa = Spa::create(
        "tank",
        vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // Start a scrub (K7-6: the scan lives on Spa, driven by sync()).
    let unix = T1 / NANOS_PER_SEC;
    spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();

    // The scan is active (scanning, not yet done).
    let stat = spa.scan_status().unwrap();
    assert_eq!(stat.zs_state, 3, "scrub in progress → zs_state == 3");
    assert_eq!(stat.zs_pct, 0, "no blocks visited yet → 0%");

    // sync() drives the scan: it processes all blocks and finishes.
    spa.sync(&FixedTime(T1)).unwrap();

    let stat = spa.scan_status().unwrap();
    assert_eq!(stat.zs_state, 0, "scan finished → zs_state == 0");
    assert_eq!(stat.zs_pct, 100, "all blocks visited → 100%");
    assert_eq!(
        stat.zs_bytes_to_scan, stat.zs_bytes_examined,
        "examined == to_scan"
    );

    // The pool is still functional: the dataset is intact.
    assert!(!spa.datasets().is_empty());
}

#[test]
pub(super) fn sync_without_scan_is_noop() {
    // A single-disk pool with data.
    let mem = Arc::new(MemDevice::new(PSIZE));
    let dev = Arc::from_concrete(Arc::clone(&mem));
    let mut spa = Spa::create(
        "tank",
        vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();

    // No scan started: sync() must behave exactly as before.
    spa.sync(&FixedTime(T1)).unwrap();

    // scan_status is None (no scan was started).
    assert!(spa.scan_status().is_none());

    // The pool is still functional.
    assert!(!spa.datasets().is_empty());
}
