// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: scrub / scan (repair, pause / resume, cancel).

use super::common::*;
use super::*;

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

// -- RAID-Z scrub (GAP 2): per-top dispatch + combrec write-back ----------

/// A fresh 3-leg RAID-Z1 pool with concrete handles to every leg (the
/// corruption / byte-exact verification surface).
fn fresh_raidz() -> (Box<Spa>, Vec<Arc<MemDevice>>) {
    let legs: Vec<Arc<MemDevice>> = (0..3).map(|_| Arc::new(MemDevice::new(PSIZE))).collect();
    let leaves = legs
        .iter()
        .enumerate()
        .map(|(i, l)| {
            (
                format!("rleg{i}"),
                VdevKind::Disk,
                Arc::from_concrete(Arc::clone(l)),
                PSIZE,
            )
        })
        .collect();
    let spa = Spa::create_raidz("raidz", leaves, 1, &FixedTime(T0), entropy()).unwrap();
    (spa, legs)
}

/// The RAID-Z executor over the pool's single top (the same legs / geometry
/// [`Spa::build_scan_tops`] wires into the scan).
fn raidz_exec_for(spa: &Spa, legs: &[Arc<MemDevice>]) -> RaidzExecutor {
    let top_idx = spa.vdevs[0].children[0].get() as usize - 1;
    RaidzExecutor::new(
        legs.iter()
            .map(|l| Arc::from_concrete(Arc::clone(l)))
            .collect(),
        spa.vdevs[top_idx].nparity as usize,
        spa.vdevs[top_idx].ashift() as u32,
        VDEV_LABEL_START_SIZE,
    )
}

/// A MOS block whose row spans **at least two data columns** (the
/// unrecoverable test needs both data legs of one block) — an
/// `(objid, blkid, blkptr)` triple.
fn first_multi_column_mos_block(
    spa: &Spa,
    legs: &[Arc<MemDevice>],
    nparity: usize,
) -> (u64, u64, BlkPtr) {
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let os = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .unwrap();
    let exec = raidz_exec_for(spa, legs);
    for objid in os.object_ids() {
        if let Some(dn) = os.dnode(objid) {
            for (level, blkid, bp) in dn.bptree().iter() {
                if level == 0 && !bp.is_hole() && !bp.is_embedded() {
                    let size = if bp.psize != 0 { bp.psize } else { bp.lsize };
                    let cols = exec
                        .column_map(bp.blk_dva[0].offset, size)
                        .expect("the block maps to a row");
                    if cols.len() >= nparity + 2 {
                        return (objid, blkid, bp);
                    }
                }
            }
        }
    }
    panic!("a MOS block spanning two data columns exists");
}

#[test]
pub(super) fn scrub_of_clean_raidz_pool_issues_no_repair_io() {
    let (spa, _) = fresh_raidz();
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
pub(super) fn scrub_repairs_a_corrupted_raidz_data_leg_and_is_clean_on_rescan() {
    let (spa, legs) = fresh_raidz();
    let (objid, blkid, bp) = first_real_mos_block(&spa);
    let off = bp.blk_dva[0].offset;
    let size = if bp.psize != 0 { bp.psize } else { bp.lsize };

    // The block's first data column (window order: parity windows first) —
    // its leg and on-device offset, through the same layout math the scan
    // uses (the 1 MiB parity rotation included).
    let top_idx = spa.vdevs[0].children[0].get() as usize - 1;
    let nparity = spa.vdevs[top_idx].nparity as usize;
    let cols = raidz_exec_for(&spa, &legs)
        .column_map(off, size)
        .expect("the block maps to a row");
    let (devidx, col_off, col_size) = cols[nparity];

    // Corrupt the first 8 bytes of that column on its leg.
    let dev_off = VDEV_LABEL_START_SIZE + col_off;
    let good = legs[devidx].bytes(dev_off, col_size as usize);
    let mut bad = good.clone();
    for b in bad.iter_mut().take(8) {
        *b ^= 0xFF;
    }
    legs[devidx].put(dev_off, &bad);

    let stat = spa.scrub(T1).unwrap();
    assert_eq!(stat.zs_state, 0); // Finished -> idle (0)
    assert_eq!(stat.zs_errors, 1); // the one bad block (the K7 fold)
    assert_eq!(stat.zs_bytes_processed, size); // the repair was counted

    // The corrupted column is byte-identical again (the combrec write-back).
    assert_eq!(legs[devidx].bytes(dev_off, col_size as usize), good);

    // The bad leg's vdev carries the folded checksum stat (C `vs_checksum`).
    let leaf = &spa.vdevs[spa.vdevs[top_idx].children[devidx].get() as usize - 1];
    assert_eq!(leaf.stats.lock().checksum_errors, 1);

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
}

#[test]
pub(super) fn scrub_of_raidz_block_with_two_bad_data_legs_is_unrecoverable() {
    let (spa, legs) = fresh_raidz();
    let nparity = spa.vdevs[1].nparity as usize;
    let (_, _, bp) = first_multi_column_mos_block(&spa, &legs, nparity);
    let off = bp.blk_dva[0].offset;
    let size = if bp.psize != 0 { bp.psize } else { bp.lsize };

    let cols = raidz_exec_for(&spa, &legs)
        .column_map(off, size)
        .expect("the block maps to a row");

    // Both data columns of the RAID-Z1 (the parity budget is one): no
    // single-column combination can verify -> unrecoverable, no repair I/O.
    for c in nparity..nparity + 2 {
        let (devidx, col_off, col_size) = cols[c];
        let dev_off = VDEV_LABEL_START_SIZE + col_off;
        let good = legs[devidx].bytes(dev_off, col_size as usize);
        let mut bad = good.clone();
        for b in bad.iter_mut().take(8) {
            *b ^= 0xFF;
        }
        legs[devidx].put(dev_off, &bad);
    }

    let stat = spa.scrub(T1).unwrap();
    assert_eq!(stat.zs_state, 0);
    assert_eq!(stat.zs_errors, 1); // the unrecoverable block
    assert_eq!(stat.zs_bytes_processed, 0); // no repair I/O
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
