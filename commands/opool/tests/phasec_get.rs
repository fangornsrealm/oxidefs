//! Step 4: `opool get` byte-parity against a live C `zpool`.
//!
//! Two test groups:
//!
//! * **Byte-parity (soft)** — gated on a live `pb` pool. For a given
//!   `get <args>` the `opool` stdout, stderr, and exit code must all be
//!   byte-identical to `zpool get <args>`.
//! * **Error contract (hard)** — always run. The `-o` parse errors (rc 2 +
//!   the `get` usage body) fire *before* the pool check, and the no-pool
//!   failure (rc 1) fires after it, matching C `zpool_do_get` ordering.

use std::path::Path;
use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_opool")
}

/// Run `opool` with the given args. When `root` is `Some`, `OFS_ROOT` is set
/// to it (engine mode); when `None`, `OFS_ROOT` is cleared (wire mode).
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

/// Run a live C `zpool`.
fn zpool(args: &[&str]) -> std::process::Output {
    Command::new("zpool")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to run zpool: {e}"))
}

/// C `zpool` sees a pool named `name` (gates the soft parity tests).
fn pb_available() -> bool {
    zpool(&["list", "pb"]).status.success()
}

/// Byte-parity: `opool get <args>` vs `zpool get <args>` must agree on stdout,
/// stderr, and exit code. Skips (returns early) when `pb` is unavailable.
fn cmp_case(args: &[&str]) {
    if !pb_available() {
        eprintln!("SKIP: no live 'pb' pool (get byte-parity requires it)");
        return;
    }
    let mut full: Vec<&str> = Vec::with_capacity(args.len() + 1);
    full.push("get");
    full.extend_from_slice(args);
    let got = opool(None, &full);
    let want = zpool(&full);
    assert_eq!(
        got.status.code(),
        want.status.code(),
        "rc mismatch for `get {args:?}` (opool={:?} stderr={:?}, zpool rc={:?})",
        got.status.code(),
        String::from_utf8_lossy(&got.stderr),
        want.status.code()
    );
    assert_eq!(
        got.stdout,
        want.stdout,
        "stdout mismatch for `get {args:?}`\n--- opool ---\n{}\n--- zpool ---\n{}",
        String::from_utf8_lossy(&got.stdout),
        String::from_utf8_lossy(&want.stdout)
    );
    assert_eq!(
        got.stderr,
        want.stderr,
        "stderr mismatch for `get {args:?}`\n--- opool ---\n{}\n--- zpool ---\n{}",
        String::from_utf8_lossy(&got.stderr),
        String::from_utf8_lossy(&want.stderr)
    );
}

// ─────────────────────────────────────────────────────────────────────
// Byte-parity (soft, gated on a live `pb` pool)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn get_all() {
    cmp_case(&["all", "pb"]);
}

#[test]
fn get_single_size() {
    cmp_case(&["size", "pb"]);
}

#[test]
fn get_multi_comment_size() {
    cmp_case(&["comment,size", "pb"]);
}

#[test]
fn get_headerless() {
    cmp_case(&["-H", "size", "pb"]);
}

#[test]
fn get_literal() {
    cmp_case(&["-p", "size", "pb"]);
}

#[test]
fn get_o_value_all() {
    cmp_case(&["-o", "value", "all", "pb"]);
}

#[test]
fn get_o_name_value() {
    cmp_case(&["-o", "name,value", "comment", "pb"]);
}

#[test]
fn get_known_feature() {
    cmp_case(&["feature@lz4_compress", "pb"]);
}

#[test]
fn get_name_column() {
    cmp_case(&["name", "pb"]);
}

/// An unknown `feature@` name is silently skipped: zero rows → **no header at
/// all**, empty stdout, rc 0 (both C and opool).
#[test]
fn get_unknown_feature_is_empty() {
    cmp_case(&["feature@nonexistent", "pb"]);
    if !pb_available() {
        return;
    }
    let got = opool(None, &["get", "feature@nonexistent", "pb"]);
    assert_eq!(
        got.status.code(),
        Some(0),
        "expected rc 0; stderr={:?}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert!(
        got.stdout.is_empty(),
        "expected no stdout, got {:?}",
        String::from_utf8_lossy(&got.stdout)
    );
}

#[test]
fn get_dedup_table_quota() {
    cmp_case(&["dedup_table_quota", "pb"]);
}

/// `dedup_table_quota`'s VALUE width comes from the *short* column name
/// `DDTQUOTA` (8), not the 17-char property name — a single-prop query keeps
/// the VALUE column at 8. This pins the `pd_colname` width model.
/// (Already covered above; kept explicit for intent.)
#[test]
fn get_capacity_width_uses_colname() {
    // `capacity` colname `CAP` (3) → VALUE width 5, not the full name's 8.
    cmp_case(&["capacity", "pb"]);
}

#[test]
fn get_ashift() {
    // `ashift` renders via `zfs_nicenum` (same class as `size`), not raw
    // decimal — pins the `Disp::Size` classification.
    cmp_case(&["ashift", "pb"]);
}

// ─────────────────────────────────────────────────────────────────────
// Error contract (hard: always run, no live pool needed)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn get_o_invalid_column_is_rc2() {
    let got = opool(None, &["get", "-o", "bogus", "size", "pb"]);
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("invalid column name 'bogus'"),
        "expected the invalid-column message, got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
    assert!(
        err.contains("get [-Hp]"),
        "expected the get usage line, got: {err}"
    );
    assert!(
        got.stdout.is_empty(),
        "expected no stdout, got {:?}",
        String::from_utf8_lossy(&got.stdout)
    );
}

#[test]
fn get_o_too_many_columns_is_rc2() {
    let got = opool(
        None,
        &["get", "-o", "name,property,value,source,x", "size", "pb"],
    );
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("too many fields given to -o option"),
        "expected the too-many message, got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
}

#[test]
fn get_o_all_conflicts_is_rc2() {
    let got = opool(None, &["get", "-o", "name,all", "size", "pb"]);
    assert_eq!(got.status.code(), Some(2), "expected exit code 2");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("\"all\" conflicts with specific fields given to -o option"),
        "expected the all-conflict message, got: {err}"
    );
    assert!(err.contains("usage:"), "expected a usage body, got: {err}");
}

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
    assert!(
        got.stdout.is_empty(),
        "expected no stdout, got {:?}",
        String::from_utf8_lossy(&got.stdout)
    );
}

/// The `-o` parse error (rc 2) must fire **before** the no-pool check (rc 1),
/// matching C `zpool_do_get` which parses options first. Verified in engine
/// mode where the no-pool path is reachable.
#[test]
fn get_o_error_precedes_pool_check() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(
        Some(root.path()),
        &["get", "-o", "bogus", "all", "definitely_not_a_pool"],
    );
    assert_eq!(
        got.status.code(),
        Some(2),
        "expected exit code 2 (arg error, not pool error)"
    );
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("invalid column name 'bogus'"),
        "expected the invalid-column message, got: {err}"
    );
    assert!(
        !err.contains("no such pool"),
        "the no-pool error must not fire before the -o error, got: {err}"
    );
}
