// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: `zfs list` rows (layout + C order).

use super::*;
use super::common::*;

/// `zfs list` rows: pool + dataset + volume, with the OpenZFS-style
/// mountpoints (`/tank`, `/tank/data`, and `-` for the volume).
#[test]
pub(super) fn list_rows_match_zfs_layout() {
    let root = temp_root("eng_pool_list");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
    pool.create_dataset("data", TXG).expect("create data");
    pool.create_dataset("data/deep", TXG).expect("create deep");
    pool.create_volume("disk", 1 << 20, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
        .expect("create disk");

    let rows = dataset_rows(&pool);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].name, "tank");
    assert_eq!(rows[0].r#type, "filesystem");
    assert_eq!(rows[0].mountpoint, "/tank");

    let data = rows
        .iter()
        .find(|r| r.name == "tank/data")
        .expect("data row");
    assert_eq!(data.mountpoint, "/tank/data");

    let deep = rows
        .iter()
        .find(|r| r.name == "tank/data/deep")
        .expect("deep row");
    assert_eq!(deep.mountpoint, "/tank/data/deep");

    let disk = rows
        .iter()
        .find(|r| r.name == "tank/disk")
        .expect("disk row");
    assert_eq!(disk.r#type, "volume");
    // C `zfs list` renders a volume's mountpoint as `-` (volumes never
    // mount), even though the `mountpoint` property is set to `none`.
    assert_eq!(disk.mountpoint, "-");
    assert_eq!(disk.origin, "-");
    // The volume reserved its full size up front (referenced == size).
    assert!(disk.referenced >= (1 << 20));
}

/// C `zfs list` order (`zfs_iter_children_v2`, C `zfs-2.4.4`): each
/// head, then its snapshots (snapname order), then its children (name
/// order, recursed) — **not** name order (a name sort puts a head's
/// children before its snapshots: `'/'` 0x2F < `'@'` 0x40, so a pool
/// root's snapshot would render after its first child — the opposite of
/// C, as d5probe exposed).
#[test]
pub(super) fn list_rows_follow_c_order_head_snaps_children() {
    let root = temp_root("eng_pool_list_order");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
    pool.create_dataset("data", TXG).expect("create data");
    pool.create_dataset("data/deep", TXG).expect("create deep");
    pool.snapshot("tank", "s1", TXG).expect("snap root");
    pool.snapshot("tank/data", "s2", TXG).expect("snap data");

    let rows = dataset_rows(&pool);
    assert_eq!(
        rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        [
            "tank",
            "tank@s1",
            "tank/data",
            "tank/data@s2",
            "tank/data/deep"
        ]
    );
}
