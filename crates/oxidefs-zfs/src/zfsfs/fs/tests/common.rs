// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test fixtures for the `zfsfs::fs` tests.

use super::*;

pub(super) const VDEV: u64 = 8 << 20;

pub(super) const TXG: Txg = Txg::from_u64(1);

pub(super) fn fresh_mem() -> KArc<Mutex<Vec<u8>>> {
    KArc::new(Mutex::new(vec![0u8; VDEV as usize]))
}

pub(super) fn make_fs(mem: KArc<Mutex<Vec<u8>>>) -> Zfs {
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    Zfs::init(VDEV, arc, exec, TXG, 100).unwrap()
}

pub(super) fn reopen(mem: &KArc<Mutex<Vec<u8>>>) -> Zfs {
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    Zfs::mount(arc, exec, TXG).unwrap()
}
