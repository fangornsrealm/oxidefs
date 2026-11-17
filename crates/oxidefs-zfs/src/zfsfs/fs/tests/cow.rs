// SPDX-License-Identifier: MIT OR Apache-2.0
//! K5 I0-A — the dataset's own advancing txg counter (the COW birth gate's
//! source of truth). The standalone zfsfs data plane is no longer pinned at
//! `Txg::MINIMUM`: every `write` and every snapshot consumes the next slot
//! (assign current, then +1), the slot is stamped as the written block's
//! birth and the snapshot's `ds_creation_txg`, and the counter is durable —
//! so a pre-snapshot block classifies shared and a post-snapshot block unique.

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
