// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: send / receive (full + resumable streams).

use super::*;
use super::common::*;

pub(super) const SEND_FD: u64 = 7;

/// Capture a `zfs send` stream of `zfs` over an in-memory pipe (the C
/// send-to-fd path, stood in by [`MemFdIo`]).
pub(super) fn capture_send(zfs: &Zfs, begin: &SendBegin) -> Vec<u8> {
    let io = MemFdIo::new();
    io.register(SEND_FD, Vec::new());
    let mut w = StreamWriter::new(io, SEND_FD);
    zfs.send(TXG, &mut w, begin).expect("Zfs::send");
    let io = w.into_inner();
    io.written(SEND_FD)
}

/// Receive `bytes` into a fresh device (C `zfs receive` into a new
/// dataset: a new objset, not an existing `Zfs`) and mount the result as
/// a `Zfs` (validating the ZIL-replay-on-mount path of a received
/// dataset).
pub(super) fn receive_and_mount(bytes: &[u8], resumable: bool) -> (Zfs, Option<ResumeToken>) {
    let mem = fresh_mem();
    let exec = MockExecutor::with_memory(mem.clone());
    let arc = ArcCache::new(64 << 20);
    let mut os = Objset::create(VDEV, ZFS_DATASET_BLOCKSIZE).expect("create");
    let io = MemFdIo::new();
    io.register(SEND_FD, bytes.to_vec());
    let mut r = StreamReader::new(io, SEND_FD);
    let state = recv_full(&mut os, &arc, TXG, &exec, &mut r, resumable).expect("recv_full");
    drop(os);
    (Zfs::mount(arc, exec, TXG).expect("mount"), state)
}

#[test]
pub(super) fn send_roundtrip_mounts_and_reads_back() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    zfs.mkdir(root, b"sub", TXG, 100, 0, 0, 0o755).unwrap();
    let zoid = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
    let data: Vec<u8> = (0..10_000usize).map(|i| (i % 251) as u8).collect();
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    zfs.fsync(zoid, TXG).unwrap();

    // The send precondition (C `zfs send` → `zfs_sync`): a ZIL-clean
    // dataset. The real flow mounts first — and [`Zfs::mount`] cleans the
    // ZIL — so remount to drop the in-flight log before sending. (The ZIL
    // log blocks live in pool space and are *not* part of the stream, so
    // a dirty ZIL would leave a dangling `zh_log` after receive.)
    drop(zfs);
    let zfs = reopen(&mem);

    let begin = SendBegin {
        drr_type: DMU_OST_ZFS,
        toguid: 0xDEAD,
        creation_time: 100,
        toname: "tank/data".to_string(),
        ..Default::default()
    };
    let bytes = capture_send(&zfs, &begin);
    assert!(!bytes.is_empty());

    // The received dataset mounts as a valid ZPL dataset with the same
    // contents.
    let (recv, state) = receive_and_mount(&bytes, false);
    assert!(state.is_none());
    assert_eq!(recv.lookup(root, b"a", TXG).unwrap(), zoid);
    assert_eq!(recv.read(zoid, 0, 10_000, TXG).unwrap(), data);
    let entries = recv.readdir(root, TXG).unwrap();
    assert!(entries.iter().any(|(n, _)| n == "a"));
    assert!(entries.iter().any(|(n, _)| n == "sub"));
}

#[test]
pub(super) fn send_resumable_stream_yields_a_resume_state() {
    let mem = fresh_mem();
    let zfs = make_fs(mem.clone());
    // A **fresh** send: no `DMU_BACKUP_FEATURE_RESUMING` (C sets that only
    // on a `zfs send -t` resume). Trackability comes from the `receive -s`
    // intent, not the stream (C `dmu_recv_begin_sync`, gated on
    // `drc_resumable` alone).
    let begin = SendBegin {
        drr_type: DMU_OST_ZFS,
        toname: "tank/data".to_string(),
        ..Default::default()
    };
    let bytes = capture_send(&zfs, &begin);
    // The resumable intent on a fresh stream seeds the state.
    let (_recv, state) = receive_and_mount(&bytes, true);
    assert!(state.is_some());
    // …but the same fresh stream without the intent yields none.
    let (_recv, state) = receive_and_mount(&bytes, false);
    assert!(state.is_none());
}

#[test]
pub(super) fn send_resuming_stream_is_not_reseeded() {
    let mem = fresh_mem();
    let zfs = make_fs(mem.clone());
    // A `zfs send -t` resume: the RESUMING bit + the resume position.
    // C `dmu_recv_resume_begin_sync` uses the dataset's *saved* state — it
    // does **not** re-seed — so the driver yields `None` here (a fresh
    // target has no saved state).
    let begin = SendBegin {
        drr_type: DMU_OST_ZFS,
        featureflags: DMU_BACKUP_FEATURE_RESUMING,
        resume_object: ZFS_ROOT_OBJECT,
        resume_offset: 0,
        toname: "tank/data".to_string(),
        ..Default::default()
    };
    let bytes = capture_send(&zfs, &begin);
    let (_recv, state) = receive_and_mount(&bytes, true);
    assert!(state.is_none(), "a resume stream is not re-seeded");
}

// -- K5 D3.3: the ZPL data-plane's [`SpaceSink`] reports --------------
