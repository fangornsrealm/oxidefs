//! K6-11 end-to-end: in engine mode (`OFS_ROOT` set), `ofs send` /
//! `ofs receive` drive the real engine verbs (`Pool::send` / `Pool::receive`)
//! over real file descriptors (fd 1 / fd 0, or `-o` / `-i` files).
//!
//! The fixture mirrors the K6-10 engine fixture: a formatted source
//! dataset, written + synced (ZIL-clean — the send precondition).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::{self, Pool, ResumeToken};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20;

/// Run `ofs` in engine mode rooted at `dir` (stdin nulled).
fn ofs(dir: &Path, args: &[&str]) -> Output {
    Command::new(EXE)
        .env("OFS_ROOT", dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("running `ofs {args:?}`: {e}"))
}

/// Run `ofs` in engine mode rooted at `dir`, feeding `stream` on stdin.
fn ofs_stdin(dir: &Path, args: &[&str], stream: &[u8]) -> Output {
    let mut child = Command::new(EXE)
        .env("OFS_ROOT", dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawning `ofs {args:?}`: {e}"));
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream).expect("write stream to stdin");
        stdin.flush().expect("flush stdin");
    }
    child.wait_with_output().expect("wait for ofs")
}

/// A formatted source dataset `tank/data` (payload written + ZIL-clean), an
/// unformatted `tank/plain` for the send-refusal case, a cross-head
/// `tank/other`, the base snapshots `tank/data@base` / `tank/other@base`, and
/// a post-snapshot modification (so the `--from` delta carries one newer block).
fn make_source(dir: &Path) -> Vec<u8> {
    let payload: Vec<u8> = (0..4096 * 3).map(|i| (i % 251) as u8).collect();
    {
        let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
        pool.create_dataset("data", Txg::MINIMUM)
            .expect("create dataset");
        pool.create_dataset("plain", Txg::MINIMUM)
            .expect("create unformatted dataset");
        pool.create_dataset("other", Txg::MINIMUM)
            .expect("create cross-head dataset");
    }
    {
        let mut zfs =
            engine::zpl_create(dir, "tank/data", VDEV_SIZE, Txg::MINIMUM).expect("format");
        let f = zfs
            .create(
                engine::ZFS_ROOT_OBJECT,
                b"f",
                Txg::MINIMUM,
                engine::FIXED_NOW,
                0,
                0,
                0o644,
            )
            .expect("create file");
        zfs.write(f, 0, &payload, Txg::MINIMUM, engine::FIXED_NOW)
            .expect("write");
        zfs.fsync(f, Txg::MINIMUM).expect("fsync");
        zfs.sync(Txg::MINIMUM).expect("sync (ZIL-clean)");
    }
    // Base snapshots: the `--from` anchors. `tank/data@base` is the same-head
    // delta anchor; `tank/other@base` is a cross-head snapshot (refused).
    {
        let mut pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open pool");
        pool.snapshot("tank/data", "base", Txg::MINIMUM)
            .expect("snap data@base");
        pool.snapshot("tank/other", "base", Txg::MINIMUM)
            .expect("snap other@base");
    }
    // A post-snapshot modification at a later txg: the `--from` delta carries
    // this newer block (born after the snapshot); the full stream carries both
    // the base blocks and the delta block.
    const TXG2: Txg = Txg::from_u64(2);
    {
        let mut zfs = engine::zpl_mount(dir, "tank/data", Txg::MINIMUM).expect("remount");
        let f = zfs
            .lookup(engine::ZFS_ROOT_OBJECT, b"f", Txg::MINIMUM)
            .expect("lookup");
        zfs.write(
            f,
            payload.len() as u64,
            b"delta-bytes",
            TXG2,
            engine::FIXED_NOW,
        )
        .expect("delta write");
        zfs.fsync(f, TXG2).expect("delta fsync");
        zfs.sync(TXG2).expect("delta sync (ZIL-clean)");
    }
    payload
}

/// rc 1, empty stdout, and the exact single-line C-parity stderr text.
fn expect_fail(out: &Output, stderr_line: &str) {
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected rc 1, stderr: {:?}",
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{stderr_line}\n"),
    );
}

/// A resumable send/receive roundtrip into `tank/copy`; returns the resume
/// token printed on the receive's stderr.
fn obtain_token(dir: &Path) -> String {
    let stream = dir.join("token-stream.bin");
    let stream_s = stream.to_string_lossy().into_owned();
    let send = ofs(dir, &["send", "tank/data", "--resumable", "-o", &stream_s]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr),
    );
    let recv = ofs(
        dir,
        &["receive", "--target", "tank/copy", "-s", "-i", &stream_s],
    );
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );
    let line = String::from_utf8_lossy(&recv.stderr)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    line.strip_prefix("resume token: ")
        .expect("the receive's stderr line carries the token")
        .to_string()
}

#[test]
fn send_stdout_receive_stdin_roundtrip() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    let payload = make_source(dir);

    // Send: rc 0, the stream on stdout, silent stderr (C `zfs send`).
    let send = ofs(dir, &["send", "tank/data"]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr),
    );
    assert!(
        send.stdout.len() > 1024,
        "stream non-empty: {} bytes",
        send.stdout.len()
    );
    assert!(
        send.stderr.is_empty(),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr)
    );

    // Receive the stream from piped stdin into a fresh target: rc 0, silent
    // (a non-resumable receive yields no token).
    let recv = ofs_stdin(dir, &["receive", "--target", "tank/copy"], &send.stdout);
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );
    assert!(recv.stdout.is_empty());
    assert!(
        recv.stderr.is_empty(),
        "no resume token expected; stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr)
    );

    // The target is listable and the payload survives the roundtrip.
    let list = ofs(dir, &["list", "tank/copy"]);
    assert_eq!(
        list.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("tank/copy"),
        "list stdout: {:?}",
        String::from_utf8_lossy(&list.stdout),
    );

    let zfs = engine::zpl_mount(dir, "tank/copy", Txg::MINIMUM).expect("mount copy");
    let f = zfs
        .lookup(engine::ZFS_ROOT_OBJECT, b"f", Txg::MINIMUM)
        .expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, Txg::MINIMUM)
            .expect("read"),
        payload
    );
}

#[test]
fn raw_send_stdout_receive_stdin_roundtrip() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    let payload = make_source(dir);

    // `--raw` send: rc 0, the stream on stdout, silent stderr (C `zfs send`).
    let send = ofs(dir, &["send", "tank/data", "--raw"]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr)
    );
    assert!(
        send.stdout.len() > 1024,
        "stream non-empty: {} bytes",
        send.stdout.len()
    );
    assert!(
        send.stderr.is_empty(),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr)
    );

    // Receive the raw stream from piped stdin into a fresh target: rc 0, silent.
    let recv = ofs_stdin(dir, &["receive", "--target", "tank/copy"], &send.stdout);
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr)
    );
    assert!(recv.stdout.is_empty());
    assert!(
        recv.stderr.is_empty(),
        "no resume token expected; stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr)
    );

    // The target is listable and the payload survives the raw round-trip.
    let list = ofs(dir, &["list", "tank/copy"]);
    assert_eq!(
        list.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("tank/copy"),
        "list stdout: {:?}",
        String::from_utf8_lossy(&list.stdout),
    );

    let zfs = engine::zpl_mount(dir, "tank/copy", Txg::MINIMUM).expect("mount copy");
    let f = zfs
        .lookup(engine::ZFS_ROOT_OBJECT, b"f", Txg::MINIMUM)
        .expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, Txg::MINIMUM)
            .expect("read"),
        payload
    );
}

#[test]
fn send_o_file_receive_i_file_roundtrip() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    let stream = dir.join("stream.bin");
    let stream_s = stream.to_string_lossy().into_owned();

    // `-o FILE`: the stream goes to the file, stdout stays empty.
    let send = ofs(dir, &["send", "tank/data", "-o", &stream_s]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr),
    );
    assert!(send.stdout.is_empty(), "stdout must stay empty with -o");
    let bytes = std::fs::read(&stream).expect("stream file");
    assert!(bytes.len() > 1024, "stream file non-empty");

    // `-i FILE`: the stream comes from the file (no stdin involved).
    let recv = ofs(dir, &["receive", "--target", "tank/copy", "-i", &stream_s]);
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );
    assert!(recv.stdout.is_empty());
    assert!(recv.stderr.is_empty());

    let list = ofs(dir, &["list", "tank/copy"]);
    assert_eq!(list.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&list.stdout).contains("tank/copy"));
}

#[test]
fn incremental_send_from_snapshot_produces_delta() {
    // K6-13: `ofs send <ds> --from <ds>@<snap>` drives a real birth-gated
    // delta (C `zfs send -i`): the same-head anchor is accepted, the stream
    // is a valid `BEGIN … END` carrying the ancestor guid, and the delta is
    // smaller than the full stream (pre-snapshot blocks are dropped).
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    let full = dir.join("full.bin");
    let full_s = full.to_string_lossy().into_owned();
    let full_send = ofs(dir, &["send", "tank/data", "-o", &full_s]);
    assert_eq!(
        full_send.status.code(),
        Some(0),
        "full send stderr: {:?}",
        String::from_utf8_lossy(&full_send.stderr),
    );
    assert!(full_send.stderr.is_empty(), "full send silent");
    let full_len = std::fs::read(&full).expect("full stream file").len();

    let delta = dir.join("delta.bin");
    let delta_s = delta.to_string_lossy().into_owned();
    let delta_send = ofs(
        dir,
        &[
            "send",
            "tank/data",
            "--from",
            "tank/data@base",
            "-o",
            &delta_s,
        ],
    );
    assert_eq!(
        delta_send.status.code(),
        Some(0),
        "delta send stderr: {:?}",
        String::from_utf8_lossy(&delta_send.stderr),
    );
    assert!(delta_send.stderr.is_empty(), "delta send silent");
    let delta_bytes = std::fs::read(&delta).expect("delta stream file");
    let delta_len = delta_bytes.len();

    assert!(delta_len > 0, "delta non-empty");
    assert!(
        delta_len < full_len,
        "delta ({delta_len} bytes) < full ({full_len} bytes) — pre-snapshot blocks dropped",
    );

    // The delta's `DRR_BEGIN` carries a nonzero ancestor guid (`drr_fromguid`
    // = the from-snapshot's guid). File offset 48 = the 8-byte record header
    // + `drr_fromguid` at `#[repr(C)]` offset 40 in `DrrBegin` (verified
    // against `drr_union_write` and the 312-byte record layout).
    let fromguid = u64::from_le_bytes(delta_bytes[48..56].try_into().unwrap());
    assert!(
        fromguid != 0,
        "delta carries the ancestor guid, got {fromguid}"
    );
}

#[test]
fn receive_stream_larger_than_eight_mib_roundtrips() {
    // Regression (2026-09-30): the receive target's region must be sized to
    // the pool (C: receive capacity is bounded by the pool), not a hardcoded
    // fixture size.  Before the fix, `ofs receive` created the target with a
    // fixed 8 MiB vdev (`ZPL_DEFAULT_SIZE`), so any stream larger than the
    // 8 MiB region's allocatable space ENOSPC'd at `receive` even on a
    // larger pool.  A 9 MiB payload (beyond the old cap) on a 32 MiB pool
    // pins the invariant.  (The pool must also clear the engine's in-flight
    // write cost — the data plus its in-band ZIL records — hence 32 MiB,
    // not 16.)
    const BIG_VDEV: u64 = 32 << 20;
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();

    let payload: Vec<u8> = (0..9u64 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    {
        let mut pool = Pool::create(dir, "tank", BIG_VDEV, Txg::MINIMUM).expect("create pool");
        pool.create_dataset("data", Txg::MINIMUM)
            .expect("create dataset");
    }
    let mut zfs = engine::zpl_create(dir, "tank/data", BIG_VDEV, Txg::MINIMUM).expect("format");
    let f = zfs
        .create(
            engine::ZFS_ROOT_OBJECT,
            b"f",
            Txg::MINIMUM,
            engine::FIXED_NOW,
            0,
            0,
            0o644,
        )
        .expect("create file");
    zfs.write(f, 0, &payload, Txg::MINIMUM, engine::FIXED_NOW)
        .expect("write");
    zfs.fsync(f, Txg::MINIMUM).expect("fsync");
    zfs.sync(Txg::MINIMUM).expect("sync (ZIL-clean)");

    let stream = dir.join("stream.bin");
    let stream_s = stream.to_string_lossy().into_owned();
    let send = ofs(dir, &["send", "tank/data", "-o", &stream_s]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr),
    );

    // The pre-fix failure was `cannot receive 'tank/copy': no space left on
    // device` here (the target's region was the 8 MiB fixture size).
    let recv = ofs(dir, &["receive", "--target", "tank/copy", "-i", &stream_s]);
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );

    let zfs = engine::zpl_mount(dir, "tank/copy", Txg::MINIMUM).expect("mount copy");
    let f = zfs
        .lookup(engine::ZFS_ROOT_OBJECT, b"f", Txg::MINIMUM)
        .expect("lookup");
    assert_eq!(
        zfs.read(f, 0, payload.len() as u64, Txg::MINIMUM)
            .expect("read"),
        payload
    );
}

#[test]
fn resumable_send_receive_s_token_on_stderr() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    let stream = dir.join("stream.bin");
    let stream_s = stream.to_string_lossy().into_owned();

    let send = ofs(dir, &["send", "tank/data", "--resumable", "-o", &stream_s]);
    assert_eq!(
        send.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&send.stderr),
    );

    // A resumable receive (`-s`) prints exactly one line on stderr: the
    // resume token.
    let recv = ofs(
        dir,
        &["receive", "--target", "tank/copy", "-s", "-i", &stream_s],
    );
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );
    assert!(recv.stdout.is_empty(), "stdout stays stream-only");
    let err = String::from_utf8_lossy(&recv.stderr);
    let line = err.lines().next().expect("a token line on stderr");
    let token = line
        .strip_prefix("resume token: ")
        .expect("the line is `resume token: <token>`");
    assert!(
        err.lines().count() == 1,
        "exactly one stderr line, got: {err:?}"
    );

    // The token is a well-formed resume token pointing at the send origin:
    // `toname` is the stream's name (the *source*), with the begin-state
    // object / bytes set.  A head send origin is normalized to
    // `<name>@--head--` (C `zfs_send`'s `drr_toname` convention).
    let rt = ResumeToken::decode(token).expect("the CLI's token decodes");
    assert!(token.starts_with("1-"), "token version frame: {token}");
    assert_eq!(rt.to_name.as_deref(), Some("tank/data@--head--"));
    assert!(rt.object.is_some(), "begin state carries the resume object");
    assert!(
        rt.bytes.is_some(),
        "begin state carries the received-bytes count"
    );
}

#[test]
fn send_error_texts() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    // Unknown pool (C `cannot send '…': no such pool`).
    expect_fail(
        &ofs(dir, &["send", "ghost/data"]),
        "cannot send 'ghost/data': no such pool",
    );

    // A corrupt token is the C `zfs_error_aux` class, pinned exactly.
    expect_fail(
        &ofs(dir, &["send", "tank/data", "-t", "1-2-x"]),
        "cannot resume send: resume token is corrupt (invalid format)",
    );

    // A valid token: honest not-supported-yet (engine resume lands in K6-12).
    let token = obtain_token(dir);
    expect_fail(
        &ofs(dir, &["send", "tank/data", "-t", &token]),
        "cannot resume send: resuming from a token is not supported yet",
    );

    // A missing from-snapshot is the C `zfs_open` failure class (existence
    // is checked before the same-head test, mirroring C).
    expect_fail(
        &ofs(dir, &["send", "tank/data", "--from", "tank/data@nosuch"]),
        "cannot send 'tank/data': dataset does not exist",
    );

    // A cross-head anchor is refused (C `snapshot_is_before` failure, aux
    // `not an earlier snapshot from the same fs`).
    expect_fail(
        &ofs(dir, &["send", "tank/data", "--from", "tank/other@base"]),
        "cannot send 'tank/data': not an earlier snapshot from the same fs",
    );

    // An unformatted dataset cannot be sent (C `operation not supported`).
    expect_fail(
        &ofs(dir, &["send", "tank/plain"]),
        "cannot send 'tank/plain': operation not supported",
    );
}

#[test]
fn receive_error_texts() {
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    // C `zfs receive` requires the target argument.
    expect_fail(&ofs(dir, &["receive"]), "missing snapshot argument");

    // Unknown pool.
    expect_fail(
        &ofs(dir, &["receive", "--target", "ghost/copy"]),
        "cannot receive 'ghost/copy': no such pool",
    );

    // An existing target without force is refused (C `dataset already
    // exists`). The target check runs once the stream type is known (C reads
    // the BEGIN first), so the fixture drives a real full stream.
    {
        let mut pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
        pool.create_dataset("copy", Txg::MINIMUM).expect("target");
    }
    let full = dir.join("full.bin");
    let full_s = full.to_string_lossy().into_owned();
    let full_send = ofs(dir, &["send", "tank/data", "-o", &full_s]);
    assert_eq!(
        full_send.status.code(),
        Some(0),
        "full send stderr: {:?}",
        String::from_utf8_lossy(&full_send.stderr),
    );
    expect_fail(
        &ofs(dir, &["receive", "--target", "tank/copy", "-i", &full_s]),
        "cannot receive 'tank/copy': dataset already exists",
    );
}

#[test]
fn incremental_send_receive_roundtrip() {
    // K6-13: `ofs send --from … | ofs receive` applies the delta onto the
    // target head (the target's most-recent snapshot is the delta's anchor —
    // here the source's own head, whose `@base` is its most-recent
    // snapshot), and the C gate wording is pinned for the absent-target and
    // mismatched-anchor refusals.
    let dir = tempfile::tempdir().expect("temp root");
    let dir = dir.path();
    make_source(dir);

    let delta = dir.join("delta.bin");
    let delta_s = delta.to_string_lossy().into_owned();
    let delta_send = ofs(
        dir,
        &[
            "send",
            "tank/data",
            "--from",
            "tank/data@base",
            "-o",
            &delta_s,
        ],
    );
    assert_eq!(
        delta_send.status.code(),
        Some(0),
        "delta send stderr: {:?}",
        String::from_utf8_lossy(&delta_send.stderr),
    );
    assert!(delta_send.stderr.is_empty(), "delta send silent");
    assert!(!std::fs::read(&delta).expect("delta stream file").is_empty());

    // The delta applies onto the head: rc 0, silent (non-resumable → no
    // token).
    let recv = ofs(dir, &["receive", "--target", "tank/data", "-i", &delta_s]);
    assert_eq!(
        recv.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&recv.stderr),
    );
    assert!(recv.stderr.is_empty(), "receive silent");

    // An absent target is refused (C wording, pinned).
    expect_fail(
        &ofs(dir, &["receive", "--target", "tank/nodst", "-i", &delta_s]),
        "cannot receive incremental stream: destination 'tank/nodst' does not exist",
    );

    // A target whose most-recent snapshot is not the delta's anchor (C
    // wording, pinned): `tank/other@base` is a local snapshot (a fresh guid),
    // and `tank/plain` has no snapshot at all.
    expect_fail(
        &ofs(dir, &["receive", "--target", "tank/other", "-i", &delta_s]),
        "cannot receive incremental stream: most recent snapshot of tank/other does not match incremental source",
    );
    expect_fail(
        &ofs(dir, &["receive", "--target", "tank/plain", "-i", &delta_s]),
        "cannot receive incremental stream: most recent snapshot of tank/plain does not match incremental source",
    );
}
