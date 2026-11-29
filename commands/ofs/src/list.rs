//! `ofs list` — list datasets (or, with `--snaps`, snapshots).
//!
//! Mount mode enumerates via the FUSE backend; engine mode enumerates the
//! registered pools (SPA and separate-vdev); the wire-parity path drives live
//! `zfs`.  All render through the same `zfs list` table renderer
//! (`oxidefs_user::dataset::render_dataset_list`).

use anyhow::Result;
use oxidefs_core::format::zfs_nicenum_bytes;
use oxidefs_core::Txg;
use oxidefs_ioctl::IocCmd;

use crate::common::{driver_is_kernel, engine_mode, kernel_unsupported};

/// `zfs list` parity handler: enumerates datasets from the kernel and
/// renders a table byte-identical to `zfs list` (default or `-o` columns).
pub fn run(
    dataset: &[String],
    pool: Option<&str>,
    snaps: bool,
    output: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): dataset enumeration is a data-plane
    // read (FUSE/engine-only) — the scope gap is reported (SKIP) rather
    // than falling through to the live `zfs` wire path (which would list the
    // wrong pools).
    if driver_is_kernel() {
        kernel_unsupported("list");
    }
    if let Some(_mp) = mount {
        // Mount mode: enumerate datasets from every registered pool via
        // the FUSE backend.  We dispatch `DatasetListNext` for each pool
        // we can find; if no pools are registered yet (fresh context) the
        // list is empty.
        let ctx = oxidefs_server::context::FuseContext::new();
        // In a real daemon the pools would persist across invocations.
        // Here we surface whatever the backend knows (typically nothing
        // on a fresh `--mount` invocation without a prior create).
        let pools: Vec<String> = ctx.pool_names();
        let mut all: Vec<serde_json::Value> = Vec::new();
        for p in &pools {
            let payload = serde_json::json!({ "name": p }).to_string();
            if let Ok(result) =
                oxidefs_server::control::dispatch_control(&ctx, IocCmd::DatasetListNext, &payload)
            {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&result.payload) {
                    if let Some(arr) = v.get("datasets").and_then(|d| d.as_array()) {
                        all.extend(arr.iter().cloned());
                    }
                }
            }
        }
        // Filter by pool prefix and snapshot flag (client-side, same as
        // the non-mount path).
        let selected: Vec<serde_json::Value> = all
            .into_iter()
            .filter(|d| match pool {
                Some(p) => d
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.starts_with(p))
                    .unwrap_or(false),
                None => true,
            })
            .filter(|d| {
                snaps
                    || d.get("type")
                        .and_then(|t| t.as_str())
                        .map(|t| t != "snapshot")
                        .unwrap_or(true)
            })
            .collect();
        if json {
            println!("{}", serde_json::to_string_pretty(&selected)?);
        } else {
            println!(
                "{:<24} {:<11} {:<9} {:>12} {:>12} {:>12}",
                "NAME", "TYPE", "STATE", "USED", "REF", "AVAIL"
            );
            for d in &selected {
                let name = d.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let typ = d.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let state = d.get("state").and_then(|s| s.as_str()).unwrap_or("");
                let used = d.get("used").and_then(|u| u.as_u64()).unwrap_or(0);
                let ref_ = d.get("referenced").and_then(|u| u.as_u64()).unwrap_or(0);
                let avail = d.get("available").and_then(|u| u.as_u64()).unwrap_or(0);
                println!(
                    "{:<24} {:<11} {:<9} {:>12} {:>12} {:>12}",
                    name,
                    typ,
                    state,
                    zfs_nicenum_bytes(used),
                    zfs_nicenum_bytes(ref_),
                    zfs_nicenum_bytes(avail),
                );
            }
        }
        return Ok(());
    }

    // `-o` is validated before any output is produced (like the C
    // `zfs_parser_get_output`), so it fails with exit code 2 even when
    // `--json` is also requested.
    let columns = match output {
        Some(spec) => match oxidefs_user::dataset::parse_list_columns(spec) {
            Ok(cols) => cols,
            Err(bad_prop) => {
                eprintln!("bad property list: invalid property '{bad_prop}'");
                std::process::exit(2);
            }
        },
        None => oxidefs_user::dataset::default_list_columns(),
    };

    // Positional dataset names take precedence over `--pool` (a shorthand
    // this CLI adds). Like C `zfs list`, each name lists exactly that
    // dataset (no recursion without `-r`, which this parity scope does not
    // cover) — pool names included.
    let names: Vec<String> = if dataset.is_empty() {
        match pool {
            Some(p) => vec![p.to_string()],
            None => Vec::new(),
        }
    } else {
        dataset.iter().cloned().collect()
    };

    // Engine path (C `zfs list`): active when `OFS_ROOT` names the engine
    // root.  Every registered pool's datasets (or the named ones) render
    // through the same `zfs list` table renderer as the wire-parity path.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        let pools: Vec<String> = if names.is_empty() {
            let mut pools = oxidefs_server::engine::registered_pools(&root);
            pools.extend(oxidefs_server::spa_engine::spa_registered_pools(&root));
            pools.sort();
            pools.dedup();
            pools
        } else {
            let mut pools: Vec<String> = names
                .iter()
                .map(|n| n.split('/').next().unwrap_or(n).to_string())
                .collect();
            pools.sort();
            pools.dedup();
            pools
        };

        if pools.is_empty() {
            // C `zfs list` with no datasets: no table, message to stderr, rc 0.
            eprintln!("no datasets available");
            return Ok(());
        }

        // Selection: positional dataset names match exactly; `--pool`
        // selects that pool's whole subtree; neither selects every row.
        let by_name = !names.is_empty() && !dataset.is_empty();
        let by_pool = !names.is_empty() && dataset.is_empty() && pool.is_some();

        let mut rows: Vec<oxidefs_server::engine::DatasetRow> = Vec::new();
        for p in &pools {
            let pool_rows = if oxidefs_server::spa_engine::spa_pool_registered(&root, p) {
                // C-compatible SPA pool (spa_pools.json). `snaps || by_name`
                // because explicit names (C `zfs list head@tag`) must list
                // snapshots even without `--snaps` — the engine branch's
                // `dataset_rows` carries them and the filter below selects.
                match oxidefs_server::spa_engine::SpaPool::open(&root, p) {
                    Ok(pool) => oxidefs_server::spa_engine::dataset_rows(&pool, snaps || by_name),
                    Err(_) => {
                        if by_pool {
                            eprintln!("cannot open '{p}': dataset does not exist");
                            std::process::exit(1);
                        }
                        continue;
                    }
                }
            } else {
                // Separate-vdev engine pool (pools.json).
                match oxidefs_server::engine::Pool::open(&root, p, Txg::MINIMUM) {
                    Ok(pool) => oxidefs_server::engine::dataset_rows(&pool),
                    Err(_) => {
                        if by_pool {
                            eprintln!("cannot open '{p}': dataset does not exist");
                            std::process::exit(1);
                        }
                        continue;
                    }
                }
            };
            rows.extend(pool_rows.into_iter().filter(|r| {
                if by_name {
                    // Explicit names always list (C `zfs list
                    // head@tag`) — snapshots included.
                    names.iter().any(|n| n == &r.name)
                } else {
                    // Pool-tree enumeration: snapshots only with
                    // `--snaps` (C `zfs list` shows them only via
                    // `-r -t snapshot`).
                    snaps || !r.name.contains('@')
                }
            }));
        }

        // Named datasets that matched no row are an error (C `zfs list`);
        // the found rows still go to stdout first.
        let missing: Vec<String> = if by_name {
            names
                .iter()
                .filter(|n| !rows.iter().any(|r| &r.name == *n))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        if rows.is_empty() && missing.is_empty() {
            eprintln!("no datasets available");
            return Ok(());
        }
        if !rows.is_empty() {
            // C `zfs list` lists in `zfs_iter_children_v2` order (the engine's
            // `c_list_order`): each head, then its snapshots, then its children
            // (recursed) — **not** name order. A plain name sort puts a head's
            // children before its snapshots (`'/'` 0x2F < `'@'` 0x40), so a pool
            // root's snapshot (`d5probe@snap`) would render after `d5probe/data`
            // — the opposite of C. The engine already emits C order, so it is
            // rendered as-is (pools are still processed in name order).
            if json {
                let list: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "name": r.name,
                            "type": r.r#type,
                            "used": r.used,
                            "available": r.available,
                            "referenced": r.referenced,
                            "usedsnap": r.usedsnap,
                            "usedrefreserv": r.usedrefreserv,
                            "mountpoint": r.mountpoint,
                            "origin": r.origin,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                let cells: Vec<Vec<String>> =
                    rows.iter().map(|r| engine_row_cells(r, &columns)).collect();
                print!(
                    "{}",
                    oxidefs_user::dataset::render_dataset_list(&cells, &columns)
                );
            }
        }
        if !missing.is_empty() {
            for n in &missing {
                eprintln!("cannot open '{n}': dataset does not exist");
            }
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut datasets: Vec<oxidefs_user::DatasetInfo> = Vec::new();
    let mut had_error = false;
    if names.is_empty() {
        match oxidefs_user::dataset_list(None) {
            Ok(ds) => datasets.extend(ds),
            Err(_) => {}
        }
        if datasets.is_empty() {
            // C `zfs list` with no datasets: no table, message to stderr, rc 0.
            eprintln!("no datasets available");
            return Ok(());
        }
    } else {
        for name in &names {
            match oxidefs_user::dataset_info(name) {
                Ok(ds) => datasets.push(ds),
                Err(_) => {
                    eprintln!("cannot open '{name}': dataset does not exist");
                    had_error = true;
                }
            }
        }
    }

    // Per-pool `altroot` cache: the kernel does not return a `mountpoint`
    // property in the dataset nvlist, so mountpoints are derived from the
    // pool's `altroot` property.
    let mut altroot_cache: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut entries: Vec<(oxidefs_user::DatasetInfo, Option<String>)> = Vec::new();
    for ds in datasets {
        if !snaps && ds.is_snapshot() {
            continue;
        }
        let pool_name = ds.name.split('/').next().unwrap_or("").to_string();
        let altroot = altroot_of(&pool_name, &mut altroot_cache);
        entries.push((ds, altroot));
    }

    if entries.is_empty() {
        if had_error {
            // C `zfs list <names>` with every name failing: nothing on
            // stdout (the header is printed lazily with the first row).
            std::process::exit(1);
        }
        eprintln!("no datasets available");
        return Ok(());
    }

    if json {
        let list: Vec<serde_json::Value> = entries
            .iter()
            .map(|(ds, altroot)| {
                serde_json::json!({
                    "name": ds.name,
                    "type": ds.type_str(),
                    "used": ds.used(),
                    "available": ds.available(),
                    "referenced": ds.referenced(),
                    "mountpoint": ds.mountpoint(altroot.as_deref()),
                    "origin": ds.origin(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        if had_error {
            std::process::exit(1);
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|(ds, altroot)| {
            oxidefs_user::dataset::dataset_list_row(ds, &columns, altroot.as_deref())
        })
        .collect();
    print!(
        "{}",
        oxidefs_user::dataset::render_dataset_list(&rows, &columns)
    );
    if had_error {
        std::process::exit(1);
    }
    Ok(())
}

/// Reads the pool `altroot` property (nested `{value, source}` nvlist),
/// caching the result per pool name.
fn altroot_of(
    pool_name: &str,
    cache: &mut std::collections::HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(v) = cache.get(pool_name) {
        return v.clone();
    }
    let value = oxidefs_user::pool_get_props(pool_name)
        .ok()
        .and_then(|props| {
            props
                .get_nvlist("altroot")
                .and_then(|n| n.get_string("value"))
                .or_else(|| props.get_string("altroot"))
                .map(|s| s.to_string())
        });
    cache.insert(pool_name.to_string(), value.clone());
    value
}

/// Map one engine [`oxidefs_server::engine::DatasetRow`] to the requested
/// `zfs list` cells (in column order).  Size cells use the `ZFS_NICENUM_BYTES`
/// variant (e.g. `0` → `"0B"`), matching `zfs list`.  A snapshot row renders
/// `AVAIL` / `USEDSNAP` / `USEDREFRESERV` as `-` (C `zfs list`).
fn engine_row_cells(
    row: &oxidefs_server::engine::DatasetRow,
    columns: &[oxidefs_user::dataset::ListColumn],
) -> Vec<String> {
    let is_snap = row.r#type == "snapshot";
    columns
        .iter()
        .map(|col| match col.header {
            "NAME" => row.name.clone(),
            "TYPE" => row.r#type.clone(),
            "USED" => zfs_nicenum_bytes(row.used),
            "AVAIL" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.available)
                }
            }
            "REFER" => zfs_nicenum_bytes(row.referenced),
            "USEDSNAP" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.usedsnap)
                }
            }
            "USEDREFRESERV" => {
                if is_snap {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(row.usedrefreserv)
                }
            }
            "MOUNTPOINT" => row.mountpoint.clone(),
            "ORIGIN" => row.origin.clone(),
            _ => "-".to_string(),
        })
        .collect()
}
