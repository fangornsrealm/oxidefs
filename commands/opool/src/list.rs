//! `opool list` (C `zpool list`): byte-parity table over wire or engine
//! pools.

use std::path::Path;

use anyhow::Result;
use oxidefs_core::Txg;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_CONFIGS};
use oxidefs_user::pool::VDEV_STATE_HEALTHY;
use oxidefs_user::{pool_get_props, pool_names};

use crate::common::{dispatch_via_fuse, engine_mode, render_list, CommandDescriptor, ListRow};

/// `opool list` — render the active pools exactly like C `zpool list`.
///
/// Contracts (verified byte-for-byte against a live `zpool list`):
/// - No names → every active pool, in **system order**; with no pools at all,
///   `no pools available` goes to **stdout** and the exit code is 0.
/// - Named pools → the subset of active pools, in **system order** (not arg
///   order); each unknown name emits `cannot open '<name>': no such pool` to
///   stderr (in arg order). If at least one named pool is listed the exit
///   code is 0; if none are, it is 1 (the errors are already printed).
pub(crate) fn cmd_list(names: &[String], json: bool, mount: Option<&str>) -> Result<()> {
    // FUSE / JSON-descriptor path (Phase-2 wire exercise).
    if mount.is_some() || json {
        let desc = CommandDescriptor {
            command: IocCmd::PoolConfigs.to_string(),
            cmd_num: ZFS_IOC_POOL_CONFIGS,
            payload: serde_json::json!({ "names": names }),
        };
        if let Some(_mp) = mount {
            return dispatch_via_fuse(IocCmd::PoolConfigs, &desc, json);
        }
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    // Engine path (active when `OFS_ROOT` names the engine root): the union
    // of the K2 SPA registry and the Phase-2 file registry.
    if engine_mode() {
        return engine_list(names);
    }

    // Wire-parity path (default): read the live pools via the ioctl backend.
    let all = pool_names()?;

    if names.is_empty() {
        if all.is_empty() {
            println!("no pools available");
            return Ok(());
        }
        let rows = all
            .iter()
            .map(|n| wire_row(n))
            .collect::<Result<Vec<_>>>()?;
        print!("{}", render_list(&rows));
        return Ok(());
    }

    // Named subset: errors in arg order, rows in system order, rc per the
    // contract above.
    let wanted: std::collections::HashSet<&String> = names.iter().collect();
    for n in names {
        if !all.contains(n) {
            eprintln!("cannot open '{n}': no such pool");
        }
    }
    let rows: Vec<ListRow> = all
        .iter()
        .filter(|n| wanted.contains(n))
        .map(|n| wire_row(n))
        .collect::<Result<Vec<_>>>()?;
    if rows.is_empty() {
        std::process::exit(1);
    }
    print!("{}", render_list(&rows));
    Ok(())
}

/// Build a `zpool list` row from the kernel's `ZFS_IOC_POOL_GET_PROPS`
/// nvlist (each property is an nvlist `{ source, value }`).
///
/// Defaults mirror C `zpool_get_prop`: missing numeric props read as their
/// value-less default (0 → `-` for checkpoint/expandsize), `fragmentation`
/// defaults to `ZFS_FRAG_INVALID` (`-`), `dedupratio` to 100 (`1.00x`), and
/// a missing `altroot` renders as `-`.
fn wire_row(name: &str) -> Result<ListRow> {
    let props = pool_get_props(name)?;
    let prop_u64 = |key: &str| props.get_nvlist(key).and_then(|n| n.get_u64("value"));
    Ok(ListRow {
        name: name.to_string(),
        size: prop_u64("size").unwrap_or(0),
        allocated: prop_u64("allocated").unwrap_or(0),
        free: prop_u64("free").unwrap_or(0),
        checkpoint: prop_u64("checkpoint").unwrap_or(0),
        expandsize: prop_u64("expandsize").unwrap_or(0),
        fragmentation: prop_u64("fragmentation").unwrap_or(u64::MAX),
        capacity: prop_u64("capacity").unwrap_or(0),
        dedupratio: prop_u64("dedupratio").unwrap_or(100),
        health: prop_u64("health").unwrap_or(VDEV_STATE_HEALTHY),
        altroot: props
            .get_nvlist("altroot")
            .and_then(|n| n.get_string("value"))
            .map(|s| s.to_string()),
    })
}

/// `zpool list` over the engine pools: the union of the K2 SPA registry and
/// the Phase-2 file registry, with the same name-filter / rc semantics as the
/// wire path.
fn engine_list(names: &[String]) -> Result<()> {
    let root = oxidefs_server::engine::default_root();
    let mut all: Vec<String> = oxidefs_server::spa_engine::spa_registered_pools(&root);
    for p in oxidefs_server::engine::registered_pools(&root) {
        if !all.contains(&p) {
            all.push(p);
        }
    }

    if names.is_empty() {
        if all.is_empty() {
            println!("no pools available");
            return Ok(());
        }
        let rows = all
            .iter()
            .map(|n| engine_row(&root, n))
            .collect::<Result<Vec<_>>>()?;
        print!("{}", render_list(&rows));
        return Ok(());
    }

    let wanted: std::collections::HashSet<&String> = names.iter().collect();
    for n in names {
        if !all.contains(n) {
            eprintln!("cannot open '{n}': no such pool");
        }
    }
    let rows: Vec<ListRow> = all
        .iter()
        .filter(|n| wanted.contains(n))
        .map(|n| engine_row(&root, n))
        .collect::<Result<Vec<_>>>()?;
    if rows.is_empty() {
        std::process::exit(1);
    }
    print!("{}", render_list(&rows));
    Ok(())
}

/// Build a `zpool list` row for an engine-registered pool (K2 SPA first,
/// then the Phase-2 file engine).
///
/// The engine does not track checkpoint / expandsize / fragmentation, so those
/// render as `-` (C's invalid representation); capacity is derived as
/// `alloc * 100 / size`; dedup is the default `1.00x`; the pool is `ONLINE`
/// with its registry `altroot` (C `zpool create -R` / `zpool import -R`,
/// `-` when unset).
fn engine_row(root: &Path, name: &str) -> Result<ListRow> {
    let (size, allocated, free, altroot) =
        if oxidefs_server::spa_engine::spa_pool_registered(root, name) {
            let pool = oxidefs_server::spa_engine::SpaPool::open(root, name)?;
            let status = pool.status();
            let size = pool.list_size();
            let allocated = status.get_u64("allocated").unwrap_or(0);
            let free = status.get_u64("free").unwrap_or(0);
            (size, allocated, free, pool.altroot)
        } else {
            let pool = oxidefs_server::engine::Pool::open(root, name, Txg::MINIMUM)?;
            let info = pool.info();
            (info.size, info.used, info.free, pool.altroot)
        };
    let capacity = if size == 0 { 0 } else { allocated * 100 / size };
    Ok(ListRow {
        name: name.to_string(),
        size,
        allocated,
        free,
        checkpoint: 0,
        expandsize: 0,
        fragmentation: u64::MAX,
        capacity,
        dedupratio: 100,
        health: VDEV_STATE_HEALTHY,
        altroot,
    })
}
