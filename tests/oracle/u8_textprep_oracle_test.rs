//! Unicode-normalization parity test against the OpenZFS C engine (P1.12:
//! the C-oracle gate for `oxidefs_zfs::zap::norm`, the Rust port of
//! `module/unicode/u8_textprep.c` that backs ZAP `normflags`).
//!
//! This test is the source of truth that the Rust engine is a faithful
//! port of the C reference. It works in two layers:
//!
//! 1. **Compile** `u8_textprep_oracle.c` (a thin stdin/stdout driver in
//!    the same directory) together with the **real** OpenZFS
//!    `module/unicode/u8_textprep.c` into a runnable oracle binary,
//!    against the kernel header shims in `u8_textprep_shim/`.
//! 2. **Cross-check** — feed the corpus (`u8_textprep_corpus.txt`, one
//!    request line per case) to the oracle over stdin and assert that
//!    the Rust function returns exactly what the C engine returns,
//!    line by line:
//!    - `T` lines — `u8_textprep_str`: output bytes (or errno) must match;
//!    - `V` lines — `u8_validate`: validated byte count (or errno) must
//!      match;
//!    - `C` lines — `u8_strcmp`: the comparison value must match, and the
//!      C `errnum` must match the value pinned in the corpus (the Rust
//!      API returns the value only; the corpus pins C's errnum).
//!
//! The C engine — with its Unicode 5.0.0 tables and its quirks (e.g.
//! NFKC/NFC rejecting certain ligatures, coarse combining classes, no
//! reordering) — is the specification, not RFC 3629/Unicode D&D.
//!
//! The OpenZFS source tree defaults to the vendored `zfs-2.4.4` tree
//! inside this project (override with `U8_ORACLE_ZFS_ROOT`). Requires a
//! C compiler on `PATH`.
//! `PATH`. The oracle compile is serialised with an advisory `flock(2)`
//! lockfile (mirroring `zstd_oracle_test.rs`).

use std::env;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use oxidefs_zfs::zap::norm::{u8_strcmp, u8_textprep_str, u8_validate};

/// The C driver of the oracle, relative to the crate's manifest dir.
const ORACLE_C_REL: &str = "../../tests/oracle/u8_textprep_oracle.c";
/// The kernel header shims the real C source compiles against.
const SHIM_REL: &str = "../../tests/oracle/u8_textprep_shim";
/// The parity corpus.
const CORPUS_REL: &str = "../../tests/oracle/u8_textprep_corpus.txt";
/// Default location of the OpenZFS source tree (the C reference),
/// relative to the crate manifest dir (the vendored tree in this project).
const DEFAULT_ZFS_ROOT_REL: &str = "../../zfs-2.4.4";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Absolute path to the crate manifest directory (the package under test).
fn manifest_dir() -> PathBuf {
    PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR must be set by cargo when running this test"),
    )
}

/// Root of the OpenZFS source tree. Honors `U8_ORACLE_ZFS_ROOT`; asserts
/// the tree actually contains the C reference we compile.
fn zfs_root() -> PathBuf {
    let root = match env::var_os("U8_ORACLE_ZFS_ROOT") {
        Some(override_path) => PathBuf::from(override_path),
        None => manifest_dir().join(DEFAULT_ZFS_ROOT_REL),
    };
    let c_source = root.join("module/unicode/u8_textprep.c");
    let header = root.join("include/sys/u8_textprep.h");
    assert!(
        c_source.is_file() && header.is_file(),
        "OpenZFS source tree not found under {root:?}: expected \
         module/unicode/u8_textprep.c and include/sys/u8_textprep.h. \
         Set U8_ORACLE_ZFS_ROOT to a valid OpenZFS checkout."
    );
    root
}

/// Path to the corpus file.
fn corpus_path() -> PathBuf {
    let path = manifest_dir().join(CORPUS_REL);
    assert!(path.is_file(), "u8_textprep corpus not found at {path:?}");
    path
}

/// Find a C compiler on `PATH`. Tries the common names in priority order:
/// `cc`, `gcc`, `clang`. Honors the `C_COMPILER` environment variable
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

/// Returns `true` if `out` exists and is at least as new as **every**
/// source in `srcs`. Used to skip recompilation when the cached binary
/// is still valid.
fn is_fresh(srcs: &[PathBuf], out: &Path) -> bool {
    if !out.exists() {
        return false;
    }
    let out_time = match fs::metadata(out).ok().and_then(|m| m.modified().ok()) {
        Some(t) => t,
        None => return false,
    };
    srcs.iter().all(
        |src| match fs::metadata(src).ok().and_then(|m| m.modified().ok()) {
            Some(t) => out_time >= t,
            None => false,
        },
    )
}

/// Compile the oracle: the C driver **plus** the real OpenZFS
/// `u8_textprep.c`, against the header shims, into a runnable binary.
///
/// The test functions in this file run in parallel and each calls
/// `compile_oracle()`, so the compile step must be safe against concurrent
/// invocations. We use two mechanisms (mirroring `zstd_oracle_test.rs`):
///
/// 1. **Freshness check** — if the output binary already exists and is
///    newer than the C sources, skip recompilation entirely.
/// 2. **`flock(2)` lockfile** — if the sources are newer than the output
///    (or the output is missing), acquire an exclusive advisory lock on a
///    sibling `.lock` file before invoking the compiler, serialising the
///    compiler invocations.
///
/// Note: no `-Werror` — the real `u8_textprep.c` carries pre-existing
/// sign-compare warnings, hence `-Wno-sign-compare`.
fn compile_oracle() -> PathBuf {
    let src_oracle = manifest_dir().join(ORACLE_C_REL);
    let src_zfs = zfs_root().join("module/unicode/u8_textprep.c");
    let shim_dir = manifest_dir().join(SHIM_REL);
    assert!(
        src_oracle.is_file(),
        "u8_textprep oracle C driver not found at {src_oracle:?}"
    );
    assert!(
        shim_dir.is_dir(),
        "u8_textprep header shims not found at {shim_dir:?}"
    );
    let out = env::temp_dir().join("oxidefs_u8_oracle");
    let lock_path = env::temp_dir().join("oxidefs_u8_oracle.lock");

    // Fast path: binary already exists and is newer than every source.
    let srcs = vec![src_oracle.clone(), src_zfs.clone()];
    if is_fresh(&srcs, &out) {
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
    if !is_fresh(&srcs, &out) {
        let compiler = find_c_compiler();

        let mut cmd = Command::new(&compiler);
        cmd.arg(&src_oracle)
            .arg(&src_zfs)
            .arg("-o")
            .arg(&out)
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Wno-sign-compare")
            .arg(format!("-I{}", shim_dir.display()))
            .arg(format!("-I{}", zfs_root().join("include").display()));
        let output = cmd
            .output()
            .unwrap_or_else(|e| panic!("failed to execute C compiler {compiler:?}: {e}"));
        assert!(
            output.status.success(),
            "C compiler failed to build the u8_textprep oracle: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Release the lock (also released on process exit, but be tidy).
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }

    out
}

/// Read the corpus, dropping comment (`#`) and blank lines — the oracle
/// would reject them as malformed — and asserting the rest are request
/// lines with the `T`/`V`/`C` op token.
fn read_corpus() -> Vec<String> {
    let text = fs::read_to_string(corpus_path()).expect("corpus is UTF-8");
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.to_string())
        .collect();
    assert!(!lines.is_empty(), "corpus has no request lines");
    for line in &lines {
        let op = line.split_whitespace().next().unwrap_or("");
        assert!(
            op == "T" || op == "V" || op == "C",
            "corpus line does not start with T/V/C: {line:?}"
        );
    }
    lines
}

/// Run the oracle on the given request lines (all of them, in one
/// process) and return the response lines, one per request, in order.
fn oracle_responses(binary: &Path, lines: &[String]) -> Vec<String> {
    let mut child = Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("failed to execute u8 oracle {binary:?}: {e}"));

    let mut input = String::new();
    for line in lines {
        input.push_str(line);
        input.push('\n');
    }
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .unwrap_or_else(|e| panic!("failed to write to u8 oracle stdin: {e}"));
    }

    let output = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("failed to wait on u8 oracle: {e}"));
    assert!(
        output.status.success(),
        "u8 oracle exited with {}: stderr = {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("oracle output is ASCII");
    let responses: Vec<String> = stdout.lines().map(str::trim).map(str::to_string).collect();
    assert_eq!(
        responses.len(),
        lines.len(),
        "oracle returned {} response lines for {} request lines",
        responses.len(),
        lines.len()
    );
    responses
}

/// Hex-encode `data` (lowercase, no separators).
fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

/// Hex-decode `s` (lowercase byte pairs).
fn hex_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    assert_eq!(bytes.len() % 2, 0, "hex string must be even-length: {s:?}");
    let val = |c: u8| {
        (c as char)
            .to_digit(16)
            .unwrap_or_else(|| panic!("bad hex: {s:?}")) as u8
    };
    (0..bytes.len() / 2)
        .map(|i| val(bytes[2 * i]) * 16 + val(bytes[2 * i + 1]))
        .collect()
}

/// Split a corpus line into op + tokens (panics on a malformed line).
fn split_line(line: &str) -> (char, Vec<&str>) {
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert!(
        !parts.is_empty() && parts[0].len() == 1,
        "malformed corpus line: {line:?}"
    );
    let op = parts[0].chars().next().unwrap();
    (op, parts[1..].to_vec())
}

/// Parse the `<namehex> <flagshex>` pair used by `T`/`V` lines.
fn name_and_flag<'a>(tokens: &'a [&'a str], line: &str) -> (Vec<u8>, u32) {
    assert_eq!(tokens.len(), 2, "expected 2 tokens in {line:?}");
    let flag: u32 = u32::from_str_radix(tokens[1], 16)
        .unwrap_or_else(|e| panic!("bad flag hex in {line:?}: {e}"));
    (hex_decode(tokens[0]), flag)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `u8_textprep_str` must return exactly what the C engine writes (or
/// exactly the same errno), for every `T` corpus line.
#[test]
fn textprep_corpus_parity() {
    let corpus = read_corpus();
    let lines: Vec<String> = corpus
        .iter()
        .filter(|line| line.starts_with('T'))
        .cloned()
        .collect();
    assert!(!lines.is_empty(), "corpus has no T lines");

    let binary = compile_oracle();
    let responses = oracle_responses(&binary, &lines);

    for (line, response) in lines.iter().zip(responses) {
        let (_, tokens) = split_line(line);
        let (name, flag) = name_and_flag(&tokens, line);
        let expected = match u8_textprep_str(&name, flag) {
            Ok(out) => format!("T {}", hex_encode(&out)),
            Err(e) => format!("T ERR-{}", e.as_errno()),
        };
        assert_eq!(
            response,
            expected.trim_end(),
            "u8_textprep_str divergence on corpus line {line:?}: \
             Rust = {expected:?}, C = {response:?}"
        );
    }
}

/// `u8_validate` must return exactly what the C engine reports (validated
/// byte count, or errno), for every `V` corpus line.
#[test]
fn validate_corpus_parity() {
    let corpus = read_corpus();
    let lines: Vec<String> = corpus
        .iter()
        .filter(|line| line.starts_with('V'))
        .cloned()
        .collect();
    assert!(!lines.is_empty(), "corpus has no V lines");

    let binary = compile_oracle();
    let responses = oracle_responses(&binary, &lines);

    for (line, response) in lines.iter().zip(responses) {
        let (_, tokens) = split_line(line);
        let (name, flag) = name_and_flag(&tokens, line);
        let expected = match u8_validate(&name, flag) {
            Ok(n) => format!("V {n}"),
            Err(e) => format!("V ERR-{}", e.as_errno()),
        };
        assert_eq!(
            response,
            expected.trim_end(),
            "u8_validate divergence on corpus line {line:?}: \
             Rust = {expected:?}, C = {response:?}"
        );
    }
}

/// `u8_strcmp` must return exactly the comparison value the C engine
/// returns, and C's `errnum` must match the value pinned in the corpus,
/// for every `C` corpus line.
#[test]
fn strcmp_corpus_parity() {
    let corpus = read_corpus();
    let lines: Vec<String> = corpus
        .iter()
        .filter(|line| line.starts_with('C'))
        .cloned()
        .collect();
    assert!(!lines.is_empty(), "corpus has no C lines");

    let binary = compile_oracle();
    let responses = oracle_responses(&binary, &lines);

    for (line, response) in lines.iter().zip(responses) {
        let (_, tokens) = split_line(line);
        assert_eq!(tokens.len(), 5, "expected 5 tokens in {line:?}");
        let s1 = hex_decode(tokens[0]);
        let s2 = hex_decode(tokens[1]);
        let n: usize = tokens[2]
            .parse()
            .unwrap_or_else(|e| panic!("bad n in {line:?}: {e}"));
        let flag: u32 = u32::from_str_radix(tokens[3], 16)
            .unwrap_or_else(|e| panic!("bad flag hex in {line:?}: {e}"));
        let pinned_errnum: i32 = tokens[4]
            .parse()
            .unwrap_or_else(|e| panic!("bad pinned errnum in {line:?}: {e}"));

        let result = u8_strcmp(&s1, &s2, n, flag);
        let expected = format!("C {result} {pinned_errnum}");
        assert_eq!(
            response,
            expected.trim_end(),
            "u8_strcmp divergence on corpus line {line:?}: \
             Rust = {expected:?}, C = {response:?}"
        );
    }
}
