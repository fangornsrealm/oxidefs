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
use oxidefs_fuse::{FuseContext, RunOptions};
use oxidefs_fuse::full::session::FuseSession;
use oxidefs_server::engine::{zpl_create, zpl_mount};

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

    /// The FUSE device path (standalone mode; default `/dev/fuse`).
    #[arg(long, value_name = "PATH", default_value = "/dev/fuse")]
    fuse_dev: String,

    /// Treat EPIPE / ECONNABORTED / EOF as a clean disconnect.
    #[arg(long, default_value_t = true)]
    disconnect_ok: bool,

    /// Enable debug logging to stderr.
    #[arg(short = 'D', long)]
    debug: bool,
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

/// Build the `Zfs` engine for `args.dataset`: create it (`--create`) or open
/// it.
fn open_engine(args: &Args, root: &PathBuf) -> OxideResult<oxidefs_server::engine::Zfs> {
    let size = args.size.unwrap_or(DEFAULT_SIZE);
    if args.create {
        zpl_create(root, &args.dataset, size, Txg::MINIMUM)
    } else {
        match zpl_mount(root, &args.dataset, Txg::MINIMUM) {
            Ok(zfs) => Ok(zfs),
            Err(Error::NotFound) if args.create => zpl_create(root, &args.dataset, size, Txg::MINIMUM),
            Err(e) => Err(e),
        }
    }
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
    let zfs = match open_engine(&args, &root) {
        Ok(z) => z,
        Err(e) => bail!("failed to open dataset '{}': {e}", args.dataset),
    };
    let session = FuseSession::new(zfs);
    let ctx = FuseContext::default();

    log::info!(
        "oxidefsd: dataset='{}' root='{}' mountpoint={:?} create={} size={}",
        args.dataset,
        root.display(),
        resolve_mountpoint(&args).map(|p| p.display().to_string()),
        args.create,
        args.size.unwrap_or(DEFAULT_SIZE),
    );

    // ── Run the FUSE loop ───────────────────────────────────────────
    let opts = RunOptions {
        fuse_dev: staticize(&args.fuse_dev),
        treat_disconnect_as_ok: args.disconnect_ok,
        fuse_fd: None, // FUSE_DEVICE_FD (fusermount3 -s) or /dev/fuse fallback
    };
    let result = oxidefs_fuse::run_full(ctx, session, opts);

    match result {
        Ok(()) => {
            log::info!("oxidefsd: clean disconnect (unmount); exiting 0");
        }
        Err(e) => {
            // A clean unmount surfaces as EOF (already handled above); a
            // real error is reported and the (standalone) mount, if any, is
            // best-effort torn down.
            if let Some(mp) = resolve_mountpoint(&args) {
                let _ = best_effort_umount(&mp);
            }
            bail!("FUSE loop terminated with an error: {e}")
        }
    }

    Ok(())
}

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

/// Best-effort unmount via `fusermount3 -u` (used only on the error path;
/// the normal disconnect is signalled by the kernel tearing the mount down).
fn best_effort_umount(mountpoint: &std::path::Path) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("fusermount3")
        .arg("-u")
        .arg(mountpoint)
        .status()
}
