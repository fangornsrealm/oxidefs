//! ABI golden-probe integration test (K6-1, `61_PLAN_K6.md` §2.1).
//!
//! This test is the source of truth that the Rust `#[repr(C)]` mirrors in
//! `oxidefs_core::cabi` are bit-for-bit layout-compatible with the OpenZFS
//! C wire structures.  It works in three layers:
//!
//! 1. **Compile** `abi_probe.c` (in the same directory) **against the real
//!    OpenZFS headers** — `sys/zfs_ioctl.h` and its include chain
//!    (`sys/dmu.h`, `sys/zio.h`, `sys/spa_checksum.h`, `sys/ddt.h`, …).
//!    The probe prints `sizeof`/`offsetof` as `key=value` lines and carries
//!    `_Static_assert`s that hard-fail on framing divergence (e.g. the
//!    cumulative checksum must be the last 32 bytes of the 312-byte record).
//! 2. **Golden check** — compare the C probe's output to the checked-in
//!    golden file `abi_golden.txt`.  This pins the *real header* layout, so
//!    any change to the OpenZFS headers (or the platform ABI) fails the
//!    test until the golden is deliberately regenerated.
//! 3. **Rust mirror check** — compare each `oxidefs_core::cabi` struct's
//!    `std::mem::size_of` and per-field `offset_of` against the C probe's
//!    values.  This is the actual "does our Rust mirror match the wire"
//!    assertion the plan calls for.
//!
//! The OpenZFS include tree defaults to the sibling of this project
//! (`<manifest_dir>/../../..` — the OpenZFS 2.4.4 source tree that this
//! repository sits in).  Override the tree root with:
//!
//! * `ABI_ZFS_ROOT` — checked first;
//! * `ABI_ZFS_INCLUDE` — checked second (same meaning: the tree root).
//!
//! The compiler receives these include directories:
//!
//! ```text
//! -I <root>/lib/libspl/include           (Illumos shims: sys/cred.h, …)
//! -I <root>/lib/libspl/include/os/linux
//! -I <root>/include
//! -I <root>/include/os/linux
//! ```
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
    dmu_get_featureflags, dmu_get_stream_hdrtype, dmu_set_featureflags, dmu_set_stream_hdrtype,
    dmu_stream_supported, drr_object_payload_size, drr_spill_payload_size, drr_write_payload_size,
    DdtKey, DmuObjsetStats, DmuReplayRecord, DrrBegin, DrrChecksum, DrrEnd, DrrFree,
    DrrFreeobjects, DrrObject, DrrObjectRange, DrrRedact, DrrSpill, DrrWrite, DrrWriteByref,
    DrrWriteEmbedded, ZfsCmd, ZfsShare, ZfsStatC, ZinjectRecord, ZioCksum,
    DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_DEDUP, DMU_BACKUP_FEATURE_DEDUPPROPS,
    DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_HOLDS, DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    DMU_BACKUP_FEATURE_LARGE_DNODE, DMU_BACKUP_FEATURE_LARGE_MICROZAP, DMU_BACKUP_FEATURE_LONGNAME,
    DMU_BACKUP_FEATURE_LZ4, DMU_BACKUP_FEATURE_MASK, DMU_BACKUP_FEATURE_RAW,
    DMU_BACKUP_FEATURE_REDACTED, DMU_BACKUP_FEATURE_RESUMING, DMU_BACKUP_FEATURE_SA_SPILL,
    DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS, DMU_BACKUP_FEATURE_ZSTD, DMU_BACKUP_MAGIC,
    DMU_COMPOUNDSTREAM, DMU_SUBSTREAM, DRR_BEGIN, DRR_CHECKSUM_DEDUP, DRR_END, DRR_FLAG_CI_DATA,
    DRR_FLAG_CLONE, DRR_FLAG_FREERECORDS, DRR_FLAG_SPILL_BLOCK, DRR_FREE, DRR_FREEOBJECTS,
    DRR_NUMTYPES, DRR_OBJECT, DRR_OBJECT_RANGE, DRR_OBJECT_SPILL, DRR_RAW_BYTESWAP, DRR_REDACT,
    DRR_SPILL, DRR_SPILL_UNMODIFIED, DRR_WRITE, DRR_WRITE_BYREF, DRR_WRITE_EMBEDDED, MAXNAMELEN,
    ZFS_SEND_RESUME_TOKEN_VERSION,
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
/// being built (here: `oxidefs/crates/oxidefs-core`, since the test is
/// declared in that crate's `Cargo.toml`).
fn manifest_dir() -> PathBuf {
    PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR must be set by cargo when running this test"),
    )
}

/// Path to the C probe source.  Honors the `ABI_PROBE_C` override so the
/// test can be pointed at a different probe source if needed.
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

/// Root of the OpenZFS source tree — the directory containing
/// `include/sys/zfs_ioctl.h`, `include/os/linux/`, and
/// `lib/libspl/include/…`.
///
/// Resolution order: `ABI_ZFS_ROOT` → `ABI_ZFS_INCLUDE` →
/// `<manifest_dir>/../../..` (the sibling OpenZFS tree).
fn zfs_root() -> PathBuf {
    for var in ["ABI_ZFS_ROOT", "ABI_ZFS_INCLUDE"] {
        if let Some(val) = env::var_os(var) {
            let p = PathBuf::from(val);
            if !p.as_os_str().is_empty() {
                return p;
            }
        }
    }
    manifest_dir().join("../../..")
}

/// The four include directories the probe needs: the libspl shims (which
/// ship the "Illumos" headers like `sys/cred.h` under
/// `lib/libspl/include`) first, then the OpenZFS headers proper.
///
/// Asserts that the tree actually looks like an OpenZFS source checkout,
/// with a message pointing at the env-var overrides.
fn zfs_include_dirs() -> Vec<PathBuf> {
    let root = zfs_root();
    let marker = root.join("include/sys/zfs_ioctl.h");
    assert!(
        marker.is_file(),
        "OpenZFS header not found at {marker:?}. The ABI test compiles the \
         REAL OpenZFS headers as its oracle (abi_probe.c #includes \
         <sys/zfs_ioctl.h>). Point ABI_ZFS_ROOT (or ABI_ZFS_INCLUDE) at an \
         OpenZFS source tree containing include/sys/zfs_ioctl.h; the \
         default tree root {root:?} does not contain it."
    );
    vec![
        root.join("lib/libspl/include"),
        root.join("lib/libspl/include/os/linux"),
        root.join("include"),
        root.join("include/os/linux"),
    ]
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
/// Returns the absolute path to the produced executable.  The test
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
///
/// The real OpenZFS include directories (see [`zfs_include_dirs`]) are
/// passed as `-I` flags, so the probe compiles the genuine headers — they,
/// not any Rust or C re-declaration, are the oracle.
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
    // (All parallel tests hit this branch after the first one compiles.)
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
        cmd.arg(&src).arg("-o").arg(&out);
        for dir in zfs_include_dirs() {
            cmd.arg("-I").arg(&dir);
        }
        cmd.arg("-std=c11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror");
        let status = cmd.status().expect("failed to execute C compiler");
        assert!(
            status.success(),
            "C compiler failed to build abi_probe (missing include dir? \
             check the ABI_ZFS_ROOT/ABI_ZFS_INCLUDE overrides)"
        );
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

/// `struct drr_begin` — first record of a raw send stream.  All 8 fields.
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
        drr_toname: [0u8; MAXNAMELEN].map(|_| 0),
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrBegin)".into(),
        std::mem::size_of::<DrrBegin>() as u64,
        c["sizeof_drr_begin"],
    ));
    table.push((
        "offset_of(drr_magic)".into(),
        offset_of(&b, &b.drr_magic),
        c["drr_begin_drr_magic"],
    ));
    table.push((
        "offset_of(drr_versioninfo)".into(),
        offset_of(&b, &b.drr_versioninfo),
        c["drr_begin_drr_versioninfo"],
    ));
    table.push((
        "offset_of(drr_creation_time)".into(),
        offset_of(&b, &b.drr_creation_time),
        c["drr_begin_drr_creation_time"],
    ));
    table.push((
        "offset_of(drr_type)".into(),
        offset_of(&b, &b.drr_type),
        c["drr_begin_drr_type"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&b, &b.drr_flags),
        c["drr_begin_drr_flags"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&b, &b.drr_toguid),
        c["drr_begin_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_fromguid)".into(),
        offset_of(&b, &b.drr_fromguid),
        c["drr_begin_drr_fromguid"],
    ));
    table.push((
        "offset_of(drr_toname)".into(),
        offset_of(&b, &b.drr_toname),
        c["drr_begin_drr_toname"],
    ));

    assert_layout(&table, "struct drr_begin / DrrBegin");
}

/// `zio_cksum_t` (256-bit checksum) and `ddt_key_t` (checksum + prop) —
/// supporting types used throughout the send-stream records.
#[test]
fn zio_cksum_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(ZioCksum)".into(),
        std::mem::size_of::<ZioCksum>() as u64,
        c["sizeof_zio_cksum_t"],
    ));
    table.push((
        "sizeof(DdtKey)".into(),
        std::mem::size_of::<DdtKey>() as u64,
        c["sizeof_ddt_key_t"],
    ));

    assert_layout(&table, "zio_cksum_t / ZioCksum, ddt_key_t / DdtKey");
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
        zi_func: [0u8; MAXNAMELEN].map(|_| 0),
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

/// `dmu_replay_record_t` — the 312-byte record framing: `drr_type` (u32),
/// `drr_payloadlen` (u32), and the 304-byte union.  The cumulative
/// fletcher-4 checksum sits in the last 32 bytes of the union
/// (offset `CHECKSUM_OFFSET`).
#[test]
fn dmu_replay_record_t_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let r = DmuReplayRecord {
        drr_type: 0,
        drr_payloadlen: 0,
        drr_u: [0u8; DmuReplayRecord::UNION_SIZE],
    };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DmuReplayRecord)".into(),
        std::mem::size_of::<DmuReplayRecord>() as u64,
        c["sizeof_dmu_replay_record_t"],
    ));
    table.push((
        "offset_of(drr_type)".into(),
        offset_of(&r, &r.drr_type),
        c["dmu_replay_drr_type"],
    ));
    table.push((
        "offset_of(drr_payloadlen)".into(),
        offset_of(&r, &r.drr_payloadlen),
        c["dmu_replay_drr_payloadlen"],
    ));
    table.push((
        "offset_of(drr_u)".into(),
        offset_of(&r, &r.drr_u),
        c["dmu_replay_drr_u"],
    ));
    // The probe reports the record-absolute tail offset (drr_u base +
    // union-relative CHECKSUM_OFFSET = 8 + 272 = 280).
    table.push((
        "8 + CHECKSUM_OFFSET (record-absolute tail)".into(),
        offset_of(&r, &r.drr_u) as u64 + DmuReplayRecord::CHECKSUM_OFFSET as u64,
        c["dmu_replay_cksum_tail"],
    ));

    assert_layout(&table, "dmu_replay_record_t / DmuReplayRecord");

    // Internal framing invariants (also _Static_assert'd on the C side).
    assert_eq!(DmuReplayRecord::UNION_SIZE, 304);
    assert_eq!(DmuReplayRecord::SIZE, DmuReplayRecord::UNION_SIZE + 8);
    assert_eq!(
        DmuReplayRecord::CHECKSUM_OFFSET,
        DmuReplayRecord::UNION_SIZE - 32
    );
    assert_eq!(
        DmuReplayRecord::SIZE - 32,
        8 + DmuReplayRecord::CHECKSUM_OFFSET
    );
}

/// `struct drr_end` — the final record of a raw send stream.
#[test]
fn drr_end_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let e = unsafe { std::mem::zeroed::<DrrEnd>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrEnd)".into(),
        std::mem::size_of::<DrrEnd>() as u64,
        c["sizeof_drr_end"],
    ));
    table.push((
        "offset_of(drr_checksum)".into(),
        offset_of(&e, &e.drr_checksum),
        c["drr_end_drr_checksum"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&e, &e.drr_toguid),
        c["drr_end_drr_toguid"],
    ));

    assert_layout(&table, "struct drr_end / DrrEnd");
}

/// `struct drr_object` — describe an object (dnode) being replayed.
#[test]
fn drr_object_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let o = unsafe { std::mem::zeroed::<DrrObject>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrObject)".into(),
        std::mem::size_of::<DrrObject>() as u64,
        c["sizeof_drr_object"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&o, &o.drr_object),
        c["drr_object_drr_object"],
    ));
    table.push((
        "offset_of(drr_type)".into(),
        offset_of(&o, &o.drr_type),
        c["drr_object_drr_type"],
    ));
    table.push((
        "offset_of(drr_bonustype)".into(),
        offset_of(&o, &o.drr_bonustype),
        c["drr_object_drr_bonustype"],
    ));
    table.push((
        "offset_of(drr_blksz)".into(),
        offset_of(&o, &o.drr_blksz),
        c["drr_object_drr_blksz"],
    ));
    table.push((
        "offset_of(drr_bonuslen)".into(),
        offset_of(&o, &o.drr_bonuslen),
        c["drr_object_drr_bonuslen"],
    ));
    table.push((
        "offset_of(drr_checksumtype)".into(),
        offset_of(&o, &o.drr_checksumtype),
        c["drr_object_drr_checksumtype"],
    ));
    table.push((
        "offset_of(drr_compress)".into(),
        offset_of(&o, &o.drr_compress),
        c["drr_object_drr_compress"],
    ));
    table.push((
        "offset_of(drr_dn_slots)".into(),
        offset_of(&o, &o.drr_dn_slots),
        c["drr_object_drr_dn_slots"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&o, &o.drr_flags),
        c["drr_object_drr_flags"],
    ));
    table.push((
        "offset_of(drr_raw_bonuslen)".into(),
        offset_of(&o, &o.drr_raw_bonuslen),
        c["drr_object_drr_raw_bonuslen"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&o, &o.drr_toguid),
        c["drr_object_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_indblkshift)".into(),
        offset_of(&o, &o.drr_indblkshift),
        c["drr_object_drr_indblkshift"],
    ));
    table.push((
        "offset_of(drr_nlevels)".into(),
        offset_of(&o, &o.drr_nlevels),
        c["drr_object_drr_nlevels"],
    ));
    table.push((
        "offset_of(drr_nblkptr)".into(),
        offset_of(&o, &o.drr_nblkptr),
        c["drr_object_drr_nblkptr"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&o, &o.drr_pad),
        c["drr_object_drr_pad"],
    ));
    table.push((
        "offset_of(drr_maxblkid)".into(),
        offset_of(&o, &o.drr_maxblkid),
        c["drr_object_drr_maxblkid"],
    ));

    assert_layout(&table, "struct drr_object / DrrObject");
}

/// `struct drr_freeobjects` — free a range of objects.
#[test]
fn drr_freeobjects_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let f = unsafe { std::mem::zeroed::<DrrFreeobjects>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrFreeobjects)".into(),
        std::mem::size_of::<DrrFreeobjects>() as u64,
        c["sizeof_drr_freeobjects"],
    ));
    table.push((
        "offset_of(drr_firstobj)".into(),
        offset_of(&f, &f.drr_firstobj),
        c["drr_freeobjects_drr_firstobj"],
    ));
    table.push((
        "offset_of(drr_numobjs)".into(),
        offset_of(&f, &f.drr_numobjs),
        c["drr_freeobjects_drr_numobjs"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&f, &f.drr_toguid),
        c["drr_freeobjects_drr_toguid"],
    ));

    assert_layout(&table, "struct drr_freeobjects / DrrFreeobjects");
}

/// `struct drr_write` — write a data block.
#[test]
fn drr_write_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let w = unsafe { std::mem::zeroed::<DrrWrite>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrWrite)".into(),
        std::mem::size_of::<DrrWrite>() as u64,
        c["sizeof_drr_write"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&w, &w.drr_object),
        c["drr_write_drr_object"],
    ));
    table.push((
        "offset_of(drr_type)".into(),
        offset_of(&w, &w.drr_type),
        c["drr_write_drr_type"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&w, &w.drr_pad),
        c["drr_write_drr_pad"],
    ));
    table.push((
        "offset_of(drr_offset)".into(),
        offset_of(&w, &w.drr_offset),
        c["drr_write_drr_offset"],
    ));
    table.push((
        "offset_of(drr_logical_size)".into(),
        offset_of(&w, &w.drr_logical_size),
        c["drr_write_drr_logical_size"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&w, &w.drr_toguid),
        c["drr_write_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_checksumtype)".into(),
        offset_of(&w, &w.drr_checksumtype),
        c["drr_write_drr_checksumtype"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&w, &w.drr_flags),
        c["drr_write_drr_flags"],
    ));
    table.push((
        "offset_of(drr_compressiontype)".into(),
        offset_of(&w, &w.drr_compressiontype),
        c["drr_write_drr_compressiontype"],
    ));
    table.push((
        "offset_of(drr_pad2)".into(),
        offset_of(&w, &w.drr_pad2),
        c["drr_write_drr_pad2"],
    ));
    table.push((
        "offset_of(drr_key)".into(),
        offset_of(&w, &w.drr_key),
        c["drr_write_drr_key"],
    ));
    table.push((
        "offset_of(drr_compressed_size)".into(),
        offset_of(&w, &w.drr_compressed_size),
        c["drr_write_drr_compressed_size"],
    ));
    table.push((
        "offset_of(drr_salt)".into(),
        offset_of(&w, &w.drr_salt),
        c["drr_write_drr_salt"],
    ));
    table.push((
        "offset_of(drr_iv)".into(),
        offset_of(&w, &w.drr_iv),
        c["drr_write_drr_iv"],
    ));
    table.push((
        "offset_of(drr_mac)".into(),
        offset_of(&w, &w.drr_mac),
        c["drr_write_drr_mac"],
    ));

    assert_layout(&table, "struct drr_write / DrrWrite");
}

/// `struct drr_free` — free a byte range within an object.
#[test]
fn drr_free_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let f = unsafe { std::mem::zeroed::<DrrFree>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrFree)".into(),
        std::mem::size_of::<DrrFree>() as u64,
        c["sizeof_drr_free"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&f, &f.drr_object),
        c["drr_free_drr_object"],
    ));
    table.push((
        "offset_of(drr_offset)".into(),
        offset_of(&f, &f.drr_offset),
        c["drr_free_drr_offset"],
    ));
    table.push((
        "offset_of(drr_length)".into(),
        offset_of(&f, &f.drr_length),
        c["drr_free_drr_length"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&f, &f.drr_toguid),
        c["drr_free_drr_toguid"],
    ));

    assert_layout(&table, "struct drr_free / DrrFree");
}

/// `struct drr_write_byref` — write a block by referencing a prior copy.
#[test]
fn drr_write_byref_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let b = unsafe { std::mem::zeroed::<DrrWriteByref>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrWriteByref)".into(),
        std::mem::size_of::<DrrWriteByref>() as u64,
        c["sizeof_drr_write_byref"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&b, &b.drr_object),
        c["drr_write_byref_drr_object"],
    ));
    table.push((
        "offset_of(drr_offset)".into(),
        offset_of(&b, &b.drr_offset),
        c["drr_write_byref_drr_offset"],
    ));
    table.push((
        "offset_of(drr_length)".into(),
        offset_of(&b, &b.drr_length),
        c["drr_write_byref_drr_length"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&b, &b.drr_toguid),
        c["drr_write_byref_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_refguid)".into(),
        offset_of(&b, &b.drr_refguid),
        c["drr_write_byref_drr_refguid"],
    ));
    table.push((
        "offset_of(drr_refobject)".into(),
        offset_of(&b, &b.drr_refobject),
        c["drr_write_byref_drr_refobject"],
    ));
    table.push((
        "offset_of(drr_refoffset)".into(),
        offset_of(&b, &b.drr_refoffset),
        c["drr_write_byref_drr_refoffset"],
    ));
    table.push((
        "offset_of(drr_checksumtype)".into(),
        offset_of(&b, &b.drr_checksumtype),
        c["drr_write_byref_drr_checksumtype"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&b, &b.drr_flags),
        c["drr_write_byref_drr_flags"],
    ));
    table.push((
        "offset_of(drr_pad2)".into(),
        offset_of(&b, &b.drr_pad2),
        c["drr_write_byref_drr_pad2"],
    ));
    table.push((
        "offset_of(drr_key)".into(),
        offset_of(&b, &b.drr_key),
        c["drr_write_byref_drr_key"],
    ));

    assert_layout(&table, "struct drr_write_byref / DrrWriteByref");
}

/// `struct drr_spill` — write a spill block.
#[test]
fn drr_spill_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let s = unsafe { std::mem::zeroed::<DrrSpill>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrSpill)".into(),
        std::mem::size_of::<DrrSpill>() as u64,
        c["sizeof_drr_spill"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&s, &s.drr_object),
        c["drr_spill_drr_object"],
    ));
    table.push((
        "offset_of(drr_length)".into(),
        offset_of(&s, &s.drr_length),
        c["drr_spill_drr_length"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&s, &s.drr_toguid),
        c["drr_spill_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&s, &s.drr_flags),
        c["drr_spill_drr_flags"],
    ));
    table.push((
        "offset_of(drr_compressiontype)".into(),
        offset_of(&s, &s.drr_compressiontype),
        c["drr_spill_drr_compressiontype"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&s, &s.drr_pad),
        c["drr_spill_drr_pad"],
    ));
    table.push((
        "offset_of(drr_compressed_size)".into(),
        offset_of(&s, &s.drr_compressed_size),
        c["drr_spill_drr_compressed_size"],
    ));
    table.push((
        "offset_of(drr_salt)".into(),
        offset_of(&s, &s.drr_salt),
        c["drr_spill_drr_salt"],
    ));
    table.push((
        "offset_of(drr_iv)".into(),
        offset_of(&s, &s.drr_iv),
        c["drr_spill_drr_iv"],
    ));
    table.push((
        "offset_of(drr_mac)".into(),
        offset_of(&s, &s.drr_mac),
        c["drr_spill_drr_mac"],
    ));
    table.push((
        "offset_of(drr_type)".into(),
        offset_of(&s, &s.drr_type),
        c["drr_spill_drr_type"],
    ));

    assert_layout(&table, "struct drr_spill / DrrSpill");
}

/// `struct drr_write_embedded` — write an embedded (in-object) block.
#[test]
fn drr_write_embedded_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let e = unsafe { std::mem::zeroed::<DrrWriteEmbedded>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrWriteEmbedded)".into(),
        std::mem::size_of::<DrrWriteEmbedded>() as u64,
        c["sizeof_drr_write_embedded"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&e, &e.drr_object),
        c["drr_write_embedded_drr_object"],
    ));
    table.push((
        "offset_of(drr_offset)".into(),
        offset_of(&e, &e.drr_offset),
        c["drr_write_embedded_drr_offset"],
    ));
    table.push((
        "offset_of(drr_length)".into(),
        offset_of(&e, &e.drr_length),
        c["drr_write_embedded_drr_length"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&e, &e.drr_toguid),
        c["drr_write_embedded_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_compression)".into(),
        offset_of(&e, &e.drr_compression),
        c["drr_write_embedded_drr_compression"],
    ));
    table.push((
        "offset_of(drr_etype)".into(),
        offset_of(&e, &e.drr_etype),
        c["drr_write_embedded_drr_etype"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&e, &e.drr_pad),
        c["drr_write_embedded_drr_pad"],
    ));
    table.push((
        "offset_of(drr_lsize)".into(),
        offset_of(&e, &e.drr_lsize),
        c["drr_write_embedded_drr_lsize"],
    ));
    table.push((
        "offset_of(drr_psize)".into(),
        offset_of(&e, &e.drr_psize),
        c["drr_write_embedded_drr_psize"],
    ));

    assert_layout(&table, "struct drr_write_embedded / DrrWriteEmbedded");
}

/// `struct drr_object_range` — free/allocate a range of objects in bulk.
#[test]
fn drr_object_range_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let r = unsafe { std::mem::zeroed::<DrrObjectRange>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrObjectRange)".into(),
        std::mem::size_of::<DrrObjectRange>() as u64,
        c["sizeof_drr_object_range"],
    ));
    table.push((
        "offset_of(drr_firstobj)".into(),
        offset_of(&r, &r.drr_firstobj),
        c["drr_object_range_drr_firstobj"],
    ));
    table.push((
        "offset_of(drr_numslots)".into(),
        offset_of(&r, &r.drr_numslots),
        c["drr_object_range_drr_numslots"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&r, &r.drr_toguid),
        c["drr_object_range_drr_toguid"],
    ));
    table.push((
        "offset_of(drr_salt)".into(),
        offset_of(&r, &r.drr_salt),
        c["drr_object_range_drr_salt"],
    ));
    table.push((
        "offset_of(drr_iv)".into(),
        offset_of(&r, &r.drr_iv),
        c["drr_object_range_drr_iv"],
    ));
    table.push((
        "offset_of(drr_mac)".into(),
        offset_of(&r, &r.drr_mac),
        c["drr_object_range_drr_mac"],
    ));
    table.push((
        "offset_of(drr_flags)".into(),
        offset_of(&r, &r.drr_flags),
        c["drr_object_range_drr_flags"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&r, &r.drr_pad),
        c["drr_object_range_drr_pad"],
    ));

    assert_layout(&table, "struct drr_object_range / DrrObjectRange");
}

/// `struct drr_redact` — redact (invalidate) a byte range.
#[test]
fn drr_redact_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let r = unsafe { std::mem::zeroed::<DrrRedact>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrRedact)".into(),
        std::mem::size_of::<DrrRedact>() as u64,
        c["sizeof_drr_redact"],
    ));
    table.push((
        "offset_of(drr_object)".into(),
        offset_of(&r, &r.drr_object),
        c["drr_redact_drr_object"],
    ));
    table.push((
        "offset_of(drr_offset)".into(),
        offset_of(&r, &r.drr_offset),
        c["drr_redact_drr_offset"],
    ));
    table.push((
        "offset_of(drr_length)".into(),
        offset_of(&r, &r.drr_length),
        c["drr_redact_drr_length"],
    ));
    table.push((
        "offset_of(drr_toguid)".into(),
        offset_of(&r, &r.drr_toguid),
        c["drr_redact_drr_toguid"],
    ));

    assert_layout(&table, "struct drr_redact / DrrRedact");
}

/// `struct drr_checksum` — the union-tail overlay carrying the cumulative
/// fletcher-4 checksum (the last 32 bytes of the 304-byte union).
#[test]
fn drr_checksum_layout_matches_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let ck = unsafe { std::mem::zeroed::<DrrChecksum>() };

    let mut table: Vec<(String, u64, u64)> = Vec::new();
    table.push((
        "sizeof(DrrChecksum)".into(),
        std::mem::size_of::<DrrChecksum>() as u64,
        c["sizeof_drr_checksum"],
    ));
    table.push((
        "offset_of(drr_pad)".into(),
        offset_of(&ck, &ck.drr_pad),
        c["drr_checksum_drr_pad"],
    ));
    table.push((
        "offset_of(drr_checksum)".into(),
        offset_of(&ck, &ck.drr_checksum),
        c["drr_checksum_drr_checksum"],
    ));

    assert_layout(&table, "struct drr_checksum / DrrChecksum");

    // The checksum overlay must reach exactly the union size: its tail is
    // the 32-byte checksum field.
    assert_eq!(
        offset_of(&ck, &ck.drr_checksum) + std::mem::size_of::<ZioCksum>() as u64,
        DmuReplayRecord::UNION_SIZE as u64
    );
}

/// Every send-stream constant in `cabi` must equal the value the real
/// OpenZFS 2.4.4 headers define.
#[test]
fn send_stream_constants_match_c() {
    let binary = compile_probe();
    let c = run_probe(&binary);
    check_c_matches_golden(&c);

    let mut table: Vec<(String, u64, u64)> = Vec::new();

    // Record-type enum.
    table.push(("DRR_BEGIN".into(), DRR_BEGIN as u64, c["drr_type_begin"]));
    table.push(("DRR_OBJECT".into(), DRR_OBJECT as u64, c["drr_type_object"]));
    table.push((
        "DRR_FREEOBJECTS".into(),
        DRR_FREEOBJECTS as u64,
        c["drr_type_freeobjects"],
    ));
    table.push(("DRR_WRITE".into(), DRR_WRITE as u64, c["drr_type_write"]));
    table.push(("DRR_FREE".into(), DRR_FREE as u64, c["drr_type_free"]));
    table.push(("DRR_END".into(), DRR_END as u64, c["drr_type_end"]));
    table.push((
        "DRR_WRITE_BYREF".into(),
        DRR_WRITE_BYREF as u64,
        c["drr_type_write_byref"],
    ));
    table.push(("DRR_SPILL".into(), DRR_SPILL as u64, c["drr_type_spill"]));
    table.push((
        "DRR_WRITE_EMBEDDED".into(),
        DRR_WRITE_EMBEDDED as u64,
        c["drr_type_write_embedded"],
    ));
    table.push((
        "DRR_OBJECT_RANGE".into(),
        DRR_OBJECT_RANGE as u64,
        c["drr_type_object_range"],
    ));
    table.push(("DRR_REDACT".into(), DRR_REDACT as u64, c["drr_type_redact"]));
    table.push((
        "DRR_NUMTYPES".into(),
        DRR_NUMTYPES as u64,
        c["drr_type_numtypes"],
    ));

    // Magic + stream header types.
    table.push((
        "DMU_BACKUP_MAGIC".into(),
        DMU_BACKUP_MAGIC,
        c["dmu_backup_magic"],
    ));
    table.push((
        "DMU_SUBSTREAM".into(),
        DMU_SUBSTREAM,
        c["dmu_stream_substream"],
    ));
    table.push((
        "DMU_COMPOUNDSTREAM".into(),
        DMU_COMPOUNDSTREAM,
        c["dmu_stream_compoundstream"],
    ));

    // Feature flags.
    table.push((
        "DMU_BACKUP_FEATURE_DEDUP".into(),
        DMU_BACKUP_FEATURE_DEDUP,
        c["dmu_feature_dedup"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_DEDUPPROPS".into(),
        DMU_BACKUP_FEATURE_DEDUPPROPS,
        c["dmu_feature_dedupprops"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_SA_SPILL".into(),
        DMU_BACKUP_FEATURE_SA_SPILL,
        c["dmu_feature_sa_spill"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_EMBED_DATA".into(),
        DMU_BACKUP_FEATURE_EMBED_DATA,
        c["dmu_feature_embed_data"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_LZ4".into(),
        DMU_BACKUP_FEATURE_LZ4,
        c["dmu_feature_lz4"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_LARGE_BLOCKS".into(),
        DMU_BACKUP_FEATURE_LARGE_BLOCKS,
        c["dmu_feature_large_blocks"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_RESUMING".into(),
        DMU_BACKUP_FEATURE_RESUMING,
        c["dmu_feature_resuming"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_REDACTED".into(),
        DMU_BACKUP_FEATURE_REDACTED,
        c["dmu_feature_redacted"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_COMPRESSED".into(),
        DMU_BACKUP_FEATURE_COMPRESSED,
        c["dmu_feature_compressed"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_LARGE_DNODE".into(),
        DMU_BACKUP_FEATURE_LARGE_DNODE,
        c["dmu_feature_large_dnode"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_RAW".into(),
        DMU_BACKUP_FEATURE_RAW,
        c["dmu_feature_raw"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_ZSTD".into(),
        DMU_BACKUP_FEATURE_ZSTD,
        c["dmu_feature_zstd"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_HOLDS".into(),
        DMU_BACKUP_FEATURE_HOLDS,
        c["dmu_feature_holds"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS".into(),
        DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS,
        c["dmu_feature_switch_to_large_blocks"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_LONGNAME".into(),
        DMU_BACKUP_FEATURE_LONGNAME,
        c["dmu_feature_longname"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_LARGE_MICROZAP".into(),
        DMU_BACKUP_FEATURE_LARGE_MICROZAP,
        c["dmu_feature_large_microzap"],
    ));
    table.push((
        "DMU_BACKUP_FEATURE_MASK".into(),
        DMU_BACKUP_FEATURE_MASK,
        c["dmu_feature_mask"],
    ));

    // Send-stream flags.
    table.push((
        "DRR_FLAG_CLONE".into(),
        DRR_FLAG_CLONE as u64,
        c["drr_flag_clone"],
    ));
    table.push((
        "DRR_FLAG_CI_DATA".into(),
        DRR_FLAG_CI_DATA as u64,
        c["drr_flag_ci_data"],
    ));
    table.push((
        "DRR_FLAG_FREERECORDS".into(),
        DRR_FLAG_FREERECORDS as u64,
        c["drr_flag_freerecords"],
    ));
    table.push((
        "DRR_FLAG_SPILL_BLOCK".into(),
        DRR_FLAG_SPILL_BLOCK as u64,
        c["drr_flag_spill_block"],
    ));

    // Per-record flags.
    table.push((
        "DRR_CHECKSUM_DEDUP".into(),
        DRR_CHECKSUM_DEDUP as u64,
        c["drr_cksum_dedup"],
    ));
    table.push((
        "DRR_RAW_BYTESWAP".into(),
        DRR_RAW_BYTESWAP as u64,
        c["drr_raw_byteswap"],
    ));
    table.push((
        "DRR_OBJECT_SPILL".into(),
        DRR_OBJECT_SPILL as u64,
        c["drr_object_spill"],
    ));
    table.push((
        "DRR_SPILL_UNMODIFIED".into(),
        DRR_SPILL_UNMODIFIED as u64,
        c["drr_spill_unmodified"],
    ));

    // Resume-token version.
    table.push((
        "ZFS_SEND_RESUME_TOKEN_VERSION".into(),
        ZFS_SEND_RESUME_TOKEN_VERSION,
        c["zfs_send_resume_token_version"],
    ));

    assert_layout(&table, "send-stream constants");

    // Semantic invariants of the feature mask: DEDUP / DEDUPPROPS are
    // deliberately *excluded* (as in the C definition), and everything
    // else in the mask is supported.
    assert_eq!(
        DMU_BACKUP_FEATURE_MASK & (DMU_BACKUP_FEATURE_DEDUP | DMU_BACKUP_FEATURE_DEDUPPROPS),
        0,
        "the C mask excludes DEDUP/DEDUPPROPS"
    );
    assert!(dmu_stream_supported(0));
    assert!(dmu_stream_supported(DMU_BACKUP_FEATURE_MASK));
    assert!(dmu_stream_supported(
        DMU_BACKUP_FEATURE_SA_SPILL | DMU_BACKUP_FEATURE_LZ4
    ));
    assert!(!dmu_stream_supported(DMU_BACKUP_FEATURE_DEDUP));
    assert!(!dmu_stream_supported(DMU_BACKUP_FEATURE_DEDUPPROPS));
    assert!(!dmu_stream_supported(
        DMU_BACKUP_FEATURE_DEDUP | DMU_BACKUP_FEATURE_DEDUPPROPS
    ));
    assert!(
        !dmu_stream_supported(1 << 60),
        "unknown high bits are unsupported"
    );
}

/// The `drr_versioninfo` field-manipulation helpers must round-trip and
/// keep the two bit-fields (stream header type, feature flags) disjoint.
#[test]
fn dmu_versioninfo_helpers_roundtrip() {
    // Stream header type lives in the low 2 bits.
    let vi = dmu_set_stream_hdrtype(0, DMU_SUBSTREAM);
    assert_eq!(dmu_get_stream_hdrtype(vi), DMU_SUBSTREAM);
    assert_eq!(vi, 1, "DMU_SUBSTREAM is bit 0");

    let vi = dmu_set_stream_hdrtype(0, DMU_COMPOUNDSTREAM);
    assert_eq!(dmu_get_stream_hdrtype(vi), DMU_COMPOUNDSTREAM);
    assert_eq!(vi, 2, "DMU_COMPOUNDSTREAM is bit 1");

    // Feature flags live in bits 2..58.
    let vi = dmu_set_featureflags(0, DMU_BACKUP_FEATURE_MASK);
    assert_eq!(dmu_get_featureflags(vi), DMU_BACKUP_FEATURE_MASK);

    // Both bit-fields at once: setting one must not clobber the other.
    let vi = dmu_set_stream_hdrtype(0, DMU_COMPOUNDSTREAM);
    let vi = dmu_set_featureflags(vi, DMU_BACKUP_FEATURE_MASK);
    assert_eq!(dmu_get_stream_hdrtype(vi), DMU_COMPOUNDSTREAM);
    assert_eq!(dmu_get_featureflags(vi), DMU_BACKUP_FEATURE_MASK);

    // And overwriting one field leaves the other intact.
    let vi = dmu_set_featureflags(vi, DMU_BACKUP_FEATURE_LZ4);
    assert_eq!(dmu_get_stream_hdrtype(vi), DMU_COMPOUNDSTREAM);
    assert_eq!(dmu_get_featureflags(vi), DMU_BACKUP_FEATURE_LZ4);
}

/// The payload-size helpers (`DRR_*_PAYLOAD_SIZE`) pick the compressed
/// size when the record is compressed and honour the raw-bonus override.
#[test]
fn drr_payload_size_helpers() {
    // DRR_WRITE: logical size unless compressed.
    let w = unsafe { std::mem::zeroed::<DrrWrite>() };
    let mut w = w;
    w.drr_logical_size = 4096;
    w.drr_compressed_size = 0;
    w.drr_compressiontype = 0;
    assert_eq!(drr_write_payload_size(&w), 4096);

    w.drr_compressiontype = 7;
    w.drr_compressed_size = 123;
    assert_eq!(drr_write_payload_size(&w), 123, "compressed size wins");

    // DRR_SPILL: length unless a compressed size is present.
    let mut s = unsafe { std::mem::zeroed::<DrrSpill>() };
    s.drr_length = 512;
    s.drr_compressed_size = 0;
    assert_eq!(drr_spill_payload_size(&s), 512);

    s.drr_compressed_size = 99;
    assert_eq!(drr_spill_payload_size(&s), 99, "compressed size wins");

    // DRR_OBJECT: P2ROUNDUP(bonuslen, 8), unless raw_bonuslen overrides.
    let mut o = unsafe { std::mem::zeroed::<DrrObject>() };
    o.drr_bonuslen = 0;
    o.drr_raw_bonuslen = 0;
    assert_eq!(drr_object_payload_size(&o), 0);

    o.drr_bonuslen = 12;
    assert_eq!(drr_object_payload_size(&o), 16, "P2ROUNDUP(12, 8) == 16");

    o.drr_bonuslen = 13;
    assert_eq!(drr_object_payload_size(&o), 16, "P2ROUNDUP(13, 8) == 16");

    o.drr_bonuslen = 16;
    assert_eq!(drr_object_payload_size(&o), 16, "already aligned");

    o.drr_bonuslen = 24;
    assert_eq!(drr_object_payload_size(&o), 24, "already aligned");

    o.drr_bonuslen = 1;
    o.drr_raw_bonuslen = 17;
    assert_eq!(
        drr_object_payload_size(&o),
        17,
        "raw_bonuslen overrides the rounded bonuslen"
    );
}

/// `DmuReplayRecord` typed union accessors: `set_drr_*` must produce a
/// header that `as_drr_*` reads back bit-for-bit, and the checksum
/// helpers must touch exactly the last 32 bytes of the union.
#[test]
fn dmu_replay_record_accessors_roundtrip() {
    let mut r = DmuReplayRecord {
        drr_type: 0,
        drr_payloadlen: 0,
        drr_u: [0u8; DmuReplayRecord::UNION_SIZE],
    };

    // drr_begin round-trip through the union bytes.
    let mut b = unsafe { std::mem::zeroed::<DrrBegin>() };
    b.drr_magic = DMU_BACKUP_MAGIC;
    b.drr_versioninfo = dmu_set_featureflags(
        dmu_set_stream_hdrtype(0, DMU_SUBSTREAM),
        DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    );
    b.drr_creation_time = 0x1234_5678_9abc_def0;
    b.drr_type = 1;
    b.drr_flags = DRR_FLAG_CLONE | DRR_FLAG_FREERECORDS;
    b.drr_toguid = 0xdead_beef_cafe_babe;
    b.drr_fromguid = 0xcafe_f00d;
    b.drr_toname[..4].copy_from_slice(&b"tank".map(|c| c as i8));

    r.set_drr_begin(&b);
    assert_eq!(r.drr_type, DRR_BEGIN);
    assert_eq!(r.as_drr_begin(), b);

    // Checksum tail: exactly the last 32 bytes of the union.
    let ck = ZioCksum {
        zc_word: [0x11, 0x22_33_44_55_66_77_88, 0x99, 0x10_11_12_13_14_15_16],
    };
    r.set_checksum(&ck);
    assert_eq!(r.as_drr_checksum(), ck);
    assert_eq!(&r.drr_u[DmuReplayRecord::CHECKSUM_OFFSET..], ck.as_bytes());

    // Byte-for-byte: the leading 272 bytes of the union still hold
    // drr_begin.  (The checksum tail 272..304 legitimately aliases the
    // last 32 bytes of `drr_toname`, exactly as in the C union.)
    let begin_bytes = unsafe {
        core::slice::from_raw_parts(
            &b as *const DrrBegin as *const u8,
            std::mem::size_of::<DrrBegin>(),
        )
    };
    let tail = DmuReplayRecord::CHECKSUM_OFFSET;
    assert_eq!(&r.drr_u[..tail], &begin_bytes[..tail]);

    // drr_write round-trip (a different variant overwrites the union).
    let mut w = unsafe { std::mem::zeroed::<DrrWrite>() };
    w.drr_object = 77;
    w.drr_type = 2;
    w.drr_offset = 0x1000;
    w.drr_logical_size = 4096;
    w.drr_toguid = 5;
    w.drr_compressiontype = 6;
    w.drr_compressed_size = 128;
    w.drr_key.ddk_cksum.zc_word = [1, 2, 3, 4];
    w.drr_key.ddk_prop = 0xff;
    w.drr_salt = [9u8; 8];
    w.drr_iv = [10u8; 12];
    w.drr_mac = [11u8; 16];

    r.set_drr_write(&w);
    assert_eq!(r.drr_type, DRR_WRITE);
    assert_eq!(r.as_drr_write(), w);

    // The bytes past the variant are zeroed by the writer.
    let write_size = std::mem::size_of::<DrrWrite>();
    assert!(r.drr_u[write_size..].iter().all(|&b| b == 0));

    // Checksum after a write record still lands at the union tail.
    let ck2 = ZioCksum::zero();
    r.set_checksum(&ck2);
    assert_eq!(r.as_drr_checksum(), ZioCksum::zero());
    assert!(r.as_drr_checksum().is_zero());
}
