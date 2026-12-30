//! `opool status` (C `zpool status`): human / JSON rendering for wire,
//! engine, and FUSE-mount modes.

use std::path::Path;

use anyhow::Result;
use oxidefs_core::pool::{PoolConfig, PoolStats};
use oxidefs_core::{OxideResult, Txg};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_STATS};
use oxidefs_user::pool::{render_pool_status, VDEV_STATE_HEALTHY, VS_STATE};
use oxidefs_user::{pool_names, Nvlist, PoolStatus};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, dispatch_via_kernel_reply, driver_is_kernel,
    engine_mode, render_nvlist, CommandDescriptor,
};
use crate::probe::probe_dispatch;

/// `zpool status` parity handler: byte-identical output to `zpool status`
/// for the named pool (or all active pools when no name is given).
pub(crate) fn cmd_status(
    name: Option<&str>,
    verbose: bool,
    json: bool,
    mount: Option<&str>,
    dev: Option<&str>,
) -> Result<()> {
    // `-v` only changes the `errors:` section when data errors exist.
    let _ = verbose;

    // M3 kernel driver (18_PLAN §4.1): route `zpool status` through
    // `/dev/oxidefs` (the real pool stats, not the M2 dispatch probe).
    // G-7 (add-on vdev surface): the reply carries the pool's config
    // (`Spa::status`, C `spa_config_generate`); render it with the C
    // `zpool status` renderer (the `special:` / `logs:` / `spares:`
    // sections). If the reply lacks `config` (an older module without the
    // G-7 status surface), fall back to the flat key-value render.
    if driver_is_kernel() {
        let pool = name.unwrap_or("");
        if json {
            return dispatch_via_kernel(IocCmd::PoolStats, pool, None, true);
        }
        let dst = dispatch_via_kernel_reply(IocCmd::PoolStats, pool, None);
        if let Some(dst) = dst {
            if let Some(config) = dst.get_nvlist("config") {
                let status = PoolStatus {
                    name: pool.to_string(),
                    config: config.clone(),
                    props: Nvlist::new(),
                    cookie: 0,
                };
                print!("{}", render_pool_status(&status));
                return Ok(());
            }
            // No `config` field — the legacy flat key-value render.
            render_nvlist(&dst, 0);
        }
        return Ok(());
    }

    // M2 gate: `--dev` runs the dispatch-table probe — issue all 58 `IocCmd`
    // variants against the device and assert the M2 classification (10
    // implemented → errno != ENOSYS; 34 registered-not-implemented →
    // ENOTSUP 95; 14 unregistered → ENOTTY 25).
    if let Some(dev) = dev {
        return probe_dispatch(dev, json);
    }

    if mount.is_some() || json {
        // FUSE / JSON-descriptor path (Phase-2 wire exercise).
        let pool = name.unwrap_or("unknown");
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;

        // MVP: synthesise plausible stats to exercise the wire format.
        let mut stats = PoolStats::default();
        stats.capacity = 200 * 1024 * 1024 * 1024;
        stats.allocated = 32 * 1024 * 1024 * 1024 + 512 * 1024 * 1024;
        stats.free = 167 * 1024 * 1024 * 1024 + 512 * 1024 * 1024;
        stats.txg = Txg::from_u64(1);

        let desc = CommandDescriptor {
            command: IocCmd::PoolStats.to_string(),
            cmd_num: ZFS_IOC_POOL_STATS,
            payload: serde_json::json!({ "name": pool, "stats": stats }),
        };

        if let Some(_mp) = mount {
            return dispatch_via_fuse(IocCmd::PoolStats, &desc, json);
        }
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    // Engine path (C `zpool status`): active when `OFS_ROOT` names the
    // engine root.  Render every registered pool (the named one, or all of
    // them) exactly like `zpool status`.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        // The union of the K2 SPA registry and the Phase-2 file registry.
        let pools: Vec<String> = match name {
            Some(n) => {
                PoolConfig::validate_name(n)
                    .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
                vec![n.to_string()]
            }
            None => {
                let mut all: Vec<String> = oxidefs_server::spa_engine::spa_registered_pools(&root);
                for p in oxidefs_server::engine::registered_pools(&root) {
                    if !all.contains(&p) {
                        all.push(p);
                    }
                }
                all
            }
        };

        if pools.is_empty() {
            // C `zpool status` with no pools: message to stderr, rc 0.
            eprintln!("no pools available");
            return Ok(());
        }

        let mut first = true;
        for pool in &pools {
            // `zpool status` separates consecutive pool sections with a blank
            // line.
            if !first {
                println!();
            }
            first = false;
            let status = match engine_status_for(&root, pool) {
                Ok(s) => s,
                Err(_) => {
                    eprintln!("cannot open '{pool}': no such pool");
                    std::process::exit(1);
                }
            };
            print!("{}", render_pool_status(&status));
        }
        return Ok(());
    }

    // Wire-parity path (default): render exactly like `zpool status`,
    // reading the live pool via the ioctl backend.
    let pools: Vec<String> = match name {
        Some(n) => {
            PoolConfig::validate_name(n)
                .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
            vec![n.to_string()]
        }
        None => pool_names()?,
    };
    if pools.is_empty() {
        // C `zpool status` with no pools: message to stderr, rc 0.
        eprintln!("no pools available");
        return Ok(());
    }
    let mut first = true;
    for pool in &pools {
        // `zpool status` separates consecutive pool sections with a blank line.
        if !first {
            println!();
        }
        first = false;
        let status = match PoolStatus::get(pool) {
            Ok(s) => s,
            Err(_) => {
                eprintln!("cannot open '{pool}': no such pool");
                std::process::exit(1);
            }
        };
        print!("{}", render_pool_status(&status));
    }
    Ok(())
}

/// Synthesise the `zpool status` nvlist for a registered engine pool: a
/// single `file` vdev (the backing vdev file) in the `ONLINE` state, no data
/// errors — the shape `render_pool_status` (and C `zpool status`) expect.
fn engine_pool_status(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    let pool = oxidefs_server::engine::Pool::open(root, name, Txg::MINIMUM)?;
    let info = pool.info();

    let vdev_stats = {
        let mut s = [0u64; 35];
        s[VS_STATE] = VDEV_STATE_HEALTHY; // vs_aux stays 0 (no aux text)
        s
    };

    let mut file = Nvlist::new();
    file.set_string("type", "file");
    file.set_string("path", &info.vdev);
    file.set_u64_array("vdev_stats", &vdev_stats);

    let mut tree = Nvlist::new();
    tree.set_string("type", "root");
    tree.set_u64_array("vdev_stats", &vdev_stats);
    tree.set_nvlist_array("children", vec![file]);

    let mut config = Nvlist::new();
    config.set_string("name", name);
    config.set_u64("state", 0); // POOL_STATE_ACTIVE
    config.set_nvlist("vdev_tree", tree);
    config.set_u64("error_count", 0);

    Ok(PoolStatus {
        name: name.to_string(),
        config,
        props: Nvlist::new(),
        cookie: 0,
    })
}

/// Resolve the `zpool status` nvlist for an engine-registered pool, preferring
/// the K2 SPA engine and falling back to the Phase-2 file engine (the K4
/// path).
fn engine_status_for(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    if oxidefs_server::spa_engine::spa_pool_registered(root, name) {
        return spa_pool_status(root, name);
    }
    engine_pool_status(root, name)
}

/// Synthesise the `zpool status` nvlist for a K2 SPA-registered pool: the
/// label config with the runtime surface layered on ([`SpaPool::status`]).
pub(crate) fn spa_pool_status(root: &Path, name: &str) -> OxideResult<PoolStatus> {
    let pool = oxidefs_server::spa_engine::SpaPool::open(root, name)?;
    let config = pool.status();
    Ok(PoolStatus {
        name: name.to_string(),
        config,
        props: Nvlist::new(),
        cookie: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_stats_utilization() {
        let mut stats = PoolStats::default();
        stats.capacity = 100;
        stats.allocated = 25;
        stats.free = 75;
        let pct = stats.utilization_percent();
        assert_eq!(pct, 25);
    }
}
