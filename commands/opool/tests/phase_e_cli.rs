//! Phase-E `zpool` parity tests for the `wait` thin command (C `zpool wait`).
//!
//! For the verb the tests cover:
//!
//! * **No-pool** — engine mode (`OFS_ROOT` → tempdir), self-contained. The
//!   per-command "no such pool" message + exit code match the sibling thin
//!   verbs (`trim` / `checkpoint` / `reguid`).
//! * **Happy path** — engine mode: a real pool is created over a file-image
//!   vdev, then `wait` emits its `CommandDescriptor` (the exact `IocCmd` +
//!   numeric `cmd_num`), pinning the wire contract the engine will consume.
//! * **Flags** — `-t activities`, `-p`, `-H`, `-n` are carried in the payload.
//!
//! The engine deliberately reports `PoolWait` as `NotSupported` today (see the
//! `unsupported_commands` contract tests in `oxidefs-fuse`); these tests pin
//! the *CLI surface*.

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

#[test]
fn wait_bogus_pool_reports_no_such_pool() {
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &["wait", "bogus"]);
    assert_eq!(got.status.code(), Some(1), "expected rc 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "got: {err}"
    );
}

#[test]
fn wait_emits_the_pool_wait_descriptor() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["wait", "tank"]);
    assert!(
        got.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(out.contains("PoolWait"), "expected PoolWait: {out}");
    assert!(out.contains("0x005a53"), "expected cmd_num 0x005a53: {out}");
}

#[test]
fn wait_json_descriptor_is_well_formed() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["--json", "wait", "tank"]);
    assert!(
        got.status.success(),
        "wait --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("wait --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolWait");
    assert_eq!(parsed["cmd_num"].as_u64(), Some(0x5a53));
    assert_eq!(parsed["payload"]["pool"], "tank");
}

#[test]
fn wait_activities_and_flags_are_in_the_payload() {
    let (dir, _img) = make_pool();
    let got = opool(
        Some(dir.path()),
        &[
            "--json",
            "wait",
            "-t",
            "scrub,resilver,trim",
            "-p",
            "-H",
            "-n",
            "tank",
        ],
    );
    assert!(
        got.status.success(),
        "wait (flags) --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("wait (flags) --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolWait");
    assert_eq!(parsed["payload"]["pool"], "tank");
    assert_eq!(parsed["payload"]["activities"], "scrub,resilver,trim");
    assert_eq!(parsed["payload"]["exact"], true);
    assert_eq!(parsed["payload"]["scripted"], true);
    assert_eq!(parsed["payload"]["headers_once"], true);
}
