//! `opool import` / `opool tryimport` (C `zpool import`).

use std::path::PathBuf;

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_IMPORT};

use crate::common::{dispatch_via_fuse, engine_mode, CommandDescriptor};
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
