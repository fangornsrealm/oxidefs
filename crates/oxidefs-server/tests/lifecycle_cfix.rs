//! C-fixture import tests — OX imports **C-built, exported** pools (the
//! C→OX direction of the "full green bar": ZFS and OxideFS import and use
//! each other's pools, both directions).
//!
//! The C fixtures are built box-safe (C `zpool create` + `export` on a
//! healthy box; the box is never asked to import an OX pool — that is the
//! wedge direction). Once exported, the legs are ordinary files; OX imports
//! them **in-process** (no box, no C, no sudo) via `SpaPool::import` — the
//! same call `opool import` makes.
//!
//! Drive with:
//!   CFIX_DIRS="$BASE/single:single,$BASE/mirror:mirror,$BASE/raidz2:raidz2" \
//!     cargo test -p oxidefs-server --test lifecycle_cfix
//!
//! Each `dir:name` entry imports the C pool at `dir` (its `leg*.img` files)
//! under the engine namespace `name` and asserts OX opened it ONLINE.

use std::path::{Path, PathBuf};

#[test]
fn oxide_imports_c_built_fixtures() {
    let Some(spec) = std::env::var("CFIX_DIRS").ok() else {
        eprintln!("SKIP: CFIX_DIRS not set (no C fixtures to import)");
        return;
    };
    let mut any = false;
    let mut failures: Vec<(String, String)> = Vec::new();
    for entry in spec.split(',') {
        let Some((dir, name)) = entry.split_once(':') else {
            eprintln!("SKIP: malformed CFIX_DIRS entry '{entry}'");
            continue;
        };
        let dir = Path::new(dir);
        if !dir.join("leg0.img").is_file() {
            eprintln!("SKIP: {} has no leg0.img", dir.display());
            continue;
        }
        let legs: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read the fixture dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "img"))
            .collect();
        if legs.is_empty() {
            eprintln!("SKIP: {} has no leg images", dir.display());
            continue;
        }
        any = true;
        // A private registry root (separate from the leg dir — the CLI's
        // `OFS_ROOT` model; `opool import … -d <legdir>`).
        let root = std::env::temp_dir().join(format!(
            "cfix-root-{}-{}",
            std::process::id(),
            name
        ));
        std::fs::create_dir_all(&root).expect("create the registry root");

        // The import must be ONLINE (C `zpool import` bar) — the C→OX
        // direction of the full-green bar. Report each geometry's result
        // (this test *lights up* the C→OX interop gap per geometry); the
        // per-geometry failures are the documented open tasks, not a harness
        // bug.
        match oxidefs_server::spa_engine::SpaPool::import(&root, Some(name), &legs, false, None) {
            Ok(pool) => {
                assert_eq!(pool.name, name);
                eprintln!("OK:   OX imported the C-built fixture '{name}' ({} legs) ONLINE", legs.len());
                drop(pool);
            }
            Err(e) => {
                eprintln!("FAIL: OX failed to import the C-built fixture '{name}' ({} legs): {e:?}", legs.len());
                failures.push((name.to_string(), format!("{e:?}")));
            }
        }
    }
    assert!(any, "no C fixtures were present — nothing was verified (set CFIX_DIRS)");
    if !failures.is_empty() {
        let mut msg = String::from("OX→C interop: the following C-built geometries FAILED to import (C→OX gap — the full-green bar requires C→OX for every geometry):\n");
        for (name, err) in &failures {
            msg.push_str(&format!("  - {name}: {err}\n"));
        }
        panic!("{msg}");
    }
}
