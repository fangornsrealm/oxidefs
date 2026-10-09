//! `ofs rename` — rename a dataset (engine mode, C `zfs rename`).
//!
//! The gates run in C's order (`zfs_do_rename` → `zfs_rename` →
//! `check_parents` → `dsl_dir_rename_check`), with the live-OpenZFS (2.4.4)
//! wording pinned:
//!
//! - no-op (identical names) → rc 0, silent;
//! - snapshot source → MVP gap (C renames the tag; the engine refuses);
//! - target with `@` → `cannot rename to '<t>': snapshot delimiter '@' is not expected here`;
//! - target without `/` → `cannot create '<t>': missing dataset name`;
//! - missing source → `cannot open '<s>': dataset does not exist`;
//! - cross-pool / target parent missing (C's `check_parents` bucket, before
//!   the same-pool gate) → `cannot create '<t>': no such pool '<pool>'` /
//!   `cannot create '<t>': parent does not exist`;
//! - cross-pool (parent present) → `cannot rename to '<t>': datasets must be within same pool`;
//! - descendant target → `cannot rename to '<t>': New dataset name cannot be a descendant of current dataset name`;
//! - target exists → `cannot rename '<s>': dataset already exists`.
//!
//! All failures are rc 1 (C `zfs_do_rename`'s `ret = (zfs_rename(...) != 0)`);
//! success is silent.

use anyhow::Result;
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// `ofs rename <source> <target>` (engine mode).
pub fn run(source: &str, target: &str) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: rename is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    // C `zfs_rename`: "if we have the same exact name, just return success".
    if source == target {
        return Ok(());
    }
    validate_dataset_name(source)?;
    validate_dataset_name(target)?;
    // MVP scope: C also renames a snapshot's tag (`head@s1` → `head@s2`);
    // the engine head-rename only (documented gap).
    if source.contains('@') {
        eprintln!("cannot rename '{source}': snapshot rename is not supported (engine gap)");
        std::process::exit(1);
    }
    // C `zfs_validate_name` on a non-snapshot source: a `@` in the target is
    // rejected before `check_parents` (C `snapshot delimiter '@' is not
    // expected here`).
    if target.contains('@') {
        eprintln!("cannot rename to '{target}': snapshot delimiter '@' is not expected here");
        std::process::exit(1);
    }
    // C `check_parents`'s first gate: the target must be pool-qualified
    // (C `missing dataset name`).
    let (dst_pool, parent) = match target.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => (
            target.split('/').next().unwrap_or(target).to_string(),
            parent.to_string(),
        ),
        _ => {
            eprintln!("cannot create '{target}': missing dataset name");
            std::process::exit(1);
        }
    };
    let root = oxidefs_fuse::engine::default_root();
    let src_pool = source.split('/').next().unwrap_or(source).to_string();
    // C `zfs_open` on the source: the pool, then the dataset.
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, &src_pool, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(Error::PoolNotFound) => {
            // C `zfs_open` (ENOENT aux "dataset does not exist") reports a
            // missing pool the same way as a missing dataset (probed).
            eprintln!("cannot open '{source}': dataset does not exist");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_fuse::engine::error_message("rename", source, &e)
            );
            std::process::exit(1);
        }
    };
    if pool.dataset_dsobj(source).is_err() {
        eprintln!("cannot open '{source}': dataset does not exist");
        std::process::exit(1);
    }
    // C `check_parents` on the target (before the same-pool gate): the target
    // pool and, when deeper than the pool root, the target's parent dataset
    // must exist.
    let parent_exists = if dst_pool == src_pool {
        parent == dst_pool || pool.dataset_dsobj(&parent).is_ok()
    } else {
        match oxidefs_fuse::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM) {
            Ok(dst) => parent == dst_pool || dst.dataset_dsobj(&parent).is_ok(),
            Err(_) => false,
        }
    };
    if !parent_exists {
        if dst_pool != src_pool
            && oxidefs_fuse::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM).is_err()
        {
            eprintln!("cannot create '{target}': no such pool '{dst_pool}'");
        } else {
            eprintln!("cannot create '{target}': parent does not exist");
        }
        std::process::exit(1);
    }
    // C `zfs_rename`'s CROSSTARGET gate (the pool prefixes differ).
    if dst_pool != src_pool {
        eprintln!("cannot rename to '{target}': datasets must be within same pool");
        std::process::exit(1);
    }
    // C `is_descendant` (`old` + `/` prefix, so the sibling `data2` does not
    // match).
    if target.len() > source.len()
        && target.starts_with(source)
        && target.as_bytes()[source.len()] == b'/'
    {
        eprintln!("cannot rename to '{target}': New dataset name cannot be a descendant of current dataset name");
        std::process::exit(1);
    }
    // C `dsl_dir_rename_check`'s EEXIST (`mynewname == NULL`).
    if pool.dataset_dsobj(target).is_ok() {
        eprintln!("cannot rename '{source}': dataset already exists");
        std::process::exit(1);
    }
    // The verb (silent on success, C `zfs rename`).
    if let Err(e) = pool.rename(source, target, Txg::MINIMUM) {
        let (code, msg) = rename_error(source, target, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    Ok(())
}

/// C `zfs rename` error wording for the DSL-level failures that pass the CLI
/// pre-gates (all rc 1 — C `zfs_do_rename`'s boolean return).
fn rename_error(source: &str, target: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (1, format!("cannot open '{source}': dataset does not exist")),
        Error::AlreadyExists => (
            1,
            format!("cannot rename '{source}': dataset already exists"),
        ),
        Error::InvalidArgument => (1, format!("cannot rename to '{target}': invalid name")),
        other => (
            1,
            oxidefs_fuse::engine::error_message("rename", source, &other),
        ),
    }
}
