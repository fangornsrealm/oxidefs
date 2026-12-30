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
//! (`/<pool>[/<rel>]` for `default` source). `used` / `available` / `guid`
//! sit in the same volatile class C does (the random salt/guid entropy
//! changes the LZ4 stored size of metadata blocks, shifting the pool
//! accounting by a small amount per run): they are extracted from the
//! actual output, sanity-bounded, and the table is re-rendered at them —
//! every other byte pinned against the engine-mode `get_full.rs` table
//! format (two-space separated, non-last columns left-justified).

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

/// The value of `ds`'s `prop` row in a `zfs get`-style table.
fn row_value(stdout: &str, ds: &str, prop: &str) -> String {
    stdout
        .lines()
        .find_map(|l| {
            let mut f = l.split_whitespace();
            if f.next() == Some(ds) && f.next() == Some(prop) {
                f.next().map(str::to_string)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing the {prop} row of {ds}"))
}

/// `used` / `available` are volatile per run (random salt/guid entropy
/// changes the LZ4 stored size of metadata blocks — C has the same class;
/// the parity harness masks it) but must stay near this fixture's
/// accounting: assert the value sits in the band.
fn in_band(prop: &str, value: &str, lo: u64, hi: u64) {
    let v = value
        .parse::<u64>()
        .unwrap_or_else(|_| panic!("{prop} must be a u64, got {value:?}"));
    assert!(
        (lo..=hi).contains(&v),
        "parity band violated for {prop}: {v} outside {lo}..={hi}"
    );
}

/// Re-render an expected `NAME PROPERTY VALUE SOURCE` table with the
/// volatile rows (`volatile`: property → actual value) substituted and every
/// non-last column left-justified to its content width (two-space separator —
/// the C/OX `zfs get` printer rule): the VALUE column widens to the widest
/// substituted value (e.g. a ~19-digit random guid). All other row content
/// stays pinned.
fn render_get_table(expected: &str, volatile: &[(&str, &str)]) -> String {
    let sub = |prop: &str| volatile.iter().find(|(k, _)| *k == prop).map(|(_, v)| *v);
    let mut name_w = 0;
    let mut prop_w = 0;
    let mut value_w = 0;
    let mut rows = Vec::new();
    for line in expected.lines() {
        let mut f = line.split_whitespace();
        let name = f.next().unwrap_or_default();
        let prop = f.next().unwrap_or_default();
        let old_value = f.next().unwrap_or_default();
        let source = f.next().unwrap_or_default();
        let value = sub(prop).unwrap_or(old_value);
        name_w = name_w.max(name.len());
        prop_w = prop_w.max(prop.len());
        value_w = value_w.max(value.len());
        rows.push((name, prop, value, source));
    }
    rows.iter()
        .map(|(name, prop, value, source)| {
            let left = |s: &str, w: usize| {
                if s.len() >= w {
                    s.to_string()
                } else {
                    format!("{s}{}", " ".repeat(w - s.len()))
                }
            };
            format!(
                "{}  {}  {}  {}",
                left(name, name_w),
                left(prop, prop_w),
                left(value, value_w),
                source
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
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

    // `used` / `available` are volatile per run — extract the actual values,
    // bound-check them, and re-render the table at them (every other byte
    // stays pinned).
    let out = ofs(dir, &["get", "used,available,type", "spapool"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let used = row_value(&stdout, "spapool", "used");
    in_band("used(spapool)", &used, 125_000, 155_000);
    let available = row_value(&stdout, "spapool", "available");
    in_band("available(spapool)", &available, 25_010_000, 25_041_000);
    let expected = render_get_table(
        "NAME     PROPERTY   VALUE       SOURCE\n\
         spapool  used       140000      -\n\
         spapool  available  25025000    -\n\
         spapool  type       filesystem  -\n",
        &[("used", used.as_str()), ("available", available.as_str())],
    );
    expect_ok(&out, &["get", "used,available,type", "spapool"], &expected);

    let out = ofs(dir, &["get", "used,available,type", "spapool/data"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let data_available = row_value(&stdout, "spapool/data", "available");
    in_band(
        "available(spapool/data)",
        &data_available,
        25_010_000,
        25_041_000,
    );
    let expected = render_get_table(
        "NAME          PROPERTY   VALUE       SOURCE\n\
         spapool/data  used       0           -\n\
         spapool/data  available  25025000    -\n\
         spapool/data  type       filesystem  -\n",
        &[("available", data_available.as_str())],
    );
    expect_ok(
        &out,
        &["get", "used,available,type", "spapool/data"],
        &expected,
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
    // The volatile rows: `creation` (wall clock — C `ds_creation_time`, the
    // fixture creates under `RealTime`), `available` (pool accounting shifts
    // with the random-content LZ4 stored size), `guid` (real random
    // draw, which also widens the VALUE column), and `createtxg` (the
    // G-4 sync-seam, 2026-12-30: the pool's txg advances with the
    // `Spa::sync` commits — the fixture's sync history decides the value
    // at create time, so it is extract-compared, not byte-golden).
    // Extract each from the actual output and byte-compare the rest of
    // the table.
    let creation = row_value(&stdout, "spapool/data", "creation");
    let available = row_value(&stdout, "spapool/data", "available");
    let createtxg = row_value(&stdout, "spapool/data", "createtxg");
    assert!(
        createtxg.parse::<u64>().is_ok() && createtxg.parse::<u64>().unwrap() >= 2,
        "createtxg must be a txg >= 2 (the fixture's create-time txg), got {createtxg:?}"
    );
    in_band(
        "available(spapool/data)",
        &available,
        25_010_000,
        25_041_000,
    );
    let guid = row_value(&stdout, "spapool/data", "guid");
    assert!(
        guid.parse::<u64>().is_ok() && guid != "0",
        "the guid must be a non-zero u64, got {guid:?}"
    );
    // The D7 oracle golden (C `zfs get -p all` on 2.4.4 Klara): the full
    // 81-row set in the C `ZFS_PROP_*` enum order — the hidden `origin` /
    // `receive_resume_token` and the VOL/SNAP `volsize` / `volblocksize`
    // excluded, the Klara `on` defaults, the quota family literal `0`, and
    // the limit / count family `none` (`UINT64_MAX`). The `creation` /
    // `available` / `guid` values below are placeholders — the table is
    // re-rendered at the actual values.
    let expected = render_get_table(
        "NAME          PROPERTY                VALUE          SOURCE\n\
         spapool/data  type                    filesystem     -\n\
         spapool/data  creation                1970-01-01     -\n\
         spapool/data  used                    0              -\n\
         spapool/data  available               25025000       -\n\
         spapool/data  referenced              0              -\n\
         spapool/data  compressratio           1.00           -\n\
         spapool/data  mounted                 yes            -\n\
         spapool/data  quota                   none          default\n\
         spapool/data  reservation             none          default\n\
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
         spapool/data  refquota                none          default\n\
         spapool/data  refreservation          none          default\n\
         spapool/data  guid                    4              -\n\
         spapool/data  primarycache            all            default\n\
         spapool/data  secondarycache          all            default\n\
         spapool/data  usedbysnapshots         0              -\n\
         spapool/data  usedbydataset           0              -\n\
         spapool/data  usedbychildren          0              -\n\
         spapool/data  usedbyrefreservation    0              -\n\
         spapool/data  logbias                 latency        default\n\
         spapool/data  objsetid                140            -\n\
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
         spapool/data  defaultprojectobjquota  0              -\n",
        &[
            ("creation", creation.as_str()),
            ("available", available.as_str()),
            ("createtxg", createtxg.as_str()),
            ("guid", guid.as_str()),
        ],
    );
    assert_eq!(stdout, expected, "stdout for `ofs get all spapool/data`");
}
