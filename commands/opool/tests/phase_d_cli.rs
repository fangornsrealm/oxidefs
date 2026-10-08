//! Phase-D `zpool` parity tests for the five thin pool commands
//! (`trim` / `initialize` / `condense` / `prefetch` / `ddtprune`).
//!
//! For each verb the tests cover:
//!
//! * **No-pool** — engine mode (`OFS_ROOT` → tempdir), self-contained. The
//!   per-command "no such pool" message + exit code match the sibling thin
//!   verbs (`reguid` / `sync` / `checkpoint`).
//! * **Happy path** — engine mode: a real pool is created over a file-image
//!   vdev, then the command emits its `CommandDescriptor` (the exact `IocCmd`
//!   + numeric `cmd_num`), pinning the wire contract the engine will consume.
//!
//! The engine deliberately reports these verbs as `NotSupported` today (see the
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

/// Verify a thin pool verb: the no-pool error (engine mode) and the happy-path
/// `CommandDescriptor` (correct `IocCmd` + numeric `cmd_num`).
fn verify_thin_verb(verb: &str, ioc: &str, cmd_num_hex: &str) {
    // No-pool: C-parity "no such pool" (rc 1).
    let dir = tempfile::tempdir().unwrap();
    let got = opool(Some(dir.path()), &[verb, "bogus"]);
    assert_eq!(got.status.code(), Some(1), "{verb} bogus: expected rc 1");
    let err = String::from_utf8_lossy(&got.stderr);
    assert!(
        err.contains("cannot open 'bogus': no such pool"),
        "{verb} bogus: expected no-pool message, got: {err}"
    );

    // Happy path: the descriptor pins the wire contract.
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &[verb, "tank"]);
    assert!(
        got.status.success(),
        "{verb} tank failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let out = String::from_utf8_lossy(&got.stdout);
    assert!(out.contains(ioc), "{verb}: expected {ioc} in: {out}");
    assert!(
        out.contains(cmd_num_hex),
        "{verb}: expected {cmd_num_hex} in: {out}"
    );
}

#[test]
fn trim_descriptor() {
    verify_thin_verb("trim", "PoolTrim", "0x005a50");
}

#[test]
fn initialize_descriptor() {
    verify_thin_verb("initialize", "PoolInitialize", "0x005a4f");
}

#[test]
fn condense_descriptor() {
    verify_thin_verb("condense", "PoolCondense", "0x005a5a");
}

#[test]
fn prefetch_descriptor() {
    verify_thin_verb("prefetch", "PoolPrefetch", "0x005a58");
}

#[test]
fn ddtprune_descriptor() {
    verify_thin_verb("ddtprune", "PoolDdtPrune", "0x005a59");
}

#[test]
fn trim_json_descriptor_is_well_formed() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["--json", "trim", "tank"]);
    assert!(
        got.status.success(),
        "trim --json failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&got.stdout).expect("trim --json must be valid JSON");
    assert_eq!(parsed["command"], "PoolTrim");
    assert_eq!(parsed["cmd_num"].as_u64(), Some(0x5a50));
    assert_eq!(parsed["payload"]["pool"], "tank");
}
