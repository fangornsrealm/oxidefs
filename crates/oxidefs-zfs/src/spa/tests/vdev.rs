// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: vdev topology ops (add / remove / attach / detach / replace / split).

use super::common::*;
use super::*;

/// K7-4 on a RAID-Z pool: an added top must survive export → import
/// (the p08 mirror-pool path is green; the raidz-top pool left itself
/// unimportable — the MOS-root read back through the RAID-Z executor
/// failed, `c_root_superblock` → `Corrupt`).
#[test]
pub(super) fn vdev_add_on_raidz_pool_survives_reimport() {
    let d0 = dev_arc(MemDevice::new(PSIZE));
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(PSIZE));
    let a1 = dev_arc(MemDevice::new(PSIZE));
    let a2 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create_raidz(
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
    spa.vdev_add(
        vec![
            ("add0".to_string(), VdevKind::Disk, a0.clone(), PSIZE),
            ("add1".to_string(), VdevKind::Disk, a1.clone(), PSIZE),
            ("add2".to_string(), VdevKind::Disk, a2.clone(), PSIZE),
        ],
        &FixedTime(T1),
    )
    .unwrap();
    let (name, guid) = (spa.name.clone(), spa.guid);
    drop(spa);

    let imported = Spa::import(
        vec![
            ("rleg0".to_string(), d0, PSIZE),
            ("rleg1".to_string(), d1, PSIZE),
            ("rleg2".to_string(), d2, PSIZE),
            ("add0".to_string(), a0, PSIZE),
            ("add1".to_string(), a1, PSIZE),
            ("add2".to_string(), a2, PSIZE),
        ],
        entropy(),
    )
    .expect("a raidz pool with an added top must re-import (C accepts the same pool)");
    assert_eq!(imported.name, name);
    assert_eq!(imported.guid, guid);
    assert!(matches!(imported.vdevs[1].kind, VdevKind::Raidz));
    assert_eq!(imported.vdevs[1].nparity, 1);
}

/// K7-4 on a RAID-Z pool, the live-failure gate: allocations that land in
/// the pool **after** the `vdev_add` (the MOS meta-dnode / ZAP growth a
/// post-add `create_dataset` forces) must be stamped with the data top's
/// vdev (0 — the added top is config-only, no allocator group) and must
/// **read back through the per-top executor** after export → re-import
/// (the live `add_raidz` pool failed here: post-add MOS blocks hit
/// `BadChecksum` on every replica because the re-import routed them to the
/// wrong top). The read-back is what `ofs fs ls` does on the imported
/// pool — import + the dataset-list lookup + opening both datasets' objsets.
#[test]
pub(super) fn vdev_add_on_raidz_pool_post_add_writes_survive_reimport() {
    let d0 = dev_arc(MemDevice::new(PSIZE));
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(PSIZE));
    let a1 = dev_arc(MemDevice::new(PSIZE));
    let a2 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create_raidz(
        "tank",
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

    // A dataset before the add (the pre-add MOS tree + its ZAP entries).
    spa.create_dataset("pre", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // Add the mirror top (top 1).
    spa.vdev_add(
        vec![
            ("add0".to_string(), VdevKind::Disk, a0.clone(), PSIZE),
            ("add1".to_string(), VdevKind::Disk, a1.clone(), PSIZE),
            ("add2".to_string(), VdevKind::Disk, a2.clone(), PSIZE),
        ],
        &FixedTime(T1),
    )
    .unwrap();

    // The post-add write: a dataset whose MOS records (the dataset objset's
    // dnode + the pool's ZAP entry) force new MOS meta-dnode blocks — the
    // exact block class the live pool failed to read back.
    spa.create_dataset("post", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // Invariant (a): every durable DVA the pool carries names top 0 (the
    // added top is config-only — no allocator group, so no alloc can name
    // it) and fits top 0's address space (a RAID-Z top's asize is its data
    // columns — wider than one leg); no two reservations overlap.
    let top0_asize = spa.vdevs[1].asize();
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let mut regions: Vec<(u64, u64)> = Vec::new();
    let mut walk = |os: &Objset| {
        for objid in os.object_ids() {
            let Some(dn) = os.dnode(objid) else {
                continue;
            };
            for (_level, _blkid, bp) in dn.bptree().iter() {
                if bp.is_hole() || bp.is_embedded() {
                    continue;
                }
                for (i, dva) in bp.blk_dva.iter().enumerate() {
                    if dva.is_empty() {
                        continue;
                    }
                    assert_eq!(
                        dva.vdev, 0,
                        "obj {objid} copy {i}: a DVA names the added top (vdev {:#x})",
                        dva.vdev
                    );
                    assert!(
                        dva.offset + dva.asize <= top0_asize,
                        "obj {objid} copy {i}: DVA [{:#x}, {:#x}) escapes top 0's address space ({:#x})",
                        dva.offset,
                        dva.offset + dva.asize,
                        top0_asize
                    );
                    regions.push((dva.offset, dva.asize));
                }
            }
        }
    };
    let mos = Objset::open(
        spa.dsl().sb().clone(),
        spa.dsl().arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl().exec(),
    )
    .unwrap();
    walk(&mos);
    for name in ["pre", "post"] {
        let dsobj = spa
            .dsl()
            .dataset_by_name(&format!("tank/{name}"))
            .expect("the dataset")
            .dsobj;
        walk(&spa.dsl().open_objset_for_scan(dsobj, txg).unwrap());
    }
    assert!(!regions.is_empty(), "durable blocks were allocated");
    regions.sort();
    let mut prev_end = 0u64;
    for &(off, asize) in &regions {
        assert!(
            off >= prev_end,
            "top 0 double-allocation: [{off:#x}, {off:#x} + {asize:#x}) overlaps the reservation ending at {prev_end:#x}"
        );
        prev_end = off + asize;
    }

    // Invariant (b): the post-add MOS blocks must **read back** after
    // export → re-import — the MOS tree (the dataset-list + both dataset
    // records) is the first thing `ofs fs ls` touches on the imported pool.
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("rleg0".to_string(), d0, PSIZE),
            ("rleg1".to_string(), d1, PSIZE),
            ("rleg2".to_string(), d2, PSIZE),
            ("add0".to_string(), a0, PSIZE),
            ("add1".to_string(), a1, PSIZE),
            ("add2".to_string(), a2, PSIZE),
        ],
        entropy(),
    )
    .expect("the post-add writes must survive re-import (the live gate)");

    // The dataset list (the MOS ZAP / meta-dnode tree the live pool could
    // not read back) resolves both datasets, and each dataset's objset
    // opens (its meta-dnode tree reads back through the RAID-Z executor).
    let pre = imported
        .dsl()
        .dataset_by_name("tank/pre")
        .expect("pre-add dataset");
    let post = imported
        .dsl()
        .dataset_by_name("tank/post")
        .expect("post-add dataset");
    assert_ne!(pre.dsobj, post.dsobj, "two distinct datasets");
    let itxg = Txg::from_u64(imported.txg.lock().current_txg());
    for (label, dsobj) in [("pre", pre.dsobj), ("post", post.dsobj)] {
        let os = imported
            .dsl()
            .open_objset_for_scan(dsobj, itxg)
            .unwrap_or_else(|e| panic!("dataset {label} objset must open (read-back): {e}"));
        let mut real_blocks = 0usize;
        for objid in os.object_ids() {
            if let Some(dn) = os.dnode(objid) {
                for (_level, _blkid, bp) in dn.bptree().iter() {
                    if !bp.is_hole() && !bp.is_embedded() {
                        real_blocks += 1;
                    }
                }
            }
        }
        assert!(
            real_blocks > 0,
            "dataset {label} objset: no real blocks read back"
        );
    }
}

#[test]
pub(super) fn vdev_add_single_and_mirror_updates_config_identity() {
    // A single-disk pool with data (a dataset + a sync).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let dev3 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    let used_before = spa.used_space();
    let data_region_before = spa.data_region_size;
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after create");

    // ── Add a single-disk top ──────────────────────────────────────
    spa.vdev_add(
        vec![("add1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
        &FixedTime(T1),
    )
    .unwrap();
    assert_eq!(spa.vdevs.len(), 3, "root + original disk + new disk");
    assert_eq!(
        spa.vdevs[0].children.len(),
        2,
        "two tops after the single add"
    );
    assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
    assert_eq!(
        spa.vdevs[2].top,
        Some(NonZeroU64::try_from(3).unwrap()),
        "the new disk is its own top"
    );
    assert_eq!(
        spa.vdevs[2].parent,
        Some(NonZeroU64::try_from(1).unwrap()),
        "child of the root"
    );

    // ── Add a mirror top ───────────────────────────────────────────
    spa.vdev_add(
        vec![
            ("add2".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            ("add3".to_string(), VdevKind::Disk, dev3.clone(), PSIZE),
        ],
        &FixedTime(T1),
    )
    .unwrap();
    assert_eq!(
        spa.vdevs.len(),
        6,
        "root + 2 disk tops + mirror + 2 mirror legs"
    );
    assert!(matches!(spa.vdevs[3].kind, VdevKind::Mirror));
    assert_eq!(spa.vdevs[3].children.len(), 2, "the mirror has 2 legs");
    assert_eq!(spa.vdevs[0].children.len(), 3, "three tops after both adds");

    // ── The guid_sum formula (the parity trap), pinned on the real tree:
    //    root = root.guid + Σ tops; each top = its guid + Σ children.
    assert_eq!(
        spa.vdevs[0].guid_sum,
        spa.vdevs[0]
            .guid
            .wrapping_add(spa.vdevs[1].guid_sum)
            .wrapping_add(spa.vdevs[2].guid_sum)
            .wrapping_add(spa.vdevs[3].guid_sum),
        "root guid_sum = root.guid + the three tops' sums"
    );
    assert_eq!(
        spa.vdevs[3].guid_sum,
        spa.vdevs[3]
            .guid
            .wrapping_add(spa.vdevs[4].guid_sum)
            .wrapping_add(spa.vdevs[5].guid_sum),
        "mirror guid_sum = mirror.guid + its two legs' sums"
    );

    // ── status() shows the three tops ──────────────────────────────
    let status = spa.status();
    let tree = status.get_nvlist("vdev_tree").expect("vdev_tree");
    assert_eq!(
        tree.get_string("type"),
        Some("root"),
        "multi-top config: the tree is the root"
    );
    let tops = tree.get_nvlist_array("children").expect("tops");
    assert_eq!(tops.len(), 3, "status shows three tops");
    assert!(tops.iter().any(|t| t.get_string("type") == Some("disk")));
    assert!(tops.iter().any(|t| t.get_string("type") == Some("mirror")));

    // ── The on-disk config (a C reader's view): each leg's label
    //    describes **its own top only** (C `spa_config_generate` with
    //    `vd != rvd`) — no `root` wrapper (that shape made C's import
    //    collapse the legs and abort in `vdev_alloc`). `dev0` belongs to
    //    the first top (the plain disk), so its label carries that
    //    single-disk subtree.
    let cfg = vdev_label_read_best_config(dev0.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let tree = cfg.get_nvlist("vdev_tree").expect("vdev_tree");
    assert_eq!(
        tree.get_string("type"),
        Some("disk"),
        "per-top label: dev0's own top's subtree, no root wrapper"
    );
    assert_eq!(
        cfg.get_u64("top_guid"),
        Some(spa.vdevs[1].guid),
        "top_guid = dev0's top (the first disk) guid"
    );
    assert_eq!(cfg.get_u64("vdev_children"), Some(3), "all tops counted");

    // The added mirror's legs carry the mirror top's subtree.
    let cfg = vdev_label_read_best_config(dev2.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let tree = cfg.get_nvlist("vdev_tree").expect("vdev_tree");
    assert_eq!(
        tree.get_string("type"),
        Some("mirror"),
        "per-top label: the mirror top's subtree"
    );
    assert_eq!(
        tree.get_nvlist_array("children").map(|c| c.len()),
        Some(2),
        "the mirror subtree has its two legs"
    );
    assert_eq!(
        cfg.get_u64("top_guid"),
        Some(spa.vdevs[3].guid),
        "top_guid = the mirror top's guid (distinct from the disk top)"
    );
    assert_eq!(
        tree.get_u64("id"),
        Some(2),
        "the top's id = its slot among the pool's tops"
    );

    // ── The existing data is untouched (the I/O path is unchanged) ──
    // C parity: rewriting an old config block is **free the old reservation
    // + allocate a fresh one at the new LZ4-stored size** (C
    // `dbuf_write_done` → `dsl_dataset_block_kill` +
    // `dsl_dataset_block_born`; in-place rewrites apply only to same-txg
    // convergence), so the used space *grows* when the nvlist grows —
    // `zpool list -o allocated` grows after `zpool add` (empirically
    // verified on the dev box: +22K / +20K for the C add; the OX delta is
    // smaller, +1536 = 3 ditto replicas × one 512-byte unit growth, because
    // `vdev_add` is config-only with `noalloc = true`). Invariance was
    // never C behavior — this is the session-4 correction of the handoff's
    // "fixed block size" hypothesis.
    assert!(
        spa.used_space() > used_before,
        "used space grew: the config nvlist carries the new tops, and the config-block rewrite re-reserves at the new stored size"
    );
    assert_eq!(
        spa.data_region_size, data_region_before,
        "the address space is unchanged"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: the identity carries the new tops ──────
    // The used space at export time (post-adds), not `used_before`: the
    // adds legitimately grew it (see above), and the export commits the
    // space map, so the re-import must carry exactly this value.
    let used_after_adds = spa.used_space();
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("add1".to_string(), dev1, PSIZE),
            ("add2".to_string(), dev2, PSIZE),
            ("add3".to_string(), dev3, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        3,
        "three tops after re-import"
    );
    assert_eq!(
        imported.used_space(),
        used_after_adds,
        "used space survives re-import (the space map is durable)"
    );
    assert!(imported.dsl().dataset_by_name("tank/data").is_some());
}

/// K7-4 `opool add raidz`: adding a **RAID-Z** top (not a mirror) — the added
/// top is a `raidz` composite carrying the requested `nparity`, appears in the
/// config / status with its parity, its legs carry that top's subtree, and it
/// survives export → re-import as a RAID-Z top (not a mirror). This is the
/// `add_same_layout_vdev` op on a raidz cell: previously `opool add raidz`
/// silently built a mirror top instead.
#[test]
pub(super) fn vdev_add_raidz_updates_config_identity() {
    // A single-disk pool with data (a dataset + a sync).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(PSIZE));
    let a1 = dev_arc(MemDevice::new(PSIZE));
    let a2 = dev_arc(MemDevice::new(PSIZE));
    let a3 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after create");

    // ── Add a RAID-Z2 top (parity 2 over 4 legs) ────────────────────
    spa.vdev_add_raidz(
        vec![
            ("add0".to_string(), VdevKind::Disk, a0.clone(), PSIZE),
            ("add1".to_string(), VdevKind::Disk, a1.clone(), PSIZE),
            ("add2".to_string(), VdevKind::Disk, a2.clone(), PSIZE),
            ("add3".to_string(), VdevKind::Disk, a3.clone(), PSIZE),
        ],
        2,
        &FixedTime(T1),
    )
    .unwrap();

    // The added top is a RAID-Z composite (index 2: root=0, disk=1, raidz=2),
    // not a mirror, carrying the requested parity.
    assert_eq!(spa.vdevs.len(), 7, "root + disk + raidz + 4 legs");
    assert!(
        matches!(spa.vdevs[2].kind, VdevKind::Raidz),
        "the added top is a RAID-Z (not a mirror)"
    );
    assert_eq!(spa.vdevs[2].nparity, 2, "the added top carries parity 2");
    assert_eq!(spa.vdevs[2].children.len(), 4, "the raidz top has 4 legs");
    assert_eq!(
        spa.vdevs[2].top,
        Some(NonZeroU64::try_from(3).unwrap()),
        "the raidz top is its own top"
    );
    assert_eq!(
        spa.vdevs[2].parent,
        Some(NonZeroU64::try_from(1).unwrap()),
        "child of the root"
    );
    assert_eq!(
        spa.vdevs[0].children.len(),
        2,
        "two tops after the raidz add"
    );

    // ── status() shows the raidz top with its parity ────────────────
    let status = spa.status();
    let tree = status.get_nvlist("vdev_tree").expect("vdev_tree");
    let tops = tree.get_nvlist_array("children").expect("tops");
    assert_eq!(tops.len(), 2, "status shows two tops");
    let raidz_top = tops
        .iter()
        .find(|t| t.get_string("type") == Some("raidz"))
        .expect("a raidz top");
    assert_eq!(
        raidz_top.get_u64("nparity"),
        Some(2),
        "the status raidz top carries parity 2"
    );
    assert_eq!(
        raidz_top.get_nvlist_array("children").map(|c| c.len()),
        Some(4),
        "the raidz top has 4 legs in the status"
    );

    // ── The on-disk label of an added leg carries the raidz subtree ──
    let cfg = vdev_label_read_best_config(a0.as_ref(), PSIZE)
        .unwrap()
        .unwrap();
    let ltree = cfg.get_nvlist("vdev_tree").expect("vdev_tree");
    assert_eq!(
        ltree.get_string("type"),
        Some("raidz"),
        "the leg's label describes its raidz top"
    );
    assert_eq!(
        ltree.get_u64("nparity"),
        Some(2),
        "the label carries parity 2"
    );
    assert_eq!(
        cfg.get_u64("top_guid"),
        Some(spa.vdevs[2].guid),
        "top_guid = the raidz top's guid (distinct from the disk top)"
    );

    // ── Export → re-import: the added top re-imports as a RAID-Z ────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("add0".to_string(), a0, PSIZE),
            ("add1".to_string(), a1, PSIZE),
            ("add2".to_string(), a2, PSIZE),
            ("add3".to_string(), a3, PSIZE),
        ],
        entropy(),
    )
    .expect("a pool with an added raidz top must re-import (C accepts the same pool)");
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "two tops after re-import"
    );
    assert!(
        matches!(imported.vdevs[2].kind, VdevKind::Raidz),
        "re-import: the added top is a RAID-Z (not a mirror)"
    );
    assert_eq!(
        imported.vdevs[2].nparity, 2,
        "re-import: parity 2 preserved"
    );
    assert!(imported.dsl().dataset_by_name("tank/data").is_some());
}

/// G-3 `opool add draidN`: adding a **DRAID** top (not a mirror) — the added
/// top is a `draid` composite carrying the requested geometry (`ndata` /
/// `nparity` / `nspares` / `ngroups`), appears in the config / status with
/// those keys, its legs carry that top's subtree, and it survives export →
/// re-import as a DRAID top with the geometry preserved. This is the
/// `add_same_layout_vdev` op on a draid cell: previously `opool add` had no
/// draid surface (the parity suite's documented VDEV-3 omission).
#[test]
pub(super) fn vdev_add_draid_updates_config_identity() {
    // DRAID legs need ≥ 64 MiB (C `vdev_draid_open`'s minimum — the same
    // the draid create tests use).
    const DRAID_PSIZE: u64 = 64 * 1024 * 1024;
    // A single-disk pool with data (a dataset + a sync).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let a1 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let a2 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let a3 = dev_arc(MemDevice::new(DRAID_PSIZE));
    let a4 = dev_arc(MemDevice::new(DRAID_PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after create");

    // ── Add a DRAID1 top (parity 1, 4 data over 5 legs) ─────────────
    spa.vdev_add_draid(
        vec![
            ("add0".to_string(), VdevKind::Disk, a0.clone(), DRAID_PSIZE),
            ("add1".to_string(), VdevKind::Disk, a1.clone(), DRAID_PSIZE),
            ("add2".to_string(), VdevKind::Disk, a2.clone(), DRAID_PSIZE),
            ("add3".to_string(), VdevKind::Disk, a3.clone(), DRAID_PSIZE),
            ("add4".to_string(), VdevKind::Disk, a4.clone(), DRAID_PSIZE),
        ],
        4,
        1,
        0,
        1,
        &FixedTime(T1),
    )
    .unwrap();

    // The added top is a DRAID composite (index 2: root=0, disk=1, draid=2),
    // not a mirror, carrying the requested geometry.
    assert_eq!(spa.vdevs.len(), 8, "root + disk + draid + 5 legs");
    assert!(
        matches!(spa.vdevs[2].kind, VdevKind::Draid),
        "the added top is a DRAID (not a mirror)"
    );
    assert_eq!(spa.vdevs[2].ndata, 4, "the added top carries ndata 4");
    assert_eq!(spa.vdevs[2].nparity, 1, "the added top carries parity 1");
    assert_eq!(spa.vdevs[2].nspares, 0, "the added top carries 0 spares");
    assert_eq!(spa.vdevs[2].ngroups, 1, "the added top carries 1 group");
    assert_eq!(spa.vdevs[2].children.len(), 5, "the draid top has 5 legs");
    assert_eq!(
        spa.vdevs[2].top,
        Some(NonZeroU64::try_from(3).unwrap()),
        "the draid top is its own top"
    );
    assert_eq!(
        spa.vdevs[2].parent,
        Some(NonZeroU64::try_from(1).unwrap()),
        "child of the root"
    );
    assert_eq!(
        spa.vdevs[0].children.len(),
        2,
        "two tops after the draid add"
    );

    // ── status() shows the draid top with its geometry ───────────────
    let status = spa.status();
    let tree = status.get_nvlist("vdev_tree").expect("vdev_tree");
    let tops = tree.get_nvlist_array("children").expect("tops");
    assert_eq!(tops.len(), 2, "status shows two tops");
    let draid_top = tops
        .iter()
        .find(|t| t.get_string("type") == Some("draid"))
        .expect("a draid top");
    assert_eq!(
        draid_top.get_u64("nparity"),
        Some(1),
        "the status draid top carries parity 1"
    );
    assert_eq!(
        draid_top.get_u64("draid_ndata"),
        Some(4),
        "the status draid top carries ndata 4"
    );
    assert_eq!(
        draid_top.get_nvlist_array("children").map(|c| c.len()),
        Some(5),
        "the draid top has 5 legs in the status"
    );

    // ── The on-disk label of an added leg carries the draid subtree ──
    let cfg = vdev_label_read_best_config(a0.as_ref(), DRAID_PSIZE)
        .unwrap()
        .unwrap();
    let ltree = cfg.get_nvlist("vdev_tree").expect("vdev_tree");
    assert_eq!(
        ltree.get_string("type"),
        Some("draid"),
        "the leg's label describes its draid top"
    );
    assert_eq!(
        ltree.get_u64("nparity"),
        Some(1),
        "the label carries parity 1"
    );
    assert_eq!(
        cfg.get_u64("top_guid"),
        Some(spa.vdevs[2].guid),
        "top_guid = the draid top's guid (distinct from the disk top)"
    );

    // ── Export → re-import: the added top re-imports as a DRAID ─────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("add0".to_string(), a0, DRAID_PSIZE),
            ("add1".to_string(), a1, DRAID_PSIZE),
            ("add2".to_string(), a2, DRAID_PSIZE),
            ("add3".to_string(), a3, DRAID_PSIZE),
            ("add4".to_string(), a4, DRAID_PSIZE),
        ],
        entropy(),
    )
    .expect("a pool with an added draid top must re-import (C accepts the same pool)");
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "two tops after re-import"
    );
    assert!(
        matches!(imported.vdevs[2].kind, VdevKind::Draid),
        "re-import: the added top is a DRAID (not a mirror)"
    );
    assert_eq!(imported.vdevs[2].ndata, 4, "re-import: ndata 4 preserved");
    assert_eq!(
        imported.vdevs[2].nparity, 1,
        "re-import: parity 1 preserved"
    );
    assert_eq!(
        imported.vdevs[2].ngroups, 1,
        "re-import: ngroups 1 preserved"
    );
    assert!(imported.dsl().dataset_by_name("tank/data").is_some());
}

/// `vdev_add_draid` validates the DRAID geometry (C `vdev_draid_init`'s
/// gates + the `build_config` divisibility check): `ndata == 0` and a child
/// count with no fixed map are both refused.
#[test]
pub(super) fn vdev_add_draid_rejects_bad_geometry() {
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(PSIZE));
    let a1 = dev_arc(MemDevice::new(PSIZE));
    let a2 = dev_arc(MemDevice::new(PSIZE));
    let a3 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0, PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let mk = || {
        vec![
            ("add0".to_string(), VdevKind::Disk, a0.clone(), PSIZE),
            ("add1".to_string(), VdevKind::Disk, a1.clone(), PSIZE),
            ("add2".to_string(), VdevKind::Disk, a2.clone(), PSIZE),
            ("add3".to_string(), VdevKind::Disk, a3.clone(), PSIZE),
        ]
    };
    // `ndata == 0` is the "not a valid draid" sentinel.
    assert_eq!(
        spa.vdev_add_draid(mk(), 0, 1, 0, 1, &FixedTime(T1)),
        Err(Error::InvalidArgument)
    );
    // `nparity == 0` fails C `vdev_draid_init`'s `nparity == 0` gate.
    assert_eq!(
        spa.vdev_add_draid(mk(), 2, 0, 0, 1, &FixedTime(T1)),
        Err(Error::InvalidArgument)
    );
}

/// `vdev_add_raidz` validates the RAID-Z geometry (C `vdev_raidz_open`'s
/// `EINVAL`): parity must be `1..=3` and the top needs at least
/// `nparity + 1` legs.
#[test]
pub(super) fn vdev_add_raidz_rejects_bad_geometry() {
    let base = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "t",
        vec![("b".to_string(), VdevKind::Disk, base, PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let mk = || {
        vec![(
            "x".to_string(),
            VdevKind::Disk,
            dev_arc(MemDevice::new(PSIZE)),
            PSIZE,
        )]
    };

    // Parity 1 needs ≥ 2 legs; a single leg is rejected.
    assert!(matches!(
        spa.vdev_add_raidz(mk(), 1, &FixedTime(T1)),
        Err(Error::InvalidArgument)
    ));

    // Parity 0 is not a RAID-Z (that is the mirror/single surface).
    assert!(matches!(
        spa.vdev_add_raidz(
            vec![
                (
                    "x0".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x1".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x2".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
            ],
            0,
            &FixedTime(T1)
        ),
        Err(Error::InvalidArgument)
    ));

    // Parity 2 needs ≥ 3 legs; 2 legs is rejected.
    assert!(matches!(
        spa.vdev_add_raidz(
            vec![
                (
                    "x0".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x1".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
            ],
            2,
            &FixedTime(T1)
        ),
        Err(Error::InvalidArgument)
    ));

    // Parity 4 exceeds `VDEV_RAIDZ_MAXPARITY` (3).
    assert!(matches!(
        spa.vdev_add_raidz(
            vec![
                (
                    "x0".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x1".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x2".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
                (
                    "x3".to_string(),
                    VdevKind::Disk,
                    dev_arc(MemDevice::new(PSIZE)),
                    PSIZE
                ),
            ],
            4,
            &FixedTime(T1)
        ),
        Err(Error::InvalidArgument)
    ));
}

#[test]
pub(super) fn vdev_add_refuses_in_use_and_duplicate() {
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // A device already in the pool is refused (C `vdev_add` EBUSY).
    let err = spa
        .vdev_add(
            vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
            &FixedTime(T1),
        )
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyExists));

    // A device passed twice in one add is refused (C EBUSY duplicate).
    let err = spa
        .vdev_add(
            vec![
                ("dup".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
                ("dup".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ],
            &FixedTime(T1),
        )
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyExists));
}

// -- K7-4 / C `zpool destroy` panic: the added top stays config-only ---

#[test]
pub(super) fn vdev_add_top_is_config_only_and_stays_out_of_the_allocator() {
    // The topology whose stale pool C's `zpool destroy` panicked on: a
    // two-leg mirror (top 0) plus an added two-leg mirror (top 1). The
    // stale allocator allocated MOS dnode-array blocks on top 1 and
    // double-allocated two of them there (`[0x600,0x1000)` ∩
    // `[0xa00,0xe00)` ≠ ∅); C freed both in `ms_defer` and its range tree
    // panicked. Option B (the current code): the added top gets **no**
    // allocator group at all. Pin the full invariant:
    //   (a) the space allocator models top 0 only;
    //   (b) no durable MOS / dataset DVA names top 1;
    //   (c) no two reservations on top 0 overlap.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let dev3 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![
            ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("tank1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "top 0 is a two-leg mirror"
    );
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top before the add");

    // Data before the add (MOS + dataset-objset allocations).
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // Add the second mirror top (top 1) — the config-only add.
    spa.vdev_add(
        vec![
            ("add0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            ("add1".to_string(), VdevKind::Disk, dev3.clone(), PSIZE),
        ],
        &FixedTime(T1),
    )
    .unwrap();
    assert_eq!(spa.vdevs[0].children.len(), 2, "two tops after the add");

    // Allocate after the add — the window in which the stale allocator
    // double-allocated on top 1 (its dnode-array blocks landed there).
    spa.create_dataset("more", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // (a) The C-model allocator models top 0 only: the group ids are the
    //     tops' 0-based child indices in the root, so top 1 would be vdev 1.
    let space = spa
        .dsl()
        .sb()
        .c_space
        .as_ref()
        .expect("a C-model pool carries the per-top allocator");
    assert_eq!(space.count(), 1, "exactly one allocatable top");
    assert!(space.get(0).is_some(), "top 0 is allocatable");
    assert!(
        space.get(1).is_none(),
        "top 1 (the added mirror) must have no allocator group (config-only)"
    );

    // (b) + (c) Walk every durable block pointer the pool carries (the MOS
    //     and both datasets' data objsets — what C reads first on import
    //     and on `zpool destroy`): no DVA names top 1, every region fits
    //     top 0's address space, and no two reservations overlap.
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let mut regions: Vec<(u64, u64)> = Vec::new();
    let mut walk = |os: &Objset| {
        for objid in os.object_ids() {
            let Some(dn) = os.dnode(objid) else {
                continue;
            };
            for (_level, _blkid, bp) in dn.bptree().iter() {
                if bp.is_hole() || bp.is_embedded() {
                    continue;
                }
                for (i, dva) in bp.blk_dva.iter().enumerate() {
                    if dva.is_empty() {
                        continue;
                    }
                    assert_eq!(
                        dva.vdev, 0,
                        "obj {objid} copy {i}: a DVA names top 1 (vdev {:#x}) — the config-only top must never be allocated",
                        dva.vdev
                    );
                    assert!(
                        dva.offset + dva.asize <= PSIZE,
                        "obj {objid} copy {i}: DVA [{:#x}, {:#x}) escapes top 0's address space",
                        dva.offset,
                        dva.offset + dva.asize
                    );
                    regions.push((dva.offset, dva.asize));
                }
            }
        }
    };
    let mos = Objset::open(
        spa.dsl().sb().clone(),
        spa.dsl().arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl().exec(),
    )
    .unwrap();
    walk(&mos);
    for name in ["data", "more"] {
        let dsobj = spa
            .dsl()
            .dataset_by_name(&format!("tank/{name}"))
            .expect("the dataset")
            .dsobj;
        walk(&spa.dsl().open_objset_for_scan(dsobj, txg).unwrap());
    }
    assert!(
        !regions.is_empty(),
        "at least one durable block was allocated"
    );
    regions.sort();
    let mut prev_end = 0u64;
    for &(off, asize) in &regions {
        assert!(
            off >= prev_end,
            "top 0 double-allocation: [{off:#x}, {off:#x} + {asize:#x}) overlaps the reservation ending at {prev_end:#x}"
        );
        prev_end = off + asize;
    }

    // The invariant must survive export → re-import (the stale pool's
    // double-allocation was durable — a re-import is how C saw it).
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("tank1".to_string(), dev1, PSIZE),
            ("add0".to_string(), dev2, PSIZE),
            ("add1".to_string(), dev3, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "two tops after re-import"
    );
    let space = imported
        .dsl()
        .sb()
        .c_space
        .as_ref()
        .expect("the re-imported pool carries the per-top allocator");
    assert_eq!(space.count(), 1, "still exactly one allocatable top");
    assert!(space.get(1).is_none(), "top 1 still has no allocator group");
}

// -- K7-5: vdev_attach (single→mirror + resilver) ---------------------

/// Drive the active RESILVER scan to completion (K7-2: one bounded slice
/// per `Spa::sync` — the `replacing` window is observable across syncs).
/// Returns the number of syncs run.
fn drive_resilver(spa: &mut Spa) -> usize {
    let mut syncs = 0usize;
    while spa.scan_status().is_some_and(|s| s.zs_state != 0) {
        spa.sync(&FixedTime(T2)).unwrap();
        syncs += 1;
    }
    syncs
}

#[test]
pub(super) fn vdev_attach_single_to_mirror_resilvers_the_new_leg() {
    // A single-disk pool with data (a dataset + a sync).
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    let used_before = spa.used_space();
    let data_region_before = spa.data_region_size;
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top before attach");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Disk),
        "a single-disk top"
    );

    // ── Attach a new leg: single → two-leg mirror + resilver ─────────
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // In progress (K7-2): the top is the `replacing(old, new)` node (a
    // mirror alias) with both legs, the RESILVER scan is active
    // (`zs_state` 4), and the fresh leg's DTL is seeded (fully
    // un-resilvered).
    assert_eq!(spa.vdevs.len(), 4, "root + replacing + source + fresh leg");
    assert_eq!(spa.vdevs[0].children.len(), 1, "still one top");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Replacing),
        "the top is a replacing node in progress"
    );
    assert_eq!(spa.vdevs[1].children.len(), 2, "replacing has two legs");
    assert!(
        matches!(spa.vdevs[2].kind, VdevKind::Disk),
        "source leg is a disk"
    );
    assert!(
        matches!(spa.vdevs[3].kind, VdevKind::Disk),
        "fresh leg is a disk"
    );
    assert_eq!(
        spa.scan_status().expect("the RESILVER is active").zs_state,
        4,
        "the scan is a resilver in progress"
    );
    assert!(
        !spa.vdevs[3].dtl.lock().is_empty(),
        "the fresh leg's DTL is seeded (nothing resilvered yet)"
    );

    // Drive the per-txg RESILVER to completion (one bounded slice per
    // sync); the `replacing` node settles to a mirror (both legs remain).
    drive_resilver(&mut spa);
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "the top is now a mirror"
    );

    // All four vdevs are open and healthy.
    assert_eq!(
        spa.vdevs[1].state(),
        crate::vdev::VdevState::Healthy,
        "mirror healthy"
    );
    assert_eq!(
        spa.vdevs[2].state(),
        crate::vdev::VdevState::Healthy,
        "source leg healthy"
    );
    assert_eq!(
        spa.vdevs[3].state(),
        crate::vdev::VdevState::Healthy,
        "fresh leg healthy"
    );

    // The resilver completed: the fresh leg's DTL is empty (fully synced).
    assert!(
        spa.vdevs[3].dtl.lock().is_empty(),
        "the fresh leg is fully resilvered"
    );

    // The fresh leg's MOS is byte-identical to the source's (every real
    // block copied from the good leg — the K7-5 acceptance surface).
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let os = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .unwrap();
    let mut checked = 0usize;
    for objid in os.object_ids() {
        let Some(dn) = os.dnode(objid) else {
            continue;
        };
        let tree = dn.bptree();
        for (_level, _blkid, bp) in tree.iter() {
            if bp.is_hole() || bp.is_embedded() {
                continue;
            }
            let offset = bp.blk_dva[0].offset;
            let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
            let src = mem0.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            let fresh = mem1.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            assert_eq!(
                src, fresh,
                "MOS block at offset {offset} is byte-identical on both legs"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "at least one real MOS block was copied");

    // The pool's address space + data are unchanged (single→mirror keeps
    // the same contiguous space).
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert_eq!(
        spa.data_region_size, data_region_before,
        "the address space is unchanged"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: the identity carries the mirror ──────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("attach1".to_string(), dev1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        1,
        "one top after re-import"
    );
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Mirror),
        "the mirror survives re-import"
    );
    assert_eq!(
        imported.vdevs[1].children.len(),
        2,
        "two legs after re-import"
    );
    assert_eq!(
        imported.used_space(),
        used_before,
        "data intact after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

/// K7-2 per-txg RESILVER: the `replacing` window is observable across
/// syncs — one bounded slice per `Spa::sync` (the test's 12 MiB data
/// region spans more than one slice), and the node settles on the final
/// slice.
#[test]
pub(super) fn vdev_attach_resilver_slices_per_txg() {
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    // The RESILVER now rebuilds the pool's **allocated** space (the DTL — C
    // `vdev_resilver`'s dirty-txg-list over the allocated blocks, not the whole
    // device). To make the per-txg slice window span more than one sync, the
    // allocated space must span more than one `RESILVER_QUANTUM` (4 MiB): a
    // single empty dataset's metadata (~20 KB) is far below one quantum, so
    // allocate enough datasets (~20 KB each → well past two quanta) that the
    // DTL exceeds the quantum. (C: a `zpool attach` on a sparse pool whose
    // data fits in one quantum still settles in one sync — this test pins the
    // *multi-slice* path, so it uses a pool whose data spans quanta.)
    for i in 0..300 {
        spa.create_dataset(&format!("data{i}"), &FixedTime(T1)).unwrap();
    }
    spa.sync(&FixedTime(T1)).unwrap();

    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // One bounded slice per sync: after the first sync the `replacing` window
    // is still open (the copy is partial, the scan in progress).
    spa.sync(&FixedTime(T2)).unwrap();
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Replacing),
        "still in progress after one slice"
    );
    assert_eq!(
        spa.scan_status().expect("the RESILVER is active").zs_state,
        4,
        "the scan is still a resilver in progress"
    );
    assert!(
        !spa.vdevs[3].dtl.lock().is_empty(),
        "the fresh leg's DTL is not fully drained yet"
    );

    // Drive to completion: settled to a mirror, DTL empty, data intact.
    drive_resilver(&mut spa);
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "settled to a mirror"
    );
    assert!(
        spa.vdevs[3].dtl.lock().is_empty(),
        "the fresh leg is fully resilvered"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data0").is_some(),
        "the datasets survive"
    );
}

/// OpenZFS parity: `zpool attach` / `zpool replace` resilver the pool's
/// **allocated** space (the DTL — the dirty-txg-list over the allocated
/// blocks), *not* the whole device. A sparse pool whose data is a fraction
/// of the device therefore resilvers only that fraction (C `vdev_resilver`
///'s `dsl_scan_need_resilver` per-block DTL check; a fresh leg's DTL is
/// seeded to the pool's allocated set).
///
/// The acceptance surface: the RESILVER's `scn_to_examine` /
/// `scn_processed` equal the pool's allocated bytes (the DTL total), which
/// is a small fraction of the device — and the fresh leg's data region
/// outside the allocated runs is left untouched (zero, as a fresh leg).
#[test]
pub(super) fn vdev_attach_resilvers_only_the_allocated_dtl() {
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    // A modest amount of data — a small fraction of the 16 MiB device.
    for i in 0..64 {
        spa.create_dataset(&format!("data{i}"), &FixedTime(T1)).unwrap();
    }
    spa.sync(&FixedTime(T1)).unwrap();

    // The DTL (the allocated runs) is a fraction of the device.
    let runs = spa.dsl().allocated_runs().expect("a C-model pool has a space map");
    let dtl_total: u64 = runs.iter().map(|(_, s)| *s).sum();
    let data_region = spa.data_region_size;
    assert!(
        dtl_total > 0,
        "some data is allocated"
    );
    assert!(
        dtl_total < data_region,
        "the pool is sparse: the allocated space ({dtl_total}) is a fraction of the data region ({data_region})"
    );

    // Attach: the RESILVER must examine exactly the DTL total, not the whole
    // data region.
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();
    let st = spa.scan_status().expect("the RESILVER is active");
    assert_eq!(
        st.zs_bytes_to_scan, dtl_total,
        "the RESILVER's to-scan is the DTL total (the allocated space), not the whole device"
    );

    // Drive to completion: the scanned bytes = the DTL total.
    drive_resilver(&mut spa);
    let st = spa.scan_status().expect("the RESILVER reached a terminal state");
    assert_eq!(
        st.zs_bytes_scanned, dtl_total,
        "the RESILVER scanned exactly the allocated space (the DTL)"
    );
    assert!(
        st.zs_bytes_scanned < data_region,
        "a sparse pool's resilver is a fraction of the device (not a full-device copy)"
    );
}

/// OpenZFS parity (the **resume** path — the real CLI behavior): the RESILVER
/// context is in-memory, so a process exit (each `opool` command re-opens the
/// pool) drops it. On re-import the labels carry the `replacing` node;
/// `resume_resilver` re-drives the RESILVER (C `dsl_scan_restart_resilver`),
/// and it must resume with the pool's **allocated** space (the DTL — re-derived
/// from the imported space maps), *not* a full-region copy. A sparse pool
/// therefore resumes a fraction of the device.
#[test]
pub(super) fn vdev_attach_resilver_resume_uses_the_allocated_dtl() {
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    // A sparse pool: the data is a fraction of the device.
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    for i in 0..64 {
        spa.create_dataset(&format!("data{i}"), &FixedTime(T1)).unwrap();
    }
    spa.sync(&FixedTime(T1)).unwrap();
    let dtl_total = spa
        .dsl()
        .allocated_runs()
        .expect("a C-model pool has a space map")
        .iter()
        .map(|(_, s)| *s)
        .sum::<u64>();
    let data_region = spa.data_region_size;
    assert!(dtl_total > 0 && dtl_total < data_region, "a sparse pool");

    // Attach: the RESILVER is in progress (the `replacing` window is open).
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // Process exit: the in-memory scan context is lost with the drop.
    drop(spa);

    // Re-import (the CLI's next `opool` command re-opens the pool): the
    // labels carry the `replacing` node; resume re-drives the RESILVER.
    let mut imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("attach1".to_string(), dev1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    imported.resume_resilver(true, &FixedTime(T2)).unwrap();

    // The resumed RESILVER covers the DTL (the allocated space), not the whole
    // data region — the resume re-derives the DTL from the imported space
    // maps (C `dsl_scan_restart_resilver`'s dirty-txg-list over the allocated
    // blocks).
    let st = imported.scan_status().expect("the RESILVER resumed");
    assert_eq!(
        st.zs_bytes_to_scan, dtl_total,
        "the resumed RESILVER's to-scan is the DTL (the allocated space)"
    );
    assert!(
        st.zs_bytes_to_scan < data_region,
        "a sparse pool's resumed RESILVER is a fraction of the device"
    );
}

/// K7-2 / P1.48: a write that lands on the pool **during** the resilver
/// window reaches the fresh leg — the per-txg slices copy it over from
/// the source leg (and the settle's catch-up covers whatever the slices
/// missed), so the fresh leg is a full replica once the scan settles.
#[test]
pub(super) fn vdev_attach_write_during_resilver_reaches_the_fresh_leg() {
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // Attach: the RESILVER is now in progress (`replacing` window open).
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // A write landing during the window (a new dataset + sync): it lands
    // on the source leg (the frozen fan-out), and the remaining RESILVER
    // slices + the settle's catch-up copy it to the fresh leg.
    spa.create_dataset("late", &FixedTime(T2)).unwrap();
    spa.sync(&FixedTime(T2)).unwrap();

    drive_resilver(&mut spa);

    // The fresh leg's MOS is byte-identical to the source's, including
    // the blocks written during the window.
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let os = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .unwrap();
    let mut checked = 0usize;
    for objid in os.object_ids() {
        let Some(dn) = os.dnode(objid) else {
            continue;
        };
        let tree = dn.bptree();
        for (_level, _blkid, bp) in tree.iter() {
            if bp.is_hole() || bp.is_embedded() {
                continue;
            }
            let offset = bp.blk_dva[0].offset;
            let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
            let src = mem0.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            let fresh = mem1.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            assert_eq!(
                src, fresh,
                "MOS block at offset {offset} is byte-identical on both legs"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "at least one real MOS block was copied");
    assert!(
        spa.dsl().dataset_by_name("tank/late").is_some(),
        "the dataset created during the window survives"
    );
}

/// K8a regression pin (the ox2z `lc_single_ox` cell): after
/// `vdev_attach`, the MOS `DMU_POOL_CONFIG` object — C `zpool import`'s
/// **trusted** vdev tree (`spa_ld_trusted_config` → `spa_ld_verify_mos`)
/// — must describe the **post-attach** mirror tree: its `vdev_tree`'s
/// bottom-up guid sum (the `vdev_guid_sum` C recomputes) must equal the
/// labels' `ub_guid_sum`. Leaving the pre-attach single-disk tree in
/// place is exactly the `BAD_GUID_SUM` → `ENXIO` ("one or more devices
/// is currently unavailable") C refused the pool with.
#[test]
pub(super) fn vdev_attach_rewrites_the_mos_config_object() {
    use crate::zap::{Zap, ZapIo};

    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = dev_arc(MemDevice::new(PSIZE));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let pre_attach_sum = spa.vdevs[0].guid_sum; // pool guid + the source leg

    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // The RESILVER settles (one bounded slice per sync) before the
    // trusted-tree check: the MOS config must describe the **settled**
    // mirror tree (the in-progress `replacing` tree would import as a
    // mirror alias, but the post-attach shape is the one pinned here).
    drive_resilver(&mut spa);

    // Read the `DMU_POOL_CONFIG` object back exactly as C does: the pool
    // dir (MOS obj 1, the `config` key) resolves the object, its 8-byte
    // `nvsize` bonus names the packed size, block 0 is the XDR-packed
    // nvlist.
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let config_obj = {
        let io = ZapIo::new(txg, spa.dsl.arc(), spa.dsl.exec());
        let mut dir = Zap::open(spa.dsl.sb().clone(), MOS_OBJSET_ID, 1, &io).expect("the pool dir");
        dir.lookup(b"config", &io).expect("the config key")
    };
    let mut mos = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .expect("the MOS");
    let bonus = mos
        .bonus(config_obj, spa.dsl.arc(), txg, spa.dsl.exec())
        .expect("the bonus");
    assert_eq!(bonus.len(), 8, "the 8-byte packed-size bonus");
    let nvsize = u64::from_le_bytes(bonus.try_into().expect("8 bytes")) as usize;
    let block0 = mos
        .read(config_obj, 0, txg, spa.dsl.arc(), spa.dsl.exec())
        .expect("block 0");
    let cfg = Nvlist::unpack_xdr(&block0[..nvsize]).expect("the XDR config unpacks");

    // The MOS flavor (`vd == rvd`): no pool-level `guid` / `top_guid`, the
    // sentinel stays present (the import gate couples it with the ZAP map).
    assert!(
        cfg.get_u64("guid").is_none(),
        "the MOS config carries no pool-level guid"
    );
    assert!(
        cfg.get_bool("com.delphix:has_per_vdev_zaps").unwrap(),
        "the per-vdev-zaps sentinel stays"
    );
    let tree = cfg.get_nvlist("vdev_tree").expect("the vdev_tree");
    assert_eq!(
        tree.get_string("type"),
        Some("root"),
        "the trusted tree starts at the root"
    );
    assert_eq!(
        tree.get_u64("guid"),
        Some(spa.guid),
        "the root vdev's guid is the pool guid"
    );

    // The post-attach topology: one top — a mirror with two disk legs —
    // with both legs' stored guids (the pre-attach shape was one top, one
    // disk leaf).
    let tops = tree
        .get("children")
        .and_then(|v| v.as_nvlist_array())
        .expect("the root's children");
    assert_eq!(tops.len(), 1, "one top in the trusted tree");
    let top = &tops[0];
    assert_eq!(
        top.get_string("type"),
        Some("mirror"),
        "the attach's mirror is the trusted top"
    );
    let legs = top
        .get("children")
        .and_then(|v| v.as_nvlist_array())
        .expect("the mirror's legs");
    assert_eq!(legs.len(), 2, "the mirror carries both legs");
    assert_eq!(
        legs[0].get_u64("guid"),
        Some(spa.vdevs[2].guid),
        "the source leg keeps its guid"
    );
    assert_eq!(
        legs[1].get_u64("guid"),
        Some(spa.vdevs[3].guid),
        "the fresh leg carries its guid"
    );

    // C's actual gate: the tree's guid sum (recomputed bottom-up, the
    // `vdev_guid_sum`) must equal the labels' `ub_guid_sum` — otherwise
    // `spa_ld_verify_mos` → `BAD_GUID_SUM` → `ENXIO`.
    fn tree_sum(nv: &Nvlist) -> u64 {
        let mut sum = nv.get_u64("guid").expect("every vdev carries a guid");
        if let Some(children) = nv.get("children").and_then(|v| v.as_nvlist_array()) {
            for c in children {
                sum = sum.wrapping_add(tree_sum(c));
            }
        }
        sum
    }
    assert_eq!(
        tree_sum(tree),
        spa.uberblock.as_ref().expect("an uberblock").ub_guid_sum,
        "the trusted tree's guid sum must match ub_guid_sum (C's BAD_GUID_SUM gate)"
    );
    assert_ne!(
        tree_sum(tree),
        pre_attach_sum,
        "the MOS tree must no longer be the pre-attach single-disk tree"
    );
}

#[test]
pub(super) fn vdev_detach_mirror_to_single() {
    // A single-disk pool with data, then a second leg attached.
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();
    // The attach's RESILVER settles (mirror top) before the detach — the
    // in-progress `replacing` window is not a detachable mirror.
    drive_resilver(&mut spa);

    let used_before = spa.used_space();
    let data_region_before = spa.data_region_size;
    assert_eq!(spa.vdevs.len(), 4, "mirror pool before detach");

    // ── Detach the fresh leg: mirror → single ────────────────────
    spa.vdev_detach("attach1", &FixedTime(T1)).unwrap();

    // The table is back to `[root, single-disk]` — the surviving leg
    // re-parents under the root and keeps its identity (the same vdev,
    // the pre-attach shape).
    assert_eq!(spa.vdevs.len(), 2, "root + single leg after detach");
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after detach");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Disk),
        "the top is a disk again"
    );
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("tank0"),
        "the surviving leg is the original"
    );
    assert_eq!(
        spa.vdevs[1].top,
        Some(NonZeroU64::try_from(2).unwrap()),
        "the survivor is its own top"
    );
    assert_eq!(
        spa.vdevs[1].state(),
        crate::vdev::VdevState::Healthy,
        "survivor healthy"
    );

    // The detached leg's labels are cleared (the device is freed) —
    // the surviving leg still carries the pool identity.
    assert!(
        vdev_label_read_best_config(dev1.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the detached leg's labels are cleared"
    );
    assert!(
        vdev_label_read_best_config(dev0.as_ref(), PSIZE)
            .unwrap()
            .is_some(),
        "the surviving leg's labels are intact"
    );

    // The address space + data are unchanged.
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert_eq!(
        spa.data_region_size, data_region_before,
        "the address space is unchanged"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: the identity carries the single leg ──
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    // The freed leg may still be passed (a registry that lagged):
    // the config names only the survivor, so the import must ignore
    // it (this exercises the guid-sum invariant on the new shape).
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("attach1".to_string(), dev1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs.len(), 2, "single leg after re-import");
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Disk),
        "re-imports as a single disk"
    );
    assert_eq!(
        imported.used_space(),
        used_before,
        "data intact after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_detach_wider_mirror_keeps_the_top() {
    // A three-leg mirror pool with data.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![
            ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ("leg2".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    let used_before = spa.used_space();
    assert_eq!(spa.vdevs.len(), 5, "root + mirror + three legs");

    // ── Detach the middle leg: the top stays a mirror ─────────────
    spa.vdev_detach("leg1", &FixedTime(T1)).unwrap();

    assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "still a mirror"
    );
    assert_eq!(
        spa.vdevs[1].children,
        vec![
            NonZeroU64::try_from(3).unwrap(),
            NonZeroU64::try_from(4).unwrap(),
        ],
        "the surviving legs, renumbered"
    );
    assert_eq!(
        spa.vdevs[2].path.as_deref(),
        Some("leg0"),
        "first survivor keeps its slot"
    );
    assert_eq!(
        spa.vdevs[3].path.as_deref(),
        Some("leg2"),
        "the last leg shifted up one slot"
    );

    // The detached leg's labels are cleared; data + space unchanged.
    assert!(
        vdev_label_read_best_config(dev1.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the detached leg's labels are cleared"
    );
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: the two-leg mirror survives ───────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("leg0".to_string(), dev0, PSIZE),
            ("leg2".to_string(), dev2, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs.len(), 4, "mirror + two legs after re-import");
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Mirror),
        "the mirror survives re-import"
    );
    assert_eq!(
        imported.vdevs[1].children.len(),
        2,
        "two legs after re-import"
    );
    assert_eq!(
        imported.used_space(),
        used_before,
        "data intact after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_detach_refuses_a_non_mirror_top_and_unknown_legs() {
    // A single-disk top: no leg to detach (C ENOTSUP) — regardless of
    // the path given.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.vdev_detach("tank0", &FixedTime(T1)),
        Err(Error::NotSupported)
    );
    assert_eq!(
        spa.vdev_detach("nope", &FixedTime(T1)),
        Err(Error::NotSupported)
    );

    // A mirror top: an unknown leg path is a target miss (C EINVAL).
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    spa.vdev_attach(
        ("attach1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();
    // The attach's RESILVER settles (mirror top) before the detach
    // target-miss check.
    drive_resilver(&mut spa);
    assert_eq!(
        spa.vdev_detach("nope", &FixedTime(T1)),
        Err(Error::InvalidArgument)
    );

    // Detaching either leg of a mirror is legal (a mirror replicates
    // both): removing the original leg succeeds, collapsing to the
    // fresh leg.
    spa.vdev_detach("tank0", &FixedTime(T1)).unwrap();
    assert_eq!(spa.vdevs.len(), 2, "collapsed to a single leg");
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("attach1"),
        "the fresh leg survives"
    );
}

#[test]
pub(super) fn vdev_remove_drops_the_added_top() {
    // A single-disk pool with data, then a new top added (K7-4).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    spa.vdev_add(
        vec![("added0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
        &FixedTime(T1),
    )
    .unwrap();

    let used_before = spa.used_space();
    assert_eq!(spa.vdevs[0].children.len(), 2, "two tops after add");

    // ── Remove the added top: the pool is back to one top ─────────
    let removed = spa.vdev_remove("added0", &FixedTime(T1)).unwrap();
    assert_eq!(
        removed,
        vec!["added0".to_string()],
        "the removed leaf is reported"
    );

    assert_eq!(spa.vdevs.len(), 2, "root + single top after remove");
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after remove");
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("tank0"),
        "the original top survives"
    );

    // The removed top's labels are cleared (the device is freed).
    assert!(
        vdev_label_read_best_config(dev1.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the removed top's labels are cleared"
    );

    // Data + address space unchanged (the added top held no space).
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: one top, data intact (the guid-sum
    //    invariant holds on the shrunken tree). ────────────────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    // The freed top may still be passed (a registry that lagged):
    // the config names only the survivor, so the import must ignore
    // it.
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("added0".to_string(), dev1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
    assert_eq!(
        imported.used_space(),
        used_before,
        "data intact after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_remove_renumbers_the_later_tops() {
    // A single-disk pool; add top A (single) then top B (a two-leg
    // mirror).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let deva = dev_arc(MemDevice::new(PSIZE));
    let devb0 = dev_arc(MemDevice::new(PSIZE));
    let devb1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    spa.vdev_add(
        vec![("topa".to_string(), VdevKind::Disk, deva.clone(), PSIZE)],
        &FixedTime(T1),
    )
    .unwrap();
    spa.vdev_add(
        vec![
            ("topb0".to_string(), VdevKind::Disk, devb0.clone(), PSIZE),
            ("topb1".to_string(), VdevKind::Disk, devb1.clone(), PSIZE),
        ],
        &FixedTime(T1),
    )
    .unwrap();

    // Table: [root(0), tank0(1), topA(2), mirror(3), topb0(4), topb1(5)].
    assert_eq!(spa.vdevs.len(), 6, "root + three tops (one a mirror)");
    assert_eq!(spa.vdevs[0].children.len(), 3, "three tops");

    // Remove the middle top (topA): top B's mirror + legs renumber.
    let removed = spa.vdev_remove("topa", &FixedTime(T1)).unwrap();
    assert_eq!(removed, vec!["topa".to_string()]);

    // Table: [root(0), tank0(1), mirror(2), topb0(3), topb1(4)].
    assert_eq!(spa.vdevs.len(), 5, "root + two tops + two legs");
    assert_eq!(
        spa.vdevs[0].children,
        vec![
            NonZeroU64::try_from(2).unwrap(),
            NonZeroU64::try_from(3).unwrap(),
        ],
        "the root's tops renumbered"
    );
    assert!(matches!(spa.vdevs[2].kind, VdevKind::Mirror));
    assert_eq!(
        spa.vdevs[2].children,
        vec![
            NonZeroU64::try_from(4).unwrap(),
            NonZeroU64::try_from(5).unwrap(),
        ],
        "the mirror's legs renumbered"
    );
    assert_eq!(
        spa.vdevs[2].top,
        Some(NonZeroU64::try_from(3).unwrap()),
        "the mirror is its own top (renumbered)"
    );
    assert_eq!(
        spa.vdevs[3].parent,
        Some(NonZeroU64::try_from(3).unwrap()),
        "the leg's parent renumbered"
    );
    assert_eq!(spa.vdevs[3].path.as_deref(), Some("topb0"));
    assert_eq!(spa.vdevs[4].path.as_deref(), Some("topb1"));

    // The removed top's labels are cleared; the data is untouched.
    assert!(
        vdev_label_read_best_config(deva.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the removed top's labels are cleared"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: two tops, the mirror intact ────────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("topb0".to_string(), devb0, PSIZE),
            ("topb1".to_string(), devb1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(
        imported.vdevs[0].children.len(),
        2,
        "two tops after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_remove_refuses_the_data_top_and_unknown_paths() {
    // A single-top pool: there is no removable top at all.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.vdev_remove("tank0", &FixedTime(T1)),
        Err(Error::NotSupported)
    );
    assert_eq!(
        spa.vdev_remove("nope", &FixedTime(T1)),
        Err(Error::NotSupported)
    );

    // Two tops: the first (data-holding) top is not removable either,
    // and an unknown path is a target miss (C EINVAL).
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    spa.vdev_add(
        vec![("added0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE)],
        &FixedTime(T1),
    )
    .unwrap();
    assert_eq!(
        spa.vdev_remove("tank0", &FixedTime(T1)),
        Err(Error::NotSupported)
    );
    assert_eq!(
        spa.vdev_remove("nope", &FixedTime(T1)),
        Err(Error::InvalidArgument)
    );

    // The added top itself is removable.
    assert!(spa.vdev_remove("added0", &FixedTime(T1)).is_ok());
    assert_eq!(spa.vdevs[0].children.len(), 1, "back to one top");
}

// -- K7-5: vdev replace (the verified attach + detach) ------------------

#[test]
pub(super) fn vdev_replace_single_disk_swaps_the_top() {
    // A single-disk pool with data.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let used_before = spa.used_space();

    // Replace the single disk with dev1: attach (single → mirror,
    // resilver) + detach the old leg (mirror → single), netting a
    // single-disk swap on the new device.
    spa.vdev_replace(
        "tank0",
        ("replace0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // In progress (K7-2): root → `replacing` → (old, new), the RESILVER
    // active.
    assert_eq!(spa.vdevs.len(), 4, "root + replacing + old + new leg");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Replacing),
        "the top is a replacing node in progress"
    );
    assert_eq!(
        spa.scan_status().expect("the RESILVER is active").zs_state,
        4,
        "the scan is a resilver in progress"
    );

    // Drive the per-txg RESILVER to completion: the old leg is freed,
    // the `replacing` node drops, the new leg takes the old leg's slot +
    // guid.
    drive_resilver(&mut spa);

    assert_eq!(spa.vdevs.len(), 2, "root + single top after replace");
    assert_eq!(spa.vdevs[0].children.len(), 1, "one top after replace");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Disk),
        "the top is a disk again"
    );
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("replace0"),
        "the new disk is the top"
    );
    assert_eq!(
        spa.vdevs[1].top,
        Some(NonZeroU64::try_from(2).unwrap()),
        "the new disk is its own top"
    );

    // The old disk's labels are cleared (freed); the new disk carries the
    // pool identity.
    assert!(
        vdev_label_read_best_config(dev0.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the old disk's labels are cleared"
    );
    assert!(
        vdev_label_read_best_config(dev1.as_ref(), PSIZE)
            .unwrap()
            .is_some(),
        "the new disk carries the pool identity"
    );

    // Data + address space unchanged (the new leg was resilvered from
    // the old one).
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: a single disk, the new one, data intact ──
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    // The freed old disk may still be passed (a lagging registry): the
    // config names only the new disk, so the import must ignore it.
    let imported = Spa::import(
        vec![
            ("replace0".to_string(), dev1, PSIZE),
            ("tank0".to_string(), dev0, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
    assert_eq!(
        imported.vdevs[1].path.as_deref(),
        Some("replace0"),
        "the new disk survives re-import"
    );
    assert_eq!(
        imported.used_space(),
        used_before,
        "data intact after re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_replace_spare_in_activates_a_registered_spare() {
    // A single-disk pool with data, plus a REGISTERED hot spare (15.30).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let spare = dev_arc(MemDevice::new(PSIZE));
    let ent = entropy();
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        ent.clone(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    spa.register_spare(
        ("spare0".to_string(), VdevKind::Spare, spare.clone(), PSIZE),
        &FixedTime(T1),
        &ent,
    )
    .unwrap();
    assert_eq!(
        spa.spares().len(),
        1,
        "one spare is registered (AVAIL)"
    );

    // Spare-in (C `spa_spare_activate`): the spare device carries the
    // SPARE label `register_spare` wrote — the pre-fix `vdev_replace`
    // "carries a pool label" check rejected it (`AlreadyExists` /
    // "device already exists in pool"). C's spare path of
    // `spa_vdev_attach` never runs that check; the registered-spare
    // exemption restores it.
    spa.vdev_replace(
        "tank0",
        ("spare0".to_string(), VdevKind::Disk, spare.clone(), PSIZE),
        &FixedTime(T1),
    )
    .expect("spare-in must not be refused as an in-use device");

    // In progress: the `replacing(old, spare)` window + RESILVER.
    assert!(
        spa.vdevs
            .iter()
            .any(|v| matches!(v.kind, VdevKind::Replacing)),
        "the top is a replacing node in progress"
    );

    drive_resilver(&mut spa);

    assert_eq!(spa.vdevs.len(), 2, "root + single top after spare-in");
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("spare0"),
        "the spare is now the top"
    );
    assert!(
        vdev_label_read_best_config(spare.as_ref(), PSIZE)
            .unwrap()
            .is_some(),
        "the spare carries the pool identity after settle"
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives spare-in"
    );
}

#[test]
pub(super) fn vdev_replace_top_preserves_the_pool_guid_sum() {
    // A single-disk pool with data.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // The pool identity: `ub_guid_sum` == `vdevs[0].guid_sum`.
    let old_leaf_guid = spa.vdevs[1].guid;
    let guid_sum_before = spa.vdevs[0].guid_sum;
    assert_ne!(old_leaf_guid, 0, "a leaf has a guid");

    // Replace the single disk: the new disk takes over the old disk's guid
    // (C `vdev.c:1482-1490`, the `orig_guid` mechanism), so the pool
    // identity is invariant across the replace (63 §2.4 acceptance).
    spa.vdev_replace(
        "tank0",
        ("replace0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // The RESILVER settles (the guid hand-over is part of the settle).
    drive_resilver(&mut spa);

    assert_eq!(
        spa.vdevs[0].guid_sum, guid_sum_before,
        "vdevs[0].guid_sum is invariant across the top-replace"
    );
    assert_eq!(
        spa.vdevs[1].guid, old_leaf_guid,
        "the new disk carries the old disk's guid"
    );
    assert_eq!(
        spa.vdevs[1].orig_guid, old_leaf_guid,
        "the replacement is recorded in orig_guid"
    );

    // Export → re-import: the label config carries the inherited guid (the
    // B→A import oracle's authority), so the identity survives.
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(vec![("replace0".to_string(), dev1, PSIZE)], entropy()).unwrap();
    assert_eq!(
        imported.vdevs[0].guid_sum, guid_sum_before,
        "the re-imported pool keeps the same identity"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_replace_mirror_leg_keeps_the_top() {
    // A two-leg mirror pool with data.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![
            ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let used_before = spa.used_space();

    assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs");
    assert!(matches!(spa.vdevs[1].kind, VdevKind::Mirror));

    // Replace leg0 with dev2: add dev2 to the mirror, resilver it from
    // leg0, free leg0, drop it — the mirror keeps two legs.
    spa.vdev_replace(
        "leg0",
        ("newleg".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
        &FixedTime(T1),
    )
    .unwrap();

    // In progress (K7-2): the mirror carries [survivor, replacing(old,
    // new)] — the `replacing` node takes the old leg's slot, the RESILVER
    // active.
    assert_eq!(
        spa.vdevs.len(),
        6,
        "root + mirror + survivor + replacing + old + new"
    );
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "still a mirror"
    );
    assert_eq!(
        spa.vdevs[1].children.len(),
        2,
        "the mirror carries the survivor + replacing"
    );
    assert!(
        matches!(spa.vdevs[3].kind, VdevKind::Replacing),
        "the replacing node is in the mirror"
    );
    assert_eq!(
        spa.scan_status().expect("the RESILVER is active").zs_state,
        4,
        "the scan is a resilver in progress"
    );

    // Drive the per-txg RESILVER to completion: the old leg is freed, the
    // `replacing` node drops, the new leg takes the old leg's slot.
    drive_resilver(&mut spa);

    assert_eq!(spa.vdevs.len(), 4, "root + mirror + two legs after replace");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Mirror),
        "still a mirror"
    );
    assert_eq!(spa.vdevs[1].children.len(), 2, "two legs after replace");

    // The new leg is present, the old leg is gone, the other leg survives.
    let paths: Vec<_> = spa.vdevs[1]
        .children
        .iter()
        .map(|id| spa.vdevs[id.get() as usize - 1].path.clone().unwrap())
        .collect();
    assert!(
        paths.iter().any(|p| p == "newleg"),
        "the new leg is present: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p == "leg0"),
        "the old leg is gone: {paths:?}"
    );
    assert!(
        paths.iter().any(|p| p == "leg1"),
        "the other leg survives: {paths:?}"
    );

    // The old leg's labels are cleared (freed); the new leg carries the
    // pool identity; data + space unchanged.
    assert!(
        vdev_label_read_best_config(dev0.as_ref(), PSIZE)
            .unwrap()
            .is_none(),
        "the old leg's labels are cleared"
    );
    assert!(
        vdev_label_read_best_config(dev2.as_ref(), PSIZE)
            .unwrap()
            .is_some(),
        "the new leg carries the pool identity"
    );
    // The replace's MOS config rewrite re-packs the C-MOS dnode array, and
    // its LZ4 stored size can shift (`assemble_mos_root`'s re-alloc branch —
    // free the old reservation, alloc a new one at a fresh offset), so the
    // allocator's used space may move by a bounded amount (a dnode-array
    // block) rather than stay exact. C's own config rewrite has the same
    // effect. Assert a bounded delta, not strict equality (the data itself
    // is unchanged — the re-import below checks it).
    let used_after = spa.used_space();
    assert!(
        (used_before..=used_before + (1 << 16)).contains(&used_after),
        "used space within the bounded re-alloc delta (was {}, now {})",
        used_before,
        used_after
    );
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Export → re-import: a two-leg mirror, the new leg in place of
    //    the old, data intact. ────────────────────────────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let imported = Spa::import(
        vec![
            ("leg1".to_string(), dev1, PSIZE),
            ("newleg".to_string(), dev2, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert_eq!(imported.vdevs.len(), 4, "mirror + two legs after re-import");
    assert!(matches!(imported.vdevs[1].kind, VdevKind::Mirror));
    assert_eq!(
        imported.vdevs[1].children.len(),
        2,
        "two legs after re-import"
    );
    // The re-import recovers the post-replace allocator state (the bounded
    // re-alloc delta carries over from the pool above).
    assert!(
        (used_before..=used_before + (1 << 16)).contains(&imported.used_space()),
        "data intact after re-import (used space within the bounded re-alloc delta, now {})",
        imported.used_space()
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_replace_refuses_unknown_and_in_use() {
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // An unknown old path is a target miss (C EINVAL).
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    assert_eq!(
        spa.vdev_replace(
            "nope",
            ("x".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            &FixedTime(T1),
        ),
        Err(Error::InvalidArgument),
        "an unknown old path is a target miss (C EINVAL)"
    );

    // Reusing the pool's own device as the "new" one is refused (C EBUSY
    // duplicate).
    assert_eq!(
        spa.vdev_replace(
            "tank0",
            ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            &FixedTime(T1),
        ),
        Err(Error::AlreadyExists),
        "the new device is already in the pool (C EBUSY)"
    );

    // A new device that already carries a pool label is refused (C EBUSY
    // in-use).
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    Spa::create(
        "other",
        vec![("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.vdev_replace(
            "tank0",
            ("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            &FixedTime(T1),
        ),
        Err(Error::AlreadyExists),
        "the new device already carries a pool label (C EBUSY)"
    );
}

#[test]
pub(super) fn vdev_split_makes_two_independent_pools() {
    // A two-leg mirror pool with data.
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![
            ("leg0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("leg1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let used_before = spa.used_space();
    let guid_before = spa.guid; // the original pool's guid (a random draw — Component 4)

    // Split the mirror into two pools: "tank" keeps leg0; "tank2" gets
    // leg1 (a fresh guid derived from its name, as `create` does).
    let leg = spa.vdev_split("tank2", &FixedTime(T1)).unwrap();
    assert_eq!(
        leg.as_str(),
        "leg1",
        "the second leg (config order) goes to the new pool"
    );

    // The original pool is now a single disk (leg0), identity kept.
    assert_eq!(spa.vdevs.len(), 2, "root + single top after split");
    assert!(
        matches!(spa.vdevs[1].kind, VdevKind::Disk),
        "the top is a disk again"
    );
    assert_eq!(
        spa.vdevs[1].path.as_deref(),
        Some("leg0"),
        "leg0 is the survivor"
    );
    assert_eq!(spa.name, "tank");
    assert_eq!(spa.guid, guid_before, "the original guid is unchanged");

    // The split leg's labels now carry the NEW pool's identity: the new
    // name, the new guid, and a single-disk tree.
    let new_config = vdev_label_read_best_config(dev1.as_ref(), PSIZE)
        .unwrap()
        .expect("leg1 carries a config");
    assert_eq!(new_config.get_string("name"), Some("tank2"));
    assert_eq!(
        new_config.get_u64("pool_guid"),
        Some(guid_from_seed("tank2", 0))
    );

    // The pool's data is unchanged (the leg was a full replica).
    assert_eq!(spa.used_space(), used_before, "used space unchanged");
    assert!(
        spa.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives"
    );

    // ── Re-import: both pools independently, data intact ─────────
    spa.export(false, &FixedTime(T0)).unwrap();
    let imported = Spa::import(vec![("leg0".to_string(), dev0, PSIZE)], entropy()).unwrap();
    assert_eq!(imported.name, "tank");
    assert_eq!(
        imported.guid, guid_before,
        "the random guid round-trips the labels"
    );
    assert_eq!(imported.vdevs.len(), 2, "single top after re-import");
    assert_eq!(
        imported.vdevs[1].path.as_deref(),
        Some("leg0"),
        "leg0 survives"
    );
    assert_eq!(imported.used_space(), used_before, "data intact");
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );

    let imported2 = Spa::import(vec![("leg1".to_string(), dev1, PSIZE)], entropy()).unwrap();
    assert_eq!(imported2.name, "tank2");
    assert_eq!(
        imported2.guid,
        guid_from_seed("tank2", 0),
        "the new pool has its own guid"
    );
    assert_eq!(imported2.vdevs.len(), 2, "single top after re-import");
    assert_eq!(
        imported2.vdevs[1].path.as_deref(),
        Some("leg1"),
        "leg1 survives as the new pool's disk"
    );
    assert_eq!(imported2.used_space(), used_before, "data intact");
    // The new pool addresses its datasets under its own name: the
    // on-disk child map stores segments, and open rebuilds the full
    // name as `{pool_name}/{segments}` (the original pool's "tank/data"
    // re-surfaces here as "tank2/data").
    assert!(
        imported2.dsl().dataset_by_name("tank2/data").is_some(),
        "the dataset survives re-import"
    );
}

#[test]
pub(super) fn vdev_split_refuses_non_two_leg() {
    // A single-disk pool has no mirror to split (C ENOTSUP).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.vdev_split("tank2", &FixedTime(T1)),
        Err(Error::NotSupported),
        "a single-disk top has no splitable mirror (C ENOTSUP)"
    );

    // Splitting into the pool's own name is refused (C EEXIST). Fresh
    // devices: `dev0` still carries the first pool's labels, and
    // `create` refuses in-use devices (C EBUSY).
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let mut mirror = Spa::create(
        "tank",
        vec![
            ("leg0".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
            ("leg1".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        mirror.vdev_split("tank", &FixedTime(T1)),
        Err(Error::InvalidArgument),
        "the new pool name must be a fresh name"
    );
}

#[test]
pub(super) fn vdev_attach_refuses_a_non_leaf_target() {
    // A two-leg MIRROR pool: attaching to it is refused (C
    // `spa_vdev_attach`'s `!vdev_op_leaf → ENOTSUP` — the target must be a
    // single leaf, not an existing mirror).
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let dev1 = dev_arc(MemDevice::new(PSIZE));
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![
            ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("tank1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    let err = spa
        .vdev_attach(
            ("attach1".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::NotSupported),
        "a mirror top is not a single leaf (C ENOTSUP)"
    );
}

#[test]
pub(super) fn vdev_attach_refuses_in_use_and_duplicate() {
    let dev0 = dev_arc(MemDevice::new(PSIZE));
    let mut spa = Spa::create(
        "tank",
        vec![("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    // A device already in the pool is refused (C `vdev_add` EBUSY
    // duplicate).
    let err = spa
        .vdev_attach(
            ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyExists));

    // A device that already carries a pool label is refused (C
    // `vdev_inuse`).
    let dev2 = dev_arc(MemDevice::new(PSIZE));
    let _other = Spa::create(
        "other",
        vec![("other0".to_string(), VdevKind::Disk, dev2.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let err = spa
        .vdev_attach(
            ("labeled".to_string(), VdevKind::Disk, dev2.clone(), PSIZE),
            &FixedTime(T1),
        )
        .unwrap_err();
    assert!(matches!(err, Error::AlreadyExists));
}

// -- K7-6: the `replacing` vdev (C's mirror alias) ----------------------

/// C's `zpool attach` on a single-disk top leaves the pool mid-replace in
/// the shape `replacing { <old leg>, mirror { <new leg> } }` — the
/// `replacing` node is a **mirror alias** (C `vdev_replacing_ops =
/// vdev_mirror_ops`, vdev_mirror.c:997): identical open, fan-out, and
/// state semantics, a different config type. The K7-5 MVP emits a plain
/// mirror (synchronous resilver), so this test performs the table surgery
/// C's `vdev_attach` performs before the scan completes, persists it
/// (commit + sync) so the **label** carries the `replacing` node — a
/// C-mid-replace pool that B must be able to import (the P09 B→A oracle
/// leg), serve I/O on, and re-emit faithfully.
#[test]
pub(super) fn vdev_replacing_node_imports_as_a_mirror_alias() {
    // A two-leg mirror pool with data (C `zpool create -m`).
    let mem0 = Arc::new(MemDevice::new(PSIZE));
    let mem1 = Arc::new(MemDevice::new(PSIZE));
    let dev0 = Arc::from_concrete(Arc::clone(&mem0));
    let dev1 = Arc::from_concrete(Arc::clone(&mem1));

    let mut spa = Spa::create(
        "tank",
        vec![
            ("tank0".to_string(), VdevKind::Disk, dev0.clone(), PSIZE),
            ("tank1".to_string(), VdevKind::Disk, dev1.clone(), PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    spa.create_dataset("data", &FixedTime(T1)).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();

    // ── Reshape the table to C's mid-replace shape ────────────────────
    //   [root, mirror, d0, d1]  →  [root, replacing, d0, mirror, d1]
    // `replacing` and the new leg's `mirror` wrapper are fresh vdevs (C
    // `vdev_alloc`: new guids); the legs keep their own identity.
    let two = NonZeroU64::try_from(2).unwrap();
    let four = NonZeroU64::try_from(4).unwrap();
    let five = NonZeroU64::try_from(5).unwrap();
    spa.vdevs[1].kind = VdevKind::Replacing;
    spa.vdevs[1].guid = 0x5EED_B10C_0000_0005;
    let mut inner = Vdev::new_mirror().unwrap();
    inner.guid = 0x5EED_B10C_0000_0006;
    inner.parent = Some(two);
    inner.top = Some(two);
    inner.children = vec![five];
    spa.vdevs.insert(3, inner);
    // The parallel per-vdev arrays (composite entry: no device, no psize).
    spa.devices.insert(3, None);
    spa.psizes.insert(3, 0);
    spa.vdevs[4].parent = Some(four);

    // The commit-surface pattern (attach / detach / replace): recompute the
    // guid sums, re-open, rewrite the MOS config (C's trusted tree), and
    // sync the labels + uberblock from the current table.
    spa.recompute_guids_and_reopen().unwrap();
    let txg_number = spa.txg.lock().ensure_open_txg();
    spa.commit_mos_config(txg_number).unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    // The commit-surface pattern may legitimately allocate fresh MOS
    // blocks (a new config-object version) — "intact" is compared
    // against the post-reshape on-disk state (what the import reads).
    let used_after = spa.used_space();

    // The persisted label carries the `replacing` node (the interop
    // authority — the per-top config C `zpool import` reads): the top's
    // subtree is `replacing { disk, mirror { disk } }`.
    let config = vdev_label_read_best_config(dev0.as_ref(), PSIZE)
        .unwrap()
        .expect("the leg carries a config");
    let tree = config.get_nvlist("vdev_tree").expect("the top's subtree");
    assert_eq!(tree.get_string("type"), Some("replacing"));
    let legs = tree.get_nvlist_array("children").expect("the two children");
    assert_eq!(legs.len(), 2, "the old leg + the mirror wrapper");
    assert_eq!(legs[0].get_string("type"), Some("disk"));
    assert_eq!(legs[1].get_string("type"), Some("mirror"));
    let fresh = legs[1]
        .get_nvlist_array("children")
        .expect("the mirror's leg");
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].get_string("type"), Some("disk"));

    // ── Export → import: the `replacing` node must survive ────────────
    spa.export(false, &FixedTime(T0)).unwrap();
    drop(spa);
    let mut imported = Spa::import(
        vec![
            ("tank0".to_string(), dev0.clone(), PSIZE),
            ("tank1".to_string(), dev1.clone(), PSIZE),
        ],
        entropy(),
    )
    .expect("a C-mid-replace pool must import (the B→A oracle leg)");

    assert_eq!(
        imported.vdevs.len(),
        5,
        "root + replacing + d0 + mirror + d1"
    );
    assert!(
        matches!(imported.vdevs[1].kind, VdevKind::Replacing),
        "the top imports as `replacing`"
    );
    assert!(matches!(imported.vdevs[2].kind, VdevKind::Disk));
    assert!(
        matches!(imported.vdevs[3].kind, VdevKind::Mirror),
        "the inner mirror survives"
    );
    assert!(matches!(imported.vdevs[4].kind, VdevKind::Disk));
    assert_eq!(
        imported.vdevs[1].state(),
        crate::vdev::VdevState::Healthy,
        "the replacing top opens healthy (the mirror alias)"
    );
    assert_eq!(
        imported.vdevs[3].state(),
        crate::vdev::VdevState::Healthy,
        "the inner mirror opens healthy"
    );
    assert_eq!(
        imported.used_space(),
        used_after,
        "space accounting survives re-import"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/data").is_some(),
        "the dataset survives re-import"
    );

    // I/O through the `replacing` top (the mirror alias): the import
    // already rebuilt the MOS **from** the legs (the read path); a new
    // dataset's MOS blocks must fan out to **both** legs (the write path).
    imported.create_dataset("after", &FixedTime(T2)).unwrap();
    imported.sync(&FixedTime(T2)).unwrap();
    let txg = Txg::from_u64(imported.txg.lock().current_txg());
    let os = Objset::open(
        imported.dsl.sb().clone(),
        imported.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        imported.dsl.exec(),
    )
    .unwrap();
    let mut checked = 0usize;
    for objid in os.object_ids() {
        let Some(dn) = os.dnode(objid) else {
            continue;
        };
        let tree = dn.bptree();
        for (_level, _blkid, bp) in tree.iter() {
            if bp.is_hole() || bp.is_embedded() {
                continue;
            }
            let offset = bp.blk_dva[0].offset;
            let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
            let l0 = mem0.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            let l1 = mem1.bytes(offset + VDEV_LABEL_START_SIZE, psize as usize);
            assert_eq!(
                l0, l1,
                "MOS block at offset {offset} fanned out to both legs"
            );
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "at least one MOS block was written through the `replacing` top"
    );
    assert!(
        imported.dsl().dataset_by_name("tank/after").is_some(),
        "the new dataset lands"
    );

    // ── Re-export → re-import: the shape is stable (faithful re-emit) ──
    imported.export(false, &FixedTime(T0)).unwrap();
    drop(imported);
    let reimported = Spa::import(
        vec![
            ("tank0".to_string(), dev0, PSIZE),
            ("tank1".to_string(), dev1, PSIZE),
        ],
        entropy(),
    )
    .unwrap();
    assert!(
        matches!(reimported.vdevs[1].kind, VdevKind::Replacing),
        "the `replacing` top survives a second round-trip"
    );
    assert!(
        reimported.dsl().dataset_by_name("tank/after").is_some(),
        "the post-import dataset survives the second round-trip"
    );
}

/// `build_node` constructs a `replacing` node as its own kind (not the
/// refused placeholder) and it opens healthy — the mirror alias, directly
/// (no label involved).
#[test]
pub(super) fn build_node_replacing_constructs_and_opens() {
    let mut node = Nvlist::new();
    node.set_string("type", "replacing");
    node.set_u64("guid", 0xA2_000_0001);
    node.set_u64("top_guid", 0xA2_000_0001);
    let mut child = Nvlist::new();
    child.set_string("type", "disk");
    child.set_u64("guid", 0xA2_000_0002);
    child.set_string("path", "leg");
    node.set_nvlist_array("children", vec![child]);

    let mut vdevs = Vec::new();
    let mut devices = Vec::new();
    let mut psizes = Vec::new();
    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
    let id = build_node(&node, None, &leaves, &mut vdevs, &mut devices, &mut psizes).unwrap();
    let vd = &vdevs[id.get() as usize - 1];
    assert_eq!(
        vd.kind,
        VdevKind::Replacing,
        "its own kind, not the refused placeholder"
    );
    assert_eq!(vd.children.len(), 1);

    vdev_open(vd, 0).expect("a replacing node opens like a mirror");
    assert_eq!(vd.state(), crate::vdev::VdevState::Healthy);
}

/// P08 `a2b_add` wedge regression (W5.2b): a C-created pool's per-vdev ZAP
/// ids sit wherever C's allocator placed them — **not** oxide's canonical
/// 128+ block (the p08ab forensics: the real ZAPs are 64-67, the derived
/// 129 is a freed dnode). An import must read the MOS config's real ids
/// and carry them through the `vdev_add` re-emit; stamping the derive
/// instead names dead objects and a C re-import panics on the first
/// `zap_add` (`metaslab.c:6345`, the `VERIFY0` on ENOENT).
///
/// The C shape is simulated with a real single-leaf pool (the ZAPs live at
/// the canonical 128/129/130/131) whose MOS config's zap keys are rewritten
/// onto **other live ZAP objects** — the same divergence class (real ids
/// ≠ derived block) the C pool shows.
#[test]
pub(super) fn vdev_add_reemits_the_real_zap_ids_of_a_c_created_pool() {
    let d0 = dev_arc(MemDevice::new(PSIZE));
    let a0 = dev_arc(MemDevice::new(PSIZE));

    // A single-leaf pool: the canonical layout's ZAPs are 128 (AVZ),
    // 129 (top), 130 (leaf), 131 (root) — all live type-196 ZAP dnodes.
    let mut spa = Spa::create(
        "zaptest",
        vec![("leg0".to_string(), VdevKind::Disk, d0.clone(), PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    let canonical = spa.vdev_zaps.clone();
    assert_eq!(canonical.leaf_zaps.len(), 1);

    // The C shape: the config's zap keys name **other** live ZAP objects —
    // top → the AVZ's id, the leaf → the root's id, root → the top's id —
    // where the derive would say 129 / [130] / 131.
    let mut cshape = canonical.clone();
    cshape.top_zap = canonical.vdev_zap_map;
    cshape.leaf_zaps = vec![canonical.root_zap];
    cshape.root_zap = canonical.top_zap;
    let cfg = vdev_mos_config_generate(
        &spa.vdevs,
        &spa.name,
        spa.guid,
        spa.txg.lock().current_txg(),
        POOL_STATE_ACTIVE,
        spa.create_txg,
        spa.dsl().metaslab_array_obj(),
        &cshape,
    );
    let txg_number = spa.txg.lock().current_txg();
    spa.dsl_mut()
        .rewrite_mos_config(&cfg.pack_xdr(), Txg::from_u64(txg_number))
        .unwrap();
    spa.sync(&FixedTime(T1)).unwrap();
    let name = spa.name.clone();
    drop(spa);

    // The import must read the config's real ids — not derive the block.
    let mut imported = Spa::import(vec![("leg0".to_string(), d0, PSIZE)], entropy())
        .expect("the C-shaped pool imports");
    assert_eq!(imported.name, name);
    assert_ne!(
        imported.vdev_zaps, canonical,
        "the real ids are not the canonical block"
    );
    assert_eq!(
        imported.vdev_zaps.top_zap, cshape.top_zap,
        "the data top's `vdev_zap_top` is the config's real id (live, not derived)"
    );
    assert_eq!(imported.vdev_zaps.leaf_zaps, cshape.leaf_zaps);
    assert_eq!(imported.vdev_zaps.root_zap, cshape.root_zap);

    // The add's re-emit keeps them: the data top's key stays the live real
    // id and the added leaf carries no key (the bound-check skips it).
    imported
        .vdev_add(
            vec![("add0".to_string(), VdevKind::Disk, a0, PSIZE)],
            &FixedTime(T1),
        )
        .unwrap();
    let txg = Txg::from_u64(imported.txg.lock().current_txg());
    let (top, leaves, root) = imported
        .dsl
        .read_real_vdev_zaps(txg)
        .expect("the re-emitted config still carries a live zap layout");
    assert_eq!(top, cshape.top_zap);
    assert_eq!(leaves, cshape.leaf_zaps, "the added leaf is keyless");
    assert_eq!(root, cshape.root_zap);
}



