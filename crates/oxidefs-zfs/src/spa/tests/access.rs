// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: status + space accessors + GUID determinism.

use super::common::*;
use super::*;

#[test]
pub(super) fn status_shape() {
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "shape",
        vec![
            ("diskA".to_string(), VdevKind::Disk, d1, PSIZE),
            ("diskB".to_string(), VdevKind::Disk, d2, PSIZE),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    let st = spa.status();
    assert_eq!(
        st.get_u64("version").unwrap(),
        crate::vdev::label::SPA_VERSION
    );
    assert_eq!(st.get_string("name").unwrap(), "shape");
    assert_eq!(st.get_u64("state").unwrap(), POOL_STATE_ACTIVE);
    assert_eq!(st.get_u64("pool_guid").unwrap(), spa.guid);
    assert_eq!(st.get_u64("vdev_children").unwrap(), 1);
    // guid / top_guid are the top vdev's guid (oracle: == leaf guid).
    assert_eq!(st.get_u64("top_guid").unwrap(), spa.vdevs[1].guid);
    assert_eq!(st.get_u64("guid").unwrap(), spa.vdevs[1].guid);

    // Single top vdev: `vdev_tree` is the mirror itself (no root node).
    let tree = st.get_nvlist("vdev_tree").unwrap();
    assert_eq!(tree.get_string("type").unwrap(), "mirror");
    assert_eq!(tree.get_u64("id").unwrap(), 0);
    assert_eq!(tree.get_u64("guid").unwrap(), spa.vdevs[1].guid);
    // Top-level vdev: metaslab surface present.
    assert!(tree.get_u64("metaslab_shift").is_some());
    assert_eq!(tree.get_u64("ashift").unwrap(), 9);
    // The mirror's asize is its smallest leg's (psize − both label regions).
    assert_eq!(
        tree.get_u64("asize").unwrap(),
        PSIZE - crate::vdev::VDEV_LABEL_START_SIZE - crate::vdev::VDEV_LABEL_END_SIZE
    );

    let disks = tree.get_nvlist_array("children").unwrap();
    assert_eq!(disks.len(), 2);
    assert_eq!(disks[0].get_string("path").unwrap(), "diskA");
    assert_eq!(disks[0].get_u64("whole_disk").unwrap(), 0);
    // A C-valid label has no node-level `top_guid` (the key is stamped only
    // at the pool config's root, C `spa_config_generate`, spa_config.c:391);
    // a C `zpool import` rejects a leaf whose node carries a `top_guid`
    // differing from its own guid (`vdev_validate`, vdev.c:2611-2614).
    assert!(disks[0].get_u64("top_guid").is_none());
    // Non-top vdevs carry no metaslab surface (top vdev only).
    assert!(disks[0].get_u64("metaslab_shift").is_none());
    assert!(disks[0].get_u64("rotational").is_none());
}

#[test]
pub(super) fn guid_is_deterministic_nonzero() {
    let a = guid_from_seed("tank", 3);
    let b = guid_from_seed("tank", 3);
    assert_eq!(a, b);
    assert_ne!(a, 0);
    assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank", 4));
    assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank2", 3));
}

// ── PLAN §8.7: the composer's invariants (P01–P04) ────────────────

/// PLAN §8.1: `Spa` is `Send + Sync` (the pool is shared across threads).
#[test]
pub(super) fn spa_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Spa>();
}

/// The pool's address space is the smallest leg's `psize` minus the two
/// label regions (a mirror is bounded by its smallest leg — C
/// `vdev_mirror`); the ARC target is a quarter of it.
#[test]
pub(super) fn data_region_size_is_the_smallest_leg_minus_labels() {
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "dr1",
        vec![("dr1".to_string(), VdevKind::Disk, d1, PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.data_region_size,
        PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE
    );
    assert_eq!(spa.arc_target, spa.data_region_size / 4);

    // A mirror is bounded by its *smallest* leg.
    let big = PSIZE + 8 * 1024 * 1024;
    let d2 = dev_arc(MemDevice::new(PSIZE));
    let d3 = dev_arc(MemDevice::new(big));
    let spa = Spa::create(
        "dr2",
        vec![
            ("dr2a".to_string(), VdevKind::Disk, d2, PSIZE),
            ("dr2b".to_string(), VdevKind::Disk, d3, big),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    assert_eq!(
        spa.data_region_size,
        PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE
    );
}

/// The capacity surface (C `zpool status`: size / allocated / free).
#[test]
pub(super) fn status_reports_capacity() {
    let d1 = dev_arc(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "cap",
        vec![("cap".to_string(), VdevKind::Disk, d1, PSIZE)],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();

    let st = spa.status();
    let size = st.get_u64("size").unwrap();
    let allocated = st.get_u64("allocated").unwrap();
    let free = st.get_u64("free").unwrap();

    // size — the pool's address space (the data region).
    assert_eq!(size, PSIZE - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE);
    // allocated — the pool's metadata (the MOS object graph; a C-model
    // pool's space map allocates from asize 0 up, so some is always used).
    assert!(allocated > 0, "the pool's metadata must allocate space");
    // allocated + free covers the whole address space: a C-model pool's
    // space map uses the full `asize` (from 0 up), so there is no
    // `DATA_START` headroom to exclude (unlike the legacy bump allocator's
    // 1 MiB superblock-blob head).
    assert_eq!(allocated + free, size);
}

// ── K3: import / export / tryimport ──────────────────────────────────────
