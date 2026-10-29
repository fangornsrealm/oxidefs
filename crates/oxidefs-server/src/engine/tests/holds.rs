// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: holds (persist, block-destroy, recursive).

use super::*;
use super::common::*;

/// A held dataset refuses destruction, and a release persists across a
/// pool reopen (the `ofs hold` / `release` / `destroy` CLI sequence,
/// each command a separate process over the vdev file).
#[test]
pub(super) fn hold_release_persist_across_reopen() {
    let root = temp_root("eng_hold_rt");
    let root = root.path();

    // Process 1: create pool + dataset, hold it.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("dataset");
        pool.hold("tank/data", "keep", TXG).expect("hold");
    }

    // Process 2: the hold must persist; destroy is EBUSY.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        assert_eq!(pool.holds("tank/data").expect("holds").len(), 1);
        let err = pool
            .destroy_dataset("tank/data", TXG, false, false)
            .unwrap_err();
        assert_eq!(err, Error::TemporarilyUnavailable);
    }

    // Process 3: release.
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.release("tank/data", "keep", TXG).expect("release");
    }

    // Process 4: the release must persist; destroy now succeeds.
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    assert!(pool.holds("tank/data").expect("holds").is_empty());
    pool.destroy_dataset("tank/data", TXG, false, false)
        .expect("destroy");
}

/// A hold on a snapshot persists across a reopen and blocks the
/// snapshot's destruction (C `zfs hold` + `destroy` EBUSY), until
/// released.
#[test]
pub(super) fn snapshot_hold_blocks_destroy() {
    let root = temp_root("eng_k5_hold");
    let root = root.path();

    // Process 1: head + snapshot + hold.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("data");
        pool.snapshot("data", "s1", TXG).expect("snap");
        pool.hold("tank/data@s1", "keep", TXG).expect("hold snap");
    }

    // Process 2: the hold persists; the snapshot refuses (EBUSY).
    {
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        assert_eq!(pool.holds("tank/data@s1").expect("holds").len(), 1);
        assert_eq!(
            pool.destroy_dataset("tank/data@s1", TXG, false, false)
                .unwrap_err(),
            Error::TemporarilyUnavailable
        );
    }

    // Process 3: release; the snapshot is destroyable again.
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.release("tank/data@s1", "keep", TXG).expect("release");
    assert!(pool.holds("tank/data@s1").expect("holds").is_empty());
    pool.destroy_dataset("tank/data@s1", TXG, false, false)
        .expect("destroy snap");
    assert!(pool.dataset("tank/data@s1").is_none());
}

/// K5 §8 D16 — deferred destroy (C `zfs destroy -d` →
/// `lzc_destroy_snaps(nv, defer, &err)`; C `dsl_destroy.c:323-333`):
/// a held or cloned snapshot defers **silently** (probed on OpenZFS —
/// both a held and a cloned snapshot defer), but C *parks* it: the
/// record survives with `DS_FLAG_DEFER_DESTROY`, the hold stays
/// visible, the clone survives — and the snapshot is destroyable
/// again once the hold is released / the last clone is gone.
/// Without `-d` both gates refuse (EBUSY).
#[test]
pub(super) fn deferred_destroy_parks_held_and_cloned_snaps() {
    let root = temp_root("eng_k5_defer");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
    pool.create_dataset("data", TXG).expect("data");

    // The hold gate: refused without `-d`; with it, the snap is
    // PARKED — record + hold survive (C dsl_destroy.c:323-333).
    pool.snapshot("data", "s1", TXG).expect("snap");
    pool.hold("tank/data@s1", "keep", TXG).expect("hold snap");
    assert_eq!(
        pool.destroy_dataset("tank/data@s1", TXG, false, false)
            .unwrap_err(),
        Error::TemporarilyUnavailable
    );
    pool.destroy_dataset("tank/data@s1", TXG, false, true)
        .expect("deferred destroy does not refuse a held snap");
    assert!(pool.dataset("tank/data@s1").is_some());
    assert!(!pool.holds("tank/data@s1").expect("holds").is_empty());
    // Release the hold; the snapshot is destroyable again.
    pool.release("tank/data@s1", "keep", TXG).expect("release");
    pool.destroy_dataset("tank/data@s1", TXG, false, false)
        .expect("destroy the snap once the hold is gone");
    assert!(pool.dataset("tank/data@s1").is_none());

    // The clone gate: refused without `-d`; with it, the snap is
    // PARKED and the clone survives; destroying the last clone
    // unblocks the origin snapshot.
    pool.snapshot("data", "s2", TXG).expect("snap");
    pool.clone("tank/data@s2", "cl1", TXG).expect("clone");
    assert_eq!(
        pool.destroy_dataset("tank/data@s2", TXG, false, false)
            .unwrap_err(),
        Error::TemporarilyUnavailable
    );
    pool.destroy_dataset("tank/data@s2", TXG, false, true)
        .expect("deferred destroy does not refuse a cloned snap");
    assert!(pool.dataset("tank/data@s2").is_some());
    assert!(pool.dataset("tank/cl1").is_some());
    pool.destroy_dataset("tank/cl1", TXG, false, false)
        .expect("clone destroy after the origin was parked");
    assert!(pool.dataset("tank/cl1").is_none());
    pool.destroy_dataset("tank/data@s2", TXG, false, false)
        .expect("the origin snap is destroyable once its last clone is gone");
    assert!(pool.dataset("tank/data@s2").is_none());

    // The head is untouched.
    assert!(pool.dataset("tank/data").is_some());
    pool.destroy_dataset("tank/data", TXG, true, false)
        .expect("destroy head");
}

/// K5 §8 D12/D13 — recursive hold / release (C `zfs hold -r` /
/// `zfs release -r`): the tag lands on the head snapshot **and** every
/// descendant snapshot that exists (a descendant without the snapshot
/// is skipped, not an error); a head snapshot that is missing is an
/// error only when *no* node carries it (C `zfs_hold`'s empty
/// collection → ENOENT; a child-only snapshot is held fine); the kernel
/// check phase is all-or-nothing (`AlreadyExists`, nothing applied, the
/// error naming the first held snapshot); release classifies each node
/// and continues — a partial release succeeds silently, and an empty
/// release set reports the **last** node's error (head first):
/// not-held → `NotFound` (C ESRCH), missing snapshot →
/// `DatasetNotFound` (C ENOENT); a non-snapshot name is
/// `InvalidArgument`.
#[test]
pub(super) fn hold_release_recursive_follows_descendants() {
    let root = temp_root("eng_k5_rhold");
    let root = root.path();

    // Two-deep tree; both snapshots exist.
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("data");
        pool.create_dataset("data/b", TXG).expect("data/b");
        pool.snapshot("data", "s1", TXG).expect("snap head");
        pool.snapshot("data/b", "s1", TXG).expect("snap child");

        // The tag lands on both snapshots.
        pool.hold_recursive("tank/data@s1", "keep", TXG)
            .expect("hold -r");
        assert_eq!(pool.holds("tank/data@s1").expect("head holds").len(), 1);
        assert_eq!(pool.holds("tank/data/b@s1").expect("child holds").len(), 1);

        // Already held → `AlreadyExists` (C EEXIST, all-or-nothing).
        assert_eq!(
            pool.hold_recursive("tank/data@s1", "keep", TXG)
                .unwrap_err(),
            Error::AlreadyExists
        );
        // The EEXIST error names the first held snapshot (C
        // `zfs_hold_nvl`'s per-snapshot name).
        assert_eq!(
            pool.first_held_recursive("tank/data@s1", "keep"),
            Some("tank/data@s1".to_string())
        );

        // Release clears both.
        pool.release_recursive("tank/data@s1", "keep", TXG)
            .expect("release -r");
        assert!(pool.holds("tank/data@s1").expect("head holds").is_empty());
        assert!(pool
            .holds("tank/data/b@s1")
            .expect("child holds")
            .is_empty());

        // Not held (both nodes) → the last node's ESRCH (C: `no such
        // tag on this dataset`).
        assert_eq!(
            pool.release_recursive("tank/data@s1", "keep", TXG)
                .unwrap_err(),
            Error::NotFound
        );

        // Missing head snapshot (both nodes) / missing head dataset →
        // `DatasetNotFound` (C ENOENT / `cannot open`).
        assert_eq!(
            pool.hold_recursive("tank/data@ghost", "keep", TXG)
                .unwrap_err(),
            Error::DatasetNotFound
        );
        assert_eq!(
            pool.release_recursive("tank/data@ghost", "keep", TXG)
                .unwrap_err(),
            Error::DatasetNotFound
        );
        assert_eq!(
            pool.hold_recursive("tank/ghost@s1", "keep", TXG)
                .unwrap_err(),
            Error::DatasetNotFound
        );
        assert_eq!(
            pool.release_recursive("tank/ghost@s1", "keep", TXG)
                .unwrap_err(),
            Error::DatasetNotFound
        );

        // A non-snapshot name is refused (C `'x' is not a snapshot`).
        assert_eq!(
            pool.hold_recursive("tank/data", "keep", TXG).unwrap_err(),
            Error::InvalidArgument
        );
        assert_eq!(
            pool.release_recursive("tank/data", "keep", TXG)
                .unwrap_err(),
            Error::InvalidArgument
        );
    }

    // A descendant without the snapshot is skipped, not an error (C
    // `zfs_hold_one` / `zfs_release_one`: add each "if it exists"); the
    // head snapshot missing is fine when a descendant carries it (C
    // `zfs_hold` collects what exists — the child is held, rc0), and a
    // partial release succeeds silently when any node is held.
    let mut pool = Pool::open(root, "tank", TXG).expect("open");
    pool.create_dataset("data/c", TXG).expect("data/c"); // no @s1
    pool.hold_recursive("tank/data@s1", "again", TXG)
        .expect("hold -r (c skipped)");
    assert_eq!(pool.holds("tank/data@s1").expect("head holds").len(), 1);
    assert_eq!(pool.holds("tank/data/b@s1").expect("child holds").len(), 1);
    assert!(
        pool.dataset("tank/data/c@s1").is_none(),
        "the missing descendant snapshot is not created or held"
    );
    // Partial release: the child lacks @again — its ENOENT is recorded
    // but the head's hold releases (C: the non-empty set wins, silent).
    pool.release_recursive("tank/data@s1", "again", TXG)
        .expect("release -r (c skipped)");
    assert!(pool.holds("tank/data@s1").expect("head holds").is_empty());
    assert!(pool
        .holds("tank/data/b@s1")
        .expect("child holds")
        .is_empty());

    // A child-only snapshot: the head lacks the tag — the child is
    // held, rc0 (probed on zfs 2.4.4); the EEXIST names the child.
    pool.create_dataset("data/d", TXG).expect("data/d");
    pool.snapshot("data/d", "solo", TXG)
        .expect("snap child-only");
    pool.hold_recursive("tank/data@solo", "solo-t", TXG)
        .expect("child-only hold (C holds the child)");
    assert_eq!(pool.holds("tank/data/d@solo").expect("d holds").len(), 1);
    assert_eq!(
        pool.hold_recursive("tank/data@solo", "solo-t", TXG)
            .unwrap_err(),
        Error::AlreadyExists
    );
    assert_eq!(
        pool.first_held_recursive("tank/data@solo", "solo-t"),
        Some("tank/data/d@solo".to_string()),
        "the EEXIST names the first held snapshot (the child)"
    );
    pool.release_recursive("tank/data@solo", "solo-t", TXG)
        .expect("child-only release");
    assert!(pool.holds("tank/data/d@solo").expect("d holds").is_empty());

    // Last-error-wins discriminators: head not-held + child missing the
    // snapshot → the child's ENOENT is last (`DatasetNotFound`); a leaf
    // head not held → the leaf's ESRCH is last (`NotFound`).
    pool.snapshot("data", "headonly", TXG)
        .expect("snap head only");
    assert_eq!(
        pool.release_recursive("tank/data@headonly", "x", TXG)
            .unwrap_err(),
        Error::DatasetNotFound,
        "the child's missing snapshot is the last node's error"
    );
    pool.snapshot("data/d", "leaf", TXG).expect("snap d (leaf)");
    assert_eq!(
        pool.release_recursive("tank/data/d@leaf", "x", TXG)
            .unwrap_err(),
        Error::NotFound,
        "a leaf head that is not held is ESRCH (no such tag)"
    );
}
