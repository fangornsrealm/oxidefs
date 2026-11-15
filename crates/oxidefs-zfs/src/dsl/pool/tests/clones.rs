// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: clones + promote.

use super::common::*;
use super::*;

#[test]
pub(super) fn clone_create_sets_origin_and_gates_snapshot_destroy() {
    let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();

    // The clone's `origin` property + `dd_origin_obj` (C `dsl_dataset.c`
    // `dd_origin_obj = origin->ds_object`).
    let clone = pool.dataset(clone_dsobj).expect("clone");
    assert_eq!(
        clone.prop_origin(),
        "tank/a@s1",
        "the origin is the snapshot name"
    );
    assert_eq!(
        clone.dd.dd_origin_obj, snap_dsobj,
        "dd_origin_obj == the snapshot dsobj"
    );
    assert_eq!(
        clone.prop_type(),
        "filesystem",
        "a clone is a writable filesystem"
    );
    assert_eq!(
        clone.ds.ds_prev_snap_obj, snap_dsobj,
        "ds_prev_snap_obj links to the origin snapshot"
    );

    // The origin is a snapshot (type snapshot, the `@` name).
    let snap = pool.dataset(snap_dsobj).expect("snap");
    assert_eq!(snap.prop_type(), "snapshot");

    // The snapshot gains a clone ref — the `destroy_one_snap` gate.
    assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 1);
    assert!(
        matches!(
            pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
            Err(Error::TemporarilyUnavailable)
        ),
        "a cloned snapshot is EBUSY (the dd_clones gate)"
    );
    assert_eq!(pool.datasets().len(), 4, "root + a + a@s1 + a-clone");

    // The origin head is untouched (no usedrefreserv charge — the live
    // C probe pinned `usedrefreserv == 0` for clones; that slot is the
    // `refreservation` property, not clone space).
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(head.prop_usedrefreserv(), 0, "no clone charge");
}

#[test]
pub(super) fn clone_create_rejects_bad_origin_and_existing_target() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");

    // The origin must be a `head@tag` snapshot (C `ENOTSUP`: "cannot
    // clone, it is not a snapshot").
    assert!(matches!(
        pool.clone_dataset("a", "a-clone", TXG),
        Err(Error::NotSupported)
    ));
    assert!(matches!(
        pool.clone_dataset("tank/a", "a-clone", TXG),
        Err(Error::NotSupported)
    ));

    // A missing parent (C `ENOENT`).
    assert!(matches!(
        pool.clone_dataset("a@s1", "nope/clone", TXG),
        Err(Error::DatasetNotFound)
    ));

    // Now with a real snapshot: the target must be absent (C `EEXIST`).
    pool.snapshot("a", "s1", TXG).expect("s1");
    pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
    assert!(matches!(
        pool.clone_dataset("a@s1", "a-clone", TXG),
        Err(Error::AlreadyExists)
    ));
}

#[test]
pub(super) fn clone_destroy_decrements_dd_clones_and_unblocks_snapshot() {
    let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();
    let _ = head_dsobj;
    assert_eq!(pool.dataset(snap_dsobj).expect("snap").dd.dd_clones, 1);

    // Destroying the clone releases the snapshot's clone ref, so the
    // snapshot becomes destroyable (C `remove_clones_key` + the
    // `dd_clones` decrement).
    pool.destroy_dataset("a-clone", TXG, false, false)
        .expect("destroy the clone");
    assert!(pool.dataset(clone_dsobj).is_none(), "the clone is gone");
    assert_eq!(
        pool.dataset(snap_dsobj).expect("snap").dd.dd_clones,
        0,
        "the clone ref is released"
    );
    assert_eq!(pool.datasets().len(), 3, "root + a + a@s1");

    // The snapshot now destroys cleanly.
    pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
        .expect("destroy the snap");
    assert_eq!(pool.datasets().len(), 2, "root + a");
}

#[test]
pub(super) fn promote_swaps_roles_and_renames_the_snapshot() {
    let (mut pool, head_dsobj, snap_dsobj, clone_dsobj) = clone_setup();

    pool.promote_dataset("a-clone", TXG).expect("promote");

    // The clone is now the head: its origin clears.
    let new_head = pool.dataset(clone_dsobj).expect("clone");
    assert_eq!(
        new_head.prop_origin(),
        "",
        "the promoted clone's origin clears"
    );
    assert_eq!(new_head.dd.dd_origin_obj, 0);
    assert_eq!(new_head.prop_type(), "filesystem");

    // The origin head is now a clone of the (renamed) snapshot.
    let old_head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        old_head.prop_origin(),
        "tank/a-clone@s1",
        "the old head clones the renamed snap"
    );
    assert_eq!(
        old_head.dd.dd_origin_obj, snap_dsobj,
        "the old head's origin is the snap"
    );
    assert!(
        old_head.dd.dd_origin_obj != 0,
        "the old head is now a clone"
    );

    // The snapshot moved to the new head + was renamed `tank/a@s1` →
    // `tank/a-clone@s1` (C: the snap name is derived from the containing
    // head, which is now the promoted clone).
    assert!(
        pool.dataset_by_name("tank/a@s1").is_none(),
        "the old snapshot name is gone"
    );
    let new_snap = pool
        .dataset_by_name("tank/a-clone@s1")
        .expect("renamed snap");
    assert_eq!(new_snap.dsobj, snap_dsobj, "same snapshot record");
    assert_eq!(new_snap.name, "tank/a-clone@s1");
    assert_eq!(
        new_snap.dd.dd_clones, 1,
        "still one clone — now the old head"
    );

    // The snapshot now belongs to the promoted clone (the snapnames map).
    assert_eq!(
        new_head.snap_lookup("s1"),
        Some(snap_dsobj),
        "the promoted clone owns the snapshot"
    );
    assert!(old_head.snap_lookup("s1").is_none(), "the old head lost it");

    // The renamed snapshot is still destroyable only via its new head,
    // and is EBUSY while the old head (its clone) lives.
    assert!(matches!(
        pool.destroy_snaps("a-clone", vec!["s1".to_string()], TXG, false),
        Err(Error::TemporarilyUnavailable)
    ));
    assert!(
        matches!(
            pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
            Err(Error::DatasetNotFound)
        ),
        "the old head no longer has the snapshot"
    );
}

#[test]
pub(super) fn promote_rejects_non_clone_and_snapshot() {
    let (mut pool, _head, _snap, _clone) = clone_setup();

    // Promoting a non-clone (C: "cannot promote 'NAME': not a cloned
    // filesystem").
    assert!(matches!(
        pool.promote_dataset("a", TXG),
        Err(Error::NotSupported)
    ));
    // Promoting a snapshot (C: "cannot promote 'NAME': snapshots can not
    // be promoted").
    assert!(matches!(
        pool.promote_dataset("a@s1", TXG),
        Err(Error::NotSupported)
    ));
    // A missing dataset.
    assert!(matches!(
        pool.promote_dataset("nope", TXG),
        Err(Error::DatasetNotFound)
    ));
    // The pool is unchanged.
    assert_eq!(pool.datasets().len(), 4);
}

#[test]
pub(super) fn promote_refuses_when_the_clone_has_a_conflicting_snapshot() {
    let (mut pool, _head_dsobj, _snap_dsobj, clone_dsobj) = clone_setup();

    // The clone head takes its own snapshot under the origin's tag
    // (`a@s1`) — C `dsl_dataset_promote_check` refuses the promote
    // (EEXIST; C `zfs_promote` renders "conflicting snapshot 's1' from
    // parent 'tank/a@s1'"), it does not overwrite the clone's snapshot.
    pool.snapshot("a-clone", "s1", TXG)
        .expect("the clone's own s1");
    let clone_snap_dsobj = pool
        .dataset_by_name("tank/a-clone@s1")
        .expect("a-clone@s1")
        .dsobj;
    let count_before = pool.datasets().len();

    assert!(
        matches!(
            pool.promote_dataset("a-clone", TXG),
            Err(Error::AlreadyExists)
        ),
        "promote refuses the conflicting snapshot"
    );

    // The pool is unchanged: the shared snapshot still lives under the
    // origin head, the clone's own snapshot is intact, and no roles
    // swapped.
    assert_eq!(pool.datasets().len(), count_before, "nothing was touched");
    let clone = pool.dataset(clone_dsobj).expect("clone");
    assert!(clone.dd.dd_origin_obj != 0, "the clone is still a clone");
    assert_eq!(
        clone.snap_lookup("s1"),
        Some(clone_snap_dsobj),
        "the clone's own snapshot is intact"
    );
    assert!(
        pool.dataset_by_name("tank/a@s1").is_some(),
        "the shared snapshot still lives under the origin"
    );
}

// -- K5 D3.3/D3.4: block-level used / refer accounting --------------

#[test]
pub(super) fn promote_is_neutral_on_used() {
    let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
    // The clone owns some unique space, charged to its own dir (C model).
    pool.diduse_block(clone_dsobj, 4096, 4096);
    let clone_used_before = pool.dataset(clone_dsobj).expect("clone").prop_used();
    let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
    let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
    let dirty_before = pool.dirty_space_used();

    pool.promote_dataset("a-clone", TXG).expect("promote");

    let new_head = pool.dataset(clone_dsobj).expect("new head");
    let old_head = pool.dataset(head_dsobj).expect("old head");

    // C model: each dir already holds its own space, so promoting merely
    // swaps roles and moves no accounting — each dir keeps exactly what
    // it had, and the pool's dirty space is untouched (no block freed).
    assert_eq!(
        new_head.prop_used(),
        clone_used_before,
        "the promoted clone keeps its own used"
    );
    assert_eq!(
        old_head.prop_used(),
        head_used_before,
        "the old head keeps its own used"
    );
    assert_eq!(
        old_head.prop_usedrefreserv(),
        head_refr_before,
        "the old head's usedrefreserv untouched"
    );
    assert_eq!(
        pool.dirty_space_used(),
        dirty_before,
        "no dirty delta on promote"
    );
}

#[test]
pub(super) fn new_layout_clone_and_promote_roundtrip() {
    // The NEW C-importable layout: the clone's `dd_origin_obj` lives in
    // the dir bonus, the child-map wiring + the promote swap + the
    // snapshot rename all ride on the dir tree.
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem);
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let snap_dsobj = pool.snapshot("a", "s1", TXG).expect("s1");
    pool.clone_dataset("a@s1", "a-clone", TXG).expect("clone");
    let clone_dsobj = pool.dataset_by_name("tank/a-clone").expect("clone").dsobj;

    let clone = pool.dataset(clone_dsobj).expect("clone");
    assert_eq!(clone.prop_origin(), "tank/a@s1");
    assert_eq!(clone.dd.dd_origin_obj, snap_dsobj);
    assert_eq!(clone.prop_type(), "filesystem");
    assert_eq!(
        pool.snap_clone_count(snap_dsobj, TXG).expect("clone count"),
        1,
        "D5: one clone ref in the clones ZAP"
    );

    // The snapshot is EBUSY while cloned (the gate rides the NEW layout
    // record too).
    assert!(matches!(
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
        Err(Error::TemporarilyUnavailable)
    ));

    // Promote: the swap + the snapshot rename.
    pool.promote_dataset("a-clone", TXG).expect("promote");
    let new_head = pool.dataset(clone_dsobj).expect("clone");
    assert_eq!(new_head.prop_origin(), "");
    let old_head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(old_head.prop_origin(), "tank/a-clone@s1");
    assert!(pool.dataset_by_name("tank/a@s1").is_none());
    let new_snap = pool
        .dataset_by_name("tank/a-clone@s1")
        .expect("renamed snap");
    assert_eq!(new_snap.dsobj, snap_dsobj);
    assert_eq!(new_snap.name, "tank/a-clone@s1");
    assert_eq!(
        pool.snap_clone_count(snap_dsobj, TXG).expect("clone count"),
        1,
        "D5: the clone ref survives promote"
    );
}
