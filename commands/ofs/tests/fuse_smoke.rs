//! FUSE smoke — mount a dataset through `oxidefsd` (the full FUSE driver
//! over the FreeBSD `fusefs` kernel driver, driven by libfuse3) and
//! verify the POSIX data path against the engine ground truth.
//!
//! The daemon runs the **C commit procedure**: every mutating op commits
//! the dataset's superblock into the backing pool and syncs the SPA (C
//! `dmu_tx_commit` → `dsl_dataset_sync` + `dsl_pool_sync`, synchronous in
//! the write path), then re-opens the dataset over the now-current pool.
//! The pool is therefore durable the moment a write returns — the
//! on-disk state is consistent for a concurrent reader and survives a
//! hard daemon kill (crash-consistent), for **both** dataset shapes:
//!
//! * **Standalone** (vdev-backed) — write-through, already durable; the
//!   commit is a no-op.
//! * **In-pool** (C-layout, `<pool>/<ds>`) — the per-op adopt + `pool.sync()`
//!   keeps the C-visible dnode array + uberblock current.
//!
//! Both are exercised here (standalone + in-pool), each asserting the
//! POSIX session (create / write / mkdir / nested / rename / unlink /
//! getattr) against the engine view after a clean unmount, plus a second
//! mount round-trip.
//!
//! A single FUSE mount is the **sole writer** of its dataset (the C model
//! serialises all dataset writes in-kernel; here the daemon is the only
//! accessor of a mounted dataset), so the test does not mix a mounted
//! in-pool dataset with a concurrent engine *write* to the same dataset.
//!
//! Root: the mount needs root — resolved as `sudo` || `doas` (whichever
//! is available), matching the shell suite's privilege-integration pass
//! (commit 1e6eb24). The test auto-skips when no privilege helper is
//! present or when the `fusefs` module is absent (both are host
//! conditions the test cannot set up itself).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");

/// `oxidefsd` lives next to `ofs` in the `target/` build dir.
fn daemon_bin() -> PathBuf {
    Path::new(EXE)
        .parent()
        .expect("exe has a parent")
        .join("oxidefsd")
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

/// The privilege helper: `sudo` first, then `doas` — the first one found
/// on `PATH`; `None` if neither exists (the test skips).
fn priv_helper() -> Option<String> {
    let paths = std::env::var_os("PATH")?;
    for h in ["sudo", "doas"] {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(h);
            if cand.is_file() {
                return Some(cand.display().to_string());
            }
        }
    }
    None
}

/// `kldstat -n fusefs` — the module is loaded (or builtin).
fn fusefs_loaded() -> bool {
    Command::new("kldstat")
        .args(["-n", "fusefs"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `<helper> kldload fusefs` (a no-op / rc 1 when already loaded).
fn fusefs_load() -> bool {
    let helper = match priv_helper() {
        Some(h) => h,
        None => return false,
    };
    Command::new(helper)
        .args(["kldload", "fusefs"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map(|o| o.status.success() || o.status.code() == Some(1))
        .unwrap_or(false)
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

/// Spawn `oxidefsd` (privileged) for `dataset` and wait for the mount to
/// come up. Returns the daemon `Child`.
fn mount(t: &Path, root: &Path, dataset: &str, daemon: &Path) -> std::process::Child {
    let mp = t.join("mp");
    fs::create_dir_all(&mp).expect("create mountpoint");
    let helper = priv_helper().expect("priv helper (checked by caller)");
    let mut c = Command::new(&helper);
    c.args([
        daemon.to_str().unwrap(),
        "--root",
        root.to_str().unwrap(),
        "--dataset",
        dataset,
        "--mountpoint",
        mp.to_str().unwrap(),
        "--allow-other",
    ])
    .current_dir(ws_root())
    .env("OFS_ROOT", root)
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let mut child = c
        .spawn()
        .unwrap_or_else(|e| panic!("spawn daemon: {e}"));
    // Wait for the mount to appear (libfuse3 mounts inside the daemon).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let mounted = Command::new("mount")
            .arg("-l")
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.contains(mp.to_str().unwrap()))
            })
            .unwrap_or(false);
        if mounted {
            break;
        }
        let dead = child.try_wait().ok().flatten().is_some();
        assert!(!dead, "daemon exited before the mount came up");
        assert!(
            std::time::Instant::now() < deadline,
            "mount did not come up within 15 s"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    child
}

/// Unmount (privileged) and wait for the daemon to exit — a clean unmount
/// is the daemon's normal exit path (`fuse_main` returns, `commit_session`
/// runs, the process exits).
fn unmount(mp: &Path, child: &mut std::process::Child) {
    let helper = priv_helper().expect("priv helper (checked by caller)");
    let _ = Command::new(&helper)
        .args(["umount", mp.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemon did not exit within 10 s of the unmount"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// `ls` a directory — the entry names, sorted (POSIX, no engine).
fn posix_ls(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("readdir {dir:?}: {e}"))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The host gates (FreeBSD + sudo||doas + daemon built + fusefs loadable).
/// Returns `false` (and prints the skip reason) when a precondition is a
/// host condition the test cannot set up; `true` to proceed.
fn gate(name: &str) -> bool {
    #[cfg(not(target_os = "freebsd"))]
    {
        eprintln!("  SKIP   {name}: FreeBSD-only (fusefs/libfuse3)");
        return false;
    }
    if priv_helper().is_none() {
        eprintln!("  SKIP   {name}: no sudo/doas");
        return false;
    }
    if !daemon_bin().is_file() {
        eprintln!("  SKIP   {name}: {} not built", daemon_bin().display());
        return false;
    }
    if !fusefs_loaded() && !fusefs_load() {
        eprintln!("  SKIP   {name}: fusefs module not loadable (no root)");
        return false;
    }
    true
}

/// Drive the full POSIX session over a mounted dataset (the FUSE data
/// plane), asserting every step. The engine-seeded tree must be readable
/// through POSIX, and the POSIX mutations (create / write / mkdir / nested
/// / rename / unlink / getattr) must be coherent.
fn posix_session(t: &Path, root: &Path, dataset: &str) {
    let daemon = daemon_bin();
    let mut child = mount(t, root, dataset, &daemon);
    let mp = t.join("mp");

    // 1. Engine-seeded tree is visible through POSIX (readdir + getattr +
    //    lookup + read).
    assert_eq!(posix_ls(&mp), vec!["a.txt", "sub"], "readdir of root");
    assert_eq!(
        fs::read_to_string(mp.join("a.txt")).unwrap(),
        "engine-a",
        "read engine-seeded file"
    );
    assert_eq!(
        fs::read_to_string(mp.join("sub/b.txt")).unwrap(),
        "engine-b",
        "read engine-seeded nested file"
    );

    // 2. POSIX create + write + read round-trip.
    fs::write(mp.join("c.txt"), b"fuse-c").expect("posix create c.txt");
    assert_eq!(
        fs::read_to_string(mp.join("c.txt")).unwrap(),
        "fuse-c",
        "posix create→read"
    );

    // 3. POSIX mkdir + nested write.
    fs::create_dir(mp.join("d")).expect("posix mkdir d");
    fs::write(mp.join("d").join("e.txt"), b"fuse-e").expect("posix nested write");
    assert_eq!(
        posix_ls(&mp),
        vec!["a.txt", "c.txt", "d", "sub"],
        "readdir after create"
    );

    // 4. POSIX rename.
    fs::rename(mp.join("c.txt"), mp.join("c2.txt")).expect("posix rename");
    assert!(mp.join("c2.txt").is_file(), "rename target exists");
    assert!(!mp.join("c.txt").exists(), "rename source gone");

    // 5. POSIX unlink + rmdir.
    fs::remove_file(mp.join("d").join("e.txt")).expect("posix unlink e.txt");
    fs::remove_dir(mp.join("d")).expect("posix rmdir d");
    assert_eq!(
        posix_ls(&mp),
        vec!["a.txt", "c2.txt", "sub"],
        "readdir after removes"
    );

    // 6. POSIX stat (the FUSE `getattr` reply surface: size, type).
    let st = fs::metadata(mp.join("c2.txt")).expect("posix stat c2.txt");
    assert_eq!(st.len(), 6, "getattr size (fuse-c)");
    assert!(st.is_file(), "getattr regular file");
    let stdir = fs::metadata(mp.join("sub")).expect("posix stat sub");
    assert!(stdir.is_dir(), "getattr directory");

    // ── clean unmount: the daemon's exit drops the engine (the per-op
    //    commit already left the backing store current) ──────────────────
    unmount(&mp, &mut child);

    // 7. Engine ground truth after the session (a FRESH process): the POSIX
    //    mutations must be durable.
    let out = ofs(root, &["fs", "ls", dataset]);
    ok(&out, "fs ls after unmount");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let names: Vec<&str> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim())
        .collect();
    assert!(names.contains(&"a.txt"), "engine keeps a.txt: {names:?}");
    assert!(names.contains(&"sub"), "engine keeps sub: {names:?}");
    assert!(
        names.contains(&"c2.txt"),
        "engine keeps the renamed c2.txt: {names:?}"
    );
    assert!(
        !names.contains(&"c.txt"),
        "engine does not keep the pre-rename c.txt: {names:?}"
    );
    assert!(
        !names.contains(&"d"),
        "engine does not keep the removed dir d: {names:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&ofs(root, &["fs", "read", dataset, "c2.txt"]).stdout),
        "fuse-c",
        "engine reads the POSIX-written bytes"
    );

    // 8. A SECOND mount sees the same tree (the dataset survives the
    //    round-trip — the reopen boundary the MOS-corruption class crosses).
    let mut child2 = mount(t, root, dataset, &daemon);
    let mp = t.join("mp");
    assert_eq!(posix_ls(&mp), vec!["a.txt", "c2.txt", "sub"], "second mount readdir");
    unmount(&mp, &mut child2);
}

/// Seed a fresh dataset with `a.txt`, `sub/b.txt` through the engine
/// (ground truth) — the tree both POSIX-session variants assert against.
fn seed_dataset(root: &Path, dataset: &str) {
    ok(
        &ofs(root, &["fs", "create", dataset, "a.txt"]),
        "fs create a.txt",
    );
    ok(
        &ofs(root, &["fs", "write", dataset, "a.txt", "--data", "engine-a"]),
        "fs write a.txt",
    );
    ok(&ofs(root, &["fs", "mkdir", dataset, "sub"]), "fs mkdir sub");
    ok(&ofs(root, &["fs", "create", dataset, "sub/b.txt"]), "fs create sub/b.txt");
    ok(
        &ofs(root, &["fs", "write", dataset, "sub/b.txt", "--data", "engine-b"]),
        "fs write sub/b.txt",
    );
}

#[test]
fn fuse_smoke_standalone() {
    if !gate("fuse_smoke_standalone") { return; }
    let t = tempfile::tempdir().expect("tempdir");
    let t = t.path();
    let root = t.join("oxroot");
    fs::create_dir_all(&root).expect("engine root");
    let dataset = "fsfuse"; // slashless → standalone vdev
    ok(&ofs(&root, &["fs", "format", dataset, "--size", "64M"]), "fs format");
    seed_dataset(&root, dataset);
    posix_session(t, &root, dataset);
}

#[test]
fn fuse_smoke_in_pool() {
    if !gate("fuse_smoke_in_pool") { return; }
    let t = tempfile::tempdir().expect("tempdir");
    let t = t.path();
    let root = t.join("oxroot");
    fs::create_dir_all(&root).expect("engine root");
    // In-pool dataset: create a pool first, then a dataset in it.
    let leg = t.join("leg0.img");
    // truncate -s 64M equivalent: set_len(64 * 1024 * 1024)
    let leg_path = leg.as_path();
    std::fs::File::create(leg_path).expect("create leg file");
    use std::io::Seek; use std::io::SeekFrom; use std::io::Write;
    {
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(leg_path).expect("open leg");
        f.seek(SeekFrom::Start(64 * 1024 * 1024 - 1)).expect("seek");
        f.write_all(b"\0").expect("write null byte");
    }
    let leg_str = leg_path.to_str().unwrap();
    ok(&run(
        Path::new(env!("CARGO_BIN_EXE_ofs")).parent().unwrap().join("opool").as_path(),
        &root,
        &["create", "fsfuse_pool", leg_str],
    ), "opool create");
    ok(&ofs(&root, &["create", "fsfuse_pool/data"]), "create dataset");
    seed_dataset(&root, "fsfuse_pool/data");
    posix_session(t, &root, "fsfuse_pool/data");
}
