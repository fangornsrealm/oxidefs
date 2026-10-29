// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test fixtures for the `engine` tests.

use super::*;

pub(super) const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

pub(super) const TXG: Txg = Txg::MINIMUM;

pub(super) fn temp_root(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(label)
        .tempdir()
        .expect("tempdir")
}

/// A formatted source dataset, written + synced (ZIL-clean), so the send
/// precondition (C `zfs send` → `zfs_sync`) holds.
pub(super) fn make_source_dataset(root: &Path) -> Vec<u8> {
    let payload: Vec<u8> = (0..4096 * 3).map(|i| (i % 251) as u8).collect();
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("data");
    }
    {
        let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("format");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("file");
        zfs.write(f, 0, &payload, TXG, FIXED_NOW).expect("write");
        zfs.fsync(f, TXG).expect("fsync");
        zfs.sync(TXG).expect("sync"); // ZIL-clean (the send precondition)
    }
    payload
}
