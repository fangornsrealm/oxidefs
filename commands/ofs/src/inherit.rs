//! `ofs inherit` — clear a dataset's local property so it reverts to the
//! inherited (parent / default) value, or (with `-S`) to the received value
//! (C `zfs inherit`, OpenZFS 2.4.4, `zfs_do_inherit` at cmd/zfs/zfs_main.c).
//!
//! A hand-rolled argument handler reproducing the live C `zfs`
//! byte-for-byte:
//!
//! - getopt over `rS` (`opterr = 0`, so no libopt error line): clustered
//!   flags, the `--` terminator, and long options (`--…`) that report
//!   `invalid option '-'`; an invalid option → `invalid option '<c>'` + the
//!   usage on stderr, rc 2;
//! - argument gates (C `zfs_do_inherit`'s `argc` checks): `argc < 1` →
//!   `missing property argument` + usage, rc 2; `argc < 2` → `missing
//!   dataset argument` + usage, rc 2;
//! - **global gates** (before any dataset open, in C order):
//!   a colon → user property (passes all gates, a per-dataset no-op, rc 0);
//!   a known property → readonly (`<prop> property is read-only`, rc 1),
//!   then non-inheritable && !`-S` (`'<prop>' property cannot be inherited`,
//!   rc 1, plus the two-line `zfs set …=none` / `zfs inherit -S …` hint only
//!   for the quota family), then `-S` && (volsize | version) (`'<prop>'
//!   property cannot be reverted to a received value`, rc 1); an unknown
//!   non-colon property → `invalid property '<prop>'` + usage, rc 2. The
//!   MVP-only `reserved` (absent from C) is reported `invalid property`; the
//!   C-known `version` (absent from the MVP registry) is gated as
//!   non-inheritable.
//! - **per dataset** (non-recursive, C `inherit_cb` → `zfs_prop_inherit`):
//!   a missing dataset → `cannot open '<ds>': dataset does not exist`
//!   (rc 1, the remaining datasets still run); a type-invalid dataset →
//!   `cannot inherit <prop> for '<ds>': property doesn't apply to datasets
//!   of this type` (rc 1); otherwise the local value is cleared (or, with
//!   `-S`, reverted to the received value) → rc 0;
//! - **recursive** (`-r`, C `inherit_recurse_cb`): a missing head →
//!   `cannot open '<head>': dataset does not exist` (rc 1, continue); a
//!   snapshot head is silently skipped (C visits only the type-invalid
//!   snapshot, rc 0); every fs/vol descendant is cleared **only when the
//!   property is valid for that node's type** (C `zfs_prop_valid_for_type`),
//!   a type-invalid node is silently skipped (rc 0).
//!
//! This mirrors the `share` / `allow` / `upgrade` approach: the C rc +
//! stream + exact-wording quirks are hand-rolled because they cannot ride on
//! clap.

use oxidefs_core::Txg;
use oxidefs_server::engine::{
    default_root, prop_desc, prop_valid_for_type, user_prop_valid, AnyPool, PROP_TYPE_FS,
    PROP_TYPE_SNAP, PROP_TYPE_VOL,
};

/// The usage text (C `usage(B_FALSE)` for `inherit` — byte-pinned from the
/// live 2.4.4 binary).
const USAGE: &str = include_str!("inherit_usage.txt");

/// C `usage(B_FALSE)` — the usage on **stderr**, rc **2**, optionally
/// preceded by exactly one lead line (the getopt `invalid option '<c>'`,
/// `missing property argument`, `missing dataset argument`, or
/// `invalid property '<prop>'`).
fn die_usage(lead: Option<&str>) -> ! {
    if let Some(line) = lead {
        eprintln!("{line}");
    }
    eprint!("{USAGE}");
    std::process::exit(2);
}

/// `ofs inherit` entry point (intercepted before `Cli::parse`).
pub fn handle(args: &[String]) -> i32 {
    let mut recursive = false;
    let mut received = false;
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
            i = process_cluster(a, i, &mut recursive, &mut received);
            continue;
        }
        pos.push(a.to_string());
        i += 1;
    }

    // C `zfs_do_inherit` argument gates (after `optind`).
    if pos.len() < 1 {
        die_usage(Some("missing property argument"));
    }
    if pos.len() < 2 {
        die_usage(Some("missing dataset argument"));
    }

    let propname = pos[0].clone();
    let datasets = &pos[1..];

    // C's global gates, in exact order (before any dataset open).
    global_gate(&propname, received);

    if recursive {
        do_recursive(&propname, received, datasets)
    } else {
        do_plain(&propname, received, datasets)
    }
}

// ── option parsing (the C getopt over `rS`) ───────────────────────────

/// Process one option cluster over the `rS` optstring. Returns the index of
/// the next argument (the cluster is fully consumed; neither `-r` nor `-S`
/// takes a value). Diverges (rc 2) on the first invalid option; a long
/// option (`--…`) reports `invalid option '-'` (its second `-`).
fn process_cluster(a: &str, i: usize, recursive: &mut bool, received: &mut bool) -> usize {
    let body = &a[1..];
    let mut j = 0;
    loop {
        if j >= body.len() {
            return i + 1;
        }
        match body.as_bytes()[j] as char {
            'r' => {
                *recursive = true;
                j += 1;
            }
            'S' => {
                *received = true;
                j += 1;
            }
            other => die_usage(Some(&format!("invalid option '{other}'"))),
        }
    }
}

// ── the C `zfs_do_inherit` global gates (before any dataset open) ─────

/// The gate on `propname` (C order): readonly → non-inheritable && !`-S`
/// → `-S` && (volsize | version). A colon is a user property (passes all
/// gates); an unknown non-colon name (and the MVP-only `reserved`) is the C
/// `invalid property` usage error (rc 2). Exits with the C rc/wording.
fn global_gate(propname: &str, received: bool) {
    // A valid user property (C `zfs_prop_user`: valid chars + a `:`) passes
    // every gate and is a per-dataset clear (a no-op when unset).
    if user_prop_valid(propname) {
        return;
    }

    // Resolve the property's readonly / inheritable bits. `reserved` is
    // MVP-only (absent from C) → C's `invalid property`. `version` is
    // C-known (non-inheritable, non-readonly) but absent from the MVP
    // registry → gate it as such. Any other unknown name is the C
    // `invalid property` usage error.
    let (readonly, inheritable) = if propname == "reserved" {
        die_usage(Some(&format!("invalid property '{propname}'")));
    } else if propname == "version" {
        (false, false)
    } else {
        match prop_desc(propname) {
            Some(d) => (d.readonly, d.inheritable),
            None => die_usage(Some(&format!("invalid property '{propname}'"))),
        }
    };

    if readonly {
        eprintln!("{propname} property is read-only");
        std::process::exit(1);
    }
    if !inheritable && !received {
        eprintln!("'{propname}' property cannot be inherited");
        if matches!(
            propname,
            "quota" | "reservation" | "refquota" | "refreservation"
        ) {
            eprintln!("use 'zfs set {propname}=none' to clear");
            eprintln!("use 'zfs inherit -S {propname}' to revert to received value");
        }
        std::process::exit(1);
    }
    if received && (propname == "volsize" || propname == "version") {
        eprintln!("'{propname}' property cannot be reverted to a received value");
        std::process::exit(1);
    }
}

// ── the C `zfs_for_each` walk ─────────────────────────────────────────

/// The dataset's type bit (C `zfs_get_type`): one of
/// [`PROP_TYPE_FS`] / [`PROP_TYPE_SNAP`] / [`PROP_TYPE_VOL`].
fn type_bit(pool: &AnyPool, ds: &str) -> u8 {
    let rows = pool.dataset_rows(true);
    let t = rows
        .iter()
        .find(|r| r.name == ds)
        .map(|r| r.r#type.as_str())
        .unwrap_or("filesystem");
    match t {
        "volume" => PROP_TYPE_VOL,
        "snapshot" => PROP_TYPE_SNAP,
        _ => PROP_TYPE_FS,
    }
}

/// Open the pool owning `ds` and verify the dataset exists. A missing pool
/// **or** dataset is the C `zfs_open` failure (both report `dataset does
/// not exist`). The pool may be a separate-vdev engine pool or a
/// C-compatible SPA pool (C opens whichever registered pool owns the
/// dataset). Returns the process rc for the caller to OR-accumulate.
fn open_dataset(ds: &str) -> Option<AnyPool> {
    let pool_name = ds.split('/').next().unwrap_or(ds);
    if pool_name.is_empty() {
        return None;
    }
    match AnyPool::open(&default_root(), pool_name) {
        Ok(pool) if pool.dataset_dsobj(ds).is_ok() => Some(pool),
        _ => None,
    }
}

/// Clear `propname` on `ds` (C `zfs_prop_inherit`): type-check (a
/// type-invalid dataset is the C `property doesn't apply to datasets of this
/// type` error, rc 1), then clear the local value (or revert to received
/// with `received`). Returns the per-dataset rc.
fn inherit_one(propname: &str, received: bool, ds: &str) -> i32 {
    let Some(mut pool) = open_dataset(ds) else {
        eprintln!("cannot open '{ds}': dataset does not exist");
        return 1;
    };
    // C `inherit_cb` → `zfs_prop_inherit`: a valid user property bypasses the
    // type gate (its branch runs before the type check) and clears the local
    // value (a no-op when unset) — C `zfs inherit com.sun:test` → rc 0, on a
    // filesystem *or* a volume (user props are not type-gated).
    if !user_prop_valid(propname) && !prop_valid_for_type(propname, type_bit(&pool, ds)) {
        eprintln!(
            "cannot inherit {propname} for '{ds}': property doesn't apply to datasets of this type"
        );
        return 1;
    }
    match pool.inherit_property(ds, propname, received, Txg::MINIMUM) {
        Ok(()) => 0,
        // Post-gate this is unreachable (the dataset exists and the property
        // passed the registry / readonly gates); surface a C-style error.
        Err(_) => {
            eprintln!("cannot inherit {propname} for '{ds}'");
            1
        }
    }
}

/// Non-recursive `zfs inherit` (C `zfs_for_each` + `inherit_cb`): each named
/// dataset runs independently; a missing dataset is an error line but the
/// remaining datasets still run, the rc OR-accumulated (C first-error → 1).
fn do_plain(propname: &str, received: bool, datasets: &[String]) -> i32 {
    let mut ret = 0;
    for ds in datasets {
        ret |= inherit_one(propname, received, ds);
    }
    ret
}

/// Recursive `zfs inherit` (C `zfs_for_each` + `inherit_recurse_cb`): for
/// each head, a missing head is an error line (continue), a snapshot head is
/// silently skipped (C visits only the type-invalid snapshot), and every
/// fs/vol descendant is cleared only when the property is valid for that
/// node's type (a type-invalid node is silently skipped).
fn do_recursive(propname: &str, received: bool, heads: &[String]) -> i32 {
    let mut ret = 0;
    for head in heads {
        // A snapshot head: C's recursive walk opens the snapshot and its
        // `inherit_recurse_cb` finds no inheritable property valid for a
        // snapshot → silent skip (rc 0); a snapshot has no children.
        if head.contains('@') {
            continue;
        }
        let Some(mut pool) = open_dataset(head) else {
            eprintln!("cannot open '{head}': dataset does not exist");
            ret |= 1;
            continue;
        };
        // The head + every fs/vol descendant (snapshots excluded — no
        // inheritable property is valid for them, so they are always skipped).
        let nodes = pool.descendants_of(head).expect("head opened above");
        for node in &nodes {
            // C `inherit_recurse_cb`: the type gate is skipped when the prop
            // is a user property (`prop == ZPROP_INVAL`), so it applies to
            // every node (a no-op when unset); a type-invalid node is
            // otherwise silently skipped.
            if !user_prop_valid(propname) && !prop_valid_for_type(propname, type_bit(&pool, node)) {
                continue;
            }
            if pool
                .inherit_property(node, propname, received, Txg::MINIMUM)
                .is_err()
            {
                ret |= 1;
            }
        }
    }
    ret
}
