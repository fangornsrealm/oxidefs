// SPDX-License-Identifier: MIT OR Apache-2.0
//! K5 I0-A — the dataset's own advancing txg counter (the COW birth gate's
//! source of truth). The standalone zfsfs data plane is no longer pinned at
//! `Txg::MINIMUM`: every `write` and every snapshot consumes the next slot
//! (assign current, then +1), the slot is stamped as the written block's
//! birth and the snapshot's `ds_creation_txg`, and the counter is durable —
//! so a pre-snapshot block classifies shared and a post-snapshot block unique.
//!
//! K5 I1 — the gate wired into the data path: `write_data` COWs a
//! snapshot-shared block (birth ≤ the newest snapshot's slot) to a fresh
//! allocation before overwriting it (the snapshot keeps the old bytes), and
//! `free_zoid` keeps shared blocks on disk while releasing the head-unique
//! ones.

use super::common::*;
use super::*;

/// The slot a block was born at (K5 I0-A): `Objset::open` loads the dnode with
/// its block map, so the level-0 blkptr's logical birth word is readable
/// directly (no `read` needed to populate it).
fn block_birth(zfs: &Zfs, zoid: u64, blk: u64) -> u64 {
    let c = &zfs.inner;
    let os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        TXG,
        c.shared.exec.as_ref(),
    )
    .unwrap();
    let dn = os.dnode(zoid).unwrap();
    dn.block(0, blk).unwrap().birth_word[1]
}

#[test]
fn snapshot_slot_partitions_block_births_across_a_reopen() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());

    // write1 (pre-snapshot): the block is born at the dataset's first slot.
    let zoid_a = zfs
        .create(ZFS_ROOT_OBJECT, b"a", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data_a: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid_a, 0, &data_a, TXG, 100).unwrap();

    // snapshot: consumes the next slot — the snapshot's `ds_creation_txg`.
    let snap = zfs.snapshot_txg().unwrap();

    // write2 (post-snapshot): the block is born at a strictly later slot.
    let zoid_b = zfs
        .create(ZFS_ROOT_OBJECT, b"b", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data_b: Vec<u8> = (0..4096u32).map(|i| ((i * 7) % 251) as u8).collect();
    zfs.write(zoid_b, 0, &data_b, TXG, 100).unwrap();

    // Reopen — the durable state must carry the counter (and the births)
    // forward.
    let zfs2 = reopen(&mem);

    // The counter advanced: init(1) + write1 + snapshot + write2 → 4.
    assert_eq!(zfs2.inner.header.next_txg, 4, "the counter is durable");

    let birth_a = block_birth(&zfs2, zoid_a, 0);
    let birth_b = block_birth(&zfs2, zoid_b, 0);

    // The COW gate (K5 I1's decision rule): a block born ≤ the snapshot's
    // slot is shared, born > it is unique.
    assert!(
        birth_a <= snap.to_u64(),
        "pre-snapshot block (birth {birth_a}) is shared"
    );
    assert!(
        birth_b > snap.to_u64(),
        "post-snapshot block (birth {birth_b}) is unique"
    );
    // The snapshot's txg sits strictly between the two births.
    assert!(
        birth_a < snap.to_u64() && snap.to_u64() < birth_b,
        "snapshot txg {} is between birth {birth_a} and {birth_b}",
        snap.to_u64()
    );
}

// ─────────────────────────────────────────────────────────────────────
// K5 I1 — snapshot COW-on-write + birth-gated file free
// ─────────────────────────────────────────────────────────────────────

use super::space_sink::RecordingSink;

/// The level-0 block's on-disk home (the primary DVA's vdev offset) and its
/// logical birth — the two facts the COW gate and its assertions key on.
fn block_dva_and_birth(zfs: &Zfs, zoid: u64, blk: u64) -> (u64, u64) {
    let c = &zfs.inner;
    let os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        TXG,
        c.shared.exec.as_ref(),
    )
    .unwrap();
    let bp = os.dnode(zoid).unwrap().block(0, blk).unwrap();
    (bp.blk_dva[0].offset, bp.birth_word[1])
}

/// A block's bytes straight off the vdev (the ARC and the head's block map
/// are deliberately bypassed — the snapshot's copy lives at the shared
/// block's home, and this reads it the way a snapshot/clone would).
fn vdev_block_bytes(mem: &KArc<Mutex<Vec<u8>>>, offset: u64, len: usize) -> Vec<u8> {
    let buf = mem.lock();
    let off = offset as usize;
    buf[off..off + len].to_vec()
}

#[test]
fn an_overwrite_of_a_shared_block_cow_s_and_the_snapshot_keeps_the_old_bytes() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());

    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data_old: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid, 0, &data_old, TXG, 100).unwrap();

    // Snapshot: consumes the next slot (the gate's `snap_txg`).
    let snap = zfs.snapshot_txg().unwrap();
    let (old_offset, old_birth) = block_dva_and_birth(&zfs, zoid, 0);
    assert!(
        old_birth <= snap.to_u64(),
        "the pre-snapshot block (birth {old_birth}) is shared"
    );

    // The engine arms the gate at mount (`with_snap_txg`, K5 I1) — this is
    // that wiring, standing in for `zpl_snap_txg`.
    zfs = zfs.with_snap_txg(snap);

    // Overwrite the shared block.
    let data_new: Vec<u8> = (0..4096u32).map(|i| ((i * 7) % 251) as u8).collect();
    zfs.write(zoid, 0, &data_new, TXG, 100).unwrap();

    // The head reads the NEW bytes, from a fresh block: a different home, a
    // birth strictly past the snapshot's slot.
    assert_eq!(
        zfs.read(zoid, 0, 4096, TXG).unwrap(),
        data_new,
        "the head sees the new bytes"
    );
    let (new_offset, new_birth) = block_dva_and_birth(&zfs, zoid, 0);
    assert_ne!(new_offset, old_offset, "COW'd to a fresh allocation");
    assert!(
        new_birth > snap.to_u64(),
        "the fresh block is born past the snapshot (birth {new_birth} > snap {})",
        snap.to_u64()
    );

    // The snapshot's copy — the shared block's on-disk bytes — still reads
    // the OLD data (C `dnode_block_remapped`: the shared block is untouched).
    assert_eq!(
        vdev_block_bytes(&mem, old_offset, 4096),
        data_old,
        "the snapshot keeps the old bytes"
    );
}

#[test]
fn an_unlink_keeps_the_snapshot_shared_blocks_and_frees_the_unique() {
    let mem = fresh_mem();
    let sink = RecordingSink {
        diduse: KArc::new(Mutex::new(Vec::new())),
        unduse: KArc::new(Mutex::new(Vec::new())),
    };
    let recording = sink.clone();
    let mut zfs = make_fs(mem.clone()).with_space_sink(space_sink_from_concrete(KArc::new(sink)));

    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    // Two blocks: block 0 (7s), block 1 (9s).
    let mut data: Vec<u8> = (0..4096).map(|_| 7u8).collect();
    data.extend((0..4096).map(|_| 9u8));
    zfs.write(zoid, 0, &data, TXG, 100).unwrap();
    assert_eq!(recording.diduse.lock().as_slice(), [8192u64]);

    // Snapshot: both blocks are born before it → both shared.
    let snap = zfs.snapshot_txg().unwrap();
    let (blk0_off, blk0_birth) = block_dva_and_birth(&zfs, zoid, 0);
    let (blk1_off, blk1_birth) = block_dva_and_birth(&zfs, zoid, 1);
    assert!(blk0_birth <= snap.to_u64() && blk1_birth <= snap.to_u64());

    zfs = zfs.with_snap_txg(snap);

    // Overwrite block 0 only: it COWs to a fresh block; block 1 stays shared.
    let data_new: Vec<u8> = (0..4096).map(|_| 11u8).collect();
    zfs.write(zoid, 0, &data_new, TXG, 100).unwrap();
    assert_eq!(
        recording.diduse.lock().as_slice(),
        [8192u64, 4096u64],
        "the COW remap charges exactly one fresh block"
    );
    let (new_blk0_off, new_blk0_birth) = block_dva_and_birth(&zfs, zoid, 0);
    assert_ne!(
        new_blk0_off, blk0_off,
        "block 0 COW'd to a fresh allocation"
    );
    assert!(
        new_blk0_birth > snap.to_u64(),
        "the fresh block is head-unique (birth {new_blk0_birth} > snap {})",
        snap.to_u64()
    );
    assert_eq!(
        vdev_block_bytes(&mem, new_blk0_off, 4096),
        vec![11u8; 4096],
        "the fresh block carries the new bytes"
    );

    // Unlink: only the head-unique block (the COW'd fresh one) is released
    // to the pool; the shared blocks (block 0's old home, block 1) survive.
    zfs.unlink(ZFS_ROOT_OBJECT, b"f", TXG).unwrap();
    assert_eq!(
        recording.unduse.lock().as_slice(),
        [4096u64],
        "only the unique block is freed; the snapshot's blocks survive"
    );

    // The snapshot's data is intact on disk, at both shared homes.
    assert_eq!(
        vdev_block_bytes(&mem, blk0_off, 4096),
        vec![7u8; 4096],
        "block 0's snapshot copy (the old bytes) survives the unlink"
    );
    assert_eq!(
        vdev_block_bytes(&mem, blk1_off, 4096),
        vec![9u8; 4096],
        "block 1 (shared, never COW'd) survives the unlink"
    );
}

#[test]
fn an_unlink_without_a_snapshot_frees_every_block() {
    // Control: no snapshot → the gate is `Txg::INITIAL` → the free is
    // unconditional (the pre-I1 behavior, preserved for snapshot-less heads).
    let sink = RecordingSink {
        diduse: KArc::new(Mutex::new(Vec::new())),
        unduse: KArc::new(Mutex::new(Vec::new())),
    };
    let recording = sink.clone();
    let mut zfs = make_fs(fresh_mem()).with_space_sink(space_sink_from_concrete(KArc::new(sink)));

    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data: Vec<u8> = (0..8192).map(|_| 7u8).collect();
    zfs.write(zoid, 0, &data, TXG, 100).unwrap();
    zfs.unlink(ZFS_ROOT_OBJECT, b"f", TXG).unwrap();
    assert_eq!(
        recording.unduse.lock().as_slice(),
        [8192u64],
        "no snapshot → every block is freed"
    );
}

#[test]
fn a_write_after_reopen_continues_the_counter() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 100).unwrap();
    let first_birth = block_birth(&zfs, zoid, 0); // the first slot
    let next = zfs.inner.header.next_txg; // the next slot to hand out

    // A second write (on a reopened dataset) continues the counter — it does
    // not restart at the caller's `Txg::MINIMUM` (the old degenerate model).
    let mut zfs2 = reopen(&mem);
    let data2: Vec<u8> = (0..4096u32).map(|i| ((i + 1) % 251) as u8).collect();
    zfs2.write(zoid, 0, &data2, TXG, 100).unwrap();
    assert_eq!(
        zfs2.inner.header.next_txg,
        next + 1,
        "the counter continues, it does not restart"
    );
    let second_birth = block_birth(&zfs2, zoid, 0);
    assert_eq!(second_birth, next, "the second write takes the next slot");
    assert!(
        second_birth > first_birth,
        "the birth advanced past the first write (no restart at Txg::MINIMUM)"
    );
}
