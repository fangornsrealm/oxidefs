//! `ofs receive` — stream a `zfs receive` from stdin (engine mode), or build
//! a receive-stream descriptor (wire-parity mode).
//!
//! Engine mode drives the real `zfs receive` (C `libzfs_sendrecv`'s receive
//! path) over whichever registered pool owns the target
//! ([`oxidefs_server::engine::AnyPool`] — C `zfs_open`).  The stream
//! comes from stdin (fd 0) unless `-i FILE` names a file; the resume token
//! (a resumable stream received with `-s`) goes to stderr so stdout stays
//! stream-only.

use anyhow::Result;
use oxidefs_core::dataset::ReceiveParams;
use oxidefs_core::{Error, Txg};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_RECEIVE};

use oxidefs_user::Nvlist;

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, kernel_unsupported,
    validate_dataset_name, CommandDescriptor,
};

/// Engine mode: drive the real `zfs receive` (C `libzfs_sendrecv`'s
/// receive path) over the registered pool
/// ([`oxidefs_server::engine::AnyPool`], C `zfs_open`).
///
/// rc 0 on success (with the resume token on stderr when the receive
/// tracked one), rc 1 + C-parity text on failure.
fn receive_engine(
    target: Option<&str>,
    force: bool,
    overwrite: bool,
    resumable: bool,
    input: Option<&str>,
) {
    use std::os::fd::AsRawFd;

    use oxidefs_server::engine::{AnyPool, RawFdIo, ReceiveOutcome};

    // C `zfs receive` requires the target argument.
    let target = match target {
        Some(t) => t,
        None => {
            eprintln!("missing snapshot argument");
            std::process::exit(1);
        }
    };

    let root = oxidefs_server::engine::default_root();
    let pool_name = target.split('/').next().unwrap_or(target);
    let mut pool = match AnyPool::open(&root, pool_name) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("receive", target, &e)
            );
            std::process::exit(1);
        }
    };

    // The stream comes from stdin (fd 0) unless `-i FILE` names a file.
    // Keep the file open for the whole receive.
    let file = match input {
        Some(path) => match std::fs::File::open(path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("cannot open '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let fd = file.as_ref().map_or(0, |f| f.as_raw_fd() as u64);

    match pool.receive(
        target,
        Txg::MINIMUM,
        RawFdIo::new(),
        fd,
        force || overwrite,
        resumable,
    ) {
        Ok(ReceiveOutcome::Completed) => {
            // C `zfs receive`: silent on success. The resume state is
            // cleared (C `dmu_recv_end_sync`), so `receive_resume_token`
            // reads `-`.
        }
        Ok(ReceiveOutcome::Truncated { token }) => {
            // C `recv_ecksum_set_aux` (resumable + token-saved): the partial
            // snapshot is saved; a resuming stream can be generated with
            // `zfs send -t <token>` (the 4-space indent before `zfs send` is
            // C's literal).
            eprintln!(
                "cannot receive new filesystem stream: checksum mismatch or incomplete stream.\nPartially received snapshot is saved.\nA resuming stream can be generated on the sending system by running:\n    zfs send -t {}",
                token.encode()
            );
            std::process::exit(1);
        }
        Err(e) => {
            // The engine's incremental gate returns the complete C-parity
            // line as `Error::Other` (e.g. `cannot receive incremental
            // stream: destination ... does not exist`) — print it verbatim
            // rather than letting `error_message` wrap it.
            if let Error::Other(msg) = &e {
                eprintln!("{msg}");
            } else if let Error::AlreadyExists = &e {
                // C `zfs_receive_one` (libzfs_sendrecv.c, the
                // `stream_wantsnewfs && !flags->force` check): the existing-target
                // refusal carries C's two-line auxiliary text.
                eprintln!(
                    "cannot receive: destination '{target}' exists\nmust specify -F to overwrite it"
                );
            } else {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("receive", target, &e)
                );
            }
            std::process::exit(1);
        }
    }
}

/// `ofs receive [--target <ds>] [-f] [--overwrite] [-s] [-i <file>]`.
pub fn run(
    target: Option<&str>,
    force: bool,
    overwrite: bool,
    resumable: bool,
    input: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    if let Some(t) = target {
        validate_dataset_name(t)?;
    }

    // M3 kernel driver (18_PLAN §4.1): the stream source is `path` (the
    // `-i` file), `force` (C `-F`) and `resumable` (C `-s`); the target is
    // `zc_name`. A stream over stdin (no `-i`) has no kernel seam and bails
    // honestly (SKIP).
    if driver_is_kernel() {
        let Some(t) = target else {
            kernel_unsupported("receive (no --target)");
        };
        let Some(file) = input else {
            kernel_unsupported("receive (no -i stream file)");
        };
        let mut src = Nvlist::new();
        src.set_string("path", file);
        src.set_bool("force", force || overwrite);
        src.set_bool("resumable", resumable);
        return dispatch_via_kernel(IocCmd::Receive, t, Some(&src), json);
    }

    if engine_mode() {
        receive_engine(target, force, overwrite, resumable, input);
        return Ok(());
    }

    let params = ReceiveParams {
        target_name: target.map(String::from),
        force,
        overwrite,
        new_format: false,
        replicate: false,
    };

    let payload = serde_json::to_value(&params)?;

    let desc = CommandDescriptor {
        command: IocCmd::Receive.to_string(),
        cmd_num: ZFS_IOC_RECEIVE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Receive, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let dest = target.unwrap_or_else(|| "<name from stream>");
        println!("will receive stream into {dest}");
        println!("  force:     {}", if force { "yes" } else { "no" });
        println!("  overwrite: {}", if overwrite { "yes" } else { "no" });
        println!(
            "  command:   {} (0x{:06x})",
            IocCmd::Receive,
            ZFS_IOC_RECEIVE
        );
    }
    Ok(())
}
