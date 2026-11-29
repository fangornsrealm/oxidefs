//! `ofs release` — release a held tag from a dataset (engine mode only).
//!
//! With `-r` (C `zfs release -r`, K5 §8 D13) the tag is released from
//! `<head>@<snap>` and every descendant `child@snap` that exists.
//!
//! Note: unlike `hold`, C `zfs release` has **no** `.`-reserved tag check
//! (C `zfs_do_hold_rele_impl`: the check is `holding`-only) — a dot-tag
//! release is a plain not-held tag, `no such tag on this dataset`.

use anyhow::Result;
use oxidefs_core::Error;

use crate::common::{driver_is_kernel, engine_mode, kernel_unsupported, validate_dataset_name};

/// `ofs release [-r] <tag> <dataset>`.
pub fn run(tag: &str, dataset: &str, recursive: bool) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): there is no kernel release `IocCmd`
    // — the scope gap is reported (SKIP) rather than a spurious FAIL.
    if driver_is_kernel() {
        kernel_unsupported("release");
    }
    if !engine_mode() {
        eprintln!("ofs: release is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(dataset)?;
    // C `zfs_do_hold_rele_impl`: the `strchr(path, '@')` check precedes any
    // pool/dataset open (probed, zfs 2.4.4: fires even for a missing pool).
    let head = dataset.split_once('@').map(|(h, _)| h).unwrap_or(dataset);
    if !dataset.contains('@') {
        eprintln!("'{dataset}' is not a snapshot");
        std::process::exit(1);
    }
    let root = oxidefs_server::engine::default_root();
    // The pool is the HEAD's first component (C `zfs_open(parent)` — the
    // `@tag` suffix is stripped before the open). SPA-registered pools and
    // separate-vdev engine pools both own the dataset layer — `AnyPool`
    // consults the SPA registry first.
    let pool_name = head.split('/').next().unwrap_or(head);
    let mut pool = match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
        Ok(pool) => pool,
        Err(_) => {
            // C `zfs_open(parent)` failure (probed, zfs 2.4.4): the head —
            // not the snapshot — is named.
            eprintln!("cannot open '{head}': dataset does not exist");
            std::process::exit(1);
        }
    };
    let rt = &oxidefs_server::spa_engine::RealTime;
    let result = if recursive {
        pool.release_recursive(dataset, tag, rt)
    } else {
        pool.release(dataset, tag, rt)
    };
    if let Err(e) = result {
        let msg = if recursive {
            release_recursive_error(&pool, dataset, &e)
        } else {
            release_error(&pool, dataset, &e)
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs release`: silent on success.
    Ok(())
}

/// C `zfs release` (non-recursive) error wording (C `zfs_release`): a
/// missing snapshot reads `cannot release hold from snapshot '<name>':
/// dataset does not exist` (C ENOENT; the head itself is named when it is
/// gone — `cannot open '<head>': dataset does not exist`), and a head that
/// exists but does not carry the tag reads `cannot release hold from
/// snapshot '<name>': no such tag on this dataset` (C ESRCH →
/// `EZFS_REFTAG_RELE`).
fn release_error(pool: &oxidefs_server::engine::AnyPool, dataset: &str, e: &Error) -> String {
    match e {
        Error::NotFound => {
            format!("cannot release hold from snapshot '{dataset}': no such tag on this dataset")
        }
        Error::DatasetNotFound => {
            let head = dataset.split_once('@').map(|(h, _)| h).unwrap_or(dataset);
            if pool.dataset(head).is_none() {
                format!("cannot open '{head}': dataset does not exist")
            } else {
                format!("cannot release hold from snapshot '{dataset}': dataset does not exist")
            }
        }
        other => oxidefs_server::engine::error_message("release", dataset, other),
    }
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
fn release_recursive_error(
    pool: &oxidefs_server::engine::AnyPool,
    dataset: &str,
    e: &Error,
) -> String {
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
        other => oxidefs_server::engine::error_message("release", dataset, other),
    }
}
