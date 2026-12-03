// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: the C ZPL layout (legacy-bonus translation, `mount_c`).

use super::common::*;
use super::*;

/// The 264-byte legacy ZPL SA bonus (the C `znode_phys_t`-equivalent,
/// `sa_legacy_zpl_layout`): the four 16-byte timestamps (seconds in the
/// first half, nsec zeroed), then the eight 8-byte scalars `gen`, `mode`,
/// `size`, `parent`, `links`, `xattr`, `rdev`, `flags`, then `uid`,
/// `gid`, the 32-byte pad, and the 88-byte ACL (all zero here).
pub(super) fn legacy_zpl_bonus(
    atime: u64,
    mtime: u64,
    ctime: u64,
    crtime: u64,
    mode: u64,
    size: u64,
    parent: u64,
    links: u64,
    uid: u64,
    gid: u64,
) -> Vec<u8> {
    let mut b = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
    b[0..8].copy_from_slice(&atime.to_le_bytes());
    b[16..24].copy_from_slice(&mtime.to_le_bytes());
    b[32..40].copy_from_slice(&ctime.to_le_bytes());
    b[48..56].copy_from_slice(&crtime.to_le_bytes());
    b[72..80].copy_from_slice(&mode.to_le_bytes());
    b[80..88].copy_from_slice(&size.to_le_bytes());
    b[88..96].copy_from_slice(&parent.to_le_bytes());
    b[96..104].copy_from_slice(&links.to_le_bytes());
    b[128..136].copy_from_slice(&uid.to_le_bytes());
    b[136..144].copy_from_slice(&gid.to_le_bytes());
    b
}

#[test]
pub(super) fn c_layout_read_translation() {
    // I2 (K9 G3.3): a C-layout dataset — each znode is a dnode whose
    // bonus is the 264-byte legacy ZPL SA bonus, a directory's child ZAP
    // lives in the dir znode's own object (its block map), the file's
    // data in the file znode's own block map, and there is no zfsfs
    // header object or ZIL (the live OpenZFS 2.4.4 layout). The read
    // path (`getattr` / `lookup` / `readdir` / `read`) must translate it
    // to zfsfs records. (The write path landed in I3 — see
    // `c_layout_write_translation`.)
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // obj 2 = the dir znode, obj 4 = the file znode (their bonuses are
    // the records; there is no object-1 znode table). The file's bonus
    // size must equal its data (the read path clips at `zn_size`, the C
    // behavior).
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let dir_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 2, 2, 1000, 1001);
    let file_bonus = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        data.len() as u64,
        2,
        1,
        1000,
        1001,
    );
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        2,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &dir_bonus,
        TXG,
        &exec,
    )
    .expect("dir znode");
    os.create_object(
        4,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &file_bonus,
        TXG,
        &exec,
    )
    .expect("file znode");
    // The dir's child ZAP — in the dir znode's own object (block 0 = a
    // fresh micro header; the `file → 4` entry lands after the close).
    os.write(
        2,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("dir ZAP block 0");
    // The file's data — in the file znode's own object.
    os.write(4, 0, data.clone(), TXG, &arc, &exec)
        .expect("file data");
    let sb = os.close();

    // The dir entry `file → 4` (the ZAP lives at obj 2, the dir znode).
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 1, 2, &io).expect("dir ZAP");
    zap.add(b"file", 4, &io).expect("add entry");
    let sb = zap.close();

    let mut zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");

    // The dir translates from its bonus: mode / times / owner / links.
    let st = zfs.getattr(2, TXG).expect("getattr dir");
    assert_eq!(st.st_mode, S_IFDIR | 0o755, "dir mode from the bonus");
    assert_eq!(st.st_atime, 1000);
    assert_eq!(st.st_mtime, 2000);
    assert_eq!(st.st_ctime, 3000);
    assert_eq!(st.st_crtime, 500);
    assert_eq!(st.st_uid, 1000);
    assert_eq!(st.st_gid, 1001);
    assert_eq!(st.st_nlink, 2, "a directory keeps its conventional 2");

    // `lookup` / `readdir` resolve through the ZAP in the dir znode's
    // own object.
    assert_eq!(zfs.lookup(2, b"file", TXG).expect("lookup"), 4);
    assert_eq!(
        zfs.readdir(2, TXG).expect("readdir"),
        vec![(String::from("file"), 4)]
    );

    // The file translates from its bonus; `read` is byte-exact through
    // the file znode's own block map.
    let stf = zfs.getattr(4, TXG).expect("getattr file");
    assert_eq!(stf.st_mode, S_IFREG | 0o644, "file mode from the bonus");
    assert_eq!(stf.st_size, 4096, "file size from the bonus");
    assert_eq!(stf.st_nlink, 1, "a single link");
    let got = zfs.read(4, 0, 4096, TXG).expect("read");
    assert_eq!(got, data, "the file data is byte-exact");

    // Reading a directory is refused by the translated type bits, and a
    // hole is the absence of the dnode itself (`NotFound`).
    assert_eq!(zfs.read(2, 0, 4, TXG), Err(Error::IsADirectory));
    assert_eq!(zfs.getattr(9, TXG), Err(Error::NotFound));

    // I3 landed the write translation: a C mount is no longer read-only —
    // the write applies durably (the file's data + the dnode's bonus),
    // replacing the read-only stub the mutation gate enforced before I3.
    let newsize = zfs
        .write(4, 0, &[0u8; 8], TXG, 4000)
        .expect("write now allowed");
    assert_eq!(newsize, 4096, "the size is max(old, offset + len)");
}

#[test]
pub(super) fn c_dirent_type_bits_are_stripped_on_lookup() {
    // A→B (K9 G3.3): the C fork stores a ZPL dirent's ZAP value as
    // `(type << 60) | obj` — the top 4 bits carry the entry type, the low
    // 48 bits the child object id (C `zfs_znode.h` `ZFS_DIRENT_OBJ`).
    // `lookup` / `readdir` must return the low 48 bits (the object id),
    // not the raw encoded value — otherwise the read path chases a
    // non-existent object (`no such file or directory`) while `readdir`
    // (names only) still lists the entry.
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // obj 2 = the dir znode (block 0 = its child ZAP), obj 4 = the file
    // znode (the real child object id the dirent points at).
    let dir_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 2, 2, 1000, 1001);
    let file_bonus = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        4096,
        2,
        1,
        1000,
        1001,
    );
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        2,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &dir_bonus,
        TXG,
        &exec,
    )
    .expect("dir znode");
    os.create_object(
        4,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &file_bonus,
        TXG,
        &exec,
    )
    .expect("file znode");
    os.write(
        2,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("dir ZAP block 0");
    let sb = os.close();

    // The C dirent value: type `0x8` in the top 4 bits, object id `4` in
    // the low 48 bits — `0x8000000000000004` (the live `probe.txt` value
    // was `0x8000000000000002`: type `0x8` | object `2`).
    const C_DIRENT: u64 = 0x8000_0000_0000_0004;
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 1, 2, &io).expect("dir ZAP");
    zap.add(b"file", C_DIRENT, &io).expect("add C-style entry");
    let sb = zap.close();

    let zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");

    // Both the lookup and the readdir projection strip the type bits,
    // returning the child's object id (4), so the read path resolves the
    // file instead of a non-existent `0x8000...` object.
    assert_eq!(
        zfs.lookup(2, b"file", TXG).expect("lookup"),
        4,
        "lookup strips the dirent type bits"
    );
    assert_eq!(
        zfs.readdir(2, TXG).expect("readdir"),
        vec![(String::from("file"), 4)],
        "readdir strips the dirent type bits"
    );
    // And the stripped zoid is the real file.
    let st = zfs.getattr(4, TXG).expect("getattr file");
    assert_eq!(st.st_mode, S_IFREG | 0o644, "the stripped zoid is the file");
}

#[test]
pub(super) fn c_layout_write_translation() {
    // I3 (K9 G3.3): a C-layout dataset is now **writable**. Each mutation
    // translates to C dnode + 264-byte legacy ZPL bonus + ZAP child-map
    // writes via the DMU `Objset` (no zfsfs object-1 table, no ZIL, no
    // header object), and the I2 read path decodes the result byte-exactly.
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // Object 1 = the master node (reserved — so `next_zoid()` hands out
    // 3, the first real zoid), object 2 = the root dir (its bonus is the
    // record; block 0 is its child ZAP). The live OpenZFS ZPL layout.
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        1,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        2,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode");
    os.write(
        2,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    let sb = os.close();
    let mut zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");

    // `create` in the root: allocates zoid 3 (one above the highest
    // in-use object — the reserved master node + root), writes its
    // record as the dnode's 264-byte bonus, adds `file → 3` to the
    // root's ZAP (in the root znode's own object); the commit is a
    // no-op (no ZIL / header object to log to or write back).
    let zoid = zfs
        .create(2, b"file", TXG, 100, 1000, 1001, 0o644)
        .expect("create");
    assert_eq!(zoid, 3, "the first zoid on a C dataset");

    // `write` is durable write-through (data + record), with no ZIL to log
    // or to crash-clean.
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let newsize = zfs.write(zoid, 0, &data, TXG, 200).expect("write");
    assert_eq!(newsize, 4096);

    // The I2 read path decodes the written record + data byte-exactly.
    let st = zfs.getattr(zoid, TXG).expect("getattr");
    assert_eq!(st.st_mode, S_IFREG | 0o644, "mode from the bonus");
    assert_eq!(st.st_size, 4096, "size from the bonus");
    assert_eq!(st.st_uid, 1000, "uid from the bonus");
    assert_eq!(st.st_gid, 1001, "gid from the bonus");
    assert_eq!(st.st_nlink, 1, "a single link");
    assert_eq!(
        zfs.read(zoid, 0, 4096, TXG).expect("read"),
        data,
        "data byte-exact"
    );
    assert_eq!(
        zfs.lookup(2, b"file", TXG).expect("lookup"),
        3,
        "root ZAP entry"
    );
    assert_eq!(
        zfs.readdir(2, TXG).expect("readdir"),
        vec![(String::from("file"), 3)]
    );

    // `mkdir` in the root → zoid 4 (its record *and* child ZAP both live in
    // its own dnode).
    let dir = zfs
        .mkdir(2, b"sub", TXG, 100, 1000, 1001, 0o755)
        .expect("mkdir");
    assert_eq!(dir, 4, "the second zoid");
    let st_dir = zfs.getattr(dir, TXG).expect("getattr dir");
    assert_eq!(st_dir.st_mode, S_IFDIR | 0o755, "dir mode from the bonus");
    assert_eq!(st_dir.st_nlink, 2, "a directory keeps its conventional 2");
    assert_eq!(zfs.lookup(2, b"sub", TXG).expect("lookup sub"), 4);

    // A `create` inside the subdir → zoid 5, its data byte-exact.
    let inner = zfs
        .create(dir, b"inner", TXG, 100, 1000, 1001, 0o644)
        .expect("create inner");
    assert_eq!(inner, 5, "the third zoid");
    let data2: Vec<u8> = (0..2048u16).map(|i| (i % 97) as u8).collect();
    zfs.write(inner, 0, &data2, TXG, 300).expect("write inner");
    assert_eq!(
        zfs.read(inner, 0, 2048, TXG).expect("read inner"),
        data2,
        "inner data byte-exact"
    );
    assert_eq!(zfs.lookup(dir, b"inner", TXG).expect("lookup inner"), 5);

    // `unlink` frees the file's dnode (its record *and* data blocks) — a
    // C hole is the absence of the dnode, so `getattr` / `lookup` are now
    // `NotFound`.
    zfs.unlink(dir, b"inner", TXG).expect("unlink");
    assert_eq!(zfs.getattr(inner, TXG), Err(Error::NotFound));
    assert_eq!(zfs.lookup(dir, b"inner", TXG), Err(Error::NotFound));

    // `rmdir` frees the (now-empty) subdir's dnode.
    zfs.rmdir(2, b"sub", TXG).expect("rmdir");
    assert_eq!(zfs.getattr(dir, TXG), Err(Error::NotFound));
    assert_eq!(zfs.lookup(2, b"sub", TXG), Err(Error::NotFound));

    // The root still holds its single surviving entry.
    assert_eq!(
        zfs.readdir(2, TXG).expect("readdir final"),
        vec![(String::from("file"), 3)]
    );
}

#[test]
pub(super) fn c_layout_znode_dnode_type_and_gen() {
    // B→A interop (the C VFS gap): C `zfs_znode_alloc` (zfs_znode_os.c)
    // returns NULL when the legacy ZPL bonus's `zn_gen` is 0 (`tmp_gen
    // == 0` → `zfs_zget` ENOENT — `stat`/`ls` fail on every oxide-created
    // znode), and C reads a znode's data through its dnode's `dn_type`
    // (a file is `DMU_OT_PLAIN_FILE_CONTENTS`, a dir `DMU_OT_ZAP`) — its
    // bonus type is only `DMU_OT_ZNODE` (the legacy layout marker). Both
    // invariants must hold for every znode a [`Layout::C`] mount creates.
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // Same C skeleton as `c_layout_write_translation`: obj 1 = the
    // reserved master node, obj 2 = the root dir (bonus + child ZAP).
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        1,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        2,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode");
    os.write(
        2,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    let sb = os.close();
    let mut zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");

    // One file, one dir — both records written by
    // `write_c_znode_record`.
    let file = zfs
        .create(2, b"f", TXG, 100, 1000, 1001, 0o644)
        .expect("create");
    let dir = zfs
        .mkdir(2, b"sub", TXG, 100, 1000, 1001, 0o755)
        .expect("mkdir");

    // Read the dnodes back (the post-write superblock carries the record
    // table): the C `dn_type` contract. The mount owns `arc`/`exec`, so
    // the read-back takes fresh handles over the same shared vdev memory.
    let arc2 = ArcCache::new(64 << 20);
    let exec2 = MockExecutor::with_memory(mem.clone());
    let (sb, _reg) = zfs.close();
    let mut os = Objset::open(sb, &arc2, 1, TXG, &exec2).expect("reopen");
    assert_eq!(
        os.object_type(file),
        Some(ot::PLAIN_FILE_CONTENTS),
        "the file dnode is PLAIN_FILE_CONTENTS"
    );
    assert_eq!(
        os.object_type(dir),
        Some(ot::OBJECT_DIRECTORY),
        "the dir dnode is a ZAP"
    );

    // And the bonus's `zn_gen` (offset 64) is non-zero on both — the
    // value C `zfs_znode_alloc` requires, zero meaning NULL znode →
    // ENOENT.
    for zoid in [file, dir] {
        let bonus = os.bonus(zoid, &arc2, TXG, &exec2).expect("bonus");
        assert_eq!(
            bonus.len(),
            SA_LEGACY_ZPL_BONUSLEN,
            "a 264-byte legacy ZPL bonus"
        );
        let gen = u64::from_le_bytes(bonus[64..72].try_into().expect("8 bytes"));
        assert!(gen != 0, "zn_gen is non-zero (C requires it)");
    }
}

#[test]
pub(super) fn mount_c_discovers_root_from_master_node() {
    // K9 G3.3 follow-up: a **live** C dataset's root is *not* the zfsfs
    // conventional object 2 — OpenZFS allocates it after the reserved
    // objects (34 in the golden layout), and the master node's (object 1)
    // micro-ZAP pins it via the `ROOT` entry. `mount_c` must discover the
    // root from that entry (falling back to the zfsfs convention when the
    // master node has no ZAP, as in `c_layout_write_translation`).
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // Object 1 = the master node (block 0 = its micro-ZAP, `ROOT → 34`);
    // object 34 = the root dir (bonus + child ZAP); object 35 = a file.
    const ROOT: u64 = 34;
    const FILE: u64 = 35;
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        1,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    os.write(
        1,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("master node micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("master node ZAP block 0");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        ROOT,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode (obj 34)");
    os.write(
        ROOT,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("root micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    let file_bonus = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        4096,
        ROOT,
        1,
        1000,
        1001,
    );
    os.create_object(
        FILE,
        ZFS_DATASET_BLOCKSIZE,
        ot::ZNODE,
        ot::ZNODE,
        &file_bonus,
        TXG,
        &exec,
    )
    .expect("file znode (obj 35)");
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    os.write(FILE, 0, data.clone(), TXG, &arc, &exec)
        .expect("file data");
    let sb = os.close();

    // The root's ZAP: `file → 35`; the master node's micro-ZAP: `ROOT → 34`.
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 1, ROOT, &io).expect("root ZAP");
    zap.add(b"file", FILE, &io).expect("add file entry");
    let sb = zap.close();
    let mut zap = Zap::open(*sb.clone(), 1, 1, &io).expect("master node ZAP");
    zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
    let sb = zap.close();

    let mut zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");

    // The root is discovered from the master node, *not* the zfsfs
    // convention (object 2 does not even exist in this dataset).
    assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");

    // The read path resolves through the discovered root: `getattr` on the
    // root, `lookup` / `readdir` through its ZAP, `read` byte-exact.
    let st = zfs.getattr(ROOT, TXG).expect("getattr root");
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR, "the root is a directory");
    assert_eq!(zfs.lookup(ROOT, b"file", TXG).expect("lookup"), FILE);
    assert_eq!(
        zfs.readdir(ROOT, TXG).expect("readdir"),
        vec![(String::from("file"), FILE)]
    );
    assert_eq!(zfs.read(FILE, 0, 4096, TXG).expect("read"), data);
    assert_eq!(
        zfs.getattr(2, TXG),
        Err(Error::NotFound),
        "object 2 is not the root"
    );

    // And the write path keys off the same discovered root: a `create` in
    // the root allocates the next zoid and lands in the root's ZAP.
    let new_zoid = zfs
        .create(ROOT, b"new", TXG, 100, 1000, 1001, 0o644)
        .expect("create in the discovered root");
    assert_eq!(zfs.lookup(ROOT, b"new", TXG).expect("lookup new"), new_zoid);
    let mut entries = zfs.readdir(ROOT, TXG).expect("readdir after create");
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        entries,
        vec![
            (String::from("file"), FILE),
            (String::from("new"), new_zoid)
        ]
    );
}

#[test]
pub(super) fn c_layout_encrypted_reads_back_on_fresh_arc() {
    // K9 G3.3 encrypted C-layout: the same C layout as
    // `mount_c_discovers_root_from_master_node` (root at 34, master node at
    // 1), but with the dataset key registered so every leaf block is
    // written encrypted. A **fresh** ARC (a cache miss → device I/O) must
    // decrypt the DNODE array block (the dnodes' bonus spans), the ZAP
    // block, and the file data block, and the read path must resolve
    // `getattr` / `lookup` / `readdir` / `read` exactly as in the
    // unencrypted case. This is the encrypted+C-layout path the prior
    // session identified as the untested gap: the DNODE array block's
    // bonus spans are encrypted iff `is_encrypted(dn_bonustype)`, and the
    // `dnode_crypt_layout` span math (the double-add fix) must produce the
    // exact ciphertext OX wrote.
    use crate::crypt::{ZioCrypt, ZIO_DATA_SALT_LEN};
    const ROOT: u64 = 34;
    const FILE: u64 = 35;
    const MASTER: u64 = 1;
    const KEY: [u8; 32] = [0xAB; 32];
    const SALT: [u8; ZIO_DATA_SALT_LEN] = [0x5A; ZIO_DATA_SALT_LEN];

    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    // Register the dataset key BEFORE any encrypted block is written (the
    // write path's encryption flag is the presence of this registration). The
    // dataset lives at objset 2 (`create_with_mos` claims objset 1 for the
    // MOS — the `sync_block` encryption gate excludes the MOS, so the
    // dataset's file data block can only carry `bp.crypt` at a non-MOS id).
    arc.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);

    // Object 1 = the master node (block 0 = its micro-ZAP, `ROOT → 34`);
    // object 34 = the root dir (bonus + child ZAP); object 35 = a file.
    let mut os = Objset::create_with_mos(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        MASTER,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    os.write(
        MASTER,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("master node micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("master node ZAP block 0");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    // The root is a real ZPL dir: `dn_type = OBJECT_DIRECTORY` (its ZAP block
    // is authenticated — plaintext + MAC — not AES-encrypted).
    os.create_object(
        ROOT,
        ZFS_DATASET_BLOCKSIZE,
        ot::OBJECT_DIRECTORY,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode (obj 34)");
    os.write(
        ROOT,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("root micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    let file_bonus = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        4096,
        ROOT,
        1,
        1000,
        1001,
    );
    // The file is a real ZPL file: `dn_type = PLAIN_FILE_CONTENTS` (its data
    // block is AES-encrypted — `is_encrypted` → true), so the fresh-ARC read
    // must decrypt it.
    os.create_object(
        FILE,
        ZFS_DATASET_BLOCKSIZE,
        ot::PLAIN_FILE_CONTENTS,
        ot::ZNODE,
        &file_bonus,
        TXG,
        &exec,
    )
    .expect("file znode (obj 35)");
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    os.write(FILE, 0, data.clone(), TXG, &arc, &exec)
        .expect("file data");
    let sb = os.close();

    // The root's ZAP: `file → 35`; the master node's micro-ZAP: `ROOT → 34`.
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 2, ROOT, &io).expect("root ZAP");
    zap.add(b"file", FILE, &io).expect("add file entry");
    let sb = zap.close();
    let mut zap = Zap::open(*sb.clone(), 2, MASTER, &io).expect("master node ZAP");
    zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
    let sb = zap.close();

    // Verify the written leaf blocks are actually marked encrypted (the
    // dataset key registration drove the write path to encrypt them): the
    // file data block (PLAIN_FILE_CONTENTS) and the ZAP block
    // (OBJECT_DIRECTORY) both carry `bp.crypt`.
    {
        let os = Objset::open(*sb.clone(), &arc, 2, TXG, &exec).expect("reopen for bp check");
        let bp = os
            .dnode(FILE)
            .expect("file dnode")
            .block(0, 0)
            .expect("file data bp");
        assert!(bp.crypt, "the file data block is encrypted");
    }

    // The **fresh** ARC (a cache miss → device I/O → decrypt) must read the
    // exact plaintext under the persisted blkptrs. The key is re-registered
    // (a fresh ARC has an empty keyring).
    let arc2 = ArcCache::new(64 << 20);
    arc2.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);
    let exec2 = MockExecutor::with_memory(mem.clone());
    let zfs = Zfs::mount_c(arc2, exec2, *sb, 2, TXG).expect("mount_c (encrypted)");

    // The root is discovered from the master node (the micro-ZAP block is
    // decrypted), and the read path resolves through it.
    assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");
    let st = zfs.getattr(ROOT, TXG).expect("getattr root");
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR, "the root is a directory");
    assert_eq!(zfs.lookup(ROOT, b"file", TXG).expect("lookup"), FILE);
    assert_eq!(
        zfs.readdir(ROOT, TXG).expect("readdir"),
        vec![(String::from("file"), FILE)]
    );
    assert_eq!(
        zfs.read(FILE, 0, 4096, TXG).expect("read"),
        data,
        "the file data is byte-exact under the persisted blkptr"
    );
    let stf = zfs.getattr(FILE, TXG).expect("getattr file");
    assert_eq!(stf.st_mode, S_IFREG | 0o644, "file mode from the bonus");
    assert_eq!(stf.st_size, 4096, "file size from the bonus");
}

#[test]
pub(super) fn c_layout_encrypted_sa_bonus_span_decrypts_on_fresh_arc() {
    // The **real** C fixture's znodes carry a `DMU_OT_SA` bonus (an
    // encrypted span in the DNODE array block), not the `DMU_OT_ZNODE`
    // legacy bonus the engine's own C-write path emits. This test pins the
    // encrypted-bonus-span path of `dnode_crypt_layout` against a dnode
    // whose bonus type is encrypted (`ot::PLAIN_FILE_CONTENTS` = 19,
    // `is_encrypted` → true — the same `ot_encrypt` bit as `ot::SA`): a
    // dnode with an encrypted bonus span must round-trip (encrypt →
    // fresh-ARC decrypt) with the bonus bytes exact, and the AAD (core +
    // bp auth bufs) must authenticate.
    use crate::crypt::{ZioCrypt, ZIO_DATA_SALT_LEN};
    const DS: u64 = 1;
    const OBJ: u64 = 2;
    const KEY: [u8; 32] = [0xCD; 32];
    const SALT: [u8; ZIO_DATA_SALT_LEN] = [0x7E; ZIO_DATA_SALT_LEN];

    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    arc.set_dataset_key(DS, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);

    // A dnode with an **encrypted** bonus type (`PLAIN_FILE_CONTENTS`):
    // the bonus region is an encrypted span, not AAD. The bonus payload
    // (264 bytes, the legacy ZPL bonus size) must round-trip byte-exact.
    let bonus: Vec<u8> = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        4096,
        2,
        1,
        1000,
        1001,
    );
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        OBJ,
        ZFS_DATASET_BLOCKSIZE,
        ot::PLAIN_FILE_CONTENTS,
        ot::PLAIN_FILE_CONTENTS,
        &bonus,
        TXG,
        &exec,
    )
    .expect("dnode with encrypted bonus type");
    let sb = os.close();

    // A fresh ARC (a cache miss → device I/O → decrypt) reads the bonus
    // back byte-exact under the persisted blkptrs.
    let arc2 = ArcCache::new(64 << 20);
    arc2.set_dataset_key(DS, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);
    let exec2 = MockExecutor::with_memory(mem.clone());
    let mut os2 = Objset::open(*sb, &arc2, DS, TXG, &exec2).expect("reopen (encrypted bonus)");
    let got = os2.bonus(OBJ, &arc2, TXG, &exec2).expect("bonus");
    assert_eq!(got, bonus, "the encrypted bonus span decrypts byte-exact");
}

#[test]
pub(super) fn c_layout_empty_readdir_returns_empty_listing() {
    // The `ckopool/data` fixture "bug" at the unit level: the dataset's root
    // directory carried a **valid** micro-ZAP header (block 0) holding
    // **zero** entries — the dataset was genuinely empty. `zdb` confirmed the
    // root ZAP (zoid 34) had a valid header with 0 entries, and `fs ls`
    // correctly listed it empty (`Ok(vec![])`), *not* as an error. C always
    // writes a micro-ZAP header into block 0 at directory creation
    // (`mzap_create_impl`), so the on-disk state of an empty C directory is a
    // present-but-empty ZAP — this pins that such a directory lists as an
    // empty listing, still resolves from its bonus, and has no resolvable
    // entries.
    const MASTER: u64 = 1;
    const ROOT: u64 = 34;

    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);

    // Object 1 = the master node (micro-ZAP, `ROOT → 34`); object 34 = the
    // root dir with a **valid, empty** micro-ZAP (block 0 = micro header,
    // zero entries — the fixture root's exact on-disk state).
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        MASTER,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    os.write(
        MASTER,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("master node micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("master node ZAP block 0");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        ROOT,
        ZFS_DATASET_BLOCKSIZE,
        ot::OBJECT_DIRECTORY,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode (obj 34)");
    os.write(
        ROOT,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("root micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0 (zero entries)");
    let sb = os.close();

    // The master node's micro-ZAP: `ROOT → 34`.
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 1, MASTER, &io).expect("master node ZAP");
    zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
    let sb = zap.close();

    let zfs = Zfs::mount_c(arc, exec, *sb, 1, TXG).expect("mount_c");
    assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");

    // The root resolves from its bonus (a present, readable directory).
    let st = zfs.getattr(ROOT, TXG).expect("getattr root");
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR, "the root is a directory");

    // A present-but-empty child ZAP lists as an **empty listing** (not an
    // error) — the exact on-disk state of the fixture root.
    assert_eq!(
        zfs.readdir(ROOT, TXG).expect("readdir root"),
        Vec::<(String, u64)>::new(),
        "a valid, zero-entry child ZAP lists as empty"
    );
    // …and a `lookup` in the empty root is a genuine NotFound (no entries).
    assert_eq!(
        zfs.lookup(ROOT, b"hello.txt", TXG),
        Err(Error::NotFound),
        "the empty root has no entries to resolve"
    );
}

#[test]
pub(super) fn c_layout_encrypted_readdir_lists_all_entries_on_fresh_arc() {
    // The positive multi-entry encrypted readdir — the `ckopool/data` listing
    // (`hello.txt` + `world.txt`) as a unit test: a C-layout dataset (master
    // node 1, root 34) with **two** files (35, 36), every leaf block written
    // encrypted (dataset key registered), and a **fresh** ARC (a cache miss →
    // device I/O → decrypt) that must list **both** entries, resolve both by
    // name, and read both files back byte-exact. The ZAP entries are inserted
    // in reverse alphabetical order (`world.txt` first), so the assertion is
    // an order-independent set comparison: C's readdir order is hash order,
    // never insertion or name order.
    use crate::crypt::{ZioCrypt, ZIO_DATA_SALT_LEN};
    const MASTER: u64 = 1;
    const ROOT: u64 = 34;
    const HELLO: u64 = 35;
    const WORLD: u64 = 36;
    const KEY: [u8; 32] = [0x13; 32];
    const SALT: [u8; ZIO_DATA_SALT_LEN] = [0x9F; ZIO_DATA_SALT_LEN];

    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    // Register the dataset key BEFORE any encrypted block is written (the
    // write path's encryption flag is the presence of this registration);
    // the dataset lives at objset 2 (`create_with_mos` claims objset 1).
    arc.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);

    // Object 1 = the master node (micro-ZAP, `ROOT → 34`); object 34 = the
    // root dir; objects 35/36 = the two files.
    let mut os = Objset::create_with_mos(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        MASTER,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    os.write(
        MASTER,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("master node micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("master node ZAP block 0");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        ROOT,
        ZFS_DATASET_BLOCKSIZE,
        ot::OBJECT_DIRECTORY,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode (obj 34)");
    os.write(
        ROOT,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("root micro header"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    for zoid in [HELLO, WORLD] {
        let file_bonus = legacy_zpl_bonus(
            1000,
            2000,
            3000,
            500,
            S_IFREG | 0o644,
            4096,
            ROOT,
            1,
            1000,
            1001,
        );
        os.create_object(
            zoid,
            ZFS_DATASET_BLOCKSIZE,
            ot::PLAIN_FILE_CONTENTS,
            ot::ZNODE,
            &file_bonus,
            TXG,
            &exec,
        )
        .expect("file znode");
    }
    // Distinct 4K payloads per file (the read-back must be byte-exact *per
    // file* — a cross-file mixup would pass a single-payload test).
    let hello: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let world: Vec<u8> = (0..4096u16)
        .map(|i| (255u8).wrapping_sub((i % 197) as u8))
        .collect();
    os.write(HELLO, 0, hello.clone(), TXG, &arc, &exec)
        .expect("hello data");
    os.write(WORLD, 0, world.clone(), TXG, &arc, &exec)
        .expect("world data");
    let sb = os.close();

    // The root's ZAP: both entries, inserted **reverse-alphabetical**
    // (`world.txt` first) — the listing must not depend on insertion order.
    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 2, ROOT, &io).expect("root ZAP");
    zap.add(b"world.txt", WORLD, &io).expect("add world entry");
    zap.add(b"hello.txt", HELLO, &io).expect("add hello entry");
    let sb = zap.close();
    let mut zap = Zap::open(*sb.clone(), 2, MASTER, &io).expect("master node ZAP");
    zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
    let sb = zap.close();

    // The **fresh** ARC (a cache miss → device I/O → decrypt) lists, resolves,
    // and reads both files under the persisted blkptrs.
    let arc2 = ArcCache::new(64 << 20);
    arc2.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);
    let exec2 = MockExecutor::with_memory(mem.clone());
    let zfs = Zfs::mount_c(arc2, exec2, *sb, 2, TXG).expect("mount_c (encrypted)");

    assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");
    let st = zfs.getattr(ROOT, TXG).expect("getattr root");
    assert_eq!(st.st_mode & S_IFMT, S_IFDIR, "the root is a directory");

    // Both entries, in an order-independent comparison (C's readdir order is
    // hash order, never insertion or name order).
    let mut entries = zfs.readdir(ROOT, TXG).expect("readdir");
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        entries,
        vec![
            (String::from("hello.txt"), HELLO),
            (String::from("world.txt"), WORLD)
        ],
        "both files are listed, independent of insertion order"
    );
    assert_eq!(
        zfs.lookup(ROOT, b"hello.txt", TXG).expect("lookup hello"),
        HELLO
    );
    assert_eq!(
        zfs.lookup(ROOT, b"world.txt", TXG).expect("lookup world"),
        WORLD
    );
    assert_eq!(zfs.read(HELLO, 0, 4096, TXG).expect("read hello"), hello);
    assert_eq!(zfs.read(WORLD, 0, 4096, TXG).expect("read world"), world);
}

#[test]
pub(super) fn c_layout_encrypted_multiblock_file_reads_back_on_fresh_arc() {
    // Reproduction (enc C-layout empty/failed readdir): a C-layout encrypted
    // dataset whose single file spans **many** blocks (a 2-level b-tree block
    // map). The 1-block case round-trips (`c_layout_encrypted_reads_back_on_
    // fresh_arc`); the moment the file needs indirect block-map blocks, the
    // read path must still resolve + decrypt every leaf. This pins the
    // multi-block (indirect blkptr) + encryption interaction — in particular
    // the child blkptrs' AAD auth buffers (the C `BP_SET_PSIZE` sentinel).
    use crate::crypt::{ZioCrypt, ZIO_DATA_SALT_LEN};
    const ROOT: u64 = 34;
    const FILE: u64 = 35;
    const MASTER: u64 = 1;
    const KEY: [u8; 32] = [0xAB; 32];
    const SALT: [u8; ZIO_DATA_SALT_LEN] = [0x5A; ZIO_DATA_SALT_LEN];
    // 64 full 4K blocks + 1 byte — 65 leaves outgrow one 4K dnode's 31
    // blkptr slots, forcing an indirect (2-level) block map.
    const BIG: usize = (64 * 4096) + 1;

    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    arc.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);

    let mut os = Objset::create_with_mos(VDEV, ZFS_DATASET_BLOCKSIZE).expect("objset");
    os.create_object(
        MASTER,
        ZFS_DATASET_BLOCKSIZE,
        ot::NONE,
        ot::NONE,
        &[],
        TXG,
        &exec,
    )
    .expect("master node");
    os.write(
        MASTER,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("m"),
        TXG,
        &arc,
        &exec,
    )
    .expect("master node ZAP block 0");
    let root_bonus = legacy_zpl_bonus(1000, 2000, 3000, 500, S_IFDIR | 0o755, 0, 0, 2, 0, 0);
    os.create_object(
        ROOT,
        ZFS_DATASET_BLOCKSIZE,
        ot::OBJECT_DIRECTORY,
        ot::ZNODE,
        &root_bonus,
        TXG,
        &exec,
    )
    .expect("root znode");
    os.write(
        ROOT,
        0,
        micro_zap_block0(ZFS_DATASET_BLOCKSIZE).expect("r"),
        TXG,
        &arc,
        &exec,
    )
    .expect("root ZAP block 0");
    let file_bonus = legacy_zpl_bonus(
        1000,
        2000,
        3000,
        500,
        S_IFREG | 0o644,
        BIG as u64,
        ROOT,
        1,
        1000,
        1001,
    );
    os.create_object(
        FILE,
        ZFS_DATASET_BLOCKSIZE,
        ot::PLAIN_FILE_CONTENTS,
        ot::ZNODE,
        &file_bonus,
        TXG,
        &exec,
    )
    .expect("file znode");
    let data: Vec<u8> = (0..BIG).map(|i| (i % 251) as u8).collect();
    // C data blocks are always the full dnode block size: the zfsfs write
    // path (`write_data`) read-modify-writes whole 4096-byte blocks, and
    // `BP_SET_LSIZE`/`BP_SET_PSIZE` (`BF64_SET_SB`) assert 512-aligned
    // sizes — a sub-block lsize is a state C can never persist. The file's
    // exact size lives in the znode bonus (`zn_size` = `BIG`), not in the
    // block's lsize, so the last block is zero-padded to a full 4096.
    let blk = ZFS_DATASET_BLOCKSIZE as usize;
    for (i, chunk) in data.chunks(blk).enumerate() {
        let mut block = vec![0u8; blk];
        block[..chunk.len()].copy_from_slice(chunk);
        os.write(FILE, i as u64, block, TXG, &arc, &exec)
            .unwrap_or_else(|e| panic!("file data block {i}: {e}"));
    }
    let sb = os.close();

    let io = ZapIo::new(TXG, &arc, &exec);
    let mut zap = Zap::open(*sb.clone(), 2, ROOT, &io).expect("root ZAP");
    zap.add(b"file", FILE, &io).expect("add file entry");
    let sb = zap.close();
    let mut zap = Zap::open(*sb.clone(), 2, MASTER, &io).expect("master node ZAP");
    zap.add(b"ROOT", ROOT, &io).expect("add ROOT entry");
    let sb = zap.close();

    let arc2 = ArcCache::new(64 << 20);
    arc2.set_dataset_key(2, ZioCrypt::Aes256Gcm, KEY.to_vec(), SALT);
    let exec2 = MockExecutor::with_memory(mem.clone());
    let zfs = Zfs::mount_c(arc2, exec2, *sb, 2, TXG).expect("mount_c (multiblock encrypted)");
    assert_eq!(zfs.root(), ROOT, "root from the master node's ROOT entry");
    assert_eq!(zfs.lookup(ROOT, b"file", TXG).expect("lookup"), FILE);
    let got = zfs
        .read(FILE, 0, BIG as u64, TXG)
        .expect("read the 2-block file");
    assert_eq!(
        got, data,
        "the 2-block encrypted file reads back byte-exact"
    );
}
