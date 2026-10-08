//! Phase-B `zpool` parity tests for the nine thin commands
//! (`version` / `get` / `set` / `online` / `offline` / `clear` / `reopen` /
//! `reguid` / `sync`).
//!
//! Two kinds of test:
//!
//! * **Arg validation** — pure CLI (no engine, no live `zpool`). The error
//!   line + `usage:` body go to stderr and the exit code is 2, matching C
//!   `usage(B_FALSE)`.
//! * **No-pool** — engine mode (`OFS_ROOT` → tempdir), self-contained (no live
//!   `zpool`). The per-command "no such pool" message + exit code are
//!   byte-exact against a live `zpool`.
//!
//! A **soft** `get all pb` test is gated on a live `pb` pool existing (skips
//! gracefully on machines without it).

use std::path::Path;
use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_opool")
}

/// Run `opool` with the given args. When `root` is `Some`, `OFS_ROOT` is set
/// to it (engine mode); when `None`, `OFS_ROOT` is cleared (wire/stub mode).
fn opool(root: Option<&Path>, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(exe());
    cmd.args(args);
    if let Some(r) = root {
        cmd.env("OFS_ROOT", r);
    } else {
        cmd.env_remove("OFS_ROOT");
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run opool: {e}"))
}

/// True when C `zpool` sees a pool named `name` (used to gate the soft test).
fn zpool_pool_available(name: &str) -> bool {
    Command::new("zpool")
        .args(["list", name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ─────────────────────────────────────────────────────────────────────
// Arg validation (pure CLI: error line + `usage:` body, exit 2)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn set_requires_property_equals_value() {
    let got = opool(None, &["set", "comment", "pb"]);
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("missing value in property=value argument"),
        "expected 'missing value in property=value argument', got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
    assert!(
        err.contains("set <property=value> <pool>"),
        "expected the set usage line, got: {err}"
    );
}

#[test]
fn online_requires_a_device() {
    let got = opool(None, &["online", "pb"]);
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("missing device name"),
        "expected 'missing device name', got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
    assert!(
        err.contains("online [--power][-e] <pool> <device> ..."),
        "expected the online usage line, got: {err}"
    );
}

#[test]
fn offline_requires_a_device() {
    let got = opool(None, &["offline", "pb"]);
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("missing device name"),
        "expected 'missing device name', got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
    assert!(
        err.contains("offline [--power]|[[-f][-t]] <pool> <device> ..."),
        "expected the offline usage line, got: {err}"
    );
}

#[test]
fn arg_validation_precedes_pool_check() {
    // A bogus pool with no device: the *device* usage error fires first
    // (arg validation), not the no-pool error — matching C `zpool online`.
    let got = opool(None, &["online", "definitely_not_a_pool"]);
    assert_eq!(
        got.status.code(),
        Some(2),
        "expected exit code 2 (arg error, not pool error)"
    );
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("missing device name"),
        "expected the device usage error, got: {err}"
    );
    assert!(
        !err.contains("no such pool"),
        "the no-pool error must not fire before arg validation, got: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────
// No-pool (engine mode, self-contained): per-command message + exit code
// ─────────────────────────────────────────────────────────────────────

#[test]
fn get_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["get", "all", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("Cannot get properties of bogus: no such pool available."),
        "expected the get no-pool message, got: {err}"
    );
}

#[test]
fn set_bogus_pool_reports_is_not_a_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["set", "comment=foo", "bogus"]);
    assert_eq!(got.status.code(), Some(22), "expected exit code 22");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': is not a pool"),
        "expected 'is not a pool', got: {err}"
    );
}

#[test]
fn online_bogus_pool_two_line_failure() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["online", "bogus", "/dev/null"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "expected the no-pool line, got: {err}"
    );
    assert!(
        err.contains("failed to open pool \"bogus\""),
        "expected the 'failed to open pool' line, got: {err}"
    );
    // The second line has **no** trailing newline (C parity).
    assert!(
        err.ends_with("failed to open pool \"bogus\""),
        "expected the final line to lack a trailing newline, got: {err:?}"
    );
}

#[test]
fn offline_bogus_pool_two_line_failure() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["offline", "bogus", "/dev/null"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
    assert!(
        err.ends_with("failed to open pool \"bogus\""),
        "expected the final line to lack a trailing newline, got: {err:?}"
    );
}

#[test]
fn clear_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["clear", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn reopen_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["reopen", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn reopen_reports_each_missing_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["reopen", "bogus1", "bogus2"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus1': no such pool"),
        "got: {err}"
    );
    assert!(
        err.contains("cannot open 'bogus2': no such pool"),
        "got: {err}"
    );
}

#[test]
fn reguid_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["reguid", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn sync_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["sync", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────
// Soft parity (gated on a live `pb` pool; skips gracefully otherwise)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn get_all_pb_renders_the_table() {
    if !zpool_pool_available("pb") {
        eprintln!("SKIP: no live 'pb' pool (wire `get` parity requires it)");
        return;
    }
    let got = opool(None, &["get", "all", "pb"]);
    assert!(got.status.success(), "expected success; stderr={}", {
        String::from_utf8_lossy(&got.stderr)
    });
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(out.contains("pb"), "expected the pool name: {out}");
    assert!(out.contains("size"), "expected a `size` row: {out}");
    assert!(
        out.contains("240M"),
        "expected the `240M` size value: {out}"
    );
    assert!(out.contains("capacity"), "expected a `capacity` row: {out}");
    // The header row is present (not headerless).
    assert!(
        out.contains("NAME  PROPERTY"),
        "expected the table header: {out}"
    );
}
