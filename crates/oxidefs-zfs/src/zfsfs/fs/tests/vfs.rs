// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: the VFS operation set (create / read / write / rename / link / projid).

use super::common::*;
use super::*;

#[test]
pub(super) fn create_write_read_roundtrip() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"hello", TXG, 100, 0, 0, 0o644).unwrap();
    let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
    let newsize = zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    assert_eq!(newsize, 4096);
    let got = zfs.read(zoid, 0, 4096, TXG).unwrap();
    assert_eq!(got, data);
    let st = zfs.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_size, 4096);
    assert_eq!(st.st_mode & S_IFMT, S_IFREG);
    let entries = zfs.readdir(root, TXG).unwrap();
    assert!(entries.iter().any(|(n, z)| n == "hello" && *z == zoid));
}

#[test]
pub(super) fn mkdir_readdir_unlink() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let d = zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
    assert_eq!(zfs.getattr(d, TXG).unwrap().st_mode & S_IFMT, S_IFDIR);
    let f = zfs.create(d, b"inner", TXG, 100, 0, 0, 0o644).unwrap();
    assert!(zfs
        .readdir(d, TXG)
        .unwrap()
        .iter()
        .any(|(n, _)| n == "inner"));
    let _ = f;
    zfs.unlink(d, b"inner", TXG).unwrap();
    assert!(zfs.readdir(d, TXG).unwrap().is_empty());
    zfs.rmdir(root, b"sub", TXG).unwrap();
    assert!(zfs.readdir(root, TXG).unwrap().is_empty());
}

#[test]
pub(super) fn rename_moves_entry() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"old", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.rename(root, b"old", root, b"new", TXG).unwrap();
    assert_eq!(zfs.lookup(root, b"new", TXG).unwrap(), zoid);
    assert!(matches!(
        zfs.lookup(root, b"old", TXG),
        Err(Error::NotFound)
    ));
}

#[test]
pub(super) fn sparse_read_is_zeros() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"sparse", TXG, 100, 0, 0, 0o644).unwrap();
    // Write only the second 4 KiB block; the first is a hole.
    let data = vec![0xABu8; 4096];
    zfs.write(zoid, 4096, &data, TXG, 200).unwrap();
    let first = zfs.read(zoid, 0, 4096, TXG).unwrap();
    assert!(first.iter().all(|&b| b == 0));
    let second = zfs.read(zoid, 4096, 4096, TXG).unwrap();
    assert_eq!(second, data);
}

#[test]
pub(super) fn truncate_sets_size() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"t", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
    zfs.truncate(zoid, 100, TXG).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 100);
}

#[test]
pub(super) fn setattr_updates_mode_and_size() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"m", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.setattr(
        zoid,
        ZFS_SET_MODE | ZFS_SET_SIZE,
        0o600,
        0,
        0,
        1234,
        0,
        0,
        TXG,
        300,
    )
    .unwrap();
    let st = zfs.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_mode & !S_IFMT, 0o600);
    assert_eq!(st.st_size, 1234);
}

// -- P1.7 projid (D10 surface: `zfs project -s/-g` on a znode) ---------

#[test]
pub(super) fn set_get_projid_roundtrip() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"p", TXG, 100, 1000, 2000, 0o644).unwrap();
    // Unset by default (C `ZFS_DEFAULT_PROJID` == 0).
    assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 0);
    zfs.set_projid(zoid, 42, TXG).unwrap();
    assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 42);
    // The `znode` accessor surfaces it too, and the record round-trips
    // with the new 128-byte field (uid/gid/mode all intact).
    let zn = zfs.znode(zoid, TXG).unwrap();
    assert_eq!(zn.projid(), 42);
    assert_eq!(zn.rec.zn_uid, 1000);
    assert_eq!(zn.rec.zn_gid, 2000);
    assert_eq!(zn.rec.zn_mode & !S_IFMT, 0o644);
    // Reset clears it back to the default.
    zfs.set_projid(zoid, 0, TXG).unwrap();
    assert_eq!(zfs.get_projid(zoid, TXG).unwrap(), 0);
}

#[test]
pub(super) fn set_projid_rejects_directory() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let dir = zfs
        .mkdir(ZFS_ROOT_OBJECT, b"d", TXG, 100, 0, 0, 0o755)
        .unwrap();
    assert!(matches!(
        zfs.set_projid(dir, 42, TXG),
        Err(Error::IsADirectory)
    ));
}

#[test]
pub(super) fn set_get_projid_missing_zoid() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let missing = ZFS_ROOT_OBJECT + 1000; // never allocated
    assert!(matches!(
        zfs.set_projid(missing, 42, TXG),
        Err(Error::NotFound)
    ));
    assert!(matches!(zfs.get_projid(missing, TXG), Err(Error::NotFound)));
}

#[test]
pub(super) fn already_exists_is_rejected() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    zfs.create(root, b"x", TXG, 100, 0, 0, 0o644).unwrap();
    assert!(matches!(
        zfs.create(root, b"x", TXG, 100, 0, 0, 0o644),
        Err(Error::AlreadyExists)
    ));
}

#[test]
pub(super) fn unlink_refuses_a_directory() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    zfs.mkdir(root, b"d", TXG, 100, 0, 0, 0o755).unwrap();
    assert!(matches!(
        zfs.unlink(root, b"d", TXG),
        Err(Error::NotPermitted)
    ));
}

#[test]
pub(super) fn rmdir_refuses_nonempty() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let d = zfs.mkdir(root, b"full", TXG, 100, 0, 0, 0o755).unwrap();
    zfs.create(d, b"kid", TXG, 100, 0, 0, 0o644).unwrap();
    assert!(matches!(
        zfs.rmdir(root, b"full", TXG),
        Err(Error::NotEmpty)
    ));
}

#[test]
pub(super) fn read_on_directory_is_eisdir() {
    let mem = fresh_mem();
    let zfs = make_fs(mem.clone());
    assert!(matches!(
        zfs.read(ZFS_ROOT_OBJECT, 0, 4, TXG),
        Err(Error::IsADirectory)
    ));
}

#[test]
pub(super) fn link_creates_a_second_name_for_the_same_object() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
    let data: Vec<u8> = (0..2048u16).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    // Both names resolve to the same zoid.
    zfs.link(root, b"src", root, b"dst", TXG).unwrap();
    assert_eq!(zfs.lookup(root, b"src", TXG).unwrap(), zoid);
    assert_eq!(zfs.lookup(root, b"dst", TXG).unwrap(), zoid);
    // The data is shared: reading either name returns the same bytes.
    let via_src = zfs.read(zoid, 0, 2048, TXG).unwrap();
    assert_eq!(via_src, data);
    let st = zfs.getattr(zoid, TXG).unwrap();
    assert_eq!(st.st_nlink, 2);
    // Both entries are visible in the directory.
    let entries = zfs.readdir(root, TXG).unwrap();
    assert!(entries.iter().any(|(n, z)| n == "src" && *z == zoid));
    assert!(entries.iter().any(|(n, z)| n == "dst" && *z == zoid));
}

#[test]
pub(super) fn link_unlink_first_name_keeps_the_second() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
    let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    zfs.link(root, b"a", root, b"b", TXG).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 2);
    // Unlink one name: the object survives under the other name.
    zfs.unlink(root, b"a", TXG).unwrap();
    assert!(matches!(zfs.lookup(root, b"a", TXG), Err(Error::NotFound)));
    assert_eq!(zfs.lookup(root, b"b", TXG).unwrap(), zoid);
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 1);
    // The data is still intact through the surviving name.
    assert_eq!(zfs.read(zoid, 0, 1024, TXG).unwrap(), data);
}

#[test]
pub(super) fn link_then_unlink_both_frees_the_object() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
    let data: Vec<u8> = (0..1024usize).map(|i| i as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    zfs.link(root, b"a", root, b"b", TXG).unwrap();
    // First unlink drops the count to 1 (not freed yet).
    zfs.unlink(root, b"a", TXG).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_nlink, 1);
    // Second unlink is the last link: the object is freed.
    zfs.unlink(root, b"b", TXG).unwrap();
    // The record is gone (a freed zoid is a hole).
    assert!(matches!(zfs.getattr(zoid, TXG), Err(Error::NotFound)));
    assert!(zfs.readdir(root, TXG).unwrap().is_empty());
}

#[test]
pub(super) fn link_refuses_a_directory() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    zfs.mkdir(root, b"d", TXG, 100, 0, 0, 0o755).unwrap();
    assert!(matches!(
        zfs.link(root, b"d", root, b"dlink", TXG),
        Err(Error::NotPermitted)
    ));
}

#[test]
pub(super) fn link_refuses_an_existing_target() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.create(root, b"dst", TXG, 100, 0, 0, 0o644).unwrap();
    assert!(matches!(
        zfs.link(root, b"src", root, b"dst", TXG),
        Err(Error::AlreadyExists)
    ));
    let _ = zoid;
}

#[test]
pub(super) fn link_writes_to_the_shared_object_through_either_name() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"src", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.write(zoid, 0, &vec![0x11u8; 1024], TXG, 200).unwrap();
    zfs.link(root, b"src", root, b"dst", TXG).unwrap();
    // Overwrite through the second name; the first sees the change.
    zfs.write(zoid, 0, &vec![0x22u8; 1024], TXG, 300).unwrap();
    assert_eq!(zfs.read(zoid, 0, 1024, TXG).unwrap(), vec![0x22u8; 1024]);
}

// -- send (K6-10) ------------------------------------------------------
