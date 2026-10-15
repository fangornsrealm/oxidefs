//! K4 §5.20 (CLI parity) end-to-end: in engine mode (`OFS_ROOT` set),
//! `ofs share` / `ofs unshare` drive the `zfs share` / `zfs unshare`
//! (NFS / SMB export management) commands — the `<ds>` / `-a [nfs|smb]`
//! forms and the C rc + stream + wording quirks (the rc-2 usage failures,
//! the rc-1 `cannot open` / legacy-share failures).
//!
//! In the MVP `sharenfs` and `sharesmb` are both `off` on every dataset
//! (the properties the engine does not lower — they are absent from
//! `oxidefs-zfs::dsl::prop`), so every dataset is a C *legacy share*: the
//! explicit `<ds>` form reports the op-specific two-line legacy error (rc
//! 1), and the `-a` pass silently skips them all (C `share_mount_one`
//! `explicit = B_FALSE`, rc 0). Wordings + the usage texts are byte-pinned
//! from live OpenZFS 2.4.4.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

// The byte-pinned C usage texts (the `share.rs` `die_usage` paths print
// them; the trailing newline is part of each file).
const SHARE_USAGE: &str = include_str!("../src/share_usage.txt");
const UNSHARE_USAGE: &str = include_str!("../src/unshare_usage.txt");

// The op-specific legacy-share errors (rc 1, stderr — the C two-line form).
const SHARE_LEGACY: &str = "cannot share 'tank/share': legacy share\n\
                            use exports(5) or smb.conf(5) to share this filesystem, or set the sharenfs or sharesmb property\n";
const UNSHARE_LEGACY: &str = "cannot unshare 'tank/share': legacy share\n\
                              use exports(5) or smb.conf(5) to unshare this filesystem\n";

/// Run `ofs` in engine mode rooted at `dir` (stdin nulled).
fn ofs(dir: &Path, args: &[&str]) -> Output {
    Command::new(EXE)
        .env("OFS_ROOT", dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("running `ofs {args:?}`: {e}"))
}

/// Exact rc + stdout + stderr (both byte-for-byte; empty strings for the
/// silent / no-output cases).
fn expect_out(out: &Output, args: &[&str], rc: i32, stdout: &str, stderr: &str) {
    assert_eq!(
        out.status.code(),
        Some(rc),
        "expected rc {rc} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        stdout,
        "stdout for `ofs {args:?}`"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        stderr,
        "stderr for `ofs {args:?}`"
    );
}

/// `tank` + `tank/share` (a leaf child, an existing dataset to share).
fn make_pool(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("share", Txg::MINIMUM)
        .expect("create share");
}

#[test]
fn share_unshare_explicit_form() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_share_explicit")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The explicit single-filesystem form — every dataset is a legacy share
    // in the MVP → the op-specific two-line error (rc 1, stderr, stdout
    // empty). `share -l` is observationally identical (C `explicit = B_TRUE`).
    expect_out(
        &ofs(dir, &["share", "tank/share"]),
        &["share", "tank/share"],
        1,
        "",
        SHARE_LEGACY,
    );
    expect_out(
        &ofs(dir, &["share", "-l", "tank/share"]),
        &["share", "-l", "tank/share"],
        1,
        "",
        SHARE_LEGACY,
    );
    expect_out(
        &ofs(dir, &["unshare", "tank/share"]),
        &["unshare", "tank/share"],
        1,
        "",
        UNSHARE_LEGACY,
    );

    // The missing dataset (rc 1, the C `zfs_open` failure on stderr) — both
    // a missing dataset under an existing pool and a missing pool report
    // `dataset does not exist`.
    let missing = "cannot open 'tank/share/nope': dataset does not exist\n";
    expect_out(
        &ofs(dir, &["share", "tank/share/nope"]),
        &["share", "tank/share/nope"],
        1,
        "",
        missing,
    );
    let missing_pool = "cannot open 'nopool': dataset does not exist\n";
    expect_out(
        &ofs(dir, &["unshare", "nopool"]),
        &["unshare", "nopool"],
        1,
        "",
        missing_pool,
    );
}

#[test]
fn share_unshare_all_form() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_share_all")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The `-a` pass: every dataset is a legacy share and is silently skipped
    // (C `explicit = B_FALSE`) → rc 0, no output. With or without a valid
    // protocol (case-sensitive `nfs` / `smb`).
    expect_out(&ofs(dir, &["share", "-a"]), &["share", "-a"], 0, "", "");
    expect_out(
        &ofs(dir, &["share", "-a", "nfs"]),
        &["share", "-a", "nfs"],
        0,
        "",
        "",
    );
    expect_out(
        &ofs(dir, &["share", "-a", "smb"]),
        &["share", "-a", "smb"],
        0,
        "",
        "",
    );
    expect_out(&ofs(dir, &["unshare", "-a"]), &["unshare", "-a"], 0, "", "");
    expect_out(
        &ofs(dir, &["unshare", "-a", "nfs"]),
        &["unshare", "-a", "nfs"],
        0,
        "",
        "",
    );
    expect_out(
        &ofs(dir, &["unshare", "-a", "smb"]),
        &["unshare", "-a", "smb"],
        0,
        "",
        "",
    );

    // An invalid protocol (case-sensitive; `bogus` / `NFS` all fail) →
    // `share type must be one of: nfs, smb` + the verb's usage (rc 2).
    let share_bogus = format!("share type must be one of: nfs, smb\n{SHARE_USAGE}");
    let unshare_bogus = format!("share type must be one of: nfs, smb\n{UNSHARE_USAGE}");
    expect_out(
        &ofs(dir, &["share", "-a", "bogus"]),
        &["share", "-a", "bogus"],
        2,
        "",
        &share_bogus,
    );
    expect_out(
        &ofs(dir, &["share", "-a", "NFS"]),
        &["share", "-a", "NFS"],
        2,
        "",
        &share_bogus,
    );
    expect_out(
        &ofs(dir, &["unshare", "-a", "bogus"]),
        &["unshare", "-a", "bogus"],
        2,
        "",
        &unshare_bogus,
    );
}

#[test]
fn share_unshare_error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_share_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_pool(dir);

    // The no-arg reports (rc 2, usage on stderr): `share` carries the
    // `(specify -a for all)` suffix, `unshare` does not.
    let share_noargs = format!("missing filesystem argument (specify -a for all)\n{SHARE_USAGE}");
    expect_out(&ofs(dir, &["share"]), &["share"], 2, "", &share_noargs);
    let unshare_noargs = format!("missing filesystem argument\n{UNSHARE_USAGE}");
    expect_out(
        &ofs(dir, &["unshare"]),
        &["unshare"],
        2,
        "",
        &unshare_noargs,
    );

    // Too many arguments (rc 2): the explicit form with >1 arg, and `-a`
    // with a leftover after a *valid* protocol.
    let share_tma = format!("too many arguments\n{SHARE_USAGE}");
    expect_out(
        &ofs(dir, &["share", "a", "b"]),
        &["share", "a", "b"],
        2,
        "",
        &share_tma,
    );
    expect_out(
        &ofs(dir, &["share", "-a", "nfs", "extra"]),
        &["share", "-a", "nfs", "extra"],
        2,
        "",
        &share_tma,
    );
    let unshare_tma = format!("too many arguments\n{UNSHARE_USAGE}");
    expect_out(
        &ofs(dir, &["unshare", "a", "b"]),
        &["unshare", "a", "b"],
        2,
        "",
        &unshare_tma,
    );

    // Invalid options (rc 2, lead line + usage). `-l` is valid only for
    // `share`; `--…` long options report `invalid option '-'`.
    let lead = |c: &str, u: &str| format!("invalid option '{c}'\n{u}");
    expect_out(
        &ofs(dir, &["share", "-x", "ds"]),
        &["share", "-x", "ds"],
        2,
        "",
        &lead("x", SHARE_USAGE),
    );
    expect_out(
        &ofs(dir, &["share", "-f", "ds"]),
        &["share", "-f", "ds"],
        2,
        "",
        &lead("f", SHARE_USAGE),
    );
    expect_out(
        &ofs(dir, &["share", "--json", "ds"]),
        &["share", "--json", "ds"],
        2,
        "",
        &lead("-", SHARE_USAGE),
    );
    expect_out(
        &ofs(dir, &["unshare", "-x", "ds"]),
        &["unshare", "-x", "ds"],
        2,
        "",
        &lead("x", UNSHARE_USAGE),
    );
    expect_out(
        &ofs(dir, &["unshare", "-l", "ds"]),
        &["unshare", "-l", "ds"],
        2,
        "",
        &lead("l", UNSHARE_USAGE),
    );
    expect_out(
        &ofs(dir, &["unshare", "--json", "ds"]),
        &["unshare", "--json", "ds"],
        2,
        "",
        &lead("-", UNSHARE_USAGE),
    );
}
