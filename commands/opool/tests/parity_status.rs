//! Wire-parity tests: `opool status` output must be byte-for-byte identical
//! to a live `zpool status` (stdout), and share the stderr/exit-code
//! contract for the invalid-pool case.
//!
//! Each test skips itself (early return) when `zpool` is not installed or
//! the `tank` test pool does not exist, so the suite stays green on
//! machines without a live OpenZFS stack.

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
fn status_tank_matches_zpool() {
    if !pool_available("tank") {
        eprintln!("skipped: zpool/tank not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["status", "tank"]);
    assert!(
        got.status.success(),
        "opool status tank failed: stderr={:?}",
        String::from_utf8_lossy(&got.stderr)
    );
    let want = run("zpool", &["status", "tank"]);
    assert!(want.status.success(), "zpool status tank failed");
    assert_eq!(
        got.stdout, want.stdout,
        "stdout mismatch (opool vs zpool) for `status tank`"
    );
    assert_eq!(got.stderr, want.stderr, "stderr mismatch for `status tank`");
}

#[test]
fn status_all_matches_zpool() {
    if !pool_available("tank") {
        eprintln!("skipped: zpool/tank not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["status"]);
    assert!(got.status.success(), "opool status failed");
    let want = run("zpool", &["status"]);
    assert!(want.status.success(), "zpool status failed");
    assert_eq!(
        got.stdout, want.stdout,
        "stdout mismatch (opool vs zpool) for `status`"
    );
    assert_eq!(got.stderr, want.stderr, "stderr mismatch for `status`");
}

#[test]
fn status_bogus_pool_error() {
    if !zpool_present() {
        eprintln!("skipped: zpool not available");
        return;
    }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["status", "bogus"]);
    let want = run("zpool", &["status", "bogus"]);
    assert_eq!(got.status.code(), want.status.code(), "rc mismatch");
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    assert_eq!(
        got.stderr, want.stderr,
        "stderr mismatch for `status bogus`"
    );
    assert!(got.stdout.is_empty(), "expected no stdout");
}
