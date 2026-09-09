//! ABI golden-probe integration test (work item W2/W3 of the K0 MVP-parity
//! plan, `PLAN_mvp_parity.md`).
//!
//! This test is the source of truth that the Rust `#[repr(C)]` mirrors in
//! `oxidefs_core::cabi` are bit-for-bit layout-compatible with the OpenZFS
//! C wire structures.  It works in three layers:
//!
//! 1. **Compile** `abi_probe.c` (a self-contained C file in the same
//!    directory that re-declares the exact field lists of the OpenZFS
//!    structures and prints `sizeof`/`offsetof` as `key=value` lines).
//! 2. **Golden check** — compare the C probe's output to the checked-in
//!    golden file `abi_golden.txt`.  This catches any regression in the C
//!    layout itself (i.e. a divergence between `abi_probe.c` and the real
//!    OpenZFS headers).
//! 3. **Rust mirror check** — compare each `oxidefs_core::cabi` struct's
//!    `std::mem::size_of` and per-field `offset_of` against the C probe's
//!    values.  This is the actual "does our Rust mirror match the wire"
//!    assertion the plan calls for.
//!
//! Regenerate the golden file when the OpenZFS headers legitimately change
//! (e.g. a new field is added to `zfs_cmd_t` in a future release) with:
//!
//! ```sh
//! ABI_GOLDEN_UPDATE=1 cargo test -p oxidefs-core --test abi_test
//! ```

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidefs_core::cabi::{
    DmuObjsetStats, DrrBegin, ZfsCmd, ZfsShare, ZfsStatC, ZinjectRecord, ZioCksum,
};

/// The C source of the probe, relative to the crate's manifest dir.
const PROBE_C_REL: &str = "../../tests/abi/abi_probe.c";
/// The golden file, relative to the crate's manifest dir.
const GOLDEN_REL: &str = "../../tests/abi/abi_golden.txt";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Absolute path to the crate manifest directory for the crate this test
/// links against.  `CARGO_MANIFEST_DIR` is set by cargo for the package
/// being built (the workspace root here, since the test is a
/// workspace-level integration test).
fn manifest_dir() -> PathBuf {
    PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR must be set by cargo when running this test"),
    )
}

/// Path to the C probe source.  Honors the `ABI_PROBE_C` override so the
/// test can be pointed at a different (e.g. freshly-extracted) OpenZFS
/// header-derived probe if needed.
fn probe_c_path() -> PathBuf {
    if let Some(override_path) = env::var_os("ABI_PROBE_C") {
        return PathBuf::from(override_path);
    }
    manifest_dir().join(PROBE_C_REL)
}

/// Path to the golden file.
fn golden_path() -> PathBuf {
    if let Some(override_path) = env::var_os("ABI_GOLDEN_FILE") {
        return PathBuf::from(override_path);
    }
    manifest_dir().join(GOLDEN_REL)
}

/// Find a C compiler on `PATH`.  Tries the common names in priority order:
/// `cc`, `gcc`, `clang`, `cc`.  Honors the `C_COMPILER` environment variable
/// (a convention from the `cc` crate / CMake) if set.
fn find_c_compiler() -> String {
    // 1. Explicit override via env var (C_COMPILER or CC).
    for var in ["C_COMPILER", "CC"] {
        if let Some(val) = env::var_os(var) {
            let val = val.to_string_lossy().to_string();
            if !val.is_empty() {
                return val;
            }
        }
    }

    // 2. Search PATH for known compiler names.
    let path = env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for name in ["cc", "gcc", "clang"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }

    // 3. Fall back to bare `cc` and let the OS decide.
    "cc".to_string()
}

/// Returns `true` if `out` exists and is at least as new as `src`.
/// Used to skip recompilation when the cached binary is still valid.
fn is_fresh(src: &Path, out: &Path) -> bool {
    if !out.exists() {
        return false;
    }
    let out_time = match fs::metadata(out).ok().and_then(|m| m.modified().ok()) {
        Some(t) => t,
        None => return false,
    };
    let src_time = match fs::metadata(src).ok().and_then(|m| m.modified().ok()) {
        Some(t) => t,
        None => return false,
    };
    out_time >= src_time
}

/// Compile `abi_probe.c` into a runnable binary.
///
/// Returns the absolute path to the produced executable.  The 7 test
/// functions in this file run in parallel and each calls `compile_probe()`,
/// so the compile step must be safe against concurrent invocations.  We use
/// two mechanisms:
///
/// 1. **Freshness check** — if the output binary already exists and is newer
///    than the C source, we skip recompilation entirely.  This means only
///    the first test (or a stale cache) pays the compile cost.
///
/// 2. **`flock(2)` lockfile** — if the source is newer than the output (or
///    the output is missing), we acquire an exclusive advisory lock on a
///    sibling `.lock` file before invoking the compiler.  This serialises
///    the compiler invocations so two tests cannot race on the same output
///    path (which would produce `ETXTBSY` / "Text file busy").
fn compile_probe() -> PathBuf {
    let src = probe_c_path();
    assert!(
        src.exists(),
        "ABI probe C source not found at {src:?}. \
         Set ABI_PROBE_C to point at a valid abi_probe.c, or run from a \
         checkout that contains tests/abi/abi_probe.c."
    );

    let out = std::env::temp_dir().join("oxidefs_abi_probe");
    let lock_path = std::env::temp_dir().join("oxidefs_abi_probe.lock");

    // Fast path: binary already exists and is newer than the source.
    // (All 7 parallel tests hit this branch after the first one compiles.)
    if is_fresh(&src, &out) {
        return out;
    }

    // Slow path: acquire an exclusive advisory lock so only one test compiles.
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .unwrap_or_else(|e| panic!("failed to open lock file {lock_path:?}: {e}"));

    // flock(LOCK_EX) — blocking exclusive lock.
    let ret = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    assert!(
        ret == 0,
        "flock(LOCK_EX) failed on {lock_path:?}: {}",
        std::io::Error::last_os_error()
    );

    // Re-check freshness under the lock (another test may have compiled
    // while we were waiting for the lock).
    if !is_fresh(&src, &out) {
        // Discover a C compiler on PATH.  We intentionally avoid the `cc`
        // crate's `Build::get_compiler()` here because that API requires cargo
        // build-script environment variables (OPT_LEVEL, etc.) that are not
        // set when running a test binary.  A simple PATH lookup for the common
        // compiler names is sufficient and portable.
        let compiler = find_c_compiler();

        let mut cmd = std::process::Command::new(&compiler);
        cmd.arg(&src)
            .arg("-o")
            .arg(&out)
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror");
        let status = cmd.status().expect("failed to execute C compiler");
        assert!(status.success(), "C compiler failed to build abi_probe");
    }

    // Release the lock (also released on process exit, but be tidy).
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }

    out
}

/// Run the compiled probe binary and parse its `key=value` stdout into a
/// sorted map.
fn run_probe(binary: &Path) -> BTreeMap<String, u64> {
    let output = Command::new(binary)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute ABI probe {binary:?}: {e}"));
    assert!(
        output.status.success(),
        "ABI probe exited with {}: stderr = {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("probe output is UTF-8");
    let mut metrics = BTreeMap::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("probe produced a malformed line: {line:?}"));
        let value: u64 = value
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("probe value for {key:?} is not an integer: {e}"));
        metrics.insert(key.trim().to_string(), value);
    }
    assert!(
        !metrics.is_empty(),
        "probe produced no metrics; stdout was: {stdout}"
    );
    metrics
}

/// Byte offset of a field within its containing struct, computed the same
/// way the `cabi.rs` unit tests do it (pointer arithmetic on a live value).
fn offset_of<T, F>(t: &T, f: &F) -> u64
where
    T: Sized,
    F: Sized,
{
    ((f as *const F as usize) - (t as *const T as usize)) as u64
}

/// Format a single mismatch for the final panic message.
fn mismatch(label: &str, rust: u64, c: u64) -> String {
    format!(
        "{label}: rust = {rust}  c  = {c}  (diff = {})",
        rust as i64 - c as i64
    )
}

/// Assert that a set of (label, rust_value, c_value) triples are all equal,
/// panicking with every mismatch listed (rather than stopping at the first)
/// so a single test failure surfaces the full layout drift.
fn assert_layout(table: &[(String, u64, u64)], what: &str) {
    let failures: Vec<String> = table
        .iter()
        .filter(|(_, rust, c)| rust != c)
        .map(|(label, rust, c)| mismatch(label, *rust, *c))
        .collect();
    if !failures.is_empty() {
        let report = failures.join("\n");
        panic!("Rust cabi mirror does not match the OpenZFS C layout for {what}:\n{report}");
    }
}

// ---------------------------------------------------------------------------
// Golden-file management
// ---------------------------------------------------------------------------

/// Read (or, in update mode, (re)write) the golden file and return the
/// expected C metrics.
fn load_or_update_golden(c_metrics: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    let golden = golden_path();
    let update = env::var_os("ABI_GOLDEN_UPDATE")
        .map(|v| v != "0")
        .unwrap_or(false);

    if update {
        let mut text =
            String::from("# ABI golden file — C sizeof/offsetof for the ZFS wire structs.\n");
        text.push_str(
            "# Regenerated with: ABI_GOLDEN_UPDATE=1 cargo test -p oxidefs-core --test abi_test\n",
        );
        text.push_str("# Keys must match the `printf` lines in abi_probe.c.\n");
        for (k, v) in c_metrics {
            text.push_str(&format!("{k}={v}\n"));
        }
        fs::write(&golden, text)
            .unwrap_or_else(|e| panic!("failed to write golden file {golden:?}: {e}"));
        eprintln!("wrote ABI golden file to {golden:?}");
        return c_metrics.clone();
    }

    let body = fs::read_to_string(&golden).unwrap_or_else(|e| {
        panic!(
            "ABI golden file not found at {golden:?} ({e}). \
             Generate it with: ABI_GOLDEN_UPDATE=1 cargo test -p oxidefs-core --test abi_test"
        )
    });

    let mut expected = BTreeMap::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("malformed golden line: {line:?}"));
        expected.insert(
            key.trim().to_string(),
            value
                .trim()
                .parse()
                .expect("golden value must be an integer"),
        );
    }
    expected
}

/// Layer 2: the C probe's numbers must agree with the checked-in golden.
/// This is what would catch `abi_probe.c` itself drifting from the real
/// OpenZFS headers.
fn check_c_matches_golden(c_metrics: &BTreeMap<String, u64>) {
    let golden = load_or_update_golden(c_metrics);

    let mut failures: Vec<String> = Vec::new();
    for (key, c_value) in c_metrics {
        match golden.get(key) {
            Some(expected) if expected != c_value => {
                failures.push(mismatch(&format!("golden[{key}]"), *c_value, *expected));
            }
            None => failures.push(format!(
                "c probe produced {key} that is missing from the golden file"
            )),
            Some(_) => {}
        }
    }
    // Also flag golden keys the probe no longer emits (removed metrics).
    for key in golden.keys() {
        if !c_metrics.contains_key(key) {
            failures.push(format!(
                "golden file has key {key} that the C probe no longer emits"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "C probe disagrees with the ABI golden file:\n{}",
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Layer 3: Rust cabi mirrors vs. C probe
// ---------------------------------------------------------------------------

/// `zfs_cmd_t` — the primary ioctl(2) wire structure.  This is the one whose
/// size is pinned by the C `_Static_assert` in `sys/zfs_ioctl.h` and by the
/// `(MAXPATHLEN*3) + MAXNAMELEN + 1200` formula.
#[test]
fn zfs_cmd_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let cmd = ZfsCmd::new("probe");

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZfsCmd)".into(),
        std::mem::size_of::<ZfsCmd>() as u64,
        c["sizeof_zfs_cmd_t"],
    ));
    table.push((
        "offset_of(zc_name)".into(),
        offset_of(&cmd, &cmd.zc_name),
        c["zfs_cmd_zc_name"],
    ));
    table.push((
        "offset_of(zc_nvlist_src)".into(),
        offset_of(&cmd, &cmd.zc_nvlist_src),
        c["zfs_cmd_zc_nvlist_src"],
    ));
    table.push((
        "offset_of(zc_nvlist_dst)".into(),
        offset_of(&cmd, &cmd.zc_nvlist_dst),
        c["zfs_cmd_zc_nvlist_dst"],
    ));
    table.push((
        "offset_of(zc_cookie)".into(),
        offset_of(&cmd, &cmd.zc_cookie),
        c["zfs_cmd_zc_cookie"],
    ));
    table.push((
        "offset_of(zc_obj)".into(),
        offset_of(&cmd, &cmd.zc_obj),
        c["zfs_cmd_zc_obj"],
    ));
    table.push((
        "offset_of(zc_objset_stats)".into(),
        offset_of(&cmd, &cmd.zc_objset_stats),
        c["zfs_cmd_zc_objset_stats"],
    ));
    table.push((
        "offset_of(zc_begin_record)".into(),
        offset_of(&cmd, &cmd.zc_begin_record),
        c["zfs_cmd_zc_begin_record"],
    ));
    table.push((
        "offset_of(zc_sendobj)".into(),
        offset_of(&cmd, &cmd.zc_sendobj),
        c["zfs_cmd_zc_sendobj"],
    ));
    table.push((
        "offset_of(zc_zoneid)".into(),
        offset_of(&cmd, &cmd.zc_zoneid),
        c["zfs_cmd_zc_zoneid"],
    ));

    assert_layout(&table, "zfs_cmd_t / ZfsCmd");
}

/// `dmu_objset_stats_t` — fast objset statistics returned by the kernel.
#[test]
fn dmu_objset_stats_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let s = DmuObjsetStats {
        dds_num_clones: 0,
        dds_creation_txg: 0,
        dds_guid: 0,
        dds_type: 0,
        dds_is_snapshot: 0,
        dds_inconsistent: 0,
        dds_redacted: 0,
        dds_origin: [0u8; 256].map(|_| 0),
        dds_flags: 0,
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DmuObjsetStats)".into(),
        std::mem::size_of::<DmuObjsetStats>() as u64,
        c["sizeof_dmu_objset_stats_t"],
    ));
    table.push((
        "offset_of(dds_origin)".into(),
        offset_of(&s, &s.dds_origin),
        c["dmu_objset_stats_dds_origin"],
    ));

    assert_layout(&table, "dmu_objset_stats_t / DmuObjsetStats");
}

/// `struct drr_begin` — first record of a raw send stream.
#[test]
fn drr_begin_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let b = DrrBegin {
        drr_magic: 0,
        drr_versioninfo: 0,
        drr_creation_time: 0,
        drr_type: 0,
        drr_flags: 0,
        drr_toguid: 0,
        drr_fromguid: 0,
        drr_toname: [0u8; 256].map(|_| 0),
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrBegin)".into(),
        std::mem::size_of::<DrrBegin>() as u64,
        c["sizeof_drr_begin"],
    ));
    table.push((
        "offset_of(drr_toname)".into(),
        offset_of(&b, &b.drr_toname),
        c["drr_begin_drr_toname"],
    ));

    assert_layout(&table, "struct drr_begin / DrrBegin");
}

/// `zio_cksum_t` — 256-bit checksum used throughout the send-stream records.
#[test]
fn zio_cksum_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let _k = ZioCksum { zc_word: [0u64; 4] };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZioCksum)".into(),
        std::mem::size_of::<ZioCksum>() as u64,
        c["sizeof_zio_cksum_t"],
    ));

    assert_layout(&table, "zio_cksum_t / ZioCksum");
}

/// `zfs_share_t` — NFS/SMB share metadata embedded in `zfs_cmd_t`.
#[test]
fn zfs_share_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let sh = ZfsShare {
        z_exportdata: 0,
        z_sharedata: 0,
        z_sharetype: 0,
        z_sharemax: 0,
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZfsShare)".into(),
        std::mem::size_of::<ZfsShare>() as u64,
        c["sizeof_zfs_share_t"],
    ));
    table.push((
        "offset_of(z_sharetype)".into(),
        offset_of(&sh, &sh.z_sharetype),
        c["sizeof_zfs_share_t"] - 16,
    ));

    assert_layout(&table, "zfs_share_t / ZfsShare");
}

/// `zinject_record_t` — fault-injection record embedded in `zfs_cmd_t`.
#[test]
fn zinject_record_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let _zi = ZinjectRecord {
        zi_objset: 0,
        zi_object: 0,
        zi_start: 0,
        zi_end: 0,
        zi_guid: 0,
        zi_level: 0,
        zi_error: 0,
        zi_type: 0,
        zi_freq: 0,
        zi_failfast: 0,
        zi_func: [0u8; 256].map(|_| 0),
        zi_iotype: 0,
        zi_duration: 0,
        zi_timer: 0,
        zi_nlanes: 0,
        zi_cmd: 0,
        zi_dvas: 0,
        zi_match_count: 0,
        zi_inject_count: 0,
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZinjectRecord)".into(),
        std::mem::size_of::<ZinjectRecord>() as u64,
        c["sizeof_zinject_record_t"],
    ));

    assert_layout(&table, "zinject_record_t / ZinjectRecord");
}

/// `zfs_stat_t` — zpl-level stats embedded in `zfs_cmd_t.zc_stat`.
#[test]
fn zfs_stat_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let _st = ZfsStatC {
        zs_gen: 0,
        zs_mode: 0,
        zs_links: 0,
        zs_ctime: [0, 0],
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZfsStatC)".into(),
        std::mem::size_of::<ZfsStatC>() as u64,
        c["sizeof_zfs_stat_t"],
    ));

    assert_layout(&table, "zfs_stat_t / ZfsStatC");
}
