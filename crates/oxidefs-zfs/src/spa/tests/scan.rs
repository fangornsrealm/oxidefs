// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: scrub / scan (repair, pause / resume, cancel).

use super::*;
use super::common::*;

#[test]
pub(super) fn scrub_of_clean_mirror_issues_no_repair_io() {
    let (spa, _, _) = fresh_mirror();
    let stat = spa.scrub(T0).unwrap();
    assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
    assert_eq!(stat.zs_errors, 0);
    assert_eq!(stat.zs_bytes_processed, 0);
    assert!(
        stat.zs_bytes_examined > 0,
        "the MOS's real blocks were examined"
    );
}

#[test]
pub(super) fn scrub_repairs_a_corrupted_mirror_leg_and_is_clean_on_rescan() {
    let (spa, l0, l1) = fresh_mirror();
    let (objid, blkid, bp) = first_real_mos_block(&spa);
    let dev_off = bp.blk_dva[0].offset + VDEV_LABEL_START_SIZE;
    let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // Corrupt leg 1 with a known pattern (the first 8 bytes).
    let good = l0.bytes(dev_off, psize as usize);
    let mut bad = good.clone();
    for b in bad.iter_mut().take(8) {
        *b ^= 0xFF;
    }
    l1.put(dev_off, &bad);

    let stat = spa.scrub(T0).unwrap();
    assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
    assert_eq!(stat.zs_errors, 1); // the one bad block (the K7 fold)
    assert_eq!(stat.zs_bytes_processed, psize); // repair counted
    assert!(stat.zs_bytes_examined >= psize);

    // The bad leg is byte-identical to the good leg again.
    assert_eq!(l1.bytes(dev_off, psize as usize), good);

    // The data reads back through the ARC, checksum verified.
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let mut os = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .unwrap();
    let data = os
        .read(objid, blkid, txg, spa.dsl.arc(), spa.dsl.exec())
        .unwrap();
    assert_eq!(data.len(), bp.lsize as usize);

    // The second scrub: zero errors, zero repair I/O.
    let stat2 = spa.scrub(T1).unwrap();
    assert_eq!(stat2.zs_state, 0);
    assert_eq!(stat2.zs_errors, 0);
    assert_eq!(stat2.zs_bytes_processed, 0);
    assert!(stat2.zs_bytes_examined >= psize);
}

#[test]
pub(super) fn scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan() {
    let (mut spa, l0, l1) = fresh_mirror();
    // A real ZPL dataset: its data objset (objset id = the dsobj) holds
    // the file data the P07 corruption-repair gate targets — the old
    // MOS-only scrub never visited it.
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // The dataset's dsobj (the data-objset id); the name is the full
    // path the pool joins under its own name ("mirror/data").
    let dsobj = spa.dsl().dataset_by_name("mirror/data").unwrap().dsobj;
    let (objid, blkid, bp) = first_real_dataset_block(&spa, dsobj);
    let dev_off = bp.blk_dva[0].offset + VDEV_LABEL_START_SIZE;
    let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // Corrupt leg 1 with a known pattern (the first 8 bytes).
    let good = l0.bytes(dev_off, psize as usize);
    let mut bad = good.clone();
    for b in bad.iter_mut().take(8) {
        *b ^= 0xFF;
    }
    l1.put(dev_off, &bad);

    // The first scrub repairs the bad dataset block from leg 0.
    let stat = spa.scrub(T1).unwrap();
    assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
    assert_eq!(stat.zs_errors, 1); // the one bad block (the K7 fold)
    assert_eq!(stat.zs_bytes_processed, psize); // repair counted
    assert!(stat.zs_bytes_examined >= psize);

    // The bad leg is byte-identical to the good leg again.
    assert_eq!(l1.bytes(dev_off, psize as usize), good);

    // The data reads back through the ARC, checksum verified.
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let mut os = spa.dsl().open_objset_for_scan(dsobj, txg).unwrap();
    let data = os
        .read(objid, blkid, txg, spa.dsl().arc(), spa.dsl().exec())
        .unwrap();
    assert_eq!(data.len(), bp.lsize as usize);

    // The second scrub: zero errors, zero repair I/O.
    let stat2 = spa.scrub(T1).unwrap();
    assert_eq!(stat2.zs_state, 0);
    assert_eq!(stat2.zs_errors, 0);
    assert_eq!(stat2.zs_bytes_processed, 0);
    assert!(stat2.zs_bytes_examined >= psize);
}

#[test]
pub(super) fn cancel_scan_mid_sweep_leaves_pool_intact() {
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
    spa.sync(&FixedTime(T1)).unwrap();

    // Start a scrub, then cancel it before any sync() drives it.
    let unix = T1 / NANOS_PER_SEC;
    spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();
    spa.cancel_scan(unix).unwrap();

    let stat = spa.scan_status().unwrap();
    assert_eq!(stat.zs_state, 0, "canceled → zs_state == 0 (terminal)");
    assert_eq!(stat.zs_pct, 0, "no blocks visited → 0%");

    // The pool is still importable and the data is intact.
    assert!(!spa.datasets().is_empty());
    assert_eq!(spa.state, SpaState::Open);
}

#[test]
pub(super) fn scrub_pause_resume_and_error_cases() {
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
    spa.sync(&FixedTime(T1)).unwrap();

    let unix = T1 / NANOS_PER_SEC;

    // Pause before any scrub is running is refused (C ENOENT → NotFound).
    assert_eq!(spa.scrub_pause(unix), Err(Error::NotFound));

    // Start a scrub, then pause it (C `zpool scrub -p`).
    spa.start_scan(POOL_SCAN_SCRUB, unix).unwrap();
    spa.scrub_pause(unix + 100).unwrap();
    // The pause is surfaced via pss_pass_scrub_pause != 0 (C
    // libzfs_pool.c) while the scan is still scanning (not terminal).
    let stat = spa.scan_status().unwrap();
    assert_eq!(stat.zs_state, 3, "scrub still in progress while paused");
    assert_eq!(
        spa.pool_scan_stat().unwrap()[11],
        unix + 100,
        "pause time set"
    );

    // Re-pausing is refused (C EBUSY → TemporarilyUnavailable).
    assert_eq!(
        spa.scrub_pause(unix + 200),
        Err(Error::TemporarilyUnavailable)
    );

    // Resume (C `zpool scrub`): clears the pause time and folds the
    // 300s pause into the spent time.
    spa.scrub_resume(unix + 400);
    assert_eq!(spa.pool_scan_stat().unwrap()[11], 0, "pause time cleared");
    assert_eq!(
        spa.pool_scan_stat().unwrap()[12],
        300,
        "300s folded into spent time"
    );

    // The pool is intact and open after pause/resume.
    assert_eq!(spa.state, SpaState::Open);
    assert!(!spa.datasets().is_empty());
}

// -- O2 L4 pins: the import decision surface -----------------------
