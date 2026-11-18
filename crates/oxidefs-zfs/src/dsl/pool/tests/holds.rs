// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: user holds / releases.

use super::common::*;
use super::*;

#[test]
pub(super) fn release_clears_persisted_hold() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
        TXG,
    )
    .expect("create");
    pool.create_dataset("a", TXG).expect("create a");
    let dsobj = pool.dataset_by_name("tank/a").expect("tank/a").dsobj;
    user_hold(&mut pool, dsobj, "h", 123, TXG).expect("hold");
    let _sb = pool.close();

    // Reopen: the hold persists and destroy is EBUSY.
    let mut pool2 = DslPool::open(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        entropy(),
    )
    .expect("open");
    assert_eq!(user_get_holds(&pool2, dsobj).expect("holds").len(), 1);
    assert!(
        matches!(
            pool2.destroy_dataset("tank/a", TXG, false, false),
            Err(Error::TemporarilyUnavailable)
        ),
        "a held dataset is busy"
    );
    user_release(&mut pool2, dsobj, "h", TXG).expect("release");
    let _sb = pool2.close();

    // Reopen: the release persisted, so destroy now succeeds.
    let mut pool3 = DslPool::open(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        TXG,
        entropy(),
    )
    .expect("open");
    assert!(
        user_get_holds(&pool3, dsobj).expect("holds").is_empty(),
        "the release must persist across a reopen"
    );
    pool3
        .destroy_dataset("tank/a", TXG, false, false)
        .expect("destroy after release");
}

// -- K5 §8 D12/D13 — recursive hold / release (_many verbs) ----------

/// D17 — tag validation: non-empty, no `.` prefix, within the on-disk
/// width (C `MAXNAMELEN` = 255; a wider tag is E2BIG → `TagTooLong`).
#[test]
pub(super) fn validate_hold_tag_rejects_reserved_and_oversized() {
    assert!(validate_hold_tag("x").is_ok());
    assert!(validate_hold_tag("x.y-z_9").is_ok());
    assert!(matches!(validate_hold_tag(""), Err(Error::InvalidArgument)));
    assert!(matches!(
        validate_hold_tag(".x"),
        Err(Error::InvalidArgument)
    ));
    // 256 bytes is one past MAXNAMELEN → E2BIG (`TagTooLong`), a distinct
    // errno class from the `.`/empty `InvalidArgument` (C `EZFS_TAGTOOLONG`
    // renders `tag too long`).
    assert!(matches!(
        validate_hold_tag(&"a".repeat(256)),
        Err(Error::TagTooLong)
    ));
    // 255 is the width itself — accepted.
    assert!(validate_hold_tag(&"a".repeat(255)).is_ok());
}

/// D12 — `user_hold_many`: first-error-wins, head first (the head is the
/// first entry); the later entries are untouched when the head fails.
#[test]
pub(super) fn user_hold_many_first_error_wins_head_first() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("create a");
    pool.create_dataset("b", TXG).expect("create b");
    let a = pool.dataset_by_name("tank/a").expect("tank/a").dsobj;
    let b = pool.dataset_by_name("tank/b").expect("tank/b").dsobj;
    user_hold(&mut pool, a, "t", 1, TXG).expect("pre-hold a");

    // The head (first entry) is already held → `AlreadyExists` wins, and
    // the later entry (`b`) must not have been modified.
    let err = user_hold_many(&mut pool, &[a, b], "t", 2, TXG).unwrap_err();
    assert_eq!(err, Error::AlreadyExists);
    assert!(
        user_get_holds(&pool, b).expect("b holds").is_empty(),
        "first-error-wins: the later entry is untouched"
    );

    // A fresh tag lands on both.
    user_hold_many(&mut pool, &[a, b], "u", 3, TXG).expect("hold both");
    assert_eq!(user_get_holds(&pool, a).expect("a holds").len(), 2);
    assert_eq!(user_get_holds(&pool, b).expect("b holds").len(), 1);
}

/// D13 — `user_release_many`: each node is classified (missing snapshot
/// → `DatasetNotFound`, not held → `NotFound`, held → released) and the
/// iteration continues (C `zfs_release_one`); a non-empty release set
/// releases all — silent, even when other nodes erred; an empty release
/// set reports the **last** node's error (head first): not held →
/// `NotFound` (C ESRCH), missing snapshot → `DatasetNotFound` (C
/// ENOENT). No tag validation — a dot-tag is a plain (unheld) name (C
/// `zfs_release` has no `.`-reserved check; that is hold-only).
#[test]
pub(super) fn user_release_many_partial_and_last_error_wins() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("create a");
    pool.create_dataset("a/b", TXG).expect("create a/b");
    pool.snapshot("a", "s", TXG).expect("snap head");
    pool.snapshot("a/b", "s", TXG).expect("snap child");
    let head = pool.dataset_by_name("tank/a@s").expect("tank/a@s").dsobj;
    let child = pool
        .dataset_by_name("tank/a/b@s")
        .expect("tank/a/b@s")
        .dsobj;

    // 1. Partial release: the head is held, the child is not → the head
    //    releases silently, the child is untouched.
    user_hold(&mut pool, head, "t", 1, TXG).expect("hold head");
    user_release_many(&mut pool, "a", "s", "t", TXG).expect("partial release");
    assert!(
        user_get_holds(&pool, head).expect("head holds").is_empty(),
        "the held node is released"
    );
    assert!(
        user_get_holds(&pool, child)
            .expect("child holds")
            .is_empty(),
        "the unheld node is untouched"
    );

    // 2. Empty release set, both nodes present but not held → the last
    //    node's ESRCH.
    assert_eq!(
        user_release_many(&mut pool, "a", "s", "t", TXG),
        Err(Error::NotFound)
    );
    // A dot-tag is not validated on the release side — the same ESRCH.
    assert_eq!(
        user_release_many(&mut pool, "a", "s", ".x", TXG),
        Err(Error::NotFound)
    );

    // 3. Empty release set, the child lacks the snapshot → the child's
    //    ENOENT is the last node's error.
    pool.create_dataset("c", TXG).expect("create c");
    pool.create_dataset("c/d", TXG).expect("create c/d");
    pool.snapshot("c", "s", TXG).expect("snap c (head only)");
    assert_eq!(
        user_release_many(&mut pool, "c", "s", "t", TXG),
        Err(Error::DatasetNotFound)
    );

    // 4. A missing head is `DatasetNotFound`.
    assert_eq!(
        user_release_many(&mut pool, "nope", "s", "t", TXG),
        Err(Error::DatasetNotFound)
    );
}

// -- volumes (Layer 9, PLAN §4.5) --------------------------------------
