//! Wire-parity tests: `opool list` output must be byte-for-byte identical to
//! a live `zpool list` (stdout), and share the stderr/exit-code contract for
//! the invalid-pool case.
//!
//! Each test skips itself (early return) when `zpool` is not installed or the
//! `tank` test pool does not exist, so the suite stays green on machines
//! without a live OpenZFS stack.

use std::process::Command;

fn run(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run {program}: {e}"))
}

/// `zpool` binary is present on PATH.
fn zpool_present() -> bool {
    Command::new("which")
        .arg("zpool")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `zpool` is present AND the named pool is open (status rc 0).
fn pool_available(pool: &str) -> bool {
    zpool_present() && run("zpool", &["status", pool]).status.success()
}

#[test]
fn list_tank_matches_zpool() {
    if !pool_available("tank") {
        eprintln!("skipped: zpool/tank not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["list", "tank"]);
    assert!(
        got.status.success(),
        "opool list tank failed: stderr={:?}",
        String::from_utf8_lossy(&got.stderr)
    );
    let want = run("zpool", &["list", "tank"]);
    assert!(want.status.success(), "zpool list tank failed");
    assert_eq!(
        got.stdout,
        want.stdout,
        "stdout mismatch (opool vs zpool) for `list tank`\n--- opool ---\n{}\n--- zpool ---\n{}",
        String::from_utf8_lossy(&got.stdout),
        String::from_utf8_lossy(&want.stdout)
    );
    assert_eq!(got.stderr, want.stderr, "stderr mismatch for `list tank`");
}

#[test]
fn list_all_matches_zpool() {
    if !pool_available("tank") {
        eprintln!("skipped: zpool/tank not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["list"]);
    assert!(
        got.status.success(),
        "opool list failed: stderr={:?}",
        String::from_utf8_lossy(&got.stderr)
    );
    let want = run("zpool", &["list"]);
    assert!(want.status.success(), "zpool list failed");
    assert_eq!(
        got.stdout,
        want.stdout,
        "stdout mismatch (opool vs zpool) for `list`\n--- opool ---\n{}\n--- zpool ---\n{}",
        String::from_utf8_lossy(&got.stdout),
        String::from_utf8_lossy(&want.stdout)
    );
    assert_eq!(got.stderr, want.stderr, "stderr mismatch for `list`");
}

#[test]
fn list_mixed_valid_invalid_is_rc0() {
    if !pool_available("tank") {
        eprintln!("skipped: zpool/tank not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["list", "tank", "boguspool"]);
    // Mixed: the valid pool is listed (stdout), the invalid one is reported
    // (stderr), and the exit code is 0 (at least one pool listed).
    assert_eq!(
        got.status.code(),
        Some(0),
        "expected rc 0; stderr={:?}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert!(
        got.stdout.starts_with(b"NAME"),
        "expected the pool table on stdout; got: {:?}",
        String::from_utf8_lossy(&got.stdout)
    );
    assert_eq!(
        got.stderr,
        b"cannot open 'boguspool': no such pool\n".as_slice(),
        "stderr mismatch for `list tank boguspool`"
    );
}

#[test]
fn list_bogus_pool_error() {
    if !zpool_present() {
        eprintln!("skipped: zpool not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["list", "boguspool"]);
    let want = run("zpool", &["list", "boguspool"]);
    assert_eq!(got.status.code(), want.status.code(), "rc mismatch");
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    assert_eq!(
        got.stderr, want.stderr,
        "stderr mismatch for `list boguspool`"
    );
    assert!(got.stdout.is_empty(), "expected no stdout");
}
