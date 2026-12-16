// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: pool import (uberblock selection, feature tables, label versions).

use super::common::*;
use super::*;

#[test]
pub(super) fn import_then_create_keeps_the_mos_root_in_place() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "k4",
        vec![("k40".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let root_before = root_bp(spa.uberblock.as_ref().unwrap());
    assert!(!root_before.is_hole(), "create stamped a rootbp");

    // Reopen (the CLI `ofs create pool/data` path): the import restores
    // the C-MOS offsets the label records, so the next sync's
    // re-assembly rewrites the same blocks in place instead of
    // allocating fresh ones (orphaning the previous C-MOS).
    let mut spa = Spa::import(vec![("k40".to_string(), dev.clone(), PSIZE)], entropy()).unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // The label's rootbp *offset* is unchanged across the reopen + sync —
    // the stale rootbp stayed valid (the in-place rewrite). The checksum
    // legitimately changes with the array content.
    let root_after = root_bp(spa.uberblock.as_ref().unwrap());
    assert_eq!(
        root_after.blk_dva[0].offset, root_before.blk_dva[0].offset,
        "import's sync re-writes the C-MOS in place (no leaked re-assembly)"
    );

    // The child is C-visible: its dnode record (re-packed into the MOS
    // dnode array the label's rootbp reaches) carries a non-HOLE
    // `ds_bp` — a C `zfs list` sees the dataset.
    let child = spa.dsl.dataset_by_name("k4/data").expect("the child");
    let bp = crate::io::blkptr::BlkPtr::from_raw(child.ds.ds_bp);
    assert!(!bp.is_hole(), "the child's ds_bp is wired");
}

/// Import must continue the txg counter from the loaded uberblock's
/// `ub_txg` (C `spa_ld_select_uberblock_done`: `spa_first_txg =
/// spa_last_synced_txg + 1`), not restart at 1. Restarting at 1 stamps the
/// first post-import sync at a *lower* txg, so the best-uberblock
/// selection (max `ub_txg`) on every later import (oxide's and C's) ignores
/// that sync's `ub_rootbp` — the A→B dataset-create-loss defect.
#[test]
pub(super) fn import_continues_the_txg_counter_from_the_loaded_uberblock() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    // Create, then advance the pool to ub_txg 2 (create @ txg 1, one more
    // open + sync @ txg 2).
    let mut spa = Spa::create(
        "txgseed",
        vec![("txgseed0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.txg.lock().open();
    spa.sync(&FixedTime(T1)).unwrap();
    let loaded_ub_txg = spa.uberblock.as_ref().unwrap().ub_txg;
    // create @ TXG_INITIAL (4) + one more sync @ 5
    assert_eq!(
        loaded_ub_txg,
        crate::txg::TXG_INITIAL + 1,
        "pre-import uberblock is at txg TXG_INITIAL+1"
    );
    drop(spa);

    // Reopen + create + sync (the CLI `ofs create pool/data` path).
    let mut imported = Spa::import(
        vec![("txgseed0".to_string(), dev.clone(), PSIZE)],
        entropy(),
    )
    .unwrap();
    imported.create_dataset("data", &FixedTime(T1)).unwrap();
    imported.sync(&FixedTime(T1)).unwrap();

    // The post-create sync must be stamped at a HIGHER txg than the
    // imported uberblock (txg 3), not a lower one (txg 1). A lower stamp is
    // what made the max-ub_txg selection drop this sync's rootbp.
    let after = imported.uberblock.as_ref().unwrap();
    assert_eq!(
        after.ub_txg,
        loaded_ub_txg + 1,
        "import's sync continues from the loaded uberblock's txg, not 1"
    );
    assert!(
        after.ub_txg > loaded_ub_txg,
        "a lower txg would be ignored by best-uberblock selection"
    );
    // The on-disk (label) uberblock carries the same higher txg, so a C
    // `zpool import` selecting the max-ub_txg slot lands on this root.
    let disk = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(disk.ub_txg, after.ub_txg, "the label's ub_txg advanced");
}

#[test]
pub(super) fn import_rejects_bad_guid_sum() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "badsum",
        vec![("badsum".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Tamper with the on-disk uberblock's guid sum (the leaf's ashift
    // drives the uberblock ring slot size: 9 → shift 10 → 1 KiB slots).
    let mut ub = spa.uberblock.take().unwrap();
    ub.ub_guid_sum = 0xDEAD_BEEF;
    for _ in 0..4 {
        crate::vdev::label::vdev_uberblock_sync(dev.as_ref(), PSIZE, 9, &ub).unwrap();
    }
    drop(spa);

    let imported = Spa::import(vec![("badsum".to_string(), dev, PSIZE)], entropy());
    assert!(matches!(imported, Err(Error::Corrupt)));
}

#[test]
pub(super) fn file_pool_survives_reopen() {
    let path = temp_img("filepersist");
    let path_str = path.display().to_string();

    // Process A: create, sync, export, drop everything (closes the fd).
    {
        pre_size(&path, PSIZE);
        let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());
        let mut spa = Spa::create(
            "persist",
            vec![(path_str.clone(), VdevKind::File, dev.clone(), PSIZE)],
            &FixedTime(T0),
            entropy(),
        )
        .unwrap();
        spa.txg.lock().open(); // rotate to txg 2
        spa.sync(&FixedTime(T1)).unwrap();
        spa.export(false, &FixedTime(T0)).unwrap();
        drop(spa);
        drop(dev);
    }

    // Process B: open the same file fresh and import.
    let dev2 = dev_arc(FileBlockIo::open(&path, 4096).unwrap());
    let imported = Spa::import(vec![(path_str.clone(), dev2, PSIZE)], entropy()).unwrap();
    assert_eq!(imported.name, "persist");
    assert!(matches!(imported.vdevs[1].kind, VdevKind::File));
    assert_eq!(imported.vdevs[1].state(), crate::vdev::VdevState::Healthy);
    assert_eq!(
        imported.vdevs[1].meta_size(),
        PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
    );
    // create @ TXG_INITIAL (4) + the reopen's export sync @ TXG_INITIAL+1 (5)
    assert_eq!(imported.uberblock.unwrap().ub_txg, crate::txg::TXG_INITIAL + 1);

    let _ = std::fs::remove_file(&path);
}

/// (a)+(b): every refused composite imports as its *own* kind and then
/// fails to open with `EINVAL` (C `vdev_alloc` parity, vdev.c:822-841) —
/// never silently carried as a disk leaf (the data-integrity line).
///
/// `indirect` is *not* in this set: it is a valid C type we do not
/// implement, so it refuses with **EOPNOTSUPP** (VDEV-6, documented
/// deviation) — see `import_indirect_refuses_with_enotsup`.
///
/// `replacing` is *not* in this set either: it is C's mirror alias (K7-6)
/// and **imports as a working pool** — see
/// `vdev_replacing_node_imports_as_a_mirror_alias` (tests/vdev.rs).
#[test]
pub(super) fn import_refused_kinds_construct_and_refuse_with_einvalid() {
    for (kind, name) in [
        (VdevKind::Raidz, "raidz"),
        (VdevKind::Draid, "draid"),
        (VdevKind::Dspare, "dspare"),
        (VdevKind::Spare, "spare"),
        (VdevKind::Log, "log"),
        (VdevKind::L2cache, "l2cache"),
    ] {
        let node = config_node_of_type(name, 0xA0_000_0000 | (name.len() as u64));
        let mut vdevs = Vec::new();
        let mut devices = Vec::new();
        let mut psizes = Vec::new();
        let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
        let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes)
            .unwrap_or_else(|e| panic!("{name}: build_node must succeed: {e:?}"));
        let vd = &vdevs[id.get() as usize - 1];
        assert_eq!(vd.kind, kind, "{name} must construct as its own kind");
        let result = vdev_open(vd, 0);
        assert!(
            matches!(result, Err(Error::InvalidArgument)),
            "{name}: open must be EINVAL (got {result:?})"
        );
        // EINVAL, not EOPNOTSUPP/EIO — the C `vdev_alloc` parity.
        assert_eq!(Error::InvalidArgument.to_errno(), 22);
    }
}

/// (d): an `indirect` vdev is a *valid* C type (the `zpool remove` /
/// indirect subsystem) that we do not implement — import refuses it with
/// **EOPNOTSUPP** (a documented deviation from C, which imports it fine),
/// never misparsing it into a working pool.
#[test]
pub(super) fn import_indirect_refuses_with_enotsup() {
    let node = config_node_of_type("indirect", 0xA1_000_0000);
    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
    let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes)
        .unwrap_or_else(|e| panic!("indirect: build_node must succeed: {e:?}"));
    let vd = &vdevs[id.get() as usize - 1];
    assert_eq!(
        vd.kind,
        VdevKind::Indirect,
        "indirect must construct as its own kind"
    );
    let result = vdev_open(vd, 0);
    assert!(
        matches!(result, Err(Error::NotSupported)),
        "indirect: open must be EOPNOTSUPP, not EINVAL (got {result:?})"
    );
    assert_eq!(Error::NotSupported.to_errno(), 95); // EOPNOTSUPP == ENOTSUP on Linux
                                                    // A clear aux for `zpool status` display.
    assert_eq!(vd.aux(), crate::vdev::VdevAux::UnsupportedFeature);
}

/// (b, continued): `top` is Rust-only (C has no `top` type, so C fails
/// EINVAL on it) — refused with `EINVAL` at construction, before anything
/// is opened.
#[test]
pub(super) fn import_top_is_invalid_argument() {
    let node = config_node_of_type("top", 1);
    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
    let result = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes);
    assert!(matches!(result, Err(Error::InvalidArgument)));
    assert_eq!(Error::InvalidArgument.to_errno(), 22); // EINVAL
}

/// (c): a garbage type string is `EINVAL` (not EIO/Corrupt) — C
/// `vdev_alloc` fails EINVAL on a type it does not know, and the old
/// `Corrupt` (EIO) fallback is gone.
#[test]
pub(super) fn import_unknown_type_string_is_invalid_argument_not_corrupt() {
    let node = config_node_of_type("bogus_type_zzz", 1);
    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
    let result = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes);
    assert!(
        matches!(result, Err(Error::InvalidArgument)),
        "unknown type must be EINVAL, not {result:?}"
    );
    assert_ne!(
        result.as_ref().err().map(|e| e.to_errno()),
        Some(5),
        "must not be EIO/Corrupt"
    );
}

/// (d): a `missing` leg imports (open *pretends success*, stays `Offline`)
/// and I/O to it fails `ENOTSUP` — C `vdev_missing.c:47/:71-73`. A `hole`
/// behaves identically.
#[test]
pub(super) fn import_missing_leg_opens_offline_and_io_is_not_supported() {
    for new_vdev in [
        crate::vdev::missing::missing_new,
        crate::vdev::missing::hole_new,
    ] {
        let vdev = new_vdev(0x5EA5).unwrap();
        // Open pretends success (C vdev_missing_open) — the leg does not
        // sink the import of the rest of the tree.
        assert!(vdev_open(&vdev, 0).is_ok());
        assert_eq!(vdev.state(), crate::vdev::VdevState::Offline);
        // I/O to the missing leg fails ENOTSUP (EOPNOTSUPP == ENOTSUP ==
        // 95 on Linux — the C-parity errno).
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = crate::vdev::vdev_io_start(&vdev, &mut zio, &executor);
        assert!(
            matches!(result, Err(Error::NotSupported)),
            "missing/hole I/O must be ENOTSUP (got {result:?})"
        );
        assert_eq!(Error::NotSupported.to_errno(), 95);
    }
}

/// (e): a supported kind (`disk`) is behavior-unchanged — `build_node`
/// carries it as a disk leaf matched to the provided device.
#[test]
pub(super) fn import_disk_kind_is_behavior_unchanged() {
    // A C-created disk node carries its `path`; the import matches the
    // supplied leaf against it (exact path first, then basename).
    let mut node = Nvlist::new();
    node.set_string("type", "disk");
    node.set_u64("guid", 0xD15C);
    node.set_u64("top_guid", 0xD15C);
    node.set_string("path", "disk0");
    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let dev = dev_arc(MemDevice::new(PSIZE));
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = vec![("disk0".to_string(), dev, PSIZE)];
    let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes).unwrap();
    let vd = &vdevs[id.get() as usize - 1];
    assert_eq!(vd.kind, VdevKind::Disk);
    assert!(
        devices[id.get() as usize - 1].is_some(),
        "leaf matched the device"
    );
    assert_eq!(psizes[id.get() as usize - 1], PSIZE);
}

/// (c): a `log:`/`l2cache:` *section* is a **disk-typed** vdev carrying
/// the `is_log` / `isl2cache` property (C `vdev.c:875-880`), *not* a
/// `log`-typed node. It imports as an ordinary disk (behavior-unchanged),
/// distinct from a `log`-typed `vdev_tree` entry (refused, EINVAL — test
/// (b) above). The `status -v` rendering of the section is VDEV-7.
#[test]
pub(super) fn import_disk_typed_with_is_log_is_just_a_disk() {
    let mut node = Nvlist::new();
    node.set_string("type", "disk");
    node.set_u64("guid", 0xC4C3);
    node.set_u64("top_guid", 0xC4C3);
    node.set_string("path", "slog0");
    node.set_u64("is_log", 1); // C `is_log` property (a `log:` section)
    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let dev = dev_arc(MemDevice::new(PSIZE));
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = vec![("slog0".to_string(), dev, PSIZE)];
    let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes).unwrap();
    let vd = &vdevs[id.get() as usize - 1];
    // A disk-typed node with `is_log` imports as a plain disk — **not**
    // the refused `Log` kind (that would be a `log`-typed entry, refused
    // with EINVAL at open).
    assert_eq!(
        vd.kind,
        VdevKind::Disk,
        "a log: section is a disk, not a refused kind"
    );
    assert!(
        devices[id.get() as usize - 1].is_some(),
        "the log: disk matches its device"
    );
}

/// C `spa_tryimport`: a read-only label probe; a mirror's legs are
/// deduped by `pool_guid`; an unlabelled device is silently skipped;
/// the result is sorted by pool name.
#[test]
pub(super) fn tryimport_finds_and_dedupes_candidates() {
    let a = dev_arc(MemDevice::new(PSIZE));
    let b = dev_arc(MemDevice::new(PSIZE));
    let blank = dev_arc(MemDevice::new(PSIZE));
    let m1 = dev_arc(MemDevice::new(PSIZE));
    let m2 = dev_arc(MemDevice::new(PSIZE));

    Spa::create(
        "alpha",
        vec![("a".to_string(), VdevKind::Disk, a.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    Spa::create(
        "beta",
        vec![("b".to_string(), VdevKind::Disk, b.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    // A mirror: both legs report the same pool.
    Spa::create(
        "mirror",
        vec![
            ("m1".to_string(), VdevKind::Disk, m1.clone(), PSIZE),
            ("m2".to_string(), VdevKind::Disk, m2.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    let found = Spa::tryimport(vec![
        ("a".to_string(), a, PSIZE),
        ("b".to_string(), b, PSIZE),
        ("blank".to_string(), blank, PSIZE),
        ("m1".to_string(), m1, PSIZE),
        ("m2".to_string(), m2, PSIZE),
    ])
    .unwrap();

    // alpha + beta + mirror (deduped from two legs); the blank device
    // contributes nothing.
    assert_eq!(found.len(), 3);
    assert_eq!(found[0].get_string("name"), Some("alpha"));
    assert_eq!(found[1].get_string("name"), Some("beta"));
    assert_eq!(found[2].get_string("name"), Some("mirror"));
    for cfg in &found {
        assert!(cfg.get_u64("pool_guid").is_some());
        // Read-only probe: the label's state is untouched (ACTIVE).
        assert_eq!(cfg.get_u64("state"), Some(POOL_STATE_ACTIVE));
    }

    // No devices: nothing to probe.
    assert!(matches!(
        Spa::tryimport(vec![]),
        Err(Error::InvalidArgument)
    ));
}

/// C `zpool import -F` / `zc_guid`: a pool whose labels still say ACTIVE
/// is refused without `force` (EBUSY); a guid mismatch is refused
/// (EINVAL); the correct guid + `force` imports.
#[test]
pub(super) fn import_opts_gates_active_state_and_guid() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "gate",
        vec![("gate".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let guid = spa.guid;

    let leaves = || vec![("gate".to_string(), dev.clone(), PSIZE)];

    // The create-time label says ACTIVE: refused without force.
    assert!(matches!(
        Spa::import_opts(leaves(), None, None, false, entropy()),
        Err(Error::TemporarilyUnavailable)
    ));
    // Guid mismatch → the EINVAL surface (C `zfs_ioc_pool_import`).
    assert!(matches!(
        Spa::import_opts(leaves(), Some(0xdead_beef), None, true, entropy()),
        Err(Error::InvalidArgument)
    ));
    // Correct guid + force → imported.
    let imported = Spa::import_opts(leaves(), Some(guid), None, true, entropy()).unwrap();
    assert_eq!(imported.name, "gate");
    assert_eq!(imported.guid, guid);
    drop(imported);
}

/// C `zpool import <newname>`: the namespace name changes, but the
/// on-disk dataset identity (the MOS name map) keeps the original name.
#[test]
pub(super) fn import_opts_renames_the_namespace_name() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);

    // The label now says EXPORTED → no force needed.
    let imported = Spa::import_opts(
        vec![("tank".to_string(), dev, PSIZE)],
        None,
        Some("tank2"),
        false,
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.name, "tank2");
    // The data layer keeps the on-disk identity (the original name).
    assert_eq!(imported.dsl().name(), "tank");
    assert!(imported.dsl().dataset_by_name("tank").is_some());
    assert!(imported.dsl().dataset_by_name("tank/data").is_some());
    assert!(imported.dsl().dataset_by_name("tank2").is_none());
}

/// C `zpool destroy` stamps `POOL_STATE_DESTROYED` in the surviving
/// labels and frees the MOS objects; C's `zpool import` refuses such
/// a pool on every non-`-D` path (userland state filter +
/// `vdev_validate`'s `state != POOL_STATE_ACTIVE` gate), and the
/// scan never lists it. So: import is refused with or without force,
/// and the probe returns no candidate.
#[test]
pub(super) fn destroyed_labels_are_never_importable() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    Spa::create(
        "gone",
        vec![("gone".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Simulate C `zpool destroy`: re-stamp the labels DESTROYED
    // (state 2), everything else left intact.
    let config = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let mut config = config;
    config.set_u64("state", POOL_STATE_DESTROYED);
    for l in 0..crate::vdev::VDEV_LABELS {
        crate::vdev::label::vdev_label_write_config(dev.as_ref(), PSIZE, l, &config).unwrap();
    }

    // Import is refused — even with force (C's `-Df` verbatim import
    // is the only path that sees a destroyed pool; unsupported here).
    let leaves = || vec![("gone".to_string(), dev.clone(), PSIZE)];
    assert!(matches!(
        Spa::import_opts(leaves(), None, None, false, entropy()),
        Err(Error::PoolNotFound)
    ));
    assert!(matches!(
        Spa::import_opts(leaves(), None, None, true, entropy()),
        Err(Error::PoolNotFound)
    ));
    // And the scan never lists the pool (C: "no pools available
    // to import").
    assert!(Spa::tryimport(vec![("gone".to_string(), dev, PSIZE)])
        .unwrap()
        .is_empty());
}

/// C `vdev_uberblock_load` (vdev_label.c:1597) compares every valid
/// uberblock across all labels **and all legs** (max txg wins, C
/// `vdev_uberblock_compare`) and the import opens the winner's state.
/// Pins the cross-leg selection: a mirror's legs diverged (leg1 stale
/// at txg 1, leg0 current at txg 2) — the import must land on the
/// current leg's uberblock, not the stale one, even when the stale
/// leg's device leads the import.
#[test]
pub(super) fn import_selects_the_best_uberblock_across_leaves() {
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "dualedge",
        vec![
            ("dualedge0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("dualedge1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.txg.lock().open();
    spa.sync(&FixedTime(T1)).unwrap();
    let cur = spa.uberblock.clone().unwrap();
    assert_eq!(
        cur.ub_txg,
        crate::txg::TXG_INITIAL + 1,
        "create @ TXG_INITIAL (4) + one more sync @ TXG_INITIAL+1 (5)"
    );
    drop(spa);

    // Diverge leg1: wipe its uberblock ring, then stamp a single stale
    // uberblock (txg 1; the same guid sum and root block pointer, so
    // the only difference is the selection-relevant txg).
    let zeros = vec![0u8; crate::vdev::label::VDEV_UBERBLOCK_RING as usize];
    for l in 0..crate::vdev::VDEV_LABELS {
        let off = crate::vdev::label::vdev_label_offset(PSIZE, l)
            + crate::vdev::label::VDEV_UBERBLOCK_OFFSET;
        dev1.write(off, &zeros).unwrap();
    }
    let mut stale = cur.clone();
    stale.ub_txg = 1;
    crate::vdev::label::vdev_uberblock_sync(dev1.as_ref(), PSIZE, 9, &stale).unwrap();

    // The stale leg leads the import; the best uberblock across the
    // legs (leg0's txg 2) must still win.
    let leaves = vec![
        ("dualedge1".to_string(), dev1, PSIZE),
        ("dualedge0".to_string(), dev0, PSIZE),
    ];
    let imported = Spa::import_opts(leaves, None, None, true, entropy()).unwrap();
    assert_eq!(
        imported.uberblock.as_ref().unwrap().ub_txg,
        crate::txg::TXG_INITIAL + 1,
        "the best uberblock across the legs must win"
    );
}

/// C `spa_ld_check_features` (spa.c:5179): a feature present in the
/// pool's `features_for_read` ZAP but unknown to the importing
/// software fails the import (ENOTSUP, "pool uses unsupported
/// features", spa.c:5253-5258); a missing *write* feature degrades it
/// to a read-only import (spa.c:5212-5217, `ZPOOL_CONFIG_CAN_RDONLY`
/// at spa.c:5229). OX pins the **lenient deviation**: the import path
/// never gates on the feature tables (OX's create stamps C's exact
/// 47-feature set — `POOL_FEATURES`, and OX never writes a feature it
/// does not understand), so a pool carrying an unknown feature name
/// still imports and is usable RW.
#[test]
pub(super) fn import_ignores_unknown_feature_tables() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "featgate",
        vec![("featgate0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // Patch the `features_for_read` ZAP with an unknown feature at a
    // non-zero refcount — the shape C's `spa_features_check` walks
    // (zfeature.c:175).
    //
    // The ZAP's object id is allocated at create (the chunk-model order),
    // so resolve it from the pool dir (MOS obj 1, the `features_for_read`
    // key) the way C does, rather than pinning a number.
    //
    // The executor must carry the pool's label-region skip (`Spa::create`
    // writes through a `PoolExecutor` that translates pool offset `o` →
    // device offset `o + VDEV_LABEL_START_SIZE`): a raw `MockExecutor`
    // would address the label bytes as pool data.
    {
        let arc = crate::ArcCache::new(1 << 20);
        let exec = crate::dsl::pool::DslExecutor::new(PoolExecutor::new(
            vec![dev.clone()],
            VDEV_LABEL_START_SIZE,
        ));
        let io = crate::zap::core::ZapIo::new(Txg::from_u64(1), &arc, &exec);
        let sb = spa.dsl().sb().clone();
        let (feat_read, sb) = {
            let mut dir =
                crate::zap::core::Zap::open(sb, crate::dsl::pool::MOS_OBJSET_ID, 1, &io).unwrap();
            let obj = dir.lookup(b"features_for_read", &io).unwrap();
            (obj, dir.close())
        };
        let mut zap =
            crate::zap::core::Zap::open(*sb, crate::dsl::pool::MOS_OBJSET_ID, feat_read, &io)
                .unwrap();
        zap.update(b"com.parity:unknown_probe", 1, &io).unwrap();
        spa.dsl_mut().adopt_superblock(*zap.close());
    }

    spa.txg.lock().open();
    spa.sync(&FixedTime(T1)).unwrap();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);

    // C would refuse this pool (ENOTSUP) or import it read-only; OX
    // imports it RW — the pinned lenient deviation.
    let mut imported = Spa::import_opts(
        vec![("featgate0".to_string(), dev.clone(), PSIZE)],
        None,
        None,
        false,
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.name, "featgate");
    imported.create_dataset("data", &FixedTime(T1)).unwrap();
    imported.sync(&FixedTime(T1)).unwrap();
}

/// C `vdev_validate` (vdev.c:4120-4123): a label config whose
/// `version` is unsupported (`!SPA_VERSION_IS_SUPPORTED`) CANT_OPENs
/// the vdev (`VDEV_AUX_CORRUPT_DATA`); an absent `version` defaults to
/// `SPA_VERSION_INITIAL` (spa.c:4551-4556). OX pins the **lenient
/// deviation**: the import path never consults the label's `version`
/// (it only writes `SPA_VERSION` = 5000, `vdev/label.rs:110`), so a
/// pool stamped with a higher version still imports and is usable.
#[test]
pub(super) fn import_ignores_a_higher_label_version() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "vergate",
        vec![("vergate0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);

    // Raise every label's config `version` above OX's `SPA_VERSION`.
    let mut config = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    config.set_u64("version", 5001);
    for l in 0..crate::vdev::VDEV_LABELS {
        crate::vdev::label::vdev_label_write_config(dev.as_ref(), PSIZE, l, &config).unwrap();
    }

    // OX imports the higher-version pool anyway (lenient deviation),
    // and it is usable RW.
    let mut imported = Spa::import_opts(
        vec![("vergate0".to_string(), dev.clone(), PSIZE)],
        None,
        None,
        false,
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.name, "vergate");
    imported.create_dataset("data", &FixedTime(T1)).unwrap();
    imported.sync(&FixedTime(T1)).unwrap();
}

// ─────────────────────────────────────────────────────────────────────
// Multi-top import (C `zutil_import.c` `get_configs` shape)
// ─────────────────────────────────────────────────────────────────────

/// A two-top pool (mirror + mirror, C `zpool add` shape) with data,
/// exported — the fixture for the multi-top import regression tests.
///
/// Also returns the pool's `status()` config (captured pre-export), whose
/// `vdev_tree` is the root-wrapped pool tree (the legacy OX label shape).
fn multitop_fixture() -> (
    Arc<dyn BlockIo>,
    Arc<dyn BlockIo>,
    Arc<dyn BlockIo>,
    Arc<dyn BlockIo>,
    Nvlist,
) {
    let d0 = dev_arc(MemDevice::new(PSIZE));
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let d3 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "mt",
        vec![
            ("mt0".to_string(), VdevKind::Disk, d0.clone(), PSIZE),
            ("mt1".to_string(), VdevKind::Disk, d1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.vdev_add(
        vec![
            ("mt2".to_string(), VdevKind::Disk, d2.clone(), PSIZE),
            ("mt3".to_string(), VdevKind::Disk, d3.clone(), PSIZE),
        ],
        &FixedTime(T0),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let status = spa.status();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    (d0, d1, d2, d3, status)
}

/// The C per-top label contract end-to-end: each leg's config describes
/// **its own top only** (`top_guid` the top's guid, `vdev_tree` that
/// top's subtree — no `root` wrapper), and the import assembles the pool
/// over the distinct tops (C `get_configs`) with the data top leading.
#[test]
pub(super) fn import_multitop_assembles_the_per_top_labels() {
    let (d0, d1, d2, d3, _status) = multitop_fixture();

    let c0 = vdev_label_read_best_config(d0.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let c2 = vdev_label_read_best_config(d2.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let t0 = c0.get_nvlist("vdev_tree").unwrap();
    let t2 = c2.get_nvlist("vdev_tree").unwrap();
    assert_eq!(
        t0.get_string("type"),
        Some("mirror"),
        "top0's subtree, no root wrapper"
    );
    assert_eq!(
        t2.get_string("type"),
        Some("mirror"),
        "top1's subtree, no root wrapper"
    );
    assert_eq!(t0.get_nvlist_array("children").map(|a| a.len()), Some(2));
    assert_eq!(
        c0.get_u64("vdev_children"),
        Some(2),
        "the pool's total top count"
    );
    assert_ne!(
        c0.get_u64("top_guid"),
        c2.get_u64("top_guid"),
        "distinct tops carry distinct top_guids"
    );

    let imported = Spa::import(
        vec![
            ("mt0".to_string(), d0, PSIZE),
            ("mt1".to_string(), d1, PSIZE),
            ("mt2".to_string(), d2, PSIZE),
            ("mt3".to_string(), d3, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "root carries both tops"
    );
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Mirror),
        "data top (id 0) leads"
    );
    assert!(matches!(imported.vdevs[4].kind, VdevKind::Mirror));
    assert!(
        imported.dsl().dataset_by_name("mt/data").is_some(),
        "data intact"
    );
    // The assembled tops are the legs' own tops (guids from the labels).
    assert_eq!(c0.get_u64("top_guid"), Some(imported.vdevs[1].guid));
    assert_eq!(c2.get_u64("top_guid"), Some(imported.vdevs[4].guid));
}

/// The import is robust to the label set C tolerates: a **stale** sibling
/// (a lower-txg config on the same top — `add_config` takes the best per
/// top) and a **foreign pool's** label on the same device (grouped away by
/// `pool_guid`).
#[test]
pub(super) fn import_multitop_skips_stale_and_foreign_leg_labels() {
    let (d0, d1, d2, d3, _status) = multitop_fixture();
    let c0 = vdev_label_read_best_config(d0.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let pool_guid = c0.get_u64("pool_guid").unwrap();

    // Leg `mt1` (top0's sibling) keeps a STALE config.
    let mut stale = vdev_label_read_best_config(d1.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    stale.set_u64("txg", stale.get_u64("txg").unwrap().wrapping_sub(1));
    for l in 0..crate::vdev::VDEV_LABELS {
        crate::vdev::label::vdev_label_write_config(d1.as_ref(), PSIZE, l, &stale).unwrap();
    }

    // Leg `mt2` (top1's sibling) carries ANOTHER pool's label — the
    // importer must skip it and recover top1 from leg `mt3`.
    let mut foreign = vdev_label_read_best_config(d2.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    foreign.set_u64("pool_guid", pool_guid.wrapping_add(1));
    for l in 0..crate::vdev::VDEV_LABELS {
        crate::vdev::label::vdev_label_write_config(d2.as_ref(), PSIZE, l, &foreign).unwrap();
    }

    let imported = Spa::import(
        vec![
            ("mt0".to_string(), d0, PSIZE),
            ("mt1".to_string(), d1, PSIZE),
            ("mt2".to_string(), d2, PSIZE),
            ("mt3".to_string(), d3, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs[0].children.len(), 2, "both tops recovered");
    assert!(matches!(imported.vdevs[1].kind, VdevKind::Mirror));
    assert!(matches!(imported.vdevs[4].kind, VdevKind::Mirror));
    assert!(
        imported.dsl().dataset_by_name("mt/data").is_some(),
        "data intact"
    );
}

/// The legacy OX label shape — one **root-wrapped** pool tree on every leg
/// (the `spa_sync`/MOS form) — still imports (the `type == "root"`
/// branch), with both tops under the root and the data intact.
#[test]
pub(super) fn import_multitop_accepts_the_legacy_root_wrapped_label() {
    let (d0, d1, d2, d3, status) = multitop_fixture();
    let full = status.get_nvlist("vdev_tree").unwrap().clone();
    assert_eq!(
        full.get_string("type"),
        Some("root"),
        "status carries the root form"
    );
    assert_eq!(full.get_nvlist_array("children").map(|a| a.len()), Some(2));

    // Re-stamp every leg with the root-wrapped shape (one config for all).
    let mut cfg = vdev_label_read_best_config(d0.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    cfg.set_nvlist("vdev_tree", full);
    cfg.set_u64("top_guid", cfg.get_u64("pool_guid").unwrap());
    for d in [&d0, &d1, &d2, &d3] {
        for l in 0..crate::vdev::VDEV_LABELS {
            crate::vdev::label::vdev_label_write_config(d.as_ref(), PSIZE, l, &cfg).unwrap();
        }
    }

    let imported = Spa::import(
        vec![
            ("mt0".to_string(), d0, PSIZE),
            ("mt1".to_string(), d1, PSIZE),
            ("mt2".to_string(), d2, PSIZE),
            ("mt3".to_string(), d3, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "both tops under the root"
    );
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Mirror),
        "data top leads"
    );
    assert!(matches!(imported.vdevs[4].kind, VdevKind::Mirror));
    assert!(
        imported.dsl().dataset_by_name("mt/data").is_some(),
        "data intact"
    );
}
