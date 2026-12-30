//! `opool import` / `opool tryimport` (C `zpool import`).

use std::path::PathBuf;

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_IMPORT};
use oxidefs_user::Nvlist;

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, dispatch_via_kernel_reply, driver_is_kernel,
    engine_mode, CommandDescriptor,
};
use crate::export::render_importable;

pub(crate) fn cmd_import(
    name: Option<&str>,
    dir: Option<&str>,
    readonly: bool,
    force: bool,
    hostid: u32,
    altroot: Option<&str>,
    exclude: &[String],
    load_keys: bool,
    props: &[String],
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(n) = name {
        PoolConfig::validate_name(n)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{n}': {e}"))?;
    }

    // M3 kernel driver (18_PLAN §4.1): route through `/dev/oxidefs`. The
    // kernel backend opens each leg of the pool — the `-d` directory is
    // scanned and **every** candidate is passed as `path0..pathN-1` (G-6:
    // a C-built 2-leg mirror / raidz / draid imports cleanly; the engine
    // matches each leaf to its label by path).
    if driver_is_kernel() {
        let n = name.ok_or_else(|| {
            anyhow::anyhow!("opool import: a pool name is required (kernel driver)")
        })?;
        let dir = dir
            .ok_or_else(|| anyhow::anyhow!("opool import: -d <dir> is required (kernel driver)"))?;
        let devices = list_pool_devices(dir)?;
        if devices.is_empty() {
            bail!("opool import: no devices found in '{dir}'");
        }
        let mut src = oxidefs_user::Nvlist::new();
        for (i, path) in devices.iter().enumerate() {
            src.set_string(format!("path{i}").as_str(), path.to_string_lossy().as_ref());
            if let Some(len) = std::fs::metadata(path).ok().map(|m| m.len()) {
                src.set_u64("size", len);
            }
        }
        src.set_u64("legcount", devices.len() as u64);
        src.set_bool("force", force);
        return dispatch_via_kernel(IocCmd::PoolImport, n, Some(&src), json);
    }

    let desc = CommandDescriptor {
        command: IocCmd::PoolImport.to_string(),
        cmd_num: ZFS_IOC_POOL_IMPORT,
        payload: serde_json::json!({
            "name": name,
            "dir": dir,
            "readonly": readonly,
            "force": force,
            "hostid": hostid,
            "altroot": altroot,
            "exclude": exclude,
            "load_keys": load_keys,
            "props": props,
        }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolImport, &desc, json);
    }

    // Engine path (C `zpool import [name] -d dir` — silent on success):
    // probe the device directory for importable pools, select by name (or
    // the unique candidate — a rename import), and register the result
    // under its final name.
    if engine_mode() {
        let dir = dir.ok_or_else(|| anyhow::anyhow!("opool import: -d <dir> is required"))?;
        let devices = list_pool_devices(dir)?;
        if devices.is_empty() {
            bail!("opool import: no devices found in '{dir}'");
        }
        let root = oxidefs_server::engine::default_root();
        // C `zpool import -R <root>`: the altroot (if given) is recorded
        // with the imported pool (mountpoints expand under it; see
        // `SpaPool::import`).
        match oxidefs_server::spa_engine::SpaPool::import(&root, name, &devices, force, altroot) {
            Ok(_pool) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                return Ok(());
            }
            Err(e) => {
                let subject = name.map_or(String::new(), |n| format!("'{n}'"));
                let msg = match &e {
                    // C `zpool import` (list mode, no pool found):
                    // "no pools available to import".
                    Error::PoolNotFound if name.is_none() => {
                        "no pools available to import".to_string()
                    }
                    Error::PoolNotFound => {
                        format!("cannot import {subject}: no such pool available")
                    }
                    Error::AlreadyExists => {
                        format!("cannot import {subject}: a pool with that name already exists")
                    }
                    Error::TemporarilyUnavailable => {
                        format!("cannot import {subject}: pool is active, use -F")
                    }
                    Error::InvalidArgument => format!("cannot import {subject}: {e}"),
                    other => format!("cannot import {subject}: {other}"),
                };
                eprintln!("{msg}");
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        match name {
            Some(n) => println!(
                "import pool '{}'{}{}",
                n,
                if readonly { " (readonly)" } else { "" },
                if force { " (force)" } else { "" }
            ),
            None => println!(
                "import first importable pool{}",
                if readonly { " (readonly)" } else { "" }
            ),
        }
        if let Some(d) = dir {
            println!("  alt_root: {d}");
        }
        println!("  hostid:   {hostid}");
        println!(
            "  command:  {} (0x{:06x})",
            IocCmd::PoolImport,
            ZFS_IOC_POOL_IMPORT
        );
    }
    Ok(())
}

/// `zpool import` list mode / K3 `spa_tryimport` handler: a read-only
/// probe of the device directory — the candidates live in the labels,
/// deduped by pool guid and sorted by name. Nothing is opened, written,
/// or registered. C parity: an empty device directory is *not* an error —
/// `no pools available to import` (stderr, rc=0).
pub(crate) fn cmd_tryimport(
    name: Option<&str>,
    dir: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if mount.is_some() {
        bail!("opool tryimport: --mount is not supported (read-only probe)");
    }
    let dir = dir.ok_or_else(|| anyhow::anyhow!("opool tryimport: -d <dir> is required"))?;

    // M3 kernel driver: the kernel probes one explicitly-named vdev (a probe
    // has no pool name to derive a path from) and replies `{pools: [...]}`;
    // render it in the same C list shape as the engine path.
    if driver_is_kernel() {
        let devices = list_pool_devices(dir)?;
        if devices.is_empty() {
            bail!("opool tryimport: no devices found in '{dir}'");
        }
        let path = &devices[0];
        let mut src = oxidefs_user::Nvlist::new();
        src.set_string("path", path.to_string_lossy().as_ref());
        if let Some(len) = std::fs::metadata(path).ok().map(|m| m.len()) {
            src.set_u64("size", len);
        }
        // The probe takes no pool name (the handler ignores it).
        let Some(dst) = dispatch_via_kernel_reply(IocCmd::PoolTryImport, "", Some(&src)) else {
            bail!("opool tryimport: the kernel reply carried no pool list");
        };
        let pools: Vec<Nvlist> = dst
            .get_nvlist_array("pools")
            .map(|a| a.to_vec())
            .unwrap_or_default();
        let filtered: Vec<_> = match name {
            Some(n) => pools
                .into_iter()
                .filter(|c| c.get_string("name") == Some(n))
                .collect(),
            None => pools,
        };
        return render_importable(&filtered, json);
    }

    let devices = list_pool_devices(dir)?;
    let candidates = if devices.is_empty() {
        Vec::new()
    } else {
        oxidefs_server::spa_engine::SpaPool::tryimport(&devices)
            .map_err(|e| anyhow::anyhow!("cannot probe '{dir}': {e}"))?
    };
    let filtered: Vec<_> = match name {
        Some(n) => candidates
            .into_iter()
            .filter(|c| c.get_string("name") == Some(n))
            .collect(),
        None => candidates,
    };
    render_importable(&filtered, json)
}

/// Enumerate the pool device candidates in `dir` (the C
/// `zpool import -d` directory scan): regular files only, sorted for
/// deterministic candidate ordering.
pub(crate) fn list_pool_devices(dir: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let rd = std::fs::read_dir(dir).map_err(|e| anyhow::anyhow!("cannot read '{dir}': {e}"))?;
    for entry in rd {
        let entry = entry.map_err(|e| anyhow::anyhow!("cannot read '{dir}': {e}"))?;
        if entry.file_type()?.is_file() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}
