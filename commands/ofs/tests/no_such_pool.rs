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
//! - `promote P/ds`  → `cannot open 'P/ds': dataset does not exist` (rc 1);
//! - `hold t P/ds`   → `'P/ds' is not a snapshot` (C's `strchr` check
//!   precedes any open; rc 1) and `hold t P/d@s` → `cannot open 'P/d':
//!   dataset does not exist` (the head is named; rc 1);
//! - `release t P/ds`→ `'P/ds' is not a snapshot` (rc 1) and
//!   `release t P/d@s` → `cannot open 'P/d': dataset does not exist` (rc 1).
//!
//! With a pool present, the missing-dataset variants pin the per-verb rules
//! (the head-missing `cannot open`, the head-present snapshot-missing
//! `cannot hold/release … snapshot '…'` wordings, and the held / not-held
//! tag round-trip).
//!
//! Verbs with distinct OpenZFS rules are deliberately NOT here (separate
//! follow-ups): `allow` (arg-model), `send`/`receive` (`cannot
//! send/receive '…': no such pool` — see `send_receive.rs`).  `holds` and
//! `clone` already match the oracle (verified in code; `holds` pins the
//! `'…' is not a snapshot` + `no datasets available` pair, `clone` reports
//! the ORIGIN name).

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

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

/// rc 0, empty stdout, empty stderr (C `zfs hold`/`release` are silent on
/// success).
fn expect_success(out: &Output, args: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr for `ofs {args:?}`: {:?}",
        out.stderr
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

// --- hold / release --------------------------------------------------------
//
// The C `strchr(path, '@')` gate fires BEFORE any pool open (probed, zfs
// 2.4.4: it fires even for a missing pool), so `hold t P/ds` / `release t
// P/ds` read `'<name>' is not a snapshot` (rc 1, no usage) regardless of
// pool state.  With `@`, the pool open names the HEAD (the `@tag` suffix is
// not in the reported name).

#[test]
fn hold_missing_pool_without_at_is_not_a_snapshot() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_hold_noat")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["hold", "t", "ghostpool/data"]),
        &["hold", "t", "ghostpool/data"],
        1,
        "'ghostpool/data' is not a snapshot",
    );
}

#[test]
fn hold_missing_pool_names_the_head() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_hold_head")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["hold", "t", "ghostpool/data@snap"]),
        &["hold", "t", "ghostpool/data@snap"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn release_missing_pool_without_at_is_not_a_snapshot() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_rel_noat")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["release", "t", "ghostpool/data"]),
        &["release", "t", "ghostpool/data"],
        1,
        "'ghostpool/data' is not a snapshot",
    );
}

#[test]
fn release_missing_pool_names_the_head() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_rel_head")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["release", "t", "ghostpool/data@snap"]),
        &["release", "t", "ghostpool/data@snap"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

#[test]
fn recursive_hold_release_missing_pool_follow_the_same_rules() {
    // C `zfs hold -r` / `zfs release -r` share the `zfs_do_hold_rele_impl`
    // front half: the `@` gate, then the pool open (head-named).
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_rec")
        .tempdir()
        .expect("tempdir");
    expect_fail(
        &ofs(dir.path(), &["hold", "-r", "t", "ghostpool/data"]),
        &["hold", "-r", "t", "ghostpool/data"],
        1,
        "'ghostpool/data' is not a snapshot",
    );
    expect_fail(
        &ofs(dir.path(), &["release", "-r", "t", "ghostpool/data@snap"]),
        &["release", "-r", "t", "ghostpool/data@snap"],
        1,
        "cannot open 'ghostpool/data': dataset does not exist",
    );
}

// With a pool present, the missing-dataset split is per-verb: the head
// itself missing reads `cannot open '<head>'`, the head-present / snapshot
// missing reads the verb-specific `cannot hold/release … snapshot '<head>
// @<tag>': dataset does not exist` (C ENOENT; wordings pinned from
// `zfs_hold`/`zfs_release` — the live env cannot create snapshots, so these
// are C-source-pinned, like the S05/S08 holds pins).

#[test]
fn pool_present_missing_dataset_wordings() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_pool_word")
        .tempdir()
        .expect("tempdir");
    // Pool present, head `tank/data` missing.
    {
        Pool::create(dir.path(), "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    }
    // Head missing → `cannot open` (the head named) for `hold`…
    expect_fail(
        &ofs(dir.path(), &["hold", "t", "tank/data@snap"]),
        &["hold", "t", "tank/data@snap"],
        1,
        "cannot open 'tank/data': dataset does not exist",
    );
    // …and for `release`…
    expect_fail(
        &ofs(dir.path(), &["release", "t", "tank/other@snap"]),
        &["release", "t", "tank/other@snap"],
        1,
        "cannot open 'tank/other': dataset does not exist",
    );
    // …or when the pool has no such dataset at all.
    expect_fail(
        &ofs(dir.path(), &["release", "t", "tank/data@snap"]),
        &["release", "t", "tank/data@snap"],
        1,
        "cannot open 'tank/data': dataset does not exist",
    );
    // Now the head exists (no snapshot): the ENOENT wordings name the
    // full snapshot.
    {
        let mut pool = Pool::open(dir.path(), "tank", Txg::MINIMUM).expect("open pool");
        pool.create_dataset("data", Txg::MINIMUM)
            .expect("create data");
    }
    expect_fail(
        &ofs(dir.path(), &["hold", "t", "tank/data@snap"]),
        &["hold", "t", "tank/data@snap"],
        1,
        "cannot hold snapshot 'tank/data@snap': dataset does not exist",
    );
    expect_fail(
        &ofs(dir.path(), &["release", "t", "tank/data@snap"]),
        &["release", "t", "tank/data@snap"],
        1,
        "cannot release hold from snapshot 'tank/data@snap': dataset does not exist",
    );
}

/// The held / not-held tag round-trip (C `EZFS_REFTAG_HOLD` / ESRCH →
/// `EZFS_REFTAG_RELE`, byte-pinned in S05/S08): `hold` → silent, re-`hold`
/// → `tag already exists on this dataset`, `release` → silent, re-`release`
/// → `no such tag on this dataset`.
#[test]
fn hold_release_tag_roundtrip_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_nsp_roundtrip")
        .tempdir()
        .expect("tempdir");
    {
        let mut pool =
            Pool::create(dir.path(), "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
        pool.create_dataset("data", Txg::MINIMUM)
            .expect("create data");
        pool.snapshot("tank/data", "snap", Txg::MINIMUM)
            .expect("snapshot");
    }
    expect_success(
        &ofs(dir.path(), &["hold", "t", "tank/data@snap"]),
        &["hold", "t", "tank/data@snap"],
    );
    expect_fail(
        &ofs(dir.path(), &["hold", "t", "tank/data@snap"]),
        &["hold", "t", "tank/data@snap"],
        1,
        "cannot hold snapshot 'tank/data@snap': tag already exists on this dataset",
    );
    expect_success(
        &ofs(dir.path(), &["release", "t", "tank/data@snap"]),
        &["release", "t", "tank/data@snap"],
    );
    expect_fail(
        &ofs(dir.path(), &["release", "t", "tank/data@snap"]),
        &["release", "t", "tank/data@snap"],
        1,
        "cannot release hold from snapshot 'tank/data@snap': no such tag on this dataset",
    );
}
