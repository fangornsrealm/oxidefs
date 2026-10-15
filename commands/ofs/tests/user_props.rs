//! D06 — user properties (`com.x:y` colon-delimited names) for `ofs set` /
//! `ofs get` / `ofs inherit`, byte-pinned against C `zfs` (OpenZFS 2.4.4).
//!
//! A valid user property requires a `:` (C `zfs_prop_user`: every char is
//! `zprop_valid_char` = `a-z0-9-_.:` **and** at least one `:`). The probes
//! pin the C surface this mirrors:
//!
//! - `zfs set com.sun:test=hello ds` → rc 0 silent; `zfs get` shows the
//!   value with source `local`;
//! - `zfs get` on an *unset* user property → value `-`, source `-`;
//! - a no-colon / bad-char name → `set` rc 255 `invalid property`, `get`
//!   rc 2 `bad property list`, `inherit` rc 2 `invalid property` + usage;
//! - a name ≥ `ZAP_MAXNAMELEN` (256) that is otherwise valid → `set` rc 255
//!   `property name '…' is too long`;
//! - a user property is **not** type-gated (it works on a volume);
//! - `zfs get all` **includes** the chain-visible user properties, appended
//!   after the registry rows (C-probed);
//! - a user property set on the pool root reads `inherited from <pool>`
//!   for a child — on a filesystem, a volume, and the head's snapshot
//!   (C-probed);
//! - `zfs inherit com.sun:test ds` → rc 0 (clears a set value, a no-op
//!   otherwise).
//!
//! (C also supports `zfs set <prop>=<val> ds1 ds2`; the oxide `set` command
//! takes a single dataset — a pre-existing `set`-wide divergence, so each
//! dataset is set individually here.)

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB
/// The C `zfs inherit` usage text (byte-pinned; the rc-2 inherit case prints
/// a lead line + this on stderr).
const INHERIT_USAGE: &str = include_str!("../src/inherit_usage.txt");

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

/// The fixture: `tank` (head), `tank/data` (filesystem), `tank/disk` (volume).
fn make_fixture(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create tank/data");
    pool.create_volume("disk", 1 << 20, 4096, Txg::MINIMUM)
        .expect("create tank/disk (volume)");
}

/// rc 0, empty stdout + stderr (C `zfs set` is silent on success).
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

/// rc `code`, empty stdout, exact single-line C-parity stderr.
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
        "expected no stdout: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{stderr_line}\n"),
        "stderr for `ofs {args:?}`",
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

#[test]
fn set_get_roundtrip() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `zfs set com.sun:test=hello ds`: silent on success.
    expect_ok(dir, &["set", "com.sun:test=hello", "tank/data"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data"), "hello");
    assert_eq!(get_source(dir, "com.sun:test", "tank/data"), "local");

    // An empty value is stored (C `zfs set com.sun:test= ds` → rc 0).
    expect_ok(dir, &["set", "com.sun:test=", "tank/data"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data"), "");
    assert_eq!(get_source(dir, "com.sun:test", "tank/data"), "local");
}

#[test]
fn get_unset_is_dash_row() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // An unset user property is C's `-`/`-` row (value `-`, source `-`).
    assert_eq!(get_value(dir, "com.sun:unset", "tank/data"), "-");
    assert_eq!(get_source(dir, "com.sun:unset", "tank/data"), "-");
    // And on the pool head.
    assert_eq!(get_value(dir, "com.sun:unset", "tank"), "-");
}

#[test]
fn set_invalid_name_wording() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // No colon (the D06 prose `com.sun.test`) → C `invalid property` rc 255.
    expect_err(
        dir,
        &["set", "com.sun.test=x", "tank/data"],
        255,
        "cannot set property for 'tank/data': invalid property 'com.sun.test'",
    );
    // Uppercase (C `zprop_valid_char` rejects it) → `invalid property` rc 255.
    expect_err(
        dir,
        &["set", "com.sun:Test=x", "tank/data"],
        255,
        "cannot set property for 'tank/data': invalid property 'com.sun:Test'",
    );
    // A slash (not in `zprop_valid_char`) → `invalid property` rc 255.
    expect_err(
        dir,
        &["set", "com/sun:test=x", "tank/data"],
        255,
        "cannot set property for 'tank/data': invalid property 'com/sun:test'",
    );
}

#[test]
fn set_too_long_name_wording() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // 256 chars, otherwise a valid user property → C `too long` rc 255.
    let name = format!("a{}:x", "b".repeat(253));
    assert_eq!(name.len(), 256);
    let prop_value = format!("{name}=hello");
    let args = vec!["set", prop_value.as_str(), "tank/data"];
    let out = ofs(dir, &args);
    assert_eq!(
        out.status.code(),
        Some(255),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("cannot set property for 'tank/data': property name '{name}' is too long\n")
    );
    // 255 chars (the boundary just under) is accepted (rc 0).
    let name_ok = format!("a{}:x", "b".repeat(252));
    assert_eq!(name_ok.len(), 255);
    let prop_value_ok = format!("{name_ok}=hello");
    let args_ok = vec!["set", prop_value_ok.as_str(), "tank/data"];
    expect_ok(dir, &args_ok);
}

#[test]
fn get_invalid_name_wording() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `zfs get <no-colon> ds` → C `bad property list` rc 2 (oxide prints the
    // lead line only — a documented deviation from C's usage dump).
    let out = ofs(dir, &["get", "com.sun.test", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "bad property list: invalid property 'com.sun.test'\n"
    );
}

#[test]
fn inherit_user_prop() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // A valid user property is a per-dataset clear (rc 0, silent): unset →
    // no-op; set → the local value is dropped and `get` reverts to `-`.
    expect_ok(dir, &["inherit", "com.sun:test", "tank/data"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data"), "-");
    assert_eq!(get_source(dir, "com.sun:test", "tank/data"), "-");

    expect_ok(dir, &["set", "com.sun:test=hello", "tank/data"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data"), "hello");
    expect_ok(dir, &["inherit", "com.sun:test", "tank/data"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data"), "-");

    // User properties are not type-gated: rc 0 on a volume too.
    expect_ok(dir, &["set", "com.sun:vol=on", "tank/disk"]);
    assert_eq!(get_value(dir, "com.sun:vol", "tank/disk"), "on");
    expect_ok(dir, &["inherit", "com.sun:vol", "tank/disk"]);
    assert_eq!(get_value(dir, "com.sun:vol", "tank/disk"), "-");
}

#[test]
fn inherit_invalid_name_wording() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // A no-colon name → C `invalid property` + inherit usage, rc 2.
    let out = ofs(dir, &["inherit", "com.sun.test", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("invalid property 'com.sun.test'\n{INHERIT_USAGE}")
    );
}

#[test]
fn get_all_includes_user_prop() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C-probed: `zfs get all` **includes** the chain-visible user
    // properties, appended after the registry rows (value + source
    // `local` here).
    expect_ok(dir, &["set", "com.sun:test=hello", "tank/data"]);
    let out = ofs(dir, &["get", "all", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<_> = text.lines().collect();
    let row = lines
        .iter()
        .find(|l| l.split_whitespace().any(|c| c == "com.sun:test"))
        .expect("get all lists the user property");
    assert!(row.contains("hello"), "row: {row:?}");
    assert!(row.contains("local"), "row: {row:?}");
    // The user property row is appended after the registry rows (C-probed
    // — the single user prop is the last line).
    let last = lines.last().expect("rows");
    assert!(last.contains("com.sun:test"), "last row: {last:?}");
}

#[test]
fn get_inherited_user_prop() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C-probed: a user property set on the pool root reads
    // `inherited from <pool>` for a child (C walks the `spa` level) — not
    // type-gated (the volume leg too).
    expect_ok(dir, &["set", "com.sun:chain=42", "tank"]);
    assert_eq!(get_value(dir, "com.sun:chain", "tank/data"), "42");
    assert_eq!(
        get_source(dir, "com.sun:chain", "tank/data"),
        "inherited from tank"
    );
    assert_eq!(get_value(dir, "com.sun:chain", "tank/disk"), "42");
    assert_eq!(
        get_source(dir, "com.sun:chain", "tank/disk"),
        "inherited from tank"
    );

    // `inherit` on the pool root clears it; the children revert to `-`/`-`.
    expect_ok(dir, &["inherit", "com.sun:chain", "tank"]);
    assert_eq!(get_value(dir, "com.sun:chain", "tank/data"), "-");
    assert_eq!(get_source(dir, "com.sun:chain", "tank/data"), "-");
}

#[test]
fn get_inherited_user_prop_via_snapshot() {
    let dir = tempfile::Builder::new().prefix("ofs_up").tempdir().unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C-probed: a head's snapshot reads the head's user property
    // `inherited from <head>`.
    expect_ok(dir, &["set", "com.sun:test=hello", "tank/data"]);
    expect_ok(dir, &["snapshot", "tank/data@mysnap"]);
    assert_eq!(get_value(dir, "com.sun:test", "tank/data@mysnap"), "hello");
    assert_eq!(
        get_source(dir, "com.sun:test", "tank/data@mysnap"),
        "inherited from tank/data"
    );
}
