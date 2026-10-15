//! `ofs send` — stream a `zfs send` stream to stdout (engine mode), or build
//! a send-stream descriptor (wire-parity mode).
//!
//! Engine mode drives the real `zfs send` (C `libzfs_sendrecv`'s full path)
//! over the engine's [`oxidefs_server::engine::Pool`].  The stream bytes go to
//! stdout (fd 1) / from stdin (fd 0) — or to / from the files named with
//! `-o` / `-i`.  stdout carries **only** stream bytes (the harness pipes it
//! straight into `receive`); every diagnostic, including the resume token,
//! goes to stderr.

use anyhow::{bail, Result};
use oxidefs_core::dataset::SendParams;
use oxidefs_core::Txg;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_SEND};

use crate::common::{dispatch_via_fuse, engine_mode, validate_dataset_name, CommandDescriptor};

/// Engine mode: drive the real `zfs send` (C `libzfs_sendrecv`'s full
/// path) over the engine's [`oxidefs_server::engine::Pool`].
///
/// rc 0 on success (C `zfs send` is silent), rc 1 + C-parity text on
/// failure.
fn send_engine(
    dataset: &str,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
) {
    use std::os::fd::AsRawFd;

    use oxidefs_server::engine::{Pool, RawFdIo, ResumeToken};

    // C `zfs send -t`: the token is decoded and validated first — a corrupt
    // token is the C `zfs_error_aux` failure class (golden-pinned in
    // `oxidefs_zfs::resume`).
    if let Some(t) = token {
        match ResumeToken::decode(t) {
            Err(e) => {
                eprintln!("cannot resume send: {}", e.to_c_aux());
                std::process::exit(1);
            }
            Ok(_) => {
                // A valid token resumes from its object/offset — the engine
                // resume-from-position path lands in K6-12; today only the
                // full stream is driven.
                eprintln!("cannot resume send: resuming from a token is not supported yet");
                std::process::exit(1);
            }
        }
    }

    // The engine's replicate send is not implemented yet (K6-13, the C
    // compound stream) — refuse honestly rather than emit a stream that
    // silently lacks it.  (Raw (`--raw`) and the incremental anchor (`--from`)
    // are real: `Pool::send` drives them.)
    if replicate {
        eprintln!("cannot send '{dataset}': replicate send is not supported yet");
        std::process::exit(1);
    }

    let root = oxidefs_server::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let mut pool = match Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("send", dataset, &e)
            );
            std::process::exit(1);
        }
    };

    // The stream goes to stdout (fd 1) unless `-o FILE` names a file.  Keep
    // the file open for the whole send (the descriptor is passed per call).
    let file = match output {
        Some(path) => match std::fs::File::create(path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("cannot create '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let fd = file.as_ref().map_or(1, |f| f.as_raw_fd() as u64);

    // A full stream (C `zfs send <ds>`), a raw stream (C `zfs send --raw`,
    // unencrypted — the raw feature set), or a birth-gated delta (`--from`,
    // C `zfs send -i`); resumable when `--resumable` (`DMU_BACKUP_FEATURE_RESUMING`
    // — what a `receive -s` needs to track its resume state); `Pool::send`
    // mounts the dataset first (ZIL-clean — the send precondition).
    match pool.send(
        dataset,
        from,
        Txg::MINIMUM,
        RawFdIo::new(),
        fd,
        raw,
        resumable,
    ) {
        Ok(_) => {
            // C `zfs send`: silent on success.
        }
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("send", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// `ofs send <dataset> [--from <snap>] [--raw] [--replicate] [-t <token>]
/// [--resumable] [-o <file>]`.
pub fn run(
    dataset: &str,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    validate_dataset_name(dataset)?;

    if engine_mode() {
        send_engine(dataset, from, raw, replicate, token, resumable, output);
        return Ok(());
    }

    let params = if let Some(from) = from {
        if !from.contains('@') {
            bail!("--from must be a snapshot name (pool/dataset@tag)");
        }
        SendParams::incremental(dataset, from)
    } else {
        SendParams::full(dataset)
    };
    let mut params = params;
    params.use_new_format = raw;
    params.replicate = replicate;

    let payload = serde_json::to_value(&params)?;

    let desc = CommandDescriptor {
        command: IocCmd::Send.to_string(),
        cmd_num: ZFS_IOC_SEND,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Send, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let mode = if from.is_some() {
            "incremental"
        } else {
            "full"
        };
        println!("will send a {mode} stream of {dataset}");
        if let Some(f) = from {
            println!("  from:      {f}");
        }
        println!("  raw:       {}", if raw { "yes" } else { "no" });
        println!("  replicate: {}", if replicate { "yes" } else { "no" });
        println!("  command:   {} (0x{:06x})", IocCmd::Send, ZFS_IOC_SEND);
    }
    Ok(())
}
