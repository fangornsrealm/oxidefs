// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: ZPL I/O (crash-replay, in-pool mounts, accounting).

use super::common::*;
use super::*;

/// ZPL: init → ops → crash (drop) → remount (ZIL replay) → every
/// effect holds (mkdir / create / write / rename / unlink).
#[test]
pub(super) fn zpl_ops_survive_crash_and_replay() {
    let root = temp_root("eng_zpl_replay");
    let root = root.path();

    {
        let mut zfs = zpl_create(root, "fs1", VDEV_SIZE, TXG).expect("zpl create");
        let txg = TXG;
        let root_obj = ZFS_ROOT_OBJECT;
        let dir = zfs
            .mkdir(root_obj, b"dir", txg, FIXED_NOW, 0, 0, 0o755)
            .expect("mkdir");
        let file = zfs
            .create(dir, b"file", txg, FIXED_NOW, 0, 0, 0o644)
            .expect("create");
        let data: Vec<u8> = (0..4096).map(|i| (i % 127) as u8).collect();
        let newsize = zfs.write(file, 0, &data, txg, FIXED_NOW).expect("write");
        assert_eq!(newsize, data.len() as u64);
        zfs.unlink(root_obj, b"gone", txg)
            .expect_err("unlink of a missing file fails");
        // rename dir/file → dir/file2, then drop without fsync/close:
        // the ZIL must replay the rename on remount.
        zfs.rename(dir, b"file", dir, b"file2", txg)
            .expect("rename");
        // Crash: drop without `close()`.
    }

    let zfs = zpl_mount(root, "fs1", TXG).expect("zpl remount");
    let txg = TXG;
    let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", txg).expect("dir holds");
    let file2 = zfs.lookup(dir, b"file2", txg).expect("renamed file holds");
    let back = zfs.read(file2, 0, 4096, txg).expect("read back");
    let data: Vec<u8> = (0..4096).map(|i| (i % 127) as u8).collect();
    assert_eq!(back, data);
    // The old name must be gone (the replay renamed, not copied).
    assert!(zfs.lookup(dir, b"file", txg).is_err());
    // readdir sees exactly the one entry (the renamed file).
    let entries = zfs.readdir(dir, txg).expect("readdir");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "file2");
    // The root sees exactly the one directory.
    let root_entries = zfs.readdir(ZFS_ROOT_OBJECT, txg).expect("root readdir");
    assert_eq!(root_entries.len(), 1);
    assert_eq!(root_entries[0].0, "dir");
    // statfs works on the remounted dataset.
    let st = zfs.statfs();
    assert!(st.f_blocks > 0);
}

/// The `ofs fs` CLI sequence (each sub-command a separate process):
/// format → mkdir → create → mkdir → write(4 KiB) → read across the
/// crash-replay boundary.
#[test]
pub(super) fn zpl_cli_sequence_write_survives() {
    let root = temp_root("eng_zpl_cli");
    let root = root.path();
    let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();

    // process: format.
    {
        let _zfs = zpl_create(root, "d2", VDEV_SIZE, TXG).expect("format");
    }
    // process: mkdir dir.
    {
        let mut zfs = zpl_mount(root, "d2", TXG).expect("mount mkdir");
        zfs.mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, FIXED_NOW, 0, 0, 0o755)
            .expect("mkdir");
    }
    // process: create dir/f1.
    {
        let mut zfs = zpl_mount(root, "d2", TXG).expect("mount create");
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
        zfs.create(dir, b"f1", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create");
    }
    // process: write dir/f1.
    {
        let mut zfs = zpl_mount(root, "d2", TXG).expect("mount write");
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
        let f1 = zfs.lookup(dir, b"f1", TXG).expect("f1");
        zfs.write(f1, 0, &data, TXG, FIXED_NOW).expect("write");
    }
    // process: read dir/f1 (the crash-replay boundary).
    let zfs = zpl_mount(root, "d2", TXG).expect("mount read");
    let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
    let f1 = zfs.lookup(dir, b"f1", TXG).expect("f1");
    let back = zfs.read(f1, 0, data.len() as u64, TXG).expect("read");
    assert_eq!(back, data);
}

/// D10 project-id round-trip through the engine facade: set > get >
/// remount > get, mirroring the `ofs project -s/-g` CLI (which routes to
/// the same `Zfs::set_projid`/`get_projid`).
#[test]
pub(super) fn zpl_project_id_survives_remount() {
    let root = temp_root("eng_zpl_projid");
    let root = root.path();

    {
        let mut zfs = zpl_create(root, "proj", VDEV_SIZE, TXG).expect("zpl create");
        let file = zfs
            .create(ZFS_ROOT_OBJECT, b"file", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create");
        assert_eq!(zfs.get_projid(file, TXG).expect("get unset"), 0);
        zfs.set_projid(file, 42, TXG).expect("set projid");
        assert_eq!(zfs.get_projid(file, TXG).expect("get set"), 42);
    }

    let zfs = zpl_mount(root, "proj", TXG).expect("zpl remount");
    let file = zfs
        .lookup(ZFS_ROOT_OBJECT, b"file", TXG)
        .expect("file holds");
    assert_eq!(zfs.get_projid(file, TXG).expect("get after remount"), 42);

    // `0` clears it (C `ZFS_DEFAULT_PROJID` / unset).
    let mut zfs = zpl_mount(root, "proj", TXG).expect("zpl remount 2");
    let file = zfs
        .lookup(ZFS_ROOT_OBJECT, b"file", TXG)
        .expect("file holds 2");
    zfs.set_projid(file, 0, TXG).expect("clear projid");
    assert_eq!(zfs.get_projid(file, TXG).expect("get cleared"), 0);
}

/// `resolve_path` walks from the root and refuses parent traversal.
#[test]
pub(super) fn resolve_path_walks_from_root() {
    let root = temp_root("eng_zpl_path");
    let root = root.path();
    let mut zfs = zpl_create(root, "fs2", VDEV_SIZE, TXG).expect("zpl create");
    let dir = zfs
        .mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, FIXED_NOW, 0, 0, 0o755)
        .expect("mkdir");
    let file = zfs
        .create(dir, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
        .expect("create");

    assert_eq!(resolve_path(&zfs, "/", TXG).expect("root"), ZFS_ROOT_OBJECT);
    assert_eq!(resolve_path(&zfs, "/dir", TXG).expect("dir"), dir);
    assert_eq!(resolve_path(&zfs, "/dir/f", TXG).expect("file"), file);
    assert_eq!(resolve_path(&zfs, "dir/f", TXG).expect("relative"), file);
    assert_eq!(
        resolve_path(&zfs, "/missing", TXG).unwrap_err(),
        Error::NotFound
    );
    assert_eq!(
        resolve_path(&zfs, "/../etc", TXG).unwrap_err(),
        Error::NotSupported
    );
}

/// The clone's ZPL data plane: a failed clone rolls the vdev copy
/// back; a successful clone copies the head's vdev; destroying the
/// clone removes the copy (the origin's vdev is untouched).
#[test]
pub(super) fn clone_destroy_removes_zpl_vdev() {
    let root = temp_root("eng_k5_zpl");
    let root = root.path();

    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("data");
    }
    {
        let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("format");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"x", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("file");
        zfs.write(f, 0, b"payload", TXG, FIXED_NOW).expect("write");
    }

    let clone_vdev = zpl_vdev_path(root, "tank/cl1");
    let mut pool = Pool::open(root, "tank", TXG).expect("open");

    // Failed clones: the (partially copied) vdev must be rolled back,
    // and the registry must have no `cl1`.
    assert_eq!(
        pool.clone("tank/data@missing", "cl1", TXG).unwrap_err(),
        Error::DatasetNotFound
    );
    assert!(!clone_vdev.is_file(), "failed clone leaves no vdev copy");
    assert_eq!(
        pool.clone("tank/data", "cl1", TXG).unwrap_err(),
        Error::NotSupported
    );
    assert!(
        !clone_vdev.is_file(),
        "non-snapshot origin leaves no vdev copy"
    );
    assert_eq!(
        pool.clone("tank/data@nope", "data", TXG).unwrap_err(),
        Error::AlreadyExists
    );
    assert_eq!(
        pool.clone("tank/data@nope", "ghost/cl1", TXG).unwrap_err(),
        Error::DatasetNotFound
    );

    // The successful clone: the vdev is copied and COW-separated.
    pool.snapshot("data", "s1", TXG).expect("snap");
    pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
    assert!(clone_vdev.is_file());
    {
        let zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
        let zf = zc.lookup(ZFS_ROOT_OBJECT, b"x", TXG).expect("file");
        let got = zc.read(zf, 0, 64, TXG).expect("read");
        assert_eq!(&got[..7], b"payload");
    }

    // Destroying the clone removes its vdev file (the origin keeps
    // its own).
    pool.destroy_dataset("tank/cl1", TXG, false, false)
        .expect("destroy clone");
    assert!(!clone_vdev.is_file());
    assert!(zpl_vdev_path(root, "tank/data").is_file());
}

// -- K6-10: engine send / receive verbs ---------------------------------

/// K5 D3.3/D3.4 end-to-end: ZPL writes / unlinks keep the pool's
/// `used` / `refer` live (each CLI verb a separate process over the
/// vdev files), and a clone's born block charges the **clone's own**
/// dir with the origin head untouched (C `dsl_dataset_apply_deltas`
/// → `dsl_dir_diduse_transfer_space`; the MVP does not model the
/// `refreservation` charge/consume that C rides on `usedrefreserv`).
#[test]
pub(super) fn zpl_writes_keep_pool_accounting_clone_charges_own_dir() {
    let root = temp_root("eng_k5_space");
    let root = root.path();

    // CLI 1: pool + head dataset.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
    }
    // CLI 2: format the head's ZPL.
    let _zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
    drop(_zfs);

    // CLI 3: mount + write (the mount wires the space sink).
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount head");
        let f = zfs
            .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create f");
        zfs.write(f, 0, &[7u8; 4096], TXG, FIXED_NOW)
            .expect("write f");
    }

    // CLI 4: reopen — the head's used / refer grew by the write
    // (asserted as deltas: the setup dirties non-zero space).
    let pool = Pool::open(root, "tank", TXG).expect("open after head write");
    let head = pool.dataset("tank/data").expect("head");
    assert_eq!(head.prop_refer(), 4096, "the head's referenced grew");
    assert_eq!(head.prop_used(), 4096, "the head's used grew");
    assert_eq!(
        head.prop_usedrefreserv(),
        0,
        "no refreservation is modeled in the MVP"
    );
    drop(pool);

    // CLI 5: snapshot + clone (C: no used charge at clone time).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open for snapshot");
        pool.snapshot("data", "s1", TXG).expect("snapshot");
        pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
    }
    let pool = Pool::open(root, "tank", TXG).expect("open after clone");
    let clone_refer_before = pool.dataset("tank/cl1").expect("clone").prop_refer();
    let clone_used_before = pool.dataset("tank/cl1").expect("clone").prop_used();
    let head_used_before = pool.dataset("tank/data").expect("head").prop_used();
    let head_refr_before = pool
        .dataset("tank/data")
        .expect("head")
        .prop_usedrefreserv();
    assert_eq!(clone_refer_before, 0, "a fresh clone has no referenced");
    drop(pool);

    // CLI 6: mount the clone + write a NEW file (a new hole slot —
    // the charge point; an in-place rewrite of an inherited block
    // is not a new allocation). The C model charges the clone's own
    // dir; the origin head must be untouched.
    {
        let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
        let g = zc
            .create(ZFS_ROOT_OBJECT, b"g", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create g");
        zc.write(g, 0, &[9u8; 4096], TXG, FIXED_NOW)
            .expect("write g");
    }

    let pool = Pool::open(root, "tank", TXG).expect("open after clone write");
    let clone = pool.dataset("tank/cl1").expect("clone");
    assert_eq!(clone.prop_refer(), 4096, "the clone's referenced grew");
    assert_eq!(
        clone.prop_used(),
        clone_used_before + 4096,
        "the clone's own used grew (C model)"
    );
    let head = pool.dataset("tank/data").expect("head");
    assert_eq!(
        head.prop_used(),
        head_used_before,
        "the origin head's used is untouched"
    );
    assert_eq!(
        head.prop_usedrefreserv(),
        head_refr_before,
        "the origin head's usedrefreserv is untouched"
    );
    drop(pool);

    // CLI 7: the release leg — unlinking the clone's file releases
    // the clone's own used (the head stays untouched).
    {
        let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("remount clone");
        zc.unlink(ZFS_ROOT_OBJECT, b"g", TXG).expect("unlink g");
    }

    let pool = Pool::open(root, "tank", TXG).expect("open after clone unlink");
    let clone = pool.dataset("tank/cl1").expect("clone");
    assert_eq!(clone.prop_refer(), 0, "the clone's referenced released");
    assert_eq!(
        clone.prop_used(),
        clone_used_before,
        "the clone's own used released"
    );
    let head = pool.dataset("tank/data").expect("head");
    assert_eq!(
        head.prop_used(),
        head_used_before,
        "the head is still untouched"
    );
}

/// K9 G3.3 follow-up — the A→B front-end data plane end to end over a
/// **live C pool**: `SpaPool::create` + `zfs create tank/data` lay down
/// the C layout (the golden ZPL dataset shape — the master node's
/// micro-ZAP `ROOT → 34`, a fresh root dir with **no child ZAP**),
/// then `zpl_mount_in_pool` + `create` + `write` + `commit` (adopt +
/// sync), and a re-import reads the file back byte-exact. The C
/// translation (I2/I3) drives the in-pool dataset: the root is
/// discovered from the master node (not the zfsfs convention 2), the
/// first create lazily seeds the empty root's child ZAP, and the write
/// is C-visible after the commit (re-importable).
#[test]
pub(super) fn zpl_mount_in_pool_writes_are_c_visible_after_reimport() {
    let root = temp_root("eng_zpl_inpool");
    let root = root.path();
    // The C pool: one file-backed vdev (64 MiB, the parity baseline).
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(64 << 20).expect("size the vdev");
    }
    // `zpool create tank <dev>` (the C layout — `Spa::create` →
    // `DslPool::create_with_config`) + `zfs create tank/data` + the
    // commit sync (the child's data objset is wired — the golden ZPL
    // shape: root zoid 34, no child ZAP on the fresh root dir).
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("create the dataset");
        pool.sync()
            .expect("commit the dataset (wire the data objset)");
    }

    // `ofs fs create tank/data file` + `ofs fs write tank/data file -d
    // <data>` over the in-pool surface: the root is the C convention
    // (34, via the master node), and the first create must seed the
    // root's child ZAP (a fresh C root has none).
    let data = b"hello C pool";
    {
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount in pool");
        assert_eq!(
            mount.root(),
            34,
            "the C root is the master node's ROOT entry (not 2)"
        );
        let st = mount.getattr(mount.root(), TXG).expect("stat the root");
        assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
        assert!(
            mount
                .readdir(mount.root(), TXG)
                .expect("readdir the empty root")
                .is_empty(),
            "a fresh C dataset's root is empty (no child ZAP yet)"
        );
        let root = mount.root();
        let zoid = mount
            .create(root, b"file", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create the file in the empty root");
        mount
            .write(zoid, 0, data, TXG, FIXED_NOW)
            .expect("write the data");
        assert_eq!(
            mount
                .read(zoid, 0, data.len() as u64, TXG)
                .expect("read it back"),
            data.to_vec()
        );
        mount.commit().expect("commit (adopt the sb + sync)");
    }

    // The re-import (a fresh pool open + dataset mount): the write is
    // C-visible and reads back byte-exact.
    let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("re-import the pool");
    assert_eq!(
        mount.root(),
        34,
        "the root is still the master node's ROOT entry"
    );
    let zoid = mount
        .lookup(mount.root(), b"file", TXG)
        .expect("lookup the file");
    let st = mount.getattr(zoid, TXG).expect("stat the file");
    assert_eq!(st.st_mode & 0o170000, 0o100000, "a regular file");
    assert_eq!(st.st_size, data.len() as u64);
    assert_eq!(
        mount.read(zoid, 0, st.st_size, TXG).expect("read the file"),
        data.to_vec()
    );
    let mut entries = mount.readdir(mount.root(), TXG).expect("readdir the root");
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(entries, vec![("file".to_string(), zoid)]);
    // Object 2 is **not** a znode on a C dataset (the zfsfs root
    // convention does not apply).
    assert_eq!(
        mount.getattr(2, TXG).unwrap_err(),
        Error::NotFound,
        "obj 2 is absent on a C dataset"
    );
}

/// Bisection (chmod type-bit loss over a live C pool): the `S_IFMT` type
/// bits must survive create → chmod → commit (adopt + sync) → re-import.
#[test]
pub(super) fn zpl_chmod_preserves_type_bits_through_commit() {
    let root = temp_root("eng_zpl_chmod");
    let root = root.path();
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(128 << 20).expect("size the vdev");
    }
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("create the dataset");
        pool.sync().expect("commit the dataset");
    }

    // Mount #1: create + chmod + getattr (the same session).
    {
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount in pool");
        let root_obj = mount.root();
        let zoid = mount
            .create(root_obj, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create the file");
        let st = mount.getattr(zoid, TXG).expect("stat before chmod");
        assert_eq!(st.st_mode & 0o170000, 0o100000, "regular file before chmod");
        mount
            .setattr(zoid, ZFS_SET_MODE, 0o640, 0, 0, 0, 0, 0, TXG, FIXED_NOW)
            .expect("chmod 640");
        let st = mount
            .getattr(zoid, TXG)
            .expect("stat after chmod (same session)");
        assert_eq!(
            st.st_mode & 0o170000,
            0o100000,
            "regular file after chmod (same session)"
        );
        assert_eq!(st.st_mode & 0o7777, 0o640, "permissions replaced");
        mount.commit().expect("commit (adopt + sync)");
    }

    // Mount #2 (re-import): the type bits must survive the commit.
    let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("re-import the pool");
    let zoid = mount
        .lookup(mount.root(), b"f", TXG)
        .expect("lookup the file");
    let st = mount.getattr(zoid, TXG).expect("stat after re-import");
    assert_eq!(
        st.st_mode & 0o170000,
        0o100000,
        "regular file after re-import"
    );
    assert_eq!(st.st_mode & 0o7777, 0o640, "permissions held");
}

/// The `oxidefsd` in-pool commit path (Option A/B): the daemon splits the
/// [`ZplMount`] with [`ZplMount::into_parts`] (the `Zfs` goes to the FUSE
/// session; the pool + dsobj are kept), the session writes the dataset, and
/// on a clean unmount the daemon closes the `Zfs`, adopts the superblock
/// into the pool, and syncs — the writes must then be C-visible on re-import.
///
/// This exercises the exact daemon code path (not `commit()`): the superblock
/// is the one returned by `zfs.close()` (the `Zfs` that lived inside the
/// session), adopted under the dataset's dsobj.
#[test]
pub(super) fn zpl_inpool_commit_via_into_parts_is_c_visible() {
    let root = temp_root("eng_zpl_inpool_parts");
    let root = root.path();
    // The C pool: one 64 MiB file-backed vdev + the dataset (as the
    // existing in-pool tests set it up).
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(64 << 20).expect("size the vdev");
    }
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("create the dataset");
        pool.sync().expect("commit the dataset (wire the data objset)");
    }

    // ── Mount #1 (the daemon): into_parts, write, close, adopt, sync ──
    let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount in pool");
    let (mut zfs, parts) = mount.into_parts();
    let (mut pool, dsobj) = parts.expect("tank/data is an in-pool dataset");
    assert_eq!(zfs.root(), 34, "the C root is the master node's ROOT entry");

    // The FUSE session's writes (the data plane the daemon dispatches):
    let root_obj = zfs.root();
    let zoid = zfs
        .create(root_obj, b"f.txt", TXG, FIXED_NOW, 0, 0, 0o644)
        .expect("create the file");
    let data = b"hi from oxidefsd in-pool\n";
    zfs.write(zoid, 0, data, TXG, FIXED_NOW).expect("write the data");
    // Read it back in-session (the write is live before the commit):
    assert_eq!(zfs.read(zoid, 0, data.len() as u64, TXG).expect("read"), data.to_vec());

    // The clean-unmount commit (the daemon's exact sequence, Option B):
    // close the `Zfs` (take the superblock), adopt it into the pool, sync.
    let (sb, _reg) = zfs.close();
    pool.spa.dsl_mut().adopt_dataset_objset_sb(dsobj, sb);
    pool.sync().expect("sync (re-pack the dataset, refresh the uberblock)");

    // ── Re-import (a fresh pool + dataset mount): C-visible ──────────
    let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("re-import the pool");
    let zoid = mount.lookup(mount.root(), b"f.txt", TXG).expect("lookup the file");
    let st = mount.getattr(zoid, TXG).expect("stat the file");
    assert_eq!(st.st_mode & 0o170000, 0o100000, "a regular file");
    assert_eq!(st.st_size, data.len() as u64, "the file's size survived the commit");
    assert_eq!(
        mount.read(zoid, 0, st.st_size, TXG).expect("read the file"),
        data.to_vec(),
        "the write is C-visible (byte-exact) after adopt + sync"
    );
    let mut entries = mount.readdir(mount.root(), TXG).expect("readdir the root");
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(entries, vec![("f.txt".to_string(), zoid)]);
}

/// O10 L4 regression: a depth-3 dataset (`tank/data/child`) must
/// resolve its pool name from the **first** segment (`tank`). The
/// prior `rsplit_once` read the last-segment split (`tank/data`) as
/// the pool and surfaced a spurious `PoolNotFound` (CLI: `cannot open
/// 'tank/data/child': no such pool`) — and `zpl_space_sink` silently
/// dropped the space accounting for such datasets.
#[test]
pub(super) fn zpl_mount_in_pool_resolves_the_first_segment_for_depth_three() {
    let root = temp_root("eng_zpl_depth3");
    let root = root.path();
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(64 << 20).expect("size the vdev");
    }
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("create data");
        pool.spa
            .create_dataset("data/child", &crate::spa_engine::RealTime)
            .expect("create data/child");
        pool.sync().expect("commit the datasets");
    }
    // The depth-3 name opens against pool `tank` (not `tank/data`).
    let mount =
        zpl_mount_in_pool(root, "tank/data/child", TXG).expect("mount the depth-3 dataset in pool");
    let st = mount.getattr(mount.root(), TXG).expect("stat the root");
    assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
    // And the depth-2 name still resolves `tank` (unchanged behavior).
    let mount =
        zpl_mount_in_pool(root, "tank/data", TXG).expect("mount the depth-2 dataset in pool");
    let st = mount.getattr(mount.root(), TXG).expect("stat the root");
    assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
}

/// Dataset encryption end to end (C `zfs create -o encryption=...`): the
/// key bundle is **persisted** in the dataset's `keydata` property
/// (survives a re-open), mounting gates on the raw root key (absent /
/// wrong-sized → `InvalidArgument`, wrong key → the wrapped-key tag
/// fails → `Corrupt`), and with the key the data block is written as
/// ciphertext (the plaintext never appears on the device) and reads back
/// byte-exact after a re-import.
#[test]
pub(super) fn encrypted_dataset_roundtrip_and_key_gating() {
    let root = temp_root("eng_zpl_crypt");
    let root = root.path();
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(64 << 20).expect("size the vdev");
    }
    // `zpool create tank <dev>` + `zfs create -o encryption=aes-256-gcm
    // tank/secret` (the wrapped key bundle lands in `keydata`).
    let root_key: [u8; 32] = [0x5a; 32];
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset_crypt(
                "secret",
                ZioCrypt::Aes256Gcm,
                &root_key,
                &crate::spa_engine::RealTime,
            )
            .expect("create the encrypted dataset");
        pool.sync().expect("commit the dataset");
    }

    // The properties are persisted (a fresh open reads them back).
    {
        let pool = SpaPool::open(root, "tank").expect("open the pool");
        let ds = pool
            .spa
            .dsl()
            .dataset_by_name("tank/secret")
            .expect("the dataset");
        assert_eq!(
            ds.props.get("encryption").expect("encryption"),
            DslPropValue::Str("aes-256-gcm".into())
        );
        assert_eq!(
            ds.props.get("keyformat").expect("keyformat"),
            DslPropValue::Str("raw".into())
        );
        assert_eq!(
            ds.props.get("keylocation").expect("keylocation"),
            DslPropValue::Str("prompt".into())
        );
        match ds.props.get("keydata").expect("keydata") {
            DslPropValue::Str(s) => {
                assert!(!s.is_empty() && s != "none", "the bundle is persisted")
            }
            _ => unreachable!("keydata is a string property"),
        }
    }

    // The key gating: no root key / a mis-sized key / a wrong key.
    assert_eq!(
        zpl_mount_in_pool_keyed(root, "tank/secret", TXG, None)
            .err()
            .unwrap(),
        Error::InvalidArgument,
        "an encrypted dataset without a root key is refused"
    );
    assert_eq!(
        zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&[0u8; 16]))
            .err()
            .unwrap(),
        Error::InvalidArgument,
        "a mis-sized root key is refused"
    );
    assert_eq!(
        zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&[0xab; 32]))
            .err()
            .unwrap(),
        Error::Corrupt,
        "a wrong key fails the wrapped-key tag"
    );

    // With the key: the file's data block is written **encrypted**.
    let data: Vec<u8> = (0..200)
        .map(|i| b"oxidized-secret-payload-0123456789abcdef"[i % 36])
        .collect();
    {
        let mut mount = zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&root_key))
            .expect("mount with the key");
        let root_zoid = mount.root();
        let zoid = mount
            .create(root_zoid, b"file", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create the file");
        mount
            .write(zoid, 0, &data, TXG, FIXED_NOW)
            .expect("write the file");
        assert_eq!(
            mount
                .read(zoid, 0, data.len() as u64, TXG)
                .expect("read it back"),
            data
        );
        mount.commit().expect("commit (adopt the sb + sync)");
    }

    // On-device ciphertext: the plaintext must not appear anywhere in the
    // vdev (the data block is AES-GCM ciphertext + MAC).
    let vdev = fs::read(&dev).expect("read the vdev");
    assert!(
        !vdev.windows(data.len()).any(|w| w == data.as_slice()),
        "the file's plaintext must not appear on the device (it is encrypted)"
    );

    // Re-import (a fresh pool open + dataset mount, same key): byte-exact.
    let mount =
        zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&root_key)).expect("re-import");
    let zoid = mount
        .lookup(mount.root(), b"file", TXG)
        .expect("lookup the file");
    assert_eq!(
        mount
            .read(zoid, 0, data.len() as u64, TXG)
            .expect("read the file"),
        data
    );
}

/// G-2: the mutating verbs (snapshot / clone / destroy) work on an
/// **encrypted** dataset (the mutate gate no longer refuses a non-`off`
/// `encryption`), and a snapshot / clone — each with its own `dsobj`
/// (its own data-objset) — still reads the head's ciphertext correctly:
/// the key is registered under the head, the snapshot, and the clone
/// (the whole key ring), so the ARC transform finds it for whichever
/// `dsobj` a read resolves against. Verified byte-exact after re-open.
#[test]
pub(super) fn encrypted_dataset_snapshot_clone_verbs_and_key_ring() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    let root = temp_root("eng_zpl_crypt_verbs");
    let root = root.path();
    let dev = root.join("tank.vdev");
    {
        let f = fs::File::create(&dev).expect("create the vdev file");
        f.set_len(64 << 20).expect("size the vdev");
    }
    let root_key: [u8; 32] = [0x9b; 32];
    SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
    let data: Vec<u8> = (0u32..2048).map(|i| (i.wrapping_mul(73) % 251) as u8).collect();

    // Create the encrypted head + write a file (the key ring's root).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .create_dataset_crypt("secret", ZioCrypt::Aes256Gcm, &root_key, &crate::spa_engine::RealTime)
            .expect("create the encrypted dataset");
        pool.sync().expect("commit the dataset");
    }
    {
        let mut mount = zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&root_key))
            .expect("mount the head with the key");
        let root_zoid = mount.root();
        let zoid = mount.create(root_zoid, b"f", TXG, FIXED_NOW, 0, 0, 0o644).expect("create");
        mount.write(zoid, 0, &data, TXG, FIXED_NOW).expect("write");
        mount.commit().expect("commit");
    }

    // The mutating verbs succeed (pre-G-2 these were `NotSupported` — the
    // gate refused a non-`off` `encryption`).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .snapshot("tank/secret", "s1", &crate::spa_engine::RealTime)
            .expect("snapshot the encrypted head (gate lifted)");
        pool.spa
            .clone("tank/secret@s1", "tank/cl", &crate::spa_engine::RealTime)
            .expect("clone the encrypted head (gate lifted)");
        pool.sync().expect("commit the verbs");
    }

    // Each member of the key ring reads the same plaintext byte-exact
    // (head, snapshot, clone — distinct dsobjs, one shared key).
    for name in ["tank/secret", "tank/secret@s1", "tank/cl"] {
        let mount = zpl_mount_in_pool_keyed(root, name, TXG, Some(&root_key))
            .unwrap_or_else(|e| panic!("mount {name} with the key: {e:?}"));
        let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup the file");
        assert_eq!(
            mount.read(zoid, 0, data.len() as u64, TXG).expect("read"),
            data,
            "{name} reads back the plaintext"
        );
        drop(mount);
    }

    // Without the key, the snapshot read is refused (not silently
    // plaintext, not corrupt): the keyring is keyed, so an unkeyed mount
    // of an encrypted dataset is an error.
    assert!(
        zpl_mount_in_pool_keyed(root, "tank/secret@s1", TXG, None).is_err(),
        "an encrypted snapshot with no key is refused"
    );

    // Send the snapshot (keyed) → the stream is non-empty; receive it into
    // a fresh dataset → it reads back byte-exact with the key.
    let stream = {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/secret@s1",
                None,
                TXG,
                io,
                FD,
                false,
                false,
                Some(&root_key),
            )
            .expect("send the encrypted snapshot (keyed)");
        io.written(FD)
    };
    assert!(!stream.is_empty(), "the send stream is non-empty");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        let io = MemFdIo::new();
        io.register(FD, stream);
        let state = pool
            .receive("tank/copy", 0, TXG, io, FD, false, false)
            .expect("receive into a fresh dataset");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }
    let mount = zpl_mount_in_pool_keyed(root, "tank/copy", TXG, Some(&root_key))
        .expect("mount the received dataset with the key");
    let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup the file");
    assert_eq!(
        mount.read(zoid, 0, data.len() as u64, TXG).expect("read the received file"),
        data,
        "the received dataset reads back the plaintext"
    );
    drop(mount);

    // Destroy the clone + snapshot (gate lifted) — the head must survive
    // with its data intact (refuse-never-corrupt: the verbs are real, the
    // shared blocks are birth-gated so the head's bytes are untouched).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .destroy_dataset("tank/cl", false, false)
            .expect("destroy the clone (gate lifted)");
        pool.sync().expect("sync after the clone destroy");
    }
    {
        let mut pool = SpaPool::open(root, "tank").expect("open the pool");
        pool.spa
            .destroy_dataset("tank/secret@s1", false, false)
            .expect("destroy the snapshot (gate lifted)");
        pool.sync().expect("sync after the snapshot destroy");
    }
    let mount = zpl_mount_in_pool_keyed(root, "tank/secret", TXG, Some(&root_key))
        .expect("remount the head after the snapshot / clone destroys");
    let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup the file");
    assert_eq!(
        mount.read(zoid, 0, data.len() as u64, TXG).expect("read"),
        data,
        "the head is intact after its snapshot / clone are destroyed"
    );
}

/// The B→A (separate-vdev engine) branch: `Pool::create_dataset_crypt`
/// persists the key bundle + props, rejects a mis-sized root key and a
/// non-cipher option, and the bundle unwraps under the right key (not a
/// wrong one) after a re-open.
#[test]
pub(super) fn encrypted_dataset_persists_the_key_bundle() {
    let root = temp_root("eng_crypt_pool");
    let root = root.path();
    let root_key: [u8; 32] = [0x77; 32];
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset_crypt("secret", ZioCrypt::Aes256Gcm, &root_key, TXG)
            .expect("create the encrypted dataset");
        assert_eq!(
            pool.create_dataset_crypt("bad", ZioCrypt::Aes256Gcm, &[0u8; 16], TXG)
                .unwrap_err(),
            Error::InvalidArgument,
            "a mis-sized root key is refused"
        );
        assert_eq!(
            pool.create_dataset_crypt("off", ZioCrypt::Off, &root_key, TXG)
                .unwrap_err(),
            Error::InvalidArgument,
            "a non-cipher option is refused"
        );
    }
    // Re-open: the props + bundle survive, and the bundle unwraps under
    // the right key only.
    let pool = Pool::open(root, "tank", TXG).expect("open");
    let ds = pool.dataset("secret").expect("the dataset");
    assert_eq!(
        ds.props.get("encryption").expect("encryption"),
        DslPropValue::Str("aes-256-gcm".into())
    );
    let keydata = match ds.props.get("keydata").expect("keydata") {
        DslPropValue::Str(s) => s,
        _ => unreachable!("keydata is a string property"),
    };
    let bundle = oxidefs_zfs::crypt::DatasetKey::decode_hex(&keydata).expect("decode the bundle");
    let (crypt, _key) = bundle
        .unlock(&root_key)
        .expect("unlock under the right key");
    assert_eq!(crypt, ZioCrypt::Aes256Gcm);
    assert!(
        bundle.unlock(&[0u8; 32]).is_err(),
        "a wrong key must not verify the wrapped key data"
    );
}
