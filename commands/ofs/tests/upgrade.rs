//! K4 D09 end-to-end: in engine mode (`OFS_ROOT` set), `ofs upgrade` drives
//! the `zfs upgrade` (filesystem / ZPL version) command — the `-v` version
//! table, the `<ds>` / `-a` / `-r` / `-V <version>` upgrade forms, the
//! no-arg all-at-current report, and the C `zfs upgrade` rc + stream +
//! wording quirks (the rc-2 usage failures, the rc-1 `cannot open` /
//! downgrade failures).
//!
//! In the MVP the on-disk format is fixed and `version` is a ZPL/objset
//! property the engine does not lower, so every dataset is at the current
//! version (5): an existing target reports `already at this version`, a
//! `-V <1..4>` target reports the C downgrade error, and a missing dataset
//! reports the open failure. Wordings + the usage / version texts are
//! byte-pinned from live OpenZFS 2.4.4.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

// The byte-pinned C texts (the `upgrade.rs` `die_usage` / `-v` paths print
// them; the trailing newline is part of each file).
const UPG_VERSIONS: &str = include_str!("../src/upgrade_versions.txt");
const UPG_USAGE: &str = include_str!("../src/upgrade_usage.txt");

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

/// Exact rc + stdout + stderr (both byte-for-byte; empty strings for the
/// silent / no-output cases).
fn expect_out(out: &Output, args: &[&str], rc: i32, stdout: &str, stderr: &str) {
    assert_eq!(
        out.status.code(),
        Some(rc),
        "expected rc {rc} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        stdout,
        "stdout for `ofs {args:?}`"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        stderr,
        "stderr for `ofs {args:?}`"
    );
}

/// `tank` + `tank/d09` (a leaf child → the `-r` count is deterministic).
fn make_pool(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("d09", Txg::MINIMUM)
        .expect("create d09");
}

/// The upgrade summary lines (C `zfs_do_upgrade` — the `upgraded` line is
/// always printed, the `already at this version` line only when non-zero).
const UPG1: &str = "0 filesystems upgraded\n1 filesystems already at this version\n";
const UPG2: &str = "0 filesystems upgraded\n2 filesystems already at this version\n";
const NOARG: &str = "This system is currently running ZFS filesystem version 5.\n\n\
                      All filesystems are formatted with the current version.\n";

#[test]
fn upgrade_success_paths() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_upgrade_ok")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The pool root (the gate): one filesystem, already at the current
    // version → silent-style success.
    expect_out(
        &ofs(dir, &["upgrade", "tank"]),
        &["upgrade", "tank"],
        0,
        UPG1,
        "",
    );

    // Two named filesystems (root + the leaf child).
    expect_out(
        &ofs(dir, &["upgrade", "tank", "tank/d09"]),
        &["upgrade", "tank", "tank/d09"],
        0,
        UPG2,
        "",
    );

    // Recursive on a leaf (no children) → still one filesystem.
    expect_out(
        &ofs(dir, &["upgrade", "-r", "tank/d09"]),
        &["-r", "tank/d09"],
        0,
        UPG1,
        "",
    );

    // The explicit current version (5 / `current`) → already at this version.
    expect_out(
        &ofs(dir, &["upgrade", "-V", "5", "tank/d09"]),
        &["-V", "5", "tank/d09"],
        0,
        UPG1,
        "",
    );
    expect_out(
        &ofs(dir, &["upgrade", "-V", "current", "tank/d09"]),
        &["-V", "current", "tank/d09"],
        0,
        UPG1,
        "",
    );
}

#[test]
fn upgrade_version_table_and_noarg() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_upgrade_v")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The `-v` version table (static, stdout, rc 0).
    expect_out(
        &ofs(dir, &["upgrade", "-v"]),
        &["upgrade", "-v"],
        0,
        UPG_VERSIONS,
        "",
    );

    // The no-arg report (all at the current version).
    expect_out(&ofs(dir, &["upgrade"]), &["upgrade"], 0, NOARG, "");
}

#[test]
fn upgrade_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_upgrade_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The downgrade refusal (rc 1, stdout).
    expect_out(
        &ofs(dir, &["upgrade", "-V", "3", "tank/d09"]),
        &["-V", "3", "tank/d09"],
        1,
        "tank/d09: can not be downgraded; it is already at version 5\n\
         0 filesystems upgraded\n",
        "",
    );

    // The missing dataset (rc 1, the open failure on stderr).
    expect_out(
        &ofs(dir, &["upgrade", "tank/d09/nope"]),
        &["upgrade", "tank/d09/nope"],
        1,
        "0 filesystems upgraded\n",
        "cannot open 'tank/d09/nope': dataset does not exist\n",
    );

    // Usage failures (rc 2, the usage text on stderr, empty stdout).
    let u = UPG_USAGE;
    expect_out(
        &ofs(dir, &["upgrade", "-v", "tank"]),
        &["-v", "tank"],
        2,
        "",
        u,
    );
    expect_out(
        &ofs(dir, &["upgrade", "-a", "tank"]),
        &["-a", "tank"],
        2,
        "",
        u,
    );
    expect_out(&ofs(dir, &["upgrade", "-r"]), &["upgrade", "-r"], 2, "", u);
    expect_out(&ofs(dir, &["upgrade", "-V", "5"]), &["-V", "5"], 2, "", u);

    // The invalid-option / invalid-version paths (rc 2, lead line + usage).
    expect_out(
        &ofs(dir, &["upgrade", "-x", "tank"]),
        &["-x", "tank"],
        2,
        "",
        &format!("invalid option 'x'\n{u}"),
    );
    expect_out(
        &ofs(dir, &["upgrade", "--help"]),
        &["upgrade", "--help"],
        2,
        "",
        &format!("invalid option '-'\n{u}"),
    );
    expect_out(
        &ofs(dir, &["upgrade", "-V"]),
        &["upgrade", "-V"],
        2,
        "",
        &format!("invalid option 'V'\n{u}"),
    );
    expect_out(
        &ofs(dir, &["upgrade", "-V", "99", "tank"]),
        &["-V", "99", "tank"],
        2,
        "",
        &format!("invalid version 99\n{u}"),
    );
}
