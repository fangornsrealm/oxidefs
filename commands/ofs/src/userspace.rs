//! `ofs userspace` / `ofs groupspace` (D10) — per-uid/gid quota introspection
//! (C `zfs userspace` / `groupspace`) over a ZPL dataset vdev under the
//! engine root. Routes the engine `Zfs` to the zfsfs quota surface:
//! `set_user_quota` / `get_user_quota` / `user_used` / `user_objused` /
//! `get_user_objquota` (P1.7 quota slices 3+4).
//!
//! The presence of the optional `SIZE` argument decides set vs. get (cleaner
//! than a `-s`/`-g` flag pair):
//! - `ofs userspace <dataset> <uid>`        → get: print C's default column
//!   set `type name used quota objused objquota`
//! - `ofs userspace <dataset> <uid> <size>` → set: `userquota@<uid> = <size>`
//!
//! C prints these through `zfs_iter` with exactly that column set (C
//! `print_us_node`), `none` for an unset quota/objquota and nicenum sizes /
//! counts. **Introspection only** — the `userobjquota@N` *setting* is the
//! zfsfs `set_user_objquota` API (C's `zfs set userobjquota@N=count`
//! property surface is not yet routed through `ofs set`). Quota
//! enforcement (EDQUOT) landed in the P1.8 slice.

use anyhow::Result;
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::{Error, Txg};

use crate::common::engine_mode;
use crate::fs::fs_error_detail;
use crate::get_set::parse_size;

/// The fixed txg for ZPL I/O (matches the `ofs fs` / `ofs project` surface).
const TXG: Txg = Txg::MINIMUM;

/// `ofs userspace <dataset> <uid> [<size>]` — set (a `size` is present) or get
/// (it is absent) the user (uid) quota + used for `<uid>` (C `zfs userspace`).
pub fn run_user(dataset: &str, owner: u64, size: Option<String>) -> Result<()> {
    run_quota(dataset, owner, size, false)
}

/// `ofs groupspace <dataset> <gid> [<size>]` — set or get the group (gid)
/// quota + used for `<gid>` (C `zfs groupspace`).
pub fn run_group(dataset: &str, owner: u64, size: Option<String>) -> Result<()> {
    run_quota(dataset, owner, size, true)
}

/// The shared user/group quota surface: with a `size`, set the byte limit
/// (silent on success, C `zfs set userquota@<uid>=<size>`); without, print
/// the C default column set `type name used quota objused objquota`.
fn run_quota(dataset: &str, owner: u64, size: Option<String>, group: bool) -> Result<()> {
    let verb = if group { "groupspace" } else { "userspace" };
    if !engine_mode() {
        eprintln!("ofs: {verb} is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    let prop = if group {
        format!("groupquota@{owner}")
    } else {
        format!("userquota@{owner}")
    };
    let mut zfs = mount(dataset);
    match size {
        Some(raw) => {
            let limit = parse_size(&prop, &raw)?;
            if group {
                zfs.set_group_quota(owner, limit, TXG)
                    .unwrap_or_else(|e| die(dataset, &e));
            } else {
                zfs.set_user_quota(owner, limit, TXG)
                    .unwrap_or_else(|e| die(dataset, &e));
            }
            // C `zfs set userquota@<uid>=<size>`: silent on success.
        }
        None => {
            let (quota, used, objquota, objused) = if group {
                (
                    zfs.get_group_quota(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.group_used(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.get_group_objquota(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.group_objused(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                )
            } else {
                (
                    zfs.get_user_quota(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.user_used(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.get_user_objquota(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                    zfs.user_objused(owner, TXG)
                        .unwrap_or_else(|e| die(dataset, &e)),
                )
            };
            // C `print_us_node`: unset quota/objquota read as "none"; sizes
            // and object counts render through `zfs_nicenum`.
            let type_str = if group { "group" } else { "user" };
            let quota = if quota == 0 {
                "none".to_string()
            } else {
                zfs_nicenum(quota)
            };
            let objquota = if objquota == 0 {
                "none".to_string()
            } else {
                zfs_nicenum(objquota)
            };
            println!(
                "{type_str}  {owner}  {}  {quota}  {}  {objquota}",
                zfs_nicenum(used),
                zfs_nicenum(objused)
            );
        }
    }
    Ok(())
}

/// Open a ZPL dataset by name under the engine root (C `zfs_mount`), failing
/// with the OpenZFS wording (rc 1) when it is missing.
fn mount(dataset: &str) -> oxidefs_fuse::engine::Zfs {
    let root = oxidefs_fuse::engine::default_root();
    match oxidefs_fuse::engine::zpl_mount(&root, dataset, TXG) {
        Ok(zfs) => zfs,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("open", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// Emit the `cannot {verb} '<dataset>': <detail>` line (rc 1).
fn die(dataset: &str, e: &Error) -> ! {
    eprintln!(
        "cannot set/get quota for '{dataset}': {}",
        fs_error_detail(e)
    );
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_arg_round_trips_through_parse_size() {
        // `1G` / `4M` / bare bytes all parse (what a `SIZE` arg is passed as).
        assert_eq!(parse_size("userquota@1000", "1G").unwrap(), 1u64 << 30);
        assert_eq!(parse_size("groupquota@1000", "4M").unwrap(), 4u64 << 20);
        assert_eq!(parse_size("userquota@1000", "0").unwrap(), 0);
        // Garbage is the C `invalid value for '<prop>'` error.
        assert!(parse_size("userquota@1000", "abc").is_err());
    }

    #[test]
    fn quota_column_is_none_when_unset() {
        // The `0` → "none" mapping (C `print_us_node` `USFIELD_QUOTA`).
        let quota = 0u64;
        let rendered = if quota == 0 {
            "none".to_string()
        } else {
            zfs_nicenum(quota)
        };
        assert_eq!(rendered, "none");
        // A set quota renders as a nicenum.
        let quota = 1u64 << 30;
        let rendered = if quota == 0 {
            "none".to_string()
        } else {
            zfs_nicenum(quota)
        };
        assert_eq!(rendered, "1G");
    }
}
