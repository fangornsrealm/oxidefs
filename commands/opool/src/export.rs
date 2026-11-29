//! `opool export` (C `zpool export`), including the `-a` importable-pool
//! list (rendered by the shared `show_import` block helpers).

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_EXPORT};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, CommandDescriptor,
};
use crate::import::list_pool_devices;

pub(crate) fn cmd_export(
    names: &[String],
    list: bool,
    force: bool,
    dir: Option<&str>,
    altroot: Option<&str>,
    exclude: &[String],
    load_keys: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): route through `/dev/oxidefs` — the
    // kernel handler flushes, writes the `POOL_STATE_EXPORTED` labels, and
    // detaches the pool. `-a` (list) has no kernel command.
    if driver_is_kernel() {
        if list {
            bail!("opool export: -a (list) is not supported by the kernel driver");
        }
        if names.is_empty() {
            bail!("opool export: no pool name supplied (use `opool export -a` to list)");
        }
        for n in names {
            PoolConfig::validate_name(n)
                .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
        }
        for n in names {
            let mut src = oxidefs_user::Nvlist::new();
            src.set_bool("force", force);
            dispatch_via_kernel(IocCmd::PoolExport, n, Some(&src), json)?;
        }
        return Ok(());
    }

    if list {
        // Engine mode: with `-d`, list the importable candidates on that
        // device directory (`spa_tryimport` probe); without it, list the
        // registered (exportable) pools.
        if engine_mode() {
            let root = oxidefs_server::engine::default_root();
            match dir {
                Some(d) => {
                    let devices = list_pool_devices(d)?;
                    if devices.is_empty() {
                        bail!("opool export: no devices found in '{d}'");
                    }
                    let candidates = oxidefs_server::spa_engine::SpaPool::tryimport(&devices)
                        .map_err(|e| anyhow::anyhow!("cannot probe '{d}': {e}"))?;
                    return render_importable(&candidates, json);
                }
                None => {
                    let pools = oxidefs_server::spa_engine::spa_registered_pools(&root);
                    if json {
                        println!("{}", serde_json::json!({ "pools": pools }));
                    } else if pools.is_empty() {
                        println!("exportable pools (none)");
                    } else {
                        println!("exportable pools:");
                        for p in &pools {
                            println!("  {p}");
                        }
                    }
                    return Ok(());
                }
            }
        }
        if json {
            let desc = CommandDescriptor {
                command: IocCmd::PoolExport.to_string(),
                cmd_num: ZFS_IOC_POOL_EXPORT,
                payload: serde_json::json!({ "list": true }),
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
        } else {
            println!("importable pools (MVP: no backend registered yet):");
            println!("  (none)");
        }
        return Ok(());
    }

    if names.is_empty() {
        bail!("opool export: no pool name supplied (use `opool export -a` to list)");
    }
    for n in names {
        PoolConfig::validate_name(n)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolExport.to_string(),
        cmd_num: ZFS_IOC_POOL_EXPORT,
        payload: serde_json::json!({
            "names": names,
            "force": force,
            "altroot": altroot,
            "exclude": exclude,
            "load_keys": load_keys,
        }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolExport, &desc, json);
    }

    // Engine path (C `zpool export name…` — silent on success): flush the
    // pool, mark its labels `POOL_STATE_EXPORTED`, and unregister it.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        for n in names {
            match oxidefs_server::spa_engine::spa_export_pool(&root, n, force) {
                Ok(()) => {}
                Err(e) => {
                    let msg = match &e {
                        Error::PoolNotFound => format!("cannot export '{n}': no such pool"),
                        other => format!("cannot export '{n}': {other}"),
                    };
                    eprintln!("{msg}");
                    std::process::exit(1);
                }
            }
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        for n in names {
            println!("export pool '{}'{}", n, if force { " (force)" } else { "" });
        }
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolExport,
            ZFS_IOC_POOL_EXPORT
        );
    }
    Ok(())
}

/// Render importable-pool candidates in the C `zpool import` list-mode
/// format (C `show_import` + `print_import_config`,
/// `cmd/zpool/zpool_main.c`): one detail block per candidate, separated
/// by a blank line when there are several:
///
/// ```text
///   pool: tank
///     id: 1234567890123456789
///  state: ONLINE
/// action: The pool can be imported using its name or numeric identifier.
/// config:
///
/// \ttank            ONLINE
/// \t  /path/to/img  ONLINE
/// ```
///
/// The engine MVP reports healthy pools, so the pool and vdev states are
/// `ONLINE` (C `zpool_state_to_name` on a tryimport probe). Zero
/// candidates is C parity: `no pools available to import` on stderr with
/// rc=0 (a nameless list is not an error in C).
pub(crate) fn render_importable(candidates: &[oxidefs_server::Nvlist], json: bool) -> Result<()> {
    if json {
        let arr: Vec<serde_json::Value> = candidates
            .iter()
            .map(|c| {
                serde_json::json!({
                    "name": c.get_string("name"),
                    "state": c.get_u64("state").map(pool_state_name),
                    "pool_guid": c.get_u64("pool_guid"),
                    "txg": c.get_u64("txg"),
                    "location": first_leaf_path(c),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&arr)?);
        return Ok(());
    }
    if candidates.is_empty() {
        eprintln!("no pools available to import");
        return Ok(());
    }
    for (i, c) in candidates.iter().enumerate() {
        if i > 0 {
            // C `import_pools`: a blank line separates consecutive blocks.
            println!();
        }
        render_import_block(c);
    }
    Ok(())
}

/// One C `show_import` detail block (the engine MVP shape: a healthy pool,
/// no comment/status lines).
fn render_import_block(candidate: &oxidefs_server::Nvlist) {
    let name = candidate.get_string("name").unwrap_or("");
    let guid = candidate.get_u64("pool_guid").unwrap_or(0);

    // (depth, display name) rows — C prints the pool name at depth 0 and
    // each vdev at depth 2·level. The C tryimport config's `vdev_tree`
    // starts at the root vdev (the engine label tree starts at the top
    // vdev), so a literal `root` node is unwrapped and its children are
    // walked from depth 2.
    let mut rows: Vec<(usize, String)> = vec![(0, name.to_string())];
    if let Some(tree) = candidate.get_nvlist("vdev_tree") {
        let tops: Vec<&oxidefs_server::Nvlist> = if tree.get_string("type") == Some("root") {
            tree.get_nvlist_array("children")
                .map(|a| a.iter().collect())
                .unwrap_or_default()
        } else {
            vec![tree]
        };
        for top in tops {
            walk_import_rows(top, 2, &mut rows);
        }
    }

    // C `max_width`: the max of `strlen(name) + depth` over the vdev
    // names and the pool name, minimum 10.
    let width = rows
        .iter()
        .map(|(d, n)| n.len() + d)
        .max()
        .unwrap_or(0)
        .max(10);

    println!("  pool: {name}");
    println!("    id: {guid}");
    println!(" state: ONLINE");
    println!("action: The pool can be imported using its name or numeric identifier.");
    println!("config:");
    println!();
    for (depth, display) in &rows {
        println!(
            "\t{:pad$}{:<w$}  ONLINE",
            "",
            display,
            pad = depth,
            w = width - depth
        );
    }
}

/// Append the `(depth, display name)` rows for `node` and its children
/// (C `print_import_config` recurses at `depth + 2`; the display name is
/// the leaf `path`, or `<type>-<id>` for an internal vdev — C
/// `zpool_vdev_name` with `VDEV_NAME_TYPE_ID`, where the id is the vdev's
/// own `id` — its sibling position in the parent's children array. C
/// `vdev_alloc`'s load path (`vdev.c:822`) `VERIFY`s `label_id == id`, the
/// parse-loop index, so the label id **is** the display id — no offset).
fn walk_import_rows(node: &oxidefs_server::Nvlist, depth: usize, rows: &mut Vec<(usize, String)>) {
    let display = match node.get_string("path") {
        Some(p) => p.to_string(),
        None => {
            let ty = node.get_string("type").unwrap_or("vdev");
            let id = node.get_u64("id").unwrap_or(0);
            format!("{ty}-{id}")
        }
    };
    rows.push((depth, display));
    for child in node.get_nvlist_array("children").unwrap_or_default() {
        walk_import_rows(child, depth + 2, rows);
    }
}

/// `pool_state_t` name for the label `state` field (0 = ACTIVE,
/// 1 = EXPORTED).
fn pool_state_name(state: u64) -> &'static str {
    match state {
        0 => "active",
        1 => "exported",
        _ => "unknown",
    }
}

/// The first leaf's `path` in the candidate's `vdev_tree` (the C list-mode
/// LOCATION column), or `None` when the config carries no leaf paths.
fn first_leaf_path(candidate: &oxidefs_server::Nvlist) -> Option<String> {
    fn walk(nv: &oxidefs_server::Nvlist) -> Option<String> {
        if let Some(p) = nv.get_string("path") {
            return Some(p.to_string());
        }
        for child in nv.get_nvlist_array("children").unwrap_or_default() {
            if let Some(p) = walk(child) {
                return Some(p);
            }
        }
        None
    }
    candidate.get_nvlist("vdev_tree").and_then(walk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_server::Nvlist;

    /// A C-shaped tryimport candidate (root → mirror(id 0) → two file leaves).
    fn c_candidate() -> Nvlist {
        let mut leaf0 = Nvlist::new();
        leaf0.set_string("type", "file");
        leaf0.set_string("path", "/scratch/o2_cpool/c0.img");
        let mut leaf1 = Nvlist::new();
        leaf1.set_string("type", "file");
        leaf1.set_string("path", "/scratch/o2_cpool/c1.img");
        let mut mirror = Nvlist::new();
        mirror.set_string("type", "mirror");
        mirror.set_u64("id", 0);
        mirror.set_nvlist_array("children", vec![leaf0, leaf1]);
        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_nvlist_array("children", vec![mirror]);
        let mut candidate = Nvlist::new();
        candidate.set_string("name", "ctest2");
        candidate.set_u64("pool_guid", 12345);
        candidate.set_nvlist("vdev_tree", root);
        candidate
    }

    /// The `walk_import_rows` rows for a candidate's top vdev(s), mirroring
    /// `render_import_block`'s root-unwrap.
    fn top_rows(candidate: &Nvlist) -> Vec<(usize, String)> {
        let mut rows = Vec::new();
        let tree = candidate.get_nvlist("vdev_tree").unwrap();
        let tops: Vec<&Nvlist> = if tree.get_string("type") == Some("root") {
            tree.get_nvlist_array("children")
                .map(|a| a.iter().collect())
                .unwrap_or_default()
        } else {
            vec![tree]
        };
        for top in tops {
            walk_import_rows(top, 2, &mut rows);
        }
        rows
    }

    #[test]
    fn walk_import_rows_uses_the_label_id_verbatim() {
        let rows = top_rows(&c_candidate());
        // The mirror is the label's own id (0) — **not** `id + 1` (the old bug,
        // refuted by C `vdev_alloc` `VDEV_ALLOC_LOAD`, `vdev.c:822`).
        assert_eq!(rows[0], (2, "mirror-0".to_string()));
        // The leaves carry their full paths.
        assert_eq!(rows[1], (4, "/scratch/o2_cpool/c0.img".to_string()));
        assert_eq!(rows[2], (4, "/scratch/o2_cpool/c1.img".to_string()));
    }

    #[test]
    fn walk_import_rows_two_tops_are_id_0_and_1() {
        let mut leaf0 = Nvlist::new();
        leaf0.set_string("type", "file");
        leaf0.set_string("path", "/scratch/o2_cpool/c0.img");
        let mut mirror0 = Nvlist::new();
        mirror0.set_string("type", "mirror");
        mirror0.set_u64("id", 0);
        mirror0.set_nvlist_array("children", vec![leaf0]);
        let mut leaf1 = Nvlist::new();
        leaf1.set_string("type", "file");
        leaf1.set_string("path", "/scratch/o2_cpool/c1.img");
        let mut mirror1 = Nvlist::new();
        mirror1.set_string("type", "mirror");
        mirror1.set_u64("id", 1);
        mirror1.set_nvlist_array("children", vec![leaf1]);
        let mut root = Nvlist::new();
        root.set_string("type", "root");
        root.set_nvlist_array("children", vec![mirror0, mirror1]);
        let mut candidate = Nvlist::new();
        candidate.set_nvlist("vdev_tree", root);

        let rows = top_rows(&candidate);
        assert_eq!(rows[0], (2, "mirror-0".to_string()));
        assert_eq!(rows[1], (4, "/scratch/o2_cpool/c0.img".to_string()));
        assert_eq!(rows[2], (2, "mirror-1".to_string()));
        assert_eq!(rows[3], (4, "/scratch/o2_cpool/c1.img".to_string()));
    }
}
