// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: special / log vdev create (G-7 add-on vdev surface).

use super::common::*;
use super::*;

#[test]
pub(super) fn special_create_emits_root_child_with_alloc_bias() {
    // Data top: a mirror over 2 leaves. Special top: a single disk leaf.
    let data = [
        ("sp0".to_string(), VdevKind::Disk, dev_arc(MemDevice::new(PSIZE)), PSIZE),
        ("sp1".to_string(), VdevKind::Disk, dev_arc(MemDevice::new(PSIZE)), PSIZE),
    ];
    let special = (
        "sps".to_string(),
        VdevKind::Disk,
        dev_arc(MemDevice::new(PSIZE)),
        PSIZE,
    );
    let spa = Spa::create_special("sptest", data.to_vec(), special, &FixedTime(T0), entropy())
        .unwrap();

    // The special top is a real vdev in the table (a sibling of the data top
    // under the root).
    let special_idx = spa
        .vdevs
        .iter()
        .position(|v| v.alloc_bias == crate::vdev::AllocBias::Special)
        .expect("the special top must be in the vdev table");
    assert_eq!(
        spa.vdevs[special_idx].alloc_bias,
        crate::vdev::AllocBias::Special
    );

    // The status config: the special top is a top-level child of the
    // `vdev_tree` root, carrying `alloc_bias = "special"` (getstats=true)
    // so the `zpool status` renderer's `special:` section picks it up.
    let status = spa.status();
    let tree = status
        .get_nvlist("vdev_tree")
        .expect("status must carry a vdev_tree");
    let children = tree
        .get_nvlist_array("children")
        .expect("the root must have children (data top + special top)");
    assert!(
        children.len() >= 2,
        "expected data top + special top, got {} children",
        children.len()
    );
    let special_child = children
        .iter()
        .find(|c| c.get_string("alloc_bias") == Some("special"))
        .expect("a child with alloc_bias=special (the special top)");
    // The special top is its own single leaf (a file/disk leaf, not a mirror).
    let special_leaf = special_child
        .get_nvlist_array("children")
        .map(|c| c.len())
        .unwrap_or(0);
    // A single-disk special top may render the leaf as the child (the C
    // `make_special_vdev` shape) — either 0 (leaf == top) or 1 (the leaf).
    assert!(
        special_leaf <= 1,
        "the special top is single-disk (got {} children)",
        special_leaf
    );
    // `is_log` is 0 (it is a special, not a SLOG).
    assert_eq!(special_child.get_u64("is_log"), Some(0));

    // `status_no_io` (the kernel-leg path) stamps `vdev_stats` (the
    // `zpool status` STATE / CKSUM columns) on the tree — the
    // `vdev_config_generate` label-only surface does not, and the
    // renderer reads `vdev_stats[1]` (VS_STATE) to decide ONLINE vs
    // UNKNOWN. HEALTHY (7) on every node (data top + leaves + special
    // top), CKSUM (index 22) zero on a fresh pool.
    let noio = spa.status_no_io();
    let noio_tree = noio
        .get_nvlist("vdev_tree")
        .expect("status_no_io must carry a vdev_tree");
    let noio_children = noio_tree
        .get_nvlist_array("children")
        .expect("the root must have children");
    fn assert_healthy(nv: &oxidefs_nvpair::Nvlist, what: &str) {
        let stats = nv
            .get_u64_array("vdev_stats")
            .unwrap_or_else(|| panic!("{what} must carry vdev_stats"));
        assert_eq!(stats[1], 7, "{what} must be HEALTHY (VS_STATE = 7)");
        assert_eq!(stats[22], 0, "{what} must have zero checksum errors");
    }
    for (i, child) in noio_children.iter().enumerate() {
        assert_healthy(child, &format!("top child {i}"));
        if let Some(leafs) = child.get_nvlist_array("children") {
            for (j, leaf) in leafs.iter().enumerate() {
                assert_healthy(leaf, &format!("child {i} leaf {j}"));
            }
        }
    }
    // `version = 0` (pre-features): with no `feature_stats` the renderer's
    // `FEAT_DISABLED` gate must be suppressed (a feature-capable version
    // with no `feature_stats` renders the spurious "features not enabled"
    // block — the 2026-12-30 kernel-leg cosmetic gap).
    assert_eq!(noio.get_u64("version"), Some(0));
    assert!(noio.get_nvlist("feature_stats").is_none());
}

#[test]
pub(super) fn log_create_emits_root_child_is_log() {
    let data = [("lg0".to_string(), VdevKind::Disk, dev_arc(MemDevice::new(PSIZE)), PSIZE)];
    let log = (
        "lg".to_string(),
        VdevKind::Disk,
        dev_arc(MemDevice::new(PSIZE)),
        PSIZE,
    );
    let spa = Spa::create_log("logtest", data.to_vec(), log, &FixedTime(T0), entropy()).unwrap();

    let status = spa.status();
    let tree = status
        .get_nvlist("vdev_tree")
        .expect("status must carry a vdev_tree");
    let children = tree
        .get_nvlist_array("children")
        .expect("the root must have children (data top + log top)");
    assert!(children.len() >= 2);
    let log_child = children
        .iter()
        .find(|c| c.get_u64("is_log") == Some(1))
        .expect("a child with is_log=1 (the SLOG top)");
    assert_eq!(
        log_child.get_string("alloc_bias"),
        Some("log"),
        "the SLOG top carries alloc_bias=log"
    );
}

#[test]
pub(super) fn special_log_create_emits_both_tops() {
    let data = [
        ("sl0".to_string(), VdevKind::Disk, dev_arc(MemDevice::new(PSIZE)), PSIZE),
        ("sl1".to_string(), VdevKind::Disk, dev_arc(MemDevice::new(PSIZE)), PSIZE),
    ];
    let special = (
        "sls".to_string(),
        VdevKind::Disk,
        dev_arc(MemDevice::new(PSIZE)),
        PSIZE,
    );
    let log = (
        "slg".to_string(),
        VdevKind::Disk,
        dev_arc(MemDevice::new(PSIZE)),
        PSIZE,
    );
    let spa =
        Spa::create_special_log("sltest", data.to_vec(), special, log, &FixedTime(T0), entropy())
            .unwrap();

    let status = spa.status();
    let tree = status
        .get_nvlist("vdev_tree")
        .expect("status must carry a vdev_tree");
    let children = tree
        .get_nvlist_array("children")
        .expect("the root must have children (data top + special top + log top)");
    // data top + special top + log top = >= 3 children.
    assert!(
        children.len() >= 3,
        "expected data + special + log tops, got {} children",
        children.len()
    );
    assert!(
        children.iter().any(|c| c.get_string("alloc_bias") == Some("special")),
        "a special top must be present"
    );
    assert!(
        children.iter().any(|c| c.get_u64("is_log") == Some(1)),
        "a SLOG top must be present"
    );
}
