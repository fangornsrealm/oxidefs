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

// ─────────────────────────────────────────────────────────────────────
// K5 I2 — shared-objset snapshot / clone (C `dsl_dataset_clone_sync`)
// ─────────────────────────────────────────────────────────────────────
// The snapshot's and the clone's data objects are `sync_clone`d
// point-in-time copies of the head's (shared at the block level): a head
// COW write after the snapshot leaves the snapshot's frozen bytes intact,
// and a clone — whose objects were captured **from the snapshot's** —
// reads them, not the head's newer state (the `fs::copy` byte-copy bug
// this model replaces).

/// The level-0 block's DVA offset + logical birth for an arbitrary object
/// `obj` (the snapshot's and the clone's data objects are their own objects
/// in the shared objset, so this keys on the object id, not the zoid).
fn obj_block(zfs: &Zfs, obj: u64, blk: u64) -> (u64, u64) {
    let c = &zfs.inner;
    let os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        TXG,
        c.shared.exec.as_ref(),
    )
    .unwrap();
    let bp = os.dnode(obj).unwrap().block(0, blk).unwrap();
    (bp.blk_dva[0].offset, bp.birth_word[1])
}

/// A block's bytes through the objset read path for an arbitrary object `obj`
/// (the way a snapshot / clone read takes them, through its **own** object's
/// block map — the head's mapping is bypassed).
fn obj_block_bytes(zfs: &Zfs, obj: u64, blk: u64) -> Vec<u8> {
    let c = &zfs.inner;
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        TXG,
        c.shared.exec.as_ref(),
    )
    .unwrap();
    os.read(obj, blk, TXG, &c.shared.arc, c.shared.exec.as_ref())
        .unwrap()
}

#[test]
fn a_clone_sees_the_snapshot_data_even_after_the_head_modified() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());

    // Head: the pre-snapshot data.
    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data_old: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid, 0, &data_old, TXG, 100).unwrap();

    // Snapshot: consumes the gate's slot, then materializes the snapshot's
    // data objects — the point-in-time capture of the head's block map.
    let snap = zfs.snapshot_txg().unwrap();
    let snap_map = zfs.materialize_snapshot(snap).unwrap();
    assert_eq!(snap_map.len(), 1, "one data object (the file)");
    let (snap_zoid, snap_obj) = snap_map[0];
    assert_eq!(
        snap_zoid, zoid,
        "the head is identity: zoid is the data object"
    );
    let (shared_off, shared_birth) = obj_block(&zfs, snap_obj, 0);
    assert!(
        shared_birth <= snap.to_u64(),
        "the snapshot's block (birth {shared_birth}) is shared"
    );

    // Head continues after the snapshot: its overwrite COWs its own object
    // away from the shared block (I1), the snapshot's copy keeps the old
    // bytes (I2: the capture survives the re-pointing).
    let data_head: Vec<u8> = (0..4096u32).map(|i| ((i * 7) % 251) as u8).collect();
    zfs = zfs.with_snap_txg(snap);
    zfs.write(zoid, 0, &data_head, TXG, 100).unwrap();
    assert_eq!(
        zfs.read(zoid, 0, 4096, TXG).unwrap(),
        data_head,
        "the head sees its post-snapshot write"
    );
    assert_eq!(
        obj_block_bytes(&zfs, snap_obj, 0),
        data_old,
        "the snapshot object keeps the frozen bytes despite the head's COW"
    );

    // Clone: mounts the head's vdev (the shared objset) and materializes its
    // data objects from the **snapshot's** — not the head's current state (a
    // byte-copy clone would have picked up `data_head`; that is the bug the
    // shared-objset model removes).
    let mut base = reopen(&mem);
    let clone_map = base.materialize_clone(&snap_map, snap).unwrap();
    assert_eq!(clone_map.len(), 1);
    let (clone_zoid, clone_obj) = clone_map[0];
    assert_eq!(clone_zoid, zoid, "the clone keeps the snapshot's zoid key");
    assert_ne!(
        clone_obj, snap_obj,
        "the clone's object is a fresh allocation"
    );
    let mut clone = base.with_snap_txg(snap).with_clone_data_map(clone_map);
    assert!(clone.is_clone(), "the namespace is armed as a clone");

    // The clone reads the frozen snapshot data — **not** the head's newer
    // bytes (the S02 / S09 core, now with the COW guarantee).
    assert_eq!(
        clone.read(zoid, 0, 4096, TXG).unwrap(),
        data_old,
        "the clone sees the snapshot's frozen data, not the head's post-snapshot write"
    );

    // A clone write COWs the shared block (the gate is armed on the clone
    // too): the clone sees its own bytes, the shared block — the snapshot's
    // copy — is untouched at the block level, and the head keeps its own.
    let data_clone: Vec<u8> = (0..4096u32).map(|i| ((i * 11) % 251) as u8).collect();
    clone.write(zoid, 0, &data_clone, TXG, 100).unwrap();
    assert_eq!(
        clone.read(zoid, 0, 4096, TXG).unwrap(),
        data_clone,
        "the clone sees its own write"
    );
    let (clone_off, clone_birth) = obj_block(&clone, clone_obj, 0);
    assert_ne!(
        clone_off, shared_off,
        "the clone's write COW'd to a fresh allocation"
    );
    assert!(
        clone_birth > snap.to_u64(),
        "the clone's fresh block is born past the snapshot (birth {clone_birth} > snap {})",
        snap.to_u64()
    );
    assert_eq!(
        vdev_block_bytes(&mem, shared_off, 4096),
        data_old,
        "the origin's shared block is not re-allocated (block-level guarantee)"
    );
    assert_eq!(
        obj_block_bytes(&zfs, snap_obj, 0),
        data_old,
        "the snapshot object's bytes are intact"
    );
    assert_eq!(
        zfs.read(zoid, 0, 4096, TXG).unwrap(),
        data_head,
        "the head is untouched by the clone's write"
    );
}

#[test]
fn a_clone_write_cow_s_only_the_touched_block_and_keeps_the_others_shared() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());

    // Head: two blocks (7s, 9s).
    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"f", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let mut data_old: Vec<u8> = (0..4096).map(|_| 7u8).collect();
    data_old.extend((0..4096).map(|_| 9u8));
    zfs.write(zoid, 0, &data_old, TXG, 100).unwrap();

    let snap = zfs.snapshot_txg().unwrap();
    let snap_map = zfs.materialize_snapshot(snap).unwrap();
    let (snap_zoid, snap_obj) = snap_map[0];
    assert_eq!(snap_zoid, zoid);
    let (off0, birth0) = obj_block(&zfs, snap_obj, 0);
    let (off1, birth1) = obj_block(&zfs, snap_obj, 1);
    assert!(
        birth0 <= snap.to_u64() && birth1 <= snap.to_u64(),
        "both pre-snapshot blocks are shared"
    );

    // Head: overwrite block 0 only — it COWs to a fresh block; block 1
    // stays shared with the snapshot.
    let data_head0: Vec<u8> = (0..4096).map(|_| 13u8).collect();
    zfs = zfs.with_snap_txg(snap);
    zfs.write(zoid, 0, &data_head0, TXG, 100).unwrap();

    // Clone from the snapshot's objects.
    let mut base = reopen(&mem);
    let clone_map = base.materialize_clone(&snap_map, snap).unwrap();
    let (clone_zoid, clone_obj) = clone_map[0];
    assert_eq!(clone_zoid, zoid);
    let mut clone = base.with_snap_txg(snap).with_clone_data_map(clone_map);

    // Both blocks of the clone read the frozen snapshot data.
    assert_eq!(
        clone.read(zoid, 0, 8192, TXG).unwrap(),
        data_old,
        "the clone sees the snapshot's two blocks, not the head's block 0"
    );
    // The head sees its own block 0 and the (still shared) block 1.
    let mut head_view: Vec<u8> = data_head0;
    head_view.extend((0..4096).map(|_| 9u8));
    assert_eq!(
        zfs.read(zoid, 0, 8192, TXG).unwrap(),
        head_view,
        "the head sees its COW'd block 0 and the shared block 1"
    );

    // Clone: overwrite block 1 only — it COWs to a fresh block; block 0
    // stays shared with the snapshot.
    let data_clone1: Vec<u8> = (0..4096).map(|_| 17u8).collect();
    clone.write(zoid, 4096, &data_clone1, TXG, 100).unwrap();

    // Clone: [the shared old block 0, its own block 1].
    let mut clone_view: Vec<u8> = (0..4096).map(|_| 7u8).collect();
    clone_view.extend(data_clone1.iter().copied());
    assert_eq!(
        clone.read(zoid, 0, 8192, TXG).unwrap(),
        clone_view,
        "the clone keeps its shared block 0 and reads its own block 1"
    );

    // Block level: both shared blocks are untouched (the origin's bytes are
    // intact); the clone's block 0 still shares the snapshot's home, its
    // block 1 is a fresh allocation born past the snapshot.
    assert_eq!(
        vdev_block_bytes(&mem, off0, 4096),
        vec![7u8; 4096],
        "shared block 0 is not re-allocated"
    );
    assert_eq!(
        vdev_block_bytes(&mem, off1, 4096),
        vec![9u8; 4096],
        "shared block 1 is not re-allocated"
    );
    let (c_off0, _) = obj_block(&clone, clone_obj, 0);
    assert_eq!(
        c_off0, off0,
        "the clone's block 0 is still shared with the snapshot"
    );
    let (c_off1, c_birth1) = obj_block(&clone, clone_obj, 1);
    assert_ne!(
        c_off1, off1,
        "the clone's block 1 COW'd to a fresh allocation"
    );
    assert!(
        c_birth1 > snap.to_u64(),
        "the clone's block 1 is born past the snapshot (birth {c_birth1} > snap {})",
        snap.to_u64()
    );

    // The head is untouched by the clone's write.
    assert_eq!(
        zfs.read(zoid, 0, 8192, TXG).unwrap(),
        head_view,
        "the head's view is unchanged by the clone's COW"
    );
}
