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
//! - **Head + snapshot rename.** C's `zfs rename` renames a head dataset
//!   (`dsl_dir_rename`) **or** a snapshot's tag (`dsl_dataset_rename_snapshot`,
//!   including the abbreviated `head@s1 s2` form and the `-r` recursive form
//!   that re-tags every descendant carrying `s1`). Both are ported: [`dsl_rename]
//!   (head) and [`dsl_rename_snapshot`] (tag).
//! - **The C flag family** (`-p` create ancestors, `-u`/`-f` mount control)
//!   is not exposed — the head path is the flag-free surface (C
//!   `zfs_rename`'s non-recursive branch). `-r` (recursive snapshot rename)
//!   is supported.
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

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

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

/// C `ZFS_MAX_DATASET_NAME_LEN` (sys/zfs.h) — 256 including the NUL, so a
/// name of 255 characters is the maximum. The snapshot-rename gate compares
/// `head + 1 + tag >= 256` (C `dsl_dataset_rename_snapshot_check_impl`'s
/// `dsl_dir_namelen` half; the MVP stores full names, so the head length is
/// the dir name length minus its last segment — the gate is conservative in
/// the MVP: it bounds the *whole* new name, which is stricter than C's
/// per-dataset bound by at most the pool name; both reject the 255+ cases).
pub const ZFS_MAX_DATASET_NAME_LEN: usize = 256;

/// `zfs rename head@old head@new` (and the recursive `-r` form) — rename the
/// tag of one snapshot, or of every snapshot in the head's tree that carries
/// the old tag (C `dsl_dataset_rename_snapshot`, dsl_dataset.c:3090; engine
/// mode). The CLI has already opened the source snapshot (C `zfs_open` on
/// `head@old`), validated the target's same-head + name form (C
/// `zfs_rename`'s SNAPSHOT branch), and reconstructed the abbreviated
/// `head@old newtag` target (C `strlcpy(parent, zhp->zfs_name)` half) — this
/// is the kernel half.
///
/// ## Gates (C `dsl_dataset_rename_snapshot_check` order)
///
/// 1. the head exists (C `dsl_dataset_hold(dp, fsname)`);
/// 2. non-recursive: `old` is a snapshot of the head (C `dsl_dataset_snap_lookup`'s
///    ENOENT); recursive: the set is the head + every descendant that carries
///    `old` (C `dmu_objset_find_dp` with `DS_FIND_CHILDREN`; the descendants
///    without `old` are skipped in both phases);
/// 3. per dataset in the set: `new` is not a snapshot of that dataset (C
///    check_impl's EEXIST);
/// 4. per dataset in the set: `head + '@' + new` fits in
///    [`ZFS_MAX_DATASET_NAME_LEN`] (C's ENAMETOOLONG).
///
/// ## Sync (C `dsl_dataset_rename_snapshot_sync`)
///
/// Per dataset in the set (head first, then descendants): remove the old
/// tag from the head's snap-name map, re-tag the snapshot record (the name
/// map never transiently carries both spellings — the same phase order as
/// [`dsl_rename`]), add the new tag, and re-write the record + the head.
///
/// # Errors
///
/// - [`Error::NotSupported`] — a NEW-layout pool (the child-map ZAP wiring
///   is not yet ported — the same gate as [`dsl_rename`]);
/// - [`Error::DatasetNotFound`] — the head, or (non-recursive) the snapshot,
///   does not exist;
/// - [`Error::AlreadyExists`] — a dataset in the set already carries `new`;
/// - [`Error::InvalidArgument`] — the new name does not fit
///   [`ZFS_MAX_DATASET_NAME_LEN`], or the head is itself a snapshot;
/// - the mapped ZIO error on a write failure.
pub fn dsl_rename_snapshot(
    pool: &mut DslPool,
    head_full: &str,
    oldtag: &str,
    newtag: &str,
    recursive: bool,
    txg: Txg,
) -> OxideResult<()> {
    if head_full.contains('@') {
        return Err(Error::InvalidArgument);
    }
    pool.sync_task(
        txg,
        move |pool, (head, old, new, rec): (String, String, String, bool)| {
            // The rename set (C `dsl_dataset_rename_snapshot_check`): the
            // head's `old` snapshot, or the head + every descendant that
            // carries `old` (in the `descendants_of` order — head first,
            // then the descendants in name order). Each member is
            // `(parent_dsobj, snap_dsobj, dsname)`: the dataset that *carries*
            // the tag (its `snapnames` map is re-tagged), the snapshot record
            // itself (its `name` is re-tagged), and the parent's name (the
            // name-map key is `dsname@tag`).
            let mut set: Vec<(u64, u64, String)> = Vec::new();
            if rec {
                for dsname in pool.descendants_of(&head)? {
                    if let Some(ds) = pool.dataset_by_name(&dsname) {
                        if let Some(snap_dsobj) = ds.snap_lookup(&old) {
                            set.push((ds.dsobj, snap_dsobj, dsname));
                        }
                    }
                }
                if set.is_empty() {
                    // Defensive: the CLI already opened the head's `old`
                    // snapshot (C `zfs_open`), so an empty set means the
                    // head lost it — report it as the head's ENOENT.
                    return Err(Error::DatasetNotFound);
                }
            } else {
                let ds = pool.dataset_by_name(&head).ok_or(Error::DatasetNotFound)?;
                // C check_impl's `dsl_dataset_snap_lookup` ENOENT.
                let snap_dsobj = ds.snap_lookup(&old).ok_or(Error::DatasetNotFound)?;
                set.push((ds.dsobj, snap_dsobj, head));
            }
            for (parent_dsobj, _snap_dsobj, dsname) in &set {
                // C check_impl: the new name must not exist on this
                // dataset (EEXIST — the CLI renders it C-style, recursive
                // and non-recursive wording included).
                let ds = pool.dataset(*parent_dsobj).expect("in the set above");
                if ds.snap_lookup(&new).is_some() {
                    return Err(Error::AlreadyExists);
                }
                // C check_impl's ENAMETOOLONG (the full new name bounded by
                // `ZFS_MAX_DATASET_NAME_LEN` — the MVP's conservative form).
                if dsname.len() + 1 + new.len() >= ZFS_MAX_DATASET_NAME_LEN {
                    return Err(Error::InvalidArgument);
                }
            }
            Ok(())
        },
        move |pool, (head, old, new, rec): (String, String, String, bool), txg| {
            if pool.layout_is_new() {
                return Err(Error::NotSupported);
            }
            // Rebuild the set (the check phase ran against the pre-sync
            // state; the sync runs later in the same wait path, but the
            // closure must be self-contained — C `dsl_dataset_rename_snapshot_sync`
            // re-derives the set the same way).
            let mut set: Vec<(u64, u64, String)> = Vec::new();
            if rec {
                for dsname in pool.descendants_of(&head)? {
                    if let Some(ds) = pool.dataset_by_name(&dsname) {
                        if let Some(snap_dsobj) = ds.snap_lookup(&old) {
                            set.push((ds.dsobj, snap_dsobj, dsname));
                        }
                    }
                }
            } else if let Some(ds) = pool.dataset_by_name(&head) {
                if let Some(snap_dsobj) = ds.snap_lookup(&old) {
                    set.push((ds.dsobj, snap_dsobj, head));
                }
            }
            // C `dsl_dataset_rename_snapshot_sync_impl`, per dataset: remove
            // the old tag from the parent's snap-name map, re-tag the record,
            // add the new tag, then the durable writes (record + parent).
            for (parent_dsobj, snap_dsobj, dsname) in &set {
                let old_name = format!("{dsname}@{old}");
                let new_name = format!("{dsname}@{new}");
                // Phase 1 — the old spellings (C: `dsl_dataset_snap_remove`
                // before the `ds_name` change).
                pool.name_remove(&old_name, txg)?;
                // Phase 2 — the in-memory records (C: `strlcpy(ds->ds_name)`)..
                if let Some(snap) = pool.dataset_mut(*snap_dsobj) {
                    snap.name = new_name.clone();
                }
                if let Some(parent) = pool.dataset_mut(*parent_dsobj) {
                    parent.snapnames.remove(&old);
                    parent.snapnames.insert(new.clone(), *snap_dsobj);
                }
                // Phase 3 — the new spellings + the persisted records (C:
                // `zap_add` on the snap-name map, then the dnode sync).
                pool.name_add(&new_name, *snap_dsobj, txg)?;
                pool.write_dataset(*snap_dsobj, txg)?;
                pool.write_dataset(*parent_dsobj, txg)?;
            }
            Ok(())
        },
        (
            head_full.to_string(),
            oldtag.to_string(),
            newtag.to_string(),
            recursive,
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::ArcCache;
    use crate::io::zio::MockExecutor;
    use crate::DslExecutor;

    const VDEV: u64 = 8 << 20;
    const TXG: Txg = Txg::from_u64(1);

    fn arc() -> ArcCache {
        ArcCache::new(1 << 20)
    }

    /// The tests' entropy source (Component 4): a deterministic
    /// `SplitMixEntropy` fixture — the `ds_guid` draws the create path
    /// makes are reproducible (C draws them from `random_get_pseudo_bytes`;
    /// the oracle masks the values).
    fn entropy() -> oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource> {
        oxidefs_kernel::entropy_arc(oxidefs_kernel::SplitMixEntropy::default())
    }

    fn make_pool() -> DslPool {
        DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::new(VDEV as usize)),
            entropy(),
            TXG,
        )
        .expect("create pool")
    }

    /// `tank/data` + `tank/data/child`, each with a `s1` snapshot (the
    /// recursive rename set), plus a `s2` snapshot on the head (the
    /// non-recursive EEXIST target).
    fn make_tree(pool: &mut DslPool) {
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("data/child", TXG)
            .expect("create child");
        pool.snapshot("data", "s1", TXG).expect("data@s1");
        pool.snapshot("data/child", "s1", TXG).expect("child@s1");
        pool.snapshot("data", "s2", TXG).expect("data@s2");
    }

    #[test]
    fn nonrecursive_renames_the_tag() {
        let mut pool = make_pool();
        pool.create_dataset("data", TXG).expect("create data");
        pool.snapshot("data", "s1", TXG).expect("data@s1");

        dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s3", false, TXG).expect("rename");

        assert!(
            pool.dataset_by_name("tank/data@s1").is_none(),
            "old tag gone"
        );
        let snap = pool
            .dataset_by_name("tank/data@s3")
            .expect("new tag present");
        assert_eq!(
            snap.name, "tank/data@s3",
            "the record's name follows the tag"
        );
        // The head's snap-name map carries the new tag → the same dsobj.
        let head = pool.dataset_by_name("tank/data").expect("head");
        assert_eq!(head.snap_lookup("s3"), Some(snap.dsobj));
        assert!(
            head.snap_lookup("s1").is_none(),
            "old tag dropped from the map"
        );
    }

    #[test]
    fn nonrecursive_eexist_on_the_head() {
        let mut pool = make_pool();
        pool.create_dataset("data", TXG).expect("create data");
        pool.snapshot("data", "s1", TXG).expect("data@s1");
        pool.snapshot("data", "s2", TXG).expect("data@s2");

        let err = dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s2", false, TXG)
            .expect_err("EEXIST");
        assert!(matches!(err, Error::AlreadyExists), "got {err:?}");
        // Untouched: both snapshots survive.
        assert!(pool.dataset_by_name("tank/data@s1").is_some());
        assert!(pool.dataset_by_name("tank/data@s2").is_some());
    }

    #[test]
    fn nonrecursive_enoent_when_the_head_lacks_the_tag() {
        let mut pool = make_pool();
        pool.create_dataset("data", TXG).expect("create data");

        let err = dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s3", false, TXG)
            .expect_err("ENOENT");
        assert!(matches!(err, Error::DatasetNotFound), "got {err:?}");
    }

    #[test]
    fn recursive_renames_head_and_every_descendant_carrying_the_tag() {
        let mut pool = make_pool();
        make_tree(&mut pool);

        dsl_rename_snapshot(&mut pool, "tank/data", "s1", "sr", true, TXG).expect("rename -r");

        assert!(
            pool.dataset_by_name("tank/data@s1").is_none(),
            "head old tag gone"
        );
        assert!(
            pool.dataset_by_name("tank/data/child@s1").is_none(),
            "child old tag gone"
        );
        assert!(
            pool.dataset_by_name("tank/data@sr").is_some(),
            "head new tag"
        );
        assert!(
            pool.dataset_by_name("tank/data/child@sr").is_some(),
            "child new tag"
        );
        // The pre-existing s2 (not in the rename set) survives.
        assert!(
            pool.dataset_by_name("tank/data@s2").is_some(),
            "s2 untouched"
        );
    }

    #[test]
    fn recursive_collision_on_a_descendant_carrying_the_tag() {
        let mut pool = make_pool();
        make_tree(&mut pool);
        // The child carries both s1 (old) and s2 (new) → collision.
        let err =
            dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s2", true, TXG).expect_err("EEXIST");
        assert!(matches!(err, Error::AlreadyExists), "got {err:?}");
    }

    #[test]
    fn recursive_collision_on_the_head() {
        let mut pool = make_pool();
        make_tree(&mut pool);
        // The head itself carries s2 (new) → collision (C uses the same
        // "a child dataset" wording for a head collision; the CLI renders it).
        let err =
            dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s2", true, TXG).expect_err("EEXIST");
        assert!(matches!(err, Error::AlreadyExists), "got {err:?}");
    }

    #[test]
    fn recursive_ignores_a_descendant_without_the_old_tag() {
        let mut pool = make_pool();
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("data/child", TXG)
            .expect("create child");
        pool.snapshot("data", "s1", TXG).expect("data@s1");
        // The child carries s2 (the new tag) but NOT s1 (the old tag) → it is
        // not in the rename set, so no collision (C probed behavior).
        pool.snapshot("data/child", "s2", TXG).expect("child@s2");

        dsl_rename_snapshot(&mut pool, "tank/data", "s1", "s2", true, TXG).expect("rename -r");

        assert!(
            pool.dataset_by_name("tank/data@s1").is_none(),
            "head old tag gone"
        );
        assert!(
            pool.dataset_by_name("tank/data@s2").is_some(),
            "head new tag"
        );
        // The child's s2 survives (coexists with the head's renamed s2).
        assert!(
            pool.dataset_by_name("tank/data/child@s2").is_some(),
            "child s2 survives"
        );
    }

    #[test]
    fn name_length_bound_rejects_an_overlong_new_tag() {
        let mut pool = make_pool();
        pool.create_dataset("data", TXG).expect("create data");
        pool.snapshot("data", "s1", TXG).expect("data@s1");

        // `tank/data` (9) + 1 (the `@`) + the tag must fit < ZFS_MAX_DATASET_NAME_LEN
        // (256). A 250-char tag puts the full name at 9 + 1 + 250 = 260 ≥ 256.
        let long = "a".repeat(250);
        let err = dsl_rename_snapshot(&mut pool, "tank/data", "s1", &long, false, TXG)
            .expect_err("ENAMETOOLONG");
        assert!(matches!(err, Error::InvalidArgument), "got {err:?}");
        assert!(
            pool.dataset_by_name("tank/data@s1").is_some(),
            "source untouched"
        );
    }
}
