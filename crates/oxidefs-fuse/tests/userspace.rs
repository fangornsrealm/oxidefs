//! L1 user-space unit-test harness for the in-kernel `ioctl(2)` C-ABI surface
//! (70_PLAN_userspace_kernel_unit_tests.md §5 / G2).
//!
//! This is the "no root, deterministic" leg. It drives the *real*
//! [`oxidefs_server::control::dispatch_control`] — the user-space embodiment of
//! the in-kernel dispatcher that `opool`/`ofs` call today — against a fresh
//! [`FuseContext`] for **every** `IocCmd` in `IocCmd::ALL` (58 rows), and
//! asserts three things per row (70_PLAN §5.2):
//!
//!   1. **errno** — `0` on success, else the positive C-parity `errno`
//!      (`Error::to_errno`). Registered handlers → `0`; the 25 unregistered
//!      arms → `EOPNOTSUPP` (`NotSupported`) at L1 (`ENOTTY` is the C-kernel
//!      L2 bar — see §6 / `replay.sh`).
//!   2. **typed response** (Strategy B) — the handler's JSON fields match the
//!      pinned values, so a `dispatch_control` handler-logic regression (or a
//!      `Nvlist::unpack` / `from_capi` mapping drift) is caught as a
//!      named-field diff, not "the pool is weird".
//!   3. **masked response bytes** (Strategy A) — when a golden `.resp`
//!      fixture is present (emitted by `record.sh`, G3), the response is
//!      decoded and the volatile keys (the `03_PLAN` §3 mask set) zeroed
//!      before the compare, so a wire/layout drift is a one-nvpair diff.
//!
//! # Modes
//!
//! * **default (G2):** assertions only — fully self-contained, no fixtures
//!   required, so `cargo test -p oxidefs-fuse --test userspace` is green from
//!   a clean tree. The Strategy A byte-compare activates automatically once
//!   `tests/userspace-kernel/fixtures/*.resp` exist.
//! * **`USERSPACE_KERNEL_RECORD=1` (G3):** additionally (re)emits the
//!   `fixtures/*.req` / `*.resp` goldens and the `manifest.tsv` index. This is
//!   what `record.sh` sets. The request/response envelopes are the
//!   `cabi_fields::RequestRecord` / `ResponseRecord` wire form (§4.1/§4.2),
//!   with the MVP `src`/`dst` payload carrying the JSON the handlers speak.

use std::path::Path;
use std::path::PathBuf;

use oxidefs_core::cabi_fields::{RequestRecord, ResponseRecord};
use oxidefs_core::Error;
use oxidefs_ioctl::IocCmd;
use oxidefs_server::context::FuseContext;
use oxidefs_server::control::dispatch_control;
use serde_json::{json, Value};

// ─────────────────────────────────────────────────────────────────────
// Shared helpers
// ─────────────────────────────────────────────────────────────────────

/// A valid `zpool create` payload for a single-disk pool named `tank`.
///
/// `PoolCreateParams` deserializes every field, so all of them are supplied
/// (no `#[serde(default)]` on the struct).
const POOL_TANK: &str = r#"{"name":"tank","vdevs":[{"kind":"single","paths":["/dev/sda"],"parity":0,"is_log":false,"is_cache":false}],"force":false,"properties":[],"alt_paths":[]}"#;

const DATASET_TANK_DATA: &str = r#"{"name":"tank/data","type":"Filesystem"}"#;
const EXPORT_TANK: &str = r#"{"name":"tank"}"#;

/// The standard volatile-key mask set (03_PLAN §3 / 70_PLAN §5.3): fields
/// whose value is not meaningful for byte-parity and must be zeroed before
/// compare. Shared verbatim with `mask_compare.py` so L1 and the parity
/// harness notions of "equal" agree.
const MASK_KEYS: &[&str] = &[
    "guid",
    "uuid",
    "hstime",
    "creation_time",
    "hostid",
    "serial",
    "txg",
    "max_txg",
    "scrub_count",
    "last_scrub",
    "path",
];

/// Run a command and flatten the result to `(errno, payload_bytes)` where the
/// errno is `0` on success and `payload` is the handler's JSON string.
fn run(ctx: &FuseContext, cmd: IocCmd, payload: &str) -> (i32, String) {
    match dispatch_control(ctx, cmd, payload) {
        Ok(r) => (0, r.payload),
        Err(e) => (e.to_errno(), String::new()),
    }
}

/// Recursively zero the volatile keys in a JSON value (the §5.3 mask).
fn mask(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if MASK_KEYS.contains(&k.as_str()) {
                    out.insert(k.clone(), Value::Null);
                } else {
                    out.insert(k.clone(), mask(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(mask).collect()),
        other => other.clone(),
    }
}

/// Compare one expected field against the actual. A bare integer expectation
/// against an array means "array length == expected"; anything else is an
/// exact `Value` equality.
fn field_ok(actual: &Value, expected: &Value) -> bool {
    if actual.is_array() && expected.is_u64() {
        return actual.as_array().unwrap().len() as u64 == expected.as_u64().unwrap();
    }
    actual == expected
}

fn json_from_bytes(b: &[u8]) -> Value {
    if b.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(b).unwrap_or(Value::Null)
    }
}

/// The fixtures directory, resolved relative to this crate's manifest dir so
/// it works regardless of the process CWD (70_PLAN §4.3 / conversation note).
fn fixture_dir() -> PathBuf {
    let base = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set under cargo");
    Path::new(&base).join("../../tests/userspace-kernel/fixtures")
}

fn read_golden(name: &str) -> Option<Vec<u8>> {
    std::fs::read(fixture_dir().join(format!("{name}.resp"))).ok()
}

fn in_record_mode() -> bool {
    std::env::var("USERSPACE_KERNEL_RECORD").is_ok_and(|v| v == "1")
}

// ───────────────────────────────────────────────────────────────────
// The 58-row table (one per IocCmd::ALL variant; rows 01–44 in declaration
// order, rows 45–58 are the opool Phase A additions, appended after the
// original 44 for fixture-name stability)
// ─────────────────────────────────────────────────────────────────────

/// A single L1 row: the command, its `zc_name`, the JSON payload, the setup
/// sequence (commands run on a fresh context first), the expected errno, and
/// the pinned response fields.
#[derive(Clone)]
struct Row {
    name: String,
    cmd: IocCmd,
    zc_name: String,
    payload: String,
    setup: Vec<(IocCmd, String)>,
    expected_errno: i32,
    expected: Vec<(&'static str, Value)>,
}

fn row(
    name: &str,
    cmd: IocCmd,
    zc_name: &str,
    payload: &str,
    setup: Vec<(IocCmd, String)>,
    expected_errno: i32,
    expected: Vec<(&'static str, Value)>,
) -> Row {
    Row {
        name: name.to_string(),
        cmd,
        zc_name: zc_name.to_string(),
        payload: payload.to_string(),
        setup,
        expected_errno,
        expected,
    }
}

/// A command that `dispatch_control` does not register → `EOPNOTSUPP`.
fn not_supported(name: &str, cmd: IocCmd) -> Row {
    row(
        name,
        cmd,
        "",
        "{}",
        Vec::new(),
        Error::NotSupported.to_errno(),
        Vec::new(),
    )
}

fn pool_setup() -> Vec<(IocCmd, String)> {
    vec![(IocCmd::PoolCreate, POOL_TANK.to_string())]
}

fn pool_dataset_setup() -> Vec<(IocCmd, String)> {
    let mut v = pool_setup();
    v.push((IocCmd::Create, DATASET_TANK_DATA.to_string()));
    v
}

fn pool_exported_setup() -> Vec<(IocCmd, String)> {
    let mut v = pool_setup();
    v.push((IocCmd::PoolExport, EXPORT_TANK.to_string()));
    v
}

fn all_rows() -> Vec<Row> {
    vec![
        // ── Pool management ──────────────────────────────────────
        row(
            "01_pool_create",
            IocCmd::PoolCreate,
            "tank",
            POOL_TANK,
            Vec::new(),
            0,
            vec![
                ("name", json!("tank")),
                ("state", json!("Active")),
                ("num_vdevs", json!(1)),
            ],
        ),
        row(
            "02_pool_destroy",
            IocCmd::PoolDestroy,
            "tank",
            r#"{"name":"tank"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("destroyed", json!(true))],
        ),
        row(
            "03_pool_import",
            IocCmd::PoolImport,
            "tank",
            r#"{"name":"tank","readonly":false,"force":false,"alt_root":"","hostid":0}"#,
            pool_exported_setup(),
            0,
            vec![
                ("name", json!("tank")),
                ("imported", json!(true)),
                ("readonly", json!(false)),
                ("hostid", json!(0)),
            ],
        ),
        row(
            "04_pool_export",
            IocCmd::PoolExport,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("exported", json!(1))],
        ),
        row(
            "05_pool_configs",
            IocCmd::PoolConfigs,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("vdevs", json!(1))],
        ),
        row(
            "06_pool_stats",
            IocCmd::PoolStats,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("state", json!("Active"))],
        ),
        row(
            "07_pool_tryimport",
            IocCmd::PoolTryImport,
            "",
            r#"{}"#,
            pool_exported_setup(),
            0,
            vec![("readonly", json!(true)), ("candidates", json!(1))],
        ),
        not_supported("08_pool_scan", IocCmd::PoolScan),
        not_supported("09_pool_freeze", IocCmd::PoolFreeze),
        row(
            "10_pool_upgrade",
            IocCmd::PoolUpgrade,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![
                ("name", json!("tank")),
                ("upgraded", json!(true)),
                ("enabled", json!(0)),
            ],
        ),
        not_supported("11_pool_get_history", IocCmd::PoolGetHistory),
        row(
            "12_pool_scrub",
            IocCmd::PoolScrub,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("scrub_started", json!(true))],
        ),
        row(
            "13_pool_set_props",
            IocCmd::PoolSetProps,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("set", json!(true))],
        ),
        row(
            "14_pool_get_props",
            IocCmd::PoolGetProps,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("state", json!("Active"))],
        ),
        // ── Vdev management ──────────────────────────────────────
        row(
            "15_vdev_add",
            IocCmd::VdevAdd,
            "tank",
            r#"{"name":"tank","path":"/dev/sdb"}"#,
            pool_setup(),
            0,
            vec![
                ("name", json!("tank")),
                ("path", json!("/dev/sdb")),
                ("added", json!(true)),
            ],
        ),
        row(
            "16_vdev_remove",
            IocCmd::VdevRemove,
            "tank",
            r#"{"name":"tank","path":"/dev/sdb"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("removed", json!(true))],
        ),
        row(
            "17_vdev_set_state",
            IocCmd::VdevSetState,
            "tank",
            r#"{"name":"tank","state":"online"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("state", json!("online"))],
        ),
        row(
            "18_vdev_attach",
            IocCmd::VdevAttach,
            "tank",
            r#"{"name":"tank","path":"/dev/sdc"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("attached", json!(true))],
        ),
        not_supported("19_vdev_detach", IocCmd::VdevDetach),
        not_supported("20_vdev_set_path", IocCmd::VdevSetPath),
        not_supported("21_vdev_set_fru", IocCmd::VdevSetFru),
        row(
            "22_vdev_get_prop",
            IocCmd::VdevGetProp,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("vdevs", json!(1))],
        ),
        row(
            "23_vdev_get_props",
            IocCmd::VdevGetProps,
            "tank",
            EXPORT_TANK,
            pool_setup(),
            0,
            vec![("vdevs", json!(1))],
        ),
        // ── Dataset / object-set ─────────────────────────────────
        row(
            "24_create",
            IocCmd::Create,
            "tank/data",
            DATASET_TANK_DATA,
            pool_setup(),
            0,
            vec![
                ("name", json!("tank/data")),
                ("type", json!("Filesystem")),
                ("created", json!(true)),
            ],
        ),
        row(
            "25_destroy",
            IocCmd::Destroy,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank/data")), ("destroyed", json!(true))],
        ),
        row(
            "26_rollback",
            IocCmd::Rollback,
            "tank/data@snap",
            r#"{"name":"tank/data@snap"}"#,
            Vec::new(),
            0,
            vec![("rolled_back", json!(true))],
        ),
        row(
            "27_rename",
            IocCmd::Rename,
            "tank/a",
            r#"{"old":"tank/a","new":"tank/b"}"#,
            Vec::new(),
            0,
            vec![("renamed", json!(true))],
        ),
        row(
            "28_clone",
            IocCmd::Clone,
            "tank/clone",
            r#"{"snapshot":"tank/data@snap","clone":"tank/clone"}"#,
            pool_setup(),
            0,
            vec![
                ("snapshot", json!("tank/data@snap")),
                ("clone", json!("tank/clone")),
                ("created", json!(true)),
            ],
        ),
        row(
            "29_snapshot",
            IocCmd::Snapshot,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            pool_setup(),
            0,
            vec![("created", json!(1))],
        ),
        row(
            "30_destroy_snaps",
            IocCmd::DestroySnaps,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            Vec::new(),
            0,
            vec![("snaps_destroyed", json!(true))],
        ),
        not_supported("31_space_snaps", IocCmd::SpaceSnaps),
        row(
            "32_tmp_snapshot",
            IocCmd::TmpSnapshot,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            pool_setup(),
            0,
            vec![("created", json!(1))],
        ),
        row(
            "33_set_prop",
            IocCmd::SetProp,
            "tank/data",
            r#"{"name":"tank/data","property":"compression","value":"on"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank/data")), ("set", json!(true))],
        ),
        row(
            "34_inherit_prop",
            IocCmd::InheritProp,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            Vec::new(),
            0,
            vec![("inherited", json!(true))],
        ),
        row(
            "35_objset_stats",
            IocCmd::ObjsetStats,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            pool_dataset_setup(),
            0,
            vec![("name", json!("tank/data")), ("type", json!("Filesystem"))],
        ),
        not_supported("36_objset_zpl_props", IocCmd::ObjsetZplProps),
        row(
            "37_dataset_list_next",
            IocCmd::DatasetListNext,
            "tank",
            r#"{"pool":"tank"}"#,
            pool_setup(),
            0,
            vec![("datasets", json!(0))],
        ),
        row(
            "38_snapshot_list_next",
            IocCmd::SnapshotListNext,
            "tank/data",
            r#"{"name":"tank/data"}"#,
            pool_dataset_setup(),
            0,
            vec![("snapshots", json!(0))],
        ),
        not_supported("39_obj_to_stats", IocCmd::ObjToStats),
        // ── Send / receive ───────────────────────────────────────
        row(
            "40_send",
            IocCmd::Send,
            "tank/data",
            r#"{"dataset":"tank/data"}"#,
            pool_setup(),
            0,
            vec![("dataset", json!("tank/data")), ("sent", json!(true))],
        ),
        row(
            "41_send_new",
            IocCmd::SendNew,
            "tank/data",
            r#"{"dataset":"tank/data"}"#,
            pool_setup(),
            0,
            vec![("dataset", json!("tank/data")), ("sent", json!(true))],
        ),
        not_supported("42_send_progress", IocCmd::SendProgress),
        not_supported("43_send_space", IocCmd::SendSpace),
        row(
            "44_receive",
            IocCmd::Receive,
            "tank/recv",
            r#"{"target":"tank/recv"}"#,
            pool_setup(),
            0,
            vec![("target", json!("tank/recv")), ("received", json!(true))],
        ),
        // ── opool Phase A additions (all unregistered → EOPNOTSUPP) ──
        not_supported("45_pool_checkpoint", IocCmd::PoolCheckpoint),
        not_supported("46_pool_discard_checkpoint", IocCmd::PoolDiscardCheckpoint),
        not_supported("47_pool_initialize", IocCmd::PoolInitialize),
        not_supported("48_pool_trim", IocCmd::PoolTrim),
        not_supported("49_pool_prefetch", IocCmd::PoolPrefetch),
        row(
            "50_pool_reguid",
            IocCmd::PoolReguid,
            "tank",
            r#"{"name":"tank"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("reguid", json!(true))],
        ),
        row(
            "51_pool_reopen",
            IocCmd::PoolReopen,
            "tank",
            r#"{"name":"tank"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("reopened", json!(true))],
        ),
        row(
            "52_pool_sync",
            IocCmd::PoolSync,
            "tank",
            r#"{"name":"tank"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("synced", json!(true))],
        ),
        not_supported("53_pool_wait", IocCmd::PoolWait),
        not_supported("54_pool_condense", IocCmd::PoolCondense),
        not_supported("55_pool_ddt_prune", IocCmd::PoolDdtPrune),
        not_supported("56_vdev_split", IocCmd::VdevSplit),
        row(
            "57_clear",
            IocCmd::Clear,
            "tank",
            r#"{"name":"tank"}"#,
            pool_setup(),
            0,
            vec![("name", json!("tank")), ("cleared", json!(true))],
        ),
        not_supported("58_error_log", IocCmd::ErrorLog),
    ]
}

// ─────────────────────────────────────────────────────────────────────
// Fixture emission (G3 — used by record.sh)
// ─────────────────────────────────────────────────────────────────────

/// Build the §4.1 request envelope for a row (MVP wire: `src` = JSON payload,
/// no scalar in-fields).
fn build_request(row: &Row) -> Vec<u8> {
    RequestRecord {
        cmd_num: row.cmd.to_u32(),
        name: row.zc_name.clone(),
        flags: 0, // native (JSON) payload, not XDR
        src: row.payload.as_bytes().to_vec(),
        scalars: Vec::new(),
    }
    .encode()
    .expect("encode request record")
}

/// Build the §4.2 response envelope for a row's observed outcome.
fn build_response(row: &Row, errno: i32, payload: &str) -> Vec<u8> {
    ResponseRecord {
        cmd_num: row.cmd.to_u32(),
        flags: 0, // native (JSON) payload, not XDR
        errno,
        dst: payload.as_bytes().to_vec(),
        scalars: Vec::new(),
    }
    .encode()
}

fn write_fixtures(fixtures: &[(Row, i32, String)]) {
    let dir = fixture_dir();
    std::fs::create_dir_all(&dir).expect("create fixtures dir");
    let mut manifest = String::from("fixture\tcmd\tcase\terrno\tcmd_num\n");
    for (row, errno, payload) in fixtures {
        std::fs::write(dir.join(format!("{}.req", row.name)), build_request(row))
            .unwrap_or_else(|e| panic!("write {}.req: {e}", row.name));
        std::fs::write(
            dir.join(format!("{}.resp", row.name)),
            build_response(row, *errno, payload),
        )
        .unwrap_or_else(|e| panic!("write {}.resp: {e}", row.name));
        manifest.push_str(&format!(
            "{}\t{}\t{}\t{}\t0x{:04x}\n",
            row.name,
            row.cmd,
            if *errno == 0 { "positive" } else { "negative" },
            errno,
            row.cmd.to_u32()
        ));
    }
    std::fs::write(dir.join("manifest.tsv"), manifest).expect("write manifest.tsv");
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

/// G2: every one of the 58 `IocCmd::ALL` rows, through the real
/// `dispatch_control`, asserts the C-parity errno + the typed response fields,
/// and (when a golden is present) the masked response bytes.
#[test]
fn l1_dispatch_matrix_all_58() {
    let rows = all_rows();
    assert_eq!(
        rows.len(),
        IocCmd::ALL.len(),
        "one row per IocCmd::ALL variant"
    );

    let record = in_record_mode();
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut fixtures: Vec<(Row, i32, String)> = Vec::new();

    for row in &rows {
        // A fresh context per row keeps each case deterministic and isolated.
        let ctx = FuseContext::new();
        for (cmd, payload) in &row.setup {
            dispatch_control(&ctx, *cmd, payload)
                .unwrap_or_else(|e| panic!("row {} setup {:?} failed: {e}", row.name, cmd));
        }

        let (errno, payload) = run(&ctx, row.cmd, &row.payload);
        let resp = if errno == 0 {
            serde_json::from_str::<Value>(&payload).unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        let mut row_err = String::new();

        // (1) errno — the authoritative C-parity result.
        if errno != row.expected_errno {
            row_err.push_str(&format!(
                "errno: expected {}, got {}\n",
                row.expected_errno, errno
            ));
        }

        // (2) typed response fields (Strategy B).
        if errno == 0 {
            for (key, expected) in &row.expected {
                match resp.get(key) {
                    Some(actual) => {
                        if !field_ok(actual, expected) {
                            row_err.push_str(&format!(
                                "field {key}: expected {expected:?}, got {actual:?}\n"
                            ));
                        }
                    }
                    None => row_err.push_str(&format!("missing field {key}\n")),
                }
            }
        }

        // (3) masked response bytes (Strategy A) vs the committed golden,
        // only when a golden is present (record.sh / G3 emits them).
        if errno == 0 {
            if let Some(golden) = read_golden(&row.name) {
                if let Ok(grec) = ResponseRecord::decode(&golden) {
                    if grec.errno != errno || mask(&json_from_bytes(&grec.dst)) != mask(&resp) {
                        row_err.push_str("golden response byte mismatch (masked)\n");
                    }
                }
            }
        }

        if row_err.is_empty() {
            eprintln!("ok   {name} (errno={errno})", name = row.name);
        } else {
            failures.push((row.name.clone(), row_err));
        }

        if record {
            fixtures.push((row.clone(), errno, payload));
        }
    }

    if record {
        write_fixtures(&fixtures);
    }

    assert!(
        failures.is_empty(),
        "L1 matrix: {} of {} rows failed:\n{}",
        failures.len(),
        rows.len(),
        failures
            .iter()
            .map(|(n, e)| format!("  {n}:\n{e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The 11 unregistered commands report `NotSupported` → `EOPNOTSUPP` at L1
/// (the C-kernel L2 bar is `ENOTTY`; see §6).
#[test]
fn l1_not_supported_commands_report_eopnotsupp() {
    let not_supported = [
        IocCmd::PoolScan,
        IocCmd::PoolFreeze,
        IocCmd::PoolGetHistory,
        IocCmd::SendProgress,
        IocCmd::SendSpace,
        IocCmd::ObjsetZplProps,
        IocCmd::ObjToStats,
        IocCmd::VdevDetach,
        IocCmd::VdevSetPath,
        IocCmd::VdevSetFru,
        IocCmd::SpaceSnaps,
    ];
    let eopnotsupp = Error::NotSupported.to_errno();
    for cmd in not_supported {
        let ctx = FuseContext::new();
        let (errno, _) = run(&ctx, cmd, "{}");
        assert_eq!(errno, eopnotsupp, "{cmd:?} should be EOPNOTSUPP");
    }
}

// ── Negative cases (C-parity errno wording — 70_PLAN §5.2) ─────────────

#[test]
fn neg_pool_create_duplicate_is_eexist() {
    let ctx = FuseContext::new();
    dispatch_control(&ctx, IocCmd::PoolCreate, POOL_TANK).unwrap();
    let (errno, _) = run(&ctx, IocCmd::PoolCreate, POOL_TANK);
    assert_eq!(
        errno,
        Error::AlreadyExists.to_errno(),
        "duplicate pool create should be EEXIST"
    );
}

#[test]
fn neg_pool_destroy_missing_is_enoent() {
    let ctx = FuseContext::new();
    let (errno, _) = run(&ctx, IocCmd::PoolDestroy, r#"{"name":"ghost"}"#);
    assert_eq!(
        errno,
        Error::PoolNotFound.to_errno(),
        "destroy of unknown pool should be ENOENT"
    );
}

#[test]
fn neg_pool_stats_missing_is_enoent() {
    let ctx = FuseContext::new();
    let (errno, _) = run(&ctx, IocCmd::PoolStats, r#"{"name":"ghost"}"#);
    assert_eq!(
        errno,
        Error::PoolNotFound.to_errno(),
        "stats of unknown pool should be ENOENT"
    );
}

#[test]
fn neg_pool_import_missing_is_enoent() {
    let ctx = FuseContext::new();
    let (errno, _) = run(
        &ctx,
        IocCmd::PoolImport,
        r#"{"name":"ghost","readonly":false,"force":false,"alt_root":"","hostid":0}"#,
    );
    assert_eq!(
        errno,
        Error::PoolNotFound.to_errno(),
        "import of unknown pool should be ENOENT"
    );
}

#[test]
fn neg_malformed_json_payload_is_einval() {
    let ctx = FuseContext::new();
    let (errno, _) = run(&ctx, IocCmd::PoolCreate, "{not valid json");
    assert_eq!(
        errno,
        Error::InvalidArgument.to_errno(),
        "malformed JSON payload should be EINVAL"
    );
}

/// The record envelope round-trips: a request/response built here decodes
/// back to the same fields, pinning the §4.1/§4.2 wire layout for the
/// fixtures `record.sh` emits and `replay.sh` feeds to the kernel.
#[test]
fn record_envelope_roundtrip() {
    let rows = all_rows();
    let row = &rows[0];
    let req = build_request(row);
    let decoded_req = RequestRecord::decode(&req).expect("decode request");
    assert_eq!(decoded_req.cmd_num, row.cmd.to_u32());
    assert_eq!(decoded_req.name, row.zc_name);
    assert_eq!(decoded_req.src, row.payload.as_bytes());
    assert!(decoded_req.scalars.is_empty());

    let payload = r#"{"name":"tank","state":"Active"}"#;
    let resp = build_response(row, 0, payload);
    let decoded_resp = ResponseRecord::decode(&resp).expect("decode response");
    assert_eq!(decoded_resp.cmd_num, row.cmd.to_u32());
    assert_eq!(decoded_resp.errno, 0);
    assert_eq!(decoded_resp.dst, payload.as_bytes());
    assert!(decoded_resp.scalars.is_empty());
}
