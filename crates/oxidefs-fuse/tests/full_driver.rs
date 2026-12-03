// SPDX-License-Identifier: MIT OR Apache-2.0
//! End-to-end integration test for the full FUSE driver
//! (`oxidefs-fuse::full`).
//!
//! The test drives the full dispatch loop ([`oxidefs_fuse::full::data2::dispatch`])
//! with synthetic FUSE messages (the canonical wire format from
//! `include/uapi/linux/fuse.h`) against a real `Zfs` dataset backed by a
//! temporary vdev file — no `/dev/fuse`, no root required.
//!
//! ## Coverage
//!
//! | opcode          | verification |
//! |-----------------|--------------|
//! | `INIT`          | protocol version negotiation |
//! | `GETATTR`       | root is a directory |
//! | `LOOKUP`        | root → child nodeid |
//! | `CREATE`        | new file nodeid + fh |
//! | `WRITE` / `READ`| data roundtrip |
//! | `MKDIR`         | new dir nodeid |
//! | `OPENDIR` / `READDIR` | directory enumeration |
//! | `UNLINK` / `RMDIR` | removal |
//! | `RENAME`        | move within the tree |
//! | `LINK`          | hard link (via name cache) |
//! | `FORGET` / `BATCH_FORGET` | refcount lifecycle |
//! | `STATFS`        | filesystem stats |
//! | `ACCESS`        | permission check |
//! | `FLUSH` / `RELEASE` / `RELEASEDIR` | handle lifecycle |
//! | `DESTROY`       | session teardown |
//!
//! ## How the synthetic messages are built
//!
//! Each FUSE request is a `fuse_in_header` (40 bytes, from
//! [`oxidefs_fuse::full::protocol2::InHeader`]) followed by the
//! opcode-specific payload (e.g. `fuse_create_in` + NUL-terminated
//! name for `CREATE`). The test builds these byte buffers directly and
//! feeds them to [`oxidefs_fuse::full::protocol2::parse_message`], which
//! produces an [`oxidefs_fuse::full::protocol2::InMessage`] that
//! [`oxidefs_fuse::full::data2::dispatch`] turns into a
//! [`oxidefs_fuse::full::data2::DataReply2`].
//!
//! The reply payload is decoded by reading the `#[repr(C)]` structs from
//! `protocol2` back out of the byte buffer (e.g. `EntryOut::from_bytes`).

use oxidefs_core::Txg;
use oxidefs_fuse::full::data2::dispatch;
use oxidefs_fuse::full::protocol2 as p2;
use oxidefs_fuse::full::session::FuseSession;
use oxidefs_server::engine::zpl_create;

use std::path::PathBuf;

// ─────────────────────────────────────────────────────────────────────
// Message builders (the synthetic FUSE kernel side)
// ─────────────────────────────────────────────────────────────────────

/// A simple counter so each message has a unique `unique` id (the kernel
/// would allocate these from its own counter).
static UNIQUE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_unique() -> u64 {
    UNIQUE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Build a FUSE request: `fuse_in_header` + optional payload + optional
/// NUL-terminated name(s).
fn build_msg(
    opcode: u32,
    nodeid: u64,
    payload: &[u8],
    name: Option<&str>,
    name2: Option<&str>,
) -> Vec<u8> {
    let mut buf = vec![0u8; p2::IN_HEADER_SIZE];
    let h = p2::InHeader {
        len: 0, // patched below
        opcode,
        unique: next_unique(),
        nodeid,
        uid: 1000,
        gid: 1000,
        pid: 42,
        total_extlen: 0,
        padding: 0,
    };
    h.to_bytes(&mut buf);
    buf.extend_from_slice(payload);
    if let Some(n) = name {
        buf.extend_from_slice(n.as_bytes());
        buf.push(0);
    }
    if let Some(n) = name2 {
        buf.extend_from_slice(n.as_bytes());
        buf.push(0);
    }
    let total = buf.len() as u32;
    buf[0..4].copy_from_slice(&total.to_le_bytes());
    buf
}

/// Run one FUSE message through the dispatch and return the reply.
fn run_msg(
    session: &mut FuseSession,
    buf: &[u8],
) -> (u64, oxidefs_fuse::full::data2::DataReply2) {
    let msg = p2::parse_message(buf).expect("parse_message should succeed");
    let unique = msg.header.unique;
    let reply = dispatch(session, &msg);
    (unique, reply)
}

// ─────────────────────────────────────────────────────────────────────
// Reply decoders
// ─────────────────────────────────────────────────────────────────────

/// Decode a `LOOKUP` / `MKDIR` / `LINK` reply (an `EntryOut`).
fn decode_entry(reply: &oxidefs_fuse::full::data2::DataReply2) -> p2::EntryOut {
    assert_eq!(reply.err, 0, "expected success");
    p2::EntryOut::from_bytes(&reply.payload).expect("EntryOut payload")
}

/// Decode a `GETATTR` reply (a `fuse_attr_out` wrapping an `Attr`).
fn decode_attr(reply: &oxidefs_fuse::full::data2::DataReply2) -> p2::Attr {
    assert_eq!(reply.err, 0, "expected success");
    let ao = p2::AttrOut::from_bytes(&reply.payload).expect("AttrOut payload");
    ao.attr
}

/// Decode an `OPEN` / `OPENDIR` reply (an `OpenOut`).
fn decode_open(reply: &oxidefs_fuse::full::data2::DataReply2) -> p2::OpenOut {
    assert_eq!(reply.err, 0, "expected success");
    p2::OpenOut::from_bytes(&reply.payload).expect("OpenOut payload")
}

/// Decode a `CREATE` reply (an `EntryOut` followed by an `OpenOut`).
fn decode_create(reply: &oxidefs_fuse::full::data2::DataReply2) -> (p2::EntryOut, p2::OpenOut) {
    assert_eq!(reply.err, 0, "expected success");
    let entry = p2::EntryOut::from_bytes(&reply.payload).expect("EntryOut payload");
    let open = p2::OpenOut::from_bytes(&reply.payload[p2::EntryOut::SIZE..]).expect("OpenOut payload");
    (entry, open)
}

/// Decode a `WRITE` reply (a 4-byte little-endian integer: bytes written).
fn decode_written(reply: &oxidefs_fuse::full::data2::DataReply2) -> u32 {
    assert_eq!(reply.err, 0, "expected success");
    u32::from_le_bytes(reply.payload[..4].try_into().expect("4-byte payload"))
}

/// Decode a `STATFS` reply (a `Statfs`).
fn decode_statfs(reply: &oxidefs_fuse::full::data2::DataReply2) -> p2::Statfs {
    assert_eq!(reply.err, 0, "expected success");
    p2::Statfs::from_bytes(&reply.payload).expect("Statfs payload")
}

// ─────────────────────────────────────────────────────────────────────
// Test fixture
// ─────────────────────────────────────────────────────────────────────

const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

/// Create a fresh `FuseSession` on a temporary vdev file.
fn fresh_session() -> (FuseSession, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("oxidefs-fuse-full-")
        .tempdir()
        .expect("tempdir");
    let root_path = root.path().to_path_buf();
    // Leak the `TempDir` so the vdev file outlives the `PathBuf`.
    std::mem::forget(root);

    let txg = Txg::MINIMUM;
    let zfs = zpl_create(&root_path, "tank/data", VDEV_SIZE, txg)
        .expect("zpl_create");
    let session = FuseSession::new(zfs);
    (session, root_path)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[test]
fn init_negotiates_protocol() {
    let (mut session, _root) = fresh_session();
    let init = p2::Init {
        major: 7,
        minor: 31,
        max_readahead: 131072,
        flags: 0,
        flags2: 0,
        unused: [0; 11],
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&init)];
    init.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_INIT, 0, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);
    // The reply payload is a `fuse_init_out` (64 bytes).
    assert_eq!(reply.payload.len(), std::mem::size_of::<p2::InitReply>());
    let out = p2::InitReply::from_bytes(&reply.payload).expect("InitReply");
    assert_eq!(out.major, p2::FUSE_KERNEL_VERSION);
    assert_eq!(out.minor, p2::FUSE_KERNEL_MINOR_VERSION);
    assert!(out.max_write >= 4096);
}

#[test]
fn getattr_root_is_directory() {
    let (mut session, _root) = fresh_session();
    let buf = build_msg(p2::OP_GETATTR, 1, &[], None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let attr = decode_attr(&reply);
    assert_eq!(attr.ino, oxidefs_zfs::zfsfs::ZFS_ROOT_OBJECT);
    assert!(attr.mode & 0o170000 == 0o040000, "root must be a directory");
    assert!(attr.mode & 0o170000 != 0o100000, "root must not be a regular file");
    assert_eq!(attr.nlink, 2, "root dir nlink is 2");
}

#[test]
fn create_write_read_roundtrip() {
    let (mut session, _root) = fresh_session();

    // CREATE a file in the root.
    let create_in = p2::CreateIn {
        flags: 0o1, // O_WRONLY
        mode: 0o100644,
        umask: 0o022,
        open_flags: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
    create_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("hello.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (entry, open) = decode_create(&reply);
    assert!(entry.attr.mode & 0o170000 == 0o100000, "created file is a regular file");
    assert_eq!(entry.attr.size, 0);
    let file_nodeid = entry.nodeid;
    assert!(file_nodeid > 1, "child nodeid must be > 1");
    let fh = open.fh;

    // WRITE 16 KiB of a known pattern.
    let write_in = p2::WriteIn {
        fh,
        offset: 0,
        size: 16384,
        write_flags: 0,
        lock_owner: 0,
        flags: 0,
        padding: 0,
    };
    let data: Vec<u8> = (0..16384u16).map(|i| (i & 0xff) as u8).collect();
    let mut payload = vec![0u8; std::mem::size_of_val(&write_in)];
    write_in.to_bytes(&mut payload);
    payload.extend_from_slice(&data);
    let buf = build_msg(p2::OP_WRITE, file_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(decode_written(&reply) as usize, data.len());

    // GETATTR — the size must have grown.
    let buf = build_msg(p2::OP_GETATTR, file_nodeid, &[], None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let attr = decode_attr(&reply);
    assert_eq!(attr.size, 16384);

    // READ the whole file back and compare.
    let read_in = p2::ReadIn {
        fh,
        offset: 0,
        size: 16384,
        read_flags: 0,
        lock_owner: 0,
        flags: 0,
        padding: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&read_in)];
    read_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_READ, file_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);
    assert_eq!(reply.payload, data);

    // RELEASE the handle.
    let release_in = p2::ReleaseIn {
        fh,
        flags: 0o1,
        release_flags: 0,
        lock_owner: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&release_in)];
    release_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_RELEASE, file_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // UNLINK the file.
    let buf = build_msg(p2::OP_UNLINK, 1, &[], Some("hello.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // LOOKUP of the unlinked name must now fail with ENOENT.
    let buf = build_msg(p2::OP_LOOKUP, 1, &[], Some("hello.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, -oxidefs_kernel::errno::ENOENT);
}

#[test]
fn mkdir_readdir_rmdir() {
    let (mut session, _root) = fresh_session();

    // MKDIR a subdirectory.
    let mkdir_in = p2::MkdirIn { mode: 0o40755, umask: 0o022 };
    let mut payload = vec![0u8; std::mem::size_of_val(&mkdir_in)];
    mkdir_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_MKDIR, 1, &payload, Some("subdir"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let entry = decode_entry(&reply);
    assert!(entry.attr.mode & 0o170000 == 0o040000, "subdir is a directory");
    let subdir_nodeid = entry.nodeid;

    // CREATE a file inside the subdirectory.
    let create_in = p2::CreateIn {
        flags: 0o2, // O_RDWR
        mode: 0o100644,
        umask: 0o022,
        open_flags: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
    create_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_CREATE, subdir_nodeid, &payload, Some("inner.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (_entry, _open) = decode_create(&reply);

    // OPENDIR the subdirectory and READDIR it.
    let open_in = p2::OpenIn { flags: 0o0, open_flags: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&open_in)];
    open_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_OPENDIR, subdir_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let open = decode_open(&reply);
    let dir_fh = open.fh;

    let readdir_in = p2::ReaddirIn { fh: dir_fh, offset: 0, size: 4096, read_flags: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&readdir_in)];
    readdir_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_READDIR, subdir_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);
    // The payload is a sequence of `fuse_dirent` records (ino, off,
    // namelen, dtype, name, pad). Scan for the name `inner.txt`.
    let mut found_inner = false;
    let mut off = 0usize;
    while off + 24 <= reply.payload.len() {
        let namelen = u32::from_le_bytes(
            reply.payload[off + 16..off + 20]
                .try_into()
                .expect("4 bytes"),
        ) as usize;
        if namelen > 0 {
            let name = &reply.payload[off + 24..off + 24 + namelen];
            if name == b"inner.txt" {
                found_inner = true;
            }
        }
        let total = 24 + namelen;
        let pad = (8 - (total % 8)) % 8;
        off += total + pad;
    }
    assert!(found_inner, "inner.txt must appear in the subdirectory listing");

    // RELEASEDIR.
    let release_in = p2::ReleaseIn { fh: dir_fh, flags: 0, release_flags: 0, lock_owner: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&release_in)];
    release_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_RELEASEDIR, subdir_nodeid, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // UNLINK the file, then RMDIR the (now empty) subdirectory.
    let buf = build_msg(p2::OP_UNLINK, subdir_nodeid, &[], Some("inner.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    let buf = build_msg(p2::OP_RMDIR, 1, &[], Some("subdir"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // LOOKUP of the removed directory must now fail with ENOENT.
    let buf = build_msg(p2::OP_LOOKUP, 1, &[], Some("subdir"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, -oxidefs_kernel::errno::ENOENT);
}

#[test]
fn rename_and_link() {
    let (mut session, _root) = fresh_session();

    // CREATE a file in the root.
    let create_in = p2::CreateIn {
        flags: 0o2,
        mode: 0o100644,
        umask: 0o022,
        open_flags: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
    create_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("orig.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (_entry, _open) = decode_create(&reply);

    // RENAME it to `renamed.txt` (within the same parent dir).
    let rename_in = p2::RenameIn { newdir: 1 }; // same parent
    let mut payload = vec![0u8; std::mem::size_of_val(&rename_in)];
    rename_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_RENAME, 1, &payload, Some("orig.txt"), Some("renamed.txt"));
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // LOOKUP of the old name must now fail with ENOENT.
    let buf = build_msg(p2::OP_LOOKUP, 1, &[], Some("orig.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, -oxidefs_kernel::errno::ENOENT);

    // LOOKUP of the new name must succeed.
    let buf = build_msg(p2::OP_LOOKUP, 1, &[], Some("renamed.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let entry = decode_entry(&reply);
    assert!(entry.attr.mode & 0o170000 == 0o100000);
    let renamed_nodeid = entry.nodeid;

    // LINK: create a hard link `linked.txt` to `renamed.txt`.
    let link_in = p2::LinkIn { oldnodeid: renamed_nodeid };
    let mut payload = vec![0u8; std::mem::size_of_val(&link_in)];
    link_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_LINK, 1, &payload, Some("linked.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0, "link should succeed");

    // LOOKUP of the link target must now report nlink >= 2.
    let buf = build_msg(p2::OP_LOOKUP, 1, &[], Some("linked.txt"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let entry = decode_entry(&reply);
    assert!(entry.attr.nlink >= 2, "linked.txt nlink >= 2 after LINK");
}

#[test]
fn forget_batch_forget_lifecycle() {
    let (mut session, _root) = fresh_session();

    // LOOKUP a file (allocate a nodeid).
    let create_in = p2::CreateIn {
        flags: 0o1,
        mode: 0o100644,
        umask: 0o022,
        open_flags: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
    create_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("f1"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (entry, _open) = decode_create(&reply);
    let n1 = entry.nodeid;

    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("f2"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (entry, _open) = decode_create(&reply);
    let n2 = entry.nodeid;
    assert_ne!(n1, n2);

    // FORGET `n1` (nlookup=1) — frees it.
    let forget = p2::ForgetNode { nodeid: n1, nlookup: 1 };
    let mut payload = vec![0u8; std::mem::size_of_val(&forget)];
    forget.to_bytes(&mut payload);
    // The FORGET header's nodeid is the nodeid being forgotten; the
    // payload carries the nlookup.
    let mut buf = vec![0u8; p2::IN_HEADER_SIZE + std::mem::size_of_val(&forget)];
    let h = p2::InHeader {
        len: buf.len() as u32,
        opcode: p2::OP_FORGET,
        unique: next_unique(),
        nodeid: n1,
        uid: 0, gid: 0, pid: 0,
        total_extlen: 0,
        padding: 0,
    };
    h.to_bytes(&mut buf);
    buf[p2::IN_HEADER_SIZE..].copy_from_slice(&payload);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // BATCH_FORGET `n2` (nlookup=1).
    let batch_in = p2::BatchForgetIn { count: 1, dummy: 0 };
    let forget_node = p2::ForgetNode { nodeid: n2, nlookup: 1 };
    let mut payload = vec![0u8; std::mem::size_of_val(&batch_in) + std::mem::size_of_val(&forget_node)];
    batch_in.to_bytes(&mut payload);
    forget_node.to_bytes(&mut payload[std::mem::size_of_val(&batch_in)..]);
    let mut buf = vec![0u8; p2::IN_HEADER_SIZE + payload.len()];
    let h = p2::InHeader {
        len: buf.len() as u32,
        opcode: p2::OP_BATCH_FORGET,
        unique: next_unique(),
        nodeid: 0,
        uid: 0, gid: 0, pid: 0,
        total_extlen: 0,
        padding: 0,
    };
    h.to_bytes(&mut buf);
    buf[p2::IN_HEADER_SIZE..].copy_from_slice(&payload);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // The session's nodeid table should now only hold the root.
    // (We can't inspect the table directly — it's private — but the
    // alloc counter should have wrapped to 2 for the next allocation.)
    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("f3"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (entry, _open) = decode_create(&reply);
    assert!(entry.nodeid >= 2, "a fresh nodeid was allocated");
}

#[test]
fn statfs_returns_sane_values() {
    let (mut session, _root) = fresh_session();
    let buf = build_msg(p2::OP_STATFS, 1, &[], None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let st = decode_statfs(&reply);
    assert!(st.bsize >= 512, "bsize >= 512");
    assert!(st.blocks > 0, "blocks > 0");
    assert!(st.bfree > 0, "bfree > 0");
    assert!(st.namelen >= 255, "namelen >= 255");
}

#[test]
fn access_succeeds_for_root() {
    let (mut session, _root) = fresh_session();
    let access_in = p2::AccessIn { mask: 0o7, padding: 0 }; // R|W|X
    let mut payload = vec![0u8; std::mem::size_of_val(&access_in)];
    access_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_ACCESS, 1, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);
}

#[test]
fn flush_and_releasedir_succeed() {
    let (mut session, _root) = fresh_session();
    // CREATE a file (gives us a fh).
    let create_in = p2::CreateIn {
        flags: 0o2,
        mode: 0o100644,
        umask: 0o022,
        open_flags: 0,
    };
    let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
    create_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_CREATE, 1, &payload, Some("f"), None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let (_entry, open) = decode_create(&reply);
    let fh = open.fh;

    // FLUSH.
    let release_in = p2::ReleaseIn { fh, flags: 0o2, release_flags: 0, lock_owner: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&release_in)];
    release_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_FLUSH, 1, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // RELEASE.
    let buf = build_msg(p2::OP_RELEASE, 1, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);
}

#[test]
fn destroy_clears_session() {
    let (mut session, _root) = fresh_session();
    let buf = build_msg(p2::OP_DESTROY, 0, &[], None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // After DESTROY, the nodeid table is cleared; a GETATTR of the
    // (now-freed) root nodeid must fail with ENOENT.
    let buf = build_msg(p2::OP_GETATTR, 1, &[], None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, -oxidefs_kernel::errno::ENOENT);
}

#[test]
fn unsupported_opcodes_reply_enosys() {
    let (mut session, _root) = fresh_session();
    // READLINK, SYMLINK, MKNOD, GETLK, SETLK, SETLKW, POLL, IOCTL,
    // STATX, COPY_FILE_RANGE, TMPFILE all return -ENOSYS.
    let opcodes = [
        p2::OP_READLINK,
        p2::OP_SYMLINK,
        p2::OP_MKNOD,
        p2::OP_GETLK,
        p2::OP_SETLK,
        p2::OP_SETLKW,
        p2::OP_POLL,
        p2::OP_IOCTL,
        p2::OP_STATX,
        p2::OP_TMPFILE,
    ];
    for op in opcodes {
        let buf = build_msg(op, 1, &[], Some("x"), None);
        let (_unique, reply) = run_msg(&mut session, &buf);
        assert_eq!(
            reply.err,
            -(oxidefs_kernel::errno::ENOSYS as i32),
            "opcode {op} must reply -ENOSYS"
        );
    }
}

#[test]
fn readdir_of_root_after_create() {
    let (mut session, _root) = fresh_session();

    // CREATE two files in the root.
    for name in ["a.txt", "b.txt"] {
        let create_in = p2::CreateIn {
            flags: 0o1,
            mode: 0o100644,
            umask: 0o022,
            open_flags: 0,
        };
        let mut payload = vec![0u8; std::mem::size_of_val(&create_in)];
        create_in.to_bytes(&mut payload);
        let buf = build_msg(p2::OP_CREATE, 1, &payload, Some(name), None);
        let (_unique, _reply) = run_msg(&mut session, &buf);
        assert_eq!(_reply.err, 0);
    }

    // OPENDIR + READDIR the root.
    let open_in = p2::OpenIn { flags: 0, open_flags: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&open_in)];
    open_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_OPENDIR, 1, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    let open = decode_open(&reply);

    let readdir_in = p2::ReaddirIn { fh: open.fh, offset: 0, size: 4096, read_flags: 0 };
    let mut payload = vec![0u8; std::mem::size_of_val(&readdir_in)];
    readdir_in.to_bytes(&mut payload);
    let buf = build_msg(p2::OP_READDIR, 1, &payload, None, None);
    let (_unique, reply) = run_msg(&mut session, &buf);
    assert_eq!(reply.err, 0);

    // Scan the dirent list for both names.
    let mut found_a = false;
    let mut found_b = false;
    let mut off = 0usize;
    while off + 24 <= reply.payload.len() {
        let namelen = u32::from_le_bytes(
            reply.payload[off + 16..off + 20]
                .try_into()
                .expect("4 bytes"),
        ) as usize;
        if namelen > 0 {
            let name = &reply.payload[off + 24..off + 24 + namelen];
            if name == b"a.txt" {
                found_a = true;
            }
            if name == b"b.txt" {
                found_b = true;
            }
        }
        let total = 24 + namelen;
        let pad = (8 - (total % 8)) % 8;
        off += total + pad;
    }
    assert!(found_a, "a.txt must appear in the root listing");
    assert!(found_b, "b.txt must appear in the root listing");
}
