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
use oxidefs_core::Txg;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_GET_PROPS};
use oxidefs_user::pool::VDEV_STATE_HEALTHY;
use oxidefs_user::{pool_get_props, pool_stats, Nvlist};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel_reply, driver_is_kernel, engine_mode, get_no_pool,
    pool_exists, CommandDescriptor,
};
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

    // M3 kernel driver (18_PLAN §4.1): the kernel's `PoolGetProps` reply IS
    // the `{value, source}` property map C reads directly — validate the
    // property list (C's rc-2 surface) and render through the shared
    // C-parity rows. Pool existence is the kernel's call (a missing pool is
    // an in-band errno → the dispatch's exit 1); the C-zfs `pool_exists`
    // probe below is skipped.
    if driver_is_kernel() {
        let specs = match getprops::prop_specs(properties) {
            Ok(specs) => specs,
            Err(line) => getprops::usage_error(&line),
        };
        let Some(props) = dispatch_via_kernel_reply(IocCmd::PoolGetProps, pool, None) else {
            get_no_pool(pool);
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&desc)?);
            return Ok(());
        }
        let rows = getprops::build_rows(pool, &props, None, specs, properties == "all", literal);
        let widths = getprops::compute_widths(pool, &rows);
        print!(
            "{}",
            getprops::render(pool, &cols, &rows, &widths, headerless)
        );
        return Ok(());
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

    // 4. Engine fetch (active when `OFS_ROOT` names the engine root):
    // the pool state is synthesized into the same `{value, source}` shape
    // the wire nvlist carries, and rendered through the shared C-parity
    // rows — the wire `pool_get_props` / `pool_stats` calls are skipped
    // (no live `zpool` on the wire path in engine mode).
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        let (props, features) = if oxidefs_server::spa_engine::spa_pool_registered(&root, pool) {
            let p = oxidefs_server::spa_engine::SpaPool::open(&root, pool)?;
            let status = p.status();
            let features = status.get_nvlist("feature_stats").cloned();
            let props = engine_props(
                p.list_size(),
                status.get_u64("allocated").unwrap_or(0),
                status.get_u64("free").unwrap_or(0),
                p.altroot.as_deref(),
                Some(p.spa.guid),
            );
            (props, features)
        } else {
            let p = oxidefs_server::engine::Pool::open(&root, pool, Txg::MINIMUM)?;
            let info = p.info();
            (
                engine_props(info.size, info.used, info.free, p.altroot.as_deref(), None),
                None,
            )
        };
        let rows = getprops::build_rows(
            pool,
            &props,
            features.as_ref(),
            specs,
            properties == "all",
            literal,
        );
        let widths = getprops::compute_widths(pool, &rows);
        print!(
            "{}",
            getprops::render(pool, &cols, &rows, &widths, headerless)
        );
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

/// Synthesize the wire `ZFS_IOC_POOL_GET_PROPS` nvlist for an engine pool
/// (the C `zpool get` surface over engine state): the derived properties
/// (C `ZPROP_SRC_NONE`, source `-`) carry the pool's accounting, and a set
/// `altroot` is the sole `local` entry (C `zpool create -R` / `zpool
/// import -R`). The editable-unset properties stay absent and render their
/// table defaults with source `default` (the shared renderer's contract).
fn engine_props(
    size: u64,
    allocated: u64,
    free: u64,
    altroot: Option<&str>,
    guid: Option<u64>,
) -> Nvlist {
    let mut props = Nvlist::new();
    // Derived (source 1 = NONE): the pool's accounting.
    let set = |props: &mut Nvlist, name: &str, value: u64| {
        let mut n = Nvlist::new();
        n.set_u64("value", value);
        n.set_u64("source", 1);
        props.set_nvlist(name, n);
    };
    set(&mut props, "size", size);
    set(
        &mut props,
        "capacity",
        if size == 0 { 0 } else { allocated * 100 / size },
    );
    set(&mut props, "health", VDEV_STATE_HEALTHY);
    set(&mut props, "dedupratio", 100);
    set(&mut props, "free", free);
    set(&mut props, "allocated", allocated);
    set(&mut props, "readonly", 0);
    // The engine does not track fragmentation (C `ZFS_FRAG_INVALID` —
    // renders `-`, matching `opool list`).
    set(&mut props, "fragmentation", u64::MAX);
    if let Some(g) = guid {
        set(&mut props, "guid", g);
    }
    // `altroot` (source 8 = LOCAL): the value set at create / import.
    if let Some(a) = altroot {
        let mut n = Nvlist::new();
        n.set_string("value", a);
        n.set_u64("source", 8);
        props.set_nvlist("altroot", n);
    }
    props
}
