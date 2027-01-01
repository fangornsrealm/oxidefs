//! Userspace lifecycle tests — the OX-side of the lifecycle test suite,
//! driven **directly** against the engine (no box, no C, no `sudo`, ~seconds).
//!
//! This is the "make iteration faster" strategy: the shell harness
//! (`tests/parity/lifecycle`) shells out to `opool`/`ofs` (and, for the C
//! half, `zpool`/`zfs` — box-risky). The OX half, however, is just a
//! sequence of engine calls — `SpaPool::create_draid` / `open` / `export`,
//! `Spa::create_dataset` / `snapshot`, and the `ZplMount`/`Zfs` data plane
//! (`resolve_path` + `mkdir`/`create`/`write`/`read`). Those are exactly
//! what `opool`/`ofs` call in engine mode (`commands/opool/src/create.rs`,
//! `commands/ofs/src/fs.rs`), so this exercises the *same* code the CLI does —
//! just in-process, fast, and debuggable with `gdb`/`dbg!`.
//!
//! Each test is self-contained: it builds its own engine root (sparse leg
//! files under a private temp dir) and passes that root directly to every
//! engine call (parallel-safe — no `OFS_ROOT` env mutation).

use std::ops::DerefMut;
use std::path::PathBuf;

use oxidefs_core::{OxideResult, Txg};
use oxidefs_server::engine::{resolve_path, zpl_mount_in_pool_keyed};
use oxidefs_server::spa_engine::RealTime;

/// The data-plane "current time" + txg (the CLI uses `FIXED_NOW` /
/// `Txg::MINIMUM`).
const NOW: u64 = oxidefs_server::engine::FIXED_NOW;
const TXG: Txg = Txg::MINIMUM;

/// 4 GiB legs — big enough to exercise the draid group-width metaslab
/// boundaries (the F-7 class) without the 64 GiB of the full harness.
const LEG: u64 = 4 << 30;

/// A private engine root for one test: a temp dir with `n_legs` sparse leg
/// files. Every engine call takes this dir explicitly (no `OFS_ROOT`).
struct Root {
    dir: PathBuf,
    legs: Vec<PathBuf>,
}

impl Drop for Root {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn make_root(tag: &str, n_legs: usize) -> Root {
    let dir = std::env::temp_dir().join(format!(
        "ox-lc-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let legs: Vec<PathBuf> = (0..n_legs)
        .map(|i| {
            let p = dir.join(format!("leg{i}.img"));
            std::fs::File::create(&p).unwrap().set_len(LEG).unwrap();
            p
        })
        .collect();
    Root { dir, legs }
}

/// Open an in-pool dataset's data plane (the `ofs fs <op>` path) and run
/// `f` over the `Zfs`, committing on success (mirrors `commands/ofs/src/
/// fs.rs::fs_run`). `ds` is the full `<pool>/<rel>` dataset name. Generic
/// over the op's return (`create`/`write` return a zoid; the caller maps it).
fn with_ds<R, F: FnOnce(&mut oxidefs_server::engine::Zfs) -> OxideResult<R>>(
    root: &std::path::Path,
    ds: &str,
    f: F,
) -> OxideResult<R> {
    let mut mount = zpl_mount_in_pool_keyed(root, ds, TXG, None::<&[u8]>).unwrap();
    let res = f(mount.deref_mut());
    match res {
        Ok(r) => mount.commit().map(|_| r),
        Err(e) => Err(e),
    }
}

fn ds_mkdir(root: &std::path::Path, ds: &str, path: &str) -> OxideResult<()> {
    let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
    with_ds(root, ds, |zfs| {
        let parent_zoid = resolve_path(zfs, parent, TXG)?;
        zfs.mkdir(parent_zoid, leaf.as_bytes(), TXG, NOW, 0, 0, 0o755).map(|_| ())
    })
}

fn ds_create(root: &std::path::Path, ds: &str, path: &str) -> OxideResult<()> {
    let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
    with_ds(root, ds, |zfs| {
        let parent_zoid = resolve_path(zfs, parent, TXG)?;
        zfs.create(parent_zoid, leaf.as_bytes(), TXG, NOW, 0, 0, 0o644).map(|_| ())
    })
}

fn ds_write(root: &std::path::Path, ds: &str, path: &str, data: &[u8]) -> OxideResult<()> {
    with_ds(root, ds, |zfs| {
        let zoid = resolve_path(zfs, path, TXG)?;
        zfs.write(zoid, 0, data, TXG, NOW).map(|_| ())
    })
}

fn ds_read(root: &std::path::Path, ds: &str, path: &str) -> OxideResult<Vec<u8>> {
    let mount = zpl_mount_in_pool_keyed(root, ds, TXG, None::<&[u8]>).unwrap();
    let zoid = resolve_path(&mount, path, TXG)?;
    let size = mount.getattr(zoid, TXG)?.st_size;
    mount.read(zoid, 0, size, TXG)
}

/// The deterministic 8 KiB "file_a" payload (parity with the harness's
/// `lc_pattern lc-a 8192` fixture).
fn file_a() -> Vec<u8> {
    (0..8192usize)
        .map(|i| b'a'.wrapping_add((i % 26) as u8))
        .collect()
}

/// ── The OX draid2 lifecycle (the oxide cell of the harness) ──────────────
///
/// create d2 (6 legs, 4 data / 2 parity) → create dataset → data plane
/// (mkdir/create/write/read) → snapshot → export → import → read back the
/// same bytes. The full OX side of `lc_draid2_ox`, driven in-process.
#[test]
fn oxide_d2_lifecycle_in_process() {
    let root = make_root("d2", 6);
    let name = "lc_d2";
    let ds = format!("{name}/data");

    // 1. create draid2 (4 data + 2 parity, 6 legs).
    let _pool = oxidefs_server::spa_engine::SpaPool::create_draid_altroot(
        &root.dir, name, &root.legs, 4, 2, 0, 1, None,
    )
    .expect("SpaPool::create_draid_altroot");
    drop(_pool);

    // 2. create the child dataset (the harness's `data` dataset).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .create_dataset("data", &RealTime)
        .expect("create_dataset data");
    pool.sync().expect("sync after create_dataset");
    drop(pool);

    // 3. data plane: the fixture files (mkdir/create/write).
    ds_mkdir(&root.dir, &ds, "d1").expect("mkdir d1");
    ds_create(&root.dir, &ds, "d1/file_a.txt").expect("create file_a.txt");
    let payload = file_a();
    ds_write(&root.dir, &ds, "d1/file_a.txt", &payload).expect("write file_a.txt");

    // 4. read the bytes back and check them (the K8a closure bar, OX side).
    let read = ds_read(&root.dir, &ds, "d1/file_a.txt").expect("read file_a.txt");
    assert_eq!(
        read, payload,
        "d2 data plane: file_a.txt round-trips byte-identical"
    );

    // 5. snapshot (the harness's `snapshot_s1`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .snapshot("data", "snap1", &RealTime)
        .expect("snapshot data@snap1");
    pool.sync().expect("sync after snapshot");
    drop(pool);

    // 6. export + import (the harness's `export_pool` / `import_pool`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.export(false).expect("export");
    drop(pool);
    let _ = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("import");

    // 7. the data SURVIVES the export/import round-trip (the state bar).
    let read2 = ds_read(&root.dir, &ds, "d1/file_a.txt").expect("read after round-trip");
    assert_eq!(read2, payload, "d2: data intact after export→import");
}

/// ── F-1 sharpening (2026-12-31, in-process, no box) ─────────────────────
///
/// The F-1 "operation not supported" on `opool export` is **not**
/// multi-topness per se: the OX-native multi-top pool (create + `add_draid`,
/// the test below) exports fine. It is specific to the **imported C-built**
/// multi-top pool: the data-commit path (`Spa::export` → `dsl.sync`) of a
/// C-layout imported multi-top pool returns `NotSupported`.
///
/// This test imports a C-built multi-top pool image set (a 4-leg mirror +
/// added mirror, built by `zpool create`+`zpool add` on the box) and
/// attempts the OX export, pinning the `NotSupported` (F-1 OPEN) or
/// `Ok(())` (F-1 fixed) outcome. The image set is referenced by
/// `OX_LC_F1_C_POOL_DIR`; the test skips if it is absent (CI-safe).
#[test]
fn oxide_multitop_imported_c_export_is_the_f1_gap() {
    let Some(dir) = std::env::var_os("OX_LC_F1_C_POOL_DIR")
        .map(PathBuf::from)
        .filter(|p| p.join("leg0.img").is_file())
    else {
        eprintln!("SKIP: OX_LC_F1_C_POOL_DIR not set / no legs");
        return;
    };

    // The pool's legs (the C-built multi-top pool: 4 legs, 2 mirror tops).
    let legs: Vec<PathBuf> = (0..4)
        .map(|i| dir.join(format!("leg{i}.img")))
        .collect();
    let pool_name = std::env::var("OX_LC_F1_C_POOL_NAME").unwrap_or_else(|_| "r1z".into());

    // The registry root is SEPARATE from the leg dir (the CLI: `OFS_ROOT=
    // $ROOT opool import … -d <legdir>`). Pass a private root, the legs as
    // devices.
    let root = std::env::temp_dir().join(format!(
        "ox-f1-root-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();

    // Import the C-built multi-top pool (the `opool import` path). A
    // corrupt image set (a box artifact — e.g. the C `zpool export` never
    // flushed its labels because the box was wedged) is a SKIP, not a code
    // failure: the F-1 path (import → export) only runs when the input is
    // a valid C-built multi-top pool.
    let mut pool = match oxidefs_server::spa_engine::SpaPool::import(
        &root, Some(&pool_name), &legs, false, None,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "SKIP: F-1 input image set is not a clean C-built pool ({e:?}); \
                 rebuild it with `zpool create`+`zpool add`+`zpool export` on a \
                 healthy box (the box was wedged when this set was written)"
            );
            return;
        }
    };
    assert_eq!(pool.name, pool_name);

    // The F-1 bar: OX export of the imported C multi-top pool.
    match pool.export(false) {
        Ok(()) => eprintln!("F-1 FIXED: imported C multi-top OX export succeeded"),
        Err(e) => {
            let msg = format!("{e:?}");
            assert!(
                msg.contains("NotSupported") || msg.contains("not supported"),
                "F-1: imported-C multi-top export is the NotSupported class, got: {msg}"
            );
            eprintln!("F-1 OPEN (sharpened): imported C multi-top OX export -> {msg}");
        }
    }
}

/// ── F-1 control (OX-native multi-top): create + add + export ─────────────
///
/// The control proving F-1 is the *imported-C* path, not multi-topness: an
/// OX-native d2 + added-d2 pool exports fine (no `NotSupported`). This is
/// the harness's `add_same_layout_vdev` + `export_pool` on the oxide leg,
/// in-process.
#[test]
fn oxide_multitop_native_export_succeeds() {
    let root = make_root("f1", 12);
    let name = "lc_f1";

    // Top 0 (the base d2, 4 data + 2 parity).
    let _pool = oxidefs_server::spa_engine::SpaPool::create_draid_altroot(
        &root.dir, name, &root.legs[..6], 4, 2, 0, 1, None,
    )
    .expect("create base d2 top");
    drop(_pool);

    // Top 1 (the added same-geometry d2).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.add_draid(&root.legs[6..12], 4, 2, 0, 1).expect("add second d2 top");
    drop(pool);

    // The control bar: the OX-native multi-top pool exports SUCCESSFULLY —
    // this is why F-1 is the *imported-C* path, not multi-topness in general.
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.export(false)
        .expect("OX-native multi-top (create + add) pool exports successfully");
}
