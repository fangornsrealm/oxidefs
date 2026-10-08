//! `ofs release` — release a held tag from a dataset (engine mode only).
//!
//! With `-r` (C `zfs release -r`, K5 §8 D13) the tag is released from
//! `<head>@<snap>` and every descendant `child@snap` that exists.
//!
//! Note: unlike `hold`, C `zfs release` has **no** `.`-reserved tag check
//! (C `zfs_do_hold_rele_impl`: the check is `holding`-only) — a dot-tag
//! release is a plain not-held tag, `no such tag on this dataset`.

use anyhow::Result;
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// `ofs release [-r] <tag> <dataset>`.
pub fn run(tag: &str, dataset: &str, recursive: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: release is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("release", dataset, &e)
            );
            std::process::exit(1);
        }
    };
    let result = if recursive {
        pool.release_recursive(dataset, tag, Txg::MINIMUM)
    } else {
        pool.release(dataset, tag, Txg::MINIMUM)
    };
    if let Err(e) = result {
        let msg = if recursive {
            release_recursive_error(&pool, dataset, &e)
        } else if matches!(e, Error::NotFound) {
            // The dataset exists but the tag is not held (C `zfs release`).
            format!("cannot release '{dataset}@{tag}': hold does not exist")
        } else {
            oxidefs_fuse::engine::error_message("release", dataset, &e)
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs release`: silent on success.
    Ok(())
}

/// K5 §8 D13 — the recursive-release error text (C `zfs release -r`).
///
/// The message always names the **head** snapshot (C `zfs_release` builds
/// the error from `zhp->zfs_name`); the *wording* is the **last** node's
/// error (C `ha.error`, overwritten per node, head first) — probed, zfs
/// 2.4.4: not-held (C ESRCH) → `no such tag on this dataset`, snapshot
/// missing (C ENOENT) → `dataset does not exist`; a missing head reads
/// `cannot open '<head>': dataset does not exist` (the `@snap` suffix is not
/// in the reported name).
fn release_recursive_error(pool: &oxidefs_fuse::engine::Pool, dataset: &str, e: &Error) -> String {
    match e {
        Error::NotFound => {
            format!("cannot release hold from snapshot '{dataset}': no such tag on this dataset")
        }
        Error::DatasetNotFound => {
            let head = dataset.rsplit_once('@').map(|(h, _)| h).unwrap_or(dataset);
            if pool.dataset(head).is_none() {
                format!("cannot open '{head}': dataset does not exist")
            } else {
                format!("cannot release hold from snapshot '{dataset}': dataset does not exist")
            }
        }
        Error::InvalidArgument if !dataset.contains('@') => {
            format!("'{dataset}' is not a snapshot")
        }
        other => oxidefs_fuse::engine::error_message("release", dataset, other),
    }
}
