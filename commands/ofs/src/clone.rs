//! `ofs clone` — clone a snapshot into a new writable dataset.
//!
//! Engine mode (`OFS_ROOT` set) opens the origin first (C order: the `@`
//! delimiter, then its existence), then gates the target (pool → exists →
//! parent).  Wire-parity mode emits a [`CommandDescriptor`].  C `zfs clone`
//! is silent on success.

use anyhow::Result;
use oxidefs_core::dataset::{CloneInfo, SnapshotInfo};
use oxidefs_core::{DatasetId, Error};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_CLONE};

use oxidefs_user::Nvlist;

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, validate_dataset_name,
    CommandDescriptor,
};

/// `ofs clone <snapshot> <clone>`.
pub fn run(snapshot: &str, clone: &str, json: bool, mount: Option<&str>) -> Result<()> {
    validate_dataset_name(clone)?;

    // M3 kernel driver (18_PLAN §4.1): the origin (must carry `@`) is passed
    // under `origin`; the target is `zc_name`. An origin without `@` fails
    // the kernel's `InvalidArgument` (a real error, C-parity rc 1).
    if driver_is_kernel() {
        let mut src = Nvlist::new();
        src.set_string("origin", snapshot);
        return dispatch_via_kernel(IocCmd::Clone, clone, Some(&src), json);
    }

    // Engine path (C `zfs clone` — silent on success): active when
    // `OFS_ROOT` names the engine root.  C opens the origin first (the
    // `@` delimiter, then its existence), then checks the target (pool
    // → exists → parent).
    if engine_mode() {
        let origin = snapshot;
        if !origin.contains('@') {
            eprintln!("cannot open '{origin}': missing '@' delimiter in snapshot name");
            std::process::exit(1);
        }
        let origin_pool = origin.split('/').next().unwrap_or(origin);
        let root = oxidefs_server::engine::default_root();
        let mut pool = match oxidefs_server::engine::AnyPool::open(&root, origin_pool) {
            Ok(p) => p,
            Err(_) => {
                eprintln!("cannot open '{origin}': dataset does not exist");
                std::process::exit(1);
            }
        };
        if pool.dataset(origin).is_none() {
            eprintln!("cannot open '{origin}': dataset does not exist");
            std::process::exit(1);
        }
        let target_pool = clone.split('/').next().unwrap_or(clone);
        if target_pool != origin_pool {
            // MVP: same-pool clones only (C allows cross-pool; a
            // different target pool reads "no such pool").
            eprintln!("cannot create '{clone}': no such pool '{target_pool}'");
            std::process::exit(1);
        }
        if pool.dataset(clone).is_some() {
            eprintln!("cannot create '{clone}': dataset already exists");
            std::process::exit(1);
        }
        if let Some((parent, _)) = clone.rsplit_once('/') {
            if pool.dataset(parent).is_none() {
                eprintln!("cannot create '{clone}': parent does not exist");
                std::process::exit(1);
            }
        }
        if let Err(e) = pool.clone(origin, clone) {
            let msg = match e {
                Error::AlreadyExists => format!("cannot create '{clone}': dataset already exists"),
                Error::DatasetNotFound | Error::NotFound => {
                    format!("cannot create '{clone}': parent does not exist")
                }
                _ => oxidefs_server::engine::error_message("clone", clone, &e),
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
        if json {
            let payload = serde_json::json!({
                "snapshot": snapshot,
                "clone": clone,
            });
            let desc = CommandDescriptor {
                command: IocCmd::Clone.to_string(),
                cmd_num: ZFS_IOC_CLONE,
                payload,
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
        }
        return Ok(());
    }

    // The source must be a valid snapshot name: `pool/...@tag`.
    SnapshotInfo::parse_name(snapshot)
        .map_err(|e| anyhow::anyhow!("invalid snapshot '{snapshot}': {e}"))?;

    let info = CloneInfo {
        name: clone.to_string(),
        dataset_id: DatasetId::NONE,
        origin_snapshot: snapshot.to_string(),
        origin_dataset_id: DatasetId::NONE,
        is_filesystem: true,
    };

    let payload = serde_json::to_value(&info)?;

    let desc = CommandDescriptor {
        command: IocCmd::Clone.to_string(),
        cmd_num: ZFS_IOC_CLONE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Clone, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("{clone} will be cloned from snapshot {snapshot}");
        println!("  command:  {} (0x{:06x})", IocCmd::Clone, ZFS_IOC_CLONE);
    }
    Ok(())
}
