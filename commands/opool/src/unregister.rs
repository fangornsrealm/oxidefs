//! `opool unregister`: drop a C-origin pool's registry entry (no wire path).

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;

use crate::common::engine_mode;

/// Unregister a C-origin (A→B) pool: drop its registry entry without any
/// on-disk change — the engine-mode bookkeeping half of "C destroys, oxide
/// unregisters" (OxideFS reads a C MOS but cannot write it, so `destroy`
/// cannot complete on these pools).
pub(crate) fn cmd_unregister(name: &str, json: bool, mount: Option<&str>) -> Result<()> {
    let _ = mount; // registry bookkeeping has no wire path (44-MVP `IocCmd` set)
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;

    if !engine_mode() {
        bail!("unregister requires the engine mode (set OFS_ROOT)");
    }

    let root = oxidefs_server::engine::default_root();
    match oxidefs_server::spa_engine::spa_unregister_pool(&root, name) {
        Ok(()) => {
            if json {
                println!("{{\"command\": \"PoolUnregister\", \"name\": \"{name}\"}}");
            }
            Ok(())
        }
        Err(e) => {
            let msg = match &e {
                Error::PoolNotFound => format!("cannot unregister '{name}': no such pool"),
                other => format!("cannot unregister '{name}': {other}"),
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
    }
}
