//! K7-9 CLI tests: `opool scrub` (`-w` wait / `-s` status / `-c` cancel /
//! `-p` pause / `-r` resume), `opool add`, and `opool attach`.
//!
//! The flag-validation tests run with **no** engine (pure CLI). The functional
//! tests are **engine-mode** (`OFS_ROOT` set to a temp dir) and self-contained
//! — they do not require a live `zpool`, so the suite stays green on machines
//! without an OpenZFS stack.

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

/// A 64 MiB sparse backing file for an engine vdev (same shape as the K7-7
/// `SpaPool` test harness).
fn dev_file(dir: &Path, tag: &str) -> std::path::PathBuf {
    let p = dir.join(format!("vdev_{tag}"));
    std::fs::File::create(&p)
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    p
}

// ─────────────────────────────────────────────────────────────────────
// Flag validation (no engine required)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn scrub_offline_and_resilver_are_mutually_exclusive() {
    let got = opool(None, &["scrub", "-o", "-T", "tank"]);
    assert!(!got.status.success(), "expected failure");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("mutually exclusive"),
        "expected 'mutually exclusive' in stderr, got: {err}"
    );
}

#[test]
fn scrub_control_flags_are_mutually_exclusive() {
    // status + cancel, pause + resume.
    for args in [
        vec!["scrub", "-s", "-c", "tank"],
        vec!["scrub", "-p", "-r", "tank"],
    ] {
        let got = opool(None, &args);
        assert!(!got.status.success(), "expected failure for {args:?}");
        let err = String::from_utf8_lossy(&got.stderr);
        assert!(
            err.contains("mutually exclusive"),
            "expected 'mutually exclusive' in stderr for {args:?}, got: {err}"
        );
    }
}

#[test]
fn scrub_wait_cannot_be_combined_with_control() {
    for args in [
        vec!["scrub", "-w", "-c", "tank"],
        vec!["scrub", "-w", "-s", "tank"],
        vec!["scrub", "-w", "-p", "tank"],
    ] {
        let got = opool(None, &args);
        assert!(!got.status.success(), "expected failure for {args:?}");
        let err = String::from_utf8_lossy(&got.stderr);
        assert!(
            err.contains("-w cannot be used"),
            "expected '-w cannot be used' in stderr for {args:?}, got: {err}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────
// Engine-mode error-text parity (bogus pool)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn scrub_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let got = opool(Some(root.path()), &["scrub", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("no such pool"),
        "expected 'no such pool' in stderr, got: {err}"
    );
}

#[test]
fn add_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let dev = dev_file(root.path(), "a");
    let got = opool(
        Some(root.path()),
        &["add", "bogus", dev.to_string_lossy().as_ref()],
    );
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("no such pool"),
        "expected 'no such pool' in stderr, got: {err}"
    );
}

#[test]
fn attach_bogus_pool_reports_no_such_pool() {
    let root = tempfile::tempdir().unwrap();
    let a = dev_file(root.path(), "a");
    let b = dev_file(root.path(), "b");
    let got = opool(
        Some(root.path()),
        &[
            "attach",
            "bogus",
            a.to_string_lossy().as_ref(),
            b.to_string_lossy().as_ref(),
        ],
    );
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("no such pool"),
        "expected 'no such pool' in stderr, got: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────
// Engine-mode functional tests (create in one process, verb in another)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn scrub_wait_completes_in_one_invocation() {
    let root = tempfile::tempdir().unwrap();
    let dev = dev_file(root.path(), "a");

    let create = opool(
        Some(root.path()),
        &["create", "tank", dev.to_string_lossy().as_ref()],
    );
    assert!(
        create.status.success(),
        "create failed: stderr={}",
        String::from_utf8_lossy(&create.stderr)
    );

    // `scrub -w` starts the scan and blocks until it completes (self-contained
    // in one process, since the scan state is in-memory).
    let got = opool(Some(root.path()), &["scrub", "-w", "tank"]);
    assert!(
        got.status.success(),
        "scrub -w failed: stderr={}",
        String::from_utf8_lossy(&got.stderr)
    );
}

#[test]
fn scrub_cancel_when_idle_reports_c_text() {
    let root = tempfile::tempdir().unwrap();
    let dev = dev_file(root.path(), "a");
    let create = opool(
        Some(root.path()),
        &["create", "tank", dev.to_string_lossy().as_ref()],
    );
    assert!(
        create.status.success(),
        "create failed: stderr={}",
        String::from_utf8_lossy(&create.stderr)
    );

    // C `zpool scrub -s` with no scan in progress: `dsl_scan_cancel_check`
    // ENOENT → `EZFS_NO_SCRUB` — byte-exact text, rc 1, no stdout.
    let got = opool(Some(root.path()), &["scrub", "-c", "tank"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    assert!(
        got.stdout.is_empty(),
        "no stdout expected, got: {}",
        String::from_utf8_lossy(&got.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&got.stderr),
        "cannot cancel scrubbing tank: there is no active scrub\n"
    );
}

#[test]
fn scrub_pause_when_idle_succeeds_silently() {
    let root = tempfile::tempdir().unwrap();
    let dev = dev_file(root.path(), "a");
    let create = opool(
        Some(root.path()),
        &["create", "tank", dev.to_string_lossy().as_ref()],
    );
    assert!(
        create.status.success(),
        "create failed: stderr={}",
        String::from_utf8_lossy(&create.stderr)
    );

    // C `zpool scrub -p` with no scrub in progress: the kernel ENOENT is
    // swallowed by libzfs (`zpool_scrub`, libzfs_pool.c) → rc 0, silent.
    let got = opool(Some(root.path()), &["scrub", "-p", "tank"]);
    assert!(
        got.status.success(),
        "expected success, stderr={}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert!(
        got.stdout.is_empty(),
        "no stdout expected, got: {}",
        String::from_utf8_lossy(&got.stdout)
    );
    assert!(
        got.stderr.is_empty(),
        "no stderr expected, got: {}",
        String::from_utf8_lossy(&got.stderr)
    );
}

#[test]
fn add_grows_topology_and_persists_for_status() {
    let root = tempfile::tempdir().unwrap();
    let dev_a = dev_file(root.path(), "a");
    let dev_b = dev_file(root.path(), "b");

    let create = opool(
        Some(root.path()),
        &["create", "tank", dev_a.to_string_lossy().as_ref()],
    );
    assert!(
        create.status.success(),
        "create failed: stderr={}",
        String::from_utf8_lossy(&create.stderr)
    );

    let add = opool(
        Some(root.path()),
        &["add", "tank", dev_b.to_string_lossy().as_ref()],
    );
    assert!(
        add.status.success(),
        "add failed: stderr={}",
        String::from_utf8_lossy(&add.stderr)
    );

    // A *subsequent* `status` invocation must see the new top vdev (this is
    // the cross-invocation persistence `spa_register_device` provides).
    let status = opool(Some(root.path()), &["status", "tank"]);
    assert!(
        status.status.success(),
        "status failed: stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let out = String::from_utf8_lossy(&status.stdout);
    assert!(
        out.contains("vdev_b"),
        "expected the added device to appear in `status`, got:\n{out}"
    );
}

#[test]
fn attach_single_to_mirror_persists_for_status() {
    let root = tempfile::tempdir().unwrap();
    let dev_a = dev_file(root.path(), "a");
    let dev_b = dev_file(root.path(), "b");

    let create = opool(
        Some(root.path()),
        &["create", "tank", dev_a.to_string_lossy().as_ref()],
    );
    assert!(
        create.status.success(),
        "create failed: stderr={}",
        String::from_utf8_lossy(&create.stderr)
    );

    let attach = opool(
        Some(root.path()),
        &[
            "attach",
            "tank",
            dev_a.to_string_lossy().as_ref(),
            dev_b.to_string_lossy().as_ref(),
        ],
    );
    assert!(
        attach.status.success(),
        "attach failed: stderr={}",
        String::from_utf8_lossy(&attach.stderr)
    );

    let status = opool(Some(root.path()), &["status", "tank"]);
    assert!(
        status.status.success(),
        "status failed: stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let out = String::from_utf8_lossy(&status.stdout);
    // C `zpool attach` runs a RESILVER: until it settles, the pool's top is
    // a `replacing` vdev carrying both legs (K7, `Spa::resume_resilver`) —
    // a *subsequent* `status` invocation must name the new leg (the
    // cross-invocation persistence `spa_register_device` provides).
    assert!(
        out.to_lowercase().contains("replacing"),
        "expected a replacing vdev in `status` (mid-RESILVER), got:\n{out}"
    );
    assert!(
        out.contains("vdev_b"),
        "expected the new leg to appear in `status`, got:\n{out}"
    );

    // `opool wait` settles the RESILVER (K7-D8, C `zpool wait`): the
    // `replacing` topology collapses to a two-leg mirror.
    let wait = opool(Some(root.path()), &["wait", "tank"]);
    assert!(
        wait.status.success(),
        "wait failed: stderr={}",
        String::from_utf8_lossy(&wait.stderr)
    );
    let status = opool(Some(root.path()), &["status", "tank"]);
    assert!(
        status.status.success(),
        "status (settled) failed: stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let out = String::from_utf8_lossy(&status.stdout);
    assert!(
        out.to_lowercase().contains("mirror"),
        "expected a mirror vdev in `status`, got:\n{out}"
    );
    assert!(
        out.contains("vdev_b"),
        "expected the new leg to appear in `status`, got:\n{out}"
    );
}
