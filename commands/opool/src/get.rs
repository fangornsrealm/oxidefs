//! `opool get` (C `zpool get`): show pool properties.
//!
//! Byte-parity operation order (C `zpool_do_get`):
//!
//! 1. `-o` column parsing — errors print the `get` usage and exit **2**,
//!    *before* any pool work (C parses options first).
//! 2. Pool existence — `Cannot get properties of <pool>: no such pool
//!    available.`, exit **1**. C does **not** validate the pool-name format
//!    here, so no name check is performed (the pool list decides).
//! 3. Property list validation — `bad property list: invalid property
//!    '<x>'` + usage, exit **2**.
//! 4. Fetch (`ZFS_IOC_POOL_GET_PROPS` + `ZFS_IOC_POOL_STATS` for
//!    `feature_stats`) and render per the C value/width contracts
//!    ([`crate::getprops`]).

use anyhow::Result;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_GET_PROPS};
use oxidefs_user::{pool_get_props, pool_stats};

use crate::common::{dispatch_via_fuse, get_no_pool, pool_exists, CommandDescriptor};
use crate::getprops;

/// `opool get` (C `zpool get`): show pool properties.
pub(crate) fn cmd_get(
    properties: &str,
    pool: &str,
    output: Option<&str>,
    headerless: bool,
    literal: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // 1. `-o` parse (C: option errors precede the pool check; rc 2).
    let cols = match output {
        Some(spec) => match getprops::parse_columns(spec) {
            Ok(cols) => cols,
            Err(e) => getprops::usage_error(&e.message()),
        },
        None => getprops::default_columns(),
    };

    // opool extensions (not in C `zpool`): FUSE dispatch / JSON descriptor.
    let desc = CommandDescriptor {
        command: IocCmd::PoolGetProps.to_string(),
        cmd_num: ZFS_IOC_POOL_GET_PROPS,
        payload: serde_json::json!({
            "pool": pool,
            "properties": properties,
            "output": output,
            "headerless": headerless,
            "literal": literal,
        }),
    };
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolGetProps, &desc, json);
    }

    // 2. The pool must exist (C `zpool get`; rc 1, before prop validation).
    if !pool_exists(pool) {
        get_no_pool(pool);
    }

    // 3. Property list validation (C `zprop_get_list`; rc 2).
    let specs = match getprops::prop_specs(properties) {
        Ok(specs) => specs,
        Err(line) => getprops::usage_error(&line),
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    // 4. Wire fetch + C-parity render.
    let props = pool_get_props(pool)?;
    let (config, _cookie) = pool_stats(pool)?;
    let features = config.get_nvlist("feature_stats");
    let rows = getprops::build_rows(pool, &props, features, specs, properties == "all", literal);
    let widths = getprops::compute_widths(pool, &rows);
    print!(
        "{}",
        getprops::render(pool, &cols, &rows, &widths, headerless)
    );
    Ok(())
}
