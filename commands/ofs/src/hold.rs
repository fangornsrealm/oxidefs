//! `ofs hold` — hold a snapshot tag on a dataset (engine mode only: holds
//! gate `destroy`, C `dsl_destroy_head_check` → EBUSY).
//!
//! With `-r` (C `zfs hold -r`, K5 §8 D12) the tag is held on `<head>@<snap>`
//! and on every descendant `child@snap` that exists.  The `. `-reserved tag
//! prefix is a command-level error (C `zfs_do_hold_rele_impl`, hold-only).

use anyhow::Result;
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// The C `zfs hold` usage text (stderr after `tag may not start with '.'`,
/// rc 2) — probed byte-exact from live OpenZFS 2.4.4 (the `hold` line is
/// tab-indented; `zfs_main.c` line 412 + the `usage()` footer).
const HOLD_USAGE: &str = "usage:\n\thold [-r] <tag> <snapshot> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]";

/// `ofs hold [-r] <tag> <dataset>`.
pub fn run(tag: &str, dataset: &str, recursive: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: hold is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // D17 (C `zfs_do_hold_rele_impl`, hold-only): the `.`-reserved tag
    // prefix is a command-level error — real zfs prints this, the usage,
    // and exits 2 (C `usage(B_FALSE)`; the release side has no such check).
    if tag.starts_with('.') {
        eprintln!("tag may not start with '.'");
        eprintln!("{HOLD_USAGE}");
        std::process::exit(2);
    }
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("hold", dataset, &e)
            );
            std::process::exit(1);
        }
    };
    let result = if recursive {
        pool.hold_recursive(dataset, tag, Txg::MINIMUM)
    } else {
        pool.hold(dataset, tag, Txg::MINIMUM)
    };
    if let Err(e) = result {
        let msg = if matches!(e, Error::TagTooLong) {
            // C `zfs_hold_nvl` E2BIG → `EZFS_TAGTOOLONG` (byte-pinned in S08;
            // holds-only, so it is *not* the shared `error_message`).
            format!("cannot hold snapshot '{dataset}': tag too long")
        } else if recursive {
            hold_recursive_error(&pool, dataset, tag, &e)
        } else {
            oxidefs_fuse::engine::error_message("hold", dataset, &e)
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs hold`: silent on success.
    Ok(())
}

/// K5 §8 D12 — the recursive-hold error text (C `zfs hold -r` /
/// `zfs_hold_nvl`), distinct from the shared `error_message` (which maps
/// `AlreadyExists` → "dataset already exists" — correct for create/clone, but
/// a hold reports the already-held tag, `tag already exists on this dataset`).
///
/// The error names the *specific* snapshot (C `zfs_hold_nvl` reports the
/// kernel's per-snapshot EEXIST with that snapshot's name — probed: a
/// child-only hold reads `cannot hold snapshot '<child>@<snap>'`), and the
/// two missing-dataset cases keep the C wording (probed, zfs 2.4.4):
/// the head itself is missing → `cannot open '<head>': dataset does not
/// exist` (the `@snap` suffix is *not* in the reported name); the head exists
/// but no node carries the snapshot → `cannot hold snapshot '<head>@<snap>':
/// dataset does not exist` (C `zfs_hold`'s empty collection, ENOENT).
fn hold_recursive_error(
    pool: &oxidefs_fuse::engine::Pool,
    dataset: &str,
    tag: &str,
    e: &Error,
) -> String {
    match e {
        Error::TagTooLong => {
            // C `zfs_hold_nvl` E2BIG → `EZFS_TAGTOOLONG` (the recursive
            // check phase rejects it in the first node).
            format!("cannot hold snapshot '{dataset}': tag too long")
        }
        Error::AlreadyExists => {
            let name = pool
                .first_held_recursive(dataset, tag)
                .unwrap_or_else(|| dataset.to_string());
            format!("cannot hold snapshot '{name}': tag already exists on this dataset")
        }
        Error::DatasetNotFound => {
            let head = dataset.rsplit_once('@').map(|(h, _)| h).unwrap_or(dataset);
            if pool.dataset(head).is_none() {
                format!("cannot open '{head}': dataset does not exist")
            } else {
                format!("cannot hold snapshot '{dataset}': dataset does not exist")
            }
        }
        Error::InvalidArgument if !dataset.contains('@') => {
            format!("'{dataset}' is not a snapshot")
        }
        other => oxidefs_fuse::engine::error_message("hold", dataset, other),
    }
}
