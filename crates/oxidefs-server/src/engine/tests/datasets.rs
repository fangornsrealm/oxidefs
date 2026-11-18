// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: dataset verbs (snapshot / clone / promote / rename / volume).

use super::common::*;
use super::*;

/// A volume write is durable across a pool reopen: 4 KiB at offset 0,
/// a partial-block RMW mid-volume, and a hole read.
#[test]
pub(super) fn volume_write_read_roundtrip_survives_reopen() {
    let root = temp_root("eng_vol_rw");
    let root = root.path();
    let size = 1 << 20;

    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        let vol = pool
            .create_volume("disk", size, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
            .expect("volume");
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        pool.volume_write(&vol, 0, data.clone(), TXG)
            .expect("write 0");
        // A partial-block write (the RMW path), past the first read.
        let mid = vec![0xA5u8; 100];
        pool.volume_write(&vol, 8000, mid.clone(), TXG)
            .expect("write mid");
        // A hole reads zeros.
        let hole = pool.volume_read(&vol, 16384, 4096, TXG).expect("read hole");
        assert!(hole.iter().all(|b| *b == 0));
    }

    // Reopen: the writes must be on disk.
    let pool = Pool::open(root, "tank", TXG).expect("open");
    let vol = Volume::open(&pool.pool, "tank/disk").expect("vol open");
    let back = pool.volume_read(&vol, 0, 4096, TXG).expect("read back");
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    assert_eq!(back, data);
    let mid_back = pool.volume_read(&vol, 8000, 100, TXG).expect("mid back");
    assert_eq!(mid_back, vec![0xA5u8; 100]);
}

/// K5 round-trip: snapshot → clone (COW isolation) → promote → the
/// renamed snapshot + role swap — every step durable across a
/// `Pool::open` reopen (each CLI verb is a separate process over the
/// vdev file).
#[test]
pub(super) fn snapshot_clone_promote_roundtrip() {
    let root = temp_root("eng_k5_rt");
    let root = root.path();

    // Create the head + ZPL data.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
    }
    {
        let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"hello", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create file");
        zfs.write(f, 0, b"origin-data", TXG, FIXED_NOW)
            .expect("write");
    }

    // Snapshot (the verb errors: duplicate + missing head).
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.snapshot("data", "s1", TXG).expect("snapshot");
    assert_eq!(
        pool.snapshot("data", "s1", TXG).unwrap_err(),
        Error::AlreadyExists
    );
    assert_eq!(
        pool.snapshot("nope", "s1", TXG).unwrap_err(),
        Error::DatasetNotFound
    );
    let snap = pool.dataset("tank/data@s1").expect("snapshot row");
    assert_eq!(snap.prop_type(), "snapshot");

    // Clone: COW isolation — the clone owns its own ZPL vdev copy.
    pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
    assert!(zpl_vdev_path(root, "tank/cl1").is_file());
    let cl = pool.dataset("tank/cl1").expect("clone row");
    assert_eq!(cl.prop_origin(), "tank/data@s1");

    // A write to the clone must not touch the origin's bytes.
    {
        let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
        let zf = zc
            .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
            .expect("clone file");
        zc.write(zf, 0, b"clone-data", TXG, FIXED_NOW)
            .expect("write clone");
    }
    {
        let zo = zpl_mount(root, "tank/data", TXG).expect("mount origin");
        let fo = zo
            .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
            .expect("origin file");
        let got = zo.read(fo, 0, 4096, TXG).expect("read origin");
        assert_eq!(&got[..11], b"origin-data");
    }

    // A cloned snapshot refuses destruction (EBUSY).
    assert_eq!(
        pool.destroy_dataset("tank/data@s1", TXG, false, false)
            .unwrap_err(),
        Error::TemporarilyUnavailable
    );

    // Promote: the clone becomes the head; the snapshot is renamed.
    pool.promote("cl1", TXG).expect("promote");
    let new_head = pool.dataset("tank/cl1").expect("new head");
    assert_eq!(new_head.prop_origin(), "");
    let old_head = pool.dataset("tank/data").expect("old head");
    assert_eq!(old_head.prop_origin(), "tank/cl1@s1");
    assert!(
        pool.dataset("tank/data@s1").is_none(),
        "old snapshot name is gone"
    );
    assert!(
        pool.dataset("tank/cl1@s1").is_some(),
        "snapshot renamed to clone@tag"
    );

    // Durability: the promote + rename survive a reopen.
    {
        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        assert_eq!(pool.dataset("tank/cl1").expect("head").prop_origin(), "");
        assert_eq!(
            pool.dataset("tank/data").expect("old").prop_origin(),
            "tank/cl1@s1"
        );
        assert!(pool.dataset("tank/cl1@s1").is_some());
    }

    // Promote errors: non-clone, a snapshot name, a missing dataset.
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.create_dataset("plain", TXG).expect("plain");
    assert_eq!(pool.promote("plain", TXG).unwrap_err(), Error::NotSupported);
    assert_eq!(
        pool.promote("tank/cl1@s1", TXG).unwrap_err(),
        Error::NotSupported
    );
    assert_eq!(
        pool.promote("ghost", TXG).unwrap_err(),
        Error::DatasetNotFound
    );

    // Hold gate on the (renamed) snapshot; then the destroy sequence:
    // the clone ref drops when the old head goes, freeing the
    // snapshot, then the head.
    pool.hold("tank/cl1@s1", "keep", TXG).expect("hold snap");
    assert_eq!(
        pool.destroy_dataset("tank/cl1@s1", TXG, false, false)
            .unwrap_err(),
        Error::TemporarilyUnavailable
    );
    pool.release("tank/cl1@s1", "keep", TXG)
        .expect("release snap");
    pool.destroy_dataset("tank/data", TXG, false, false)
        .expect("destroy old head (drops the clone ref)");
    pool.destroy_dataset("tank/cl1@s1", TXG, false, false)
        .expect("destroy renamed snapshot");
    pool.destroy_dataset("tank/cl1", TXG, false, false)
        .expect("destroy new head");
    pool.destroy_dataset("tank/plain", TXG, false, false)
        .expect("destroy plain");

    let pool = Pool::open(root, "tank", TXG).expect("reopen");
    assert!(pool.dataset("tank/data").is_none());
    assert!(pool.dataset("tank/cl1").is_none());
    assert!(pool.dataset("tank/cl1@s1").is_none());
}

/// K5 I3: promote claims the clone's shared blocks — the data-plane half.
/// The clone's CM objects' shared blocks (born ≤ the snapshot gate) advance
/// their birth to the promote txg (ownership), with **no data movement**
/// (the DVA is unchanged); the old head (now a clone) and the promoted head
/// both read the shared bytes unchanged.
#[test]
pub(super) fn promote_claims_the_clones_shared_blocks() {
    let root = temp_root("eng_k5_i3_claim");
    let root = root.path();

    // Head + data (the shared block is the file's block 0).
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
    }
    let file_zoid: u64;
    {
        let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"hello", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create file");
        file_zoid = f;
        zfs.write(f, 0, b"origin-data", TXG, FIXED_NOW)
            .expect("write");
    }

    // Snapshot + clone (the clone's CM object shares the file's block 0).
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.snapshot("data", "s1", TXG).expect("snapshot");
    pool.clone("tank/data@s1", "cl1", TXG).expect("clone");

    // The clone's CM object for the file (from its descriptor).
    let sc = read_sidecar(&zpl_vdev_path(root, "tank/cl1"))
        .expect("read clone descriptor")
        .expect("a descriptor");
    let cm_obj = sc
        .map
        .iter()
        .find(|&&(z, _)| z == file_zoid)
        .map(|&(_, o)| o)
        .expect("the file's CM object");

    // The shared block, before the promote: a real DVA, born ≤ the gate.
    let (birth_before, dva_before) = {
        let zfs = zpl_mount(root, "tank/data", TXG).expect("mount holder");
        let p = zfs.block_probe(cm_obj, 0, TXG).expect("probe");
        let _sb = zfs.close();
        p
    };
    assert!(dva_before != 0, "the file's block is allocated");
    assert!(
        birth_before <= sc.gate,
        "the block is shared (birth ≤ the snapshot gate)"
    );

    // Promote at a later txg: the claim advances the shared block's birth to
    // the promote txg, with no data movement.
    let promote_txg = Txg::from_u64(100);
    pool.promote("cl1", promote_txg).expect("promote");

    let (birth_after, dva_after) = {
        let zfs = zpl_mount(root, "tank/data", TXG).expect("mount holder");
        let p = zfs.block_probe(cm_obj, 0, TXG).expect("probe");
        let _sb = zfs.close();
        p
    };
    assert_eq!(
        dva_after, dva_before,
        "no data movement — the DVA is unchanged"
    );
    assert_eq!(
        birth_after,
        promote_txg.to_u64(),
        "the shared block's birth advanced to the promote txg"
    );

    // The old head (now a clone) and the promoted head both read the shared
    // bytes unchanged.
    {
        let zo = zpl_mount(root, "tank/data", TXG).expect("mount old head");
        let fo = zo
            .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
            .expect("old head file");
        let got = zo.read(fo, 0, 4096, TXG).expect("read old head");
        assert_eq!(&got[..11], b"origin-data");
    }
    {
        let zc = zpl_mount(root, "tank/cl1", TXG).expect("mount promoted head");
        let fc = zc
            .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
            .expect("promoted head file");
        let got = zc.read(fc, 0, 4096, TXG).expect("read promoted head");
        assert_eq!(&got[..11], b"origin-data");
    }

    // Durability: the claim (the advanced birth, the same DVA) survives a
    // reopen.
    {
        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        let zfs = zpl_mount(root, "tank/data", TXG).expect("mount holder");
        let (birth_reopen, dva_reopen) = zfs.block_probe(cm_obj, 0, TXG).expect("probe");
        let _sb = zfs.close();
        assert_eq!(dva_reopen, dva_before, "the DVA is durable");
        assert_eq!(
            birth_reopen,
            promote_txg.to_u64(),
            "the advanced birth is durable"
        );
        drop(pool);
    }
}

/// K5 I0-A wiring pin: the snapshot's `ds_creation_txg` is the head's own
/// txg slot (the COW birth gate's source of truth, `14.17` §2 G0) — consumed
/// from the head's zfsfs counter (which advances past it and persists
/// across a reopen), **not** the caller's `TXG`. A head without a zfsfs vdev
/// (a registry-only dataset) keeps the caller's txg — the graceful fallback.
#[test]
pub(super) fn snapshot_consumes_the_heads_txg_slot() {
    let root = temp_root("eng_k5_i0a");
    let root = root.path();

    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("plain", TXG)
            .expect("create plain (registry-only)");
    }
    {
        let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("format");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("file");
        // Takes the head's first slot (the counter starts there).
        zfs.write(f, 0, b"pre-snap", TXG, FIXED_NOW).expect("write");
    }

    // The snapshot consumes the head's NEXT slot — strictly past the
    // pre-snapshot write's (not the caller's `TXG`).
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.snapshot("data", "s1", TXG).expect("snapshot");
    let snap1 = pool.create_txg("tank/data@s1").expect("snap1 createtxg");
    assert_eq!(
        snap1, 2,
        "the snapshot takes the head's next slot (the write took 1)"
    );

    // A registry-only head (no zfsfs vdev) keeps the caller's txg.
    pool.snapshot("plain", "s1", TXG).expect("snapshot plain");
    assert_eq!(
        pool.create_txg("tank/plain@s1").expect("plain createtxg"),
        TXG.to_u64(),
        "no zfsfs vdev → the caller's txg (the graceful fallback)"
    );

    // The counter advance is durable: after a reopen, the next snapshot
    // takes a strictly later slot (no restart at the caller's txg).
    drop(pool);
    let mut pool = Pool::open(root, "tank", TXG).expect("reopen");
    pool.snapshot("data", "s2", TXG).expect("snapshot 2");
    let snap2 = pool.create_txg("tank/data@s2").expect("snap2 createtxg");
    assert!(
        snap2 > snap1,
        "the counter continues past the first snapshot ({snap2} > {snap1})"
    );
}

/// K4 D05: rename the head (C `zfs rename` → `dsl_dir_rename`) — the
/// head's snapshots and descendants follow, siblings are untouched, the
/// no-op (identical names) succeeds, the gate set refuses (missing
/// source, snapshot source, descendant / snapshot / cross-pool target,
/// pool root, existing target) — and the rename set survives a reopen.
#[test]
pub(super) fn rename_head_subtree_follows() {
    let root = temp_root("eng_d05_rename");
    let root = root.path();

    // Tree: data, data/child, data@s1, and a sibling that must survive.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("data");
        pool.create_dataset("data/child", TXG).expect("child");
        pool.snapshot("data", "s1", TXG).expect("snapshot");
        pool.create_dataset("other", TXG).expect("sibling");
    }

    // No-op (C `zfs_rename`'s strcmp gate).
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.rename("tank/data", "tank/data", TXG)
        .expect("no-op rename");

    // Rename: head + child + snapshot follow; the old names are gone.
    pool.rename("tank/data", "tank/data2", TXG).expect("rename");
    assert!(pool.dataset("tank/data").is_none(), "old head gone");
    assert!(pool.dataset("tank/data/child").is_none(), "old child gone");
    assert!(pool.dataset("tank/data@s1").is_none(), "old snapshot gone");
    assert_eq!(
        pool.dataset("tank/data2").expect("new head").prop_type(),
        "filesystem"
    );
    assert!(pool.dataset("tank/data2/child").is_some(), "child followed");
    assert!(pool.dataset("tank/data2@s1").is_some(), "snapshot followed");
    assert!(pool.dataset("tank/other").is_some(), "sibling untouched");

    // Durability: the rename set survives a reopen.
    {
        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        assert!(pool.dataset("tank/data2").is_some());
        assert!(pool.dataset("tank/data2/child").is_some());
        assert!(pool.dataset("tank/data2@s1").is_some());
        assert!(pool.dataset("tank/data").is_none());
    }

    // The DSL op's gate set (self-contained — the CLI pre-gates map
    // these onto the C wording).
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    assert_eq!(
        pool.rename("tank/ghost", "tank/x", TXG).unwrap_err(),
        Error::DatasetNotFound
    );
    assert_eq!(
        pool.rename("tank/data2@s1", "tank/data2@s2", TXG)
            .unwrap_err(),
        Error::NotSupported
    );
    assert_eq!(
        pool.rename("tank/data2", "tank/data2/child2", TXG)
            .unwrap_err(),
        Error::InvalidArgument
    );
    assert_eq!(
        pool.rename("tank/data2", "tank/data2@s2", TXG).unwrap_err(),
        Error::InvalidArgument
    );
    assert_eq!(
        pool.rename("tank", "tank/renamed", TXG).unwrap_err(),
        Error::InvalidArgument
    );
    // A cross-pool target's parent does not exist in this pool.
    assert_eq!(
        pool.rename("tank/data2", "otherpool/data2", TXG)
            .unwrap_err(),
        Error::DatasetNotFound
    );
    // The target already exists (C `dsl_dir_rename_check`'s EEXIST).
    assert_eq!(
        pool.rename("tank/data2", "tank/other", TXG).unwrap_err(),
        Error::AlreadyExists
    );
}
