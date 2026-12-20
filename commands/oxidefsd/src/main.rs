//! # oxidefsd — the OxideFS FUSE daemon
//!
//! Mounts a real ZPL dataset (the `oxidefs-zfs` `Zfs` engine) through
//! `/dev/fuse` as a **full** loadable filesystem driver — the `oxidefs-fuse`
//! full-driver dispatch (`lookup` / `getattr` / `setattr` / `open` /
//! `create` / `read` / `write` / `mkdir` / `rmdir` / `unlink` / `rename` /
//! `link` / `readdir` / `statfs` / …), not the legacy flat
//! `SafePool`-per-file shim.
//!
//! ## Launch models
//!
//! * **`fusermount3 -s`** (the standard setuid launch, the privilege-free
//!   path): `fusermount3 -s oxidefsd …` opens `/dev/fuse`, sets
//!   `FUSE_DEVICE_FD` + `FUSEMountpoint` in this process's environment, and
//!   performs the `mount(2)` itself (it is setuid-root). This daemon then
//!   just does the `FUSE_INIT` handshake + the read/dispatch/write loop;
//!   the kernel tears the mount down (EOF on the fd) when the mountpoint is
//!   unmounted.
//! * **Standalone** (no `fusermount3 -s`): the daemon opens `/dev/fuse`
//!   directly (requires `CAP_SYS_ADMIN` / root to be able to open it and
//!   mount). Used for privileged / test launches.
//!
//! In both models the daemon is the single reader of the FUSE fd, so the
//! `!Send` `Zfs` engine can be consumed by value from this one thread.

use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::Parser;

use oxidefs_core::{Error, OxideResult, Txg};
#[cfg(not(target_os = "freebsd"))]
use oxidefs_fuse::{FuseContext, RunOptions};
use oxidefs_fuse::full::session::FuseSession;
use oxidefs_server::engine::{from_hex, zpl_create, zpl_mount, zpl_mount_in_pool_keyed};
use oxidefs_server::spa_engine::SpaPool;
#[cfg(target_os = "freebsd")]
use oxidefs_fuse::full::fuse3;
#[cfg(target_os = "freebsd")]
use std::ffi::CString;
#[cfg(target_os = "freebsd")]
use std::os::raw::{c_char, c_int};

/// Default dataset size for `--create` when `--size` is not given (8 MiB —
/// enough for the ZPL bootstrap + a modest tree; a real mount should pass a
/// larger value).
const DEFAULT_SIZE: u64 = 8 << 20;

#[derive(Parser, Debug)]
#[command(
    name = "oxidefsd",
    about = "Mount a ZPL dataset through /dev/fuse as a full FUSE filesystem driver."
)]
struct Args {
    /// The OxideFS engine root (defaults to `$OXF_ROOT` or `./.oxidefs`).
    #[arg(long, value_name = "PATH")]
    root: Option<PathBuf>,

    /// The ZPL dataset to mount (e.g. `tank/data`).
    #[arg(short = 'n', long = "dataset", value_name = "POOL/FS")]
    dataset: String,

    /// The mountpoint (required in standalone mode; ignored under
    /// `fusermount3 -s`, which supplies it via `FUSEMountpoint`).
    #[arg(long, value_name = "PATH")]
    mountpoint: Option<PathBuf>,

    /// Create the dataset (a fresh vdev of `--size`) if it does not exist.
    #[arg(long)]
    create: bool,

    /// Dataset vdev size in bytes (for `--create`; default 8 MiB).
    #[arg(long, value_name = "BYTES")]
    size: Option<u64>,

    /// The dataset's raw root key (hex, 32 bytes for AES-256) — required
    /// when mounting an **encrypted** in-pool dataset (`<pool>/<ds>`);
    /// ignored for standalone datasets and unencrypted in-pool datasets.
    #[arg(long = "dataset-key", value_name = "HEX")]
    dataset_key: Option<String>,

    /// The FUSE device path (standalone mode; default `/dev/fuse`).
    #[arg(long, value_name = "PATH", default_value = "/dev/fuse")]
    fuse_dev: String,

    /// Treat EPIPE / ECONNABORTED / EOF as a clean disconnect.
    #[arg(long, default_value_t = true)]
    disconnect_ok: bool,

    /// The FUSE fd (a mount-helper such as `oxfuser` set this and already
    /// did the INIT handshake). Defaults to `FUSE_DEVICE_FD` from the
    /// environment, or `None` (open `/dev/fuse` directly).
    #[arg(long, value_name = "FD")]
    fuse_fd: Option<i32>,

    /// When `true`, do **not** perform the `FUSE_INIT` handshake — the
    /// caller (a mount-helper such as `oxfuser`) already did it.
    #[arg(long)]
    skip_init: bool,

    /// Enable debug logging to stderr.
    #[arg(short = 'D', long)]
    debug: bool,

    /// Allow users other than the mounting one to access the mount
    /// (`-o allow_other`). Needed when the daemon runs as root (a mount
    /// requires root) and a regular user should read / write the
    /// filesystem.
    #[arg(long)]
    allow_other: bool,
}

fn default_root() -> PathBuf {
    std::env::var_os("OXF_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".oxidefs"))
}

/// The mountpoint for this launch: the `FUSEMountpoint` environment variable
/// (set by `fusermount3 -s`), else the `--mountpoint` argument.
fn resolve_mountpoint(args: &Args) -> Option<PathBuf> {
    std::env::var_os("FUSEMountpoint")
        .map(PathBuf::from)
        .or_else(|| args.mountpoint.clone())
}

/// Open a **standalone** (vdev-backed) dataset: create it (`--create`) or
/// open the existing vdev. Returns the [`Zfs`] with `None` pool parts (a
/// standalone vdev is write-through, so there is nothing to commit).
fn open_engine_standalone(
    args: &Args,
    root: &PathBuf,
    size: u64,
) -> OxideResult<(oxidefs_server::engine::Zfs, Option<(SpaPool, u64)>)> {
    if args.create {
        return Ok((zpl_create(root, &args.dataset, size, Txg::MINIMUM)?, None));
    }
    match zpl_mount(root, &args.dataset, Txg::MINIMUM) {
        Ok(zfs) => Ok((zfs, None)),
        Err(Error::NotFound) if args.create => Ok((zpl_create(root, &args.dataset, size, Txg::MINIMUM)?, None)),
        Err(e) => Err(e),
    }
}

/// Build the `Zfs` engine for `args.dataset`, returning it alongside the
/// pool + dsobj needed to commit its writes on a clean unmount (`Some` for
/// an in-pool dataset, `None` for a standalone one — its vdev is already
/// durable).
///
/// A `<pool>/<ds>` name (containing `/`) is an in-pool (C-layout) dataset:
/// the in-pool surface is tried first, and on a miss (pool / dataset not
/// found) it falls back to the standalone vdev surface — the same in-pool-
/// first ordering `ofs fs` uses. A slashless name is standalone-only.
fn open_engine(
    args: &Args,
    root: &PathBuf,
) -> OxideResult<(oxidefs_server::engine::Zfs, Option<(SpaPool, u64)>)> {
    let size = args.size.unwrap_or(DEFAULT_SIZE);

    // The raw root key (hex), when supplied — only the in-pool (encrypted)
    // path consumes it; a standalone dataset ignores it.
    let root_key: Option<Vec<u8>> = match &args.dataset_key {
        Some(hex) => {
            let hex = hex.trim().to_string();
            if hex.is_empty() {
                None
            } else {
                Some(from_hex(&hex).map_err(|_| Error::InvalidArgument)?)
            }
        }
        None => None,
    };

    if args.dataset.contains('/') {
        // In-pool (C-layout) surface first.
        match zpl_mount_in_pool_keyed(root, &args.dataset, Txg::MINIMUM, root_key.as_deref()) {
            Ok(mount) => Ok(mount.into_parts()),
            // A miss falls through to the standalone vdev surface only when
            // the pool / dataset is not there — a bad key or a corrupt
            // data-objset is surfaced as-is (the real error), not masked by
            // a standalone `NotFound`.
            Err(Error::PoolNotFound) | Err(Error::DatasetNotFound) => {
                open_engine_standalone(args, root, size)
            }
            Err(e) => Err(e),
        }
    } else {
        open_engine_standalone(args, root, size)
    }
}

/// On a clean unmount, commit the dataset's writes back into the pool
/// (adopt the superblock into the pool + sync) so they are C-visible. A
/// standalone (vdev-backed) dataset is already durable (write-through), so
/// its superblock is simply dropped. Shared by both the Linux `/dev/fuse`
/// and the FreeBSD libfuse3 paths.
fn commit_session(
    session: FuseSession,
    pool_parts: Option<(SpaPool, u64)>,
) -> anyhow::Result<()> {
    let (sb, registry) = session.zfs.close();
    if let Some((mut pool, dsobj)) = pool_parts {
        let dsl = pool.spa.dsl_mut();
        dsl.adopt_dataset_objset_sb(dsobj, sb);
        // Remember the dataset's objset registry (its objects' dnode
        // offsets) on the dataset record — the space-side close of the data
        // plane (`DslPool::free_dataset_objset_objects`, run when the
        // dataset is later destroyed) reads it to free the dataset's objects
        // and return their blocks to the pool's space allocator. A `None`
        // registry (a C-created dataset the data plane never opened) leaves
        // the field `None` (a no-op free).
        if let Some(reg) = registry {
            if !reg.is_empty() {
                if let Some(ds) = dsl.dataset_mut(dsobj) {
                    ds.objset_registry = Some(reg);
                }
            }
        }
        pool.sync()?;
        log::info!(
            "oxidefsd: in-pool dataset (dsobj {dsobj}) committed (adopt + sync)"
        );
    }
    log::info!("oxidefsd: clean disconnect (unmount); exiting 0");
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.debug {
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Debug)
            .init();
    } else {
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .init();
    }

    let root = args.root.clone().unwrap_or_else(default_root);

    // ── Build the engine + session ──────────────────────────────────
    // `open_engine` hands out the `Zfs` (moved into the session) plus, for an
    // in-pool dataset, the pool + dsobj the daemon keeps so it can commit the
    // dataset's writes back into the pool on a clean unmount (adopt superblock
    // + pool sync, making them C-visible). A standalone mount has no pool part.
    let (zfs, pool_parts) = match open_engine(&args, &root) {
        Ok(parts) => parts,
        Err(e) => bail!("failed to open dataset '{}': {e}", args.dataset),
    };
    let session = FuseSession::new(zfs);

    log::info!(
        "oxidefsd: dataset='{}' root='{}' mountpoint={:?} create={} size={} in_pool={}",
        args.dataset,
        root.display(),
        resolve_mountpoint(&args).map(|p| p.display().to_string()),
        args.create,
        args.size.unwrap_or(DEFAULT_SIZE),
        pool_parts.is_some(),
    );

    // ── Run the FUSE loop (the platform front-end) ───────────────────
    #[cfg(target_os = "freebsd")]
    {
        // FreeBSD: the kernel's FUSE driver is `fusefs` (the socket-IPC
        // protocol), driven through **libfuse3** (the `fuse_operations`
        // high-level table + `fuse_main`) — there is no `/dev/fuse` char
        // device on FreeBSD. `fuse_main` needs the mountpoint as `argv[1]`,
        // so it is required here.
        let mountpoint = resolve_mountpoint(&args).ok_or_else(|| {
            anyhow::anyhow!(
                "a mountpoint is required: pass --mountpoint PATH (libfuse3 mounts it)"
            )
        })?;
        // `fuse_main` takes `argv[0]` = program name, `argv[1]` = mountpoint,
        // and parses the rest as FUSE options.
        let prog = std::env::args_os()
            .next()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_else(|| "oxidefsd".to_string());
        let prog_c = CString::new(prog).unwrap_or_else(|_| CString::new("oxidefsd").unwrap());
        let mp_c = CString::new(mountpoint.to_string_lossy().into_owned())
            .unwrap_or_else(|_| CString::new("/tmp").unwrap());
        // libfuse3's `fuse_main` reads `argv[1]` as the mountpoint (after
        // `argv[0]`, the program name), then parses any `-o <opts>` that
        // follow. The trailing null terminates.
        //
        let mut argv_cstrings: Vec<CString> = vec![prog_c, mp_c];
        if args.allow_other {
            // `-o allow_other` (the FreeBSD `fusefs` mount option — verified:
            // adding `allow_root` *breaks* non-root access with EACCES, while
            // plain `allow_other` works). The daemon runs as root (a mount
            // needs root); `allow_other` is what lets a regular user read /
            // write the mount. (On Linux the user passes this themselves via
            // `fusermount3 -s -o allow_other`, so this flag is a no-op there.)
            argv_cstrings.push(CString::new("-o").unwrap());
            argv_cstrings.push(CString::new("allow_other").unwrap());
        }
        let mut argv: Vec<*mut c_char> =
            argv_cstrings.iter().map(|s| s.as_ptr() as *mut c_char).collect();
        argv.push(std::ptr::null_mut());
        let argc = (argv.len() - 1) as c_int;

        log::info!(
            "oxidefsd: FreeBSD libfuse3 front-end; mounting {} (fusefs)",
            mountpoint.display()
        );
        let (rc, session) = fuse3::run(session, argc, argv.as_mut_ptr());
        if rc != 0 {
            bail!(
                "fuse_main exited with errno {rc} (mountpoint {})",
                mountpoint.display()
            );
        }
        commit_session(session, pool_parts)?;
    }

    #[cfg(not(target_os = "freebsd"))]
    {
        // Linux: the `/dev/fuse` char-device + hand-rolled wire-format loop.
        let ctx = FuseContext::default();
        let opts = RunOptions {
            fuse_dev: staticize(&args.fuse_dev),
            treat_disconnect_as_ok: args.disconnect_ok,
            fuse_fd: args.fuse_fd,
            skip_init: args.skip_init,
        };
        let result = oxidefs_fuse::run_full(ctx, session, opts);
        match result {
            Ok(session) => commit_session(session, pool_parts)?,
            Err(e) => {
                // A clean unmount surfaces as EOF (handled above); a real
                // error is reported and the (standalone) mount, if any, is
                // best-effort torn down. The session (and `Zfs`) is dropped
                // with the error — no commit.
                if let Some(mp) = resolve_mountpoint(&args) {
                    let _ = best_effort_umount(&mp);
                }
                bail!("FUSE loop terminated with an error: {e}")
            }
        }
    }

    Ok(())
}

// The two helpers below are only used by the Linux `/dev/fuse` path
// (gated out on FreeBSD), so they are `#[cfg]`'d to match.
#[cfg(not(target_os = "freebsd"))]
/// `fusermount3` needs a `&'static str` for the device path; the daemon's
/// `args.fuse_dev` is owned. In the default (`/dev/fuse`) case this is the
/// exact static; otherwise the string is leaked for the process lifetime
/// (a one-shot daemon — acceptable).
fn staticize(s: &str) -> &'static str {
    if s == "/dev/fuse" {
        "/dev/fuse"
    } else {
        Box::leak(s.to_string().into_boxed_str())
    }
}

#[cfg(not(target_os = "freebsd"))]
/// Best-effort unmount via `fusermount3 -u` (used only on the error path;
/// the normal disconnect is signalled by the kernel tearing the mount down).
fn best_effort_umount(mountpoint: &std::path::Path) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("fusermount3")
        .arg("-u")
        .arg(mountpoint)
        .status()
}
