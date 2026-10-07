//! # Layer 7 — DSL rename (C `dsl_dir_rename`, `module/zfs/dsl_dir.c`)
//!
//! `zfs rename <old> <new>` (C `zfs_do_rename` → `zfs_rename` →
//! `dsl_dir_rename`): move one head dataset (and, with it, its snapshots and
//! every descendant) to a new name **within the same pool**. In C the kernel
//! renames the head's `dd_myname` + `dd_parent` and the subtree's full names
//! are derived from the parent chain, so a head rename transparently renames
//! `head@snap` → `newhead@snap` and `head/child` → `newhead/child`. This port
//! stores full names per dataset, so the sync phase rewrites the whole
//! rename set (head + snapshots + descendants + their snapshots) in the name
//! map and on every dataset record.
//!
//! ## MVP scope (documented gaps)
//!
//! - **Head rename only.** C also renames a snapshot's tag
//!   (`zfs rename head@s1 head@s2`, and the abbreviated `head@s1 s2` form);
//!   a snapshot source is [`Error::NotSupported`] here.
//! - **The C flag family** (`-p` create ancestors, `-u`/`-f` mount control,
//!   `-r` recursive snapshot rename) is not exposed — the head path is the
//!   flag-free surface (C `zfs_rename`'s non-recursive branch).
//! - **Layout:** the OLD name-ZAP layout is fully supported. The NEW
//!   C-importable layout persists names in the parent dir's child-map ZAP —
//!   not yet ported (K8a interop surface); rename returns
//!   [`Error::NotSupported`] on such pools.
//! - **Descendant collision:** C's `dsl_dir_rename` only checks the head's
//!   target name (a rename over an existing descendant `child` is C's
//!   name-tree corruption territory); this port rejects the case with
//!   [`Error::AlreadyExists`] — strictly safer, no C wording exists for it.
//!
//! ## Gates (C order, `zfs_rename` + `dsl_dir_rename_check`)
//!
//! 1. source exists (C `zfs_open` / `dsl_dir_hold(oldname)`);
//! 2. source is a head (MVP gate, [`Error::NotSupported`]);
//! 3. the source is not the pool root (C refuses a root rename at
//!    `check_parents` — every root-rename target falls in the
//!    "missing dataset name" / cross-pool / descendant buckets);
//! 4. target well-formed + parent exists (C `check_parents`);
//! 5. same pool (C `zfs_rename`'s `EZFS_CROSSTARGET` gate);
//! 6. not a descendant (C `is_descendant` → `EZFS_INVALIDNAME`);
//! 7. target does not exist (C `dsl_dir_rename_check`'s `EEXIST`);
//! 8. no renamed descendant collides with an existing name (stricter than
//!    C, see above).

use oxidefs_core::{Error, OxideResult, Txg};

use super::pool::DslPool;

/// The rename set (C `dsl_dir_rename_sync`'s head + the derived subtree):
/// the head `old`, every `old/…` descendant (snapshots included —
/// `old/child@tag` starts with `old/`), and the head's own snapshots
/// (`old@tag`). Siblings like `old2` never match (`old/` / `old@` prefix).
///
/// In dsobj order (the pool's map is a `BTreeMap` — deterministic).
#[must_use]
fn rename_set(pool: &DslPool, old: &str) -> Vec<(u64, String)> {
    let prefix_slash = format!("{old}/");
    let prefix_at = format!("{old}@");
    pool.datasets()
        .values()
        .filter(|d| {
            d.name == old || d.name.starts_with(&prefix_slash) || d.name.starts_with(&prefix_at)
        })
        .map(|d| (d.dsobj, d.name.clone()))
        .collect()
}

/// `zfs rename <old> <new>` — rename the head `old` (full name) to `new`
/// (full name), moving its snapshots and descendants with it (C
/// `dsl_dir_rename`; engine mode).
///
/// Runs as a sync task (C `dsl_sync_task`): the check phase runs the gate
/// order above (any failure aborts without the sync phase); the sync phase
/// rewrites the rename set in the name map and on each dataset record
/// (remove-all → rename-in-memory → add-all, so the name map never
/// transiently carries both spellings of one node).
///
/// # Errors
///
/// - [`Error::NotSupported`] — a snapshot source (MVP: head only), or a
///   NEW-layout pool (child-map ZAP wiring not yet ported);
/// - [`Error::DatasetNotFound`] — the source does not exist, or the target's
///   parent does not;
/// - [`Error::InvalidArgument`] — a malformed name, a `'@'` in the target
///   (C `check_parents`'s `'@'` gate), the pool root as source, a cross-pool
///   target, or a descendant target;
/// - [`Error::AlreadyExists`] — the target (or a renamed descendant's new
///   name) already exists;
/// - the mapped ZIO / space error on a write failure.
pub fn dsl_rename(pool: &mut DslPool, old_full: &str, new_full: &str, txg: Txg) -> OxideResult<()> {
    // Gates 1–2 first (C `zfs_open` on the source + the MVP head gate):
    // a snapshot source is refused even when the target is a snapshot name
    // (C consults the source before validating the target).
    let src = pool
        .dataset_by_name(old_full)
        .ok_or(Error::DatasetNotFound)?;
    if src.name.contains('@') {
        return Err(Error::NotSupported);
    }
    // The target's parent (C `dsl_dir_rename_check`: "new parent should
    // exist"), resolved before the sync task (read-only half).
    let (parent, _segment) = new_full.rsplit_once('/').ok_or(Error::InvalidArgument)?;
    // C `check_parents`'s `'@'` gate ("snapshot delimiter '@' is not
    // expected here"): the target is a head name — a `'@'` anywhere (the
    // segment or the parent) would re-parent the set under a snapshot.
    if new_full.contains('@') {
        return Err(Error::InvalidArgument);
    }
    let new_parent_dsobj = pool
        .dataset_by_name(parent)
        .map(|d| d.dsobj)
        .ok_or(Error::DatasetNotFound)?;

    pool.sync_task(
        txg,
        move |pool, (old, new): (String, String)| {
            // Gates 1–2: the source exists and is a head (C `zfs_open` +
            // the MVP scope gate).
            let src = pool.dataset_by_name(&old).ok_or(Error::DatasetNotFound)?;
            if src.name.contains('@') {
                return Err(Error::NotSupported);
            }
            // Gate 3: not the pool root (C refuses a root rename — the
            // rename set would re-parent the pool's root dataset).
            if old == pool.name() {
                return Err(Error::InvalidArgument);
            }
            // Gate 5: same pool (C `zfs_rename`'s CROSSTARGET gate — the
            // first path segment of both full names is the pool).
            let old_pool = old.split('/').next().unwrap_or(old.as_str());
            let new_pool = new.split('/').next().unwrap_or(new.as_str());
            if old_pool != new_pool {
                return Err(Error::InvalidArgument);
            }
            // Gate 6: not a descendant (C `is_descendant` — `old` + `/`
            // prefix, so the sibling `old2` does not match).
            if new.len() > old.len()
                && new.as_bytes().starts_with(old.as_bytes())
                && new.as_bytes()[old.len()] == b'/'
            {
                return Err(Error::InvalidArgument);
            }
            // Gate 7: the target does not exist (C `dsl_dir_rename_check`'s
            // `EEXIST` — `mynewname == NULL`).
            if pool.dataset_by_name(&new).is_some() {
                return Err(Error::AlreadyExists);
            }
            // Gate 8: no renamed descendant's new name collides with a
            // dataset outside the set (stricter than C — documented).
            let set = rename_set(pool, &old);
            for (_dsobj, name) in &set {
                if *name == old {
                    continue;
                }
                let renamed = format!("{new}{}", &name[old.len()..]);
                if pool.dataset_by_name(&renamed).is_some() {
                    return Err(Error::AlreadyExists);
                }
            }
            Ok(())
        },
        move |pool, (old, new): (String, String), txg| {
            if pool.layout_is_new() {
                return Err(Error::NotSupported);
            }
            let set = rename_set(pool, &old);
            // Phase 1 — remove every old spelling (C: `zap_remove` on the
            // old parent before `dd_myname` changes).
            for (_dsobj, name) in &set {
                pool.name_remove(name, txg)?;
            }
            // Phase 2 — the in-memory records (C: `strlcpy(dd_myname)` +
            // the head's `dd_parent_obj` repoint to the new parent).
            for (dsobj, name) in &set {
                if let Some(ds) = pool.dataset_mut(*dsobj) {
                    ds.name = format!("{new}{}", &name[old.len()..]);
                    if *name == old {
                        ds.dd.dd_parent_obj = new_parent_dsobj;
                    }
                }
            }
            // Phase 3 — the new spellings + the persisted records (C:
            // `zap_add` on the new parent, then the dnode sync).
            for (dsobj, name) in &set {
                let renamed = format!("{new}{}", &name[old.len()..]);
                pool.name_add(&renamed, *dsobj, txg)?;
                pool.write_dataset(*dsobj, txg)?;
            }
            Ok(())
        },
        (old_full.to_string(), new_full.to_string()),
        true,
    )
}
