//! `ofs promote` — promote a clone to the head (engine mode only, like
//! `hold` / `release` — there is no wire `IocCmd::Promote`).
//!
//! The clone becomes the head; the origin head becomes a clone of the
//! (renamed) snapshot.  C `zfs promote` is silent on success.

use anyhow::Result;
use oxidefs_core::Error;

use crate::common::{driver_is_kernel, engine_mode, kernel_unsupported, validate_dataset_name};

/// `ofs promote <clone>`.
pub fn run(clone: &str) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): there is no kernel promote `IocCmd`
    // — the scope gap is reported (SKIP) rather than a spurious FAIL.
    if driver_is_kernel() {
        kernel_unsupported("promote");
    }
    if !engine_mode() {
        eprintln!("ofs: promote is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(clone)?;
    if clone.contains('@') {
        eprintln!("cannot open '{clone}': snapshot delimiter '@' is not expected here");
        std::process::exit(1);
    }
    let root = oxidefs_server::engine::default_root();
    let pool_name = clone.split('/').next().unwrap_or(clone);
    // SPA-registered pools (C-compatible, `opool create`) and separate-vdev
    // engine pools both own the dataset layer — `AnyPool` consults the SPA
    // registry first.
    let mut pool = match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
        Ok(p) => p,
        Err(_) => {
            eprintln!("cannot open '{clone}': dataset does not exist");
            std::process::exit(1);
        }
    };
    let rt = &oxidefs_server::spa_engine::RealTime;
    if let Err(e) = pool.promote(clone, rt) {
        let msg = match e {
            Error::NotSupported => format!("cannot promote '{clone}': not a cloned filesystem"),
            // C `zfs_promote`'s EEXIST aux (libzfs_dataset.c): the clone
            // head already owns a snapshot under the origin's tag — the
            // conflicting name is the tag, the parent is the clone's origin.
            Error::AlreadyExists => {
                let parent = pool
                    .dataset(clone)
                    .map(|d| d.origin_name.clone())
                    .unwrap_or_default();
                let snapname = parent
                    .rsplit_once('@')
                    .map(|(_, t)| t.to_string())
                    .unwrap_or_default();
                format!(
                    "cannot promote '{clone}': conflicting snapshot '{snapname}' from parent '{parent}'"
                )
            }
            Error::DatasetNotFound | Error::NotFound => {
                format!("cannot open '{clone}': dataset does not exist")
            }
            _ => oxidefs_server::engine::error_message("promote", clone, &e),
        };
        eprintln!("{msg}");
        std::process::exit(1);
    }
    // C `zfs promote`: silent on success.
    Ok(())
}
