// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: send / receive (full, raw, resumable, incremental).

use super::common::*;
use super::*;

/// K6-10: `Pool::send` → capture the stream; `Pool::receive` → replay
/// into a fresh dataset; the received dataset mounts and reads back.
#[test]
pub(super) fn send_receive_roundtrip_engine() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_send_recv");
    let root = root.path();
    let payload = make_source_dataset(root);

    // Send: capture the stream over an in-memory pipe.
    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };
    assert!(!bytes.is_empty());

    // Receive: replay the stream into a fresh dataset (non-resumable → no
    // resume state).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let state = pool
            .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
            .expect("receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }

    // The received dataset mounts as a valid ZPL dataset with the payload.
    let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
    let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
        payload
    );
}

/// K6-12: `Pool::send(.., raw=true, ..)` advertises the feature set a
/// `zfs send --raw` would on an unencrypted dataset (C `setup_featureflags`:
/// `COMPRESSED` plus the fresh-pool raw slice, the encrypted-only `RAW` bit
/// absent), and the stream still round-trips into a fresh dataset that
/// mounts and reads back (md5 parity).
#[test]
pub(super) fn raw_send_receive_roundtrip_engine() {
    use oxidefs_core::cabi::{
        dmu_get_featureflags, dmu_get_stream_hdrtype, DMU_BACKUP_FEATURE_RAW, DMU_SUBSTREAM,
    };
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_raw_send_recv");
    let root = root.path();
    let payload = make_source_dataset(root);

    // Raw send: capture the stream over an in-memory pipe.
    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, true, false)
            .expect("raw send");
        io.written(FD)
    };
    assert!(!bytes.is_empty());

    // The BEGIN is a substream advertising the unencrypted raw feature set,
    // and never the encrypted-only `RAW` bit.
    {
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("raw BEGIN").expect("a record");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            dmu_get_stream_hdrtype(b.drr_versioninfo),
            DMU_SUBSTREAM,
            "a raw stream is a substream"
        );
        let flags = dmu_get_featureflags(b.drr_versioninfo);
        let raw_slice = DMU_BACKUP_FEATURE_COMPRESSED
            | DMU_BACKUP_FEATURE_SA_SPILL
            | DMU_BACKUP_FEATURE_EMBED_DATA
            | DMU_BACKUP_FEATURE_LZ4
            | DMU_BACKUP_FEATURE_ZSTD
            | DMU_BACKUP_FEATURE_LARGE_BLOCKS
            | DMU_BACKUP_FEATURE_LARGE_DNODE;
        assert_eq!(
            flags, raw_slice,
            "raw BEGIN carries exactly the unencrypted raw feature set"
        );
        assert_eq!(
            flags & DMU_BACKUP_FEATURE_RAW,
            0,
            "RAW bit is encrypted-only"
        );
    }

    // Receive: replay the raw stream into a fresh dataset.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let state = pool
            .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
            .expect("raw receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }

    // The received dataset mounts and reads back the payload.
    let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
    let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
        payload
    );
}

/// K6-10: receiving over an existing target is refused without `force`,
/// and replaced with it (C `zfs receive`'s `-F`). The target check runs
/// once the stream type is known (C reads the BEGIN first), so the
/// fixture drives a real full stream.
#[test]
pub(super) fn receive_refuses_existing_and_forces() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_recv_force");
    let root = root.path();
    let payload = make_source_dataset(root);

    // A full stream of the source (the target check needs the stream
    // type, which is only known after the BEGIN).
    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };

    // A pre-existing target: non-force is refused.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("copy", TXG).expect("target");
        zpl_create(root, "tank/copy", VDEV_SIZE, TXG).expect("format target");

        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let err = pool
            .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
            .unwrap_err();
        assert_eq!(err, Error::AlreadyExists);
    }

    // ...and force destroys + replaces it with the received content.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        pool.receive("tank/copy", VDEV_SIZE, TXG, io, FD, true, false)
            .expect("force receive");
    }
    let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
    let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
        payload
    );
}

/// K6-14 (O14 D4): `receive -F` onto a destination that **has snapshots**
/// is refused — C `zfs_receive_one` (the `ZFS_IOC_SNAPSHOT_LIST_NEXT`
/// check) says the user must destroy them first (`destination has
/// snapshots (eg. ...)`), it never destroys them implicitly. OX must
/// refuse the same way (and leave the target + snapshot intact).
#[test]
pub(super) fn receive_refuses_a_force_overwrite_when_the_target_has_snapshots() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_recv_force_snaps");
    let root = root.path();
    make_source_dataset(root);

    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };

    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.create_dataset("copy", TXG).expect("target");
    zpl_create(root, "tank/copy", VDEV_SIZE, TXG).expect("format target");
    pool.snapshot("copy", "keep", TXG)
        .expect("snapshot the target");

    let io = MemFdIo::new();
    io.register(FD, bytes);
    let err = pool
        .receive("tank/copy", VDEV_SIZE, TXG, io, FD, true, false)
        .unwrap_err();
    assert!(
        matches!(
            &err,
            Error::Other(msg) if msg.contains("destination 'tank/copy' has snapshots (eg. tank/copy@keep)")
                && msg.contains("must destroy them to overwrite it")
        ),
        "the refusal carries C's two-line text: {err:?}"
    );
    drop(pool);

    // The target **and** its snapshot survive (C refuses before destroying).
    let pool = Pool::open(root, "tank", TXG).expect("reopen");
    let copy = pool.dataset("tank/copy").expect("the target is intact");
    assert!(
        copy.snap_lookup("keep").is_some(),
        "the target's snapshot survived the refused overwrite"
    );
}

/// K6-14 (O14 D4): `receive -F` onto a **clone** destination is refused
/// (C `zfs_receive_one`'s `dds_origin` check: `destination '...' is a
/// clone\nmust destroy it to overwrite it`) — OX must not silently destroy
/// the clone.
#[test]
pub(super) fn receive_refuses_a_force_overwrite_of_a_clone_target() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_recv_force_clone");
    let root = root.path();
    make_source_dataset(root);
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("data", "s1", TXG).expect("anchor snap");
        pool.clone("data@s1", "copy", TXG)
            .expect("the clone target");
    }

    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };

    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    let io = MemFdIo::new();
    io.register(FD, bytes);
    let err = pool
        .receive("tank/copy", VDEV_SIZE, TXG, io, FD, true, false)
        .unwrap_err();
    assert!(
        matches!(
            &err,
            Error::Other(msg) if msg.contains("destination 'tank/copy' is a clone")
                && msg.contains("must destroy it to overwrite it")
        ),
        "the refusal carries C's two-line text: {err:?}"
    );
    drop(pool);

    // The clone survives (its origin bookkeeping is intact).
    let pool = Pool::open(root, "tank", TXG).expect("reopen");
    let copy = pool.dataset("tank/copy").expect("the clone is intact");
    assert_ne!(copy.dd.dd_origin_obj, 0, "the clone is still a clone");
}

/// K6-14 (O14 D4): a **snapshot-named** target (`tank/new@s1`) is refused
/// — C creates the filesystem **and** the snapshot from the stream, which
/// this engine does not model; it must refuse rather than create a dataset
/// record with a `@` in its name (refuse-never-corrupt).
#[test]
pub(super) fn receive_refuses_a_snapshot_target() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_recv_snap_target");
    let root = root.path();
    make_source_dataset(root);

    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };

    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    let io = MemFdIo::new();
    io.register(FD, bytes);
    let err = pool
        .receive("tank/new@s1", VDEV_SIZE, TXG, io, FD, false, false)
        .unwrap_err();
    assert!(
        matches!(
            &err,
            Error::Other(msg) if msg.contains("cannot receive to 'tank/new@s1': receiving to a snapshot target is not supported yet")
        ),
        "the refusal is honest (no fake success): {err:?}"
    );

    // No dataset was created — neither a `@`-named record nor a head.
    assert!(
        pool.dataset("tank/new@s1").is_none(),
        "no `@`-named dataset record"
    );
    assert!(pool.dataset("tank/new").is_none(), "no head either");
}

/// K6-7/K6-8 (X04): the resumable send/receive flow (C `zfs receive -s`
/// + `zfs send -t`). A **complete** `-s` receive clears the resume state
/// (C `dmu_recv_end_sync` — `receive_resume_token` reads `-`) and lands
/// the payload; a **truncated** `-s` receive keeps the partial target
/// `INCONSISTENT` with its advanced resume state and yields the token (C
/// `dmu_recv_cleanup_ds`'s keep branch, `drc_resumable &&
/// drc_should_save`); a truncated receive **without** `-s` rolls the
/// partial back (the destroy branch); and `send -t <token>` resumes the
/// **source** from the token (a `DMU_BACKUP_FEATURE_RESUMING` stream
/// carrying the resume position) so the resume receive completes the
/// target — payload parity, state cleared.
#[test]
pub(super) fn send_receive_resumable_flow() {
    use oxidefs_core::cabi::{
        dmu_get_featureflags, dmu_get_stream_hdrtype, DMU_BACKUP_FEATURE_RESUMING, DMU_SUBSTREAM,
    };
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_k6_recv_resume");
    let root = root.path();
    let payload = make_source_dataset(root);

    // A full stream of the source.
    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("send");
        io.written(FD)
    };
    assert!(!bytes.is_empty());

    // 1) A complete `-s` receive: `Completed` with the resume state
    // cleared (C `dmu_recv_end_sync` — `receive_resume_token` reads `-`).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let state = pool
            .receive("tank/copy1", VDEV_SIZE, TXG, io, FD, false, true)
            .expect("complete -s receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
        let ds = pool.dataset("tank/copy1").expect("ds");
        assert!(!ds.has_resume_receive_state());
        assert!(!ds.ds.is_inconsistent());
        let zfs = zpl_mount(root, "tank/copy1", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
        assert_eq!(
            zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
            payload
        );
    }

    // 2) A truncated `-s` receive (the stream cut mid-body): `Truncated
    // { token }` — the partial target is kept `INCONSISTENT` with its
    // advanced resume state (C `dmu_recv_cleanup_ds`'s keep branch), and
    // the token names the **source** (C `drr_toname`, `@--head--`
    // included — stored verbatim, as C `dsl_dataset_set_resume_*` does).
    let cut = bytes[..bytes.len() / 2].to_vec();
    let token = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, cut.clone());
        let state = pool
            .receive("tank/copy2", VDEV_SIZE, TXG, io, FD, false, true)
            .expect("a truncated -s receive keeps the partial");
        let ReceiveOutcome::Truncated { token } = state else {
            panic!("a truncated -s receive yields the resume token");
        };
        let ds = pool.dataset("tank/copy2").expect("ds");
        assert!(ds.ds.is_inconsistent(), "the partial is INCONSISTENT");
        assert!(ds.has_resume_receive_state());
        assert_eq!(token.to_name.as_deref(), Some("tank/data@--head--"));
        assert_eq!(
            token.to_guid,
            Some(pool.dataset("tank/data").expect("src").ds.ds_guid)
        );
        assert!(token.object.unwrap_or(0) >= 1);
        assert!(token.offset.is_some());
        assert!(token.bytes.is_some());
        token
    };

    // 2b) A truncated receive *without* `-s` rolls the partial back (C
    // `dmu_recv_cleanup_ds`'s destroy branch — no dataset, no state).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, cut);
        assert!(pool
            .receive("tank/copy3", VDEV_SIZE, TXG, io, FD, false, false)
            .is_err());
        assert!(pool.dataset("tank/copy3").is_none());
    }

    // 3) `send -t <token>` resumes the source from the token (C
    // `zfs_send_resume`): a `DMU_BACKUP_FEATURE_RESUMING` stream whose
    // BEGIN carries the resume position (both keys, even a zero offset —
    // C `setup_resume_points` adds both when resuming; the receiver's
    // `resume_check` requires both).
    let resume_bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send_resume(&token, TXG, io, FD, false)
            .expect("send -t");
        io.written(FD)
    };
    assert!(!resume_bytes.is_empty(), "the resume stream is non-empty");
    {
        let io = MemFdIo::new();
        io.register(FD, resume_bytes.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("resume BEGIN").expect("a record");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            dmu_get_stream_hdrtype(b.drr_versioninfo),
            DMU_SUBSTREAM,
            "a resume stream is a substream"
        );
        assert_ne!(
            dmu_get_featureflags(b.drr_versioninfo) & DMU_BACKUP_FEATURE_RESUMING,
            0,
            "a `send -t` stream carries RESUMING"
        );
        let nvl = oxidefs_nvpair::Nvlist::unpack(&rec.payload).expect("nvlist");
        assert_eq!(nvl.get_u64("resume_object"), token.object);
        assert_eq!(nvl.get_u64("resume_offset"), token.offset);
    }

    // 4) The resume receive completes the partial target: `Completed`,
    // payload parity, and the resume state cleared (C
    // `dmu_recv_end_sync` — `receive_resume_token` reads `-` again).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, resume_bytes);
        let state = pool
            .receive("tank/copy2", VDEV_SIZE, TXG, io, FD, false, true)
            .expect("resume receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
        let ds = pool.dataset("tank/copy2").expect("ds");
        assert!(!ds.has_resume_receive_state());
        assert!(!ds.ds.is_inconsistent());
        let zfs = zpl_mount(root, "tank/copy2", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
        assert_eq!(
            zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
            payload
        );
    }
}

// -- K6-13: engine incremental send (`-i from`) -------------------------

/// K6-13: `Pool::send(.., Some(from), ..)` drives a real birth-gated delta.
/// The anchor must be an earlier snapshot of the same head; the stream is a
/// valid `BEGIN … END` carrying the ancestor guid, keeps only the blocks
/// born after the snapshot (smaller than the full send), and a cross-head
/// anchor is refused (C `not an earlier snapshot from the same fs`).
#[test]
pub(super) fn incremental_send_from_snapshot_engine() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    const TXG2: Txg = Txg::from_u64(2);

    let root = temp_root("eng_k613_send");
    let root = root.path();
    make_source_dataset(root); // base state, written + synced at TXG

    // A from-snapshot at TXG, then a modification at a later txg (new
    // blocks born after the snapshot).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "base", TXG).expect("snap base");
    }
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
            .expect("after");
        zfs.fsync(f, TXG2).expect("fsync");
        zfs.sync(TXG2).expect("sync"); // ZIL-clean
    }

    // The full send: every block (base + delta).
    let full = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false)
            .expect("full");
        io.written(FD)
    };

    // The delta send: only the blocks born after the snapshot.
    let delta = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .expect("delta");
        io.written(FD)
    };

    assert!(!delta.is_empty(), "delta is non-empty");
    assert!(
        delta.len() < full.len(),
        "delta ({} bytes) < full ({} bytes) — pre-snapshot blocks dropped",
        delta.len(),
        full.len()
    );

    // The delta's BEGIN record carries a nonzero ancestor guid.
    {
        let io = MemFdIo::new();
        io.register(FD, delta.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("delta BEGIN").expect("a record");
        assert_eq!(rec.header.drr_type, 0, "first record is DRR_BEGIN");
        let b = rec.header.as_drr_begin();
        assert!(b.drr_fromguid != 0, "delta carries the ancestor guid");
    }

    // A cross-head anchor is refused (C `not an earlier snapshot…`).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("other", TXG).expect("other");
        pool.snapshot("tank/other", "base", TXG)
            .expect("snap other");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let err = pool
            .send(
                "tank/data",
                Some("tank/other@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other("not an earlier snapshot from the same fs".to_string())
        );
    }
}

// -- K6-13: engine incremental receive (a delta onto an existing head) --

/// K6-13: an incremental stream (`drr_fromguid != 0`) is applied onto an
/// existing head: the target's most-recent snapshot (the chain is
/// newest-first) must be the delta's anchor, and the delta's blocks are
/// replayed onto the head (the base state preserved).
///
/// This engine does not implement C's "modified since the most recent
/// snapshot" gate (C `ETXTBSY`; it needs the head's birth txg, which this
/// engine doesn't track), so the only fixture that passes the guid gate
/// is the source's **own** head — whose `@base` snapshot is its most
/// recent (a locally-created snapshot on a second head would carry a
/// fresh guid and be refused, as C refuses it too).
#[test]
pub(super) fn incremental_receive_onto_existing_head() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    const TXG2: Txg = Txg::from_u64(2);

    let root = temp_root("eng_k613_recv");
    let root = root.path();
    let payload = make_source_dataset(root); // base state (file `f`)

    // A from-snapshot at TXG, then a modification at a later txg (new
    // blocks born after the snapshot).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "base", TXG).expect("snap base");
    }
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
            .expect("after");
        zfs.fsync(f, TXG2).expect("fsync");
        zfs.sync(TXG2).expect("sync"); // ZIL-clean
    }

    // The delta stream, anchored at `tank/data@base`'s guid.
    let delta = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .expect("delta send");
        io.written(FD)
    };
    assert!(!delta.is_empty(), "delta is non-empty");

    // The gate passes (`tank/data`'s most-recent snapshot is `@base` —
    // the delta's anchor): the delta applies onto the head.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, delta);
        let state = pool
            .receive("tank/data", VDEV_SIZE, TXG, io, FD, false, false)
            .expect("incremental receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }

    // The head carries both the base and the delta (the base state
    // survived — this catches a loss-of-base and a silent no-op).
    let zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
    let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
    let got = zfs.read(f, 0, (3 * 4096 + 11) as u64, TXG).expect("read");
    assert_eq!(&got[..payload.len()], payload.as_slice());
    assert_eq!(&got[3 * 4096..], b"delta-bytes");
}

/// K6-13: the incremental gate — an absent target is refused with the C
/// `cannot receive incremental stream: destination … does not exist`
/// wording, and a target whose most-recent snapshot is not the delta's
/// anchor is refused with the C `… most recent snapshot of … does not
/// match incremental source` wording (a locally-created snapshot carries
/// a fresh guid; a snapshot-less head has no anchor at all).
#[test]
pub(super) fn incremental_receive_gates_the_target() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    const TXG2: Txg = Txg::from_u64(2);

    let root = temp_root("eng_k613_recv_gate");
    let root = root.path();
    make_source_dataset(root);
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "base", TXG).expect("snap base");
    }
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
            .expect("after");
        zfs.fsync(f, TXG2).expect("fsync");
        zfs.sync(TXG2).expect("sync");
    }
    let delta = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .expect("delta send");
        io.written(FD)
    };

    // An absent target.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, delta.clone());
        let err = pool
            .receive("tank/nodst", VDEV_SIZE, TXG, io, FD, false, false)
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other(
                "cannot receive incremental stream: destination 'tank/nodst' does not exist"
                    .to_string()
            )
        );
    }

    // A target whose most-recent snapshot is a local one (a fresh guid).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("dst", TXG).expect("dst");
        zpl_create(root, "tank/dst", VDEV_SIZE, TXG).expect("format dst");
        pool.snapshot("tank/dst", "base", TXG).expect("snap dst");
        let io = MemFdIo::new();
        io.register(FD, delta.clone());
        let err = pool
            .receive("tank/dst", VDEV_SIZE, TXG, io, FD, false, false)
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other(
                "cannot receive incremental stream: most recent snapshot of tank/dst does not match incremental source"
                    .to_string()
            )
        );
    }

    // A snapshot-less head (no anchor at all).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("plain", TXG).expect("plain");
        zpl_create(root, "tank/plain", VDEV_SIZE, TXG).expect("format");
        let io = MemFdIo::new();
        io.register(FD, delta);
        let err = pool
            .receive("tank/plain", VDEV_SIZE, TXG, io, FD, false, false)
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other(
                "cannot receive incremental stream: most recent snapshot of tank/plain does not match incremental source"
                    .to_string()
            )
        );
    }
}

/// X02 (parity): the incremental guid gate above only discriminates when
/// the snapshots of two heads carry **distinct** guids — and the gate's
/// fixture must mirror the `ofs` CLI flow, where every dataset is created
/// in its **own** `Pool::open` cycle (separate processes).
///
/// Regression: the open path used to install a fresh fixed-seed
/// deterministic RNG (`SplitMixEntropy::default()`), so the first draw of
/// every new open — hence every dataset created in a separate `ofs`
/// invocation — replayed the **same** guid. The mismatched-anchor delta
/// was then accepted (the `tank/dst` case above stayed green only because
/// it created both snapshots inside one open cycle, where the counter
/// advances and the draws differ).
#[test]
pub(super) fn incremental_receive_rejects_a_mismatched_anchor_across_opens() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_x02_cross_open");
    let root = root.path();
    make_source_dataset(root);
    // A second head (created in its own open cycle, as `ofs create` does).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("alt", TXG).expect("alt");
    }
    zpl_create(root, "tank/alt", VDEV_SIZE, TXG).expect("format alt");

    // Two snapshots, each in its **own** open cycle (the `ofs snapshot`
    // shape): the anchor (`data@base`) and a local one on `alt`.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "base", TXG)
            .expect("snap data@base");
    }
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/alt", "base", TXG)
            .expect("snap alt@base");
    }

    // Root cause: the cross-open draws must be distinct.
    let g_anchor = {
        let pool = Pool::open(root, "tank", TXG).expect("open");
        pool.pool
            .dataset_by_name("tank/data@base")
            .expect("data@base")
            .ds
            .ds_guid
    };
    let g_alt = {
        let pool = Pool::open(root, "tank", TXG).expect("open");
        pool.pool
            .dataset_by_name("tank/alt@base")
            .expect("alt@base")
            .ds
            .ds_guid
    };
    assert_ne!(
        g_anchor, g_alt,
        "snapshots created in separate open cycles must draw distinct guids"
    );

    let delta = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .expect("delta send");
        io.written(FD)
    };
    assert!(!delta.is_empty());

    // Positive: the delta into the true anchor still applies.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, delta.clone());
        let state = pool
            .receive("tank/data", VDEV_SIZE, TXG, io, FD, false, false)
            .expect("delta into the true anchor");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }

    // Negative: the mismatched anchor is refused (C wording) — the X02 pin.
    let err = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, delta);
        pool.receive("tank/alt", VDEV_SIZE, TXG, io, FD, false, false)
            .unwrap_err()
    };
    assert_eq!(
        err,
        Error::Other(
            "cannot receive incremental stream: most recent snapshot of tank/alt does not match incremental source"
                .to_string()
        )
    );
}

// -- W5: C-shape (SpaPool) send / receive ---------------------------------

/// A C-shape pool (one file-backed vdev) with an in-pool dataset carrying
/// `payload` (written + committed — ZIL-clean, the send precondition): the
/// W5 C-shape send / receive source.
fn make_c_shape_source(root: &Path) -> Vec<u8> {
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
        pool.sync()
            .expect("commit the dataset (wire the data objset)");
    }
    let payload: Vec<u8> = (0..4096 * 3).map(|i| (i % 251) as u8).collect();
    {
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount in pool");
        let root_obj = mount.root();
        let zoid = mount
            .create(root_obj, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create the file");
        mount
            .write(zoid, 0, &payload, TXG, FIXED_NOW)
            .expect("write");
        mount.commit().expect("commit (adopt the sb + sync)");
    }
    payload
}

/// W5.1 + W5.2 (X01): the C-shape send / receive round trip —
/// `SpaPool::send` (over the in-pool C data plane, `zpl_mount_c`) captures
/// a `zfs send` stream of the in-pool dataset; `SpaPool::receive` (full
/// path: create → sync (wire the HOLE `ds_bp`) → replay the body into the
/// target's data objset at the DMU level (the pre-allocated golden tree's
/// objects reconcile — C `receive_handle_existing_object` never rejects)
/// → commit) lands it into a fresh in-pool dataset; the received dataset
/// is C-re-importable — a fresh pool open mounts it and reads the payload
/// back byte-exact.
#[test]
pub(super) fn spa_send_receive_roundtrip_c_shape() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_w5_spa_send_recv");
    let root = root.path();
    let payload = make_c_shape_source(root);

    // Send: capture the stream over an in-memory pipe (the C-shape source
    // is an in-pool dataset — the data plane is the pool's mount).
    let bytes = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false, None)
            .expect("send");
        io.written(FD)
    };
    assert!(!bytes.is_empty());

    // Receive: replay the stream into a fresh in-pool dataset (the full
    // path — the target is created, its data objset wired at sync, and the
    // body replayed onto it).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let state = pool
            .receive("tank/copy", 0, TXG, io, FD, false, false)
            .unwrap_or_else(|e| panic!("receive failed: {e:?}"));
        assert!(matches!(state, ReceiveOutcome::Completed));
        let ds = pool
            .spa
            .dsl()
            .dataset_by_name("tank/copy")
            .expect("the target exists");
        assert!(
            !ds.ds.is_inconsistent(),
            "a completed receive is consistent"
        );
        assert!(
            !ds.has_resume_receive_state(),
            "no resume state on a plain receive"
        );
    }

    // C-re-importability: a fresh pool open mounts the received dataset and
    // reads the payload back byte-exact.
    let mount = zpl_mount_in_pool(root, "tank/copy", TXG).expect("mount the copy");
    let zoid = mount
        .lookup(mount.root(), b"f", TXG)
        .expect("lookup the file");
    assert_eq!(
        mount
            .read(zoid, 0, payload.len() as u64, TXG)
            .expect("read"),
        payload
    );
}

/// W5.2 (X03/X04): the C-shape resumable send / receive flow (C
/// `zfs receive -s` + `zfs send -t`), the C-shape mirror of
/// [`send_receive_resumable_flow`]: a **complete** `-s` receive clears the
/// resume state and lands the payload; a **truncated** `-s` receive keeps
/// the partial in-pool target `INCONSISTENT` with its advanced resume
/// state and yields the token (C `dmu_recv_cleanup_ds`'s keep branch);
/// a truncated receive **without** `-s` rolls the partial back (C's
/// destroy branch — no dataset left); and `send -t <token>` resumes the
/// **source** (a `DMU_BACKUP_FEATURE_RESUMING` stream over the in-pool
/// mount) so the resume receive completes the target — payload parity,
/// state cleared.
#[test]
pub(super) fn spa_send_receive_resumable_flow_c_shape() {
    use oxidefs_core::cabi::{
        dmu_get_featureflags, dmu_get_stream_hdrtype, DMU_BACKUP_FEATURE_RESUMING, DMU_SUBSTREAM,
    };
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_w5_spa_recv_resume");
    let root = root.path();
    let payload = make_c_shape_source(root);

    // A full stream of the C-shape source.
    let bytes = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data", None, TXG, io, FD, false, false, None)
            .expect("send");
        io.written(FD)
    };
    assert!(!bytes.is_empty());

    // 1) A complete `-s` receive: `Completed`, resume state cleared, and
    // the payload lands (C `dmu_recv_end_sync`).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let state = pool
            .receive("tank/copy1", 0, TXG, io, FD, false, true)
            .expect("complete -s receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
        let ds = pool.spa.dsl().dataset_by_name("tank/copy1").expect("ds");
        assert!(!ds.has_resume_receive_state());
        assert!(!ds.ds.is_inconsistent());
    }
    let mount = zpl_mount_in_pool(root, "tank/copy1", TXG).expect("mount copy1");
    let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup");
    assert_eq!(
        mount
            .read(zoid, 0, payload.len() as u64, TXG)
            .expect("read"),
        payload
    );
    drop(mount);

    // 2) A truncated `-s` receive (the stream cut mid-body): `Truncated
    // { token }` — the partial in-pool target is kept `INCONSISTENT` with
    // its advanced resume state (C `dmu_recv_cleanup_ds`'s keep branch),
    // and the token names the **source** (C `drr_toname`, `@--head--`
    // included — stored verbatim, as C `dsl_dataset_set_resume_*` does).
    let cut = bytes[..bytes.len() / 2].to_vec();
    let token = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, cut.clone());
        let state = pool
            .receive("tank/copy2", 0, TXG, io, FD, false, true)
            .expect("a truncated -s receive keeps the partial");
        let ReceiveOutcome::Truncated { token } = state else {
            panic!("a truncated -s receive yields the resume token");
        };
        let ds = pool.spa.dsl().dataset_by_name("tank/copy2").expect("ds");
        assert!(ds.ds.is_inconsistent(), "the partial is INCONSISTENT");
        assert!(ds.has_resume_receive_state());
        assert_eq!(token.to_name.as_deref(), Some("tank/data@--head--"));
        assert_eq!(
            token.to_guid,
            Some(
                pool.spa
                    .dsl()
                    .dataset_by_name("tank/data")
                    .expect("src")
                    .ds
                    .ds_guid
            )
        );
        assert!(token.object.unwrap_or(0) >= 1);
        assert!(token.offset.is_some());
        assert!(token.bytes.is_some());
        token
    };

    // 2b) A truncated receive *without* `-s` rolls the partial back (C
    // `dmu_recv_cleanup_ds`'s destroy branch — no dataset, no state).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, cut);
        assert!(pool
            .receive("tank/copy3", 0, TXG, io, FD, false, false)
            .is_err());
        assert!(
            pool.spa.dsl().dataset_by_name("tank/copy3").is_none(),
            "the rolled-back target is destroyed"
        );
    }

    // 3) `send -t <token>` resumes the source from the token (C
    // `zfs_send_resume`, the C-shape mirror over the in-pool mount): a
    // `DMU_BACKUP_FEATURE_RESUMING` stream whose BEGIN carries the resume
    // position (both keys — the receiver's `resume_check` requires both).
    let resume_bytes = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send_resume(&token, TXG, io, FD, false, None)
            .expect("send -t");
        io.written(FD)
    };
    assert!(!resume_bytes.is_empty(), "the resume stream is non-empty");
    {
        let io = MemFdIo::new();
        io.register(FD, resume_bytes.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("resume BEGIN").expect("a record");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            dmu_get_stream_hdrtype(b.drr_versioninfo),
            DMU_SUBSTREAM,
            "a resume stream is a substream"
        );
        assert_ne!(
            dmu_get_featureflags(b.drr_versioninfo) & DMU_BACKUP_FEATURE_RESUMING,
            0,
            "a `send -t` stream carries RESUMING"
        );
        let nvl = oxidefs_nvpair::Nvlist::unpack(&rec.payload).expect("nvlist");
        assert_eq!(nvl.get_u64("resume_object"), token.object);
        assert_eq!(nvl.get_u64("resume_offset"), token.offset);
    }

    // 4) The resume receive completes the partial target: `Completed`,
    // payload parity, and the resume state cleared (C
    // `dmu_recv_end_sync`).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, resume_bytes);
        let state = pool
            .receive("tank/copy2", 0, TXG, io, FD, false, true)
            .expect("resume receive");
        assert!(matches!(state, ReceiveOutcome::Completed));
        let ds = pool.spa.dsl().dataset_by_name("tank/copy2").expect("ds");
        assert!(!ds.has_resume_receive_state());
        assert!(!ds.ds.is_inconsistent());
    }
    let mount = zpl_mount_in_pool(root, "tank/copy2", TXG).expect("mount copy2");
    let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup");
    assert_eq!(
        mount
            .read(zoid, 0, payload.len() as u64, TXG)
            .expect("read"),
        payload
    );
}

// -- W5.4 (X02-A): snapshot-base send (`zfs send <head>@<tag>`) -----------

/// A `DRR_BEGIN.drr_toname` (a NUL-terminated `[c_char]` array) as a
/// Rust string.
fn drr_toname_str(toname: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = toname
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8(bytes).expect("toname is UTF-8")
}

/// W5.4 (X02-A): `SpaPool::send` of a **snapshot`
/// W5.4 (X02-A): `SpaPool::send` of a **snapshot** (C `zfs send
/// <head>@<tag>`): the BEGIN carries the snapshot's own identity (its
/// guid, its name **without** `@--head--`, its creation time, and no
/// ancestor — a base send), the body is non-empty, and the stream lands
/// in a fresh in-pool target that reads the snapshot's payload back
/// byte-exact. A post-snapshot head write (the X02 harness shape
/// a.bin → @s1 → b.bin) does not disturb the base prefix.
#[test]
pub(super) fn snapshot_base_send_c_shape() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_x02a_c_shape");
    let root = root.path();
    let payload = make_c_shape_source(root);

    // A snapshot at the base state, then a post-snapshot write on the
    // head (the superset base must still carry the snapshot's data).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        pool.spa
            .snapshot("tank/data", "s1", &crate::spa_engine::RealTime)
            .expect("snapshot 'tank/data@s1'");
        pool.sync().expect("sync the snapshot");
    }
    {
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount");
        let zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup");
        mount
            .write(zoid, payload.len() as u64, b"post-snapshot", TXG, FIXED_NOW)
            .expect("post-snapshot write");
        mount.commit().expect("commit");
    }

    // The snapshot's identity (what the BEGIN must carry).
    let (snap_guid, snap_time) = {
        let pool = SpaPool::open(root, "tank").expect("open");
        let snap = pool
            .spa
            .dsl()
            .dataset_by_name("tank/data@s1")
            .expect("the snapshot");
        (snap.ds.ds_guid, snap.ds.ds_creation_time)
    };

    // The snapshot base send (previously refused with `NotSupported`).
    let bytes = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data@s1", None, TXG, io, FD, false, false, None)
            .expect("the snapshot base send");
        io.written(FD)
    };
    assert!(!bytes.is_empty(), "the snapshot base body is non-empty");

    // The BEGIN carries the snapshot's identity: its guid, its name (no
    // `@--head--`), its creation time, and no ancestor.
    {
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("snapshot BEGIN").expect("a record");
        assert_eq!(rec.header.drr_type, 0, "first record is DRR_BEGIN");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            b.drr_toguid, snap_guid,
            "the BEGIN names the snapshot's guid"
        );
        assert_eq!(drr_toname_str(&b.drr_toname), "tank/data@s1");
        assert_eq!(b.drr_creation_time, snap_time);
        assert_eq!(b.drr_fromguid, 0, "a base send has no ancestor");
    }

    // The stream lands in a fresh in-pool target; the snapshot's payload
    // reads back byte-exact (the superset may also carry the
    // post-snapshot write — the base prefix is the invariant).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let state = pool
            .receive("tank/copys1", 0, TXG, io, FD, false, false)
            .unwrap_or_else(|e| panic!("receive failed: {e:?}"));
        assert!(matches!(state, ReceiveOutcome::Completed));
    }
    let mount = zpl_mount_in_pool(root, "tank/copys1", TXG).expect("mount the copy");
    let zoid = mount
        .lookup(mount.root(), b"f", TXG)
        .expect("lookup the file");
    assert_eq!(
        mount
            .read(zoid, 0, payload.len() as u64, TXG)
            .expect("read"),
        payload
    );
}

/// W5.4 (X02-A): the C-faithful incremental gate for a C-shape delta — a
/// post-snapshot **dnode-only** modification (the root directory gains the
/// dentry `g`: the root znode's bonus changes, no new level-0 block for
/// that znode) must still appear in the `-i` delta as the parent znode's
/// `DRR_OBJECT`. C gates on the dnode-array block's logical birth
/// (`traverse_visitbp`) and emits **every** slot of a COW'd block (C
/// `send_cb`'s `ZB_DNODE_LEVEL` has no per-object check); the legacy
/// per-object level-0/spill birth gate dropped it — the X02 delta lost the
/// dentry and the new file was invisible on the receiver. The new file's
/// znode + data must be present too.
///
/// The receive-side is a sanity check: the base stream (a full send,
/// `drr_fromguid == 0`) lands in a fresh target and `f` reads back
/// byte-exact (the shared-objset base send is a **superset** — it may also
/// carry the post-snapshot dentry; the base prefix — `f` — is the
/// invariant). The combined base + delta into a **single** fresh target
/// (the cross-A oxide-receive pattern) and the "delta into the anchor
/// head" flow are **not** checked here: oxide's C-shape delta receive has
/// two further residuals (a delta replay onto an existing head corrupts the
/// head's state; a completed base receive does not create C's
/// `dmu_recv_end_sync` target-snapshot stamping, so a delta cannot anchor
/// onto a freshly base-received target). The cross-harness covers the full
/// round-trip with C as the receiver.
#[test]
pub(super) fn snapshot_delta_send_c_shape_dnode_only() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_x02a_delta");
    let root = root.path();
    let base_payload = make_c_shape_source(root);

    // Snapshot at the base state, then the post-snapshot dentry addition:
    // a second file `g` (the root znode's bonus/dentry change — the
    // dnode-only modification — plus its new znode object and data).
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        pool.spa
            .snapshot("tank/data", "s1", &crate::spa_engine::RealTime)
            .expect("snapshot 'tank/data@s1'");
        pool.sync().expect("sync the snapshot");
    }
    // C semantics: a block's logical birth is the txg of the sync that
    // commits it — the post-snapshot write must land in the pool's *next*
    // sync txg (a stale txg would be misread as pre-snapshot).
    let post_txg = Txg::from_u64({
        let pool = SpaPool::open(root, "tank").expect("open");
        let t = pool.spa.txg.lock();
        if t.open_txg().is_some() {
            t.current_txg()
        } else {
            t.current_txg() + 1
        }
    });
    let (root_obj, g_zoid, g_payload) = {
        let g_payload: Vec<u8> = (0..2048).map(|i| ((i * 7) % 251) as u8).collect();
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount");
        let root_obj = mount.root();
        let g_zoid = mount
            .create(root_obj, b"g", post_txg, FIXED_NOW, 0, 0, 0o644)
            .expect("create the second file");
        mount
            .write(g_zoid, 0, &g_payload, post_txg, FIXED_NOW)
            .expect("write g");
        mount.commit().expect("commit (the post-snapshot delta)");
        (root_obj, g_zoid, g_payload)
    };

    // The base stream (the snapshot's state) and the `-i` delta (s1 → head).
    let base = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data@s1", None, TXG, io, FD, false, false, None)
            .expect("the base send");
        io.written(FD)
    };
    assert!(!base.is_empty(), "the base body is non-empty");

    let delta = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@s1"),
                TXG,
                io,
                FD,
                false,
                false,
                None,
            )
            .expect("the delta send");
        io.written(FD)
    };
    assert!(!delta.is_empty(), "the delta body is non-empty");

    // The delta's shape (C `zfs send -i` for this change): the parent
    // znode (the dnode-only modification) is present as a `DRR_OBJECT`, the
    // new file's znode + data are present, and the parent znode is not
    // inside any `DRR_FREEOBJECTS` run.
    {
        let io = MemFdIo::new();
        io.register(FD, delta.clone());
        let mut r = StreamReader::new(io, FD);
        let mut objects: Vec<u64> = Vec::new();
        let mut writes: Vec<u64> = Vec::new();
        let mut frees: Vec<(u64, u64)> = Vec::new();
        let mut first = true;
        while let Some(rec) = r.next_record().expect("read the delta record") {
            let t = rec.header.drr_type;
            if first {
                first = false;
                assert_eq!(t, 0, "the delta opens with DRR_BEGIN");
            }
            match t {
                1 => objects.push(rec.header.as_drr_object().drr_object),
                2 => {
                    let f = rec.header.as_drr_freeobjects();
                    frees.push((f.drr_firstobj, f.drr_numobjs));
                }
                3 => writes.push(rec.header.as_drr_write().drr_object),
                _ => {}
            }
        }
        assert!(
            objects.contains(&root_obj),
            "the delta carries the parent znode (the dnode-only modification) — got OBJECTs {objects:?}"
        );
        assert!(
            objects.contains(&g_zoid),
            "the delta carries the new file's znode — got OBJECTs {objects:?}"
        );
        assert!(
            writes.contains(&g_zoid),
            "the delta carries the new file's data — got WRITEs {writes:?}"
        );
        assert!(
            !frees
                .iter()
                .any(|&(firstobj, numobjs)| (firstobj..firstobj + numobjs).contains(&root_obj)),
            "the parent znode is not inside a FREEOBJECTS run — got {frees:?}"
        );
    }

    // Receive-side (the supported flows). This test's **core** is the
    // send-side shape pin above (the X02-A fix); the receive half is a
    // sanity check that the base stream lands in a fresh target.
    //
    // The base stream (a full send, `drr_fromguid == 0`) into a fresh target:
    // `f` reads back byte-exact (the shared-objset base send is a **superset**
    // — it may also carry the post-snapshot dentry; the base prefix — `f` —
    // is the invariant).
    //
    // The combined "base + delta into a **single** fresh target" (the cross-A
    // oxide-receive pattern) and the "delta into the anchor head" flow are NOT
    // checked here because oxide's C-shape delta receive has two further
    // residuals (both receive-side, separate from the send gate this pins):
    //   1. the replay of a delta onto an existing C-shape head corrupts the
    //      head's state (a `DRR_OBJECT` re-assertion of an already-present
    //      znode leaves the znode `Corrupt` on lookup);
    //   2. a completed base receive does not create C's `dmu_recv_end_sync`
    //      target-snapshot stamping (the `--head--` anchor), so a delta
    //      cannot anchor onto a freshly base-received target.
    // The cross-harness covers the full round-trip with C as the receiver.
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, base);
        let state = pool
            .receive("tank/x02dst", 0, TXG, io, FD, false, false)
            .unwrap_or_else(|e| panic!("base receive failed: {e:?}"));
        assert!(matches!(state, ReceiveOutcome::Completed));
    }
    {
        let mount = zpl_mount_in_pool(root, "tank/x02dst", TXG).expect("mount the target");
        let f_zoid = mount.lookup(mount.root(), b"f", TXG).expect("lookup f");
        assert_eq!(
            mount
                .read(f_zoid, 0, base_payload.len() as u64, TXG)
                .expect("read f"),
            base_payload
        );
    }
    // `g_payload` is the post-snapshot delta's payload; the send-side shape
    // pin above already asserts the delta carries `g`'s znode + data. The
    // receive-side application of that delta is a documented residual (see
    // the comment above), so it is not re-asserted here.
    let _ = g_payload;
}

/// X02-B regression: replaying a C-shape `-i` delta onto a head that
/// already carries the new dentry (the same state the delta describes) must
/// be a no-op — the head's files read back byte-exact after the replay.
///
/// The root cause was the FREE no-op: a `DRR_FREE` with `len == 0` is a pure
/// no-op in C (`dmu_free_long_range_impl` gates its body on
/// `while (length != 0)`, dmu.c:1056) — no `dnode_sync`, no record write. The
/// Rust `Objset::free_range` used to re-serialize the dnode record
/// unconditionally, which rewrote the SA-master record (bonus-holding,
/// in-memory bptree empty, on-disk `nblk > 0`) into the "cleaned" empty
/// shape and corrupted the head on the next mount (the SA/znode attribute
/// decode read the rewritten record and failed `Corrupt`). The fix gates the
/// sync / record write on the free actually having freed a block
/// (`crates/oxidefs-zfs/src/dmu/objset.rs`, `Objset::free_range`).
#[test]
pub(super) fn delta_recv_onto_head_repro() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;

    let root = temp_root("eng_x02b_repro");
    let root = root.path();
    let base_payload = make_c_shape_source(root);

    // Snapshot at the base state, then the post-snapshot dentry addition:
    // a second file `g`.
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        pool.spa
            .snapshot("tank/data", "s1", &crate::spa_engine::RealTime)
            .expect("snapshot 'tank/data@s1'");
        pool.sync().expect("sync the snapshot");
    }
    let post_txg = Txg::from_u64({
        let pool = SpaPool::open(root, "tank").expect("open");
        let t = pool.spa.txg.lock();
        if t.open_txg().is_some() {
            t.current_txg()
        } else {
            t.current_txg() + 1
        }
    });
    let g_payload: Vec<u8> = (0..2048).map(|i| ((i * 7) % 251) as u8).collect();
    {
        let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount");
        let root_obj = mount.root();
        let g_zoid = mount
            .create(root_obj, b"g", post_txg, FIXED_NOW, 0, 0, 0o644)
            .expect("create g");
        mount
            .write(g_zoid, 0, &g_payload, post_txg, FIXED_NOW)
            .expect("write g");
        mount.commit().expect("commit (the post-snapshot delta)");
    }

    // Pre-delta sanity: both files read back byte-exact.
    {
        let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount");
        let root_obj = mount.root();
        let f = mount.lookup(root_obj, b"f", TXG).expect("f pre");
        assert_eq!(
            mount
                .read(f, 0, base_payload.len() as u64, TXG)
                .expect("read f pre"),
            base_payload
        );
        let g = mount.lookup(root_obj, b"g", TXG).expect("g pre");
        assert_eq!(
            mount
                .read(g, 0, g_payload.len() as u64, TXG)
                .expect("read g pre"),
            g_payload
        );
    }

    // The s1 -> head delta, replayed onto the head itself (its `@s1`
    // snapshot is the anchor the guid gate accepts).
    let delta = {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data",
                Some("tank/data@s1"),
                TXG,
                io,
                FD,
                false,
                false,
                None,
            )
            .expect("the delta send");
        io.written(FD)
    };
    assert!(!delta.is_empty(), "the delta body is non-empty");
    {
        let mut pool = SpaPool::open(root, "tank").expect("open");
        let io = MemFdIo::new();
        io.register(FD, delta);
        let state = pool
            .receive("tank/data", 0, TXG, io, FD, false, false)
            .unwrap_or_else(|e| panic!("delta receive failed: {e:?}"));
        assert!(matches!(state, ReceiveOutcome::Completed));
    }

    // Post-delta: the replay was a no-op on an already-current head — both
    // files must still read back byte-exact.
    let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount post");
    let root_obj = mount.root();
    let f = mount.lookup(root_obj, b"f", TXG).expect("f post");
    assert_eq!(
        mount
            .read(f, 0, base_payload.len() as u64, TXG)
            .expect("read f post"),
        base_payload
    );
    let g = mount.lookup(root_obj, b"g", TXG).expect("g post");
    assert_eq!(
        mount
            .read(g, 0, g_payload.len() as u64, TXG)
            .expect("read g post"),
        g_payload
    );
}

/// W5.4 (X02-A, standalone mirror): `Pool::send` of a **snapshot** (C
/// `zfs send <head>@<tag>`) — the BEGIN carries the snapshot's own
/// identity, the body is non-empty, and the stream received into a fresh
/// dataset reads the snapshot's payload back byte-exact (the descriptor's
/// COW gate excludes the post-snapshot blocks).
#[test]
pub(super) fn snapshot_base_send_standalone_engine() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    const TXG2: Txg = Txg::from_u64(2);

    let root = temp_root("eng_x02a_standalone");
    let root = root.path();
    let payload = make_source_dataset(root);

    // A snapshot at the base state, then a post-snapshot modification on
    // the head (new blocks born after the snapshot's COW gate).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "s1", TXG)
            .expect("snapshot 'tank/data@s1'");
    }
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        zfs.write(f, 3 * 4096, b"post-snapshot", TXG2, FIXED_NOW)
            .expect("after");
        zfs.fsync(f, TXG2).expect("fsync");
        zfs.sync(TXG2).expect("sync"); // ZIL-clean
    }

    // The snapshot's identity (what the BEGIN must carry).
    let (snap_guid, snap_time) = {
        let pool = Pool::open(root, "tank", TXG).expect("open");
        let snap = pool
            .pool
            .dataset_by_name("tank/data@s1")
            .expect("the snapshot");
        (snap.ds.ds_guid, snap.ds.ds_creation_time)
    };

    // The snapshot base send (previously refused with `NotSupported`).
    let bytes = {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send("tank/data@s1", None, TXG, io, FD, false, false)
            .expect("the snapshot base send");
        io.written(FD)
    };
    assert!(!bytes.is_empty(), "the snapshot base body is non-empty");

    // The BEGIN carries the snapshot's identity: its guid, its name (no
    // `@--head--`), its creation time, and no ancestor.
    {
        let io = MemFdIo::new();
        io.register(FD, bytes.clone());
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("snapshot BEGIN").expect("a record");
        assert_eq!(rec.header.drr_type, 0, "first record is DRR_BEGIN");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            b.drr_toguid, snap_guid,
            "the BEGIN names the snapshot's guid"
        );
        assert_eq!(drr_toname_str(&b.drr_toname), "tank/data@s1");
        assert_eq!(b.drr_creation_time, snap_time);
        assert_eq!(b.drr_fromguid, 0, "a base send has no ancestor");
    }

    // The stream lands in a fresh dataset; the snapshot's payload reads
    // back byte-exact.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let state = pool
            .receive("tank/copys1", VDEV_SIZE, TXG, io, FD, false, false)
            .expect("receive into a fresh dataset");
        assert!(matches!(state, ReceiveOutcome::Completed));
    }
    let zfs = zpl_mount(root, "tank/copys1", TXG).expect("mount the copy");
    let f = zfs
        .lookup(ZFS_ROOT_OBJECT, b"f", TXG)
        .expect("lookup the file");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
        payload
    );
}

/// W5.4 (X02-A): the `from` anchor against a **snapshot** source (C
/// `snapshot_is_before`): an earlier snapshot of the same head is the
/// delta's anchor; an anchor that is not earlier than the source (a
/// later snapshot in the chain) or that names a different head is refused
/// with the C `not an earlier snapshot from the same fs` wording.
#[test]
pub(super) fn snapshot_source_anchor_gates() {
    use oxidefs_kernel::fdio::MemFdIo;
    const FD: u64 = 7;
    const TXG2: Txg = Txg::from_u64(2);

    let root = temp_root("eng_x02a_anchor");
    let root = root.path();
    make_source_dataset(root); // base state, written + synced at TXG

    // Two snapshots on the chain: @s1 at the base state, then a
    // modification at a later txg, then @s2 after it.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "s1", TXG)
            .expect("snap 'tank/data@s1'");
    }
    {
        let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
            .expect("after s1");
        zfs.fsync(f, TXG2).expect("fsync");
        zfs.sync(TXG2).expect("sync"); // ZIL-clean
    }
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("tank/data", "s2", TXG)
            .expect("snap 'tank/data@s2'");
    }

    // Positive: a snapshot source anchored at an earlier snapshot sends
    // (the s1→s2 delta) — the pre-fix `from_head != full` check refused
    // every snapshot-source `-i`.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let io = pool
            .send(
                "tank/data@s2",
                Some("tank/data@s1"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .expect("the s1→s2 delta send");
        let bytes = io.written(FD);
        assert!(!bytes.is_empty(), "the delta body is non-empty");
        let io = MemFdIo::new();
        io.register(FD, bytes);
        let mut r = StreamReader::new(io, FD);
        let rec = r.next_record().expect("delta BEGIN").expect("a record");
        let b = rec.header.as_drr_begin();
        assert_eq!(
            drr_toname_str(&b.drr_toname),
            "tank/data@s2",
            "a snapshot source carries its own name"
        );
        assert_ne!(b.drr_fromguid, 0, "the delta carries the anchor's guid");
    }

    // Negative: an anchor that is NOT earlier than the snapshot source
    // (a later snapshot in the chain) is refused (C `snapshot_is_before`).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let err = pool
            .send(
                "tank/data@s1",
                Some("tank/data@s2"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other("not an earlier snapshot from the same fs".to_string())
        );
    }

    // Negative: a cross-head anchor is refused (C `not an earlier
    // snapshot from the same fs`).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("other", TXG).expect("other");
        pool.snapshot("tank/other", "base", TXG)
            .expect("snap 'tank/other@base'");
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let err = pool
            .send(
                "tank/data@s1",
                Some("tank/other@base"),
                TXG,
                io,
                FD,
                false,
                false,
            )
            .unwrap_err();
        assert_eq!(
            err,
            Error::Other("not an earlier snapshot from the same fs".to_string())
        );
    }
}
