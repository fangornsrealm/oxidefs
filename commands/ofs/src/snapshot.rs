//! `ofs snapshot` — create one or more snapshots.
//!
//! Engine mode (`OFS_ROOT` set) drives the real pool: the recursive path
//! (C `zfs snapshot -r`, all-or-nothing with every per-node EEXIST reported)
//! and the single-snapshot path.  Wire-parity mode emits a
//! [`CommandDescriptor`].  C `zfs snapshot` is silent on success.

use anyhow::{bail, Result};
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_SNAPSHOT};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, kernel_unsupported,
    validate_dataset_name, CommandDescriptor,
};

/// C `zfs snapshot` usage text (stderr on a malformed name, rc 2) —
/// probed from live OpenZFS (the `snapshot` line is tab-indented).
const SNAPSHOT_USAGE: &str = "usage:\n\tsnapshot [-r] [-o property=value] ... <filesystem|volume>@<snap> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]";

/// `ofs snapshot [-r] [--name <tag>] <head>...`.
pub fn run(
    names: &[String],
    recursive: bool,
    tag: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if names.is_empty() {
        bail!("at least one dataset name is required");
    }
    for n in names {
        validate_dataset_name(n)?;
    }

    // M3 kernel driver (18_PLAN §4.1): a single `head@tag` snapshot (the
    // kernel `Snapshot` handler reads `zc_name` and ignores the payload);
    // recursive (`-r`) has no kernel seam and bails honestly (SKIP).
    if driver_is_kernel() {
        if recursive {
            kernel_unsupported("snapshot -r");
        }
        let n = &names[0];
        let full = if n.contains('@') {
            n.clone()
        } else {
            let Some(tag) = tag else {
                kernel_unsupported("snapshot (no head@tag)");
            };
            format!("{n}@{tag}")
        };
        return dispatch_via_kernel(IocCmd::Snapshot, &full, None, json);
    }

    let snaps: Vec<String> = names
        .iter()
        .map(|n| match tag {
            Some(t) => format!("{n}@{t}"),
            None => format!("{n}@local"),
        })
        .collect();

    let payload = serde_json::json!({
        "datasets": names,
        "tag": tag,
        "snapshots": snaps,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Snapshot.to_string(),
        cmd_num: ZFS_IOC_SNAPSHOT,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Snapshot, &desc, json);
    }

    // Engine path (C `zfs snapshot` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The tag comes from the `head@tag`
    // name (C syntax); `--name` is the CLI fallback.
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        if recursive {
            // C `zfs snapshot -r <head>@<tag>`: the head and every
            // descendant filesystem gets `@<tag>` (C `zfs_snapshot_cb` +
            // `zfs_iter_filesystems_v2` → one `zfs_snapshot_nvl` batch).
            // All-or-nothing, **all** per-node EEXIST errors reported
            // (tree order, head first), then `no snapshots were created`
            // (C `zfs_do_snapshot`, stderr, rc 1; `-r` sets
            // `multiple_snaps`). MVP: a single head (C accepts several
            // names, each a head).
            let n = &names[0];
            let (head, tag_part) = match n.split_once('@') {
                Some((h, t)) if !t.is_empty() => (h, t),
                _ => match tag {
                    Some(t) if !t.is_empty() => (n.as_str(), t),
                    _ => {
                        // C: no `head@tag` name → usage, rc 2.
                        eprintln!("{SNAPSHOT_USAGE}");
                        std::process::exit(2);
                    }
                },
            };
            let pool_name = head.split('/').next().unwrap_or(head);
            let mut pool = match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
                Ok(p) => p,
                Err(_) => {
                    // C: the head (or its pool) is missing →
                    // cannot-open + usage, rc 2.
                    eprintln!("cannot open '{head}': dataset does not exist");
                    eprintln!("{SNAPSHOT_USAGE}");
                    std::process::exit(2);
                }
            };
            if pool.dataset(head).is_none() {
                // C `zfs_open` in the argv loop: a missing head is
                // cannot-open + usage, rc 2 — checked BEFORE the name
                // validation (probed: `pp/ghost@a@b` reports the open
                // error, not the invalid-name one).
                eprintln!("cannot open '{head}': dataset does not exist");
                eprintln!("{SNAPSHOT_USAGE}");
                std::process::exit(2);
            }
            if n.matches('@').count() >= 2 {
                // C `zfs_validate_name` (EZFS_INVALIDNAME) — and, because
                // `-r` set `multiple_snaps`, the trailing `no snapshots
                // were created` (probed byte-exact).
                eprintln!(
                    "cannot create snapshot '{n}': multiple '@' and/or '#' delimiters in name"
                );
                eprintln!("no snapshots were created");
                std::process::exit(1);
            }
            match pool.snapshot_recursive(head, tag_part) {
                Ok(oxidefs_server::engine::RecursiveSnapshot::Created) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&desc)?);
                    }
                    return Ok(());
                }
                Ok(oxidefs_server::engine::RecursiveSnapshot::AlreadyExists(snapshots)) => {
                    for s in &snapshots {
                        eprintln!("cannot create snapshot '{s}': dataset already exists");
                    }
                    eprintln!("no snapshots were created");
                    std::process::exit(1);
                }
                Err(e) => {
                    let (msg, rc) = match e {
                        Error::DatasetNotFound | Error::NotFound => {
                            (format!("cannot open '{head}': dataset does not exist"), 2)
                        }
                        _ => (oxidefs_server::engine::error_message("snapshot", n, &e), 1),
                    };
                    eprintln!("{msg}");
                    if rc == 2 {
                        eprintln!("{SNAPSHOT_USAGE}");
                    }
                    std::process::exit(rc);
                }
            }
        }
        for n in names {
            if n.matches('@').count() >= 2 {
                eprintln!(
                    "cannot create snapshot '{n}': multiple '@' and/or '#' delimiters in name"
                );
                std::process::exit(1);
            }
            let (head, tag_part) = match n.split_once('@') {
                Some((h, t)) if !t.is_empty() => (h, t.to_string()),
                _ => match tag {
                    Some(t) if !t.is_empty() => (n.as_str(), t.to_string()),
                    _ => {
                        // C `zfs snapshot` without a `head@tag` name:
                        // usage on stderr, rc 2.
                        eprintln!("{SNAPSHOT_USAGE}");
                        std::process::exit(2);
                    }
                },
            };
            let pool_name = head.split('/').next().unwrap_or(head);
            let mut pool = match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
                Ok(p) => p,
                Err(_) => {
                    // C: the head (or its pool) is missing —
                    // cannot-open + usage, rc 2.
                    eprintln!("cannot open '{head}': dataset does not exist");
                    eprintln!("{SNAPSHOT_USAGE}");
                    std::process::exit(2);
                }
            };
            if let Err(e) = pool.snapshot(head, &tag_part) {
                let (msg, rc) = match e {
                    Error::AlreadyExists => (
                        format!("cannot create snapshot '{n}': dataset already exists"),
                        1,
                    ),
                    Error::DatasetNotFound | Error::NotFound => {
                        (format!("cannot open '{head}': dataset does not exist"), 2)
                    }
                    _ => (oxidefs_server::engine::error_message("snapshot", n, &e), 1),
                };
                eprintln!("{msg}");
                if rc == 2 {
                    eprintln!("{SNAPSHOT_USAGE}");
                }
                std::process::exit(rc);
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
        println!("will create {} snapshot(s):", snaps.len());
        for s in &snaps {
            println!("  {s}");
        }
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::Snapshot,
            ZFS_IOC_SNAPSHOT
        );
    }
    Ok(())
}
