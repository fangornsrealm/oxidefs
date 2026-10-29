// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: `fsync` kill-9 remount (D04 single-leg / mirror leg death).

use super::*;
use super::common::*;

/// An in-memory block device — a single mirror leg (the `spa` tests'
/// `MemDev` pattern, shared through the kernel `Arc` so we can inspect
/// the raw bytes while also handing a trait-object leg to the executor).
pub(super) struct MemLeg {
    mem: KArc<Mutex<Vec<u8>>>,
}

impl MemLeg {
    fn new(size: u64) -> KArc<Self> {
        KArc::new(Self {
            mem: KArc::new(Mutex::new(vec![0u8; size as usize])),
        })
    }
}

impl BlockIo for MemLeg {
    fn block_size(&self) -> usize {
        512
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        let data = self.mem.lock();
        let end = offset as usize + buf.len();
        if end > data.len() {
            return Err(BlockIoError::OutOfRange);
        }
        buf.copy_from_slice(&data[offset as usize..end]);
        Ok(())
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        let mut data = self.mem.lock();
        let end = offset as usize + buf.len();
        if end > data.len() {
            return Err(BlockIoError::OutOfRange);
        }
        data[offset as usize..end].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        Ok(())
    }
}

/// A failed mirror leg (a demoted disk): reads fail, and — because a
/// failed leg no longer receives durable writes (the surviving leg is
/// authoritative) — writes are dropped, not errored. This is the shape of
/// a leg the ZIO layer has given up on, so the mirror's read hook serves
/// every transfer from the healthy leg.
pub(super) struct FailedLeg;

impl BlockIo for FailedLeg {
    fn block_size(&self) -> usize {
        512
    }
    fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
        Err(BlockIoError::Io)
    }
    fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
        Ok(()) // dropped — a failed leg no longer lands durable writes
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        Ok(())
    }
}

pub(super) fn leg_arc(leg: &KArc<MemLeg>) -> KArc<dyn BlockIo> {
    KArc::from_concrete(KArc::clone(leg))
}

/// Drive the D04 lifecycle over a set of legs: `create` + `write` +
/// **`fsync`** (the durability barrier), then a kill (drop, no txg sync),
/// then a remount (the open path replays the fsync'd intent log) that
/// reads the data back. The replay path is the ZIL's own production
/// `ZfsReplay` vector — no test fakes.
pub(super) fn d04_fsync_kill_remount(legs: Vec<KArc<dyn BlockIo>>) {
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    // process 1: create + write + fsync, then kill -9 (no txg sync).
    {
        let mut zfs = Zfs::init(
            VDEV,
            ArcCache::new(64 << 20),
            PoolExecutor::new(legs.clone(), 0),
            TXG,
            100,
        )
        .unwrap();
        let zoid = zfs
            .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
            .unwrap();
        zfs.write(zoid, 0, &data, TXG, 100).unwrap();
        zfs.fsync(zoid, TXG).unwrap(); // the D04 durability barrier
        drop(zfs);
    }
    // process 2: remount — the open path replays the fsync'd log.
    let zfs = Zfs::mount(ArcCache::new(64 << 20), PoolExecutor::new(legs, 0), TXG).unwrap();
    let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
    assert_eq!(zfs.read(zoid, 0, 4096, TXG).unwrap(), data);
}

#[test]
pub(super) fn d04_fsync_kill_remount_single() {
    // A single-leg pool: one in-memory device behind the executor.
    let leg = MemLeg::new(VDEV);
    d04_fsync_kill_remount(vec![leg_arc(&leg)]);
}

#[test]
pub(super) fn d04_fsync_kill_remount_mirror() {
    // A two-leg mirror: the write lands on both legs (any fail = fail) and
    // the fsync'd data survives a kill on the healthy pair.
    let a = MemLeg::new(VDEV);
    let b = MemLeg::new(VDEV);
    d04_fsync_kill_remount(vec![leg_arc(&a), leg_arc(&b)]);
    // The mirror invariant: every write went to both legs, so the two are
    // byte-identical (the surviving leg is a full copy).
    assert_eq!(*a.mem.lock(), *b.mem.lock());
}

#[test]
pub(super) fn d04_fsync_kill_remount_mirror_survives_leg_death() {
    // A mirror survives a dead leg that a single pool cannot: after the
    // write + fsync + kill, one leg is failed and the remount's reads are
    // served by the surviving leg — the mirror read hook through the whole
    // ZPL + ZIL stack.
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let a = MemLeg::new(VDEV);
    let b = MemLeg::new(VDEV);
    // process 1: write + fsync to both (healthy) legs, then kill.
    {
        let mut zfs = Zfs::init(
            VDEV,
            ArcCache::new(64 << 20),
            PoolExecutor::new(vec![leg_arc(&a), leg_arc(&b)], 0),
            TXG,
            100,
        )
        .unwrap();
        let zoid = zfs
            .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
            .unwrap();
        zfs.write(zoid, 0, &data, TXG, 100).unwrap();
        zfs.fsync(zoid, TXG).unwrap();
        drop(zfs);
    }
    // process 2: leg `a` has failed — the remount reads from the surviving `b`.
    let zfs = Zfs::mount(
        ArcCache::new(64 << 20),
        PoolExecutor::new(
            vec![KArc::from_concrete(KArc::new(FailedLeg)), leg_arc(&b)],
            0,
        ),
        TXG,
    )
    .unwrap();
    let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
    assert_eq!(zfs.read(zoid, 0, 4096, TXG).unwrap(), data);
}
