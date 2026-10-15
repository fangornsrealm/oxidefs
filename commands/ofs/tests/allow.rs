//! K4 D08 end-to-end: in engine mode (`OFS_ROOT` set), `ofs allow` /
//! `ofs unallow` drive the real engine verbs (`Pool::set_deleg` /
//! `unset_deleg` → `dsl_deleg_set` / `dsl_deleg_unset`) over the pool's
//! vdev file — the grant (additive merge), the locality split (Local /
//! Descendent / Local+Descendent), the chain listing (target + non-empty
//! ancestors, target first), the partial-locality / whole-who / recursive
//! unallow, and the C `zfs allow`/`unallow` rc + stream + wording quirks
//! (the rc-0 usage-on-stdout invalid-who path, the rc-255 open failures,
//! the rc-2 generic-usage parse failures). Wordings + usage texts are
//! byte-pinned from live OpenZFS 2.4.4.
//!
//! Environment-pinned identities (as the parity harness): user
//! `alexander`, group `wheel`; gid 100 is unresolvable on both sides and
//! prints as `(unknown: 100)`.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

// The byte-pinned C usage texts (the `allow.rs` `die_*` paths print them;
// the trailing newline is part of each file).
const ALLOW_USAGE: &str = include_str!("../src/allow_usage.txt");
const UNALLOW_USAGE: &str = include_str!("../src/unallow_usage.txt");
const ALLOW_GENERIC: &str = include_str!("../src/allow_usage_generic.txt");
const UNALLOW_GENERIC: &str = include_str!("../src/unallow_usage_generic.txt");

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

/// rc 0, empty stdout, empty stderr (C `zfs allow`/`unallow` is silent on
/// success).
fn expect_success(out: &Output, args: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr for `ofs {args:?}`: {:?}",
        out.stderr
    );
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

/// The 70-char listing header (C `print_fs_perms`: `---- Permissions on
/// <name> ` padded with dashes to exactly 70 columns).
fn hdr(name: &str) -> String {
    let t = format!("---- Permissions on {name} ");
    let pad = 70usize.saturating_sub(t.len());
    format!("{t}{}", "-".repeat(pad))
}

/// `tank/d08` + `tank/d08/child` (the D08 tree).
fn make_tree(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("d08", Txg::MINIMUM)
        .expect("create d08");
    pool.create_dataset("d08/child", Txg::MINIMUM)
        .expect("create child");
}

/// The full A-sequence on `tank/d08` (+ the child grants) — the state the
/// pinned listings below start from.
fn allow_all(dir: &Path) {
    expect_success(
        &ofs(dir, &["allow", "alexander", "snapshot", "tank/d08"]),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "-l", "wheel", "mount", "tank/d08"]),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "-g", "-d", "100", "diff", "tank/d08"]),
        &[],
    );
    expect_success(&ofs(dir, &["allow", "-e", "share", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-c", "create", "tank/d08"]), &[]);
    expect_success(
        &ofs(dir, &["allow", "-s", "@myset", "send", "tank/d08"]),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "alexander", "@myset", "tank/d08"]),
        &[],
    );
    expect_success(
        &ofs(
            dir,
            &["allow", "alexander,wheel", "snapshot", "tank/d08/child"],
        ),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "-e", "snapshot", "tank/d08/child"]),
        &[],
    );
}

#[test]
fn allow_listing() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_list")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);
    allow_all(dir);

    // The target listing — every section (C `print_fs_perms` order: sets,
    // create, local, descendent, local+descendent; in-section who weight
    // user < group < everyone; perms alpha-sorted).
    let h = hdr("tank/d08");
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        &format!(
            "{h}\n\
             Permission sets:\n\
             \t@myset send\n\
             Create time permissions:\n\
             \tcreate\n\
             Local permissions:\n\
             \tgroup wheel mount\n\
             Descendent permissions:\n\
             \tgroup (unknown: 100) diff\n\
             Local+Descendent permissions:\n\
             \tuser alexander @myset,snapshot\n\
             \teveryone share\n"
        ),
        "",
    );

    // The chain listing — the child first, then `tank/d08`; the empty pool
    // root is skipped (no header for it).
    expect_out(
        &ofs(dir, &["allow", "tank/d08/child"]),
        &["allow", "tank/d08/child"],
        0,
        &format!(
            "{}\n\
             Local+Descendent permissions:\n\
             \tuser alexander snapshot\n\
             \tgroup wheel snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Permission sets:\n\
             \t@myset send\n\
             Create time permissions:\n\
             \tcreate\n\
             Local permissions:\n\
             \tgroup wheel mount\n\
             Descendent permissions:\n\
             \tgroup (unknown: 100) diff\n\
             Local+Descendent permissions:\n\
             \tuser alexander @myset,snapshot\n\
             \teveryone share\n",
            hdr("tank/d08/child")
        ),
        "",
    );

    // An empty dataset (the pool root) lists nothing at all — C prints no
    // header for a delegs-empty dataset.
    expect_out(&ofs(dir, &["allow", "tank"]), &["allow", "tank"], 0, "", "");
}

#[test]
fn unallow_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_un")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);
    allow_all(dir);
    let h = hdr("tank/d08");

    // Partial-locality unallow: `-l alexander snapshot` drops only the
    // local grant — the descendent one survives (its own section).
    expect_success(
        &ofs(dir, &["unallow", "-l", "alexander", "snapshot", "tank/d08"]),
        &[],
    );
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        &format!(
            "{h}\n\
             Permission sets:\n\
             \t@myset send\n\
             Create time permissions:\n\
             \tcreate\n\
             Local permissions:\n\
             \tgroup wheel mount\n\
             Descendent permissions:\n\
             \tuser alexander snapshot\n\
             \tgroup (unknown: 100) diff\n\
             Local+Descendent permissions:\n\
             \tuser alexander @myset\n\
             \teveryone share\n"
        ),
        "",
    );

    // Whole-who unallows (perm optional — the who's base **and** set
    // entries go, on both active localities).
    expect_success(&ofs(dir, &["unallow", "alexander", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "-g", "100", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "wheel", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "-e", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "-c", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "-s", "@myset", "tank/d08"]), &[]);

    // `tank/d08` is delegs-empty now — the listing is empty (no header).
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        "",
        "",
    );

    // Unallow is idempotent — removing what is not there is a silent no-op
    // (C `dsl_deleg_unset`'s `zap_lookup` miss).
    expect_success(&ofs(dir, &["unallow", "alexander", "tank/d08"]), &[]);
}

#[test]
fn everyone_positional_and_flags() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_ev")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);
    let h = hdr("tank/d08");

    // Positional `everyone` (C's fourth branch) + `-u`-flagged who.
    expect_success(&ofs(dir, &["allow", "everyone", "share", "tank/d08"]), &[]);
    expect_success(
        &ofs(dir, &["allow", "-u", "alexander", "snapshot", "tank/d08"]),
        &[],
    );
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        &format!(
            "{h}\n\
             Local+Descendent permissions:\n\
             \tuser alexander snapshot\n\
             \teveryone share\n"
        ),
        "",
    );

    // Whole-everyone and whole-user removals (the perm-optional unallow).
    expect_success(&ofs(dir, &["unallow", "-e", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "alexander", "tank/d08"]), &[]);
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        "",
        "",
    );
}

#[test]
fn recursive_unallow() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_rec")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);
    {
        let mut pool = Pool::open(dir, "tank", Txg::MINIMUM).expect("open");
        pool.create_dataset("d08/child/grand", Txg::MINIMUM)
            .expect("create grand");
    }
    let hc = hdr("tank/d08/child");
    let h = hdr("tank/d08");

    // The child's standing grants (so the post-unallow listings keep the
    // wheel / everyone rows — only alexander's go).
    expect_success(
        &ofs(
            dir,
            &["allow", "alexander,wheel", "snapshot", "tank/d08/child"],
        ),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "-e", "snapshot", "tank/d08/child"]),
        &[],
    );
    expect_success(
        &ofs(dir, &["allow", "-l", "wheel", "mount", "tank/d08"]),
        &[],
    );
    expect_success(
        &ofs(
            dir,
            &["allow", "-l", "alexander", "snapshot", "tank/d08/child"],
        ),
        &[],
    );
    expect_success(
        &ofs(
            dir,
            &[
                "allow",
                "-l",
                "alexander",
                "snapshot",
                "tank/d08/child/grand",
            ],
        ),
        &[],
    );

    // `unallow -r` — the head **and** every descendant head (C
    // `zfs_iter_filesystems_v2` over the children; snapshots skipped): the
    // grand's local grant goes too, so the grand lists nothing (empty
    // datasets are skipped — even the list target).
    expect_success(
        &ofs(
            dir,
            &[
                "unallow",
                "-r",
                "-l",
                "alexander",
                "snapshot",
                "tank/d08/child",
            ],
        ),
        &[],
    );
    expect_out(
        &ofs(dir, &["allow", "tank/d08/child/grand"]),
        &["allow", "tank/d08/child/grand"],
        0,
        &format!(
            "{hc}\n\
             Descendent permissions:\n\
             \tuser alexander snapshot\n\
             Local+Descendent permissions:\n\
             \tgroup wheel snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Local permissions:\n\
             \tgroup wheel mount\n"
        ),
        "",
    );

    // Whole-who recursive: the child's descendent grant goes; the wheel
    // entries on the child are untouched (different who).
    expect_success(&ofs(dir, &["unallow", "-r", "alexander", "tank/d08"]), &[]);
    expect_out(
        &ofs(dir, &["allow", "tank/d08/child"]),
        &["allow", "tank/d08/child"],
        0,
        &format!(
            "{hc}\n\
             Local+Descendent permissions:\n\
             \tgroup wheel snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Local permissions:\n\
             \tgroup wheel mount\n"
        ),
        "",
    );
}

#[test]
fn error_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);

    // C `allow_usage(un, B_FALSE, msg)` — full usage on **stderr** +
    // `zfs: error: <msg>\n` (the blank line is C's own leading `\n`).
    let full = |msg: &str| format!("{ALLOW_USAGE}\nzfs: error: {msg}\n");
    let full_un = |msg: &str| format!("{UNALLOW_USAGE}\nzfs: error: {msg}\n");

    // The open gate (rc **255**, two-line stderr — before the who and perm
    // validation).
    let open =
        |ds: &str, why: &str| format!("cannot open '{ds}': {why}\nFailed to open dataset: {ds}\n");
    expect_out(
        &ofs(dir, &["allow", "alexander", "snapshot", "tank/nope"]),
        &["allow", "alexander", "snapshot", "tank/nope"],
        255,
        "",
        &open("tank/nope", "dataset does not exist"),
    );
    expect_out(
        &ofs(dir, &["allow", "alexander", "snapshot", "ghostpool/d08"]),
        &[],
        255,
        "",
        &open("ghostpool/d08", "dataset does not exist"),
    );
    expect_out(
        &ofs(dir, &["allow", "alexander", "snapshot", "tank/d08@snap"]),
        &[],
        255,
        "",
        &open(
            "tank/d08@snap",
            "snapshot delimiter '@' is not expected here",
        ),
    );
    expect_out(
        &ofs(dir, &["allow", "alexander", "snapshot", "/tank/d08"]),
        &[],
        255,
        "",
        &open("/tank/d08", "leading slash in name"),
    );

    // The kernel perm gate (rc 1) — on **both** verbs.
    let set_err =
        "cannot set permissions on 'tank/d08': operation not applicable to datasets of this type\n";
    expect_out(
        &ofs(dir, &["allow", "alexander", "bogus", "tank/d08"]),
        &["allow", "alexander", "bogus", "tank/d08"],
        1,
        "",
        set_err,
    );
    expect_out(
        &ofs(dir, &["unallow", "alexander", "bogus", "tank/d08"]),
        &["unallow", "alexander", "bogus", "tank/d08"],
        1,
        "",
        set_err,
    );

    // The invalid-who quirk: full usage on **stdout**, rc **0**.
    expect_out(
        &ofs(dir, &["allow", "boguswho", "snapshot", "tank/d08"]),
        &["allow", "boguswho", "snapshot", "tank/d08"],
        0,
        &full("invalid user/group boguswho"),
        "",
    );
    expect_out(
        &ofs(dir, &["allow", "-u", "boguswho", "snapshot", "tank/d08"]),
        &[],
        0,
        &full("invalid user boguswho"),
        "",
    );
    expect_out(
        &ofs(dir, &["allow", "-g", "boguswho", "snapshot", "tank/d08"]),
        &[],
        0,
        &full("invalid group boguswho"),
        "",
    );

    // Precedence: the open gate (rc 255) beats the invalid who (rc 0);
    // the invalid who (rc 0) beats the perm gate (rc 1).
    expect_out(
        &ofs(dir, &["allow", "boguswho", "snapshot", "tank/nope"]),
        &[],
        255,
        "",
        &open("tank/nope", "dataset does not exist"),
    );
    expect_out(
        &ofs(dir, &["allow", "boguswho", "bogus", "tank/d08"]),
        &[],
        0,
        &full("invalid user/group boguswho"),
        "",
    );

    // The parse-level failures (rc 2, full usage + message on stderr).
    let wrong = full("wrong number of parameters");
    expect_out(
        &ofs(dir, &["allow", "alexander", "tank/d08"]),
        &[],
        2,
        "",
        &wrong,
    );
    expect_out(&ofs(dir, &["allow"]), &[], 2, "", &wrong);
    expect_out(
        &ofs(dir, &["unallow", "everyone"]),
        &[],
        2,
        "",
        &full_un("wrong number of parameters"),
    );
    expect_out(
        &ofs(dir, &["unallow", "tank/d08"]),
        &[],
        2,
        "",
        &full_un("wrong number of parameters"),
    );
    expect_out(
        &ofs(
            dir,
            &["allow", "-u", "-e", "alexander", "snapshot", "tank/d08"],
        ),
        &[],
        2,
        "",
        &full("-u, -g, and -e are mutually exclusive"),
    );
    expect_out(
        &ofs(
            dir,
            &["allow", "-l", "-c", "alexander", "snapshot", "tank/d08"],
        ),
        &[],
        2,
        "",
        &full("invalid options combined with -c"),
    );
    expect_out(
        &ofs(dir, &["allow", "-c", "-e", "create", "tank/d08"]),
        &[],
        2,
        "",
        &full("invalid options combined with -c"),
    );
    expect_out(
        &ofs(dir, &["allow", "-s", "-c", "@x", "send", "tank/d08"]),
        &[],
        2,
        "",
        &full("invalid options combined with -s"),
    );
    expect_out(
        &ofs(dir, &["allow", "-s", "myset", "send", "tank/d08"]),
        &[],
        2,
        "",
        &full("invalid set name: missing '@' prefix"),
    );

    // The invalid-option path (rc 2): the getopt line + the **generic**
    // usage, no `zfs: error` line — `--help` reports its first char `-`;
    // `allow` has no `-r`.
    expect_out(
        &ofs(dir, &["allow", "-x", "snapshot", "tank/d08"]),
        &[],
        2,
        "",
        &format!("invalid option 'x'\n{ALLOW_GENERIC}"),
    );
    expect_out(
        &ofs(dir, &["allow", "--help", "snapshot", "tank/d08"]),
        &[],
        2,
        "",
        &format!("invalid option '-'\n{ALLOW_GENERIC}"),
    );
    expect_out(
        &ofs(dir, &["allow", "-r", "snapshot", "tank/d08"]),
        &[],
        2,
        "",
        &format!("invalid option 'r'\n{ALLOW_GENERIC}"),
    );
    expect_out(
        &ofs(dir, &["unallow", "-x", "tank/d08"]),
        &[],
        2,
        "",
        &format!("invalid option 'x'\n{UNALLOW_GENERIC}"),
    );

    // `-h` alone: the full usage on **stdout**, rc 0 — the unallow text is
    // its own.
    expect_out(&ofs(dir, &["allow", "-h"]), &[], 0, ALLOW_USAGE, "");
    expect_out(&ofs(dir, &["unallow", "-h"]), &[], 0, UNALLOW_USAGE, "");

    // `-h` with any arg: the generic usage on stderr, rc 2.
    expect_out(
        &ofs(dir, &["allow", "-h", "alexander"]),
        &[],
        2,
        "",
        ALLOW_GENERIC,
    );
    expect_out(
        &ofs(dir, &["unallow", "-h", "tank/d08"]),
        &[],
        2,
        "",
        UNALLOW_GENERIC,
    );
}
