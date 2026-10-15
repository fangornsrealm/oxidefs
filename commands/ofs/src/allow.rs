//! `ofs allow` / `ofs unallow` — delegated permissions (K4 D08).
//!
//! A hand-rolled argument handler reproducing the live C `zfs` (OpenZFS
//! 2.4.4, the fsacl dialect) byte-for-byte — `zfs_do_allow_unallow_impl` +
//! `parse_allow_args` + `construct_fsacl_list` (cmd/zfs/zfs_main.c) and the
//! `zfs_get_fsacl` / `print_fs_perms` listing:
//!
//! - getopt over `ldugecsrh` / `ldugecsh` (clustered flags, `--`
//!   terminator); an invalid option → `invalid option '<c>'` + the
//!   **generic** usage on stderr, rc 2;
//! - the five positional forms (list / who / `-e` / `-c` / `-s`), the
//!   positional `everyone`, the `-l` / `-d` default (both), and the
//!   branch-specific option-conflict messages (full usage, rc 2);
//! - the C `zfs_open` gate — missing dataset / pool → the two-line stderr,
//!   rc **255**;
//! - who → uid / gid resolution — an invalid who prints the full usage to
//!   **stdout** and exits **0** (a C quirk — do not "fix" it);
//! - the kernel perm gate — rc 1, `cannot set permissions on '<ds>':
//!   operation not applicable to datasets of this type`;
//! - the `zfs allow <ds>` listing: the target and every ancestor up to the
//!   pool root (target first, datasets without delegs skipped — no header),
//!   the 70-char header, the five sections, and the three-way locality
//!   split (Local = `l`\`d`, Descendent = `d`\`l`,
//!   Local+Descendent = `l`∩`d`).
//!
//! The engine verbs (`Pool::delegs` / `set_deleg` / `unset_deleg`) are the
//! `dsl_deleg_get/set/unset` port; this module is the CLI skin.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;

use oxidefs_core::{Error, Txg};
use oxidefs_server::engine::{default_root, error_message, whokey, DelegEntry, Pool};

/// The two verbs (C `zfs_do_allow` / `zfs_do_unallow`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `ofs allow` (C getopt optstr `ldugecsh` — no `-r`).
    Allow,
    /// `ofs unallow` (C getopt optstr `ldugecsrh`).
    Unallow,
}

impl Op {
    /// The full usage text (C `allow_usage(un, requested=TRUE, NULL)` —
    /// byte-pinned from the live 2.4.4 binary).
    pub const fn full_usage(self) -> &'static str {
        match self {
            Op::Allow => include_str!("allow_usage.txt"),
            Op::Unallow => include_str!("unallow_usage.txt"),
        }
    }

    /// The generic usage text (C `usage()` — the short synopsis + the help
    /// pointers; byte-pinned).
    pub const fn generic_usage(self) -> &'static str {
        match self {
            Op::Allow => include_str!("allow_usage_generic.txt"),
            Op::Unallow => include_str!("unallow_usage_generic.txt"),
        }
    }
}

// ── exit paths (the C rc + stream quirks) ─────────────────────────────

/// C `allow_usage(un, B_FALSE, msg)` — the **full** usage on **stderr** +
/// `zfs: error: <msg>`: every parse-level failure (rc 2).
fn die_full(op: Op, msg: &str) -> ! {
    eprint!("{}\nzfs: error: {msg}\n", op.full_usage());
    std::process::exit(2);
}

/// C `allow_usage(un, B_TRUE, msg)` — the invalid-*who* path: the full
/// usage on **stdout**, rc **0** (the C quirk: the command "succeeds").
fn die_who(op: Op, msg: &str) -> ! {
    print!("{}\nzfs: error: {msg}\n", op.full_usage());
    std::process::exit(0);
}

/// C `usage(B_FALSE)` — the **generic** usage on stderr (rc 2), optionally
/// preceded by the getopt `invalid option '<c>'` line.
fn die_generic(op: Op, opt: Option<char>) -> ! {
    if let Some(c) = opt {
        eprintln!("invalid option '{c}'");
    }
    eprint!("{}", op.generic_usage());
    std::process::exit(2);
}

/// C `zfs_open` failure — the two-line stderr, rc **255**.
fn die_open(ds: &str, why: &str) -> ! {
    eprintln!("cannot open '{ds}': {why}");
    eprintln!("Failed to open dataset: {ds}");
    std::process::exit(255);
}

/// C `zfs_set_fsacl` failure — the kernel perm gate (rc 1).
fn die_set(ds: &str, err: &Error) -> ! {
    let msg = match err {
        Error::InvalidArgument => format!(
            "cannot set permissions on '{ds}': operation not applicable to datasets of this type"
        ),
        other => error_message("allow", ds, other),
    };
    eprintln!("{msg}");
    std::process::exit(1);
}

// ── name ↔ id resolution (C `getpwnam` / `getgrnam` parity) ───────────

fn user_by_name(who: &str) -> Option<u32> {
    let c = CString::new(who).ok()?;
    let p = unsafe { libc::getpwnam(c.as_ptr()) };
    if p.is_null() {
        None
    } else {
        Some(unsafe { (*p).pw_uid })
    }
}

fn user_by_id(uid: u32) -> Option<u32> {
    if unsafe { libc::getpwuid(uid) }.is_null() {
        None
    } else {
        Some(uid)
    }
}

fn group_by_name(who: &str) -> Option<u32> {
    let c = CString::new(who).ok()?;
    let g = unsafe { libc::getgrnam(c.as_ptr()) };
    if g.is_null() {
        None
    } else {
        Some(unsafe { (*g).gr_gid })
    }
}

fn group_by_id(gid: u32) -> Option<u32> {
    if unsafe { libc::getgrgid(gid) }.is_null() {
        None
    } else {
        Some(gid)
    }
}

/// The listing nice name (C `parse_fs_perm`): `getpwuid` / `getgrgid`,
/// or `(unknown: <id>)`.
fn nice_user(uid: u32) -> String {
    let p = unsafe { libc::getpwuid(uid) };
    if p.is_null() {
        return format!("(unknown: {uid})");
    }
    unsafe { std::ffi::CStr::from_ptr((*p).pw_name) }
        .to_string_lossy()
        .into_owned()
}

fn nice_group(gid: u32) -> String {
    let g = unsafe { libc::getgrgid(gid) };
    if g.is_null() {
        return format!("(unknown: {gid})");
    }
    unsafe { std::ffi::CStr::from_ptr((*g).gr_name) }
        .to_string_lossy()
        .into_owned()
}

// ── the parsed command (C `parse_allow_args`' branch + args) ──────────

enum Branch {
    List {
        ds: String,
    },
    Who {
        who: String,
        perms: Option<String>,
        ds: String,
    },
    Everyone {
        perms: Option<String>,
        ds: String,
    },
    Create {
        perms: Option<String>,
        ds: String,
    },
    Set {
        setname: String,
        perms: Option<String>,
        ds: String,
    },
}

/// The `ofs allow|unallow` entry point (called from `main` **before**
/// `Cli::parse` — clap cannot reproduce the rc-0 / usage-on-stdout and
/// exact-wording quirks).  Returns the C `zfs` exit code for the same
/// argv.
pub fn handle(op: Op, args: &[String]) -> i32 {
    // C getopt over `ldugecsrh` / `ldugecsh` (clustered; `--` ends the
    // option scan; a lone `-` is a positional).
    let mut local = false;
    let mut descend = false;
    let mut user = false;
    let mut group = false;
    let mut everyone = false;
    let mut create = false;
    let mut set = false;
    let mut recursive = false;
    let mut prt_usage = false;
    let mut pos: Vec<String> = Vec::new();
    let mut after_dd = false;
    for a in args {
        if after_dd {
            pos.push(a.clone());
            continue;
        }
        if a == "--" {
            after_dd = true;
            continue;
        }
        if a.len() > 1 && a.starts_with('-') {
            for c in a[1..].chars() {
                match c {
                    'l' => local = true,
                    'd' => descend = true,
                    'u' => user = true,
                    'g' => group = true,
                    'e' => everyone = true,
                    'c' => create = true,
                    's' => set = true,
                    'r' if op == Op::Unallow => recursive = true,
                    'h' => prt_usage = true,
                    // C `getopt` `?`: optopt is the first offending char
                    // (`--help` reports '-', probed on 2.4.4).
                    other => die_generic(op, Some(other)),
                }
            }
            continue;
        }
        pos.push(a.clone());
    }

    // C `parse_allow_args` — the branch sums (the C field order).
    let uge_sum = user as i32 + group as i32 + everyone as i32;
    let csuge_sum = uge_sum + create as i32 + set as i32;
    let ldcsuge_sum = csuge_sum + local as i32 + descend as i32;
    let all_sum = ldcsuge_sum
        + if op == Op::Unallow {
            recursive as i32
        } else {
            0
        };

    if uge_sum > 1 {
        die_full(op, "-u, -g, and -e are mutually exclusive");
    }
    if prt_usage {
        if pos.is_empty() && all_sum == 0 {
            print!("{}", op.full_usage());
            return 0;
        }
        die_generic(op, None);
    }

    // C `munge_args` — the per-branch positional split (the unallow perm is
    // optional: `expected - 1` positionals drops it).
    let munge = |pos: &[String], expected: usize| -> (Option<String>, String) {
        if op == Op::Unallow && pos.len() == expected - 1 {
            (None, pos[pos.len() - 1].clone())
        } else if pos.len() == expected {
            (Some(pos[pos.len() - 2].clone()), pos[pos.len() - 1].clone())
        } else {
            die_full(op, "wrong number of parameters")
        }
    };

    let branch = if set {
        if csuge_sum > 1 {
            die_full(op, "invalid options combined with -s");
        }
        let (perms, ds) = munge(&pos, 3);
        let who = pos[0].clone();
        if !who.starts_with('@') {
            die_full(op, "invalid set name: missing '@' prefix");
        }
        Branch::Set {
            setname: who,
            perms,
            ds,
        }
    } else if create {
        if ldcsuge_sum > 1 {
            die_full(op, "invalid options combined with -c");
        }
        let (perms, ds) = munge(&pos, 2);
        Branch::Create { perms, ds }
    } else if everyone {
        if csuge_sum > 1 {
            die_full(op, "invalid options combined with -e");
        }
        let (perms, ds) = munge(&pos, 2);
        Branch::Everyone { perms, ds }
    } else if uge_sum == 0 && !pos.is_empty() && pos[0] == "everyone" {
        let (perms, ds) = munge(&pos[1..], 2);
        Branch::Everyone { perms, ds }
    } else if pos.len() == 1 && op == Op::Allow {
        Branch::List { ds: pos[0].clone() }
    } else {
        let (perms, ds) = munge(&pos, 3);
        Branch::Who {
            who: pos[0].clone(),
            perms,
            ds,
        }
    };

    // C `if (!local && !descend) { local = descend = TRUE; }`.
    if !local && !descend {
        local = true;
        descend = true;
    }

    let ds = match &branch {
        Branch::List { ds }
        | Branch::Who { ds, .. }
        | Branch::Everyone { ds, .. }
        | Branch::Create { ds, .. }
        | Branch::Set { ds, .. } => ds.clone(),
    };

    // C `zfs_open` (rc 255) — before the who-resolution and the kernel
    // perm validation (the precedence the live binary exhibits).
    if ds.contains('@') {
        die_open(&ds, "snapshot delimiter '@' is not expected here");
    }
    if ds.starts_with('/') {
        die_open(&ds, "leading slash in name");
    }
    let pool_name = ds.split('/').next().unwrap_or(ds.as_str());
    let mut pool = match Pool::open(&default_root(), pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(Error::PoolNotFound) => die_open(&ds, "dataset does not exist"),
        Err(e) => {
            eprintln!("{}", error_message("allow", &ds, &e));
            std::process::exit(255);
        }
    };
    if pool.dataset_dsobj(&ds).is_err() {
        die_open(&ds, "dataset does not exist");
    }

    if let Branch::List { .. } = branch {
        list_chain(&pool, &ds);
        return 0;
    }

    // C `construct_fsacl_list` (the who-resolution errors exit rc 0 on
    // stdout **before** the set ioctl runs).
    let entries = build_entries(op, branch, local, descend, user, group);

    if op == Op::Allow {
        if let Err(e) = pool.set_deleg(&ds, &entries, Txg::MINIMUM) {
            die_set(&ds, &e);
        }
    } else {
        if let Err(e) = pool.unset_deleg(&ds, &entries, recursive, Txg::MINIMUM) {
            die_set(&ds, &e);
        }
    }
    0
}

// ── the listing (C `print_fs_perms`) ──────────────────────────────────

/// C `zfs allow <ds>`: the kernel `dsl_deleg_get` walks the target and its
/// ancestors up to the pool root (target first, delegs-empty datasets
/// skipped entirely), and C `print_fs_perms` renders each.
fn list_chain(pool: &Pool, ds: &str) {
    let mut chain = Vec::new();
    let mut name = ds.to_string();
    loop {
        chain.push(name.clone());
        match name.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => name = parent.to_string(),
            _ => break,
        }
    }
    for name in &chain {
        let entries = pool.delegs(name).unwrap_or_default();
        if entries.is_empty() {
            continue;
        }
        render_fs_perms(name, &entries);
    }
}

/// C `print_fs_perms` — one dataset's block: the 70-char header, then the
/// sections in C order (sets, create, local, descendent,
/// local+descendent).
fn render_fs_perms(name: &str, entries: &[DelegEntry]) {
    let head = format!("---- Permissions on {name} ");
    let pad = 70usize.saturating_sub(head.len());
    let mut out = head;
    for _ in 0..pad {
        out.push('-');
    }
    out.push('\n');

    // C's two perm avls: sets / create (weight 0 / 1, all perms) and
    // user / group / everyone (weight 2 / 3 / 4, locality-split).  C merges
    // the case variants (`u` / `U`, ...) of a who into one entry.
    let mut sc: BTreeMap<(u8, String), BTreeSet<String>> = BTreeMap::new();
    let mut uge: BTreeMap<(u8, String), [BTreeSet<String>; 2]> = BTreeMap::new();
    for e in entries {
        let b = e.key.as_bytes();
        if b.len() < 3 || b[2] != b'$' {
            continue;
        }
        let weight = match b[0] {
            b's' | b'S' => 0,
            b'c' | b'C' => 1,
            b'u' | b'U' => 2,
            b'g' | b'G' => 3,
            b'e' | b'E' => 4,
            _ => continue,
        };
        let who = e.key[3..].to_string();
        if weight <= 1 {
            sc.entry((weight, who))
                .or_default()
                .extend(e.perms.iter().cloned());
        } else {
            let m = uge.entry((weight, who)).or_default();
            if b[1] == b'l' {
                m[0].extend(e.perms.iter().cloned());
            } else if b[1] == b'd' {
                m[1].extend(e.perms.iter().cloned());
            }
        }
    }

    // C `print_set_creat_perms` — the title prints when the weight changes,
    // i.e. only for a weight with ≥ 1 who (create's who name is empty → a
    // bare tab).
    for (title, weight) in [
        ("Permission sets:\n", 0u8),
        ("Create time permissions:\n", 1u8),
    ] {
        let rows: Vec<(&String, &BTreeSet<String>)> = sc
            .iter()
            .filter(|((w, _), _)| *w == weight)
            .map(|(k, v)| (&k.1, v))
            .collect();
        if rows.is_empty() {
            continue;
        }
        out.push_str(title);
        for (who, perms) in rows {
            let joined = perms.iter().cloned().collect::<Vec<_>>().join(",");
            if who.is_empty() {
                out.push_str(&format!("\t{joined}\n"));
            } else {
                out.push_str(&format!("\t{who} {joined}\n"));
            }
        }
    }

    // C `print_uge_deleg_perms` — the three sections; a perm shows in a
    // section iff its locality flags equal the section's (Local = `l`
    // only, Descendent = `d` only, Local+Descendent = `l` AND `d`).
    for (want_l, want_d, title) in [
        (true, false, "Local permissions:\n"),
        (false, true, "Descendent permissions:\n"),
        (true, true, "Local+Descendent permissions:\n"),
    ] {
        let mut rows: Vec<String> = Vec::new();
        for ((weight, who), sets) in &uge {
            let mut matched = BTreeSet::new();
            for p in sets[0].iter().chain(sets[1].iter()) {
                if sets[0].contains(p) == want_l && sets[1].contains(p) == want_d {
                    matched.insert(p);
                }
            }
            if matched.is_empty() {
                continue;
            }
            let label = match weight {
                2 => format!("user {}", nice_user(who.parse::<u32>().unwrap_or(0))),
                3 => format!("group {}", nice_group(who.parse::<u32>().unwrap_or(0))),
                _ => "everyone".to_string(),
            };
            let joined = matched
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(",");
            rows.push(format!("\t{label} {joined}\n"));
        }
        if !rows.is_empty() {
            out.push_str(title);
            out.push_str(&rows.join(""));
        }
    }

    print!("{out}");
}

// ── the whokey construction (C `construct_fsacl_list`) ────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolved {
    User(u32),
    Group(u32),
}

/// C `construct_fsacl_list`'s who resolution: name → id (or the id as-is
/// when it is numeric and unresolvable — C stores the numeric id either
/// way); an invalid who → full usage on **stdout**, rc **0**.
fn resolve_who(op: Op, user_flag: bool, group_flag: bool, who: &str) -> Resolved {
    let numeric = !who.is_empty() && who.bytes().all(|b| b.is_ascii_digit());
    let rid = who.parse::<u32>().unwrap_or(0);
    if user_flag {
        match if numeric {
            user_by_id(rid)
        } else {
            user_by_name(who)
        } {
            Some(uid) => Resolved::User(uid),
            None if numeric => Resolved::User(rid),
            None => die_who(op, &format!("invalid user {who}")),
        }
    } else if group_flag {
        match if numeric {
            group_by_id(rid)
        } else {
            group_by_name(who)
        } {
            Some(gid) => Resolved::Group(gid),
            None if numeric => Resolved::Group(rid),
            None => die_who(op, &format!("invalid group {who}")),
        }
    } else {
        let u = if numeric {
            user_by_id(rid)
        } else {
            user_by_name(who)
        };
        let g = if u.is_none() {
            if numeric {
                group_by_id(rid)
            } else {
                group_by_name(who)
            }
        } else {
            None
        };
        if let Some(uid) = u {
            Resolved::User(uid)
        } else if let Some(gid) = g {
            Resolved::Group(gid)
        } else {
            die_who(op, &format!("invalid user/group {who}"));
        }
    }
}

/// C `store_allow_perm` — one whokey per active locality (C `ld` order:
/// `l` then `d`): the non-@ perms on the lowercase base key, the @ perms on
/// the uppercase set key.  An unallow **without** perms removes the who's
/// whole base **and** set entries (C's boolean whokey, both case variants).
fn push_entries(
    entries: &mut Vec<DelegEntry>,
    base_ch: char,
    set_ch: char,
    id: &str,
    perms: &Option<String>,
    locs: &[char],
    unallow: bool,
) {
    for &loc in locs {
        if unallow && perms.is_none() {
            entries.push(DelegEntry {
                key: whokey(base_ch, loc, id),
                perms: Vec::new(),
            });
            entries.push(DelegEntry {
                key: whokey(set_ch, loc, id),
                perms: Vec::new(),
            });
            continue;
        }
        let mut base = Vec::new();
        let mut setp = Vec::new();
        for p in perms.as_deref().unwrap_or_default().split(',') {
            if p.starts_with('@') {
                setp.push(p.to_string());
            } else {
                base.push(p.to_string());
            }
        }
        if !base.is_empty() {
            entries.push(DelegEntry {
                key: whokey(base_ch, loc, id),
                perms: base,
            });
        }
        if !setp.is_empty() {
            entries.push(DelegEntry {
                key: whokey(set_ch, loc, id),
                perms: setp,
            });
        }
    }
}

/// Build the `DelegEntry` list for the set / unset verb (C
/// `construct_fsacl_list` — every who in a comma list is resolved **before**
/// any entry is written, so a bad who aborts the whole command).
fn build_entries(
    op: Op,
    branch: Branch,
    local: bool,
    descend: bool,
    user_flag: bool,
    group_flag: bool,
) -> Vec<DelegEntry> {
    // C `ld` order: `l` first, then `d`.
    let locs: Vec<char> = [(local, 'l'), (descend, 'd')]
        .iter()
        .filter_map(|&(on, c)| on.then_some(c))
        .collect();
    let unallow = op == Op::Unallow;
    let mut entries = Vec::new();
    match branch {
        Branch::Who { who, perms, .. } => {
            for part in who.split(',') {
                let (ch, up, id) = match resolve_who(op, user_flag, group_flag, part) {
                    Resolved::User(uid) => ('u', 'U', uid.to_string()),
                    Resolved::Group(gid) => ('g', 'G', gid.to_string()),
                };
                push_entries(&mut entries, ch, up, &id, &perms, &locs, unallow);
            }
        }
        Branch::Everyone { perms, .. } => {
            push_entries(&mut entries, 'e', 'E', "", &perms, &locs, unallow);
        }
        Branch::Create { perms, .. } => {
            push_entries(&mut entries, 'c', 'C', "", &perms, &locs, unallow);
        }
        Branch::Set { setname, perms, .. } => {
            push_entries(&mut entries, 's', 'S', &setname, &perms, &locs, unallow);
        }
        Branch::List { .. } => unreachable!("the list branch never builds entries"),
    }
    entries
}
