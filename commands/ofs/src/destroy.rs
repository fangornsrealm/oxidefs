//! `ofs destroy` — destroy a dataset (and its children / snapshots).
//!
//! Engine mode (`OFS_ROOT` set) drives the real pool: the snapshot-spec path
//! (`head@tag`, C `zfs_iter_snapspec_v2`), the clone / hold gates, and the
//! pool-root / children / hold refusals (all with the OpenZFS wording).
//! Wire-parity mode emits a [`CommandDescriptor`].

use anyhow::Result;
use oxidefs_core::{Error, Txg};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_DESTROY};

use oxidefs_user::Nvlist;

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, kernel_unsupported,
    validate_dataset_name, CommandDescriptor,
};

/// `ofs destroy <name> [-r|-R] [-f] [-d]`.
pub fn run(
    name: &str,
    recursive: bool,
    force: bool,
    defer: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(name)?;

    // M3 kernel driver (18_PLAN §4.1): `recursive` / `force` are read from
    // the payload; `-d` (defer) has no kernel seam (the handler hardcodes
    // `defer` false) and bails honestly (SKIP).
    if driver_is_kernel() {
        if defer {
            kernel_unsupported("destroy -d");
        }
        let mut src = Nvlist::new();
        src.set_bool("recursive", recursive);
        src.set_bool("force", force);
        return dispatch_via_kernel(IocCmd::Destroy, name, Some(&src), json);
    }

    let payload = serde_json::json!({
        "name": name,
        "recursive": recursive,
        // D1 (O10): C's `-f` is a client-side force-unmount only — the
        // kernel call is `lzc_destroy(name)` (libzfs_dataset.c:3880) and
        // `zfs_destroy(zhp, defer)` never receives force
        // (zfs_main.c:1519-1520). It does NOT imply recursive.
        "force": force,
        // D16: the fuse/dispatch path keeps its pre-`-d` behavior; the flag
        // is recorded for the payload consumer.
        "defer": defer,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Destroy.to_string(),
        cmd_num: ZFS_IOC_DESTROY,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Destroy, &desc, json);
    }

    // Engine path (C `zfs destroy` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The pool root, a held dataset,
    // and (without `-R`) a non-empty dataset are all refused with the
    // OpenZFS wording (EPEM / EBUSY).
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        // The pool name is the first path segment of the HEAD (`tank@local`
        // is a pool-root snapshot name, not a pool name — C `zfs_open`
        // strips the `@tag` before the pool lookup; the same convention as
        // `ofs hold` / `ofs holds`).
        let head = name.split_once('@').map(|(h, _)| h).unwrap_or(name);
        let pool_name = head.split('/').next().unwrap_or(head);
        // D16 (C `destroy -d` sets `type = ZFS_TYPE_SNAPSHOT`): a name
        // without `@` is refused BEFORE any pool open (probed: the message
        // fires even for an existing filesystem).
        if defer && !name.contains('@') {
            eprintln!("cannot open '{name}': missing '@' delimiter in snapshot name");
            std::process::exit(1);
        }
        // C-compatible SPA pools (spa_pools.json) route through the
        // Spa/DslPool path, matching `ofs create`.
        if oxidefs_server::spa_engine::spa_pool_registered(&root, pool_name) {
            let res =
                oxidefs_server::spa_engine::SpaPool::open(&root, pool_name).and_then(|mut pool| {
                    pool.spa
                        .destroy_dataset(name, recursive, defer)
                        .and_then(|_| {
                            // Commit the reclamation (K4): the txg sync
                            // re-packs the C-visible MOS (dropping the
                            // dataset's dnode-array slots) and rewrites the
                            // labels — see `ofs create` above.
                            pool.sync()
                        })
                });
            if let Err(e) = res {
                // C `zfs_check_snap_cb` (the client-side hold gate, probed
                // zfs 2.4.4): a HELD SNAPSHOT without `-d` reads the pinned
                // "it's being held" wording — not the kernel EBUSY
                // (the engine branch's pass-2 hold gate, same text).
                let msg = if !defer
                    && name.contains('@')
                    && matches!(e, Error::TemporarilyUnavailable)
                {
                    format!(
                        "cannot destroy snapshot {name}: it's being held. Run 'zfs holds -r {name}' to see holders."
                    )
                } else {
                    oxidefs_server::engine::error_message("destroy", name, &e)
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }

        // K5 (C `zfs destroy head@spec`): the snapshot path.  The tag
        // spec follows C `zfs_iter_snapspec_v2` (`tag`, `A%B`, `%A`,
        // `A%`, `%`, comma lists; `*` is a LITERAL tag, never a
        // wildcard).  The clone gate wins over the hold gate (probed).
        if name.contains('@') {
            let (head, spec) = name.rsplit_once('@').expect("checked above");
            let mut pool = match oxidefs_server::engine::Pool::open(&root, pool_name, Txg::MINIMUM)
            {
                Ok(p) => p,
                Err(_) => {
                    eprintln!("cannot open '{head}': dataset does not exist");
                    std::process::exit(1);
                }
            };
            let doomed: Vec<String> = match pool.dataset(head) {
                Some(head_ds) => resolve_snap_tags(&head_ds.snapnames, spec),
                None => {
                    eprintln!("cannot open '{head}': dataset does not exist");
                    std::process::exit(1);
                }
            };
            if doomed.is_empty() {
                eprintln!("could not find any snapshots to destroy; check snapshot names.");
                std::process::exit(1);
            }
            // Pass 1: the clone gate (C checks dependent clones before
            // holds — a snapshot with both reads the clone message).
            // Skipped by `-d` (C `lzc_destroy_snaps(nv, defer, &err)`
            // bypasses the gates in the kernel — probed: both a held
            // snapshot and a cloned one defer silently).
            if !defer {
                for tag in &doomed {
                    let snap = format!("{head}@{tag}");
                    let mut clones: Vec<String> = pool
                        .pool
                        .datasets()
                        .values()
                        .filter(|d| d.prop_origin() == snap)
                        .map(|d| d.name.clone())
                        .collect();
                    if clones.is_empty() {
                        continue;
                    }
                    if recursive {
                        // D1 (O10): C's `-f` does not bypass the
                        // dependent-clone gate (`zfs destroy head@snap -f`
                        // still refuses — the gate is in
                        // `zfs_check_snap_cb`'s collection, client-side,
                        // keyed on `-r` alone).
                        clones.sort();
                        for c in &clones {
                            if let Err(e) = pool.destroy_dataset(c, Txg::MINIMUM, true, false) {
                                eprintln!(
                                    "{}",
                                    oxidefs_server::engine::error_message("destroy", c, &e)
                                );
                                std::process::exit(1);
                            }
                        }
                    } else {
                        clones.sort();
                        let list = clones.join("\n");
                        eprintln!(
                            "cannot destroy '{snap}': snapshot has dependent clones\n\
                             use '-R' to destroy the following datasets:\n{list}"
                        );
                        std::process::exit(1);
                    }
                }
                // Pass 2: the hold gate (C wording: no quotes, `destroy
                // snapshot <name>`).
                for tag in &doomed {
                    let snap = format!("{head}@{tag}");
                    if pool.holds(&snap).map(|h| !h.is_empty()).unwrap_or(false) {
                        eprintln!(
                            "cannot destroy snapshot {snap}: it's being held. Run 'zfs holds -r {snap}' to see holders."
                        );
                        std::process::exit(1);
                    }
                }
            }
            // The destroys (C `zfs destroy head@tag`: silent on success;
            // `-d` rides C's deferred path — the gates above are skipped).
            for tag in &doomed {
                let snap = format!("{head}@{tag}");
                if let Err(e) = pool.destroy_dataset(&snap, Txg::MINIMUM, false, defer) {
                    eprintln!(
                        "{}",
                        oxidefs_server::engine::error_message("destroy", &snap, &e)
                    );
                    std::process::exit(1);
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }

        let mut pool = match oxidefs_server::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("destroy", name, &e)
                );
                std::process::exit(1);
            }
        };
        // D1 (O10): `-f` is a no-op at the engine (C's force-unmount is
        // client-side; the children gate is unconditional in
        // `dsl_destroy_head_check_impl`, expected_holds = 0).
        if let Err(e) = pool.destroy_dataset(name, Txg::MINIMUM, recursive, false) {
            // Distinguish the refusal causes with the OpenZFS wording (C
            // `zfs destroy`): the pool root reads "operation does not apply
            // to pools" (EPERM); a live hold reads "dataset is busy" (EBUSY);
            // surviving children read "filesystem has children" plus the
            // child list (EBUSY).
            let full = pool
                .pool
                .resolve_name(name)
                .unwrap_or_else(|_| name.to_string());
            let prefix = format!("{full}/");
            let mut children: Vec<String> = pool
                .pool
                .datasets()
                .values()
                .filter(|d| d.name.starts_with(&prefix))
                .map(|d| d.name.clone())
                .collect();
            children.sort();
            // C lists the head's own snapshots (tag order) after the
            // children — a head with only snapshots still reads
            // "filesystem has children".
            if let Some(head_ds) = pool.pool.datasets().values().find(|d| d.name == full) {
                for tag in head_ds.snapnames.keys() {
                    children.push(format!("{full}@{tag}"));
                }
            }
            let has_hold = pool.holds(name).map(|h| !h.is_empty()).unwrap_or(false);
            let msg = if matches!(e, Error::NotPermitted) && name == pool_name {
                format!(
                    "cannot destroy '{name}': operation does not apply to pools\n\
                     use 'zfs destroy -r {name}' to destroy all datasets in the pool\n\
                     use 'zpool destroy {name}' to destroy the pool itself"
                )
            } else if matches!(e, Error::TemporarilyUnavailable)
                && !has_hold
                && !children.is_empty()
            {
                let list = children.join("\n");
                format!(
                    "cannot destroy '{name}': filesystem has children\n\
                     use '-r' to destroy the following datasets:\n{list}"
                )
            } else {
                oxidefs_server::engine::error_message("destroy", name, &e)
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("{name} will be destroyed");
        println!("  recursive: {}", if recursive { "yes" } else { "no" });
        println!("  force:     {}", if force { "yes" } else { "no" });
        println!(
            "  command:   {} (0x{:06x})",
            IocCmd::Destroy,
            ZFS_IOC_DESTROY
        );
    }
    Ok(())
}

/// Resolve a C `zfs destroy` snapshot spec (`tag`, `A%B`, `%A`, `A%`,
/// `%`, comma lists) against the head's snapshot names — the C
/// `zfs_iter_snapspec_v2` semantics: each comma part resolves
/// independently; a part whose endpoint the head does not have contributes
/// nothing (C swallows the per-part ENOENT in `gather_snapshots`), and only
/// a spec that matches nothing reads `could not find any snapshots to
/// destroy`.  `*` is a literal tag in C (never a wildcard).
pub fn resolve_snap_tags(
    snapnames: &std::collections::BTreeMap<String, u64>,
    spec: &str,
) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in spec.split(',') {
        if part.is_empty() {
            // C: an empty part fails to open (ENOENT) and contributes
            // nothing; the other parts still resolve.
            continue;
        }
        if let Some(p) = part.find('%') {
            let first = &part[..p];
            let last = &part[p + 1..];
            // C: a named last endpoint the head lacks makes the part
            // ENOENT (it contributes nothing; the others still do).
            if !last.is_empty() && !snapnames.contains_key(last) {
                continue;
            }
            let mut part_tags: Vec<String> = Vec::new();
            let mut seen_first = first.is_empty(); // `%…` starts at the earliest
            for tag in snapnames.keys() {
                if !seen_first && !first.is_empty() && tag.as_str() == first {
                    seen_first = true;
                }
                if seen_first {
                    part_tags.push(tag.clone());
                }
                if !last.is_empty() && tag.as_str() == last {
                    break; // `…%` ends at the last (inclusive)
                }
            }
            // A first endpoint the head lacks matches nothing.
            if seen_first {
                tags.extend(part_tags);
            }
        } else if snapnames.contains_key(part) {
            // C: a single name the head lacks contributes nothing (the
            // per-part ENOENT is swallowed; the others still resolve).
            tags.push(part.to_string());
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::resolve_snap_tags;

    #[test]
    fn snap_tags_resolve_per_part() {
        let snaps = || {
            let mut m = std::collections::BTreeMap::new();
            m.insert("a1".to_string(), 1u64);
            m.insert("a2".to_string(), 2u64);
            m.insert("a3".to_string(), 3u64);
            m
        };
        // Single name.
        assert_eq!(resolve_snap_tags(&snaps(), "a2"), vec!["a2".to_string()]);
        // `*` is a literal tag (never a wildcard).
        assert!(resolve_snap_tags(&snaps(), "*").is_empty());
        // Ranges (inclusive endpoints; `first%` / `%last` open-ended).
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1%a3"),
            vec!["a1".to_string(), "a2".to_string(), "a3".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "%a2"),
            vec!["a1".to_string(), "a2".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "a2%"),
            vec!["a2".to_string(), "a3".to_string()]
        );
        // `%` is all.
        assert_eq!(
            resolve_snap_tags(&snaps(), "%"),
            vec!["a1".to_string(), "a2".to_string(), "a3".to_string()]
        );
        // C parity: a missing endpoint fails only its own comma part
        // (C swallows the per-part ENOENT); the rest still resolves.
        assert_eq!(
            resolve_snap_tags(&snaps(), "a2,ghost"),
            vec!["a2".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1,ghost%a3"),
            vec!["a1".to_string()]
        );
        assert_eq!(
            resolve_snap_tags(&snaps(), "ghost%a2,a3"),
            vec!["a3".to_string()]
        );
        // Nothing matched → empty (the caller reads "could not find any
        // snapshots to destroy").
        assert!(resolve_snap_tags(&snaps(), "ghost").is_empty());
        assert!(resolve_snap_tags(&snaps(), "*").is_empty());
        assert!(resolve_snap_tags(&snaps(), "*,ghost").is_empty());
        assert_eq!(
            resolve_snap_tags(&snaps(), "a1,a2,a3,ghost,a1"),
            vec![
                "a1".to_string(),
                "a2".to_string(),
                "a3".to_string(),
                "a1".to_string()
            ]
        );
    }
}
