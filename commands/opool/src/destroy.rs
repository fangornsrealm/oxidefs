//! `opool destroy` (C `zpool destroy`).

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_DESTROY};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, CommandDescriptor,
};

pub(crate) fn cmd_destroy(name: &str, force: bool, json: bool, mount: Option<&str>) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    // M3 kernel driver (18_PLAN §4.1): route through `/dev/oxidefs`. The
    // kernel's `handle_pool_destroy` reads `force` || `recursive`.
    if driver_is_kernel() {
        let mut src = oxidefs_user::Nvlist::new();
        src.set_bool("force", force);
        return dispatch_via_kernel(IocCmd::PoolDestroy, name, Some(&src), json);
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolDestroy.to_string(),
        cmd_num: ZFS_IOC_POOL_DESTROY,
        payload: serde_json::json!({ "name": name, "force": force }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolDestroy, &desc, json);
    }

    // Engine path (C `zpool destroy` — silent on success): active when
    // `OFS_ROOT` names the engine root.  K2 SPA pools first, then the
    // Phase-2 file-backed engine.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();

        // K2 SPA pool.
        if oxidefs_server::spa_engine::spa_pool_registered(&root, name) {
            match oxidefs_server::spa_engine::spa_destroy_pool(&root, name, force) {
                Ok(()) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&desc)?);
                    }
                    return Ok(());
                }
                Err(e) => {
                    let msg = match &e {
                        Error::PoolNotFound => format!("cannot destroy '{name}': no such pool"),
                        Error::TemporarilyUnavailable => format!(
                            "cannot destroy '{name}': use -f because dataset exists on the pool"
                        ),
                        other => format!("cannot destroy '{name}': {other}"),
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
            }
        }

        // Phase-2 file-backed engine pool.
        match oxidefs_server::engine::Pool::destroy(&root, name) {
            Ok(()) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                return Ok(());
            }
            Err(e) => {
                let msg = match &e {
                    Error::PoolNotFound => format!("cannot destroy '{name}': no such pool"),
                    other => format!("cannot destroy '{name}': {other}"),
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!(
            "destroy pool '{}'{}",
            name,
            if force { " (force)" } else { "" }
        );
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolDestroy,
            ZFS_IOC_POOL_DESTROY
        );
    }
    Ok(())
}
