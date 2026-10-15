//! P1.3 — `ofs inherit` end-to-end: clear a dataset's local property (or,
//! with `-S`, revert it to the received value), byte-pinned against C
//! `zfs inherit` (OpenZFS 2.4.4, `zfs_do_inherit`).
//!
//! The fixture (one per test, engine mode via `OFS_ROOT`):
//!
//! ```text
//! tank                 (pool head, filesystem)
//! tank/data            (compression=lz4 local)
//! tank/child           (all defaults)
//! tank/disk            (volume)
//! tank/data/deep       (child of tank/data)
//! tank@snap1  tank/child@snap1  tank/data@snap1
//! ```
//!
//! The rc-2 usage cases print a lead line + the C `zfs inherit` usage text
//! (byte-pinned in `../src/inherit_usage.txt`) on stderr; the rc-1 gate and
//! per-dataset cases print a single C-parity line.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::{DslPropValue, Pool};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB
/// The C `zfs inherit` usage text (byte-pinned; the rc-2 cases print a lead
/// line + this on stderr).
const USAGE: &str = include_str!("../src/inherit_usage.txt");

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

/// Build the inherit fixture (mirrors `get_full.rs`; `tank/data` carries a
/// local `compression=lz4` to revert).
fn make_fixture(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create tank/data");
    pool.create_dataset("child", Txg::MINIMUM)
        .expect("create tank/child");
    pool.create_volume("disk", 1 << 20, 4096, Txg::MINIMUM)
        .expect("create tank/disk");
    pool.set_property(
        "tank/data",
        "compression",
        DslPropValue::Str("lz4".into()),
        Txg::MINIMUM,
    )
    .expect("set compression");
    pool.snapshot("tank", "snap1", Txg::MINIMUM)
        .expect("snapshot tank");
    pool.snapshot("tank/child", "snap1", Txg::MINIMUM)
        .expect("snapshot tank/child");
    pool.snapshot("tank/data", "snap1", Txg::MINIMUM)
        .expect("snapshot tank/data");
    pool.create_dataset("data/deep", Txg::MINIMUM)
        .expect("create tank/data/deep");
}

/// A lead line + the C usage text on stderr (the rc-2 usage-error surface).
fn expect_usage(dir: &Path, args: &[&str], lead: &str) {
    let out = ofs(dir, args);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected rc 2 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{lead}\n{USAGE}"),
        "stderr for `ofs {args:?}`",
    );
}

/// rc `code`, empty stdout, and the exact single-line C-parity stderr.
fn expect_err(dir: &Path, args: &[&str], code: i32, stderr_line: &str) {
    let out = ofs(dir, args);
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
        format!("{stderr_line}\n"),
        "stderr for `ofs {args:?}`",
    );
}

/// rc 0 and empty stdout + stderr (C `zfs inherit` is silent on success).
fn expect_ok(dir: &Path, args: &[&str]) {
    let out = ofs(dir, args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "expected silence for `ofs {args:?}`: stdout {:?}, stderr {:?}",
        out.stdout,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `set prop=value` (C `zfs set`, silent on success).
fn set(dir: &Path, prop_value: &str, ds: &str) {
    let out = ofs(dir, &["set", prop_value, ds]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "set {prop_value} {ds}: stderr {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The dataset's <prop> value (C `zfs get -H -o value`).
fn get_value(dir: &Path, prop: &str, ds: &str) -> String {
    let out = ofs(dir, &["get", "-H", "-o", "value", prop, ds]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "get {prop} {ds}: stderr {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

/// The dataset's <prop> source (C `zfs get -H -o source`).
fn get_source(dir: &Path, prop: &str, ds: &str) -> String {
    let out = ofs(dir, &["get", "-H", "-o", "source", prop, ds]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "get {prop} {ds}: stderr {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

// ── Usage + argument gates (all fire before any dataset open) ─────────────

#[test]
fn usage_and_argument_gates() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    expect_usage(dir, &["inherit"], "missing property argument");
    expect_usage(dir, &["inherit", "compression"], "missing dataset argument");
    expect_usage(
        dir,
        &["inherit", "-x", "compression", "tank"],
        "invalid option 'x'",
    );
    // A long option reports its second '-' (C `getopt` over `rS`).
    expect_usage(
        dir,
        &["inherit", "--foo", "compression", "tank"],
        "invalid option '-'",
    );
}

#[test]
fn global_property_gates() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    // `type` is C-readonly (fires before any dataset open).
    expect_err(
        dir,
        &["inherit", "type", "tank"],
        1,
        "type property is read-only",
    );
    // `quota` is non-inheritable — C adds the two-line hint (quota family).
    let out = ofs(dir, &["inherit", "quota", "tank"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "'quota' property cannot be inherited\n\
         use 'zfs set quota=none' to clear\n\
         use 'zfs inherit -S quota' to revert to received value\n"
    );
    // `volsize` is non-inheritable (C `PROP_DEFAULT`); with `-S` it is the
    // "cannot be reverted" gate.
    expect_err(
        dir,
        &["inherit", "volsize", "tank"],
        1,
        "'volsize' property cannot be inherited",
    );
    expect_err(
        dir,
        &["inherit", "-S", "volsize", "tank"],
        1,
        "'volsize' property cannot be reverted to a received value",
    );
    // `version` is C-known (non-inheritable) but absent from the MVP registry.
    expect_err(
        dir,
        &["inherit", "version", "tank"],
        1,
        "'version' property cannot be inherited",
    );
    expect_err(
        dir,
        &["inherit", "-S", "version", "tank"],
        1,
        "'version' property cannot be reverted to a received value",
    );
    // MVP-only `reserved` → C `invalid property` + usage, rc 2.
    expect_usage(
        dir,
        &["inherit", "reserved", "tank"],
        "invalid property 'reserved'",
    );
    // An unknown non-colon property → C `invalid property` + usage, rc 2.
    expect_usage(
        dir,
        &["inherit", "notaprop", "tank"],
        "invalid property 'notaprop'",
    );
}

// ── Per-dataset (non-recursive) ───────────────────────────────────────────

#[test]
fn revert_local_value() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // tank/data is local=lz4; its child inherited it.
    assert_eq!(get_value(dir, "compression", "tank/data"), "lz4");
    assert_eq!(get_source(dir, "compression", "tank/data"), "local");
    assert_eq!(get_value(dir, "compression", "tank/data/deep"), "lz4");

    // `inherit compression` clears the local value → it reverts to the default.
    expect_ok(dir, &["inherit", "compression", "tank/data"]);
    assert_eq!(get_value(dir, "compression", "tank/data"), "off");
    assert_eq!(get_source(dir, "compression", "tank/data"), "default");
    // The child (which had inherited lz4) now resolves to the default too.
    assert_eq!(get_value(dir, "compression", "tank/data/deep"), "off");
    assert_eq!(get_source(dir, "compression", "tank/data/deep"), "default");
}

#[test]
fn type_invalid_volume() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // `recordsize` is filesystem-only; tank/disk is a volume → the C type gate.
    expect_err(
        dir,
        &["inherit", "recordsize", "tank/disk"],
        1,
        "cannot inherit recordsize for 'tank/disk': property doesn't apply to datasets of this type",
    );
}

#[test]
fn type_invalid_snapshot() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // `compression` is filesystem|volume; a snapshot is type-invalid → the C
    // type gate (a single colon-joined line, rc 1).
    expect_err(
        dir,
        &["inherit", "compression", "tank/data@snap1"],
        1,
        "cannot inherit compression for 'tank/data@snap1': property doesn't apply to datasets of this type",
    );
}

#[test]
fn missing_dataset_still_runs_others() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // A missing dataset → `cannot open` (rc 1); the valid one still runs (it
    // is cleared before the missing one is reached).
    let out = ofs(dir, &["inherit", "compression", "tank/data", "tank/nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "cannot open 'tank/nope': dataset does not exist\n"
    );
    assert_eq!(get_value(dir, "compression", "tank/data"), "off");
    assert_eq!(get_source(dir, "compression", "tank/data"), "default");
}

// ── Recursive (`-r`) ──────────────────────────────────────────────────────

#[test]
fn recursive_reverts_subtree() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // Make both levels local (the fixture sets tank/data; set the child too).
    set(dir, "compression=lz4", "tank/data/deep");

    // Recursively clear `compression` across tank/data + tank/data/deep.
    expect_ok(dir, &["inherit", "-r", "compression", "tank/data"]);
    assert_eq!(get_value(dir, "compression", "tank/data"), "off");
    assert_eq!(get_source(dir, "compression", "tank/data"), "default");
    assert_eq!(get_value(dir, "compression", "tank/data/deep"), "off");
    assert_eq!(get_source(dir, "compression", "tank/data/deep"), "default");
}

#[test]
fn recursive_type_skip_and_special_heads() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // A volume head with a filesystem-only property: the recursive walk
    // silently skips the type-invalid node (C `inherit_recurse_cb`), rc 0.
    expect_ok(dir, &["inherit", "-r", "recordsize", "tank/disk"]);
    // A snapshot head: the walk visits only the (type-invalid) snapshot →
    // silent skip, rc 0.
    expect_ok(dir, &["inherit", "-r", "compression", "tank/data@snap1"]);
    // A missing head → `cannot open` (rc 1).
    expect_err(
        dir,
        &["inherit", "-r", "compression", "tank/nope"],
        1,
        "cannot open 'tank/nope': dataset does not exist",
    );
}

#[test]
fn recursive_mixed_subtree_skips_volume() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_inh")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);
    // A local recordsize on the fs; the volume sibling is type-invalid.
    set(dir, "recordsize=4K", "tank/data");
    assert_eq!(get_value(dir, "recordsize", "tank/data"), "4096");

    // Recursively clear `recordsize` from the pool head: the filesystems
    // (tank, tank/child, tank/data, tank/data/deep) are cleared; the volume
    // (tank/disk) is silently skipped.
    expect_ok(dir, &["inherit", "-r", "recordsize", "tank"]);
    // tank/data reverted to the default recordsize (128K = 131072).
    assert_eq!(get_value(dir, "recordsize", "tank/data"), "131072");
    assert_eq!(get_source(dir, "recordsize", "tank/data"), "default");
}
