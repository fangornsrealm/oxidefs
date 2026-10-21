//! D5 `zfs get` parity: `ofs get` on C-compatible SPA pools (the O3
//! open-gap — these pools previously failed with
//! `cannot open '<ds>': dataset does not exist` while `ofs list` worked).
//!
//! The fixture is a 64 MiB SPA pool built in-process (SPA pools cannot be
//! created from the shell without an explicit vdev path) plus one child:
//!
//! ```text
//! spapool        (pool head, all defaults)
//! spapool/data   (all defaults)
//! ```
//!
//! `mountpoint` renders the C `dsl_get_mountpoint` expansion
//! (`/<pool>[/<rel>]` for `default` source); `used` / `available` are the
//! deterministic space accounting for this exact fixture. Both are part of
//! the pinned output, byte-pinned against the engine-mode `get_full.rs`
//! table format (two-space separated, non-last columns left-justified).

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_server::spa_engine::SpaPool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const DEV_SIZE: u64 = 64 << 20; // 64 MiB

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

/// Build the SPA fixture (order matters: it is the pinned accounting state).
fn make_fixture(dir: &Path) {
    let dev = dir.join("spapool.vdev");
    fs::File::create(&dev)
        .expect("create vdev")
        .set_len(DEV_SIZE)
        .expect("size vdev");
    SpaPool::create(dir, "spapool", &[dev]).expect("create spa pool");
    let mut pool = SpaPool::open(dir, "spapool").expect("open spa pool");
    pool.spa
        .create_dataset("data")
        .expect("create spapool/data");
    pool.sync().expect("sync");
}

/// rc 0, empty stderr, stdout exactly `expected`.
fn expect_ok(out: &Output, args: &[&str], expected: &str) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr for `ofs {args:?}`: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected,
        "stdout for `ofs {args:?}`",
    );
}

#[test]
fn get_mountpoint_default() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_spaget")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // Default source expands to `/<pool>` (C `dsl_get_mountpoint`).
    expect_ok(
        &ofs(dir, &["get", "mountpoint", "spapool"]),
        &["get", "mountpoint", "spapool"],
        "NAME     PROPERTY    VALUE     SOURCE\n\
         spapool  mountpoint  /spapool  default\n",
    );
    // Children expand to `/<pool>/<rel>`.
    expect_ok(
        &ofs(dir, &["get", "mountpoint", "spapool/data"]),
        &["get", "mountpoint", "spapool/data"],
        "NAME          PROPERTY    VALUE          SOURCE\n\
         spapool/data  mountpoint  /spapool/data  default\n",
    );
}

#[test]
fn get_derived_space() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_spaget")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    expect_ok(
        &ofs(dir, &["get", "used,available,type", "spapool"]),
        &["get", "used,available,type", "spapool"],
        "NAME     PROPERTY   VALUE       SOURCE\n\
         spapool  used       2514432     -\n\
         spapool  available  22651392    -\n\
         spapool  type       filesystem  -\n",
    );
    expect_ok(
        &ofs(dir, &["get", "used,available,type", "spapool/data"]),
        &["get", "used,available,type", "spapool/data"],
        "NAME          PROPERTY   VALUE       SOURCE\n\
         spapool/data  used       0           -\n\
         spapool/data  available  22651392    -\n\
         spapool/data  type       filesystem  -\n",
    );
}

#[test]
fn get_all_registry() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_spaget")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // The MVP 23-row registry (the 81-row Klaras set is D7, out of scope).
    expect_ok(
        &ofs(dir, &["get", "all", "spapool/data"]),
        &["get", "all", "spapool/data"],
        "NAME          PROPERTY              VALUE          SOURCE\n\
         spapool/data  type                  filesystem     -\n\
         spapool/data  creation              0              -\n\
         spapool/data  createtxg             2              -\n\
         spapool/data  origin                               -\n\
         spapool/data  used                  0              -\n\
         spapool/data  refer                 0              -\n\
         spapool/data  available             22651392       -\n\
         spapool/data  usedsnap              0              -\n\
         spapool/data  usedrefreserv         0              -\n\
         spapool/data  usedchild             0              -\n\
         spapool/data  receive_resume_token  -              -\n\
         spapool/data  mountpoint            /spapool/data  default\n\
         spapool/data  recordsize            131072         default\n\
         spapool/data  compression           off            default\n\
         spapool/data  checksum              fletcher4      default\n\
         spapool/data  dnodesize             legacy         default\n\
         spapool/data  quota                 0              default\n\
         spapool/data  reservation           none           default\n\
         spapool/data  refquota              none           default\n\
         spapool/data  refreservation        none           default\n\
         spapool/data  reserved              0              default\n\
         spapool/data  volsize               0              default\n\
         spapool/data  volblocksize          0              default\n",
    );
}
