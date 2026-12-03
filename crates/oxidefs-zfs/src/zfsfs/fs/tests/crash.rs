// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: crash-reopen effects (ZIL replay, the init / mount round-trips).

use super::common::*;
use super::*;

#[test]
pub(super) fn init_then_mount_roundtrip() {
    let mem = fresh_mem();
    let zfs = make_fs(mem.clone());
    let st = zfs.getattr(ZFS_ROOT_OBJECT, TXG).unwrap();
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR);
    let fs = zfs.statfs();
    assert_eq!(fs.f_bsize, ZFS_DATASET_BLOCKSIZE);
    assert!(fs.f_blocks > 0);
    drop(zfs);
    let zfs2 = reopen(&mem);
    let st2 = zfs2.getattr(ZFS_ROOT_OBJECT, TXG).unwrap();
    assert_eq!(st2.st_mode & S_IFMT, S_IFDIR);
}

#[test]
pub(super) fn init_then_mount_objset_over_provided_sb_roundtrip() {
    // I1 (K9 G3.3): the "mount over a provided `(sb, os_id)`" mechanism the
    // in-pool path depends on. `Zfs::init` creates the dataset and `close()`
    // hands back the pool superblock; `Zfs::mount_objset` re-opens the
    // dataset over that *provided* superblock + objset id (here objset 1,
    // the standalone-vdev case) on a *second* executor over the same
    // shared device, without re-reading the superblock from the vdev.
    let mem = fresh_mem();
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"objset", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    // Hand-off: close gives back the pool superblock (the provided `sb`).
    let (sb, _reg) = zfs.close();

    // Re-open over the *provided* superblock + objset id (objset 1), a
    // second executor over the same shared device.
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    let zfs2 = Zfs::mount_objset(arc, exec, sb, 1, TXG).unwrap();
    let zoid2 = zfs2.lookup(root, b"objset", TXG).unwrap();
    assert_eq!(zoid2, zoid);
    let got = zfs2.read(zoid2, 0, 4096, TXG).unwrap();
    assert_eq!(got, data);
    let st = zfs2.getattr(zoid2, TXG).unwrap();
    assert_eq!(st.st_size, 4096);
    assert_eq!(st.st_mode & S_IFMT, S_IFREG);
}

#[test]
pub(super) fn write_survives_multi_mount_replay() {
    // Regression (D04): a write committed in one mount must survive a
    // remount that ZIL-replays it, even when the replay path frees blocks
    // back into the shared allocator and a later mount reuses them. This
    // exercises the `DmuSpace::alloc` split path (see
    // `dmu::space::tests::split_does_not_double_allocate`).
    let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();
    let mem = fresh_mem();
    // process 1: init + mkdir + create.
    {
        let mut zfs = make_fs(mem.clone());
        let dir = zfs
            .mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, 100, 0, 0, 0o755)
            .unwrap();
        zfs.create(dir, b"f1", TXG, 100, 0, 0, 0o644).unwrap();
        drop(zfs);
    }
    // process 2: write dir/f1.
    {
        let mut zfs = reopen(&mem);
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).unwrap();
        let f1 = zfs.lookup(dir, b"f1", TXG).unwrap();
        zfs.write(f1, 0, &data, TXG, 100).unwrap();
        drop(zfs);
    }
    // process 3: read dir/f1 (the crash-replay boundary).
    let zfs = reopen(&mem);
    let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).unwrap();
    let f1 = zfs.lookup(dir, b"f1", TXG).unwrap();
    let got = zfs.read(f1, 0, 512, TXG).unwrap();
    assert_eq!(got, data);
}

#[test]
pub(super) fn sync_reclaims_lwb_then_remount_is_a_noop() {
    // P0.2 (the txg-sync hook, C `zil_sync` + `zil_clean` from the
    // objset's sync path): `write` crash-cleans its own log (the data is
    // already durable, so the pool is left ZIL-clean); the dirty log this
    // test reclaims therefore comes from the `commit_op` path (`truncate`
    // commits without cleaning). After `sync` the synced log blocks are
    // freed back to the pool and the header is persisted clean — so a
    // crash + remount (the open path's `Zilog::reset`) replays nothing,
    // and the data the synced records described is present.
    let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();
    let mem = fresh_mem();
    {
        let mut zfs = make_fs(mem.clone());
        let zoid = zfs
            .create(ZFS_ROOT_OBJECT, b"file", TXG, 100, 0, 0, 0o644)
            .unwrap();
        zfs.write(zoid, 0, &data, TXG, 100).unwrap();
        assert!(
            zfs.inner.zil.header.log().is_hole(),
            "write leaves the pool ZIL-clean (crash-cleaned)"
        );
        // `truncate` (the `commit_op` path) commits without cleaning —
        // the dirty log the `sync` below reclaims. (A fresh txg: after
        // `write`'s `sync(TXG)` the txg-1 slot is already synced, and a
        // synced txg's itx can't re-enter the commit list — the C txg
        // lifecycle — so the truncate lands on txg 2.)
        zfs.truncate(zoid, 1024, Txg::from_u64(2)).unwrap();
        assert!(
            !zfs.inner.zil.header.log().is_hole(),
            "truncate committed a log block"
        );
        let free_after_truncate = zfs.inner.sb.free_space();
        zfs.sync(Txg::from_u64(2)).unwrap();
        let free_after_sync = zfs.inner.sb.free_space();
        assert!(
            free_after_sync > free_after_truncate,
            "sync + clean frees the synced log blocks"
        );
        assert!(
            zfs.inner.zil.header.log().is_hole(),
            "clean re-pointed the chain at a hole"
        );
        drop(zfs); // crash — after a clean sync
    }
    // Remount: the open path finds nothing to replay; the data is there.
    let zfs = reopen(&mem);
    let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"file", TXG).unwrap();
    assert_eq!(zfs.read(zoid, 0, 512, TXG).unwrap(), data);
}

// -- P0.3 (D04 fsync end-to-end, single + mirror) ----------------------

#[test]
pub(super) fn set_projid_survives_crash_reopen() {
    let mem = fresh_mem();
    {
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"persist", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
        zfs.set_projid(zoid, 7, TXG).unwrap();
        drop(zfs); // crash
    }
    // Remount: the projid is durable via the record write (not a ZIL
    // replay), and the rest of the record (size) is intact.
    let zfs = reopen(&mem);
    let zoid = zfs.lookup(ZFS_ROOT_OBJECT, b"persist", TXG).unwrap();
    assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 7);
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
}

// -- P1.7 quota introspection (D10: `zfs userspace` / `groupspace`) ----

/// A record whose `lrc_reclen` is valid against the 32-byte common header
/// but below its type's on-disk size (a torn log write, a bit-flip) must
/// be reported as a replay error — not panic. Before the guard in
/// `ZfsReplay::apply`, each branch parsed the short record through
/// `pod_from_bytes` (an `assert!(len >= size_of::<T>())`) and sliced it
/// for the trailing name(s) (`&lr[prefix..]`); both panicked on a short
/// record — a kernel oops on a storage path. The guard now turns each into
/// the tolerated `Error::Io` (the C `zil_replay_error` path: the walk
/// records the EIO and stops the replay, the open succeeds).
#[test]
pub(super) fn corrupt_short_record_is_error_not_panic() {
    let mem = fresh_mem();
    let zfs = make_fs(mem);
    let shared = zfs.inner.shared.as_ref();
    // `Lr::SIZE` (32) <= len < the per-type size: the replay walk admits
    // such a record (it only bounds-checks against the common header), so
    // it reaches `apply` — where the pre-fix parse/name-slice would panic.
    let short = vec![0u8; Lr::SIZE + 4]; // 36 bytes: > header (32), < every record type
    for (txtype, type_size) in [
        (TX_CREATE, LrCreate::SIZE),
        (TX_REMOVE, LrRemove::SIZE),
        (TX_RENAME, LrRename::SIZE),
        (TX_SETATTR, LrSetattr::SIZE),
    ] {
        assert!(
            short.len() < type_size,
            "test precondition: the short record must be below the type size"
        );
        // Must be a tolerated error, never a panic.
        let res = ZfsReplay::apply(shared, txtype, &short, None);
        assert!(matches!(res, Err(Error::Io)), "txtype {txtype}");
    }
}

#[test]
pub(super) fn create_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs
        .create(root, b"crashfile", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data = vec![0xABu8; 1024];
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    // "crash": drop the dataset; the device survives.
    drop(zfs);
    // Reopen (crash-replays the ZIL, idempotently).
    let zfs2 = reopen(&mem);
    assert_eq!(zfs2.lookup(root, b"crashfile", TXG).unwrap(), zoid);
    let got = zfs2.read(zoid, 0, 1024, TXG).unwrap();
    assert_eq!(got, data);
}

#[test]
pub(super) fn mkdir_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let dir = zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
    // "crash": drop the dataset; the device survives.
    drop(zfs);
    // Reopen (crash-replays the ZIL, idempotently).
    let zfs2 = reopen(&mem);
    assert_eq!(zfs2.lookup(root, b"sub", TXG).unwrap(), dir);
    let st = zfs2.getattr(dir, TXG).unwrap();
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR);
}

#[test]
pub(super) fn unlink_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"victim", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.unlink(root, b"victim", TXG).unwrap();
    drop(zfs);
    let zfs2 = reopen(&mem);
    // The name is gone and the zoid is no longer resolvable.
    assert!(zfs2.lookup(root, b"victim", TXG).is_err());
    assert!(zfs2.getattr(zoid, TXG).is_err());
}

#[test]
pub(super) fn rename_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let dir = zfs.mkdir(root, b"rd", TXG, 100, 0, 0, 0o755).unwrap();
    let zoid = zfs.create(dir, b"old", TXG, 100, 0, 0, 0o644).unwrap();
    let data = vec![0xC3u8; 512];
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    zfs.rename(dir, b"old", dir, b"new", TXG).unwrap();
    drop(zfs);
    let zfs2 = reopen(&mem);
    let dir2 = zfs2.lookup(root, b"rd", TXG).unwrap();
    // The new name resolves to the same zoid; the old name is gone.
    assert_eq!(zfs2.lookup(dir2, b"new", TXG).unwrap(), zoid);
    assert!(zfs2.lookup(dir2, b"old", TXG).is_err());
    let got = zfs2.read(zoid, 0, 512, TXG).unwrap();
    assert_eq!(got, data);
}

#[test]
pub(super) fn truncate_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"trunc", TXG, 100, 0, 0, 0o644).unwrap();
    let data = vec![0x5Au8; 4096];
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    // Shrink to 1024; the retained prefix must survive the replay.
    zfs.truncate(zoid, 1024, TXG).unwrap();
    drop(zfs);
    let zfs2 = reopen(&mem);
    let st = zfs2.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_size, 1024);
    let got = zfs2.read(zoid, 0, 1024, TXG).unwrap();
    assert_eq!(got.len(), 1024);
    assert!(got.iter().all(|&b| b == 0x5A));
}

#[test]
pub(super) fn setattr_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"mode", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.setattr(zoid, ZFS_SET_MODE, 0o600, 0, 0, 0, 0, 0, TXG, 200)
        .unwrap();
    drop(zfs);
    let zfs2 = reopen(&mem);
    let st = zfs2.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_mode & 0o777, 0o600);
}

#[test]
pub(super) fn setattr_chmod_utime_semantics_match_c() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"ts", TXG, 100, 0, 0, 0o644).unwrap();

    // C `zfs_vnops.c` `zfs_setattr` chmod: the permission bits are replaced
    // (the `S_IFMT` type bits preserved), ctime → now, atime/mtime untouched.
    let before = zfs.getattr(zoid, TXG).unwrap();
    zfs.setattr(zoid, ZFS_SET_MODE, 0o640, 0, 0, 0, 0, 0, TXG, 200)
        .unwrap();
    let st = zfs.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_mode & S_IFMT, S_IFREG);
    assert_eq!(st.st_mode & 0o777, 0o640);
    assert_eq!(st.st_ctime, 200, "chmod bumps ctime to now");
    assert_eq!(st.st_mtime, before.st_mtime, "chmod must not touch mtime");

    // C utime (`touch -d`: atime + mtime → the given value, ctime → now).
    zfs.setattr(
        zoid,
        ZFS_SET_ATIME | ZFS_SET_MTIME,
        0,
        0,
        0,
        0,
        1_577_836_800,
        1_577_836_800,
        TXG,
        300,
    )
    .unwrap();
    let st = zfs.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_atime, 1_577_836_800);
    assert_eq!(st.st_mtime, 1_577_836_800);
    assert_eq!(st.st_ctime, 300, "utime bumps ctime to now");
    assert_eq!(st.st_mode & 0o777, 0o640, "utime must not touch the mode");
}

#[test]
pub(super) fn link_then_crash_reopen_effect_holds() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs
        .create(root, b"crashsrc", TXG, 100, 0, 0, 0o644)
        .unwrap();
    let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    zfs.link(root, b"crashsrc", root, b"crashdst", TXG).unwrap();
    // "crash": drop the dataset; the device survives.
    drop(zfs);
    // Reopen (crash-replays the ZIL, idempotently).
    let zfs2 = reopen(&mem);
    assert_eq!(zfs2.lookup(root, b"crashsrc", TXG).unwrap(), zoid);
    assert_eq!(zfs2.lookup(root, b"crashdst", TXG).unwrap(), zoid);
    assert_eq!(zfs2.getattr(zoid, TXG).unwrap().st_nlink, 2);
    assert_eq!(zfs2.read(zoid, 0, 1024, TXG).unwrap(), data);
}
