//! `ofs upgrade` — filesystem (ZPL) version upgrade (K4 D09).
//!
//! A hand-rolled argument handler reproducing the live C `zfs` (OpenZFS
//! 2.4.4) `zfs_do_upgrade` byte-for-byte (cmd/zfs/zfs_main.c):
//!
//! - getopt over `rvV:a` (clustered flags, `--` terminator); an invalid
//!   option → `invalid option '<c>'` + the usage on stderr, rc 2;
//! - `-V <version>` — the target ZPL version; only `1`..=`5` / `current`
//!   are accepted (C `zfs_prop_string_to_index` over the `version` table),
//!   anything else → `invalid version <v>` + usage, rc 2;
//! - the C argument-conflict gates (`-v` with anything, `-a` + a dataset,
//!   `-r` / `-V` without a dataset or `-a`) → the usage on stderr, rc 2;
//! - `zfs upgrade -v` — the static list of the five supported filesystem
//!   versions (stdout, rc 0);
//! - `zfs upgrade <ds>...` / `-a` — upgrade each target filesystem. In the
//!   MVP the on-disk format is fixed and `version` is a ZPL/objset property
//!   the engine does not lower, so **every dataset is at the current
//!   version** (5): a target of 5 reports `already at this version`, a
//!   target of 1..4 reports the C downgrade error, and a missing dataset
//!   reports `cannot open '<ds>': dataset does not exist` (stderr);
//! - `zfs upgrade` (no args) — the "all at the current version" report.
//!
//! This mirrors the D08 `allow` / `unallow` approach: the C rc + stream
//! quirks are hand-rolled because they cannot ride on clap.

use oxidefs_core::{Error, Txg};
use oxidefs_server::engine::{default_root, hidden_dataset_name, registered_pools, Pool};

/// The current ZPL version (C `ZPL_VERSION` = `ZPL_VERSION_5`). Every
/// OxideFS dataset is at this version (see the module note), so it is the
/// "already at this version" baseline and the max for `-V`.
const CURRENT_ZPL_VERSION: u32 = 5;

/// The static `zfs upgrade -v` version table (byte-pinned from the live
/// 2.4.4 binary — the `showversions` branch of `zfs_do_upgrade`).
const VERSIONS: &str = include_str!("upgrade_versions.txt");

/// The `zfs upgrade` usage text (C `usage(B_FALSE)` for the `upgrade`
/// command — byte-pinned).
const USAGE: &str = include_str!("upgrade_usage.txt");

// ── exit paths (the C rc + stream quirks) ─────────────────────────────

/// C `usage(B_FALSE)` — the usage on **stderr**, rc **2**, optionally
/// preceded by the getopt `invalid option '<c>'` or `invalid version <v>`
/// line (the C prints exactly one of those before the usage).
fn die_usage(lead: Option<&str>) -> ! {
    if let Some(line) = lead {
        eprintln!("{line}");
    }
    eprint!("{USAGE}");
    std::process::exit(2);
}

/// C `-V <version>` value gate: the `version` index table (`1`..=`5`,
/// `current` → 5). Mirrors `zfs_prop_string_to_index(ZFS_PROP_VERSION, …)`.
fn parse_version(s: &str) -> Option<u32> {
    match s {
        "1" => Some(1),
        "2" => Some(2),
        "3" => Some(3),
        "4" => Some(4),
        "5" | "current" => Some(5),
        _ => None,
    }
}

/// Process one option cluster (the C `getopt` over `rvV:a`). Returns the
/// index of the next argument to process (the cluster is always consumed;
/// a `-V` whose value is the *next* argument consumes that too). Diverges
/// (rc 2) on the first invalid option or `-V` value.
fn process_cluster(
    a: &str,
    args: &[String],
    i: usize,
    recursive: &mut bool,
    showversions: &mut bool,
    all: &mut bool,
    target_version: &mut Option<u32>,
) -> usize {
    let body = &a[1..];
    let mut j = 0;
    loop {
        if j >= body.len() {
            return i + 1;
        }
        match body.as_bytes()[j] as char {
            'r' => {
                *recursive = true;
                j += 1;
            }
            'v' => {
                *showversions = true;
                j += 1;
            }
            'a' => {
                *all = true;
                j += 1;
            }
            'V' => {
                let rest = &body[j + 1..];
                if !rest.is_empty() {
                    // Value attached in the cluster (`-V5`).
                    match parse_version(rest) {
                        Some(v) => {
                            *target_version = Some(v);
                            return i + 1;
                        }
                        None => die_usage(Some(&format!("invalid version {rest}"))),
                    }
                }
                // Value is the next argument (`-V 5`); missing → the getopt
                // `?` with `optopt` = `V` (the live binary reports
                // `invalid option 'V'`).
                if i + 1 < args.len() {
                    let val = args[i + 1].as_str();
                    match parse_version(val) {
                        Some(v) => {
                            *target_version = Some(v);
                            return i + 2;
                        }
                        None => die_usage(Some(&format!("invalid version {val}"))),
                    }
                }
                die_usage(Some("invalid option 'V'"));
            }
            other => die_usage(Some(&format!("invalid option '{other}'"))),
        }
    }
}

// ── the upgrade (C `upgrade_set_callback`, all-at-current) ────────────

/// Does dataset `ds` exist (its pool openable and the dsobj present)?
fn ds_exists(ds: &str) -> bool {
    let pool_name = ds.split('/').next().unwrap_or(ds);
    match Pool::open(&default_root(), pool_name, Txg::MINIMUM) {
        Ok(pool) => pool.dataset_dsobj(ds).is_ok(),
        Err(Error::PoolNotFound) | Err(_) => false,
    }
}

/// The per-dataset result (C `upgrade_set_callback`). Every OxideFS
/// dataset is at the current version, so only the downgrade case can fail;
/// the "already at this version" case and the (impossible) "upgraded" case
/// both count as success. Returns `true` if it counts as a failure.
fn upgrade_one(ds: &str, downgrade: bool) -> bool {
    if downgrade {
        println!("{ds}: can not be downgraded; it is already at version {CURRENT_ZPL_VERSION}");
        true
    } else {
        false
    }
}

/// `zfs upgrade <ds>...` / `-a` — iterate the target filesystems, applying
/// the per-dataset result (C `upgrade_set_callback`), then the two summary
/// lines. Returns the process rc.
fn do_upgrade(target_version: Option<u32>, all: bool, recursive: bool, pos: &[String]) -> i32 {
    let downgrade = target_version
        .map(|v| CURRENT_ZPL_VERSION > v)
        .unwrap_or(false);
    let mut numsame: u64 = 0;
    let mut numfailed: u64 = 0;
    // `cb_numupgraded` is always 0 in the MVP (no dataset can be below the
    // current version), so the `upgraded` line is a constant `0`.
    const NUMUPGRADED: u64 = 0;

    // Apply one existing target (it already exists, so no open-fail).
    let apply = |name: &str, numsame: &mut u64, numfailed: &mut u64| {
        if upgrade_one(name, downgrade) {
            *numfailed += 1;
        } else {
            *numsame += 1;
        }
    };

    if all {
        // C `zfs_for_each(0, NULL, ZFS_ITER_RECURSE, …)` — every filesystem
        // in every pool (hidden / snapshots excluded); all exist.
        let root = default_root();
        for pname in registered_pools(&root) {
            let pool = match Pool::open(&root, &pname, Txg::MINIMUM) {
                Ok(p) => p,
                Err(_) => continue,
            };
            for ds in pool.pool.datasets().values() {
                let name = &ds.name;
                if name.contains('@') || hidden_dataset_name(name) {
                    continue;
                }
                apply(name, &mut numsame, &mut numfailed);
            }
        }
    } else {
        // C `zfs_for_each(argc, argv, flags, …)` — the named filesystems, in
        // order (each plus its descendants when `-r`).
        for ds in pos {
            if !ds_exists(ds) {
                // C `zfs_open` failure (dataset does not exist).
                eprintln!("cannot open '{ds}': dataset does not exist");
                numfailed += 1;
                continue;
            }
            apply(ds, &mut numsame, &mut numfailed);
            if recursive {
                // `-r`: the descendants of this dataset (name-ordered).
                let pool_name = ds.split('/').next().unwrap_or(ds);
                if let Ok(pool) = Pool::open(&default_root(), pool_name, Txg::MINIMUM) {
                    let prefix = format!("{ds}/");
                    let mut kids: Vec<String> = pool
                        .pool
                        .datasets()
                        .values()
                        .map(|d| d.name.clone())
                        .filter(|n| {
                            n.starts_with(&prefix) && !n.contains('@') && !hidden_dataset_name(n)
                        })
                        .collect();
                    kids.sort();
                    for k in &kids {
                        apply(k, &mut numsame, &mut numfailed);
                    }
                }
            }
        }
    }

    // C summary lines (always the `upgraded` line; the `already at this
    // version` line only when non-zero).
    println!("{NUMUPGRADED} filesystems upgraded");
    if numsame > 0 {
        println!("{numsame} filesystems already at this version");
    }
    if numfailed != 0 {
        1
    } else {
        0
    }
}

/// `zfs upgrade` (no args) — the all-at-current report (C else branch).
fn list_current() -> i32 {
    println!("This system is currently running ZFS filesystem version {CURRENT_ZPL_VERSION}.");
    println!();
    println!("All filesystems are formatted with the current version.");
    0
}

/// The `ofs upgrade` entry point (intercepted before `Cli::parse`).
pub fn handle(args: &[String]) -> i32 {
    // C `getopt(argc, argv, "rvV:a")`.
    let mut recursive = false;
    let mut showversions = false;
    let mut all = false;
    let mut target_version: Option<u32> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            pos.push(a.to_string());
            i += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            i = process_cluster(
                a,
                args,
                i,
                &mut recursive,
                &mut showversions,
                &mut all,
                &mut target_version,
            );
            continue;
        }
        pos.push(a.to_string());
        i += 1;
    }

    // C argument-conflict gates (in `zfs_do_upgrade` order).
    if !all && pos.is_empty() && (recursive || target_version.is_some()) {
        die_usage(None);
    }
    if showversions && (recursive || all || target_version.is_some() || !pos.is_empty()) {
        die_usage(None);
    }
    if all && !pos.is_empty() {
        die_usage(None);
    }

    if showversions {
        print!("{VERSIONS}");
        return 0;
    }

    if all || !pos.is_empty() {
        return do_upgrade(target_version, all, recursive, &pos);
    }

    list_current()
}
