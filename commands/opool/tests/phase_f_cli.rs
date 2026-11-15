//! Phase-F `zpool` parity tests for the three thin commands
//! (`checkpoint` / `upgrade` / `history`).
//!
//! Three kinds of test:
//!
//! * **No-pool** — engine mode (`OFS_ROOT` → tempdir), self-contained (no live
//!   `zpool`). The per-command "no such pool" message + exit code match the
//!   sibling thin verbs (`reguid` / `clear`).
//! * **Happy path** — engine mode: a real pool is created over a file-image
//!   vdev, then each command emits its `CommandDescriptor` (the exact `IocCmd`
//!   + numeric `cmd_num`). This pins the wire contract the engine will consume
//!   once it implements these verbs.
//! * **JSON** — the `--json` descriptor is a well-formed document.
//!
//! The engine reports `checkpoint` / `history` as `NotSupported` today (see
//! the `unsupported_commands` contract tests in `oxidefs-fuse`); these tests
//! pin the *CLI surface* — arg handling + no-pool parity + the descriptor
//! they emit. `upgrade` is now a real engine verb (O12): the happy path
//! pins C `zpool upgrade`'s "all features already enabled" outcome instead
//! of the descriptor.

use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::Path;
use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_opool")
}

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

/// A 128 MiB sparse file image to use as a single-disk vdev.
fn make_vdev(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("tank0.img");
    let mut f = File::options()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.set_len(128 * 1024 * 1024).unwrap();
    let _ = f.seek(SeekFrom::Start(0));
    path
}

/// Create a `tank` pool over a file-image vdev in engine mode; return the root.
fn make_pool() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let img = make_vdev(dir.path());
    let create = opool(Some(dir.path()), &["create", "tank", img.to_str().unwrap()]);
    assert!(
        create.status.success(),
        "create failed: {} {}",
        String::from_utf8_lossy(&create.stdout),
        String::from_utf8_lossy(&create.stderr)
    );
    (dir, img)
}

// ─────────────────────────────────────────────────────────────────────
// No-pool (engine mode, self-contained): message + exit code
// ─────────────────────────────────────────────────────────────────────

#[test]
fn checkpoint_bogus_pool_reports_no_such_pool() {
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &["checkpoint", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn upgrade_bogus_pool_reports_no_such_pool() {
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &["upgrade", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn history_bogus_pool_reports_no_such_pool() {
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &["history", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────
// Happy path (engine mode): the descriptor pins the wire contract
// ─────────────────────────────────────────────────────────────────────

#[test]
fn checkpoint_emits_the_pool_checkpoint_descriptor() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["checkpoint", "tank"]);
    assert!(
        got.status.success(),
        "checkpoint failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(
        out.contains("PoolCheckpoint"),
        "expected the PoolCheckpoint descriptor: {out}"
    );
    assert!(out.contains("0x005a4d"), "expected cmd_num 0x005a4d: {out}");
}

#[test]
fn upgrade_reports_all_features_enabled() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["upgrade", "tank"]);
    assert!(
        got.status.success(),
        "upgrade failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    // C `zpool upgrade` on a pool whose features are all enabled: the
    // "already has all supported and requested features enabled" line on
    // stderr, nothing on stdout.
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("Pool 'tank' already has all supported and requested features enabled."),
        "expected the C all-features-enabled line, got: {err}"
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(out.is_empty(), "stdout must be empty, got: {out}");
}

#[test]
fn history_emits_the_pool_get_history_descriptor() {
    let (dir, _img) = make_pool();
    // With a named pool ...
    let got = opool(Some(dir.path()), &["history", "tank"]);
    assert!(
        got.status.success(),
        "history failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(
        out.contains("PoolGetHistory"),
        "expected PoolGetHistory: {out}"
    );
    assert!(out.contains("0x005a0a"), "expected cmd_num 0x005a0a: {out}");

    // ... and with no pool (lists every active pool) it still succeeds.
    let any = opool(Some(dir.path()), &["history"]);
    assert!(
        any.status.success(),
        "history (no pool) failed: {}",
        String::from_utf8_lossy(&any.stderr)
    );
    assert!(
        String::from_utf8_lossy(&any.stdout).contains("PoolGetHistory"),
        "expected PoolGetHistory with no pool"
    );
}

#[test]
fn checkpoint_json_descriptor_is_well_formed() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["--json", "checkpoint", "tank"]);
    assert!(
        got.status.success(),
        "checkpoint --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("checkpoint --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolCheckpoint");
    assert_eq!(parsed["cmd_num"].as_u64(), Some(0x5a4d));
    assert_eq!(parsed["payload"]["pool"], "tank");
}

// ─────────────────────────────────────────────────────────────────────
// `checkpoint -d` (discard) + `-w` (wait) — the Phase-F completion criteria
// (plan 80: `opool checkpoint -d tank` → `PoolDiscardCheckpoint`)
// ─────────────────────────────────────────────────────────────────────

#[test]
fn checkpoint_discard_bogus_pool_reports_no_such_pool() {
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &["checkpoint", "-d", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected exit code 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn checkpoint_discard_emits_the_pool_discard_checkpoint_descriptor() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["checkpoint", "-d", "tank"]);
    assert!(
        got.status.success(),
        "checkpoint -d failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(
        out.contains("PoolDiscardCheckpoint"),
        "expected the PoolDiscardCheckpoint descriptor: {out}"
    );
    assert!(out.contains("0x005a4e"), "expected cmd_num 0x005a4e: {out}");
}

#[test]
fn checkpoint_discard_json_descriptor_is_well_formed() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["--json", "checkpoint", "-d", "tank"]);
    assert!(
        got.status.success(),
        "checkpoint -d --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("checkpoint -d --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolDiscardCheckpoint");
    assert_eq!(parsed["cmd_num"].as_u64(), Some(0x5a4e));
    assert_eq!(parsed["payload"]["pool"], "tank");
    assert_eq!(parsed["payload"]["discard"], true);
}

#[test]
fn checkpoint_wait_flag_is_reflected_in_the_payload() {
    let (dir, _img) = make_pool();
    // `-w` on create: still `PoolCheckpoint`, but the payload carries wait.
    let got = opool(Some(dir.path()), &["--json", "checkpoint", "-w", "tank"]);
    assert!(
        got.status.success(),
        "checkpoint -w --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("checkpoint -w --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolCheckpoint");
    assert_eq!(parsed["cmd_num"].as_u64(), Some(0x5a4d));
    assert_eq!(parsed["payload"]["wait"], true);

    // `-d -w`: discard + wait both present.
    let got = opool(
        Some(dir.path()),
        &["--json", "checkpoint", "-d", "-w", "tank"],
    );
    assert!(
        got.status.success(),
        "checkpoint -d -w --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("checkpoint -d -w --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolDiscardCheckpoint");
    assert_eq!(parsed["payload"]["discard"], true);
    assert_eq!(parsed["payload"]["wait"], true);
}
