//! `ofs holds` — list the user holds on a snapshot (engine mode only).
//!
//! C `zfs_do_holds` order: (1) the `@`-delimited check — a non-snapshot
//! argument is `'<x>' is not a snapshot` (rc 1); (2) `zfs_for_each` collects
//! the holds — a missing head reads `cannot open '<name>': dataset does not
//! exist` (rc 1); (3) the rows are printed (C `print_holds`); (4) an empty
//! collection prints `no datasets available` (stderr). Every error case is rc
//! 1, except the recursive "head exists but no node carries the snapshot" case
//! (C `zfs_for_each` over a present head succeeds → rc 0).

use anyhow::Result;
use oxidefs_core::Error;

use crate::common::{driver_is_kernel, engine_mode, kernel_unsupported};

/// `ofs holds [-rHp] <snap>`.
pub fn run(snap: &str, recursive: bool, scripted: bool, parsable: bool) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): there is no kernel holds `IocCmd`
    // — the scope gap is reported (SKIP) rather than a spurious FAIL.
    if driver_is_kernel() {
        kernel_unsupported("holds");
    }
    if !engine_mode() {
        eprintln!("ofs: holds is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // C `zfs_do_holds`: the `@` check precedes any open (C `strchr`).
    if snap.split_once('@').is_none() {
        eprintln!("'{snap}' is not a snapshot");
        print!(
            "{}",
            oxidefs_server::engine::holds_stdout(&[], scripted, parsable)
        );
        eprintln!("no datasets available");
        std::process::exit(1);
    }
    let head = snap.split_once('@').map(|(h, _)| h).unwrap();
    let root = oxidefs_server::engine::default_root();
    // SPA-registered pools (C-compatible, `opool create`) and separate-vdev
    // engine pools both own the dataset layer — `AnyPool` consults the SPA
    // registry first.
    let pool_name = head.split('/').next().unwrap_or(head);
    let pool = match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
        Ok(p) => p,
        Err(_) => {
            // The pool (hence the head) is missing — C `zfs_for_each` →
            // `cannot open '<name>': dataset does not exist`.
            let name = if recursive { head } else { snap };
            eprintln!("cannot open '{name}': dataset does not exist");
            print!(
                "{}",
                oxidefs_server::engine::holds_stdout(&[], scripted, parsable)
            );
            eprintln!("no datasets available");
            std::process::exit(1);
        }
    };
    match pool.holds_on(snap, recursive) {
        Ok(rows) => {
            print!(
                "{}",
                oxidefs_server::engine::holds_stdout(&rows, scripted, parsable)
            );
            if rows.is_empty() {
                // Recursive: the head exists but no node has `@snap` — C
                // `zfs_for_each` succeeded (rc 0) with an empty collection.
                // (Non-recursive can't reach here: it either returns one row
                // or errored above.)
                eprintln!("no datasets available");
                return Ok(());
            }
            Ok(())
        }
        Err(e) => {
            if matches!(e, Error::DatasetNotFound) {
                // Head missing (recursive) or `head@snap` missing
                // (non-recursive) — C names the truncated head for `-r`.
                let name = if recursive { head } else { snap };
                eprintln!("cannot open '{name}': dataset does not exist");
            } else {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("holds", snap, &e)
                );
            }
            print!(
                "{}",
                oxidefs_server::engine::holds_stdout(&[], scripted, parsable)
            );
            eprintln!("no datasets available");
            std::process::exit(1);
        }
    }
}
