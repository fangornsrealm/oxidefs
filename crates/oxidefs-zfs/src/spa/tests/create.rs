// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: pool creation (single disk, mirror, RAID-Z, file-backed).

use super::common::*;
use super::*;

#[test]
pub(super) fn create_single_disk_pool() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "tank",
        vec![("disk0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    assert_eq!(spa.state, SpaState::Open);
    assert_eq!(spa.name, "tank");
    assert_ne!(spa.guid, 0);
    assert_eq!(spa.vdevs.len(), 2);
    assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
    assert!(matches!(spa.vdevs[1].kind, VdevKind::Disk));

    // Topology: root(0) → disk(1); the disk is its own top.
    assert_eq!(
        spa.vdevs[0].children,
        vec![NonZeroU64::try_from(2).unwrap()]
    );
    assert_eq!(spa.vdevs[1].top, Some(NonZeroU64::try_from(2).unwrap()));
    assert_eq!(spa.vdevs[1].parent, Some(NonZeroU64::try_from(1).unwrap()));

    // Guid sums bottom-up (C `ub_guid_sum` wraps — random 64-bit guids
    // overflow a plain `+` in debug builds; the engine sums with wrapping).
    assert_eq!(spa.vdevs[1].guid_sum, spa.vdevs[1].guid);
    assert_eq!(
        spa.vdevs[0].guid_sum,
        spa.vdevs[0].guid.wrapping_add(spa.vdevs[1].guid)
    );
    assert_eq!(spa.guid, spa.vdevs[0].guid);

    // On-disk uberblock: txg 1, matching guid sum.
    let ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    // C `spa_create` starts a new pool at `TXG_INITIAL` (4); the first
    // published uberblock is at txg 4 (measured: a fresh C pool publishes
    // ub_txg slots [4, 5]). See `crate::txg::TXG_INITIAL` for why the first
    // txg must be 4, not 1 (the C ZIL `zl_destroy_txg` sentinel is 3).
    assert_eq!(ub.ub_txg, crate::txg::TXG_INITIAL);
    assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);
    assert_eq!(ub.ub_software_version, crate::vdev::label::SPA_VERSION);

    // Config label: txg `TXG_INITIAL` (4, C `spa_create`'s starting txg),
    // top-leaf-shaped tree (the fork's oracle form);
    // `create_txg` is stamped on the top vdev, not the top level.
    let cfg = vdev_label_read_best_config(dev.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    assert_eq!(cfg.get_u64("txg").unwrap(), crate::txg::TXG_INITIAL);
    assert!(cfg.get_u64("create_txg").is_none());
    let tree = cfg.get_nvlist("vdev_tree").unwrap();
    assert_eq!(tree.get_string("type").unwrap(), "disk");
    assert_eq!(tree.get_u64("create_txg").unwrap(), crate::txg::TXG_INITIAL);
    assert_eq!(
        cfg.get_u64("version").unwrap(),
        crate::vdev::label::SPA_VERSION
    );
    assert_eq!(cfg.get_string("name").unwrap(), "tank");
}

// -- K8a: the uberblock's `ub_rootbp` (PLAN_K8 §2 Step 1) ------------

#[test]
pub(super) fn create_stamps_a_valid_mos_rootbp() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "k8a",
        vec![("k8a0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // The loaded uberblock's `ub_rootbp` is a non-HOLE `DMU_OT_OBJSET`
    // block (K8a Step 1: this was the all-zero HOLE that made a C
    // `zpool import` panic in `zio_buf_alloc(0)`).
    let ub = spa.uberblock.as_ref().unwrap();
    assert_ne!(ub.ub_rootbp, [0u8; 128], "ub_rootbp must be non-HOLE");
    let root = root_bp(ub);
    assert!(!root.is_hole(), "root blkptr non-HOLE");
    assert_eq!(root.type_, 11, "root block type == DMU_OT_OBJSET");
    assert_eq!(root.level, 0, "root is a level-0 block");
    assert_eq!(root.lsize, 4096, "root lsize == OBJSET_PHYS_SIZE_V3");

    // The on-disk (label) uberblock carries the same root — the data is
    // in place before the identity commits it.
    let disk_ub = vdev_uberblock_load(dev.as_ref(), PSIZE, 9)
        .unwrap()
        .unwrap();
    assert_eq!(
        disk_ub.ub_rootbp, ub.ub_rootbp,
        "label rootbp matches in-memory"
    );
}

/// A leaf whose *non-zero* label writes fail (a mid-create I/O error)
/// must end up with its labels zeroed again after the failed create:
/// the device is back to the fresh, unlabelled state, so no invisible
/// partially-labelled pool is left behind (audit finding #9).
#[test]
pub(super) fn create_failure_rolls_back_partial_labels() {
    /// A device that rejects non-zero writes into the two label regions
    /// (the rest of the surface — reads, flush, data-region writes, and
    /// the rollback's zero label writes — behaves like a normal device).
    struct FlakyLabelDevice {
        inner: MemDevice,
        psize: u64,
    }

    impl BlockIo for FlakyLabelDevice {
        fn block_size(&self) -> usize {
            self.inner.block_size()
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            self.inner.read(offset, buf)
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let in_labels =
                offset < VDEV_LABEL_START_SIZE || offset >= self.psize - VDEV_LABEL_END_SIZE;
            if in_labels && buf.iter().any(|b| *b != 0) {
                return Err(BlockIoError::Io);
            }
            self.inner.write(offset, buf)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            self.inner.flush()
        }
    }

    let dev = dev_arc(FlakyLabelDevice {
        inner: MemDevice::new(PSIZE),
        psize: PSIZE,
    });
    // The data layers write fine (they live in the data region), but the
    // first non-zero label write fails — create must return an error
    // rather than panic.
    let created = Spa::create(
        "halfmade",
        vec![("half0".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    );
    assert!(created.is_err(), "create fails when a label write fails");

    // The rollback restored the fresh-device state: every label is
    // zeroed again, so the leaf is unlabelled — an in-use probe sees no
    // pool and a re-create of the device is clean.
    assert_eq!(
        vdev_label_read_best_config(dev.as_ref(), PSIZE).unwrap(),
        None,
        "the rollback cleared every label — the leaf is unlabelled again"
    );
}

#[test]
pub(super) fn create_mirror_pool_and_import() {
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "mirror",
        vec![
            ("disk1".to_string(), VdevKind::Disk, d1.clone(), PSIZE),
            ("disk2".to_string(), VdevKind::Disk, d2.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    assert_eq!(spa.vdevs.len(), 4);
    assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
    assert!(matches!(spa.vdevs[1].kind, VdevKind::Mirror));
    assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
    assert!(matches!(spa.vdevs[3].kind, VdevKind::Disk));

    // Mirror(1) is its own top; disks point at it.
    let two = Some(NonZeroU64::try_from(2).unwrap());
    assert_eq!(spa.vdevs[1].top, two);
    assert_eq!(spa.vdevs[2].top, two);
    assert_eq!(spa.vdevs[3].top, two);
    assert_eq!(spa.vdevs[2].parent, two);
    assert_eq!(
        spa.vdevs[1].children,
        vec![
            NonZeroU64::try_from(3).unwrap(),
            NonZeroU64::try_from(4).unwrap()
        ]
    );

    // Import from the same devices (same paths).
    let imported = Spa::import(
        vec![
            ("disk1".to_string(), d1, PSIZE),
            ("disk2".to_string(), d2, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.state, SpaState::Open);
    assert_eq!(imported.name, "mirror");
    assert_eq!(imported.guid, spa.guid);
    assert_eq!(imported.vdevs.len(), 4);
    assert_eq!(imported.create_txg, crate::txg::TXG_INITIAL);
    let ub = imported.uberblock.unwrap();
    assert_eq!(ub.ub_txg, crate::txg::TXG_INITIAL);
    assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);
}

// -- RAID-Z (VDEV-2) acceptance --------------------------------------

#[test]
pub(super) fn create_raidz_pool_shape_and_config() {
    // RAID-Z1 over 3 legs: root(0) → raidz(1, the top) → 3 disks.
    let spa = Spa::create_raidz("rpool", raidz_leaves(3), 1, &FixedTime(T0), entropy()).unwrap();

    assert_eq!(spa.state, SpaState::Open);
    assert_eq!(spa.name, "rpool");
    assert_ne!(spa.guid, 0);
    assert_eq!(spa.vdevs.len(), 5);
    assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
    assert!(matches!(spa.vdevs[1].kind, VdevKind::Raidz));
    assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
    assert!(matches!(spa.vdevs[3].kind, VdevKind::Disk));
    assert!(matches!(spa.vdevs[4].kind, VdevKind::Disk));

    // The raidz is its own top; the disks point at it.
    let top = Some(NonZeroU64::try_from(2).unwrap());
    assert_eq!(spa.vdevs[1].nparity, 1);
    assert_eq!(spa.vdevs[1].top, top);
    assert_eq!(spa.vdevs[1].parent, Some(NonZeroU64::try_from(1).unwrap()));
    assert_eq!(
        spa.vdevs[1].children,
        vec![
            NonZeroU64::try_from(3).unwrap(),
            NonZeroU64::try_from(4).unwrap(),
            NonZeroU64::try_from(5).unwrap()
        ]
    );
    for i in 2..5 {
        assert_eq!(spa.vdevs[i].top, top);
        assert_eq!(spa.vdevs[i].parent, top);
    }

    // The pool's address space is the **data capacity** (parity
    // excluded): for a 3-leg RAID-Z1 that is 2× one leg's data region
    // (C `vdev_raidz_asize_to_psize` over the top's `asize`) — smaller
    // than the top's full stripe space (`asize`).
    let leg_data = PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE;
    assert_eq!(
        spa.vdevs[1].asize(),
        leg_data * 3,
        "top = min_child × ncols"
    );
    assert_eq!(
        spa.data_region_size,
        leg_data * 2,
        "data capacity = min_child × (ncols − nparity)"
    );
    assert!(
        spa.data_region_size < spa.vdevs[1].asize(),
        "parity is excluded"
    );
    let status = spa.status();
    assert_eq!(spa.data_region_size, status.get_u64("size").unwrap());

    // The config (status) reports the raidz top with `nparity` and the
    // 3 data/parity legs as children.
    let tree = status.get_nvlist("vdev_tree").unwrap();
    assert_eq!(tree.get_string("type").unwrap(), "raidz");
    assert_eq!(tree.get_u64("nparity").unwrap(), 1);
    let children = tree.get_nvlist_array("children").unwrap();
    assert_eq!(children.len(), 3);
    assert!(children
        .iter()
        .all(|c| c.get_string("type") == Some("disk")));
}

#[test]
pub(super) fn create_raidz_parity_2_and_parity_3() {
    // RAID-Z2 over 4 legs (2 parity + 2 data): data capacity is 2× leg.
    let z2 = Spa::create_raidz("rpool2", raidz_leaves(4), 2, &FixedTime(T0), entropy()).unwrap();
    assert_eq!(z2.vdevs[1].nparity, 2);
    assert_eq!(z2.vdevs.len(), 6); // root + raidz + 4 disks
    let leg_data = PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE;
    assert_eq!(z2.data_region_size, leg_data * 2);
    let st2 = z2.status();
    let t2 = st2.get_nvlist("vdev_tree").unwrap();
    assert_eq!(t2.get_u64("nparity").unwrap(), 2);
    assert_eq!(t2.get_nvlist_array("children").unwrap().len(), 4);

    // RAID-Z3 over 4 legs (3 parity + 1 data): data capacity is 1× leg.
    let z3 = Spa::create_raidz("rpool3", raidz_leaves(4), 3, &FixedTime(T0), entropy()).unwrap();
    assert_eq!(z3.vdevs[1].nparity, 3);
    assert_eq!(z3.data_region_size, leg_data);
    let st3 = z3.status();
    let t3 = st3.get_nvlist("vdev_tree").unwrap();
    assert_eq!(t3.get_u64("nparity").unwrap(), 3);
    assert_eq!(t3.get_nvlist_array("children").unwrap().len(), 4);
}

#[test]
pub(super) fn create_raidz_import_round_trip() {
    let d0 = dev_arc(MemDevice::new(PSIZE));
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create_raidz(
        "rpool",
        vec![
            ("rleg0".to_string(), VdevKind::Disk, d0.clone(), PSIZE),
            ("rleg1".to_string(), VdevKind::Disk, d1.clone(), PSIZE),
            ("rleg2".to_string(), VdevKind::Disk, d2.clone(), PSIZE),
        ],
        1,
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let (name, guid, data_region_size) = (spa.name.clone(), spa.guid, spa.data_region_size);
    drop(spa);

    // Import from the same devices: the parity must survive the label
    // round trip (C `vdev_raidz_init` reads `nparity` back) and the
    // allocator's data capacity must match the create-time value.
    let imported = Spa::import(
        vec![
            ("rleg0".to_string(), d0, PSIZE),
            ("rleg1".to_string(), d1, PSIZE),
            ("rleg2".to_string(), d2, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.state, SpaState::Open);
    assert_eq!(imported.name, name);
    assert_eq!(imported.guid, guid);
    assert_eq!(imported.vdevs.len(), 5);
    assert!(matches!(imported.vdevs[1].kind, VdevKind::Raidz));
    assert_eq!(imported.vdevs[1].nparity, 1, "nparity survives import");
    assert_eq!(imported.data_region_size, data_region_size);
    assert_eq!(
        imported.uberblock.unwrap().ub_guid_sum,
        imported.vdevs[0].guid_sum
    );
}

// -- DRAID (VDEV-3) acceptance ---------------------------------------

/// Leg size for DRAID create tests. DRAID's reflow scratch reserve
/// (Klaras 2.4.5: 43.5 MiB) plus the 4.5 MiB label reservation require a
/// leg of at least 48 MiB, so these tests use 64 MiB legs (C enforces the
/// same 64 MiB minimum — a 32 MiB leg is rejected with "less than the
/// minimum size (64M)").
const DRAID_PSIZE: u64 = 64 * 1024 * 1024;

/// `n` fresh disk legs for a DRAID create (each a full [`DRAID_PSIZE`]).
fn draid_leaves(n: usize) -> Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)> {
    (0..n)
        .map(|i| {
            (
                format!("dleg{i}"),
                VdevKind::Disk,
                dev_arc(MemDevice::new(DRAID_PSIZE)),
                DRAID_PSIZE,
            )
        })
        .collect()
}


#[test]
pub(super) fn create_raidz5_legs_control() {
    // Control: a 5-leg RAID-Z (4 data + 1 parity, ncols = 5 — the same
    // column count as the 5-leg DRAID). If this ALSO fails, the bug is in
    // the shared create path at ncols >= 5, not DRAID-specific.
    let spa = Spa::create_raidz("rz5", raidz_leaves(5), 1, &FixedTime(T0), entropy()).unwrap();
    assert_eq!(spa.state, SpaState::Open);
    assert_eq!(spa.vdevs.len(), 7);
}

#[test]
pub(super) fn create_draid3_legs() {
    let spa = Spa::create_draid("d3", draid_leaves(3), 2, 1, 0, 1, &FixedTime(T0), entropy()).unwrap();
    assert_eq!(spa.state, SpaState::Open);
    assert_eq!(spa.vdevs.len(), 5);
    assert_eq!(spa.vdevs[1].ndata, 2);
    assert_eq!(spa.vdevs[1].nparity, 1);
}

#[test]
pub(super) fn create_draid_pool_shape_and_config() {
    // DRAID1 over 5 legs (4 data + 1 parity, ngroups = 1):
    // root(0) → draid(1, the top) → 5 disks.
    let spa = Spa::create_draid(
        "dpool",
        draid_leaves(5),
        4,
        1,
        0,
        1,
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    assert_eq!(spa.state, SpaState::Open);
    assert_eq!(spa.name, "dpool");
    assert_eq!(spa.vdevs.len(), 7);
    assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
    assert!(matches!(spa.vdevs[1].kind, VdevKind::Draid));
    assert_eq!(spa.vdevs[1].ndata, 4, "draid ndata");
    assert_eq!(spa.vdevs[1].nparity, 1, "draid nparity");
    assert_eq!(spa.vdevs[1].nspares, 0, "draid nspares");
    assert_eq!(spa.vdevs[1].ngroups, 1, "draid ngroups");

    // The pool's address space is the **data capacity** (parity + spares
    // excluded): for a 5-leg DRAID1 that is 4/5 of the top's asize
    // (C `vdev_draid_asize_to_psize`: `(asize / groupwidth) * ndata`).
    let leg = spa.vdevs[2].asize();
    let top_asize = spa.vdevs[1].asize();
    assert!(top_asize > 0, "top asize is set");
    assert_eq!(
        spa.data_region_size,
        (top_asize / 5) * 4,
        "data capacity = top_asize / 5 * 4"
    );
    assert!(
        spa.data_region_size < top_asize,
        "parity is excluded"
    );

    // The config (status) reports the draid top with the draid keys and
    // 5 disk legs as children.
    let status = spa.status();
    let tree = status.get_nvlist("vdev_tree").unwrap();
    assert_eq!(tree.get_string("type").unwrap(), "draid");
    assert_eq!(tree.get_u64("nparity").unwrap(), 1);
    assert_eq!(tree.get_u64("draid_ndata").unwrap(), 4);
    assert_eq!(tree.get_u64("draid_nspares").unwrap(), 0);
    assert_eq!(tree.get_u64("draid_ngroups").unwrap(), 1);
    let children = tree.get_nvlist_array("children").unwrap();
    assert_eq!(children.len(), 5);
    assert!(children
        .iter()
        .all(|c| c.get_string("type") == Some("disk")));
}

#[test]
pub(super) fn create_draid_import_round_trip() {
    let d0 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let d1 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let d2 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let d3 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let d4 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let spa = Spa::create_draid(
        "dpool",
        vec![
            ("dleg0".to_string(), VdevKind::Disk, d0.clone(), DRAID_PSIZE),
            ("dleg1".to_string(), VdevKind::Disk, d1.clone(), DRAID_PSIZE),
            ("dleg2".to_string(), VdevKind::Disk, d2.clone(), DRAID_PSIZE),
            ("dleg3".to_string(), VdevKind::Disk, d3.clone(), DRAID_PSIZE),
            ("dleg4".to_string(), VdevKind::Disk, d4.clone(), DRAID_PSIZE),
        ],
        4,
        1,
        0,
        1,
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let (name, guid, data_region_size) = (spa.name.clone(), spa.guid, spa.data_region_size);
    drop(spa);

    // Import from the same devices: the draid keys must survive the label
    // round trip (C `vdev_draid_init` reads `draid_ndata` /
    // `draid_nspares` / `draid_ngroups` back) and the allocator's data
    // capacity must match the create-time value.
    let imported = Spa::import(
        vec![
            ("dleg0".to_string(), d0, DRAID_PSIZE),
            ("dleg1".to_string(), d1, DRAID_PSIZE),
            ("dleg2".to_string(), d2, DRAID_PSIZE),
            ("dleg3".to_string(), d3, DRAID_PSIZE),
            ("dleg4".to_string(), d4, DRAID_PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.state, SpaState::Open);
    assert_eq!(imported.name, name);
    assert_eq!(imported.guid, guid);
    assert_eq!(imported.vdevs.len(), 7);
    assert!(matches!(imported.vdevs[1].kind, VdevKind::Draid));
    assert_eq!(imported.vdevs[1].ndata, 4, "ndata survives import");
    assert_eq!(imported.vdevs[1].nparity, 1, "nparity survives import");
    assert_eq!(imported.vdevs[1].nspares, 0, "nspares survives import");
    assert_eq!(imported.vdevs[1].ngroups, 1, "ngroups survives import");
    assert_eq!(imported.data_region_size, data_region_size);
    assert_eq!(
        imported.uberblock.unwrap().ub_guid_sum,
        imported.vdevs[0].guid_sum
    );
}

#[test]
pub(super) fn create_draid_rejects_bad_geometry() {
    // nparity == 4 exceeds VDEV_DRAID_MAXPARITY (3).
    assert!(matches!(
        Spa::create_draid("bad1", draid_leaves(8), 4, 4, 0, 1, &FixedTime(T0), entropy()),
        Err(Error::InvalidArgument)
    ));
    // ndata == 0 is rejected.
    assert!(matches!(
        Spa::create_draid("bad2", draid_leaves(3), 0, 1, 0, 1, &FixedTime(T0), entropy()),
        Err(Error::InvalidArgument)
    ));
    // children < ndata + nparity + nspares is rejected.
    assert!(matches!(
        Spa::create_draid("bad3", draid_leaves(3), 4, 1, 0, 1, &FixedTime(T0), entropy()),
        Err(Error::InvalidArgument)
    ));
    // ngroups == 0 is rejected.
    assert!(matches!(
        Spa::create_draid("bad4", draid_leaves(5), 4, 1, 0, 0, &FixedTime(T0), entropy()),
        Err(Error::InvalidArgument)
    ));
}

#[test]
pub(super) fn create_raidz_rejects_too_few_leaves() {
    // Parity 2 needs ≥ 3 legs; 2 legs is an "invalid vdev specification".
    assert!(matches!(
        Spa::create_raidz("bad", raidz_leaves(2), 2, &FixedTime(T0), entropy(),),
        Err(Error::InvalidArgument)
    ));
    // Parity 1 needs ≥ 2 legs; a single leg is rejected.
    assert!(matches!(
        Spa::create_raidz("bad1", raidz_leaves(1), 1, &FixedTime(T0), entropy(),),
        Err(Error::InvalidArgument)
    ));
}

#[test]
pub(super) fn create_raidz_rejects_bad_parity() {
    // Parity 4 exceeds `VDEV_RAIDZ_MAXPARITY` (3).
    assert!(matches!(
        Spa::create_raidz("bad", raidz_leaves(6), 4, &FixedTime(T0), entropy(),),
        Err(Error::InvalidArgument)
    ));
    // Parity 0 is not a RAID-Z (that is the mirror/single surface).
    assert!(matches!(
        Spa::create_raidz("bad0", raidz_leaves(3), 0, &FixedTime(T0), entropy(),),
        Err(Error::InvalidArgument)
    ));
}

// -- K7-3: the scrub repair step (plan §2.3 / harness P07) -----------

#[test]
pub(super) fn create_refuses_in_use_device() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let leaves = vec![("dup".to_string(), VdevKind::Disk, dev, PSIZE)];
    let spa = Spa::create("used", leaves.clone(), &FixedTime(T0), entropy()).unwrap();
    drop(spa);
    let again = Spa::create("other", leaves, &FixedTime(T0), entropy());
    assert!(matches!(again, Err(Error::AlreadyExists)));
}

#[test]
pub(super) fn create_catches_duplicate_leaf_in_one_call() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let dup = Spa::create(
        "dup",
        vec![
            ("dup2".to_string(), VdevKind::Disk, dev.clone(), PSIZE),
            ("dup2".to_string(), VdevKind::Disk, dev.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    );
    assert!(matches!(dup, Err(Error::AlreadyExists)));
}

#[test]
pub(super) fn create_file_pool_and_import() {
    let path = temp_img("filepool");
    let path_str = path.display().to_string();
    pre_size(&path, PSIZE);
    let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());

    let spa = Spa::create(
        "filepool",
        vec![(path_str.clone(), VdevKind::File, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // File leaf: real geometry from the real psize (unlike the disk stub).
    assert_eq!(spa.vdevs.len(), 2);
    assert!(matches!(spa.vdevs[1].kind, VdevKind::File));
    assert_eq!(spa.vdevs[1].state(), crate::vdev::VdevState::Healthy);
    assert_eq!(spa.vdevs[1].ashift(), 9); // SPA_MINBLOCKSHIFT (512B), not the disk default
    assert_eq!(
        spa.vdevs[1].meta_size(),
        PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
    );

    // Labels landed in all four slots.
    for l in 0..4 {
        let cfg = crate::vdev::label::vdev_label_read_config(dev.as_ref(), PSIZE, l).unwrap();
        assert!(cfg.is_some(), "label {l} must carry the config");
    }

    // Import over the *same file*: identity + kind must survive.
    let imported = Spa::import(vec![(path_str.clone(), dev.clone(), PSIZE)], entropy()).unwrap();
    assert_eq!(imported.state, SpaState::Open);
    assert_eq!(imported.name, "filepool");
    assert_eq!(imported.guid, spa.guid);
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::File),
        "a file vdev must stay a file vdev across import"
    );
    assert_eq!(imported.vdevs[1].path, Some(path_str.clone()));
    assert_eq!(imported.vdevs[1].state(), crate::vdev::VdevState::Healthy);
    assert_eq!(imported.create_txg, crate::txg::TXG_INITIAL);
    let ub = imported.uberblock.as_ref().unwrap();
    assert_eq!(ub.ub_txg, crate::txg::TXG_INITIAL);
    assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);

    // The config re-emits the top leaf directly (no root wrapper):
    // type "file", real `asize`, no `rotational` (byte-compat surface).
    let st = imported.status();
    let tree = st.get_nvlist("vdev_tree").unwrap();
    assert_eq!(tree.get_string("type").unwrap(), "file");
    assert_eq!(tree.get_string("path").unwrap(), &path_str);
    assert_eq!(tree.get_u64("ashift").unwrap(), 9); // SPA_MINBLOCKSHIFT
    assert_eq!(tree.get_u64("min_alloc").unwrap(), 512); // 1 << 9
    assert_eq!(
        tree.get_u64("asize").unwrap(),
        PSIZE - crate::vdev::VDEV_LABEL_START_SIZE - crate::vdev::VDEV_LABEL_END_SIZE
    );
    assert!(tree.get_u64("rotational").is_none());
    // Top-level min_alloc/max_alloc == the leaf min_asize (fork oracle).
    assert_eq!(st.get_u64("min_alloc").unwrap(), 512);
    assert_eq!(st.get_u64("max_alloc").unwrap(), 512);

    let _ = std::fs::remove_file(&path);
}

#[test]
pub(super) fn create_file_pool_too_small() {
    let path = temp_img("filetoo_small");
    let small = 1 * 1024 * 1024;
    pre_size(&path, small);
    let dev = dev_arc(FileBlockIo::open(&path, 4096).unwrap());

    // Below FILE_MIN_SIZE (label start + end regions): refuse to create.
    let result = Spa::create(
        "tiny",
        vec![(
            path.display().to_string(),
            VdevKind::File,
            dev.clone(),
            small,
        )],
        &FixedTime(T0),
        entropy(),
    );
    assert!(result.is_err());

    // ...and it left no labels behind.
    assert!(
        crate::vdev::label::vdev_label_read_best_config(dev.as_ref(), small)
            .unwrap()
            .is_none()
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
pub(super) fn create_rejects_non_leaf_kinds() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let result = Spa::create(
        "badkind",
        vec![("raidz0".to_string(), VdevKind::Raidz, dev, PSIZE)],
        &FixedTime(T0),
        entropy(),
    );
    assert!(matches!(result, Err(Error::NotSupported)));
}

// ── VDEV-1: dispatch parity, error codes, import hardening ─────────

/// Create → datasets → sync → export → import: the dataset tree (names,
/// dsobjs, parent links) survives the round trip through the data
/// region — the pool exposes its datasets to upper layers (PLAN §8.4).
#[test]
pub(super) fn create_import_round_trip_preserves_datasets() {
    let dev = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "rt",
        vec![("rt".to_string(), VdevKind::Disk, dev.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.create_dataset("data/nested", &FixedTime(T1)).unwrap();
    // The C-importable layout (K2a Step 2) carries the three `$ORIGIN`
    // specials + the root alongside the two user datasets.
    assert_eq!(spa.datasets().len(), 5); // root + 3 specials + data + data/nested
    spa.sync(&FixedTime(T1)).unwrap();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);

    let imported = Spa::import(vec![("rt".to_string(), dev, PSIZE)], entropy()).unwrap();
    let dsl = imported.dsl();
    assert_eq!(dsl.datasets().len(), 5);
    let root = dsl.dataset_by_name("rt").expect("the root dataset");
    assert_eq!(dsl.root_dsobj(), root.dsobj);
    let data = dsl.dataset_by_name("rt/data").expect("rt/data");
    let nested = dsl
        .dataset_by_name("rt/data/nested")
        .expect("rt/data/nested");
    // C convention: `dd_parent_obj` is the parent's **dir** object.
    assert_eq!(data.dd.dd_parent_obj, root.ds.ds_dir_obj);
    assert_eq!(nested.dd.dd_parent_obj, data.ds.ds_dir_obj);
}
