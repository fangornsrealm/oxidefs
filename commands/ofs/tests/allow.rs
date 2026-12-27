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
//! Identities are DERIVED from the current process (via `getpwuid` /
//! `getgrouplist` / `getgrgid`) rather than pinned to the original dev
//! VM's user/group: the engine resolves who by `getpwnam` / `getgrnam`,
//! so the fixtures must be resolvable on the box the test runs on. The
//! test needs no elevated privileges — engine mode is a plain
//! `OFS_ROOT` vdev file in a user tempdir — so it runs fine as any user.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use oxidefs_core::Txg;
use oxidefs_server::engine::Pool;

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

/// The identities the engine's `getpwnam` / `getgrnam` must resolve,
/// derived from the *current* process so the test is portable across
/// boxes (it no longer assumes the original VM's `alexander` / `wheel`).
struct Idents {
    /// A username that resolves (the current user).
    user: String,
    /// A group name that resolves and is NOT also a username — required so
    /// a positional `user,group` comma-list keeps the two roles distinct
    /// (`resolve_who` tries user first, then group, per part).
    group: String,
    /// The positional comma-list token, `<user>,<group>`.
    user_group: String,
    /// A numeric gid that does NOT resolve (listed as `(unknown: <gid>)`).
    unknown_gid: String,
}

/// Derive the identities once (thread-safe, `OnceLock`). `getgrouplist` is
/// used instead of the non-reentrant `getgrent`, so it is safe to call from
/// the test's worker threads.
fn ident() -> &'static Idents {
    static ONCE: OnceLock<Idents> = OnceLock::new();
    ONCE.get_or_init(|| {
        let uid = unsafe { libc::geteuid() };
        let user = {
            let p = unsafe { libc::getpwuid(uid) };
            assert!(!p.is_null(), "no passwd entry for the current uid");
            unsafe { CStr::from_ptr((*p).pw_name) }
                .to_string_lossy()
                .into_owned()
        };

        // A group that resolves and is not also a username.
        let egid = unsafe { libc::getegid() };
        let uc = CString::new(user.as_str()).unwrap();
        let mut n: libc::c_int = 0;
        unsafe { libc::getgrouplist(uc.as_ptr(), egid, std::ptr::null_mut(), &mut n) };
        let mut buf = vec![0u32; (n as usize).max(1)];
        let mut n2: libc::c_int = 0;
        unsafe { libc::getgrouplist(uc.as_ptr(), egid, buf.as_mut_ptr(), &mut n2) };
        let mut candidates: Vec<u32> = buf[..(n2 as usize).min(buf.len())].to_vec();
        candidates.push(egid);

        let mut group = String::new();
        let mut seen: HashSet<u32> = HashSet::new();
        for gid in candidates {
            if !seen.insert(gid) {
                continue;
            }
            let ge = unsafe { libc::getgrgid(gid) };
            if ge.is_null() {
                continue;
            }
            let name = unsafe { CStr::from_ptr((*ge).gr_name) }
                .to_string_lossy()
                .into_owned();
            let is_user = match CString::new(name.clone()) {
                Ok(c) => unsafe { libc::getpwnam(c.as_ptr()) }.is_null(),
                Err(_) => true,
            };
            if !name.is_empty() && is_user {
                group = name;
                break;
            }
        }
        if group.is_empty() {
            group = "wheel".to_string(); // last resort; the original VM's default
        }

        // A gid that does not resolve (probe high numbers; the original VM's
        // `100` was unresolvable there — keep it as a candidate too).
        let mut unknown_gid = String::new();
        for cand in [4294967294u32, 1_000_000, 999_999, 123_456, 100] {
            if unsafe { libc::getgrgid(cand) }.is_null() {
                unknown_gid = cand.to_string();
                break;
            }
        }
        if unknown_gid.is_empty() {
            unknown_gid = "4294967294".to_string();
        }

        Idents {
            user_group: format!("{},{}", user, group),
            user,
            group,
            unknown_gid,
        }
    })
}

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
/// listings below start from. Who-tokens come from `ident()` (the current
/// user, a resolvable group-only name, and an unresolvable gid) so the test
/// does not assume a specific account exists on the box.
fn allow_all(dir: &Path) {
    let id = ident();
    let user = id.user.as_str();
    let group = id.group.as_str();
    let user_group = id.user_group.as_str();
    let kgid = id.unknown_gid.as_str();
    expect_success(&ofs(dir, &["allow", user, "snapshot", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-l", group, "mount", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-g", "-d", kgid, "diff", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-e", "share", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-c", "create", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-s", "@myset", "send", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", user, "@myset", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", user_group, "snapshot", "tank/d08/child"]), &[]);
    expect_success(&ofs(dir, &["allow", "-e", "snapshot", "tank/d08/child"]), &[]);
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
    // user < group < everyone; perms alpha-sorted). Who-names below are the
    // derived `ident()` user / group / unknown-gid.
    let id = ident();
    let user = id.user.as_str();
    let group = id.group.as_str();
    let kgid = id.unknown_gid.as_str();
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
             \tgroup {group} mount\n\
             Descendent permissions:\n\
             \tgroup (unknown: {kgid}) diff\n\
             Local+Descendent permissions:\n\
             \tuser {user} @myset,snapshot\n\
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
             \tuser {user} snapshot\n\
             \tgroup {group} snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Permission sets:\n\
             \t@myset send\n\
             Create time permissions:\n\
             \tcreate\n\
             Local permissions:\n\
             \tgroup {group} mount\n\
             Descendent permissions:\n\
             \tgroup (unknown: {kgid}) diff\n\
             Local+Descendent permissions:\n\
             \tuser {user} @myset,snapshot\n\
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
    let id = ident();
    let user = id.user.as_str();
    let group = id.group.as_str();
    let kgid = id.unknown_gid.as_str();
    let h = hdr("tank/d08");

    // Partial-locality unallow: `-l <user> snapshot` drops only the local
    // grant — the descendent one survives (its own section).
    expect_success(&ofs(dir, &["unallow", "-l", user, "snapshot", "tank/d08"]), &[]);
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
             \tgroup {group} mount\n\
             Descendent permissions:\n\
             \tuser {user} snapshot\n\
             \tgroup (unknown: {kgid}) diff\n\
             Local+Descendent permissions:\n\
             \tuser {user} @myset\n\
             \teveryone share\n"
        ),
        "",
    );

    // Whole-who unallows (perm optional — the who's base **and** set
    // entries go, on both active localities).
    expect_success(&ofs(dir, &["unallow", user, "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", "-g", kgid, "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", group, "tank/d08"]), &[]);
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
    expect_success(&ofs(dir, &["unallow", user, "tank/d08"]), &[]);
}

#[test]
fn everyone_positional_and_flags() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_allow_ev")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_tree(dir);
    let user = ident().user.as_str();
    let h = hdr("tank/d08");

    // Positional `everyone` (C's fourth branch) + `-u`-flagged who.
    expect_success(&ofs(dir, &["allow", "everyone", "share", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-u", user, "snapshot", "tank/d08"]), &[]);
    expect_out(
        &ofs(dir, &["allow", "tank/d08"]),
        &["allow", "tank/d08"],
        0,
        &format!(
            "{h}\n\
             Local+Descendent permissions:\n\
             \tuser {user} snapshot\n\
             \teveryone share\n"
        ),
        "",
    );

    // Whole-everyone and whole-user removals (the perm-optional unallow).
    expect_success(&ofs(dir, &["unallow", "-e", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["unallow", user, "tank/d08"]), &[]);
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
    let id = ident();
    let user = id.user.as_str();
    let group = id.group.as_str();
    let user_group = id.user_group.as_str();
    let hc = hdr("tank/d08/child");
    let h = hdr("tank/d08");

    // The child's standing grants (so the post-unallow listings keep the
    // <group> / everyone rows — only <user>'s go).
    expect_success(&ofs(dir, &["allow", user_group, "snapshot", "tank/d08/child"]), &[]);
    expect_success(&ofs(dir, &["allow", "-e", "snapshot", "tank/d08/child"]), &[]);
    expect_success(&ofs(dir, &["allow", "-l", group, "mount", "tank/d08"]), &[]);
    expect_success(&ofs(dir, &["allow", "-l", user, "snapshot", "tank/d08/child"]), &[]);
    expect_success(
        &ofs(dir, &["allow", "-l", user, "snapshot", "tank/d08/child/grand"]),
        &[],
    );

    // `unallow -r` — the head **and** every descendant head (C
    // `zfs_iter_filesystems_v2` over the children; snapshots skipped): the
    // grand's local grant goes too, so the grand lists nothing (empty
    // datasets are skipped — even the list target).
    expect_success(
        &ofs(dir, &["unallow", "-r", "-l", user, "snapshot", "tank/d08/child"]),
        &[],
    );
    expect_out(
        &ofs(dir, &["allow", "tank/d08/child/grand"]),
        &["allow", "tank/d08/child/grand"],
        0,
        &format!(
            "{hc}\n\
             Descendent permissions:\n\
             \tuser {user} snapshot\n\
             Local+Descendent permissions:\n\
             \tgroup {group} snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Local permissions:\n\
             \tgroup {group} mount\n"
        ),
        "",
    );

    // Whole-who recursive: the child's descendent grant goes; the <group>
    // entries on the child are untouched (different who).
    expect_success(&ofs(dir, &["unallow", "-r", user, "tank/d08"]), &[]);
    expect_out(
        &ofs(dir, &["allow", "tank/d08/child"]),
        &["allow", "tank/d08/child"],
        0,
        &format!(
            "{hc}\n\
             Local+Descendent permissions:\n\
             \tgroup {group} snapshot\n\
             \teveryone snapshot\n\
             {h}\n\
             Local permissions:\n\
             \tgroup {group} mount\n"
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
    let user = ident().user.as_str();

    // C `allow_usage(un, B_FALSE, msg)` — full usage on **stderr** +
    // `zfs: error: <msg>\n` (the blank line is C's own leading `\n`).
    let full = |msg: &str| format!("{ALLOW_USAGE}\nzfs: error: {msg}\n");
    let full_un = |msg: &str| format!("{UNALLOW_USAGE}\nzfs: error: {msg}\n");

    // The open gate (rc **255**, two-line stderr — before the who and perm
    // validation).
    let open =
        |ds: &str, why: &str| format!("cannot open '{ds}': {why}\nFailed to open dataset: {ds}\n");
    expect_out(
        &ofs(dir, &["allow", user, "snapshot", "tank/nope"]),
        &["allow", user, "snapshot", "tank/nope"],
        255,
        "",
        &open("tank/nope", "dataset does not exist"),
    );
    expect_out(
        &ofs(dir, &["allow", user, "snapshot", "ghostpool/d08"]),
        &[],
        255,
        "",
        &open("ghostpool/d08", "dataset does not exist"),
    );
    expect_out(
        &ofs(dir, &["allow", user, "snapshot", "tank/d08@snap"]),
        &[],
        255,
        "",
        &open(
            "tank/d08@snap",
            "snapshot delimiter '@' is not expected here",
        ),
    );
    expect_out(
        &ofs(dir, &["allow", user, "snapshot", "/tank/d08"]),
        &[],
        255,
        "",
        &open("/tank/d08", "leading slash in name"),
    );

    // The kernel perm gate (rc 1) — on **both** verbs.
    let set_err =
        "cannot set permissions on 'tank/d08': operation not applicable to datasets of this type\n";
    expect_out(
        &ofs(dir, &["allow", user, "bogus", "tank/d08"]),
        &["allow", user, "bogus", "tank/d08"],
        1,
        "",
        set_err,
    );
    expect_out(
        &ofs(dir, &["unallow", user, "bogus", "tank/d08"]),
        &["unallow", user, "bogus", "tank/d08"],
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
        &ofs(dir, &["allow", user, "tank/d08"]),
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
            &["allow", "-u", "-e", user, "snapshot", "tank/d08"],
        ),
        &[],
        2,
        "",
        &full("-u, -g, and -e are mutually exclusive"),
    );
    expect_out(
        &ofs(
            dir,
            &["allow", "-l", "-c", user, "snapshot", "tank/d08"],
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
        &ofs(dir, &["allow", "-h", user]),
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
