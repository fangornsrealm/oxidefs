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
        .create_dataset("data", &oxidefs_server::spa_engine::RealTime)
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
         spapool  used       847360      -\n\
         spapool  available  24318464    -\n\
         spapool  type       filesystem  -\n",
    );
    expect_ok(
        &ofs(dir, &["get", "used,available,type", "spapool/data"]),
        &["get", "used,available,type", "spapool/data"],
        "NAME          PROPERTY   VALUE       SOURCE\n\
         spapool/data  used       0           -\n\
         spapool/data  available  24318464    -\n\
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

    let out = ofs(dir, &["get", "all", "spapool/data"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs get all`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    // `creation` is the wall clock (C `ds_creation_time`; the fixture
    // creates under `RealTime`) — the only non-deterministic row. Extract
    // it from the actual output and byte-compare the rest of the table.
    let creation = stdout
        .lines()
        .find_map(|l| {
            let mut f = l.split_whitespace();
            if f.next() == Some("spapool/data") && f.next() == Some("creation") {
                f.next().map(str::to_string)
            } else {
                None
            }
        })
        .expect("the creation row is present");
    // The D7 oracle golden (C `zfs get -p all` on 2.4.4 Klara): the full
    // 81-row set in the C `ZFS_PROP_*` enum order — the hidden `origin` /
    // `receive_resume_token` and the VOL/SNAP `volsize` / `volblocksize`
    // excluded, the Klara `on` defaults, the quota family literal `0`, and
    // the limit / count family `none` (`UINT64_MAX`).
    let expected = format!(
        "NAME          PROPERTY                VALUE          SOURCE\n\
         spapool/data  type                    filesystem     -\n\
         spapool/data  creation                {creation:<13}  -\n\
         spapool/data  used                    0              -\n\
         spapool/data  available               24318464       -\n\
         spapool/data  referenced              0              -\n\
         spapool/data  compressratio           1.00           -\n\
         spapool/data  mounted                 yes            -\n\
         spapool/data  quota                   0              default\n\
         spapool/data  reservation             0              default\n\
         spapool/data  recordsize              131072         default\n\
         spapool/data  mountpoint              /spapool/data  default\n\
         spapool/data  sharenfs                off            default\n\
         spapool/data  checksum                on             default\n\
         spapool/data  compression             on             default\n\
         spapool/data  atime                   on             default\n\
         spapool/data  devices                 on             default\n\
         spapool/data  exec                    on             default\n\
         spapool/data  setuid                  on             default\n\
         spapool/data  readonly                off            default\n\
         spapool/data  zoned                   off            default\n\
         spapool/data  snapdir                 hidden         default\n\
         spapool/data  aclmode                 discard        default\n\
         spapool/data  aclinherit              restricted     default\n\
         spapool/data  createtxg               2              -\n\
         spapool/data  canmount                on             default\n\
         spapool/data  xattr                   sa             default\n\
         spapool/data  copies                  1              default\n\
         spapool/data  version                 5              -\n\
         spapool/data  utf8only                off            -\n\
         spapool/data  normalization           none           -\n\
         spapool/data  casesensitivity         sensitive      -\n\
         spapool/data  vscan                   off            default\n\
         spapool/data  nbmand                  off            default\n\
         spapool/data  sharesmb                off            default\n\
         spapool/data  refquota                0              default\n\
         spapool/data  refreservation          0              default\n\
         spapool/data  guid                    4              -\n\
         spapool/data  primarycache            all            default\n\
         spapool/data  secondarycache          all            default\n\
         spapool/data  usedbysnapshots         0              -\n\
         spapool/data  usedbydataset           0              -\n\
         spapool/data  usedbychildren          0              -\n\
         spapool/data  usedbyrefreservation    0              -\n\
         spapool/data  logbias                 latency        default\n\
         spapool/data  objsetid                138            -\n\
         spapool/data  dedup                   off            default\n\
         spapool/data  mlslabel                none           default\n\
         spapool/data  sync                    standard       default\n\
         spapool/data  dnodesize               legacy         default\n\
         spapool/data  refcompressratio        1.00           -\n\
         spapool/data  written                 0              -\n\
         spapool/data  logicalused             0              -\n\
         spapool/data  logicalreferenced       0              -\n\
         spapool/data  volmode                 default        default\n\
         spapool/data  filesystem_limit        none           default\n\
         spapool/data  snapshot_limit          none           default\n\
         spapool/data  filesystem_count        none           default\n\
         spapool/data  snapshot_count          none           default\n\
         spapool/data  snapdev                 hidden         default\n\
         spapool/data  acltype                 off            default\n\
         spapool/data  context                 none           default\n\
         spapool/data  fscontext               none           default\n\
         spapool/data  defcontext              none           default\n\
         spapool/data  rootcontext             none           default\n\
         spapool/data  relatime                on             default\n\
         spapool/data  redundant_metadata      all            default\n\
         spapool/data  overlay                 on             default\n\
         spapool/data  encryption              off            default\n\
         spapool/data  keylocation             none           default\n\
         spapool/data  keyformat               none           default\n\
         spapool/data  pbkdf2iters             0              default\n\
         spapool/data  special_small_blocks    0              default\n\
         spapool/data  prefetch                all            default\n\
         spapool/data  direct                  standard       default\n\
         spapool/data  longname                off            default\n\
         spapool/data  defaultuserquota        0              -\n\
         spapool/data  defaultgroupquota       0              -\n\
         spapool/data  defaultprojectquota     0              -\n\
         spapool/data  defaultuserobjquota     0              -\n\
         spapool/data  defaultgroupobjquota    0              -\n\
         spapool/data  defaultprojectobjquota  0              -\n"
    );
    assert_eq!(stdout, expected, "stdout for `ofs get all spapool/data`");
}
