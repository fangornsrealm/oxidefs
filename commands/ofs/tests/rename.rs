//! K4 D05 end-to-end: in engine mode (`OFS_ROOT` set), `ofs rename` drives the
//! real engine verbs over the pool's vdev file — the head rename (the
//! snapshots + descendants follow, siblings are untouched), the snapshot tag
//! rename (non-recursive, the abbreviated target forms, and the recursive
//! `-r` form), the no-op (identical names), and the C `zfs rename` error
//! wording for every gate. All gate failures are rc 1 (C `zfs_do_rename`'s
//! boolean return) except the `-r`-on-a-head usage error (rc 2); success is
//! silent. The wordings are pinned from live OpenZFS 2.4.4.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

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

/// A `tank/data` head with a child and snapshots (the rename set) plus a
/// sibling that must survive a rename.
fn make_tree(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create data");
    pool.create_dataset("data/child", Txg::MINIMUM)
        .expect("create child");
    pool.snapshot("data", "s1", Txg::MINIMUM)
        .expect("snapshot data@s1");
    pool.snapshot("data/child", "s1", Txg::MINIMUM)
        .expect("snapshot child@s1");
    pool.snapshot("data", "s2", Txg::MINIMUM)
        .expect("snapshot data@s2");
    pool.create_dataset("other", Txg::MINIMUM)
        .expect("create sibling");
}

/// rc 0, empty stdout, empty stderr (C `zfs rename` is silent on success).
fn expect_success(out: &Output, args: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr for `ofs {args:?}`: {:?}",
        out.stderr
    );
}

/// rc `code`, empty stdout, and the exact single-line C-parity stderr text.
fn expect_fail(out: &Output, args: &[&str], code: i32, stderr_line: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "expected rc {code} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{stderr_line}\n"),
    );
}

/// rc `code`, empty stdout, and a stderr whose **first** line is `first_line`
/// (the `-r`-on-a-head usage error carries the message line followed by the
/// C usage block).
fn expect_fail_first_line(out: &Output, args: &[&str], code: i32, first_line: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "expected rc {code} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first, first_line,
        "expected first stderr line {first_line:?}; got stderr: {stderr:?}"
    );
}

#[test]
fn rename_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_rename")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // No-op (identical names) — C `zfs_rename`'s strcmp gate: silent rc 0.
    expect_success(
        &ofs(dir, &["rename", "tank/data", "tank/data"]),
        &["rename", "tank/data"],
    );

    // The rename: head + child + snapshots follow (C `dsl_dir_rename_sync`).
    expect_success(
        &ofs(dir, &["rename", "tank/data", "tank/data2"]),
        &["rename", "tank/data", "tank/data2"],
    );

    // Each `ofs` invocation is a fresh process over the vdev file — the
    // asserts below are the durability check.
    let pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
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

    // The renamed tree still answers reads (C `zfs get -H -o value type`).
    let out = ofs(dir, &["get", "-H", "-o", "value", "type", "tank/data2"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "filesystem\n");
}

#[test]
fn snapshot_rename_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_rename_snap")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // No-op (identical snapshot names) — silent rc 0.
    expect_success(
        &ofs(dir, &["rename", "tank/data@s1", "tank/data@s1"]),
        &["rename", "tank/data@s1"],
    );

    // Full target (same head): re-tag the head's s1 → s3.
    expect_success(
        &ofs(dir, &["rename", "tank/data@s1", "tank/data@s3"]),
        &["rename", "tank/data@s1", "tank/data@s3"],
    );
    // Abbreviated target (bare tag): s3 → s4.
    expect_success(
        &ofs(dir, &["rename", "tank/data@s3", "s4"]),
        &["rename", "tank/data@s3", "s4"],
    );
    // Abbreviated target (`@`-leading): s4 → s5.
    expect_success(
        &ofs(dir, &["rename", "tank/data@s4", "@s5"]),
        &["rename", "tank/data@s4", "@s5"],
    );

    // Durability: the tag followed every form; the child's s1 and the head's
    // pre-existing s2 are untouched; the sibling survives.
    let pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
    assert!(pool.dataset("tank/data@s1").is_none(), "s1 gone");
    assert!(pool.dataset("tank/data@s3").is_none(), "s3 gone");
    assert!(pool.dataset("tank/data@s4").is_none(), "s4 gone");
    assert!(pool.dataset("tank/data@s5").is_some(), "s5 present");
    assert!(pool.dataset("tank/data@s2").is_some(), "s2 untouched");
    assert!(
        pool.dataset("tank/data/child@s1").is_some(),
        "child's s1 untouched"
    );
    assert!(pool.dataset("tank/other").is_some(), "sibling untouched");
}

#[test]
fn snapshot_rename_recursive() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_rename_r")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // Recursive: re-tag the old tag on the head **and** every descendant that
    // carries it (C `dsl_dataset_rename_snapshot`, `-r`).
    expect_success(
        &ofs(dir, &["rename", "-r", "tank/data@s1", "tank/data@sr"]),
        &["rename", "-r", "tank/data@s1", "tank/data@sr"],
    );

    let pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
    assert!(pool.dataset("tank/data@s1").is_none(), "head old tag gone");
    assert!(
        pool.dataset("tank/data/child@s1").is_none(),
        "child old tag gone"
    );
    assert!(pool.dataset("tank/data@sr").is_some(), "head new tag");
    assert!(
        pool.dataset("tank/data/child@sr").is_some(),
        "child new tag"
    );
    assert!(pool.dataset("tank/data@s2").is_some(), "s2 untouched");
    assert!(pool.dataset("tank/other").is_some(), "sibling untouched");
}

#[test]
fn rename_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_rename_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // Missing source — C `zfs_open` (rc 1).
    let out = ofs(dir, &["rename", "tank/nope", "tank/data2"]);
    expect_fail(
        &out,
        &["rename", "tank/nope", "tank/data2"],
        1,
        "cannot open 'tank/nope': dataset does not exist",
    );

    // Missing source with an identical name — C's `zfs_open` fires **before**
    // the no-op check (rc 1, not the silent rc 0 of an existing no-op).
    let out = ofs(dir, &["rename", "tank/nope", "tank/nope"]);
    expect_fail(
        &out,
        &["rename", "tank/nope", "tank/nope"],
        1,
        "cannot open 'tank/nope': dataset does not exist",
    );

    // Cross-pool, target pool missing — C `check_parents` (fires before the
    // same-pool gate; rc 1).
    let out = ofs(dir, &["rename", "tank/data", "ghostpool/data"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "ghostpool/data"],
        1,
        "cannot create 'ghostpool/data': no such pool 'ghostpool'",
    );

    // Cross-pool, target pool exists — C `zfs_rename`'s CROSSTARGET gate.
    {
        Pool::create(dir, "ghostpool", VDEV_SIZE, Txg::MINIMUM).expect("create ghostpool");
    }
    let out = ofs(dir, &["rename", "tank/data", "ghostpool/data"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "ghostpool/data"],
        1,
        "cannot rename to 'ghostpool/data': datasets must be within same pool",
    );

    // Target parent missing — C `check_parents` (rc 1).
    let out = ofs(dir, &["rename", "tank/data", "tank/nope/child"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "tank/nope/child"],
        1,
        "cannot create 'tank/nope/child': parent does not exist",
    );

    // Target without a `/` — C `check_parents`' `missing dataset name`.
    let out = ofs(dir, &["rename", "tank/data", "data2"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "data2"],
        1,
        "cannot create 'data2': missing dataset name",
    );

    // Descendant target — C `is_descendant` (rc 1).
    let out = ofs(dir, &["rename", "tank/data", "tank/data/child2"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "tank/data/child2"],
        1,
        "cannot rename to 'tank/data/child2': New dataset name cannot be a descendant of current dataset name",
    );

    // Snapshot target — C `check_parents`' `'@'` gate (rc 1).
    let out = ofs(dir, &["rename", "tank/data", "tank/data@s2"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "tank/data@s2"],
        1,
        "cannot rename to 'tank/data@s2': snapshot delimiter '@' is not expected here",
    );

    // Existing target — C `dsl_dir_rename_check`'s EEXIST (rc 1).
    let out = ofs(dir, &["rename", "tank/data", "tank/other"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "tank/other"],
        1,
        "cannot rename 'tank/data': dataset already exists",
    );
}

#[test]
fn snapshot_rename_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_rename_snap_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // Missing snapshot source — C `zfs_open` (rc 1).
    let out = ofs(dir, &["rename", "tank/data@nope", "tank/data@x"]);
    expect_fail(
        &out,
        &["rename", "tank/data@nope", "tank/data@x"],
        1,
        "cannot open 'tank/data@nope': dataset does not exist",
    );

    // Target on a different head — C `zfs_rename`'s same-dataset gate (rc 1).
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/other@s1"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/other@s1"],
        1,
        "cannot rename to 'tank/other@s1': snapshots must be part of same dataset",
    );

    // `#` in the target — C `zfs_validate_name` (rc 1).
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/data@s3#book"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/data@s3#book"],
        1,
        "cannot rename to 'tank/data@s3#book': bookmark delimiter '#' is not expected here",
    );

    // Trailing `@` (empty tag) — C `entity_namecheck` (rc 1).
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/data@"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/data@"],
        1,
        "cannot rename to 'tank/data@': empty component or misplaced '@' or '#' delimiter in name",
    );

    // Multiple `@` — C `entity_namecheck` (rc 1).
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/data@a@b"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/data@a@b"],
        1,
        "cannot rename to 'tank/data@a@b': multiple '@' and/or '#' delimiters in name",
    );

    // Non-recursive EEXIST (the head carries s2) — rc 1.
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/data@s2"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/data@s2"],
        1,
        "cannot rename 'tank/data@s1': dataset already exists",
    );

    // Recursive EEXIST (the head carries s2) — C's recursive wording (rc 1).
    let out = ofs(dir, &["rename", "-r", "tank/data@s1", "tank/data@s2"]);
    expect_fail(
        &out,
        &["rename", "-r", "tank/data@s1", "tank/data@s2"],
        1,
        "cannot rename 'tank/data@s1': a child dataset already has a snapshot with the new name",
    );

    // `-r` on a head source — C `zfs_do_rename`'s usage error (rc 2, message
    // line followed by the C usage block).
    let out = ofs(dir, &["rename", "-r", "tank/data", "tank/data2"]);
    expect_fail_first_line(
        &out,
        &["rename", "-r", "tank/data", "tank/data2"],
        2,
        "source dataset for recursive rename must be a snapshot",
    );

    // The source tree must be untouched by every failure above.
    let pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
    assert!(pool.dataset("tank/data").is_some(), "source head survives");
    assert!(
        pool.dataset("tank/data/child").is_some(),
        "source child survives"
    );
    assert!(
        pool.dataset("tank/data@s1").is_some(),
        "source snapshot survives"
    );
    assert!(
        pool.dataset("tank/data@s2").is_some(),
        "source s2 snapshot survives"
    );
}
