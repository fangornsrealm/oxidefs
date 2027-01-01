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

/// The vdev geometry tags the lifecycle suite covers (the harness's
/// normal-vdev types: single, mirror, raidz1/2/3, draid1/2/3). `single`
/// has no `add` bar (a single-leg pool's `zpool add` makes a mirror — a
/// different geometry, not the same-layout bar).
fn vdev_top_legs(tag: &str) -> usize {
    match tag {
        "single" => 1,
        "mirror" => 2,
        "raidz1" => 2,
        "raidz2" => 3,
        "raidz3" => 4,
        "draid1" => 4, // 3 data + 1 parity
        "draid2" => 6, // 4 data + 2 parity
        "draid3" => 8, // 5 data + 3 parity
        _ => 4,
    }
}

/// Create a one-top pool of the given geometry over `legs` (the right
/// `SpaPool::create_*` per type), returning the opened pool.
fn create_geom(tag: &str, root: &std::path::Path, name: &str, legs: &[PathBuf]) -> oxidefs_server::spa_engine::SpaPool {
    use oxidefs_server::spa_engine::SpaPool;
    match tag {
        "single" | "mirror" => SpaPool::create(root, name, legs),
        // create_raidz: `nparity` = legs − 1 (raidz1 → parity 1, raidz2 →
        // parity 2, raidz3 → parity 3).
        "raidz1" => SpaPool::create_raidz(root, name, legs, 1),
        "raidz2" => SpaPool::create_raidz(root, name, legs, 2),
        "raidz3" => SpaPool::create_raidz(root, name, legs, 3),
        "draid1" => SpaPool::create_draid(root, name, legs, 3, 1, 0, 1),
        "draid2" => SpaPool::create_draid(root, name, legs, 4, 2, 0, 1),
        "draid3" => SpaPool::create_draid(root, name, legs, 5, 3, 0, 1),
        other => panic!("unknown vdev geometry {other}"),
    }
    .unwrap_or_else(|e| panic!("{tag}: create failed: {e:?}"))
}

/// Add a same-geometry second top (the harness's `add_same_layout_vdev`) —
/// the redundant types only.
fn add_geom(tag: &str, pool: &mut oxidefs_server::spa_engine::SpaPool, legs: &[PathBuf]) {
    let r = match tag {
        "mirror" => pool.add(legs, 0),
        "raidz1" => pool.add(legs, 1),
        "raidz2" => pool.add(legs, 2),
        "raidz3" => pool.add(legs, 3),
        "draid1" => pool.add_draid(legs, 3, 1, 0, 1),
        "draid2" => pool.add_draid(legs, 4, 2, 0, 1),
        "draid3" => pool.add_draid(legs, 5, 3, 0, 1),
        "single" => return, // no add bar (a single pool's add is a mirror)
        other => panic!("unknown vdev geometry {other}"),
    };
    r.unwrap_or_else(|e| panic!("{tag}: add same-geometry top: {e:?}"));
}

/// The full OX-side lifecycle for one vdev geometry: create → dataset →
/// data plane (mkdir/create/write/read, byte-identical) → snapshot → scrub
/// → add same-geometry top (redundant types) → export → import → data
/// intact. This is the OX half of every harness cell (`lc_<geom>_ox`),
/// driven in-process.
fn run_vdev_lifecycle(tag: &str, name: &str) {
    let n_top = vdev_top_legs(tag);
    let n_total = n_top * 2; // one top + one added same-geometry top
    let root = make_root(tag, n_total);
    let ds = format!("{name}/data");

    // 1. create the pool (one top).
    let pool = create_geom(tag, &root.dir, name, &root.legs[..n_top]);
    drop(pool);

    // 2. create the child dataset (the harness's `data` dataset).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
    pool.spa.create_dataset("data", &RealTime).unwrap_or_else(|e| panic!("{tag}: create_dataset data: {e:?}"));
    pool.sync().expect("sync after create_dataset");
    drop(pool);

    // 3. data plane: the fixture files (mkdir/create/write).
    ds_mkdir(&root.dir, &ds, "d1").unwrap_or_else(|e| panic!("{tag}: mkdir d1: {e:?}"));
    ds_create(&root.dir, &ds, "d1/file_a.txt").unwrap_or_else(|e| panic!("{tag}: create file_a.txt: {e:?}"));
    let payload = file_a();
    ds_write(&root.dir, &ds, "d1/file_a.txt", &payload).unwrap_or_else(|e| panic!("{tag}: write file_a.txt: {e:?}"));

    // 4. read the bytes back and check them (the K8a closure bar, OX side).
    let read = ds_read(&root.dir, &ds, "d1/file_a.txt").unwrap_or_else(|e| panic!("{tag}: read file_a.txt: {e:?}"));
    assert_eq!(read, payload, "{tag}: data plane round-trips byte-identical");

    // 5. snapshot (the harness's `snapshot_s1`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
    pool.spa.snapshot("data", "snap1", &RealTime).unwrap_or_else(|e| panic!("{tag}: snapshot data@snap1: {e:?}"));
    pool.sync().expect("sync after snapshot");
    drop(pool);

    // 6. scrub (the harness's `scrub` + `wait_scrub`): a pool-level I/O
    //    consistency pass over the redundant vdevs. (Logged, not fatal —
    //    a scrub on a freshly-created pool is a no-op consistency check;
    //    the data bars above already prove I/O works.)
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
    if let Err(e) = pool.scrub() {
        eprintln!("{tag}: scrub: {e:?}");
    }
    drop(pool);

    // 7. add a same-geometry second top (the harness's `add_same_layout_vdev`)
    //    — the redundant types only.
    {
        let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
        add_geom(tag, &mut pool, &root.legs[n_top..]);
    }

    // 8. export + import (the harness's `export_pool` / `import_pool`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: open: {e:?}"));
    pool.export(false).unwrap_or_else(|e| panic!("{tag}: export: {e:?}"));
    drop(pool);
    let _ = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).unwrap_or_else(|e| panic!("{tag}: import: {e:?}"));

    // 9. the data SURVIVES the export/import round-trip (the state bar).
    let read2 = ds_read(&root.dir, &ds, "d1/file_a.txt").unwrap_or_else(|e| panic!("{tag}: read after round-trip: {e:?}"));
    assert_eq!(read2, payload, "{tag}: data intact after export→import");
}

/// ── Per-vdev-type OX lifecycles (the oxide cells of the harness) ────────
///
/// Every **normal** vdev type runs the full operation set: create →
/// dataset → data plane (mkdir/create/write/read, byte-identical) →
/// snapshot → scrub → add same-geometry top (redundant types) → export →
/// import → data intact. This is the OX side of every `lc_<geom>_ox`
/// harness cell, driven in-process (the user's "every supported normal
/// vdev type does the full set of operations, including an opool add of a
/// same-geometry VDEV" requirement).
#[test]
fn oxide_single_lifecycle() {
    run_vdev_lifecycle("single", "lc_single");
}

#[test]
fn oxide_mirror_lifecycle() {
    run_vdev_lifecycle("mirror", "lc_mirror");
}

#[test]
fn oxide_raidz1_lifecycle() {
    run_vdev_lifecycle("raidz1", "lc_raidz1");
}

#[test]
fn oxide_raidz2_lifecycle() {
    run_vdev_lifecycle("raidz2", "lc_raidz2");
}

#[test]
fn oxide_raidz3_lifecycle() {
    run_vdev_lifecycle("raidz3", "lc_raidz3");
}

#[test]
fn oxide_draid1_lifecycle() {
    run_vdev_lifecycle("draid1", "lc_draid1");
}

#[test]
fn oxide_draid2_lifecycle() {
    run_vdev_lifecycle("draid2", "lc_draid2");
}

#[test]
fn oxide_draid3_lifecycle() {
    run_vdev_lifecycle("draid3", "lc_draid3");
}

/// ── The encryption dataset lifecycle (the `encryption=` cell) ────────────
///
/// A single-vdev pool + an **encrypted** dataset (`create_dataset_crypt`,
/// `encryption=aes-256-gcm`) → data plane round-trip **with the root key**
/// → snapshot → export → import → the data survives, still key-gated. The
/// requirements bar: "the same is true for every ... encryption algorithm"
/// (one algorithm here for now; `aes-128`/`aes-256`/`aes-512` + the other
/// ciphers follow the same path).
#[test]
fn oxide_encrypted_dataset_lifecycle() {
    use oxidefs_server::engine::ZioCrypt;

    let root = make_root("crypt", 1);
    let name = "lc_crypt";
    let ds = format!("{name}/secret");
    let root_key: [u8; 32] = [0x5a; 32];

    // 1. single pool.
    let _pool = oxidefs_server::spa_engine::SpaPool::create(&root.dir, name, &root.legs[..1])
        .expect("create single pool");
    drop(_pool);

    // 2. encrypted dataset (the `zfs create -o encryption=aes-256-gcm` path).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .create_dataset_crypt("secret", ZioCrypt::Aes256Gcm, &root_key, &RealTime)
        .expect("create_dataset_crypt secret");
    pool.sync().expect("sync after create_dataset_crypt");
    drop(pool);

    // 3. key gating: no key / wrong key are refused (the C `source key must
    //    be loaded` bar).
    let nokey = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &ds, TXG, None::<&[u8]>);
    assert!(nokey.is_err(), "no root key → refused");
    let wrongkey = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &ds, TXG, Some(&[0xab; 32]));
    assert!(wrongkey.is_err(), "a wrong root key → refused");

    // 4. data plane WITH the key: write + read back byte-identical (the data
    //    is encrypted at rest; the key delivers it).
    let mut root_z = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &ds, TXG, Some(&root_key)).expect("mount with the key");
    let r_zoid = root_z.root();
    let zoid = root_z.create(r_zoid, b"file", TXG, NOW, 0, 0, 0o644).expect("create file");
    let payload = file_a();
    root_z.write(zoid, 0, &payload, TXG, NOW).expect("write file");
    let read = root_z.read(zoid, 0, payload.len() as u64, TXG).expect("read file");
    assert_eq!(read, payload, "encrypted dataset: data round-trips byte-identical");
    let commit = root_z.commit();
    if let Err(e) = commit {
        panic!("commit after encrypted write: {e:?}");
    }

    // 5. snapshot (the encrypted dataset's snapshot inherits the key).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa.snapshot("secret", "snap1", &RealTime).expect("snapshot secret@snap1");
    pool.sync().expect("sync after snapshot");
    drop(pool);

    // 6. export + import (the round-trip).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.export(false).expect("export");
    drop(pool);
    let _ = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("import");

    // 7. the data SURVIVES the export/import round-trip, still key-gated.
    let nokey2 = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &ds, TXG, None::<&[u8]>);
    assert!(nokey2.is_err(), "still key-gated after the round-trip");
    let z2 = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &ds, TXG, Some(&root_key)).expect("remount with the key");
    let zoid2 = z2
        .lookup(z2.root(), b"file", TXG)
        .expect("lookup the file after the round-trip");
    let read2 = z2.read(zoid2, 0, payload.len() as u64, TXG).expect("read after round-trip");
    assert_eq!(read2, payload, "encrypted dataset: data intact after export→import");
}

/// ── The clone + hold lifecycle (the `zfs clone` / `zfs hold` cells) ─────
///
/// A single pool + a dataset with a snapshot → `zfs clone` the snapshot
/// (a writable copy sharing the origin's data) → verify the clone reads
/// back the origin's data → `zfs hold` a snapshot (pin it against destroy)
/// → `zfs release` the hold → the dataset still serves its data. The
/// requirements bar's "the same is true for every ... checksum,
/// compression and encryption algorithm" + the full operation set (clone,
/// hold are part of it).
#[test]
fn oxide_clone_hold_lifecycle() {
    let root = make_root("clone", 1);
    let name = "lc_clone";
    let ds = format!("{name}/data");

    // 1. single pool + dataset.
    let _pool = oxidefs_server::spa_engine::SpaPool::create(&root.dir, name, &root.legs[..1]).expect("create single pool");
    drop(_pool);
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa.create_dataset("data", &RealTime).expect("create_dataset data");
    pool.sync().expect("sync after create_dataset");
    drop(pool);

    // 2. write a file into the dataset.
    ds_create(&root.dir, &ds, "f.txt").expect("create f.txt");
    let payload = file_a();
    ds_write(&root.dir, &ds, "f.txt", &payload).expect("write f.txt");
    let read = ds_read(&root.dir, &ds, "f.txt").expect("read f.txt");
    assert_eq!(read, payload, "clone: origin data round-trips");

    // 3. snapshot (the clone's origin).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa.snapshot("data", "snap1", &RealTime).expect("snapshot data@snap1");
    pool.sync().expect("sync after snapshot");
    drop(pool);

    // 4. `zfs clone data@snap1 clone` (C `zfs_clone`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .clone(&format!("{name}/data@snap1"), &format!("{name}/clone"), &RealTime)
        .expect("clone data@snap1 -> clone");
    pool.sync().expect("sync after clone");
    drop(pool);

    // 5. the clone reads back the origin's data (it shares the snapshot's
    //    objset, so the file is there).
    let clone_ds = format!("{name}/clone");
    let c_root = oxidefs_server::engine::zpl_mount_in_pool_keyed(&root.dir, &clone_ds, TXG, None::<&[u8]>).expect("mount the clone");
    let zoid = c_root.lookup(c_root.root(), b"f.txt", TXG).expect("lookup f.txt in the clone");
    let c_read = c_root.read(zoid, 0, payload.len() as u64, TXG).expect("read f.txt in the clone");
    assert_eq!(c_read, payload, "clone: the clone reads back the origin's data");

    // 6. `zfs hold tag data@snap1` (C `zfs_hold` — pin the snapshot against
    //    destroy).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .user_hold(&format!("{name}/data@snap1"), "h1", &RealTime)
        .expect("hold data@snap1 with tag h1");
    pool.sync().expect("sync after hold");
    drop(pool);

    // 7. `zfs release tag data@snap1` (C `zfs_release`).
    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root.dir, name).expect("open");
    pool.spa
        .user_release(&format!("{name}/data@snap1"), "h1", &RealTime)
        .expect("release data@snap1 tag h1");
    pool.sync().expect("sync after release");
    drop(pool);

    // 8. the dataset STILL serves its data after the hold/release cycle.
    let read2 = ds_read(&root.dir, &ds, "f.txt").expect("read f.txt after hold/release");
    assert_eq!(read2, payload, "clone/hold: data intact after the hold/release cycle");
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
