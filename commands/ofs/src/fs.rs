//! `ofs fs <op>` — the ZPL file-system I/O surface (the D04 data plane) over
//! a ZPL dataset vdev under the engine root.  One sub-command per VFS op:
//! `format` / `create` / `mkdir` / `write` / `read` / `rm` / `rmdir` /
//! `mv` / `ls` / `stat` (engine mode only).

use anyhow::{bail, Result};
use oxidefs_core::{Error, OxideResult, Txg};
use std::ops::DerefMut;

use crate::common::{
    driver_is_kernel, engine_mode, kernel_unsupported, parse_volume_size, validate_dataset_name,
};
use crate::FsOp;

/// Split a dataset-root-relative `path` into (parent, leaf): the parent is
/// root-relative (possibly empty, meaning the dataset root) and the leaf is
/// the final component.
pub fn split_path(path: &str) -> (&str, &str) {
    let p = path.trim_start_matches('/').trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, leaf)) => (parent, leaf),
        None => ("", p),
    }
}

/// The POSIX-style error detail for a ZPL I/O failure (the wording the C
/// tooling expects after `cannot <op> '<path>':`).
pub fn fs_error_detail(e: &Error) -> String {
    match e {
        Error::NotFound | Error::DatasetNotFound => "no such file or directory".to_string(),
        Error::AlreadyExists => "file exists".to_string(),
        Error::NotEmpty => "directory not empty".to_string(),
        Error::NotADirectory => "not a directory".to_string(),
        Error::IsADirectory => "is a directory".to_string(),
        Error::NotPermitted => "operation not permitted".to_string(),
        Error::NotSupported => "operation not supported".to_string(),
        Error::NoSpaceLeft => "no space left on device".to_string(),
        Error::QuotaExceeded => "disk quota exceeded".to_string(),
        other => other.to_string(),
    }
}

/// Open a ZPL dataset by name under the engine root (C `zfs_mount`),
/// failing with the OpenZFS wording (rc 1) when it is missing.
///
/// K9 G3.3 follow-up: a `<pool>/<ds>` name tries the **in-pool** (C layout,
/// A→B) surface first, then falls back to the **standalone** vdev surface
/// (the B→A `zfsfs` layout, `<root>/fs/<name>.vdev`). A slashless name
/// tries the standalone surface first, then the in-pool surface — under C
/// naming a registered pool's **root** dataset is named exactly after the
/// pool (pool `ctest2`'s root fs is `ctest2`), so a slashless name is also
/// the pool-root address (the O6 bar reads the C golden's root fs this way).
fn fs_mount(dataset: &str) -> oxidefs_server::engine::ZplMount {
    let root = oxidefs_server::engine::default_root();
    let txg = Txg::MINIMUM;
    let in_pool = dataset.contains('/');
    let mount = if in_pool {
        oxidefs_server::engine::zpl_mount_in_pool_keyed(
            &root,
            dataset,
            txg,
            env_root_key().as_deref(),
        )
        .or_else(|e_inpool| {
            oxidefs_server::engine::zpl_mount(&root, dataset, txg)
                .map(oxidefs_server::engine::ZplMount::Standalone)
                .map_err(|e_standalone| (e_inpool, e_standalone))
        })
    } else {
        oxidefs_server::engine::zpl_mount(&root, dataset, txg)
            .map(oxidefs_server::engine::ZplMount::Standalone)
            .or_else(|e_standalone| {
                oxidefs_server::engine::zpl_mount_in_pool_keyed(
                    &root,
                    dataset,
                    txg,
                    env_root_key().as_deref(),
                )
                .map_err(|e_inpool| (e_inpool, e_standalone))
            })
    };
    match mount {
        Ok(m) => m,
        // A `<pool>/<ds>` name is an in-pool (A→B) surface first: the real
        // error is the in-pool attempt's (e.g. `Error::Corrupt`), not the
        // standalone fallback's `NotFound` ("dataset does not exist") —
        // which would mask it. Surface the in-pool error when both fail.
        // A slashless name tried standalone first: surface the standalone
        // error (the C "dataset does not exist" wording for a name that is
        // neither a vdev nor a pool root).
        Err((e_inpool, e_standalone)) => {
            let e = if in_pool { &e_inpool } else { &e_standalone };
            // The key-delivery failures (the dataset is encrypted): the
            // generic line would not say what to do — point at the key.
            let msg = match e {
                Error::InvalidArgument => format!(
                    "cannot open '{dataset}': dataset is encrypted (set OFS_DATASET_KEY to the hex root key)"
                ),
                Error::Corrupt if std::env::var_os("OFS_DATASET_KEY").is_some() => {
                    format!(
                        "cannot open '{dataset}': bad key (check OFS_DATASET_KEY) or corrupt dataset"
                    )
                }
                other => oxidefs_server::engine::error_message("open", dataset, other),
            };
            eprintln!("{msg}");
            std::process::exit(1);
        }
    }
}

/// The dataset's raw root key from the environment (`OFS_DATASET_KEY`,
/// hex-encoded), when supplied (encrypted datasets — the MVP's key
/// delivery, C `zfs create -o encryption=...`). Shared by the `fs` I/O
/// surface and the `send` / `send -t` verbs (the encrypted source's own
/// reads decrypt against this registration).
pub fn env_root_key() -> Option<Vec<u8>> {
    let hex = std::env::var("OFS_DATASET_KEY").ok()?.trim().to_string();
    if hex.is_empty() {
        return None;
    }
    oxidefs_server::engine::from_hex(&hex).ok()
}

/// Open the dataset and run `f` over it, mapping an engine error to the
/// `cannot <op> '<path>': <detail>` line (rc 1) — silent on success. The
/// mount is committed after the op so an in-pool (C) mount's writes are
/// C-visible (adopt + sync); a standalone mount is a no-op drop.
fn fs_run(
    op: &str,
    dataset: &str,
    path: &str,
    f: impl FnOnce(&mut oxidefs_server::engine::Zfs) -> OxideResult<()>,
) {
    let mut mount = fs_mount(dataset);
    let res = f(mount.deref_mut());
    match res {
        Ok(()) => {
            if let Err(e) = mount.commit() {
                eprintln!("cannot {op} '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("cannot {op} '{path}': {}", fs_error_detail(&e));
            std::process::exit(1);
        }
    }
}

/// `ofs fs <op>` (engine mode).  The D04 data plane over a ZPL dataset vdev:
/// one sub-command per VFS op.
pub fn run(op: &FsOp) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1) — G-5 (2026-12-30): the ZPL data
    // plane on the kernel leg. One `ZFS_IOC_FS_OP` ioctl carries the whole
    // `ofs fs <op>` surface (create / mkdir / write / read / rm / rmdir /
    // mv / chmod / utime / ls / stat), keyed by the input nvlist's `op`
    // field. The dispatch arm (`handle_fs_op` in
    // `oxidefs-kmod-adapter/dispatch.rs`) resolves the dataset, opens its
    // `Zfs` (the `DslPool::zpl_mount_c` chain), runs the op on the engine
    // kworker (15.12), and commits via `adopt_dataset_objset_sb` +
    // `spa.sync` (the `Spa::sync` seam — 15.18 §2.1-B).
    if driver_is_kernel() {
        return fs_kernel_dispatch(op);
    }
    if !engine_mode() {
        eprintln!("ofs: fs I/O is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    let txg = Txg::MINIMUM;
    let now = oxidefs_server::engine::FIXED_NOW;
    match op {
        FsOp::Format { dataset, size } => {
            validate_dataset_name(dataset)?;
            let size = parse_volume_size(size)?;
            let root = oxidefs_server::engine::default_root();
            if let Err(e) = oxidefs_server::engine::zpl_create(&root, dataset, size, txg) {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("create", dataset, &e)
                );
                std::process::exit(1);
            }
            // C `zfs create`: silent on success.
            Ok(())
        }
        FsOp::Create { dataset, path } => {
            fs_run("create", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_server::engine::resolve_path(zfs, parent, txg)?;
                zfs.create(parent_zoid, leaf.as_bytes(), txg, now, 0, 0, 0o644)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Mkdir { dataset, path } => {
            fs_run("mkdir", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_server::engine::resolve_path(zfs, parent, txg)?;
                zfs.mkdir(parent_zoid, leaf.as_bytes(), txg, now, 0, 0, 0o755)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Write {
            dataset,
            path,
            data,
            file,
            offset,
        } => {
            let payload: Vec<u8> = match (data, file) {
                (Some(d), None) => d.as_bytes().to_vec(),
                (None, Some(f)) => {
                    std::fs::read(f).map_err(|e| anyhow::anyhow!("cannot read '{f}': {e}"))?
                }
                _ => bail!("write requires exactly one of --data or --file"),
            };
            fs_run("write", dataset, path, |zfs| {
                let zoid = oxidefs_server::engine::resolve_path(zfs, path, txg)?;
                zfs.write(zoid, *offset, &payload, txg, now)?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Read {
            dataset,
            path,
            offset,
            len,
        } => {
            let zfs = fs_mount(dataset);
            let data = (|| -> OxideResult<Vec<u8>> {
                let zoid = oxidefs_server::engine::resolve_path(&zfs, path, txg)?;
                let size = zfs.getattr(zoid, txg)?.st_size;
                let len = len.unwrap_or_else(|| size.saturating_sub(*offset));
                zfs.read(zoid, *offset, len, txg)
            })()
            .unwrap_or_else(|e| {
                eprintln!("cannot read '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            use std::io::Write as _;
            std::io::stdout()
                .lock()
                .write_all(&data)
                .map_err(|e| anyhow::anyhow!("cannot write stdout: {e}"))?;
            Ok(())
        }
        FsOp::Rm { dataset, path } => {
            fs_run("remove", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_server::engine::resolve_path(zfs, parent, txg)?;
                zfs.unlink(parent_zoid, leaf.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Rmdir { dataset, path } => {
            fs_run("rmdir", dataset, path, |zfs| {
                let (parent, leaf) = split_path(path);
                let parent_zoid = oxidefs_server::engine::resolve_path(zfs, parent, txg)?;
                zfs.rmdir(parent_zoid, leaf.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Mv { dataset, src, dst } => {
            fs_run("rename", dataset, src, |zfs| {
                let (sp, sl) = split_path(src);
                let (dp, dl) = split_path(dst);
                let src_zoid = oxidefs_server::engine::resolve_path(zfs, sp, txg)?;
                let dst_zoid = oxidefs_server::engine::resolve_path(zfs, dp, txg)?;
                zfs.rename(src_zoid, sl.as_bytes(), dst_zoid, dl.as_bytes(), txg)
            });
            Ok(())
        }
        FsOp::Chmod {
            dataset,
            path,
            mode,
        } => {
            // C `chmod`: octal permission bits (type bits preserved by the
            // engine); the change time becomes `now`.
            let perms = u64::from_str_radix(mode, 8)
                .map_err(|_| anyhow::anyhow!("invalid mode '{mode}': use octal (e.g. 640)"))?;
            if perms > 0o7777 {
                bail!("invalid mode '{mode}': permission bits exceed 0o7777");
            }
            fs_run("chmod", dataset, path, |zfs| {
                let zoid = oxidefs_server::engine::resolve_path(zfs, path, txg)?;
                zfs.setattr(
                    zoid,
                    oxidefs_server::engine::ZFS_SET_MODE,
                    perms,
                    0,
                    0,
                    0,
                    0,
                    0,
                    txg,
                    now,
                )?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Utime {
            dataset,
            path,
            time,
        } => {
            // C `touch -d`: atime + mtime → the given epoch seconds; the
            // change time becomes `now`.
            let when = time.parse::<u64>().map_err(|_| {
                anyhow::anyhow!("invalid time '{time}': use epoch seconds (e.g. 1577836800)")
            })?;
            fs_run("utime", dataset, path, |zfs| {
                let zoid = oxidefs_server::engine::resolve_path(zfs, path, txg)?;
                zfs.setattr(
                    zoid,
                    oxidefs_server::engine::ZFS_SET_ATIME | oxidefs_server::engine::ZFS_SET_MTIME,
                    0,
                    0,
                    0,
                    0,
                    when,
                    when,
                    txg,
                    now,
                )?;
                Ok(())
            });
            Ok(())
        }
        FsOp::Ls { dataset, path } => {
            let zfs = fs_mount(dataset);
            let zoid = oxidefs_server::engine::resolve_path(&zfs, path, txg).unwrap_or_else(|e| {
                eprintln!("cannot ls '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            let mut entries = zfs.readdir(zoid, txg).unwrap_or_else(|e| {
                eprintln!("cannot ls '{path}': {}", fs_error_detail(&e));
                std::process::exit(1);
            });
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, _) in entries {
                println!("{name}");
            }
            Ok(())
        }
        FsOp::Stat { dataset, path } => {
            let zfs = fs_mount(dataset);
            let st = oxidefs_server::engine::resolve_path(&zfs, path, txg)
                .and_then(|zoid| zfs.getattr(zoid, txg))
                .unwrap_or_else(|e| {
                    eprintln!("cannot stat '{path}': {}", fs_error_detail(&e));
                    std::process::exit(1);
                });
            const S_IFMT: u64 = 0o170000;
            const S_IFDIR: u64 = 0o040000;
            const S_IFREG: u64 = 0o100000;
            let kind = match st.st_mode & S_IFMT {
                S_IFDIR => "directory",
                S_IFREG => "regular file",
                _ => "other",
            };
            println!("path: {path}");
            println!("size: {}", st.st_size);
            println!("mode: {:04o} ({kind})", st.st_mode & 0o7777);
            println!("uid: {}", st.st_uid);
            println!("gid: {}", st.st_gid);
            println!("atime: {}", st.st_atime);
            println!("mtime: {}", st.st_mtime);
            println!("ctime: {}", st.st_ctime);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_path_splits_parent_and_leaf() {
        assert_eq!(split_path("/a/b/c"), ("a/b", "c"));
        assert_eq!(split_path("top"), ("", "top"));
        assert_eq!(split_path("/top"), ("", "top"));
        assert_eq!(split_path("a/b/"), ("a", "b"));
    }

    #[test]
    fn fs_error_detail_maps_to_posix_wording() {
        assert_eq!(
            fs_error_detail(&Error::NotFound),
            "no such file or directory"
        );
        assert_eq!(fs_error_detail(&Error::NotEmpty), "directory not empty");
        assert_eq!(fs_error_detail(&Error::AlreadyExists), "file exists");
    }
}

// ─────────────────────────────────────────────────────────────
// G-5 (2026-12-30): the kernel-leg ZPL data plane dispatch
// ─────────────────────────────────────────────────────────────

/// The kernel-leg `ofs fs <op>` dispatch (the G-5 seam's CLI side).
///
/// Builds the input nvlist (the `op` field + the op-specific args),
/// dispatches over `ZFS_IOC_FS_OP`, and reads the reply nvlist for the
/// read-only ops (`read` → the `data` pair; `ls` → the `entries` string
/// array; `stat` → the `st_*` fields). The dataset name is passed as the
/// ioctl's `name` argument (the `IocCmd::FsOp` arm's `zc_name`).
fn fs_kernel_dispatch(op: &FsOp) -> Result<()> {
    use oxidefs_ioctl::IocCmd;
    use oxidefs_user::Nvlist;

    let mut src = Nvlist::new();
    let dataset: String;
    let out_kind = match op {
        FsOp::Create { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "create");
            src.set_string("path", path);
            Out::None
        }
        FsOp::Mkdir { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "mkdir");
            src.set_string("path", path);
            Out::None
        }
        FsOp::Rm    { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "rm");
            src.set_string("path", path);
            Out::None
        }
        FsOp::Rmdir { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "rmdir");
            src.set_string("path", path);
            Out::None
        }
        FsOp::Ls    { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "ls");
            src.set_string("path", path);
            Out::Entries
        }
        FsOp::Stat  { dataset: ds, path } => {
            dataset = ds.clone();
            src.set_string("op", "stat");
            src.set_string("path", path);
            Out::Stat
        }
        FsOp::Chmod { dataset: ds, path, mode } => {
            dataset = ds.clone();
            let m = u64::from_str_radix(mode, 8)
                .map_err(|_| anyhow::anyhow!("invalid mode '{mode}': use octal (e.g. 640)"))?;
            if m > 0o7777 { bail!("invalid mode '{mode}': permission bits exceed 0o7777"); }
            src.set_string("op", "chmod");
            src.set_string("path", path);
            src.set_u64("mode", m);
            Out::None
        }
        FsOp::Utime { dataset: ds, path, time } => {
            dataset = ds.clone();
            let t = time.parse::<u64>()
                .map_err(|_| anyhow::anyhow!("invalid time '{time}': use epoch seconds"))?;
            src.set_string("op", "utime");
            src.set_string("path", path);
            src.set_u64("time", t);
            Out::None
        }
        FsOp::Write { dataset: ds, path, data, file, offset } => {
            dataset = ds.clone();
            let payload: Vec<u8> = match (data, file) {
                (Some(d), None) => d.as_bytes().to_vec(),
                (None, Some(f)) => std::fs::read(f).map_err(|e| anyhow::anyhow!("cannot read '{f}': {e}"))?,
                _ => bail!("write requires exactly one of --data or --file"),
            };
            src.set_string("op", "write");
            src.set_string("path", path);
            src.set_u64("offset", *offset);
            src.set_data("data", &payload);
            Out::None
        }
        FsOp::Read { dataset: ds, path, offset, len } => {
            dataset = ds.clone();
            src.set_string("op", "read");
            src.set_string("path", path);
            if *offset != 0 { src.set_u64("offset", *offset); }
            if let Some(l) = len { src.set_u64("len", *l); }
            Out::Data
        }
        FsOp::Mv    { dataset: ds, src: s, dst } => {
            dataset = ds.clone();
            src.set_string("op", "mv");
            src.set_string("path", s);
            src.set_string("dst", dst);
            Out::None
        }
        FsOp::Format { dataset: ds, .. } => {
            // `fs format` on the kernel leg (G-5, 2026-12-30): a C-layout
            // dataset's ZPL is formatted **at create** — `ofs create`
            // (`ZFS_IOC_CREATE` → `create_dataset`) already ran
            // `Zfs::init` (the superblock + root znode + root ZAP) when
            // the dataset's data objset was allocated. There is nothing
            // to format here: verify the dataset exists + its ZPL opens
            // (the `fs stat` op over the dataset root — a read-only
            // no-op that proves the mount chain works end to end) and
            // return rc 0 (C `zfs create` is silent on success).
            dataset = ds.clone();
            src.set_string("op", "format");
            Out::None
        }
    };

    let dst = crate::common::dispatch_via_kernel_reply(IocCmd::FsOp, &dataset, Some(&src));

    // DEBUG (G-5 bring-up): the dispatch surfaces engine errors in the
    // reply nvlist's `error` field — print it (remove once green).
    if let Some(n) = &dst {
        if let Some(err) = n.get_string("error") {
            eprintln!("ofs: fs op on '{dataset}' failed in kernel: {err}");
            std::process::exit(1);
        }
    }

    match out_kind {
        Out::None => Ok(()),
        Out::Data => {
            let data = dst.as_ref().and_then(|n| n.get_data("data")).unwrap_or_default().to_vec();
            use std::io::Write as _;
            std::io::stdout().lock().write_all(&data)
                .map_err(|e| anyhow::anyhow!("cannot write stdout: {e}"))?;
            Ok(())
        }
        Out::Entries => {
            let entries = dst.as_ref().and_then(|n| n.get_string_array("entries")).map(|a| a.to_vec()).unwrap_or_default();
            for e in entries { println!("{e}"); }
            Ok(())
        }
        Out::Stat => {
            let n = dst.ok_or_else(|| anyhow::anyhow!("stat: empty reply"))?;
            let st_ino   = n.get_u64("st_ino").unwrap_or(0);
            let st_mode  = n.get_u64("st_mode").unwrap_or(0);
            let st_size  = n.get_u64("st_size").unwrap_or(0);
            let st_uid   = n.get_u64("st_uid").unwrap_or(0);
            let st_gid   = n.get_u64("st_gid").unwrap_or(0);
            let st_atime = n.get_u64("st_atime").unwrap_or(0);
            let st_mtime = n.get_u64("st_mtime").unwrap_or(0);
            let st_ctime = n.get_u64("st_ctime").unwrap_or(0);
            const S_IFMT: u64 = 0o170000;
            const S_IFDIR: u64 = 0o040000;
            const S_IFREG: u64 = 0o100000;
            let kind = match st_mode & S_IFMT {
                S_IFDIR => "directory",
                S_IFREG => "regular file",
                _ => "other",
            };
            let path = src.get_string("path").unwrap_or("/").to_string();
            println!("path: {path}");
            println!("size: {st_size}");
            println!("mode: {:04o} ({kind})", st_mode & 0o7777);
            println!("uid: {st_uid}");
            println!("gid: {st_gid}");
            println!("atime: {st_atime}");
            println!("mtime: {st_mtime}");
            println!("ctime: {st_ctime}");
            let _ = st_ino;
            Ok(())
        }
    }
}

/// The reply kind (what to read back from the dispatch's reply nvlist).
enum Out {
    None,
    Data,
    Entries,
    Stat,
}
