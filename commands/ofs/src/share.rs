//! `ofs share` / `ofs unshare` — NFS / SMB export management (K4 §5.20).
//!
//! A hand-rolled argument handler reproducing the live C `zfs` (OpenZFS
//! 2.4.4) `zfs_do_share` / `zfs_do_unshare` byte-for-byte
//! (cmd/zfs/zfs_main.c `share_mount` + `unshare_unmount` + `share_mount_one`
//! + `sa_protocol_decode`):
//!
//! - getopt over `al` (`share`) / `:a` (`unshare`) — clustered flags, the
//!   `--` terminator, and long options (`--json`, `--help`, …) that report
//!   `invalid option '-'`; an invalid option → `invalid option '<c>'` + the
//!   usage on stderr, rc 2;
//! - `-a [nfs|smb]` — share / unshare every filesystem. The optional
//!   protocol is validated (C `sa_protocol_decode`): only `nfs` / `smb` are
//!   accepted, **case-sensitive**; anything else → `share type must be one
//!   of: nfs, smb` + usage, rc 2. A leftover argument after the protocol →
//!   `too many arguments` + usage, rc 2. In the MVP every dataset is a
//!   **legacy share** — `sharenfs` and `sharesmb` are both `off` (the
//!   properties the engine does not lower; they are absent from
//!   `oxidefs-zfs::dsl::prop`) — so the `-a` pass runs C `share_mount_one`
//!   with `explicit = B_FALSE`, which silently skips every legacy
//!   filesystem → **rc 0, no output**;
//! - `share <ds>` / `unshare <ds>` — the explicit single-filesystem form
//!   (C `explicit = B_TRUE`). A missing dataset (or pool) is the C
//!   `zfs_open` failure → `cannot open '<ds>': dataset does not exist`
//!   (stderr, rc 1); an existing dataset is always a legacy share → the
//!   op-specific two-line error (stderr, rc 1);
//! - the argument-conflict gates (`share` with no args, `-a` + a leftover
//!   arg, a single-filesystem form with more than one arg) → the usage on
//!   stderr, rc 2.
//!
//! This mirrors the D08 `allow` / D09 `upgrade` approach: the C rc + stream
//! + exact-wording quirks are hand-rolled because they cannot ride on clap.

use oxidefs_core::Txg;
use oxidefs_server::engine::{default_root, Pool};

/// The two verbs (C `zfs_do_share` / `zfs_do_unshare`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `ofs share` (C getopt optstr `al`).
    Share,
    /// `ofs unshare` (C getopt optstr `:a`).
    Unshare,
}

impl Op {
    /// The usage text (C `usage(B_FALSE)` for the verb — byte-pinned from
    /// the live 2.4.4 binary).
    pub const fn usage(self) -> &'static str {
        match self {
            Op::Share => include_str!("share_usage.txt"),
            Op::Unshare => include_str!("unshare_usage.txt"),
        }
    }
}

// ── exit paths (the C rc + stream quirks) ─────────────────────────────

/// C `usage(B_FALSE)` — the usage on **stderr**, rc **2**, optionally
/// preceded by exactly one lead line (the getopt `invalid option '<c>'`,
/// `share type must be one of: nfs, smb`, `too many arguments`, or the
/// `missing filesystem argument...` message).
fn die_usage(op: Op, lead: Option<&str>) -> ! {
    if let Some(line) = lead {
        eprintln!("{line}");
    }
    eprint!("{}", op.usage());
    std::process::exit(2);
}

/// C `sa_protocol_decode` — only `nfs` / `smb` (case-sensitive) decode.
fn valid_protocol(s: &str) -> bool {
    matches!(s, "nfs" | "smb")
}

/// Does dataset `ds` exist (its pool openable and the dsobj present)?
/// A missing *pool* also fails here (the C `zfs_open` reports `dataset does
/// not exist` in both cases — verified against the live binary).
fn ds_exists(ds: &str) -> bool {
    let pool_name = ds.split('/').next().unwrap_or(ds);
    if pool_name.is_empty() {
        return false;
    }
    match Pool::open(&default_root(), pool_name, Txg::MINIMUM) {
        Ok(pool) => pool.dataset_dsobj(ds).is_ok(),
        Err(_) => false,
    }
}

// ── the explicit single-filesystem form (C `explicit = B_TRUE`) ────────

/// `share <ds>` / `unshare <ds>` — the explicit form (C `share_mount_one`
/// / the `OP_SHARE` branch of `unshare_unmount`, `explicit = B_TRUE`). A
/// missing dataset is the C `zfs_open` failure (stderr, rc 1); an existing
/// one is always a legacy share in the MVP → the op-specific two-line error
/// (stderr, rc 1). Returns the process rc.
fn do_explicit(op: Op, ds: &str) -> i32 {
    if !ds_exists(ds) {
        eprintln!("cannot open '{ds}': dataset does not exist");
        return 1;
    }
    match op {
        Op::Share => {
            eprintln!("cannot share '{ds}': legacy share");
            eprintln!("use exports(5) or smb.conf(5) to share this filesystem, or set the sharenfs or sharesmb property");
        }
        Op::Unshare => {
            eprintln!("cannot unshare '{ds}': legacy share");
            eprintln!("use exports(5) or smb.conf(5) to unshare this filesystem");
        }
    }
    1
}

// ── option parsing (the C getopt over `al` / `:a`) ─────────────────────

/// Process one option cluster over the verb's optstring. Returns the index
/// of the next argument to process (the cluster is fully consumed; neither
/// `-a` nor `-l` takes a value). Diverges (rc 2) on the first invalid
/// option. `-l` is valid for `share` only (C `unshare` optstr `:a`); a
/// long option (`--…`) reports `invalid option '-'` (its second `-`).
fn process_cluster(op: Op, a: &str, i: usize, all: &mut bool) -> usize {
    let body = &a[1..];
    let mut j = 0;
    loop {
        if j >= body.len() {
            return i + 1;
        }
        match body.as_bytes()[j] as char {
            'a' => {
                *all = true;
                j += 1;
            }
            'l' if op == Op::Share => {
                // C `share` sets `flags |= MS_CRYPT`; the legacy-share gate
                // fires first, so it is observationally a no-op in the MVP.
                j += 1;
            }
            other => die_usage(op, Some(&format!("invalid option '{other}'"))),
        }
    }
}

/// The `ofs share` / `ofs unshare` entry point (intercepted before
/// `Cli::parse`).
pub fn handle(op: Op, args: &[String]) -> i32 {
    let mut all = false;
    let mut pos: Vec<String> = Vec::new();
    let mut after_dd = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if after_dd {
            pos.push(a.to_string());
            i += 1;
            continue;
        }
        if a == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            i = process_cluster(op, a, i, &mut all);
            continue;
        }
        pos.push(a.to_string());
        i += 1;
    }

    if all {
        // C `-a` branch: an optional protocol arg (share: `nfs` / `smb`),
        // then the leftover-argument gate — in that order (C decodes the
        // protocol *before* checking the remaining count).
        if let Some((proto, rest)) = pos.split_first() {
            if !valid_protocol(proto) {
                die_usage(op, Some("share type must be one of: nfs, smb"));
            }
            if !rest.is_empty() {
                die_usage(op, Some("too many arguments"));
            }
        }
        // The `-a` pass (C `zfs_foreach_mountpoint` + `share_mount_one` /
        // the `OP_SHARE` walk with `explicit = B_FALSE`): every dataset is a
        // legacy share and is silently skipped → rc 0, no output.
        return 0;
    }

    // The explicit (no `-a`) branch.
    if pos.is_empty() {
        let lead = if op == Op::Share {
            "missing filesystem argument (specify -a for all)"
        } else {
            "missing filesystem argument"
        };
        die_usage(op, Some(lead));
    }
    if pos.len() > 1 {
        die_usage(op, Some("too many arguments"));
    }

    do_explicit(op, &pos[0])
}
