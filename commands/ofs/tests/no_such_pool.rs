//! K8b: the `ofs` "no such pool" parity batch — every dataset verb's
//! pool-missing stderr (and rc) pinned against the C `zfs` oracle (probed
//! from live OpenZFS 2.4.4, all on a fresh `OFS_ROOT` with no pools):
//!
//! - `create P/ds`   → `cannot create 'P/ds': no such pool 'P'` (C
//!   `check_parents`; rc 1);
//! - `destroy P/ds`  → `cannot open 'P/ds': dataset does not exist`
//!   (C `zfs_open`'s ENOENT aux; rc 1);
//! - `rename P/a P/b`→ `cannot open 'P/a': dataset does not exist`
//!   (source open first; rc 1);
//! - `get all P/ds`  → `cannot open 'P/ds': dataset does not exist` (rc 1);
//! - `set k=v P/ds`  → `cannot open 'P/ds': dataset does not exist` (rc 1);
//! - `snapshot P/d@s`→ `cannot open 'P/d': dataset does not exist` + usage
//!   (rc 2, the head — not the snapshot — is named);
//! - `list P/ds`     → `cannot open 'P/ds': dataset does not exist` (rc 1);
//! - `promote P/ds`  → `cannot open 'P/ds': dataset does not exist` (rc 1).
//!
//! Verbs with distinct OpenZFS rules are deliberately NOT here (separate
//! follow-ups): `hold`/`holds` (`'P/ds' is not a snapshot`), `clone`
//! (reports the ORIGIN name), `allow` (arg-model), `send`/`receive`
//! (`cannot send/receive '…': no such pool` — see `send_receive.rs`).

use std::path::Path;
use std::process::{Command, Output, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");

/// C `zfs snapshot` usage text (stderr on the pool-missing path, rc 2).
const SNAPSHOT_USAGE: &str = "usage:\n\tsnapshot [-r] [-o property=value] ... <filesystem|volume>@<snap> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]";

/// Run `ofs` in engine mode rooted at `dir` (stdin nulled).
fn ofs(dir: &Path, args: &[&str]) -> Output {
    Command::new(EXE)
        .env("OFS_ROOT", dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("running `ofs {args:?}`: {e}"))
}

/// rc `code`, empty stdout, and the exact single-line C-parity stderr text.
fn expect_fail(out: &Output, args: &[&str], code: i32, stderr_line: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "expected rc {code} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{stderr_line}\n")
    );
}

#[test]
fn create_missing_pool_names_the_pool() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_create")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["create", "ghostpool/data"]),
        &["create", "ghostpool/data"],
        1,
        "cannot create 'ghostpool/data': no such pool 'ghostpool'",
    );
}

#[test]
fn destroy_missing_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_destroy")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["destroy", "ghostpool/data"]),
        &["destroy", "ghostpool/data"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn rename_missing_source_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_rename")
        .tempdir()
        .expect("tempdir");
    // The source is opened before `check_parents`, so the source pool's
    // absence wins (C `zfs_open`'s ENOENT aux).
    expect_fail(
        &ofs(dir.path(), &["rename", "ghostpool/a", "ghostpool/b"]),
        &["rename", "ghostpool/a", "ghostpool/b"],
        1,
        "cannot open 'ghostpool/a': dataset does not exist",
    );
}

#[test]
fn get_missing_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_get")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["get", "all", "ghostpool/data"]),
        &["get", "all", "ghostpool/data"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn set_missing_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_set")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["set", "recordsize=128k", "ghostpool/data"]),
        &["set", "recordsize=128k", "ghostpool/data"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn snapshot_missing_pool_names_the_head_and_uses_rc2() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_snap")
        .tempdir()
        .expect("tempdir");
    let out = ofs(dir.path(), &["snapshot", "ghostpool/data@snap"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected rc 2; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("cannot open 'ghostpool/data': dataset does not exist\n{SNAPSHOT_USAGE}\n")
    );
}

#[test]
fn list_missing_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_list")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["list", "ghostpool/data"]),
        &["list", "ghostpool/data"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn promote_missing_pool_reads_dataset_not_exist() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_promote")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["promote", "ghostpool/data"]),
        &["promote", "ghostpool/data"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}
