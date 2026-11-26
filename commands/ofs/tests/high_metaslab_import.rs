//! Regression: metaslabs past the first `metaslab_array` block must survive
//! a re-import (the 64 GiB leg double-allocation, `lc_single_ox` failing at
//! `create d5/inner/x` with `data corrupt or checksum mismatch`).
//!
//! Root cause (fixed 2026-11-26): the C-import seam read the
//! `metaslab_array` object with a single-block `Objset::read` — the body is
//! one LE u64 per metaslab in full 512-byte blocks, so past 64 metaslabs
//! (vdev > 32 GiB, `ms_shift = 29`) everything from array block 1 on was
//! silently dropped: metaslabs 64+ imported as all-free and the next sync
//! re-handed out their allocated bytes, clobbering live dnodes/ZAPs.
//! `fetch_space_maps` had the same shape for multi-block space-map bodies.
//!
//! This test needs a vdev with more than 64 metaslabs — the smallest is
//! > 32 GiB (`metaslab_shift_for` is 29 there), so it is file-backed
//! (a sparse leg; only the written blocks are real disk) exactly like the
//! shell suite's 64 GiB cell. The 128 MiB `lifecycle_parity` legs are
//! below the threshold and cannot catch this.
//!
//! Sequence (every CLI invocation is a fresh process — the re-import
//! boundary the bug crossed):
//!   1. one dataset, a batch of small `mkdir`s — empirically each
//!      dataset-charging op advances the allocation ~3 metaslabs, so 32
//!      ops cross the 64-map boundary (the 2026-11-26 bisect crossed it
//!      at op ~22, on a 64 GiB leg);
//!   2. the bisect's failing tail verbatim — `mkdir d5`, `mkdir d5/inner`,
//!      `create d5/inner/x`, `write`; with the bug the `create` dies on a
//!      clobbered parent (double-allocation of the high-metaslab head);
//!   3. read-backs in fresh processes: `d5/inner/x` (written by the
//!      previous process over high metaslabs) and an early file (its
//!      blocks may sit in high metaslabs too — the re-handed bytes used
//!      to land exactly there).

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
/// 64 GiB — the bisect's leg size (78–127 metaslabs at `ms_shift = 29`;
/// the 32 GiB boundary is metaslab 64). Sparse: `set_len` reserves no
/// real disk until a block is written.
const LEG_BYTES: u64 = 64 * 1024u64 * 1024 * 1024;

fn opool_bin() -> PathBuf {
    Path::new(EXE)
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf()
        .join("opool")
}

fn opool_available() -> bool {
    opool_bin().is_file()
}

/// Workspace root (vdev paths resolve against CWD in the CLI).
fn ws_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("commands/ofs has a parent")
        .parent()
        .expect("commands has a parent")
        .to_path_buf()
}

fn run(bin: &Path, root: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .current_dir(ws_root())
        .env("OFS_ROOT", root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("spawn `{bin:?} {args:?}`: {e}"))
}

fn ofs(root: &Path, args: &[&str]) -> Output {
    run(Path::new(EXE), root, args)
}

fn ok(out: &Output, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "{what}: rc={:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Read the file back in a FRESH process and assert the bytes.
fn read_and_eq(root: &Path, ds: &str, p: &str, want: &[u8]) {
    let out = ofs(root, &["fs", "read", ds, p]);
    ok(&out, &format!("fs read {p}"));
    assert_eq!(
        out.stdout.as_slice(),
        &want[..],
        "{p}: read-back bytes != the payload ({} B)",
        want.len()
    );
}

/// `n` lines of `lc <seed> <i:08d>\n` (the suite's deterministic pattern).
fn lc_pattern(seed: &str, n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..n {
        v.extend_from_slice(format!("lc {seed} {i:08}\n").as_bytes());
    }
    v
}

#[test]
fn high_metaslab_maps_survive_reimport() {
    if !opool_available() {
        eprintln!(
            "SKIP: `opool` not found at {:?} — build it first (cargo build -p opool)",
            opool_bin()
        );
        return;
    }
    let tdir = tempfile::Builder::new()
        .prefix("ofs_high_ms_")
        .tempdir()
        .expect("tempdir");
    let t = tdir.path();
    let root = t.join("root");
    std::fs::create_dir_all(&root).expect("root");

    // The sparse leg (the CLI takes the path; the engine vdev is created
    // at the file's existing size).
    let leg = t.join("leg64.img");
    {
        let f = std::fs::File::create(&leg).expect("create leg");
        f.set_len(LEG_BYTES).expect("size leg");
    }

    let opool = opool_bin();
    let pool = "p_high_ms";
    let ds = format!("{pool}/data");
    ok(
        &run(&opool, &root, &["create", pool, leg.to_str().unwrap()]),
        "opool create",
    );
    ok(&ofs(&root, &["create", &ds]), "ofs create");
    ok(
        &ofs(&root, &["fs", "format", &ds, "--size", "64M"]),
        "fs format",
    );

    // An early file whose blocks we verify at the end (with the bug, its
    // high-metaslab blocks were the first to be re-handed out).
    let early = lc_pattern("lc-early", 4096);
    let payload = t.join("payload.bin");
    std::fs::write(&payload, &early).unwrap();
    ok(
        &ofs(&root, &["fs", "create", &ds, "early.txt"]),
        "create early.txt",
    );
    ok(
        &ofs(
            &root,
            &[
                "fs",
                "write",
                &ds,
                "early.txt",
                "--file",
                payload.to_str().unwrap(),
            ],
        ),
        "write early.txt",
    );

    // Cross the 64-metaslab boundary (each dataset-charging op advances
    // the allocation ~3 metaslabs empirically — 32 ops clears it with
    // margin; the pre-fix bisect crossed at op ~22).
    for i in 0..32 {
        let d = format!("m{i:02}");
        ok(
            &ofs(&root, &["fs", "mkdir", &ds, &d]),
            &format!("mkdir {d}"),
        );
    }

    // The bisect's failing tail — each op a fresh process (the re-import
    // boundary). With the bug, `create d5/inner/x` dies on a clobbered
    // parent dnode/ZAP (`data corrupt or checksum mismatch`).
    ok(&ofs(&root, &["fs", "mkdir", &ds, "d5"]), "mkdir d5");
    ok(
        &ofs(&root, &["fs", "mkdir", &ds, "d5/inner"]),
        "mkdir d5/inner",
    );
    let x = b"lc x 00000000".to_vec();
    ok(
        &ofs(&root, &["fs", "create", &ds, "d5/inner/x"]),
        "create d5/inner/x",
    );
    ok(
        &ofs(
            &root,
            &["fs", "write", &ds, "d5/inner/x", "--data", "lc x 00000000"],
        ),
        "write d5/inner/x",
    );

    // Read-backs in fresh processes (the re-import that used to lose the
    // high-metaslab space maps re-hands out their bytes before these reads
    // verify them).
    read_and_eq(&root, &ds, "d5/inner/x", &x);
    read_and_eq(&root, &ds, "early.txt", &early);
}
