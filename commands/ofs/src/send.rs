//! `ofs send` — stream a `zfs send` stream to stdout (engine mode), or build
//! a send-stream descriptor (wire-parity mode).
//!
//! Engine mode drives the real `zfs send` (C `libzfs_sendrecv`'s full path)
//! over whichever registered pool owns the dataset ([`oxidefs_server::engine::AnyPool`
//! — C `zfs_open` opens the SPA-registered pool when the name is
//! registered there, else the engine pool), and `zfs send -t <token>`
//! (C `zfs_send_resume`) — the token identifies the **source**
//! dataset, so the pool is derived from the token and no positional is
//! taken. The stream bytes go to
//! stdout (fd 1) / from stdin (fd 0) — or to / from the files named with
//! `-o` / `-i`. stdout carries **only** stream bytes (the harness pipes it
//! straight into `receive`); every diagnostic, including the resume token,
//! goes to stderr.

use anyhow::{bail, Result};
use oxidefs_core::dataset::SendParams;
use oxidefs_core::Txg;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_SEND};

use oxidefs_user::Nvlist;

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_mode, kernel_unsupported,
    validate_dataset_name, CommandDescriptor,
};

/// Engine mode: drive the real `zfs send` (C `libzfs_sendrecv`'s full
/// path) over the registered pool ([`oxidefs_server::engine::AnyPool`],
/// C `zfs_open`), or a resume send (C `zfs_send_resume`) when `-t <token>`
/// names one.
///
/// rc 0 on success (C `zfs send` is silent), rc 1 + C-parity text on
/// failure.
fn send_engine(
    dataset: Option<&str>,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
) {
    use oxidefs_core::Error;
    use oxidefs_server::engine::{AnyPool, RawFdIo, ResumeToken};

    // ── C `zfs send -t <token>`: resume the token's source ─────────────────
    // The token identifies the **source** dataset (its `toname` / `toguid`;
    // the engine strips the `@--head--` head-send tag), so the pool is
    // derived from the token — the argument grammar has already forbidden
    // the positional (C `too many arguments`).
    if let Some(t) = token {
        let token = match ResumeToken::decode(t) {
            Err(e) => {
                // C `zfs_send_resume_token_to_nvlist`'s `zfs_error_aux`
                // failure class (golden-pinned in `oxidefs_zfs::resume`).
                eprintln!("cannot resume send: {}", e.to_c_aux());
                std::process::exit(1);
            }
            Ok(token) => token,
        };
        let root = oxidefs_server::engine::default_root();
        let to_name = token.to_name.clone().unwrap_or_default();
        let source = to_name.trim_end_matches("@--head--").to_string();
        let pool_name = source.split('/').next().unwrap_or(&source);
        let mut pool = match AnyPool::open(&root, pool_name) {
            Ok(p) => p,
            Err(_) => {
                // C `guid_to_name` failure (the aux names the token's raw
                // `toname`).
                eprintln!(
                    "cannot resume send: '{to_name}' used in the initial send no longer exists"
                );
                std::process::exit(1);
            }
        };
        let (_file, fd) = open_output(output);
        let key = crate::fs::env_root_key();
        match pool.send_resume(&token, Txg::MINIMUM, RawFdIo::new(), fd, raw, key.as_deref()) {
            Ok(_) => {
                // C `zfs send -t`: silent on success.
            }
            Err(e) => {
                if let Error::Other(msg) = &e {
                    // The engine carries the C `zfs_error_aux` text verbatim
                    // (a missing source, a guid mismatch, …).
                    eprintln!("cannot resume send: {msg}");
                } else {
                    eprintln!("cannot resume send: {e}");
                }
                std::process::exit(1);
            }
        }
        return;
    }

    let dataset = dataset.expect("the argument grammar checked it");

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
    let mut pool = match AnyPool::open(&root, pool_name) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("send", dataset, &e)
            );
            std::process::exit(1);
        }
    };

    let (_file, fd) = open_output(output);

    // A full stream (C `zfs send <ds>`), a raw stream (C `zfs send --raw`,
    // unencrypted — the raw feature set), or a birth-gated delta (`--from`,
    // C `zfs send -i`); resumable when `--resumable` (the receive-side
    // state tracker — what a `receive -s` needs); the backend
    // mounts the dataset first (ZIL-clean — the send precondition).
    // G-2: an encrypted source is keyed from `OFS_DATASET_KEY` — the
    // backend's own reads decrypt against that registration (C `zfs send`
    // of an encrypted dataset needs the keyring loaded).
    let key = crate::fs::env_root_key();
    match pool.send(
        dataset,
        from,
        Txg::MINIMUM,
        RawFdIo::new(),
        fd,
        raw,
        resumable,
        key.as_deref(),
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

/// The stream's destination: `-o FILE` (created) or stdout (fd 1).
///
/// The file handle is returned so the caller keeps it open for the whole
/// send (the descriptor is passed per call).
fn open_output(output: Option<&str>) -> (Option<std::fs::File>, u64) {
    use std::os::fd::AsRawFd;

    match output {
        Some(path) => match std::fs::File::create(path) {
            Ok(f) => {
                let fd = f.as_raw_fd() as u64;
                (Some(f), fd)
            }
            Err(e) => {
                eprintln!("cannot create '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => (None, 1),
    }
}

/// `ofs send [<dataset>] [--from <snap>] [--raw] [--replicate] [-t <token>]
/// [--resumable] [-o <file>]` (the positional is omitted for `-t`).
pub fn run(
    dataset: Option<&str>,
    from: Option<&str>,
    raw: bool,
    replicate: bool,
    token: Option<&str>,
    resumable: bool,
    output: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // C `cmd_send`'s argument grammar: with `-t` the stream resumes the
    // token's source — no positional, and no send-shaping flags (C
    // `invalid flags combined with -t`); without it the source is the
    // required positional (C `missing snapshot argument`).
    if token.is_some() {
        if from.is_some() || replicate {
            eprintln!("invalid flags combined with -t");
            std::process::exit(1);
        }
        if dataset.is_some() {
            eprintln!("too many arguments");
            std::process::exit(1);
        }
    } else {
        if dataset.is_none() {
            eprintln!("missing snapshot argument");
            std::process::exit(1);
        }
        validate_dataset_name(dataset.expect("checked above"))?;
    }

    // M3 kernel driver (18_PLAN §4.1): the stream sink is `path` (the `-o`
    // file); `from` (the incremental anchor) and `raw` are optional; a
    // resume send (`-t`) has no kernel seam and bails honestly (SKIP).
    if driver_is_kernel() {
        if token.is_some() {
            kernel_unsupported("send -t");
        }
        let ds = dataset.expect("checked by the argument grammar");
        let Some(out) = output else {
            kernel_unsupported("send (no -o sink)");
        };
        let mut src = Nvlist::new();
        src.set_string("path", out);
        if let Some(from) = from {
            src.set_string("from", from);
        }
        if raw {
            src.set_bool("raw", true);
        }
        return dispatch_via_kernel(IocCmd::Send, ds, Some(&src), json);
    }

    if engine_mode() {
        send_engine(dataset, from, raw, replicate, token, resumable, output);
        return Ok(());
    }

    // Wire-parity (descriptor) mode: a resume send is a live stream over the
    // source's pool with a resume position — the descriptor has no surface
    // for it, so `-t` is engine-mode only.
    if token.is_some() {
        bail!("resume send (-t) is engine-mode only");
    }
    let dataset = dataset.expect("checked by the argument grammar");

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
