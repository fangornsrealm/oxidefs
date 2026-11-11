//! K4 D06 full-surface end-to-end: `ofs get` with the complete C `zfs get`
//! option set (`-r -H -p -j --json-int -d -o -t -s`, multiple datasets),
//! byte-pinned against OpenZFS 2.4.4 (probed live, `01_PARITY.md`).
//!
//! The fixture (one per test, engine mode via `OFS_ROOT`):
//!
//! ```text
//! tank                 (pool head, filesystem)
//! tank/data            (compression=lz4 local; recordsize 128K default)
//! tank/child           (all defaults)
//! tank/disk            (volume)
//! tank@snap1  tank/child@snap1  tank/data@snap1
//! tank/data/deep
//! ```
//!
//! `used` / `available` are the MVP engine's deterministic space accounting
//! for this exact fixture (vdev 8 MiB); they are part of the pinned output.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::{DslPropValue, Pool};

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

/// Build the full-surface fixture (order matters: it is the pinned
/// accounting state).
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
        "stderr for `ofs {args:?}`",
    );
}

// ── Volatile values (C-parity random entropy) ────────────────────────────

/// The create path draws the dataset `guid` from a real entropy source (C
/// `random_get_pseudo_bytes` → `/dev/urandom`), so the guid value — and with
/// it the VALUE column width (left-justified to the widest printed value) —
/// varies per run. The parity harness (`tests/parity`) masks the same class;
/// here the actual value is extracted once and the expected table re-rendered
/// at it, every other byte staying pinned.
fn actual_guid(dir: &Path) -> String {
    let out = ofs(dir, &["get", "-H", "-o", "value", "guid", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs get guid`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let guid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        guid.parse::<u64>().is_ok() && guid != "0",
        "the guid must be a non-zero u64, got {guid:?}"
    );
    guid
}

/// Re-render an expected `NAME PROPERTY VALUE SOURCE` table with the
/// volatile rows (`volatile`: property → actual value) substituted and every
/// non-last column left-justified to its content width (two-space separator —
/// the C/OX `zfs get` printer rule): the VALUE column widens to the widest
/// substituted value. All other row content stays pinned.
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

// ── Base table ────────────────────────────────────────────────────────────

#[test]
fn default_table() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // The C default table: `NAME PROPERTY VALUE SOURCE`, two-space
    // separated, non-last columns left-justified to their width.
    expect_ok(
        &ofs(dir, &["get", "compression", "tank/data"]),
        &["get", "compression", "tank/data"],
        "NAME       PROPERTY     VALUE  SOURCE\n\
         tank/data  compression  lz4    local\n",
    );
    // `-H` elides the header and renders rows tab-separated (C parsable
    // mode).
    expect_ok(
        &ofs(dir, &["get", "-H", "compression", "tank/data"]),
        &["get", "-H", "compression"],
        "tank/data\tcompression\tlz4\tlocal\n",
    );
}

#[test]
fn property_list() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // The first positional is a comma list (C: `property[,...]`).
    expect_ok(
        &ofs(dir, &["get", "compression,recordsize", "tank/data"]),
        &["get", "compression,recordsize"],
        "NAME       PROPERTY     VALUE   SOURCE\n\
         tank/data  compression  lz4     local\n\
         tank/data  recordsize   131072  default\n",
    );
    // Duplicates collapse (C `strtok` + the zprop list).
    expect_ok(
        &ofs(dir, &["get", "compression,compression", "tank/data"]),
        &["get", "compression,compression"],
        "NAME       PROPERTY     VALUE  SOURCE\n\
         tank/data  compression  lz4    local\n",
    );
}

#[test]
fn all_property_table() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `all` = the registry in C order (the D7 81-row oracle golden); derived
    // properties carry source `-`; the `quota` / `refquota` /
    // `reservation` / `refreservation` family renders C-style (`0` → `none`,
    // C default surface, probed); the limit / count family `none`.
    // The `guid` row is volatile (C-parity random entropy — see
    // `actual_guid`): the actual value is extracted and the table re-rendered
    // at the widened VALUE column.
    let guid = actual_guid(dir);
    let expected = render_get_table(
        "NAME       PROPERTY                VALUE       SOURCE\n\
         tank/data  type                    filesystem  -\n\
         tank/data  creation                0           -\n\
         tank/data  used                    9216        -\n\
         tank/data  available               2598400     -\n\
         tank/data  referenced              0           -\n\
         tank/data  compressratio           1.00        -\n\
         tank/data  mounted                 yes         -\n\
         tank/data  quota                   none        default\n\
         tank/data  reservation             none        default\n\
         tank/data  recordsize              131072      default\n\
         tank/data  mountpoint              /data       local\n\
         tank/data  sharenfs                off         default\n\
         tank/data  checksum                on          default\n\
         tank/data  compression             lz4         local\n\
         tank/data  atime                   on          default\n\
         tank/data  devices                 on          default\n\
         tank/data  exec                    on          default\n\
         tank/data  setuid                  on          default\n\
         tank/data  readonly                off         default\n\
         tank/data  zoned                   off         default\n\
         tank/data  snapdir                 hidden      default\n\
         tank/data  aclmode                 discard     default\n\
         tank/data  aclinherit              restricted  default\n\
         tank/data  createtxg               1           -\n\
         tank/data  canmount                on          default\n\
         tank/data  xattr                   sa          default\n\
         tank/data  copies                  1           default\n\
         tank/data  version                 5           -\n\
         tank/data  utf8only                off         -\n\
         tank/data  normalization           none        -\n\
         tank/data  casesensitivity         sensitive   -\n\
         tank/data  vscan                   off         default\n\
         tank/data  nbmand                  off         default\n\
         tank/data  sharesmb                off         default\n\
         tank/data  refquota                none        default\n\
         tank/data  refreservation          none        default\n\
         tank/data  guid                    2           -\n\
         tank/data  primarycache            all         default\n\
         tank/data  secondarycache          all         default\n\
         tank/data  usedbysnapshots         4608        -\n\
         tank/data  usedbydataset           0           -\n\
         tank/data  usedbychildren          4608        -\n\
         tank/data  usedbyrefreservation    0           -\n\
         tank/data  logbias                 latency     default\n\
         tank/data  objsetid                33          -\n\
         tank/data  dedup                   off         default\n\
         tank/data  mlslabel                none        default\n\
         tank/data  sync                    standard    default\n\
         tank/data  dnodesize               legacy      default\n\
         tank/data  refcompressratio        1.00        -\n\
         tank/data  written                 0           -\n\
         tank/data  logicalused             0           -\n\
         tank/data  logicalreferenced       0           -\n\
         tank/data  volmode                 default     default\n\
         tank/data  filesystem_limit        none        default\n\
         tank/data  snapshot_limit          none        default\n\
         tank/data  filesystem_count        none        default\n\
         tank/data  snapshot_count          none        default\n\
         tank/data  snapdev                 hidden      default\n\
         tank/data  acltype                 off         default\n\
         tank/data  context                 none        default\n\
         tank/data  fscontext               none        default\n\
         tank/data  defcontext              none        default\n\
         tank/data  rootcontext             none        default\n\
         tank/data  relatime                on          default\n\
         tank/data  redundant_metadata      all         default\n\
         tank/data  overlay                 on          default\n\
         tank/data  encryption              off         default\n\
         tank/data  keylocation             none        default\n\
         tank/data  keyformat               none        default\n\
         tank/data  pbkdf2iters             0           default\n\
         tank/data  special_small_blocks    0           default\n\
         tank/data  prefetch                all         default\n\
         tank/data  direct                  standard    default\n\
         tank/data  longname                off         default\n\
         tank/data  defaultuserquota        0           -\n\
         tank/data  defaultgroupquota       0           -\n\
         tank/data  defaultprojectquota     0           -\n\
         tank/data  defaultuserobjquota     0           -\n\
         tank/data  defaultgroupobjquota    0           -\n\
         tank/data  defaultprojectobjquota  0           -\n",
        &[("guid", guid.as_str())],
    );
    expect_ok(
        &ofs(dir, &["get", "all", "tank/data"]),
        &["get", "all", "tank/data"],
        &expected,
    );
}

// ── Columns (`-o`) and the parsable form (`-H`) ──────────────────────────

#[test]
fn column_selection() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    expect_ok(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "compression", "tank/data"],
        ),
        &["get", "-H", "-o", "value"],
        "lz4\n",
    );
    expect_ok(
        &ofs(
            dir,
            &["get", "-o", "value,source", "compression", "tank/data"],
        ),
        &["get", "-o", "value,source"],
        "VALUE  SOURCE\nlz4    local\n",
    );
    expect_ok(
        &ofs(
            dir,
            &["get", "-o", "property,source", "compression", "tank/data"],
        ),
        &["get", "-o", "property,source"],
        "PROPERTY     SOURCE\ncompression  local\n",
    );
    // `-H` rows render tab-separated (C parsable mode), even multi-column.
    expect_ok(
        &ofs(
            dir,
            &[
                "get",
                "-H",
                "-o",
                "name,property",
                "compression",
                "tank/data",
            ],
        ),
        &["get", "-H", "-o", "name,property"],
        "tank/data\tcompression\n",
    );
    expect_ok(
        &ofs(
            dir,
            &[
                "get",
                "-H",
                "-o",
                "value,source",
                "compression",
                "tank/data",
            ],
        ),
        &["get", "-H", "-o", "value,source"],
        "lz4\tlocal\n",
    );
    // `-o all` = the four default columns (documented deviation: C's fifth,
    // `received`, is out of scope — `received` is rejected like any unknown
    // field).
    expect_ok(
        &ofs(dir, &["get", "-o", "all", "compression", "tank/data"]),
        &["get", "-o", "all"],
        "NAME       PROPERTY     VALUE  SOURCE\n\
         tank/data  compression  lz4    local\n",
    );
    // `name,value` over `all`: the header counts toward the widths. The
    // `guid` value is volatile (C-parity random entropy); the VALUE column
    // is last (unpadded), so swapping the token in keeps every other byte
    // pinned (the old deterministic `2` is the table's only value that is).
    let guid = actual_guid(dir);
    let expected = "NAME       VALUE\ntank/data  filesystem\ntank/data  0\ntank/data  9216\ntank/data  2598400\ntank/data  0\ntank/data  1.00\ntank/data  yes\ntank/data  none\ntank/data  none\ntank/data  131072\ntank/data  /data\ntank/data  off\ntank/data  on\ntank/data  lz4\ntank/data  on\ntank/data  on\ntank/data  on\ntank/data  on\ntank/data  off\ntank/data  off\ntank/data  hidden\ntank/data  discard\ntank/data  restricted\ntank/data  1\ntank/data  on\ntank/data  sa\ntank/data  1\ntank/data  5\ntank/data  off\ntank/data  none\ntank/data  sensitive\ntank/data  off\ntank/data  off\ntank/data  off\ntank/data  none\ntank/data  none\ntank/data  2\ntank/data  all\ntank/data  all\ntank/data  4608\ntank/data  0\ntank/data  4608\ntank/data  0\ntank/data  latency\ntank/data  33\ntank/data  off\ntank/data  none\ntank/data  standard\ntank/data  legacy\ntank/data  1.00\ntank/data  0\ntank/data  0\ntank/data  0\ntank/data  default\ntank/data  none\ntank/data  none\ntank/data  none\ntank/data  none\ntank/data  hidden\ntank/data  off\ntank/data  none\ntank/data  none\ntank/data  none\ntank/data  none\ntank/data  on\ntank/data  all\ntank/data  on\ntank/data  off\ntank/data  none\ntank/data  none\ntank/data  0\ntank/data  0\ntank/data  all\ntank/data  standard\ntank/data  off\ntank/data  0\ntank/data  0\ntank/data  0\ntank/data  0\ntank/data  0\ntank/data  0\n".replace(
        "tank/data  2\n",
        &format!("tank/data  {guid}\n"),
    );
    expect_ok(
        &ofs(dir, &["get", "-o", "name,value", "all", "tank/data"]),
        &["get", "-o", "name,value", "all"],
        &expected,
    );
}

// ── Multiple datasets ─────────────────────────────────────────────────────

#[test]
fn multi_dataset_order() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C `zfs_compare` is a *global* order across all named datasets: the
    // base name before `@`, non-snapshots first, then full name — the argv
    // order is not preserved.
    expect_ok(
        &ofs(dir, &["get", "compression", "tank/data", "tank/child"]),
        &["get", "compression", "tank/data", "tank/child"],
        "NAME        PROPERTY     VALUE  SOURCE\n\
         tank/child  compression  on     default\n\
         tank/data   compression  lz4    local\n",
    );
    expect_ok(
        &ofs(dir, &["get", "compression", "tank/data", "tank/data/deep"]),
        &["get", "compression", "tank/data", "tank/data/deep"],
        "NAME            PROPERTY     VALUE  SOURCE\n\
         tank/data       compression  lz4    local\n\
         tank/data/deep  compression  lz4    inherited from tank/data\n",
    );
}

#[test]
fn multi_dataset_missing() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C `zfs get`: the found rows go to stdout, the `cannot open` error to
    // stderr, rc 1 (a single error line).
    let out = ofs(dir, &["get", "compression", "tank/data", "tank/nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "NAME       PROPERTY     VALUE  SOURCE\n\
         tank/data  compression  lz4    local\n",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "cannot open 'tank/nope': dataset does not exist\n",
    );

    // JSON mode prints no document at all when any dataset is missing.
    let out = ofs(
        dir,
        &["get", "-j", "compression", "tank/child", "tank/nope"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "cannot open 'tank/nope': dataset does not exist\n",
    );
}

// ── Recursion / depth (`-r`, `-d`) ────────────────────────────────────────

#[test]
fn recursive_pool_head() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // C order: node → its snapshots → children (deepest last, global
    // `zfs_compare`).
    expect_ok(
        &ofs(dir, &["get", "-r", "compression", "tank"]),
        &["get", "-r", "compression", "tank"],
        "NAME              PROPERTY     VALUE  SOURCE\n\
         tank              compression  on     default\n\
         tank@snap1        compression  on     default\n\
         tank/child        compression  on     default\n\
         tank/child@snap1  compression  on     default\n\
         tank/data         compression  lz4    local\n\
         tank/data@snap1   compression  on     default\n\
         tank/data/deep    compression  lz4    inherited from tank/data\n\
         tank/disk         compression  on     default\n",
    );
    // A mid-tree head: its snapshots, then its children.
    expect_ok(
        &ofs(dir, &["get", "-r", "compression", "tank/data"]),
        &["get", "-r", "compression", "tank/data"],
        "NAME             PROPERTY     VALUE  SOURCE\n\
         tank/data        compression  lz4    local\n\
         tank/data@snap1  compression  on     default\n\
         tank/data/deep   compression  lz4    inherited from tank/data\n",
    );
}

#[test]
fn depth_caps() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `-d` implies `-r`; depth-0 head only.
    expect_ok(
        &ofs(dir, &["get", "-d", "0", "compression", "tank"]),
        &["get", "-d", "0"],
        "NAME  PROPERTY     VALUE  SOURCE\ntank  compression  on     default\n",
    );
    // Depth 1: the head + its snapshots + the children (the children's
    // snapshots are depth 1 + snap and drop out).
    expect_ok(
        &ofs(dir, &["get", "-r", "-d", "1", "compression", "tank"]),
        &["get", "-r", "-d", "1"],
        "NAME        PROPERTY     VALUE  SOURCE\n\
         tank        compression  on     default\n\
         tank@snap1  compression  on     default\n\
         tank/child  compression  on     default\n\
         tank/data   compression  lz4    local\n\
         tank/disk   compression  on     default\n",
    );
    // Depth 2: the whole fixture.
    expect_ok(
        &ofs(dir, &["get", "-d", "2", "compression", "tank"]),
        &["get", "-d", "2"],
        "NAME              PROPERTY     VALUE  SOURCE\n\
         tank              compression  on     default\n\
         tank@snap1        compression  on     default\n\
         tank/child        compression  on     default\n\
         tank/child@snap1  compression  on     default\n\
         tank/data         compression  lz4    local\n\
         tank/data@snap1   compression  on     default\n\
         tank/data/deep    compression  lz4    inherited from tank/data\n\
         tank/disk         compression  on     default\n",
    );
}

// ── Type filter (`-t`) ────────────────────────────────────────────────────

#[test]
fn type_filters() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // The head only (no `-r`): a type-matching head lists, a non-matching
    // one prints nothing (rc 0).
    expect_ok(
        &ofs(dir, &["get", "-t", "fs", "compression", "tank"]),
        &["get", "-t", "fs"],
        "NAME  PROPERTY     VALUE  SOURCE\ntank  compression  on     default\n",
    );
    expect_ok(
        &ofs(dir, &["get", "-t", "vol", "compression", "tank"]),
        &["get", "-t", "vol"],
        "",
    );
    expect_ok(
        &ofs(dir, &["get", "-t", "vol", "compression", "tank/disk"]),
        &["get", "-t", "vol", "compression", "tank/disk"],
        "NAME       PROPERTY     VALUE  SOURCE\ntank/disk  compression  on     default\n",
    );
    expect_ok(
        &ofs(dir, &["get", "-t", "fs", "compression", "tank/disk"]),
        &["get", "-t", "fs", "compression", "tank/disk"],
        "",
    );
    // The C special case: `-t snap` (exactly) without `-r` / `-d` forces a
    // one-level recursion — the head's own snapshots only.
    expect_ok(
        &ofs(dir, &["get", "-t", "snap", "compression", "tank"]),
        &["get", "-t", "snap"],
        "NAME        PROPERTY     VALUE  SOURCE\n\
         tank@snap1  compression  on     default\n",
    );
    // `-r` lists every snapshot in the subtree (C order).
    expect_ok(
        &ofs(dir, &["get", "-r", "-t", "snap", "compression", "tank"]),
        &["get", "-r", "-t", "snap"],
        "NAME              PROPERTY     VALUE  SOURCE\n\
         tank@snap1        compression  on     default\n\
         tank/child@snap1  compression  on     default\n\
         tank/data@snap1   compression  on     default\n",
    );
    // An explicit `-d` wins over the special case (depth 1: the head's
    // snapshots only).
    expect_ok(
        &ofs(
            dir,
            &["get", "-t", "snap", "-r", "-d", "1", "compression", "tank"],
        ),
        &["get", "-t", "snap", "-r", "-d", "1"],
        "NAME        PROPERTY     VALUE  SOURCE\n\
         tank@snap1  compression  on     default\n",
    );
    // `bookmark` is accepted (rc 0) but selects nothing (the engine has no
    // bookmarks — documented deviation).
    expect_ok(
        &ofs(dir, &["get", "-t", "bookmark", "compression", "tank"]),
        &["get", "-t", "bookmark"],
        "",
    );
    // `all` matches every type.
    expect_ok(
        &ofs(dir, &["get", "-t", "all", "-r", "compression", "tank"]),
        &["get", "-t", "all", "-r"],
        "NAME              PROPERTY     VALUE  SOURCE\n\
         tank              compression  on     default\n\
         tank@snap1        compression  on     default\n\
         tank/child        compression  on     default\n\
         tank/child@snap1  compression  on     default\n\
         tank/data         compression  lz4    local\n\
         tank/data@snap1   compression  on     default\n\
         tank/data/deep    compression  lz4    inherited from tank/data\n\
         tank/disk         compression  on     default\n",
    );
}

// ── Source filter (`-s`) ──────────────────────────────────────────────────

#[test]
fn source_filters() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `local`: the two locally-set properties (registry order).
    expect_ok(
        &ofs(dir, &["get", "-s", "local", "all", "tank/data"]),
        &["get", "-s", "local"],
        "NAME       PROPERTY     VALUE  SOURCE\ntank/data  mountpoint   /data  local\ntank/data  compression  lz4    local\n",
    );
    // `none` (source `-`): the derived properties. The `guid` row is
    // volatile (C-parity random entropy — see `actual_guid`).
    let guid = actual_guid(dir);
    let expected = render_get_table(
        "NAME       PROPERTY                VALUE       SOURCE\n\
         tank/data  type                    filesystem  -\n\
         tank/data  creation                0           -\n\
         tank/data  used                    9216        -\n\
         tank/data  available               2598400     -\n\
         tank/data  referenced              0           -\n\
         tank/data  compressratio           1.00        -\n\
         tank/data  mounted                 yes         -\n\
         tank/data  createtxg               1           -\n\
         tank/data  version                 5           -\n\
         tank/data  utf8only                off         -\n\
         tank/data  normalization           none        -\n\
         tank/data  casesensitivity         sensitive   -\n\
         tank/data  guid                    2           -\n\
         tank/data  usedbysnapshots         4608        -\n\
         tank/data  usedbydataset           0           -\n\
         tank/data  usedbychildren          4608        -\n\
         tank/data  usedbyrefreservation    0           -\n\
         tank/data  objsetid                33          -\n\
         tank/data  refcompressratio        1.00        -\n\
         tank/data  written                 0           -\n\
         tank/data  logicalused             0           -\n\
         tank/data  logicalreferenced       0           -\n\
         tank/data  defaultuserquota        0           -\n\
         tank/data  defaultgroupquota       0           -\n\
         tank/data  defaultprojectquota     0           -\n\
         tank/data  defaultuserobjquota     0           -\n\
         tank/data  defaultgroupobjquota    0           -\n\
         tank/data  defaultprojectobjquota  0           -\n",
        &[("guid", guid.as_str())],
    );
    expect_ok(
        &ofs(dir, &["get", "-s", "none", "all", "tank/data"]),
        &["get", "-s", "none"],
        &expected,
    );
    expect_ok(
        &ofs(dir, &["get", "-s", "default", "all", "tank/data"]),
        &["get", "-s", "default"],
        "NAME       PROPERTY              VALUE       SOURCE\n\
         tank/data  quota                 none        default\n\
         tank/data  reservation           none        default\n\
         tank/data  recordsize            131072      default\n\
         tank/data  sharenfs              off         default\n\
         tank/data  checksum              on          default\n\
         tank/data  atime                 on          default\n\
         tank/data  devices               on          default\n\
         tank/data  exec                  on          default\n\
         tank/data  setuid                on          default\n\
         tank/data  readonly              off         default\n\
         tank/data  zoned                 off         default\n\
         tank/data  snapdir               hidden      default\n\
         tank/data  aclmode               discard     default\n\
         tank/data  aclinherit            restricted  default\n\
         tank/data  canmount              on          default\n\
         tank/data  xattr                 sa          default\n\
         tank/data  copies                1           default\n\
         tank/data  vscan                 off         default\n\
         tank/data  nbmand                off         default\n\
         tank/data  sharesmb              off         default\n\
         tank/data  refquota              none        default\n\
         tank/data  refreservation        none        default\n\
         tank/data  primarycache          all         default\n\
         tank/data  secondarycache        all         default\n\
         tank/data  logbias               latency     default\n\
         tank/data  dedup                 off         default\n\
         tank/data  mlslabel              none        default\n\
         tank/data  sync                  standard    default\n\
         tank/data  dnodesize             legacy      default\n\
         tank/data  volmode               default     default\n\
         tank/data  filesystem_limit      none        default\n\
         tank/data  snapshot_limit        none        default\n\
         tank/data  filesystem_count      none        default\n\
         tank/data  snapshot_count        none        default\n\
         tank/data  snapdev               hidden      default\n\
         tank/data  acltype               off         default\n\
         tank/data  context               none        default\n\
         tank/data  fscontext             none        default\n\
         tank/data  defcontext            none        default\n\
         tank/data  rootcontext           none        default\n\
         tank/data  relatime              on          default\n\
         tank/data  redundant_metadata    all         default\n\
         tank/data  overlay               on          default\n\
         tank/data  encryption            off         default\n\
         tank/data  keylocation           none        default\n\
         tank/data  keyformat             none        default\n\
         tank/data  pbkdf2iters           0           default\n\
         tank/data  special_small_blocks  0           default\n\
         tank/data  prefetch              all         default\n\
         tank/data  direct                standard    default\n\
         tank/data  longname              off         default\n",
    );
    // A union selects every matching row (registry order; here only
    // `mountpoint` and `compression` are local, `recordsize` is default).
    // The `guid` row is volatile (C-parity random entropy — see
    // `actual_guid`); `guid` was extracted once for the `none` table above
    // (same pool, same value).
    let expected = render_get_table(
        "NAME       PROPERTY                VALUE       SOURCE\n\
         tank/data  type                    filesystem  -\n\
         tank/data  creation                0           -\n\
         tank/data  used                    9216        -\n\
         tank/data  available               2598400     -\n\
         tank/data  referenced              0           -\n\
         tank/data  compressratio           1.00        -\n\
         tank/data  mounted                 yes         -\n\
         tank/data  mountpoint              /data       local\n\
         tank/data  compression             lz4         local\n\
         tank/data  createtxg               1           -\n\
         tank/data  version                 5           -\n\
         tank/data  utf8only                off         -\n\
         tank/data  normalization           none        -\n\
         tank/data  casesensitivity         sensitive   -\n\
         tank/data  guid                    2           -\n\
         tank/data  usedbysnapshots         4608        -\n\
         tank/data  usedbydataset           0           -\n\
         tank/data  usedbychildren          4608        -\n\
         tank/data  usedbyrefreservation    0           -\n\
         tank/data  objsetid                33          -\n\
         tank/data  refcompressratio        1.00        -\n\
         tank/data  written                 0           -\n\
         tank/data  logicalused             0           -\n\
         tank/data  logicalreferenced       0           -\n\
         tank/data  defaultuserquota        0           -\n\
         tank/data  defaultgroupquota       0           -\n\
         tank/data  defaultprojectquota     0           -\n\
         tank/data  defaultuserobjquota     0           -\n\
         tank/data  defaultgroupobjquota    0           -\n\
         tank/data  defaultprojectobjquota  0           -\n",
        &[("guid", guid.as_str())],
    );
    expect_ok(
        &ofs(dir, &["get", "-s", "local,none", "all", "tank/data"]),
        &["get", "-s", "local,none"],
        &expected,
    );
    // A source filter that drops every row prints nothing (rc 0).
    expect_ok(
        &ofs(dir, &["get", "-s", "inherited", "all", "tank/data"]),
        &["get", "-s", "inherited"],
        "",
    );
}

// ── JSON (`-j`, `--json-int`) ─────────────────────────────────────────────

#[test]
fn json_output() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    expect_ok(
        &ofs(dir, &["get", "-j", "compression", "tank/data"]),
        &["get", "-j", "compression"],
        "{\"output_version\":{\"command\":\"zfs get\",\"vers_major\":0,\"vers_minor\":1},\"datasets\":{\"tank/data\":{\"name\":\"tank/data\",\"type\":\"FILESYSTEM\",\"pool\":\"tank\",\"createtxg\":\"1\",\"properties\":{\"compression\":{\"value\":\"lz4\",\"source\":{\"type\":\"LOCAL\",\"data\":\"-\"}}}}}}\n",
    );
    // `--json-int`: integer values (and `createtxg`) become JSON numbers.
    expect_ok(
        &ofs(dir, &["get", "-j", "--json-int", "compression,recordsize", "tank/data"]),
        &["get", "-j", "--json-int"],
        "{\"output_version\":{\"command\":\"zfs get\",\"vers_major\":0,\"vers_minor\":1},\"datasets\":{\"tank/data\":{\"name\":\"tank/data\",\"type\":\"FILESYSTEM\",\"pool\":\"tank\",\"createtxg\":1,\"properties\":{\"compression\":{\"value\":\"lz4\",\"source\":{\"type\":\"LOCAL\",\"data\":\"-\"}},\"recordsize\":{\"value\":131072,\"source\":{\"type\":\"DEFAULT\",\"data\":\"-\"}}}}}}\n",
    );
    // Multiple datasets: the `datasets` object in C order.
    expect_ok(
        &ofs(dir, &["get", "-j", "compression", "tank/child", "tank/data"]),
        &["get", "-j", "compression", "tank/child", "tank/data"],
        "{\"output_version\":{\"command\":\"zfs get\",\"vers_major\":0,\"vers_minor\":1},\"datasets\":{\"tank/child\":{\"name\":\"tank/child\",\"type\":\"FILESYSTEM\",\"pool\":\"tank\",\"createtxg\":\"1\",\"properties\":{\"compression\":{\"value\":\"on\",\"source\":{\"type\":\"DEFAULT\",\"data\":\"-\"}}}},\"tank/data\":{\"name\":\"tank/data\",\"type\":\"FILESYSTEM\",\"pool\":\"tank\",\"createtxg\":\"1\",\"properties\":{\"compression\":{\"value\":\"lz4\",\"source\":{\"type\":\"LOCAL\",\"data\":\"-\"}}}}}}\n",
    );
    // A snapshot: the `dataset` / `snapshot_name` keys appear after
    // `createtxg`, the `type` is `SNAPSHOT`.
    expect_ok(
        &ofs(dir, &["get", "-j", "compression", "tank@snap1"]),
        &["get", "-j", "compression", "tank@snap1"],
        "{\"output_version\":{\"command\":\"zfs get\",\"vers_major\":0,\"vers_minor\":1},\"datasets\":{\"tank@snap1\":{\"name\":\"tank@snap1\",\"type\":\"SNAPSHOT\",\"pool\":\"tank\",\"createtxg\":\"1\",\"dataset\":\"tank\",\"snapshot_name\":\"snap1\",\"properties\":{\"compression\":{\"value\":\"on\",\"source\":{\"type\":\"DEFAULT\",\"data\":\"-\"}}}}}}\n",
    );
}

// ── `-p` (literal) ────────────────────────────────────────────────────────

#[test]
fn literal_is_a_noop() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // The engine already renders the literal form (C `zfs get -p`), so `-p`
    // is accepted without changing the output (documented deviation from C's
    // nicenum default).
    expect_ok(
        &ofs(dir, &["get", "-p", "compression", "tank/data"]),
        &["get", "-p", "compression"],
        "NAME       PROPERTY     VALUE  SOURCE\n\
         tank/data  compression  lz4    local\n",
    );
}

// ── `set` nicenum values ──────────────────────────────────────────────────

#[test]
fn set_nicenum() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // `K` is a binary unit (C `zfs_nicestrtonum`: 1024).
    let out = ofs(dir, &["set", "recordsize=4K", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "C `zfs set` is silent on success"
    );
    expect_ok(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "recordsize", "tank/data"],
        ),
        &["get", "recordsize"],
        "4096\n",
    );
    let out = ofs(dir, &["set", "recordsize=128K", "tank/data"]);
    assert_eq!(out.status.code(), Some(0));
    expect_ok(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "recordsize", "tank/data"],
        ),
        &["get", "recordsize"],
        "131072\n",
    );
    // A now-local value flips the source filter.
    expect_ok(
        &ofs(
            dir,
            &[
                "get",
                "-s",
                "local",
                "-H",
                "-o",
                "value",
                "recordsize",
                "tank/data",
            ],
        ),
        &["get", "-s", "local", "recordsize"],
        "131072\n",
    );
    // Garbage value → C `zfs set` wording, rc 255.
    expect_fail(
        &ofs(dir, &["set", "recordsize=abc", "tank/data"]),
        &["set", "recordsize=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );
}

// ── Error matrix (C-pinned wordings + validation order) ──────────────────

#[test]
fn error_matrix() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_getf")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    make_fixture(dir);

    // All validation errors exit 2, before any dataset is opened.
    expect_fail(
        &ofs(dir, &["get", "-o", "bogus", "compression", "tank/data"]),
        &["get", "-o", "bogus"],
        2,
        "invalid column name 'bogus'",
    );
    expect_fail(
        &ofs(dir, &["get", "-o", "received", "compression", "tank/data"]),
        &["get", "-o", "received"],
        2,
        "invalid column name 'received'",
    );
    expect_fail(
        &ofs(dir, &["get", "-s", "bogus", "compression", "tank/data"]),
        &["get", "-s", "bogus"],
        2,
        "invalid source 'bogus'",
    );
    expect_fail(
        &ofs(dir, &["get", "-s", "-", "compression", "tank/data"]),
        &["get", "-s", "-"],
        2,
        "invalid source '-'",
    );
    expect_fail(
        &ofs(dir, &["get", "-t", "bogus", "compression", "tank/data"]),
        &["get", "-t", "bogus"],
        2,
        "invalid type 'bogus'",
    );
    expect_fail(
        &ofs(dir, &["get", "--json-int", "compression", "tank/data"]),
        &["get", "--json-int"],
        2,
        "'--json-int' only works with '-j' option",
    );
    expect_fail(
        &ofs(dir, &["get", "bogus", "tank/data"]),
        &["get", "bogus"],
        2,
        "bad property list: invalid property 'bogus'",
    );
    expect_fail(
        &ofs(dir, &["get", "-H", "-o", "", "compression", "tank/data"]),
        &["get", "-o", ""],
        2,
        "invalid column name ''",
    );

    // Missing pool → C `cannot open` (rc 1), no stdout.
    expect_fail(
        &ofs(dir, &["get", "compression", "nope/data"]),
        &["get", "compression", "nope/data"],
        1,
        "cannot open 'nope/data': dataset does not exist",
    );

    // C validation order: `-o` → `-s` → `-t` → `--json-int` → property list.
    expect_fail(
        &ofs(
            dir,
            &[
                "get",
                "-o",
                "bogus",
                "-s",
                "bogus",
                "compression",
                "tank/data",
            ],
        ),
        &["get", "-o", "bogus", "-s", "bogus"],
        2,
        "invalid column name 'bogus'",
    );
    expect_fail(
        &ofs(dir, &["get", "--json-int", "bogus", "tank/data"]),
        &["get", "--json-int", "bogus"],
        2,
        "'--json-int' only works with '-j' option",
    );
    expect_fail(
        &ofs(dir, &["get", "-s", "-", "bogus", "tank/data"]),
        &["get", "-s", "-", "bogus"],
        2,
        "invalid source '-'",
    );
    // …and the property gate precedes the dataset resolution.
    expect_fail(
        &ofs(dir, &["get", "bogus", "tank/nope"]),
        &["get", "bogus", "tank/nope"],
        2,
        "bad property list: invalid property 'bogus'",
    );
}
