//! Wire-parity tests: `ofs list` output must be byte-for-byte identical to
//! a live `zfs list` (stdout), and share the stderr/exit-code contract for
//! the error cases.
//!
//! Each test skips itself (early return) when `zfs` is not installed or the
//! `tank` test pool does not exist, so the suite stays green on machines
//! without a live OpenZFS stack.
//!
//! Note: `zfs list -o <bad>` additionally prints a version-specific usage
//! dump to stderr; we only require the first line and the exit code to
//! match (reproducing the usage dump is intentionally out of scope).

use std::process::Command;

fn run(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {program}: {e}"))
}

/// `zfs` binary is present on PATH.
fn zfs_present() -> bool {
    Command::new("which")
        .arg("zfs")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `zfs` is present AND the `tank` pool is listable (rc 0).
fn tank_available() -> bool {
    zfs_present() && run("zfs", &["list", "tank"]).status.success()
}

fn assert_parity(args: &[&str]) {
    let exe = env!("CARGO_BIN_EXE_ofs");
    let got = run(exe, args);
    let want = run("zfs", args);
    assert_eq!(
        got.status.code(),
        want.status.code(),
        "rc mismatch for `list {args:?}`"
    );
    assert_eq!(
        got.stdout, want.stdout,
        "stdout mismatch (ofs vs zfs) for `list {args:?}`"
    );
    assert_eq!(
        got.stderr, want.stderr,
        "stderr mismatch for `list {args:?}`"
    );
}

#[test]
fn list_all_matches_zfs() {
    if !tank_available() {
        eprintln!("skipped: zfs/tank not available");
        return;
    }
    assert_parity(&["list"]);
}

#[test]
fn list_pool_matches_zfs() {
    if !tank_available() {
        eprintln!("skipped: zfs/tank not available");
        return;
    }
    assert_parity(&["list", "tank"]);
}

#[test]
fn list_positional_datasets_match_zfs() {
    if !tank_available() {
        eprintln!("skipped: zfs/tank not available");
        return;
    }
    assert_parity(&["list", "tank/data", "tank/data/deep"]);
}

#[test]
fn list_o_name_used_matches_zfs() {
    if !tank_available() {
        eprintln!("skipped: zfs/tank not available");
        return;
    }
    assert_parity(&["list", "-o", "name,used"]);
}

#[test]
fn list_o_all_columns_match_zfs() {
    if !tank_available() {
        eprintln!("skipped: zfs/tank not available");
        return;
    }
    assert_parity(&[
        "list",
        "-o",
        "name,type,used,available,referenced,mountpoint,origin",
    ]);
}

#[test]
fn list_nonexistent_dataset_error() {
    if !zfs_present() {
        eprintln!("skipped: zfs not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_ofs");
    let got = run(exe, &["list", "nonexistent"]);
    let want = run("zfs", &["list", "nonexistent"]);
    assert_eq!(got.status.code(), want.status.code(), "rc mismatch");
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    assert_eq!(
        got.stderr, want.stderr,
        "stderr mismatch for `list nonexistent`"
    );
    assert!(got.stdout.is_empty(), "expected no stdout");
}

#[test]
fn list_bogus_column_error() {
    if !zfs_present() {
        eprintln!("skipped: zfs not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_ofs");
    let got = run(exe, &["list", "-o", "bogus"]);
    let want = run("zfs", &["list", "-o", "bogus"]);
    assert_eq!(got.status.code(), want.status.code(), "rc mismatch");
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let want_err = String::from_utf8_lossy(&want.stderr);
    let got_err = String::from_utf8_lossy(&got.stderr);
    let first_line = want_err.lines().next().unwrap_or("");
    assert!(
        got_err.lines().next() == Some(first_line),
        "first stderr line mismatch:\n  ofs:  {got_err:?}\n  zfs:  {want_err:?}",
    );
    assert!(got.stdout.is_empty(), "expected no stdout");
}
