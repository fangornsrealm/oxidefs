//! K6-7 resume-token golden test (`61_PLAN_K6.md` §2.5).
//!
//! Pins the Rust [`oxidefs_zfs::resume`] codec against the *installed*
//! OpenZFS C implementation (zfs-2.4.4, built from the sibling source tree
//! this repository lives in), using the same compile-a-C-probe pattern as
//! `abi_test.rs`:
//!
//! * **A — nvlist wire format.** C `nvlist_pack` (libnvpair) of the fixed
//!   state equals Rust `ResumeToken::packed_nvlist()`, byte for byte.
//!   This is what makes both token halves interoperable.
//! * **B — C → Rust decode.** A genuine C-encoded token (`nvlist_pack` →
//!   `compress2` level 6 → `fletcher_4_native_varsize`, exactly
//!   `get_receive_resume_token_impl`) decodes in Rust to exactly the fixed
//!   state.
//! * **C — Rust → C decode.** A Rust-encoded token decodes through the
//!   genuine C `zfs_send_resume_token_to_nvlist` (libzfs) to exactly the
//!   fixed nvlist (canonical `name=value` dump).
//! * **D — failure-class parity.** Corrupt tokens are rejected by the
//!   genuine C decoder with the user-visible `zfs_error_aux` text, and
//!   Rust's `ResumeTokenError` classifies the same token with the *same*
//!   text (`to_c_aux()`), so CLI stderr parity (K6-11) is golden-pinned.
//!
//! The goldens are the installed C libraries: `/usr/lib/libnvpair.so`,
//! `/usr/lib/libzfs.so`, zlib.  The probe compiles against the installed
//! libzfs headers (`/usr/include/libzfs`) with the sibling tree's libspl
//! shims for the Illumos typedefs the nvpair header needs (the same trick
//! `abi_test.rs` uses for the kernel headers).  Without the installed
//! libraries this golden test cannot run and panics with a clear message
//! (the Rust-side unit tests in `resume.rs` still cover the codec).

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidefs_zfs::chksum::fletcher4_compute;
use oxidefs_zfs::resume::{ResumeToken, ResumeTokenError};

/// The C source of the probe, relative to the crate's manifest dir.
const PROBE_C_REL: &str = "../../tests/abi/resume_token_probe.c";
/// Installed libzfs header tree (`libzfs.h`, `sys/nvpair.h`, …).
const LIBZFS_INCLUDE: &str = "/usr/include/libzfs";
/// Installed C libraries the probe links against.
const LIBZFS_SO: &str = "/usr/lib/libzfs.so";
const LIBNVPAIR_SO: &str = "/usr/lib/libnvpair.so";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn manifest_dir() -> PathBuf {
    PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR must be set by cargo when running this test"),
    )
}

fn probe_c_path() -> PathBuf {
    if let Some(override_path) = env::var_os("PROBE_C") {
        return PathBuf::from(override_path);
    }
    manifest_dir().join(PROBE_C_REL)
}

fn zfs_root() -> PathBuf {
    env::var_os("ABI_ZFS_ROOT")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| manifest_dir().join("../../.."))
}

/// Find a C compiler on `PATH` (same search as `abi_test.rs`).
fn find_c_compiler() -> String {
    for var in ["C_COMPILER", "CC"] {
        if let Some(val) = env::var_os(var) {
            let val = val.to_string_lossy().to_string();
            if !val.is_empty() {
                return val;
            }
        }
    }
    let path = env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for name in ["cc", "gcc", "clang"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }
    "cc".to_string()
}

fn is_fresh(src: &Path, out: &Path) -> bool {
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

/// Compile `resume_token_probe.c` (flock-serialised, freshness-cached —
/// same pattern as `abi_test.rs::compile_probe`).
fn compile_probe() -> PathBuf {
    let src = probe_c_path();
    assert!(
        src.exists(),
        "resume-token probe source not found at {src:?}"
    );

    // The goldens are the installed C libraries; without them the golden
    // test cannot run.
    for lib in [LIBZFS_SO, LIBNVPAIR_SO] {
        assert!(
            Path::new(lib).exists(),
            "installed C library {lib} is missing — the resume-token \
             golden test pins the Rust codec against the real OpenZFS \
             libnvpair/libzfs (install zfs on the test host, or run the \
             Rust unit tests in oxidefs_zfs::resume)"
        );
    }
    let libzfs_h = Path::new(LIBZFS_INCLUDE).join("libzfs.h");
    assert!(
        libzfs_h.is_file(),
        "installed libzfs headers missing at {LIBZFS_INCLUDE:?}"
    );

    let out = std::env::temp_dir().join("oxidefs_resume_token_probe");
    let lock_path = std::env::temp_dir().join("oxidefs_resume_token_probe.lock");

    if is_fresh(&src, &out) {
        return out;
    }

    let lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .unwrap_or_else(|e| panic!("failed to open lock file {lock_path:?}: {e}"));
    let ret = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    assert!(
        ret == 0,
        "flock(LOCK_EX) failed on {lock_path:?}: {}",
        std::io::Error::last_os_error()
    );

    if !is_fresh(&src, &out) {
        let compiler = find_c_compiler();
        let mut cmd = Command::new(&compiler);
        cmd.arg(&src).arg("-o").arg(&out);
        // Installed libzfs headers first (they match the installed .so's),
        // then the sibling tree's libspl shims for the Illumos typedefs
        // (`uint_t`, `boolean_t`, …) the installed `sys/nvpair.h` needs.
        cmd.arg("-I").arg(LIBZFS_INCLUDE);
        cmd.arg("-I").arg(zfs_root().join("lib/libspl/include"));
        cmd.arg("-I")
            .arg(zfs_root().join("lib/libspl/include/os/linux"));
        cmd.arg("-std=gnu11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror")
            .arg("-lzfs")
            .arg("-lnvpair")
            .arg("-lz");
        let output = cmd
            .output()
            .unwrap_or_else(|e| panic!("failed to execute C compiler: {e}"));
        assert!(
            output.status.success(),
            "resume-token probe failed to compile:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    out
}

/// Run the probe; returns (exit status, stdout).
fn run_probe(binary: &Path, args: &[String]) -> (i32, String) {
    let output = Command::new(binary)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute resume probe {binary:?}: {e}"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

// ---------------------------------------------------------------------------
// The fixed state — identical in the C probe (`build_token_nvlist`) and the
// Rust unit tests (`oxidefs_zfs::resume::tests::full_token`).
// ---------------------------------------------------------------------------

fn full_token() -> ResumeToken {
    ResumeToken {
        from_guid: Some(1123581321358),
        object: Some(900),
        offset: Some(4096),
        bytes: Some(16384),
        to_guid: Some(87654321),
        to_name: Some("tank/dst".to_string()),
        largeblock_ok: true,
        embed_ok: true,
        compress_ok: true,
        raw_ok: true,
        saved_ok: false,
        redact_snaps: vec![12, 34],
        bookmark_redact_snaps: vec![56],
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// A — the nvlist wire format
// ---------------------------------------------------------------------------

#[test]
fn a_c_nvlist_pack_matches_rust_packed_nvlist() {
    let bin = compile_probe();
    let (status, out) = run_probe(&bin, &["pack".to_string()]);
    assert_eq!(status, 0, "probe `pack` mode failed: {out}");
    let c_hex = out.trim().to_string();
    let r_hex = hex(&full_token().packed_nvlist());
    assert_eq!(
        r_hex, c_hex,
        "nvlist wire format diverges from libnvpair\nrust: {r_hex}\n  c: {c_hex}"
    );
}

// ---------------------------------------------------------------------------
// B — C-encoded token → Rust decode
// ---------------------------------------------------------------------------

#[test]
fn b_c_encoded_token_decodes_in_rust() {
    let bin = compile_probe();
    let (status, out) = run_probe(&bin, &["token".to_string()]);
    assert_eq!(status, 0, "probe `token` mode failed: {out}");
    let token = out.trim().to_string();
    let decoded = ResumeToken::decode(&token).unwrap_or_else(|e| {
        panic!("Rust failed to decode the C-generated token ({e:?}):\n{token}")
    });
    assert_eq!(
        decoded,
        full_token(),
        "field-by-field decode of the C token"
    );
}

// ---------------------------------------------------------------------------
// C — Rust-encoded token → C decode
// ---------------------------------------------------------------------------

#[test]
fn c_rust_encoded_token_decodes_in_c() {
    let bin = compile_probe();
    let token = full_token().encode();
    let (status, out) = run_probe(&bin, &["check".to_string(), token.clone()]);
    assert_eq!(
        status, 0,
        "the genuine C decoder rejected the Rust token:\n{out}\ntoken: {token}"
    );
    let lines: BTreeSet<String> = out.lines().map(str::to_string).collect();
    let expected: BTreeSet<String> = [
        "book_redact_snaps=uint64array:56",
        "bytes=uint64:16384",
        "compressok=boolean",
        "embedok=boolean",
        "fromguid=uint64:1123581321358",
        "largeblockok=boolean",
        "object=uint64:900",
        "offset=uint64:4096",
        "rawok=boolean",
        "redact_snaps=uint64array:12,34",
        "toname=string:tank/dst",
        "toguid=uint64:87654321",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(lines, expected, "C decode of the Rust token");
}

// ---------------------------------------------------------------------------
// E — the K6-7b receive-state shapes must not crash the genuine C decoder
// ---------------------------------------------------------------------------

#[test]
fn e_receive_state_shapes_survive_c_decode() {
    use oxidefs_core::cabi::{
        DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA,
        DMU_BACKUP_FEATURE_LARGE_BLOCKS, DMU_BACKUP_FEATURE_RAW,
    };
    use oxidefs_zfs::resume::zfs_send_saved;

    let flags = DMU_BACKUP_FEATURE_LARGE_BLOCKS
        | DMU_BACKUP_FEATURE_EMBED_DATA
        | DMU_BACKUP_FEATURE_COMPRESSED
        | DMU_BACKUP_FEATURE_RAW;

    let shapes: Vec<(&str, ResumeToken)> = vec![
        (
            "receive_begin (no origin)",
            ResumeToken::receive_begin_state(flags, 87654321, "tank/dst", 0),
        ),
        (
            "receive_begin (origin)",
            ResumeToken::receive_begin_state(flags, 87654321, "tank/dst", 1123581321358),
        ),
        ("saved after OBJECT", {
            let mut t = ResumeToken::receive_begin_state(flags, 87654321, "tank/dst", 0);
            t.save_resume_state(900, 0, 4096);
            t
        }),
        ("saved after WRITE", {
            let mut t = ResumeToken::receive_begin_state(flags, 87654321, "tank/dst", 0);
            t.save_resume_state(900, 4096, 16384);
            t
        }),
        (
            "send_saved merge (no provided)",
            zfs_send_saved(
                ResumeToken::receive_begin_state(flags, 87654321, "tank/dst", 0),
                None,
                "tank/dst",
            )
            .expect("merge"),
        ),
        ("empty token", ResumeToken::default()),
        (
            "savedok only",
            ResumeToken {
                saved_ok: true,
                ..Default::default()
            },
        ),
        (
            "all-zero u64s",
            ResumeToken {
                object: Some(0),
                offset: Some(0),
                bytes: Some(0),
                to_guid: Some(0),
                ..Default::default()
            },
        ),
        (
            "long toname",
            ResumeToken {
                to_name: Some("a".repeat(300)),
                ..Default::default()
            },
        ),
        (
            "10-elem redact_snaps",
            ResumeToken {
                redact_snaps: (0..10).collect(),
                ..Default::default()
            },
        ),
        ("full + savedok", full_token()),
    ];

    let bin = compile_probe();
    for (label, shape) in shapes {
        let token = shape.encode();
        let (status, out) = run_probe(&bin, &["check".to_string(), token.clone()]);
        assert!(
            status == 0,
            "C decoder did not accept the {label} token (status {status})\ntoken: {token}\n{out}"
        );
    }
}

// ---------------------------------------------------------------------------
// F — crash battery: the genuine C decoder must not crash (exit by signal)
// on any Rust-encoded token shape, including ones the real send/receive
// flow produces.
// ---------------------------------------------------------------------------

#[test]
fn f_crash_battery_no_signal() {
    let bin = compile_probe();
    let shapes: Vec<(String, ResumeToken)> = vec![
        (
            "empty array redact_snaps".into(),
            ResumeToken {
                redact_snaps: vec![],
                ..Default::default()
            },
        ),
        (
            "empty array bookmark".into(),
            ResumeToken {
                bookmark_redact_snaps: vec![],
                ..Default::default()
            },
        ),
        (
            "both arrays empty".into(),
            ResumeToken {
                redact_snaps: vec![],
                bookmark_redact_snaps: vec![],
                ..Default::default()
            },
        ),
        (
            "single zero redact".into(),
            ResumeToken {
                redact_snaps: vec![0],
                ..Default::default()
            },
        ),
        (
            "redact 100 elems".into(),
            ResumeToken {
                redact_snaps: (0..100).collect(),
                ..Default::default()
            },
        ),
        (
            "redact 1000 elems".into(),
            ResumeToken {
                redact_snaps: (0..1000).collect(),
                ..Default::default()
            },
        ),
        (
            "toname 10k".into(),
            ResumeToken {
                to_name: Some("a".repeat(10_000)),
                ..Default::default()
            },
        ),
        (
            "toname 1 char".into(),
            ResumeToken {
                to_name: Some("a".to_string()),
                ..Default::default()
            },
        ),
        (
            "only fromguid".into(),
            ResumeToken {
                from_guid: Some(1),
                ..Default::default()
            },
        ),
        (
            "only object".into(),
            ResumeToken {
                object: Some(1),
                ..Default::default()
            },
        ),
        (
            "only offset".into(),
            ResumeToken {
                offset: Some(1),
                ..Default::default()
            },
        ),
        (
            "only bytes".into(),
            ResumeToken {
                bytes: Some(1),
                ..Default::default()
            },
        ),
        (
            "only toguid".into(),
            ResumeToken {
                to_guid: Some(1),
                ..Default::default()
            },
        ),
        (
            "fromguid zero present".into(),
            ResumeToken {
                from_guid: Some(0),
                ..Default::default()
            },
        ),
        (
            "u64 max values".into(),
            ResumeToken {
                object: Some(u64::MAX),
                offset: Some(u64::MAX),
                bytes: Some(u64::MAX),
                to_guid: Some(u64::MAX),
                ..Default::default()
            },
        ),
        (
            "savedok+redact".into(),
            ResumeToken {
                saved_ok: true,
                redact_snaps: vec![1, 2],
                ..Default::default()
            },
        ),
        (
            "savedok+bookmark".into(),
            ResumeToken {
                saved_ok: true,
                bookmark_redact_snaps: vec![3],
                ..Default::default()
            },
        ),
        (
            "max token".into(),
            ResumeToken {
                from_guid: Some(1),
                object: Some(2),
                offset: Some(3),
                bytes: Some(4),
                to_guid: Some(5),
                to_name: Some("tank/x".into()),
                largeblock_ok: true,
                embed_ok: true,
                compress_ok: true,
                raw_ok: true,
                saved_ok: true,
                redact_snaps: vec![1, 2, 3],
                bookmark_redact_snaps: vec![4],
            },
        ),
    ];
    let frames: Vec<String> = vec![
        "1-0-0-".into(),                                      // empty payload
        "1-2-3-abc".into(),                                   // odd-length hex
        "1-2-3-ggg".into(),                                   // non-hex payload
        "4294967295-0-0-".into(),                             // version max u32
        "4294967296-0-0-".into(),                             // version overflow
        "-1-0-0-".into(),                                     // negative version
        "1-0-ffffffffffffffff-".into(),                       // packed_len u64 max
        "1-0-0-".repeat(2).trim_end_matches('-').to_string(), // weird dash
        " 1-0-0-".into(),                                     // leading space
        "1-0-0- \n".into(),                                   // trailing space+newline in payload
    ];
    let mut crashed: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for (label, shape) in &shapes {
        let token = shape.encode();
        let output = std::process::Command::new(&bin)
            .args(["check", token.as_str()])
            .output()
            .unwrap_or_else(|e| panic!("probe exec failed for {label}: {e}"));
        let status = output.status;
        if status.code().is_none() {
            crashed.push(format!("SHAPE {label}: token={token}"));
        } else if status.code() != Some(0) {
            rejected.push(format!(
                "SHAPE {label}: rc={} out={}",
                status.code().unwrap(),
                String::from_utf8_lossy(&output.stdout)
            ));
        }
    }
    for frame in &frames {
        let output = std::process::Command::new(&bin)
            .args(["check", frame.as_str()])
            .output()
            .unwrap_or_else(|e| panic!("probe exec failed for {frame:?}: {e}"));
        let status = output.status;
        if status.code().is_none() {
            crashed.push(format!("FRAME {frame:?}"));
        } else if status.code() != Some(0) {
            rejected.push(format!(
                "FRAME {frame:?}: rc={} out={}",
                status.code().unwrap(),
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or_default()
            ));
        }
    }
    for r in &rejected {
        eprintln!("REJECTED (ok): {r}");
    }
    assert!(
        crashed.is_empty(),
        "C decoder crashed on:\n{}",
        crashed.join("\n")
    );
}

// ---------------------------------------------------------------------------
// D — failure-class parity (both sides reject, same user-visible text)
// ---------------------------------------------------------------------------

#[test]
fn d_corrupt_tokens_rejected_with_matching_aux_text() {
    let bin = compile_probe();
    let token = full_token().encode();
    let parts: Vec<&str> = token.splitn(4, '-').collect();
    let (v, c, l, h) = (parts[0], parts[1], parts[2], parts[3]);
    // The frame's checksum field is hex (C writes it with `%llx` and
    // reads it with `sscanf("%llx")`).
    let cksum: u64 = u64::from_str_radix(c, 16).expect("checksum field is hex");

    // A payload that is not a zlib stream, with its checksum *recomputed*
    // (so the checksum check passes and only decompression can fail).
    let payload = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
    let payload_ck = fletcher4_compute(&payload).as_words()[0];
    let payload_hex = hex(&payload);

    let cases: Vec<(String, ResumeTokenError)> = vec![
        (
            format!("2-{c}-{l}-{h}"),
            ResumeTokenError::InvalidVersion(2),
        ),
        (
            format!("{v}-{:x}-{l}-{h}", cksum.wrapping_add(1)),
            ResumeTokenError::BadChecksum,
        ),
        (
            format!("{v}-{c}-{l}-g{}", &h[1..]),
            ResumeTokenError::PayloadNotHex,
        ),
        // C `sscanf` counts fewer than three fields.
        ("1-2-x".to_string(), ResumeTokenError::InvalidFormat),
        // C quirk: `sscanf` still counts three fields without a payload
        // dash, so the C decoder rejects this as a *bad checksum* (the
        // empty payload's fletcher-4 is 0), not an invalid format.
        ("1-2-3".to_string(), ResumeTokenError::BadChecksum),
        (
            format!("1-{payload_ck:x}-9999-{payload_hex}"),
            ResumeTokenError::DecompressionFailed,
        ),
    ];

    assert!(!cases.is_empty());
    for (bad, rust_class) in cases {
        // The Rust side: the failure class and its C-parity text.
        let rust_err = ResumeToken::decode(&bad).expect_err(&format!("Rust must reject {bad:?}"));
        assert_eq!(rust_err, rust_class, "Rust class for {bad:?}");
        let aux_text = rust_err.to_c_aux();

        // The C side: the genuine decoder must reject it with exactly that
        // user-visible text.
        let (status, out) = run_probe(&bin, &["check".to_string(), bad.clone()]);
        assert_eq!(
            status, 1,
            "C decoder must reject {bad:?}, got status 0:\n{out}"
        );
        assert!(
            out.lines()
                .any(|line| line.trim() == format!("ERR: {aux_text}")),
            "C aux text for {bad:?} diverges from Rust to_c_aux:\n  rust: {aux_text}\n  c: {out}"
        );
    }
}
