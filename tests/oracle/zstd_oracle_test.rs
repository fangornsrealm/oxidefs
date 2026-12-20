//! Zstd on-disk-format parity test against the OpenZFS C codec (T4a of
//! `PLAN_LAYER_01_missing_algorithms`, the C-oracle gate for the
//! `oxidefs_zfs::compress` zstd path).
//!
//! This test is the source of truth that the Rust zstd codec is
//! **interoperable** with the OpenZFS C zstd codec
//! (`zfs_zstd_compress_impl` / `zfs_zstd_decompress_level_buf`,
//! `module/zstd/zfs_zstd.c`), compiled against the system libzstd. It works
//! in two layers:
//!
//! 1. **Compile** `zstd_golden.c` (a self-contained C file in the same
//!    directory that is a 1:1 userspace port of the C codec) into a
//!    runnable oracle binary, linked with `-lzstd`.
//! 2. **Cross-check** — run both directions:
//!    - C compresses a payload → Rust `zstd_decompress` must expand it to
//!      the exact payload, and Rust's header decode must match the
//!      (level, version) the C oracle reports;
//!    - Rust `zstd_compress` → the C oracle must decompress the block to
//!      the exact payload, with the stored level matching;
//!    - `zstd_get_hdrmeta` / `zstd_enum_to_level` must agree with the C
//!      `zfs_get_hdrmeta` / `zstd_enum_to_level` on the full input range;
//!    - the C oracle's corruption gates (level, c_len/size, short header,
//!      exact-length) must agree with Rust's on the same malformed blocks,
//!      and trailing padding must be tolerated by both.
//!
//! zstd output is *not* byte-for-byte reproducible across zstd versions and
//! implementations, so compressed-bytes identity is deliberately **not**
//! asserted: the parity gate is the on-disk format + decompressed-data
//! identity + header metadata (which is the direction that must interop
//! with OpenZFS).
//!
//! Requires a C compiler on `PATH` and libzstd >= 1.5
//! (`ZSTD_f_zstd1_magicless`). The oracle compile is serialised with an
//! advisory `flock(2)` lockfile (mirroring `tests/abi/abi_test.rs`).

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use oxidefs_zfs::compress::{
    zstd_compress, zstd_decompress, zstd_enum_to_level, zstd_get_hdrmeta, zstd_header, ZSTD_HDR_LEN,
};

/// The C source of the oracle, relative to the crate's manifest dir.
const ORACLE_C_REL: &str = "../../tests/oracle/zstd_golden.c";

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

/// Path to the C oracle source. Honors the `ZSTD_ORACLE_C` override so the
/// test can be pointed at a different oracle if needed.
fn oracle_c_path() -> PathBuf {
    if let Some(override_path) = env::var_os("ZSTD_ORACLE_C") {
        return PathBuf::from(override_path);
    }
    manifest_dir().join(ORACLE_C_REL)
}

/// Find a C compiler on `PATH`. Tries the common names in priority order:
/// `cc`, `gcc`, `clang`. Honors the `C_COMPILER` environment variable (a
/// convention from the `cc` crate / CMake) if set.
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

/// Compile `zstd_golden.c` into a runnable oracle binary (linked with
/// `-lzstd`).
///
/// Returns `None` (and prints a note) when the **libzstd development files**
/// are not installable on this machine (no `zstd.h`, or no `-lzstd`) — the
/// oracle is a cross-implementation parity gate that *needs* the system
/// libzstd, and a machine without the dev files simply cannot run it. The
/// caller treats `None` as "skip", so `cargo test` stays green there. A
/// genuine compile failure (a real `zstd_golden.c` bug) still fails the
/// test.
///
/// The test functions in this file run in parallel and each calls
/// `compile_oracle()`, so the compile step must be safe against concurrent
/// invocations. We use two mechanisms (mirroring `tests/abi/abi_test.rs`):
///
/// 1. **Freshness check** — if the output binary already exists and is
///    newer than the C source, skip recompilation entirely.
/// 2. **`flock(2)` lockfile** — if the source is newer than the output (or
///    the output is missing), acquire an exclusive advisory lock on a
///    sibling `.lock` file before invoking the compiler, serialising the
///    compiler invocations.
fn compile_oracle() -> Option<PathBuf> {
    let src = oracle_c_path();
    assert!(
        src.exists(),
        "zstd oracle C source not found at {src:?}. \
         Set ZSTD_ORACLE_C to point at a valid zstd_golden.c, or run from \
         a checkout that contains tests/oracle/zstd_golden.c."
    );

    let out = std::env::temp_dir().join("oxidefs_zstd_oracle");
    let lock_path = std::env::temp_dir().join("oxidefs_zstd_oracle.lock");

    // Fast path: binary already exists and is newer than the source.
    if is_fresh(&src, &out) {
        return Some(out);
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
        let compiler = find_c_compiler();
        // On some systems (notably FreeBSD with a /usr/local libzstd from
        // pkg) the libzstd **dev** files (`zstd.h`, `libzstd.so`) live in a
        // non-default prefix. If the header is there, pass -I/-L for the
        // prefix so the parity gate runs instead of skipping.
        let mut extra_args: Vec<String> = Vec::new();
        let prefixes = ["/usr/local", "/opt/local", "/usr/local/opt/zstd"];
        for p in prefixes {
            if std::path::Path::new(&format!("{p}/include/zstd.h")).exists() {
                extra_args.push(format!("-I{p}/include"));
                extra_args.push(format!("-L{p}/lib"));
                break;
            }
        }
        let mut cmd = Command::new(&compiler);
        for a in &extra_args {
            cmd.arg(a);
        }
        cmd.arg(&src)
            .arg("-o")
            .arg(&out)
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror")
            .arg("-lzstd");
        let output = cmd
            .output()
            .unwrap_or_else(|e| panic!("failed to execute C compiler {compiler:?}: {e}"));
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            // A *missing-dev-files* build failure (no `zstd.h` / no `-lzstd`)
            // means this machine cannot run the oracle → skip it, not fail.
            // Any *other* failure is a real `zstd_golden.c` bug → fail.
            let missing_dev_files = stderr.contains("zstd.h")
                || stderr.contains("No such file")
                || stderr.contains("cannot find")
                || stderr.contains("library 'zstd'")
                || stdout.contains("zstd.h");
            if missing_dev_files {
                eprintln!(
                    "note: skipping the zstd C-oracle parity gate — the \
                     libzstd development files are not installable on this \
                     machine (compiler output: {stderr}{stdout}). The \
                     Rust-side zstd unit/proptest coverage still runs."
                );
                unsafe {
                    libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
                }
                return None;
            }
            panic!(
                "C compiler failed to build the zstd oracle (a genuine \
                 zstd_golden.c bug): {}{}",
                stdout, stderr
            );
        }
    }

    // Release the lock (also released on process exit, but be tidy).
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }

    Some(out)
}

/// Run the oracle binary with the given arguments (after the mode name)
/// and parse the `key=value ...` stdout lines into per-line maps.
fn run_oracle(binary: &Path, args: &[String]) -> Vec<BTreeMap<String, String>> {
    let mut cmd = Command::new(binary);
    for arg in args {
        cmd.arg(arg);
    }
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to execute zstd oracle {binary:?}: {e}"));
    assert!(
        output.status.success(),
        "zstd oracle exited with {}: stderr = {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("oracle output is UTF-8");
    stdout
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            Some(
                line.split_whitespace()
                    .map(|token| {
                        let (key, value) = token.split_once('=').unwrap_or_else(|| {
                            panic!("oracle produced a malformed line: {line:?}")
                        });
                        (key.to_string(), value.to_string())
                    })
                    .collect::<BTreeMap<String, String>>(),
            )
        })
        .collect()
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

/// Hex-decode `s` (whitespace tolerated).
fn hex_decode(s: &str) -> Vec<u8> {
    let digits: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    assert_eq!(digits.len() % 2, 0, "hex string must be even-length");
    (0..digits.len() / 2)
        .map(|i| {
            let hi = (digits[2 * i] as char).to_digit(16).unwrap() as u8;
            let lo = (digits[2 * i + 1] as char).to_digit(16).unwrap() as u8;
            hi * 16 + lo
        })
        .collect()
}

/// The test payload: 64 KiB of a period-7 pattern.
///
/// A period-7 pattern compresses well at *every* level (including the FAST
/// levels, see the `compress.rs` unit tests), so both the C and the Rust
/// compressors succeed on it, and 64 KiB is large enough that the frame
/// easily fits the C `s_len - 8` destination bound.
fn test_payload() -> Vec<u8> {
    const LEN: usize = 64 * 1024;
    const PATTERN: [u8; 7] = [0x4F, 0x78, 0x69, 0x64, 0x65, 0x46, 0x53];
    (0..LEN).map(|i| PATTERN[i % 7]).collect()
}

/// Write `data` as a hex file in the system temp dir (unique per call, so
/// parallel tests cannot clobber each other) and return its path string.
fn write_hex_file(data: &[u8]) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("oxidefs_zstd_oracle_{id}.hex"));
    fs::write(&path, hex_encode(data))
        .unwrap_or_else(|e| panic!("failed to write hex file {path:?}: {e}"));
    path.to_string_lossy().into_owned()
}

/// Run the oracle's `decompress` mode on `block` with the expected
/// decompressed length `out_len`, returning the parsed result line.
fn c_decompress_line(binary: &Path, block: &[u8], out_len: usize) -> BTreeMap<String, String> {
    let hexfile = write_hex_file(block);
    let args = vec!["decompress".to_string(), hexfile, out_len.to_string()];
    let lines = run_oracle(binary, &args);
    assert_eq!(lines.len(), 1, "oracle decompress must print one line");
    lines.into_iter().next().unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// C compresses → Rust decompresses: byte identity, and the Rust header
/// decode (level, version) must match what the C oracle reports.
#[test]
fn c_compress_then_rust_decompress_is_byte_identical() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let payload = test_payload();
    let hexfile = write_hex_file(&payload);
    for &level in [1u8, 3, 19, 103].iter() {
        let args = vec!["compress".to_string(), hexfile.clone(), level.to_string()];
        let line = run_oracle(&bin, &args).pop().unwrap();
        assert_eq!(
            line.get("stored_uncompressed").map(String::as_str),
            Some("0"),
            "C oracle must compress the 64 KiB payload at level {level}: {line:?}"
        );

        let c_level: u8 = line["level"].parse().expect("C reports the level");
        let c_version: u32 = line["version"].parse().expect("C reports the version");
        assert_eq!(
            c_level, level,
            "C oracle must store the enum level it was given"
        );
        assert!(
            c_version <= 0x00FF_FFFF,
            "C ZSTD version must fit the 24-bit field: {c_version}"
        );

        let block = hex_decode(&line["block"]);
        let (c_len, rust_level, rust_version) =
            zstd_header(&block).expect("block must hold the 8-byte header");
        assert_eq!(
            rust_level, c_level,
            "Rust header level decode must match the C oracle (level {level})"
        );
        assert_eq!(
            rust_version, c_version,
            "Rust header version decode must match the C oracle (level {level})"
        );
        assert_eq!(
            block.len(),
            ZSTD_HDR_LEN + c_len as usize,
            "C block must be exactly header + c_len frame bytes"
        );

        let got = zstd_decompress(&block, payload.len()).unwrap_or_else(|e| {
            panic!("Rust zstd_decompress must decode the C-produced block at level {level}: {e}")
        });
        assert_eq!(
            got, payload,
            "C→Rust round-trip must be byte-identical at level {level}"
        );
    }
}

/// Rust compresses → C decompresses: byte identity, and the level the C
/// oracle reports from the header must be the enum level Rust was given.
#[test]
fn rust_compress_then_c_decompress_is_byte_identical() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let payload = test_payload();
    for &level in [1u8, 3, 19, 103].iter() {
        let block = zstd_compress(&payload, level)
            .unwrap_or_else(|| panic!("Rust zstd_compress must succeed at level {level}"));
        let line = c_decompress_line(&bin, &block, payload.len());
        assert_eq!(
            line.get("ok").map(String::as_str),
            Some("1"),
            "C oracle must decompress the Rust-produced block at level {level}: {line:?}"
        );
        assert_eq!(
            line.get("level").map(String::as_str),
            Some(level.to_string().as_str()),
            "C oracle must read back the same enum level Rust stored"
        );
        let plain = hex_decode(&line["plain"]);
        assert_eq!(
            plain, payload,
            "Rust→C round-trip must be byte-identical at level {level}"
        );
    }
}

/// `zstd_get_hdrmeta` (Rust) must agree with `zfs_get_hdrmeta` (C oracle)
/// on the key header-word vectors, covering all four zero-byte shift
/// positions (0, 1, 2, 3) and the no-zero-byte fallback.
#[test]
fn hdrmeta_parity_with_c() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let vectors: [u32; 6] = [
        0x0300_28A5, // level 3, v1.4.5 — shift 1 (the header-comment example)
        0x0028_A503, // the big-endian legacy layout — shift 0
        0x0929_1B00, // shift 3
        0x0129_0009, // shift 1
        0xFFFF_FFFF, // no zero byte → (0, 0) in the C `default` arm
        0x0102_0300, // shift 0
    ];
    let args: Vec<String> = std::iter::once("hdrmeta".to_string())
        .chain(vectors.iter().map(|v| format!("{v:08X}")))
        .collect();
    let lines = run_oracle(&bin, &args);
    assert_eq!(lines.len(), vectors.len());
    for (i, (line, raw)) in lines.iter().zip(vectors.iter()).enumerate() {
        assert_eq!(
            line.get("i").map(String::as_str),
            Some(i.to_string().as_str()),
            "hdrmeta line {i}"
        );
        let (level, version) = zstd_get_hdrmeta(*raw);
        assert_eq!(
            line.get("level").map(String::as_str),
            Some(level.to_string().as_str()),
            "hdrmeta level parity at raw={raw:#010X}"
        );
        assert_eq!(
            line.get("version").map(String::as_str),
            Some(version.to_string().as_str()),
            "hdrmeta version parity at raw={raw:#010X}"
        );
    }
}

/// `zstd_enum_to_level` (Rust) must agree with `zstd_enum_to_level` (C
/// oracle) for the **entire** `u8` range.
#[test]
fn enum_to_level_parity_with_c_full_range() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let args: Vec<String> = std::iter::once("enumtolevel".to_string())
        .chain((0u8..=255).map(|n| n.to_string()))
        .collect();
    let lines = run_oracle(&bin, &args);
    assert_eq!(lines.len(), 256);
    for (i, line) in lines.iter().enumerate() {
        let level = i as u8;
        assert_eq!(
            line.get("i").map(String::as_str),
            Some(i.to_string().as_str())
        );
        assert_eq!(
            line.get("n").map(String::as_str),
            Some(level.to_string().as_str())
        );
        match zstd_enum_to_level(level) {
            Some(zstd_level) => {
                assert_eq!(
                    line.get("zstd_level").map(String::as_str),
                    Some(zstd_level.to_string().as_str()),
                    "enum_to_level parity at level {level}"
                );
                assert_eq!(line.get("invalid"), None);
            }
            None => {
                assert_eq!(
                    line.get("invalid").map(String::as_str),
                    Some("1"),
                    "enum_to_level parity at level {level}"
                );
                assert_eq!(line.get("zstd_level"), None);
            }
        }
    }
}

/// The C oracle's corruption gates must agree with Rust's on the same
/// malformed blocks: invalid level, oversize `c_len`, a truncated frame,
/// a short header, and a wrong expected length.
#[test]
fn c_and_rust_reject_the_same_corrupt_blocks() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let payload = test_payload();
    let block = zstd_compress(&payload, 3).expect("compress must succeed");

    // Invalid level byte (RESERVE=101): the C level gate fails, and so
    // must Rust's.
    let mut bad = block.clone();
    bad[4] = 101;
    let line = c_decompress_line(&bin, &bad, payload.len());
    assert_eq!(line.get("ok").map(String::as_str), Some("0"));
    assert_eq!(
        line.get("stage").map(String::as_str),
        Some("level"),
        "C must fail at the level gate: {line:?}"
    );
    assert!(
        zstd_decompress(&bad, payload.len()).is_err(),
        "Rust must reject the same invalid-level block"
    );

    // c_len = u32::MAX: the C size gate fails, and so must Rust's.
    let mut bad = block.clone();
    bad[0..4].copy_from_slice(&u32::MAX.to_be_bytes());
    let line = c_decompress_line(&bin, &bad, payload.len());
    assert_eq!(line.get("ok").map(String::as_str), Some("0"));
    assert_eq!(
        line.get("stage").map(String::as_str),
        Some("size"),
        "C must fail at the c_len gate: {line:?}"
    );
    assert!(
        zstd_decompress(&bad, payload.len()).is_err(),
        "Rust must reject the same c_len-overflow block"
    );

    // Truncated frame: the C size gate fails, and so must Rust's.
    let bad = &block[..block.len() - 4];
    let line = c_decompress_line(&bin, bad, payload.len());
    assert_eq!(line.get("ok").map(String::as_str), Some("0"));
    assert_eq!(
        line.get("stage").map(String::as_str),
        Some("size"),
        "C must fail the truncated frame at the c_len gate: {line:?}"
    );
    assert!(
        zstd_decompress(bad, payload.len()).is_err(),
        "Rust must reject the same truncated block"
    );

    // Header shorter than 8 bytes: the C header gate fails, and so must
    // Rust's.
    let bad = &block[..7];
    let line = c_decompress_line(&bin, bad, payload.len());
    assert_eq!(line.get("ok").map(String::as_str), Some("0"));
    assert_eq!(
        line.get("stage").map(String::as_str),
        Some("header"),
        "C must fail the short header: {line:?}"
    );
    assert!(
        zstd_decompress(bad, payload.len()).is_err(),
        "Rust must reject the same short-header block"
    );

    // Wrong expected length: the frame decodes to the payload size, which
    // is not the requested `out_len` — the C exact-length gate fails, and
    // so must Rust's.
    let line = c_decompress_line(&bin, &block, payload.len() + 1);
    assert_eq!(
        line.get("ok").map(String::as_str),
        Some("0"),
        "C must fail the wrong-length request: {line:?}"
    );
    assert!(
        zstd_decompress(&block, payload.len() + 1).is_err(),
        "Rust must reject the same wrong-length request"
    );
}

/// Trailing padding after the frame is *tolerated* by the C decompress
/// path (as in `zfs_zstd_decompress_level_buf`) — the C oracle must
/// expand a padded Rust block to exactly the payload.
#[test]
fn c_tolerates_trailing_padding_on_rust_block() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };
    let payload = test_payload();
    let mut block = zstd_compress(&payload, 3).expect("compress must succeed");
    block.extend_from_slice(&[0xAA; 16]);

    let line = c_decompress_line(&bin, &block, payload.len());
    assert_eq!(
        line.get("ok").map(String::as_str),
        Some("1"),
        "C oracle must tolerate trailing padding: {line:?}"
    );
    assert_eq!(
        line.get("level").map(String::as_str),
        Some("3"),
        "C oracle must read back the stored level"
    );
    assert_eq!(
        hex_decode(&line["plain"]),
        payload,
        "padded Rust block must still expand to exactly the payload"
    );
}

/// A small incompressible payload does not fit a frame within the C
/// `s_len - 8` destination bound: the C writer bails ("store
/// uncompressed"), and Rust must agree with `None` on the same input.
#[test]
fn c_and_rust_agree_small_incompressible_is_stored_uncompressed() {
    let Some(bin) = compile_oracle() else {
        eprintln!("note: zstd C-oracle unavailable on this machine; skipping");
        return;
    };

    // 100 pseudo-random bytes (LCG stream): incompressible, and too small
    // for the frame to fit in `s_len - 8` at any level.
    let mut small = Vec::with_capacity(100);
    let mut x: u64 = 0x1234_5678_9ABC_DEF0;
    for _ in 0..100 {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        small.push((x >> 33) as u8);
    }

    let hexfile = write_hex_file(&small);
    let args = vec!["compress".to_string(), hexfile, "3".to_string()];
    let line = run_oracle(&bin, &args).pop().unwrap();
    assert_eq!(
        line.get("stored_uncompressed").map(String::as_str),
        Some("1"),
        "C oracle must bail (store uncompressed) on the small incompressible input: {line:?}"
    );
    assert!(
        zstd_compress(&small, 3).is_none(),
        "Rust must agree with C: this payload is stored uncompressed"
    );
}
