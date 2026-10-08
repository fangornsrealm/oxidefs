//! `opool get` (C `zpool get`): show pool properties.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_GET_PROPS};
use oxidefs_user::pool_get_props;

use crate::common::{
    CommandDescriptor, dispatch_via_fuse, get_no_pool, pool_exists, render_get_table,
};

/// `opool get` (C `zpool get`): show pool properties.
pub(crate) fn cmd_get(
    properties: &str,
    pool: &str,
    output: Option<&str>,
    headerless: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    let desc = CommandDescriptor {
        command: IocCmd::PoolGetProps.to_string(),
        cmd_num: ZFS_IOC_POOL_GET_PROPS,
        payload: serde_json::json!({
            "pool": pool,
            "properties": properties,
            "output": output,
            "headerless": headerless,
        }),
    };
    // Mount mode: the FUSE backend reads the real properties and enforces the
    // pool check itself.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolGetProps, &desc, json);
    }
    // The pool must exist (C `zpool get`).
    if !pool_exists(pool) {
        get_no_pool(pool);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }
    // Wire-parity default: render the NAME PROPERTY VALUE SOURCE table.
    let props = pool_get_props(pool)?;
    print!("{}", render_get_table(pool, &props, properties, headerless));
    Ok(())
}
