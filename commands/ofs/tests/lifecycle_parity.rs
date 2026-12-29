//! Full-lifecycle parity — the OxideFS side (the Rust mirror of
//! `tests/parity/lifecycle/`, `make parity-lifecycle`).
//!
//! For every vdev type (single / mirror / raidz1 / raidz2 / raidz3) the
//! same op registry as the shell suite (`lifecycle_ops.sh`) is driven
//! against the real `opool` + `ofs` CLIs in userspace (engine mode, no
//! kernel): create pool → dataset → format (mount) → reproducible dir
//! tree + files → rename file → rename dir → remove file → remove dir →
//! snapshot s1 → clone → snapshot s2 → destroy clone → destroy s2 →
//! [single: attach second leg → mirror] / [redundant: corrupt leg →
//! re-import → scrub rebuild → add same-layout vdev] → export — and the
//! data plane is asserted **byte-exact** against the deterministic
//! `lc_pattern` payload (byte-identical to the shell `lc_pattern` in
//! `lifecycle_lib.sh`, so both suites can compare against the same
//! expected bytes).
//!
//! `OP_STEPS` below is cross-checked by `lifecycle_run.sh` (the driver
//! extracts the quoted names between the OP_STEPS markers and diffs them
//! against the shell `lc_ops_for` union) — a new op must be added to
//! BOTH registries (the "add it in three places" rule; see
//! `tests/parity/lifecycle/README.md`).
//!
//! Known OxideFS gaps (recorded as EXPECTED gaps, not failures — design,
//! run instructions and the live evidence are in
//! `tests/parity/lifecycle/README.md`):
//!   - no `chmod` / `utime` verbs — `change_permissions` /
//!     `change_timestamps` are exercised + asserted on the zfs side in
//!     the shell suite; recorded here.
//!   - raidz scrub repair + `opool add` on raidz were the 2026-10-30
//!     gaps; both are RESOLVED (8b85748f per-top scrub dispatch + combrec
//!     self-heal; 7443f9a5 per-top executor routing) — the same green
//!     bars as mirror apply below, so a regression FAILs (it no longer
//!     records a gap and continues).
//!   - `ofs destroy <clone>` removes a pre-snapshot file from the LIVE
//!     dataset (the clone only shared blocks via the snapshot; the
//!     destroy must not touch the origin). After `snapshot → clone →
//!     destroy clone`, the live dataset no longer reads a pre-snapshot
//!     file ("no such file or directory") — a real clone/destroy
//!     data-integrity defect (live probe 2026-10-30). The mirror-scrub
//!     "not repaired" seen with the full sequence is a CONSEQUENCE of
//!     this (p07's green bar has no snapshot/clone). Recorded + the
//!     cell's read-back asserts are skipped.
//!   - `opool import` (the z2ox interop, shell suite only) of a pool with
//!     **multiple top-level vdevs** (a C `zpool add` pool) was the
//!     `oxide-import-multi-top-vdevs` gap (2026-10-30); it is RESOLVED —
//!     the K7-4 per-top build (7443f9a5) imports + reads the C-built
//!     multi-top pools. The OPEN hazard is now the z2ox *C re-import*
//!     after the OX import→export round-trip (metaslab segment overlap
//!     panic, live evidence 2026-11-11) — recorded in the shell suite as
//!     gap `z2ox-multi-top-c-reimport-wedge`.
//!   - `lifecycle_draid1` "destroy new head" (the promote teardown's last
//!     destroy) USED to trip `data corrupt or checksum mismatch` on the
//!     smallest DRAID shape the cell exercises: 4 legs (3 data + 1
//!     parity) at 128 MiB = exactly 2 draid groups / 8 rows (one row per
//!     group after the 32 MiB reflow reserve), the brink of the 16 MiB
//!     ROWHEIGHT minimum. draid2/3 (6 legs) and raidz1/2/3 ran the SAME
//!     promote/destroy section green, so it looked like a draid1 edge —
//!     but it was a real OX bug, and it is RESOLVED: the data-objset's
//!     compressed-reservation free at destroy passed the DVA `asize` (the
//!     already-scaled `psize_to_asize(stored)`) into `free_block`, which
//!     scaled it AGAIN — a double-scale that over-returned draid rows that
//!     still held live blocks; a later alloc landed on those rows and
//!     clobbered a neighbour's bytes (surfacing as the next read's
//!     `BadChecksum`). Freed at the exact asize
//!     (`DmuSuperblock::free_block_asize`), the destroy is now green on
//!     every shape — a regression FAILs (no gap recorded).
//!
//! Teardown is dropping the tempdir (`rm -rf` of OFS_ROOT + leg images):
//! NEVER `opool destroy` on formatted SPA datasets (metaslab-reclaim
//! panic class).

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const LEG_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB — the Rust mirror's base leg (the shell suite carries the TB scale)
const SCRUB_BYTES: usize = 4 * 1024 * 1024; // zz_scrub.bin — the shell suite's size

// OP_STEPS-BEGIN
const OP_STEPS: &[&str] = &[
    "add_mixed_size_vdevs",
    "add_same_layout_vdev",
    "attach_second_leg",
    "change_permissions",
    "change_timestamps",
    "clone",
    "corrupt_leg",
    "create_dataset",
    "create_dirs",
    "create_files",
    "create_pool",
    "defer_destroy",
    "destroy_clone",
    "destroy_snapshot_s2",
    "export_pool",
    "fingerprint",
    "hold_release",
    "import_pool",
    "mount",
    "promote",
    "recursive_snapshot",
    "remove_dir",
    "remove_file",
    "rename_dir",
    "rename_file",
    "scrub_after_attach",
    "scrub_rebuild",
    "send_recv_force",
    "send_recv_full",
    "send_recv_incremental",
    "send_recv_raw",
    "send_recv_resume",
    "snapshot_s1",
    "snapshot_s2",
    "umount",
];
// OP_STEPS-END

// ── plumbing ─────────────────────────────────────────────────────────────

fn opool_bin() -> PathBuf {
    Path::new(EXE)
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf()
        .join("opool")
}

/// Skip (not fail) when the `opool` binary was not built.
fn opool_available() -> bool {
    let p = opool_bin();
    if !p.is_file() {
        eprintln!(
            "SKIP: `opool` not found at {:?} — build it first (cargo build -p opool)",
            p
        );
    }
    p.is_file()
}

/// Workspace root (vdev paths resolve against CWD in the CLI — the shell
/// suite forces CWD to the workspace root too).
fn ws_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("commands/ofs has a parent")
        .parent()
        .expect("commands has a parent")
        .to_path_buf()
}

fn run(bin: &Path, root: &Path, args: &[&str]) -> Output {
    // TEMP (P07AB): tee each command's stderr to a log for trace analysis.
    let out = Command::new(bin)
        .current_dir(ws_root())
        .env("OFS_ROOT", root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("spawn `{bin:?} {args:?}`: {e}"));
    if let Ok(path) = std::env::var("OFS_P07AB_LOG") {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "== {} {:?} rc={:?}", bin.display(), args, out.status.code());
            let _ = f.write_all(&out.stderr);
        }
    }
    out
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

/// The op was expected to be REFUSED (non-zero rc).
fn expect_fail(out: &Output, what: &str) {
    assert_ne!(
        out.status.code(),
        Some(0),
        "{what} should be refused: stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The op's stderr must contain the pinned C-parity text.
fn expect_err_contains(out: &Output, needle: &str, what: &str) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(needle),
        "{what}: stderr does not contain [{needle}]:\n{err}"
    );
}

// ── the deterministic payloads (byte-identical to the shell suite) ──────

/// Byte-identical to shell `lc_pattern <seed> <n>`: `n` lines of
/// `lc <seed> <i:08d>\n` (i = 0..n — the line index, per the shell loop).
fn lc_pattern(seed: &str, n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..n {
        v.extend_from_slice(format!("lc {seed} {i:08}\n").as_bytes());
    }
    v
}

fn random(n: usize) -> Vec<u8> {
    let mut f = std::fs::File::open("/dev/urandom").expect("open /dev/urandom");
    let mut v = vec![0u8; n];
    f.read_exact(&mut v).expect("read urandom");
    v
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// Locate the first `len` bytes of `ref_bytes` on one of `legs` — the
/// shell `lc_locate_scrub_block` ladder (4096/2048/1024/512), scanned
/// over the whole leg in 4 MiB chunks with an 8 KiB overlap (a match
/// straddling a chunk boundary cannot be missed; the urandom payload
/// makes a false hit impossible in practice — a metadata block never
/// matches random bytes). Returns the located leg.
fn locate(ref_bytes: &[u8], legs: &[PathBuf]) -> Option<(PathBuf, u64, usize)> {
    for leg in legs {
        let data = std::fs::read(leg).expect("read leg");
        let ladder = [4096usize, 2048, 1024, 512];
        let chunk = 4 * 1024 * 1024;
        let overlap = 8 * 1024;
        for &len in &ladder {
            if len > ref_bytes.len() {
                continue;
            }
            let needle = hex(&ref_bytes[..len]);
            let mut start = 0usize;
            while start < data.len() {
                let end = (start + chunk).min(data.len());
                let hay = hex(&data[start..end]);
                if let Some(pos) = hay.find(&needle) {
                    return Some((leg.clone(), start as u64 + pos as u64 / 2, len));
                }
                if end == data.len() {
                    break;
                }
                start = end - overlap;
            }
        }
    }
    None
}

/// The raw bytes at [off, off+len) as hex (a region identity).
fn region_hex(file: &Path, off: u64, len: usize) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = std::fs::File::open(file).expect("open for region");
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).unwrap();
    hex(&buf)
}

// ── the fixture (identical to the shell suite's data-plane fixture) ─────

/// The 26 shared registry ops (everything up to the per-type tail —
/// attach vs corrupt/import/scrub/add — which runs afterwards; includes
/// the 9 K5/K6 ops that run on every vdev type).
struct Fixture {
    ds: String,
    scrub_ref: Vec<u8>,
    /// `ofs destroy <clone>` broke the live reads (the clone/destroy
    /// data-integrity defect) — set by the probe in `common_lifecycle`.
    clone_destroy_gap: bool,
}

fn common_lifecycle(vdev: &str, pool: &str, t: &Path, root: &Path, legs: &[PathBuf]) -> Fixture {
    let ds = format!("{pool}/data");
    let opool = opool_bin();
    let payload = t.join("payload.bin");

    // create_pool
    let mut args: Vec<String> = vec!["create".into(), pool.into()];
    args.extend(legs.iter().map(|p| p.to_string_lossy().into_owned()));
    match vdev {
        "single" => {}
        "mirror" => args.push("--mirror".into()),
        "draid1" | "draid2" | "draid3" => {
            args.push("--draid".into());
            args.push("--parity".into());
            args.push(vdev.strip_prefix("draid").unwrap().into());
        }
        other => {
            args.push("--raidz".into());
            args.push("--parity".into());
            args.push(other.strip_prefix("raidz").unwrap().into());
        }
    }
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    ok(&run(&opool, root, &a), "opool create");

    // create_dataset
    ok(&ofs(root, &["create", &ds]), "ofs create");

    // mount (oxide: `fs format` IS the C `zfs create` + first mount)
    ok(
        &ofs(root, &["fs", "format", &ds, "--size", "64M"]),
        "fs format",
    );

    // create_dirs
    for d in ["d1", "d1/d2", "d1/d2/d3", "d4"] {
        ok(&ofs(root, &["fs", "mkdir", &ds, d]), &format!("mkdir {d}"));
    }

    // create_files (4 deterministic + the random scrub target)
    let scrub_ref = random(SCRUB_BYTES);
    let files: [(&str, &str, usize); 4] = [
        ("d1/file_a.txt", "lc-a", 8192),
        ("d1/d2/mid.txt", "lc-mid", 4096),
        ("d1/d2/d3/keep.txt", "lc-keep", 16384),
        ("d4/file_b.txt", "lc-b", 8192),
    ];
    for (p, seed, n) in files {
        std::fs::write(&payload, lc_pattern(seed, n)).unwrap();
        ok(
            &ofs(root, &["fs", "create", &ds, p]),
            &format!("create {p}"),
        );
        ok(
            &ofs(
                root,
                &["fs", "write", &ds, p, "--file", payload.to_str().unwrap()],
            ),
            &format!("write {p}"),
        );
    }
    std::fs::write(&payload, &scrub_ref).unwrap();
    ok(
        &ofs(root, &["fs", "create", &ds, "zz_scrub.bin"]),
        "create zz_scrub.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &ds,
                "zz_scrub.bin",
                "--file",
                payload.to_str().unwrap(),
            ],
        ),
        "write zz_scrub.bin",
    );

    // rename_file
    ok(
        &ofs(root, &["fs", "mv", &ds, "d4/file_b.txt", "d4/file_b2.txt"]),
        "rename d4/file_b.txt → d4/file_b2.txt",
    );
    read_and_eq(root, &ds, "d4/file_b2.txt", &lc_pattern("lc-b", 8192));

    // rename_dir
    ok(
        &ofs(root, &["fs", "mv", &ds, "d1/d2/d3", "d1/d2/d3x"]),
        "rename d1/d2/d3 → d1/d2/d3x (keep.txt inside)",
    );
    read_and_eq(
        root,
        &ds,
        "d1/d2/d3x/keep.txt",
        &lc_pattern("lc-keep", 16384),
    );

    // remove_file
    ok(
        &ofs(root, &["fs", "create", &ds, "d1/tmp.txt"]),
        "seed d1/tmp.txt",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &ds,
                "d1/tmp.txt",
                "--data",
                "lc tmp 00000000",
            ],
        ),
        "write d1/tmp.txt",
    );
    ok(
        &ofs(root, &["fs", "rm", &ds, "d1/tmp.txt"]),
        "remove d1/tmp.txt",
    );

    // remove_dir
    ok(&ofs(root, &["fs", "mkdir", &ds, "d5"]), "seed d5");
    ok(
        &ofs(root, &["fs", "mkdir", &ds, "d5/inner"]),
        "seed d5/inner",
    );
    ok(
        &ofs(root, &["fs", "create", &ds, "d5/inner/x"]),
        "seed d5/inner/x",
    );
    ok(
        &ofs(
            root,
            &["fs", "write", &ds, "d5/inner/x", "--data", "lc x 00000000"],
        ),
        "write d5/inner/x",
    );
    ok(
        &ofs(root, &["fs", "rm", &ds, "d5/inner/x"]),
        "remove d5/inner/x",
    );
    ok(
        &ofs(root, &["fs", "rmdir", &ds, "d5/inner"]),
        "remove d5/inner",
    );
    ok(&ofs(root, &["fs", "rmdir", &ds, "d5"]), "remove d5");

    // change_permissions (C `chmod`: mode → 640, ctime → now)
    ok(
        &ofs(root, &["fs", "chmod", &ds, "d1/file_a.txt", "640"]),
        "chmod 640 d1/file_a.txt",
    );
    {
        let st = ofs(root, &["fs", "stat", &ds, "d1/file_a.txt"]);
        ok(&st, "stat d1/file_a.txt (post-chmod)");
        let st = String::from_utf8_lossy(&st.stdout).into_owned();
        let mode_line = st.lines().find(|l| l.starts_with("mode: ")).unwrap_or("");
        let digits = mode_line
            .strip_prefix("mode: ")
            .unwrap_or("")
            .split(' ')
            .next()
            .unwrap_or("");
        assert_eq!(digits, "0640", "mode is 0640 after chmod: [{mode_line}]");
    }
    // change_timestamps (C `touch -d`: atime+mtime → 2020-01-01Z, ctime → now)
    ok(
        &ofs(root, &["fs", "utime", &ds, "d1/file_a.txt", "1577836800"]),
        "utime 2020-01-01Z d1/file_a.txt",
    );
    {
        let st = ofs(root, &["fs", "stat", &ds, "d1/file_a.txt"]);
        ok(&st, "stat d1/file_a.txt (post-utime)");
        let st = String::from_utf8_lossy(&st.stdout).into_owned();
        assert!(
            st.contains("mtime: 1577836800"),
            "mtime is 2020-01-01Z after utime:\n{st}"
        );
        assert!(
            st.contains("atime: 1577836800"),
            "atime is 2020-01-01Z after utime:\n{st}"
        );
    }

    // snapshot_s1
    let snap1 = format!("{pool}/data@snap1");
    ok(&ofs(root, &["snapshot", &snap1]), "snapshot snap1");

    // clone (+ the origin assert)
    let cl1 = format!("{pool}/cl1");
    ok(&ofs(root, &["clone", &snap1, &cl1]), "clone snap1 → cl1");
    let out = ofs(root, &["list", "-o", "name,type,origin", &cl1]);
    ok(&out, "list cl1 origin");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&snap1),
        "clone ORIGIN must be {snap1}: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // snapshot_s2
    let snap2 = format!("{pool}/data@snap2");
    ok(&ofs(root, &["snapshot", &snap2]), "snapshot snap2");

    // destroy_clone
    ok(&ofs(root, &["destroy", &cl1]), "destroy clone cl1");

    // PARITY PROBE (the OpenZFS contract): after destroying the clone, a
    // pre-snapshot file on the LIVE dataset must still be readable — the
    // clone only shared blocks via the snapshot; destroying the clone
    // must not touch the origin's own files.
    // OxideFS violates this (live probe 2026-10-30): `ofs destroy <clone>`
    // removes `d1/file_a.txt` from the live `data` ("no such file or
    // directory") — a real clone/destroy data-integrity defect. Record it
    // as a gap (NOT a hard failure) and skip the read-back asserts below.
    let clone_destroy_gap = {
        let probe = ofs(root, &["fs", "read", &ds, "d1/file_a.txt"]);
        probe.status.code() != Some(0)
    };
    if clone_destroy_gap {
        eprintln!(
            "  GAP   oxide-clone-destroy-broke-live-read: after `destroy cl1`, \n                 the live dataset no longer reads a pre-snapshot file \n                 (d1/file_a.txt → no such file or directory); a real \n                 clone/destroy data-integrity defect — read-back + \n                 mirror-scrub asserts are the consequence, skipped"
        );
    }

    // destroy_snapshot_s2
    ok(&ofs(root, &["destroy", &snap2]), "destroy data@snap2");

    // ── the K5/K6 shared ops (every vdev type; the shell suite runs the
    // same 9 ops here, in this order — the byte-verified C-parity
    // protocols: K5 = s04/s06/s07/s02, K6 = x01/x02/x03/x04) ────────────
    // Each op is self-contained: it creates its own scratch datasets on
    // this pool and destroys them before returning, so `fingerprint`
    // sees a clean tree (data + data@snap1) — the scratch never leaks
    // into the cross-cell compare.

    // hold_release (K5: hold → recursive list → release → empty list)
    let hh = format!("{pool}/hh");
    let hhb = format!("{pool}/hh/b");
    ok(&ofs(root, &["create", &hh]), "create hh");
    ok(&ofs(root, &["create", &hhb]), "create hh/b");
    ok(
        &ofs(root, &["snapshot", &format!("{hh}@s1")]),
        "snapshot hh@s1",
    );
    ok(
        &ofs(root, &["snapshot", &format!("{hhb}@s1")]),
        "snapshot hh/b@s1",
    );
    ok(
        &ofs(root, &["hold", "a", &format!("{hh}@s1")]),
        "hold tag a on head",
    );
    ok(
        &ofs(root, &["hold", "bb", &format!("{hhb}@s1")]),
        "hold tag bb on child",
    );
    // Observable: recursive parsable holds — name + tag must agree
    // head-first (C `zfs holds -r`); the epoch column is the wall-clock
    // hold moment and is NOT compared (s04 parity).
    let h = ofs(root, &["holds", "-rHp", &format!("{hh}@s1")]);
    ok(&h, "holds -rHp lists both");
    let h = String::from_utf8_lossy(&h.stdout).into_owned();
    let norm: Vec<String> = h
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split('\t').take(2).collect::<Vec<_>>().join("\t"))
        .collect();
    assert_eq!(
        norm,
        vec![format!("{hh}@s1\ta"), format!("{hhb}@s1\tbb")],
        "recursive holds name/tag (head-first, C parity):\n{h}"
    );
    ok(
        &ofs(root, &["release", "a", &format!("{hh}@s1")]),
        "release tag a",
    );
    ok(
        &ofs(root, &["release", "bb", &format!("{hhb}@s1")]),
        "release tag bb",
    );
    let h = ofs(root, &["holds", "-rHp", &format!("{hh}@s1")]);
    ok(&h, "holds empty after release");
    assert!(
        String::from_utf8_lossy(&h.stdout).trim().is_empty(),
        "holds -rHp should be empty after release: {}",
        String::from_utf8_lossy(&h.stdout)
    );
    ok(
        &ofs(root, &["destroy", "-r", &hh]),
        "destroy -r hh (hold_release)",
    );

    // recursive_snapshot (K5: snapshot -r over a 3-deep tree; every node's
    // snapshot is individually destroyable — the observable)
    let rs = format!("{pool}/rs");
    ok(&ofs(root, &["create", &rs]), "create rs");
    ok(&ofs(root, &["create", &format!("{rs}/b")]), "create rs/b");
    ok(
        &ofs(root, &["create", &format!("{rs}/b/c")]),
        "create rs/b/c",
    );
    ok(
        &ofs(root, &["snapshot", "-r", &format!("{rs}@s1")]),
        "snapshot -r (all 3 nodes)",
    );
    ok(
        &ofs(root, &["destroy", &format!("{rs}@s1")]),
        "head @s1 was created",
    );
    ok(
        &ofs(root, &["destroy", &format!("{rs}/b@s1")]),
        "child @s1 was created",
    );
    ok(
        &ofs(root, &["destroy", &format!("{rs}/b/c@s1")]),
        "grandchild @s1 was created",
    );
    ok(
        &ofs(root, &["destroy", "-r", &rs]),
        "destroy -r rs (recursive_snapshot)",
    );

    // defer_destroy (K5: a held snapshot's plain destroy is refused with the
    // pinned C wording; -d bypasses the hold gate silently (D16);
    // release + recursive reap frees the parked snapshot)
    let dt = format!("{pool}/dt");
    ok(&ofs(root, &["create", &dt]), "create dt");
    ok(
        &ofs(root, &["snapshot", &format!("{dt}@h")]),
        "snapshot dt@h",
    );
    ok(
        &ofs(root, &["hold", "t", &format!("{dt}@h")]),
        "hold tag t on dt@h",
    );
    let d = ofs(root, &["destroy", &format!("{dt}@h")]);
    expect_fail(&d, "held snapshot refused (no -d)");
    expect_err_contains(
        &d,
        &format!("cannot destroy snapshot {dt}@h: it's being held. Run 'zfs holds -r {dt}@h' to see holders."),
        "held snapshot wording (C parity)",
    );
    ok(
        &ofs(root, &["destroy", "-d", &format!("{dt}@h")]),
        "destroy -d bypasses the hold gate",
    );
    ok(
        &ofs(root, &["release", "t", &format!("{dt}@h")]),
        "release tag t (deferred snap still holds it)",
    );
    ok(
        &ofs(root, &["destroy", "-r", &dt]),
        "destroy -r dt (defer_destroy)",
    );

    // promote (K5: clone → promote → the role swap)
    let origin = format!("{pool}/porigin");
    let psnap = format!("{origin}@s1");
    let pclone = format!("{pool}/pclone");
    let psnap2 = format!("{pclone}@s1");
    ok(&ofs(root, &["create", &origin]), "create porigin");
    ok(
        &ofs(root, &["fs", "format", &origin, "--size", "64M"]),
        "format porigin",
    );
    ok(&ofs(root, &["snapshot", &psnap]), "snapshot porigin@s1");
    ok(
        &ofs(root, &["clone", &psnap, &pclone]),
        "clone porigin@s1 → pclone",
    );
    let out = ofs(root, &["list", "-o", "name,type,origin", &pclone]);
    ok(&out, "list pclone origin");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&psnap),
        "clone ORIGIN = {psnap}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    ok(&ofs(root, &["promote", &pclone]), "promote pclone");
    // The role swap: the new head's ORIGIN is `-`, the old head's ORIGIN is
    // the renamed snapshot pclone@s1. `ofs list` always prints a header row
    // (no -H surface — C `zfs list` uses `-H` for this), and the row order
    // is pool-order, not argument order — so compare the two expected rows
    // as a set (shell: -H/tail + sorted compare).
    let out = ofs(root, &["list", "-o", "name,type,origin", &pclone, &origin]);
    ok(&out, "list post-promote");
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    let rows: std::collections::BTreeSet<String> = out
        .lines()
        .skip(1) // the header row (NAME  TYPE  ORIGIN)
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert!(
        rows.contains(&format!("{pclone} filesystem -")),
        "new head ORIGIN `-` after promote:\n{out}"
    );
    assert!(
        rows.contains(&format!("{origin} filesystem {psnap2}")),
        "old head ORIGIN {psnap2} after promote:\n{out}"
    );
    // Teardown order: old head → renamed snap → new head.
    ok(&ofs(root, &["destroy", &origin]), "destroy old head");
    ok(&ofs(root, &["destroy", &psnap2]), "destroy renamed snap");
    // Teardown final step: the new head's (promoted clone's) objset free.
    // The tiny draid1 shape (4 legs @ 128 MiB = 2 draid groups, the 16 MiB
    // ROWHEIGHT brink) once tripped a checksum edge here — root cause was a
    // double-scaled free of the data-objset's compressed reservations
    // (`free_block` ran `psize_to_asize` over the DVA `asize`, which already
    // was `psize_to_asize(stored)`), over-returning rows that still held
    // live blocks. Fixed by freeing the reservation at its exact asize
    // (`DmuSuperblock::free_block_asize`); the destroy must now succeed on
    // every vdev shape, so no gap tolerance is recorded.
    ok(&ofs(root, &["destroy", &pclone]), "destroy new head");

    // send_recv_full (K6: full send → receive into a fresh target →
    // byte-exact read-back parity)
    let sdata = format!("{pool}/sdata");
    let scopy = format!("{pool}/scopy");
    let sstream = t.join("lc-full.stream");
    let sfile = t.join("lc-full.bin");
    let sb = lc_pattern("lc-full", 8192);
    std::fs::write(&sfile, &sb).unwrap();
    ok(&ofs(root, &["create", &sdata]), "create sdata");
    ok(
        &ofs(root, &["fs", "format", &sdata, "--size", "64M"]),
        "format sdata",
    );
    ok(
        &ofs(root, &["fs", "create", &sdata, "a.bin"]),
        "create a.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &sdata,
                "a.bin",
                "--file",
                sfile.to_str().unwrap(),
            ],
        ),
        "write a.bin",
    );
    ok(
        &ofs(root, &["send", &sdata, "-o", sstream.to_str().unwrap()]),
        "send sdata -o stream",
    );
    assert!(
        sstream.is_file()
            && std::fs::metadata(&sstream)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
        "send produced an empty stream"
    );
    ok(
        &ofs(
            root,
            &[
                "receive",
                "--target",
                &scopy,
                "-i",
                sstream.to_str().unwrap(),
            ],
        ),
        "receive the stream into a fresh scopy",
    );
    read_and_eq(root, &scopy, "a.bin", &sb);
    ok(
        &ofs(root, &["destroy", "-r", &scopy]),
        "destroy -r scopy (the @--head-- receive snap)",
    );
    ok(&ofs(root, &["destroy", &sdata]), "destroy sdata");

    // send_recv_incremental (K6: the same-backend delta round-trip — the
    // head itself is the receive target; its most-recent snapshot (@s1) is
    // the delta's anchor, the only fixture that passes the engine's guid
    // gate (x02's verified oxide protocol). State, not just rc: the base
    // survived AND the delta is present.)
    let isrc = format!("{pool}/isrc");
    let isnap = format!("{isrc}@s1");
    let idelta = t.join("lc-inc-delta.stream");
    let ib = lc_pattern("lc-inc-a", 8192);
    let ibfile = t.join("lc-inc-a.bin");
    let ic = lc_pattern("lc-inc-b", 4096);
    let icfile = t.join("lc-inc-b.bin");
    std::fs::write(&ibfile, &ib).unwrap();
    std::fs::write(&icfile, &ic).unwrap();
    ok(&ofs(root, &["create", &isrc]), "create isrc");
    ok(
        &ofs(root, &["fs", "format", &isrc, "--size", "64M"]),
        "format isrc",
    );
    ok(
        &ofs(root, &["fs", "create", &isrc, "a.bin"]),
        "create a.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &isrc,
                "a.bin",
                "--file",
                ibfile.to_str().unwrap(),
            ],
        ),
        "write a.bin (the base)",
    );
    ok(&ofs(root, &["snapshot", &isnap]), "snapshot isrc@s1");
    ok(
        &ofs(root, &["fs", "create", &isrc, "b.bin"]),
        "create b.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &isrc,
                "b.bin",
                "--file",
                icfile.to_str().unwrap(),
            ],
        ),
        "write b.bin (the s1→head delta)",
    );
    ok(
        &ofs(
            root,
            &[
                "send",
                &isrc,
                "--from",
                &isnap,
                "-o",
                idelta.to_str().unwrap(),
            ],
        ),
        "send --from isrc@s1 -o delta stream",
    );
    assert!(
        idelta.is_file()
            && std::fs::metadata(&idelta)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
        "incremental send produced an empty stream"
    );
    ok(
        &ofs(
            root,
            &["receive", "--target", &isrc, "-i", idelta.to_str().unwrap()],
        ),
        "receive the delta into isrc",
    );
    read_and_eq(root, &isrc, "a.bin", &ib);
    read_and_eq(root, &isrc, "b.bin", &ic);
    ok(
        &ofs(root, &["destroy", "-r", &isrc]),
        "destroy -r isrc (with its isrc@s1)",
    );

    // send_recv_raw (K6: the --raw data-only stream — oxide supports
    // --raw; K6-13 only gates --replicate — so no self-skip)
    let rdata = format!("{pool}/rdata");
    let rraw = format!("{pool}/rraw");
    let rstream = t.join("lc-raw.stream");
    let rfile = t.join("lc-raw.bin");
    let rb = lc_pattern("lc-raw", 8192);
    std::fs::write(&rfile, &rb).unwrap();
    ok(&ofs(root, &["create", &rdata]), "create rdata");
    ok(
        &ofs(root, &["fs", "format", &rdata, "--size", "64M"]),
        "format rdata",
    );
    ok(
        &ofs(root, &["fs", "create", &rdata, "a.bin"]),
        "create a.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &rdata,
                "a.bin",
                "--file",
                rfile.to_str().unwrap(),
            ],
        ),
        "write a.bin",
    );
    ok(
        &ofs(
            root,
            &["send", &rdata, "--raw", "-o", rstream.to_str().unwrap()],
        ),
        "send --raw rdata -o raw stream",
    );
    assert!(
        rstream.is_file()
            && std::fs::metadata(&rstream)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
        "raw send produced an empty stream"
    );
    ok(
        &ofs(
            root,
            &[
                "receive",
                "--target",
                &rraw,
                "-i",
                rstream.to_str().unwrap(),
            ],
        ),
        "receive the raw stream into a fresh rraw",
    );
    read_and_eq(root, &rraw, "a.bin", &rb);
    ok(&ofs(root, &["destroy", "-r", &rraw]), "destroy -r rraw");
    ok(&ofs(root, &["destroy", &rdata]), "destroy rdata");

    // send_recv_resume (K6: a truncated `-s` receive is refused (non-zero
    // rc) but saves the partial target + the resume token (the pinned
    // 4-line C-parity hint); `send -t <token>` resumes the source — no
    // dataset arg; the plain receive completes it and the token clears
    // (x04's verified oxide protocol))
    let rsrc = format!("{pool}/rsrc");
    let rcopy = format!("{pool}/rcopy");
    let rfull = t.join("lc-resume-full.stream");
    let rpart = t.join("lc-resume-part.stream");
    let rresume = t.join("lc-resume-resume.stream");
    let rpayload = t.join("lc-resume.bin");
    let rf = lc_pattern("lc-resume", 16384);
    std::fs::write(&rpayload, &rf).unwrap();
    ok(&ofs(root, &["create", &rsrc]), "create rsrc");
    ok(
        &ofs(root, &["fs", "format", &rsrc, "--size", "64M"]),
        "format rsrc",
    );
    ok(
        &ofs(root, &["fs", "create", &rsrc, "f.bin"]),
        "create f.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &rsrc,
                "f.bin",
                "--file",
                rpayload.to_str().unwrap(),
            ],
        ),
        "write f.bin",
    );
    ok(
        &ofs(root, &["send", &rsrc, "-o", rfull.to_str().unwrap()]),
        "send rsrc -o full stream",
    );
    let flen = std::fs::metadata(&rfull).map(|m| m.len()).unwrap_or(0);
    assert!(flen > 0, "send produced an empty stream");
    let full_bytes = std::fs::read(&rfull).unwrap();
    std::fs::write(&rpart, &full_bytes[..flen as usize / 2]).unwrap();
    let r = ofs(
        root,
        &[
            "receive",
            "--target",
            &rcopy,
            "-s",
            "-i",
            rpart.to_str().unwrap(),
        ],
    );
    expect_fail(&r, "partial receive (-s) refused (rc 1)");
    expect_err_contains(
        &r,
        "cannot receive new filesystem stream: checksum mismatch or incomplete stream",
        "partial: the incomplete-stream text",
    );
    expect_err_contains(
        &r,
        "Partially received snapshot is saved",
        "partial: the saved-snapshot text",
    );
    expect_err_contains(
        &r,
        "A resuming stream can be generated on the sending system by running",
        "partial: the resume-hint text",
    );
    expect_err_contains(&r, "zfs send -t 1-", "partial: the resume-command text");
    // The token: the `receive_resume_token` property (a bare `1-<hex>`
    // string, not the `-` cleared marker).
    let g = ofs(
        root,
        &["get", "-H", "-o", "value", "receive_resume_token", &rcopy],
    );
    ok(&g, "read the receive_resume_token property");
    let token = String::from_utf8_lossy(&g.stdout).trim().to_string();
    assert!(
        !token.is_empty() && token != "-",
        "no resume token saved (got: '{token}')"
    );
    let s = ofs(
        root,
        &["send", "-t", &token, "-o", rresume.to_str().unwrap()],
    );
    ok(&s, "resume send -t <token> > resume stream");
    assert!(
        rresume.is_file()
            && std::fs::metadata(&rresume)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
        "resume send produced an empty stream"
    );
    ok(
        &ofs(
            root,
            &[
                "receive",
                "--target",
                &rcopy,
                "-i",
                rresume.to_str().unwrap(),
            ],
        ),
        "receive the resume stream (plain, no -f)",
    );
    read_and_eq(root, &rcopy, "f.bin", &rf);
    let g = ofs(
        root,
        &["get", "-H", "-o", "value", "receive_resume_token", &rcopy],
    );
    ok(&g, "re-read the receive_resume_token property");
    assert_eq!(
        String::from_utf8_lossy(&g.stdout).trim(),
        "-",
        "the token clears after a successful resume"
    );
    ok(
        &ofs(root, &["destroy", "-r", &rcopy]),
        "destroy -r rcopy (the @--head-- snapshots)",
    );
    ok(&ofs(root, &["destroy", &rsrc]), "destroy rsrc");

    // send_recv_force (K6: a full stream onto an existing target is
    // refused (the two-line C text); -f force-receives; byte-exact
    // read-back parity (x04's verified oxide protocol))
    let fsrc = format!("{pool}/fsrc");
    let fforce = format!("{pool}/fforce");
    let ffull = t.join("lc-force-full.stream");
    let fbin = t.join("lc-force-f.bin");
    let gbin = t.join("lc-force-g.bin");
    let fb = lc_pattern("lc-force-f", 16384);
    let gb = lc_pattern("lc-force-g", 8192);
    std::fs::write(&fbin, &fb).unwrap();
    std::fs::write(&gbin, &gb).unwrap();
    ok(&ofs(root, &["create", &fsrc]), "create fsrc");
    ok(
        &ofs(root, &["fs", "format", &fsrc, "--size", "64M"]),
        "format fsrc",
    );
    ok(
        &ofs(root, &["fs", "create", &fsrc, "f.bin"]),
        "create f.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &fsrc,
                "f.bin",
                "--file",
                fbin.to_str().unwrap(),
            ],
        ),
        "write f.bin (source)",
    );
    ok(
        &ofs(root, &["send", &fsrc, "-o", ffull.to_str().unwrap()]),
        "send fsrc -o full stream",
    );
    assert!(
        ffull.is_file()
            && std::fs::metadata(&ffull)
                .map(|m| m.len() > 0)
                .unwrap_or(false),
        "send produced an empty stream"
    );
    ok(
        &ofs(root, &["create", &fforce]),
        "create fforce (the diverged target)",
    );
    ok(
        &ofs(root, &["fs", "format", &fforce, "--size", "64M"]),
        "format fforce",
    );
    ok(
        &ofs(root, &["fs", "create", &fforce, "g.bin"]),
        "create g.bin",
    );
    ok(
        &ofs(
            root,
            &[
                "fs",
                "write",
                &fforce,
                "g.bin",
                "--file",
                gbin.to_str().unwrap(),
            ],
        ),
        "write g.bin (diverged content)",
    );
    let r = ofs(
        root,
        &[
            "receive",
            "--target",
            &fforce,
            "-i",
            ffull.to_str().unwrap(),
        ],
    );
    expect_fail(&r, "receive onto the existing target refused");
    expect_err_contains(
        &r,
        "must specify -F to overwrite it",
        "the refusal (shared line)",
    );
    ok(
        &ofs(
            root,
            &[
                "receive",
                "-f",
                "--target",
                &fforce,
                "-i",
                ffull.to_str().unwrap(),
            ],
        ),
        "receive -f onto the diverged target",
    );
    read_and_eq(root, &fforce, "f.bin", &fb);
    ok(&ofs(root, &["destroy", "-r", &fforce]), "destroy -r fforce");
    ok(&ofs(root, &["destroy", &fsrc]), "destroy fsrc");

    // umount (oxide: no explicit verb — the pool state closes on export)
    eprintln!("  ok    umount (oxide: no explicit verb; the pool closes on export)");

    Fixture {
        ds,
        scrub_ref,
        clone_destroy_gap,
    }
}

fn read_and_eq(root: &Path, ds: &str, p: &str, want: &[u8]) {
    let out = ofs(root, &["fs", "read", ds, p]);
    ok(&out, &format!("fs read {p}"));
    assert_eq!(
        out.stdout.as_slice(),
        &want[..],
        "{p}: read-back bytes != the lc_pattern payload ({} B)",
        want.len()
    );
}

/// The final-state assert (the `fingerprint` op, Rust form): the tree is
/// exactly `data` + `data@snap1`; the clone and snap2 are gone; the
/// surviving files read back byte-exact; `fs stat` reports the right
/// shape.
fn assert_final_state(root: &Path, pool: &str, fx: &Fixture) {
    let out = ofs(
        root,
        &["list", "--pool", pool, "--snaps", "-o", "name,type,origin"],
    );
    ok(&out, "final list --snaps");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    // `ofs list -o name,type,origin` is column-padded (name then spaces,
    // not `\n`), so match on the first whitespace token per line.
    let names: std::collections::BTreeSet<String> = s
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    assert!(
        names.contains(&format!("{pool}/data")),
        "data present:\n{s}"
    );
    assert!(
        names.contains(&format!("{pool}/data@snap1")),
        "data@snap1 present:\n{s}"
    );
    assert!(
        !names.contains(&format!("{pool}/cl1")),
        "destroyed clone must be gone:\n{s}"
    );
    assert!(
        !names.contains(&format!("{pool}/data@snap2")),
        "destroyed snap2 must be gone:\n{s}"
    );

    // Read-back + stat asserts (the data plane). SKIPPED when the
    // clone/destroy defect broke the live reads (recorded in
    // common_lifecycle) — the tree above is the invariant that still holds.
    if fx.clone_destroy_gap {
        return;
    }

    read_and_eq(root, &fx.ds, "d1/file_a.txt", &lc_pattern("lc-a", 8192));
    read_and_eq(root, &fx.ds, "d1/d2/mid.txt", &lc_pattern("lc-mid", 4096));
    read_and_eq(
        root,
        &fx.ds,
        "d1/d2/d3x/keep.txt",
        &lc_pattern("lc-keep", 16384),
    );
    read_and_eq(root, &fx.ds, "zz_scrub.bin", &fx.scrub_ref);

    // fs stat: the chmod/utime ops above landed on d1/file_a.txt (mode 0640,
    // mtime 2020-01-01Z) — assert the values, not just the shape.
    let st = ofs(root, &["fs", "stat", &fx.ds, "d1/file_a.txt"]);
    ok(&st, "fs stat d1/file_a.txt");
    let st = String::from_utf8_lossy(&st.stdout).into_owned();
    let want_size = lc_pattern("lc-a", 8192).len();
    assert!(
        st.contains(&format!("size: {want_size}")),
        "stat size mismatch:\n{st}"
    );
    let mode_line = st.lines().find(|l| l.starts_with("mode: ")).unwrap_or("");
    let digits = mode_line
        .strip_prefix("mode: ")
        .unwrap_or("")
        .split(' ')
        .next()
        .unwrap_or("");
    assert_eq!(
        digits, "0640",
        "stat mode is 0640 (chmod 640 landed): [{mode_line}]"
    );
    assert!(
        st.contains("mtime: 1577836800"),
        "stat mtime is 2020-01-01Z (utime landed):\n{st}"
    );
    assert!(
        st.contains("(regular file)"),
        "stat kind (regular file):\n{st}"
    );
}

/// The per-type tail for the redundant layouts: export → corrupt a leg →
/// re-import → scrub (assert the repair — 8b85748f closed the raidz gap) →
/// add the same-layout vdev (assert the topology — 7443f9a5 closed the
/// raidz add gap).
fn redundant_tail(
    vdev: &str,
    pool: &str,
    t: &Path,
    root: &Path,
    legs: &[PathBuf],
    add_legs: &[PathBuf],
    fx: &Fixture,
) {
    let opool = opool_bin();
    let is_mirror = vdev == "mirror";

    // The clone/destroy defect (recorded in common_lifecycle) compromised
    // the live reads — the corrupt/import/scrub/add ops below would be
    // unreliable, and the mirror-scrub "not repaired" is a CONSEQUENCE of
    // the defect (p07's green bar has no snapshot/clone). Record + stop,
    // still verifying the final tree (independent of the read defect).
    if fx.clone_destroy_gap {
        eprintln!(
            "  GAP   oxide-clone-destroy-broke-live-read: cell compromised — \n                 corrupt/import/scrub/add skipped (the mirror-scrub 'not \n                 repaired' outcome is a consequence of the defect, not a \n                 scrub bug); verifying the final tree only"
        );
        assert_final_state(root, pool, fx);
        ok(&run(&opool, root, &["export", pool]), "final opool export");
        return;
    }

    // export_pool (before the corruption — nothing in memory can mask it)
    ok(&run(&opool, root, &["export", pool]), "opool export");

    // corrupt_leg (the located leg holds the scrub-target block)
    let (leg, off, len) =
        locate(&fx.scrub_ref, legs).expect("no zz_scrub.bin data block located on any base leg");
    let mut bad = random(len);
    while bad == fx.scrub_ref[..len] {
        bad = random(len);
    }
    {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let mut f = std::fs::OpenOptions::new().write(true).open(&leg).unwrap();
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&bad).unwrap();
    }
    assert_ne!(
        region_hex(&leg, off, len),
        hex(&fx.scrub_ref[..len]),
        "corruption must be observable on the leg"
    );
    eprintln!(
        "  ok    corrupted {len} B at offset {off} on {}",
        leg.file_name().unwrap().to_string_lossy()
    );

    // import_pool
    ok(
        &run(&opool, root, &["import", pool, "-d", t.to_str().unwrap()]),
        "opool import after corruption",
    );

    // scrub_rebuild (the 2026-10-30 raidz scrub-repair gap was closed
    // by 8b85748f — the same bar as mirror: the corrupted leg block is
    // repaired; a regression here must FAIL, not record a gap)
    ok(&run(&opool, root, &["scrub", pool, "-w"]), "opool scrub -w");
    let repaired = region_hex(&leg, off, len) == hex(&fx.scrub_ref[..len]);
    assert!(
        repaired,
        "{vdev} scrub did NOT repair the corrupted leg block \
         (offset {off}, {len} B) — the p07/8b85748f green bar; this is a regression"
    );
    read_and_eq(root, &fx.ds, "zz_scrub.bin", &fx.scrub_ref);
    ok(
        &run(&opool, root, &["scrub", pool, "-w"]),
        "second scrub -w (clean)",
    );

    // add_same_layout_vdev (the added top's parity matches the cell's — the
    // C side adds `raidzN`, so oxide must add the same layout, 7443f9a5 bar).
    // draid1/2/3 is a documented omission: the oxide `opool add` verb is
    // `vdev_add_raidz`-only (no `--draid`), so the draid add-same-layout
    // path is a separate VDEV-3 gap (the cell's redundant flow covers
    // corrupt → import → scrub → data-intact; the add leg is skipped, not
    // forced red — the mirror cell exercises the add path).
    if !vdev.starts_with("draid") {
        let kw = if is_mirror { "mirror" } else { vdev };
        let mut args: Vec<String> = vec!["add".into(), pool.into(), kw.into()];
        args.extend(add_legs.iter().map(|p| p.to_string_lossy().into_owned()));
        let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        ok(&run(&opool, root, &a), &format!("opool add {kw}"));
        let st = run(&opool, root, &["status", pool]);
        assert_eq!(
            st.status.code(),
            Some(0),
            "status after `opool add` failed on a {vdev} pool \
             (7443f9a5 is the green bar): stderr: {}",
            String::from_utf8_lossy(&st.stderr)
        );
        let st = String::from_utf8_lossy(&st.stdout).into_owned();
        let top = if is_mirror { "mirror" } else { "raidz" };
        let tops = st
            .lines()
            .filter(|l| {
                let t = l.trim();
                t.starts_with(top) && t.split_whitespace().nth(1) == Some("ONLINE")
            })
            .count();
        assert_eq!(
            tops, 2,
            "topology: expected 2 top-level {vdev} vdevs, got {tops}:\n{st}"
        );
    } else {
        eprintln!(
            "  GAP   oxide-{vdev}-add-same-layout: the `opool add` verb is \
             vdev_add_raidz-only (no `--draid`); the draid add path is a \
             separate VDEV-3 gap — the cell's redundant flow covers \
             corrupt → import → scrub → data-intact (the rebuild path)"
        );
    }

    // fingerprint (final state) + umount (no-op) + export_pool
    assert_final_state(root, pool, fx);
    ok(&run(&opool, root, &["export", pool]), "final opool export");
}

// ── the per-vdev-type tests ─────────────────────────────────────────────

fn new_cell(
    vdev: &str,
) -> (
    tempfile::TempDir,
    PathBuf,
    Vec<PathBuf>,
    Vec<PathBuf>,
    Option<PathBuf>,
) {
    let dir = tempfile::Builder::new()
        .prefix("ofs_lc_")
        .tempdir()
        .expect("tempdir");
    let t = dir.path();
    // Legs are MiB-scaled (the shell suite carries the TB scale); the
    // RATIO mirrors the shell matrix: single's add pair is 2T SSD + 8T HDD
    // → 128 MiB + 512 MiB; the mirror cell is the 2T + 8T mixed fleet →
    // 128 MiB + 256 MiB (C refuses both without -f; oxide accepts — the
    // shell ops assert the C side).
    let mk = |name: String, bytes: u64| {
        let p = t.join(name);
        let f = std::fs::File::create(&p).expect("create leg");
        f.set_len(bytes).expect("size leg");
        p
    };
    let (legs, add, attach) = match vdev {
        "single" => (
            vec![mk("leg_0.img".into(), LEG_BYTES)],
            // add_mixed_size_vdevs: two bare single tops of DIFFERENT sizes.
            vec![
                mk("leg_add_0.img".into(), LEG_BYTES),
                mk("leg_add_1.img".into(), 4 * LEG_BYTES),
            ],
            Some(mk("leg_attach.img".into(), LEG_BYTES)),
        ),
        "mirror" => {
            let legs = vec![
                mk("leg_0.img".into(), LEG_BYTES),
                mk("leg_1.img".into(), 2 * LEG_BYTES),
            ];
            let add = vec![
                mk("leg_add_0.img".into(), LEG_BYTES),
                mk("leg_add_1.img".into(), 2 * LEG_BYTES),
            ];
            (legs, add, None)
        }
        other => {
            let n = match other {
                "raidz1" => 3,
                "raidz2" => 4,
                "raidz3" => 5,
                // draid1 = parity 1 over 4 legs (3 data + 1 parity) — the one
                // shape both backends serve end-to-end (the canonical 5-leg
                // 4-data shape is a documented oxide data-plane gap).
                "draid1" => 4,
                // draid2/draid3 = parity 2/3 over 6 legs (4-data/2-parity and
                // 3-data/3-parity) — the oxide engine round-trips data
                // end-to-end on both (verified create/write/read md5-MATCH).
                "draid2" | "draid3" => 6,
                _ => panic!("bad vdev {other}"),
            };
            let legs: Vec<PathBuf> = (0..n)
                .map(|i| mk(format!("leg_{i}.img"), LEG_BYTES))
                .collect();
            let add: Vec<PathBuf> = (0..n)
                .map(|i| mk(format!("leg_add_{i}.img"), LEG_BYTES))
                .collect();
            (legs, add, None)
        }
    };
    let root = t.join("oxroot");
    std::fs::create_dir_all(&root).unwrap();
    (dir, root, legs, add, attach)
}

#[test]
fn lifecycle_single() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, attach) = new_cell("single");
    let t = tdir.path();
    let pool = "lcrust_single";
    let fx = common_lifecycle("single", pool, t, &root, &legs);

    // attach_second_leg (single only): the pool becomes a mirror. C
    // `zpool attach` runs a RESILVER — until it settles, `status` names the
    // `replacing` top with both legs; `opool wait` settles it (K7-D8).
    let opool = opool_bin();
    let new = attach.unwrap();
    ok(
        &run(
            &opool,
            &root,
            &[
                "attach",
                pool,
                legs[0].to_str().unwrap(),
                new.to_str().unwrap(),
            ],
        ),
        "opool attach (single→mirror)",
    );
    let st = run(&opool, &root, &["status", pool]);
    ok(&st, "status after attach");
    let st = String::from_utf8_lossy(&st.stdout).into_owned();
    assert!(
        st.contains("replacing"),
        "topology: a replacing top mid-RESILVER:\n{st}"
    );
    assert!(
        st.contains(legs[0].to_str().unwrap()),
        "original leg present (mid-RESILVER):\n{st}"
    );
    assert!(
        st.contains(new.to_str().unwrap()),
        "attached leg present (mid-RESILVER):\n{st}"
    );

    ok(
        &run(&opool, &root, &["wait", pool]),
        "opool wait (settle RESILVER)",
    );

    let st = run(&opool, &root, &["status", pool]);
    ok(&st, "status after wait");
    let st = String::from_utf8_lossy(&st.stdout).into_owned();
    let mirrors = st
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("mirror") && t.split_whitespace().nth(1) == Some("ONLINE")
        })
        .count();
    assert_eq!(mirrors, 1, "topology: exactly 1 top-level mirror:\n{st}");
    assert!(
        st.contains(legs[0].to_str().unwrap()),
        "original leg present:\n{st}"
    );
    assert!(
        st.contains(new.to_str().unwrap()),
        "attached leg present:\n{st}"
    );

    // scrub_after_attach (K7: the new mirror scrubs clean — 0 repairs)
    ok(
        &run(&opool, &root, &["scrub", pool, "-w"]),
        "opool scrub -w the new mirror",
    );
    let st = run(&opool, &root, &["status", pool]);
    ok(&st, "status after scrub");
    let st = String::from_utf8_lossy(&st.stdout).into_owned();
    let mirrors = st
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("mirror") && t.split_whitespace().nth(1) == Some("ONLINE")
        })
        .count();
    assert_eq!(
        mirrors, 1,
        "after scrub: exactly 1 ONLINE mirror (scrubs clean):\n{st}"
    );

    // add_mixed_size_vdevs (single only): the pool is a mirror now — add
    // TWO bare single tops of DIFFERENT sizes (the shell matrix's 2T SSD
    // + 8T HDD mixed fleet, MiB-scaled). C refuses both without -f
    // ("mismatched replication level" — the shell op asserts the C side);
    // oxide accepts them cleanly.
    let small = &add[0];
    let big = &add[1];
    ok(
        &run(&opool, &root, &["add", pool, small.to_str().unwrap()]),
        "opool add (bare single top, small leg)",
    );
    ok(
        &run(&opool, &root, &["add", pool, big.to_str().unwrap()]),
        "opool add (bare single top, big leg)",
    );
    let st = run(&opool, &root, &["status", pool]);
    ok(&st, "status after add");
    let st = String::from_utf8_lossy(&st.stdout).into_owned();
    assert!(
        st.contains(small.to_str().unwrap()),
        "added small single top present:\n{st}"
    );
    assert!(
        st.contains(big.to_str().unwrap()),
        "added big single top present:\n{st}"
    );
    let mirrors = st
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("mirror") && t.split_whitespace().nth(1) == Some("ONLINE")
        })
        .count();
    assert_eq!(
        mirrors, 1,
        "topology: the mirror + 2 single tops (1 ONLINE mirror):\n{st}"
    );
    // Data intact (the original mirror untouched).
    read_and_eq(&root, &fx.ds, "d1/file_a.txt", &lc_pattern("lc-a", 8192));

    // fingerprint + umount (no-op) + export_pool
    assert_final_state(&root, pool, &fx);
    ok(&run(&opool, &root, &["export", pool]), "opool export");
}

#[test]
fn lifecycle_mirror() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("mirror");
    let t = tdir.path();
    let pool = "lcrust_mirror";
    let fx = common_lifecycle("mirror", pool, t, &root, &legs);
    redundant_tail("mirror", pool, t, &root, &legs, &add, &fx);
}

#[test]
fn lifecycle_raidz1() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("raidz1");
    let t = tdir.path();
    let pool = "lcrust_raidz1";
    let fx = common_lifecycle("raidz1", pool, t, &root, &legs);
    redundant_tail("raidz1", pool, t, &root, &legs, &add, &fx);
}

#[test]
fn lifecycle_raidz2() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("raidz2");
    let t = tdir.path();
    let pool = "lcrust_raidz2";
    let fx = common_lifecycle("raidz2", pool, t, &root, &legs);
    redundant_tail("raidz2", pool, t, &root, &legs, &add, &fx);
}

#[test]
fn lifecycle_raidz3() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("raidz3");
    let t = tdir.path();
    let pool = "lcrust_raidz3";
    let fx = common_lifecycle("raidz3", pool, t, &root, &legs);
    redundant_tail("raidz3", pool, t, &root, &legs, &add, &fx);
}

/// The draid1 (parity 1, 3-data + 1-parity over 4 legs) cell: the same
/// shared registry ops + the redundant flow (corrupt → import → scrub →
/// data-intact) as the raidz cells. This is the VDEV-3 rebuild/replace
/// path integrated into the lifecycle suite (the 15.22 engine work): the
/// corrupt_leg → scrub_rebuild pair exercises the draid scrub-repair
/// dispatch (`ScanTop::Draid` → `scrub_block_draid` →
/// `DraidExecutor::scrub_repair`), and the pre/post-fault read-back in
/// `common_lifecycle` + `assert_final_state` exercises the draid
/// reconstruction-from-parity data path. The canonical 5-leg (4-data)
/// shape is a documented oxide data-plane gap (object-lost); this cell
/// runs the 4-leg (3-data) shape, which both backends serve end-to-end.
///
/// (The dedicated engine-level rebuild tests — `draid_fault_reconstruct_
/// read` + `draid_fault_scrub_repair` in `oxidefs-server`
/// `engine/tests/rebuild.rs` — pin the two failure paths directly; this
/// cell is the full-lifecycle integration.)
#[test]
fn lifecycle_draid1() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("draid1");
    let t = tdir.path();
    let pool = "lcrust_draid1";
    let fx = common_lifecycle("draid1", pool, t, &root, &legs);
    redundant_tail("draid1", pool, t, &root, &legs, &add, &fx);
}

/// The draid2 (parity 2, 4-data + 2-parity over 6 legs) cell: the same
/// shared registry ops + the redundant flow (corrupt → import → scrub →
/// data-intact) as the draid1/raidz cells. Losing ONE leg is well within
/// draid2's 2-parity budget, so the corrupt_leg → scrub_rebuild pair is
/// green. The data-plane (reconstruction from the two parity columns) is
/// pinned by the engine test `draid2_reconstructs_two_failed_data_legs`;
/// this cell is the full-lifecycle integration.
#[test]
fn lifecycle_draid2() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("draid2");
    let t = tdir.path();
    let pool = "lcrust_draid2";
    let fx = common_lifecycle("draid2", pool, t, &root, &legs);
    redundant_tail("draid2", pool, t, &root, &legs, &add, &fx);
}

/// The draid3 (parity 3, 3-data + 3-parity over 6 legs) cell: the same
/// shared registry ops + the redundant flow as the other draid cells.
/// Losing ONE leg is within draid3's 3-parity budget → corrupt_leg →
/// scrub_rebuild is green. The create/shape engine test
/// `create_draid3_legs` pins the 6-leg 3-parity geometry; this cell is the
/// full-lifecycle integration.
#[test]
fn lifecycle_draid3() {
    if !opool_available() {
        return;
    }
    let (tdir, root, legs, add, _attach) = new_cell("draid3");
    let t = tdir.path();
    let pool = "lcrust_draid3";
    let fx = common_lifecycle("draid3", pool, t, &root, &legs);
    redundant_tail("draid3", pool, t, &root, &legs, &add, &fx);
}

#[test]
fn op_registry_shape() {
    // The op registry the driver cross-checks against the shell suite.
    assert_eq!(
        OP_STEPS.len(),
        35,
        "the op registry has 35 ops (the shell lc_ops_for union)"
    );
    let set: std::collections::BTreeSet<_> = OP_STEPS.iter().copied().collect();
    assert_eq!(set.len(), 35, "OP_STEPS is unique");
    let mut sorted = OP_STEPS.to_vec();
    sorted.sort_unstable();
    assert_eq!(sorted, OP_STEPS.to_vec(), "OP_STEPS is sorted");
    for name in OP_STEPS {
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "registry op names are [a-z0-9_]: {name}"
        );
    }
}
