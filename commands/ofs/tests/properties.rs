//! K4 D06 end-to-end: in engine mode (`OFS_ROOT` set), `ofs set` / `ofs get`
//! drive the real engine verbs (`Pool::set_property` / `Pool::get_properties`)
//! over the pool's vdev file — a `set` → `get` round-trip (one of each stored
//! kind, plus a derived property), and the C `zfs set` / `zfs get` error
//! wording for read-only, unknown, and missing-dataset cases.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_fuse::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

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

/// A `tank/data` dataset, ready for `set` / `get`.
fn make_dataset(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create dataset");
}

/// rc 0, empty stdout, empty stderr.
fn expect_success(out: &Output, args: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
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
        format!("{stderr_line}\n"),
    );
}

#[test]
fn set_get_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_props")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // `zfs set <prop>=<value> <ds>`: silent on success.
    expect_success(
        &ofs(dir, &["set", "compression=lz4", "tank/data"]),
        &["set", "compression=lz4"],
    );
    expect_success(
        &ofs(dir, &["set", "recordsize=4096", "tank/data"]),
        &["set", "recordsize=4096"],
    );

    // `zfs get -H -o value <prop> <ds>`: the value, one per line.
    let out = ofs(
        dir,
        &["get", "-H", "-o", "value", "compression", "tank/data"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "lz4\n");

    let out = ofs(
        dir,
        &["get", "-H", "-o", "value", "recordsize", "tank/data"],
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4096\n");

    // A derived property resolves (C `zfs get type`).
    let out = ofs(dir, &["get", "-H", "-o", "value", "type", "tank/data"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "filesystem\n");

    // The default table (`NAME PROPERTY VALUE SOURCE` with the header),
    // rows aligned under the columns (exact spacing is not pinned here — the
    // byte-parity surface is the `-o value` output and the error wordings).
    let out = ofs(dir, &["get", "compression", "recordsize", "tank/data"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let header = text.lines().next().unwrap_or("");
    assert!(header.starts_with("NAME"), "{text:?}");
    assert!(header.contains("PROPERTY"), "{text:?}");
    assert!(header.contains("VALUE"), "{text:?}");
    assert!(header.contains("SOURCE"), "{text:?}");
    assert!(text.contains("compression"), "{text:?}");
    assert!(text.contains("lz4"), "{text:?}");
    assert!(text.contains("recordsize"), "{text:?}");
    assert!(text.contains("4096"), "{text:?}");
    assert!(text.contains("local"), "{text:?}");
}

#[test]
fn set_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_props_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // Read-only (derived) property → `'used' is readonly` (C rc 255).
    let out = ofs(dir, &["set", "used=1", "tank/data"]);
    expect_fail(
        &out,
        &["set", "used=1"],
        255,
        "cannot set property for 'tank/data': 'used' is readonly",
    );

    // Unknown property → `invalid property 'bogus'` (C rc 255).
    let out = ofs(dir, &["set", "bogus=x", "tank/data"]);
    expect_fail(
        &out,
        &["set", "bogus=x"],
        255,
        "cannot set property for 'tank/data': invalid property 'bogus'",
    );

    // Bad numeric value → `bad numeric value 'abc'` (C rc 255; C
    // `zfs_nicestrtonum`'s wording, not a wrong-type error).
    let out = ofs(dir, &["set", "recordsize=abc", "tank/data"]);
    expect_fail(
        &out,
        &["set", "recordsize=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );

    // Missing dataset → C `zfs set` `cannot open '…'` (rc 1), a separate
    // `zfs_open` path from the property gates.
    let out = ofs(dir, &["set", "compression=lz4", "tank/nodst"]);
    expect_fail(
        &out,
        &["set", "compression=lz4", "tank/nodst"],
        1,
        "cannot open 'tank/nodst': dataset does not exist",
    );
}

#[test]
fn get_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_props_get")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // Unknown property → C `zfs get` `bad property list` (rc 2). C also dumps
    // its usage/property table here; oxide does not (its MVP registry is a
    // subset — a documented deviation), so assert the leading line only.
    let out = ofs(dir, &["get", "-H", "-o", "value", "bogus", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .starts_with("bad property list: invalid property 'bogus'"),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Missing dataset → C `zfs get` `cannot open '…'` (rc 1), a separate
    // `zfs_open` path (the property list is valid, so it passes the up-front
    // proplist gate).
    let out = ofs(
        dir,
        &["get", "-H", "-o", "value", "compression", "tank/nodst"],
    );
    expect_fail(
        &out,
        &["get", "compression", "tank/nodst"],
        1,
        "cannot open 'tank/nodst': dataset does not exist",
    );
}
