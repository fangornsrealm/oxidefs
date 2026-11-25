//! Phase-E `zpool` parity tests for the `wait` verb (C `zpool wait`).
//!
//! For the verb the tests cover:
//!
//! * **No-pool** — engine mode (`OFS_ROOT` → tempdir), self-contained. The
//!   per-command "no such pool" message + exit code match the sibling thin
//!   verbs (`trim` / `checkpoint` / `reguid`).
//! * **Happy path** — engine mode: a real pool is created over a file-image
//!   vdev, then `wait` on the idle pool is a **silent success** (exit 0,
//!   no output) — the C `zpool wait` contract (K7-D8: `wait_engine()` →
//!   `SpaPool::wait_op()`; an idle pool waits for nothing). The verb is the
//!   settle path for the RESILVERs left by `opool attach` / `opool replace`
//!   (K7-2) and the wait half of `opool scrub -w`.
//! * **Flags** — `-t activities`, `-p`, `-H`, `-n` are accepted (the C
//!   `zpool wait` flag surface).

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
fn wait_on_idle_pool_is_silent_success() {
    let (dir, _img) = make_pool();
    let got = opool(Some(dir.path()), &["wait", "tank"]);
    assert!(
        got.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    // C `zpool wait` on an idle pool: nothing to wait for — silent success
    // (no output; K7-D8).
    assert!(
        got.stdout.is_empty(),
        "wait on an idle pool should print nothing: {}",
        String::from_utf8_lossy(&got.stdout)
    );
}

#[test]
fn wait_accepts_the_c_flag_set() {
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
        "wait (flags) failed: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    // The C flag surface (`-t`/`-p`/`-H`/`-n`, plus `--json`) is accepted;
    // on an idle pool the wait is still a silent success (K7-D8).
    assert!(
        got.stdout.is_empty(),
        "wait (flags) on an idle pool should print nothing: {}",
        String::from_utf8_lossy(&got.stdout)
    );
}
