//! K4 D05 end-to-end: in engine mode (`OFS_ROOT` set), `ofs rename` drives
//! the real engine verb (`Pool::rename` → `dsl_rename`) over the pool's vdev
//! file — a head rename (the snapshots + descendants follow, siblings are
//! untouched), the no-op (identical names), and the C `zfs rename` error
//! wording for every gate (all rc 1 — C `zfs_do_rename`'s boolean return;
//! success is silent). The wordings are pinned from live OpenZFS 2.4.4.
//!
//! Documented MVP gap (C would succeed — its tag-rename path): a snapshot
//! source is refused with an explicit engine-gap message, not C wording.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_fuse::engine::Pool;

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

/// A `tank/data` head with a child and a snapshot (the rename set), plus a
/// sibling that must survive the rename.
fn make_tree(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create data");
    pool.create_dataset("data/child", Txg::MINIMUM)
        .expect("create child");
    pool.snapshot("data", "s1", Txg::MINIMUM).expect("snapshot");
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

    // The rename: head + child + snapshot follow (C `dsl_dir_rename_sync`).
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
    {
        let mut pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
        pool.create_dataset("data2", Txg::MINIMUM)
            .expect("create data2");
    }
    let out = ofs(dir, &["rename", "tank/data", "tank/data2"]);
    expect_fail(
        &out,
        &["rename", "tank/data", "tank/data2"],
        1,
        "cannot rename 'tank/data': dataset already exists",
    );

    // Snapshot source — a documented engine gap (C renames the tag and
    // succeeds; oxide refuses with an explicit message, rc 1).
    let out = ofs(dir, &["rename", "tank/data@s1", "tank/data2"]);
    expect_fail(
        &out,
        &["rename", "tank/data@s1", "tank/data2"],
        1,
        "cannot rename 'tank/data@s1': snapshot rename is not supported (engine gap)",
    );

    // The source must be untouched by every failure above.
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
}
