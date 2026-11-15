// SPDX-License-Identifier: MIT OR Apache-2.0
//! The O12 feature-enablement on-disk effect (C `feature_enable_sync`,
//! zfeature.c:339-403): the refcount, the description, and the
//! `feature_enabled_txg` bookkeeping.

use super::*;

/// Resolve a pool-dir key (MOS object 1) to the ZAP's object id.
fn zap_obj_id(pool: &mut DslPool, key: &[u8]) -> u64 {
    pool.with_zap(TXG, NAME_ZAP_OBJ, |zap, io| zap.lookup(key, io))
        .expect("the pool dir carries the key")
}

/// Remove `guid`'s on-disk footprint — its refcount entry (in the
/// `for_read` / `for_write` ZAP its flag selects), its description, and its
/// `feature_enabled_txg` record — simulating a C-origin pool that never
/// enabled the feature, so [`DslPool::feature_enable`] takes the write path.
fn strip_feature(pool: &mut DslPool, guid: &str) {
    let for_write = POOL_FEATURES
        .iter()
        .find(|f| f.guid == guid)
        .expect("in the table")
        .for_write;
    let key = guid.as_bytes();
    let target_key: &[u8] = if for_write {
        b"features_for_write"
    } else {
        b"features_for_read"
    };
    let target = zap_obj_id(pool, target_key);
    pool.with_zap(TXG, target, |zap, io| zap.remove(key, io))
        .expect("strip the refcount");
    let desc = zap_obj_id(pool, b"feature_descriptions");
    pool.with_zap(TXG, desc, |zap, io| zap.remove(key, io))
        .expect("strip the description");
    // The enabled_txg record is absent for the five features registered
    // before `enabled_txg` — `zap.remove` errors on a missing key, which is
    // the intended no-op there (the failed close is discarded, so `sb` is
    // not refreshed for that ZAP — it is re-read fresh on the next use).
    let et = zap_obj_id(pool, b"feature_enabled_txg");
    let _ = pool.with_zap(TXG, et, |zap, io| zap.remove(key, io));
}

#[test]
pub(super) fn feature_enable_is_a_noop_when_already_enabled() {
    let mut pool = create_tank();
    // A fresh OX pool has all 47 features enabled, so the enablement is a
    // pure no-op (C: `zap_contains(zapobj, guid) == 0 → return`) for every
    // one — for_read, for_write, and a feature with dependencies.
    for guid in [
        "org.illumos:lz4_compress",
        "com.delphix:spacemap_histogram",
        "com.datto:encryption",
    ] {
        assert!(
            !pool.feature_enable(guid, TXG).expect("no-op enablement"),
            "{guid} is already enabled on a fresh OX pool"
        );
    }
    // …and the refcounts are unchanged (the no-op wrote nothing).
    let stats = pool.feature_stats(TXG).expect("feature_stats");
    assert_eq!(stats.get_u64("org.illumos:lz4_compress"), Some(1));
    assert_eq!(stats.get_u64("com.datto:encryption"), Some(0));
}

#[test]
pub(super) fn feature_enable_refuses_an_unregistered_guid() {
    let mut pool = create_tank();
    assert!(
        matches!(
            pool.feature_enable("com.example:not_a_real_feature", TXG),
            Err(Error::NotSupported)
        ),
        "an unknown feature is C's ENOTSUP (\"unsupported by kernel\")"
    );
}

#[test]
pub(super) fn feature_enable_writes_the_c_on_disk_effects() {
    let mut pool = create_tank();
    let guid = "com.delphix:bookmarks"; // for_write, not ACTIVATE_ON_ENABLE, dep: extensible_dataset
    strip_feature(&mut pool, guid);
    assert!(
        pool.feature_stats(TXG).expect("fs").get_u64(guid).is_none(),
        "stripped from its target ZAP"
    );
    // The enabled_txg refcount baseline (a fresh OX pool: 42).
    assert_eq!(
        pool.feature_stats(TXG)
            .expect("fs")
            .get_u64("com.delphix:enabled_txg"),
        Some(42)
    );

    assert!(
        pool.feature_enable(guid, TXG).expect("enablement"),
        "newly enabled"
    );

    // (f) the refcount is stamped (C `feature_sync`): 0 — bookmarks is not
    //     ACTIVATE_ON_ENABLE.
    assert_eq!(
        pool.feature_stats(TXG).expect("fs").get_u64(guid),
        Some(0),
        "refcount = 0 (not ACTIVATE_ON_ENABLE)"
    );

    // (e) the description is written back (C: NUL-terminated, `intlen = 1`).
    let desc_obj = zap_obj_id(&mut pool, b"feature_descriptions");
    let desc = pool
        .with_zap(TXG, desc_obj, |zap, io| {
            zap.lookup_bytes(guid.as_bytes(), io)
        })
        .expect("the description");
    assert_eq!(desc, "\"zfs bookmark\" command\0".as_bytes());

    // (g) the enabled_txg bookkeeping: the refcount is 42 → 43, and the
    //     `feature_enabled_txg` ZAP gains the record at the enabling txg.
    assert_eq!(
        pool.feature_stats(TXG)
            .expect("fs")
            .get_u64("com.delphix:enabled_txg"),
        Some(43),
        "the enabled_txg refcount is incremented once"
    );
    let et_obj = zap_obj_id(&mut pool, b"feature_enabled_txg");
    assert_eq!(
        pool.with_zap(TXG, et_obj, |zap, io| zap.lookup(guid.as_bytes(), io))
            .expect("the enabled_txg record"),
        TXG.to_u64()
    );
}

#[test]
pub(super) fn feature_enable_stamps_the_activate_on_enable_refcount() {
    let mut pool = create_tank();
    let guid = "org.illumos:lz4_compress"; // ACTIVATE_ON_ENABLE, for_read, no deps
    strip_feature(&mut pool, guid);
    assert!(pool.feature_enable(guid, TXG).expect("enablement"));
    // (f) the refcount = 1 (ACTIVATE_ON_ENABLE → `initial_refcount = 1`).
    assert_eq!(
        pool.feature_stats(TXG).expect("fs").get_u64(guid),
        Some(1),
        "ACTIVATE_ON_ENABLE features stamp refcount 1"
    );
}

#[test]
pub(super) fn feature_enable_enables_stripped_dependencies() {
    let mut pool = create_tank();
    // Strip `encryption` and its two dependencies — a C-origin pool missing
    // the whole chain (its other dependency, `bookmarks`, stays enabled).
    for g in [
        "com.datto:encryption",
        "com.datto:bookmark_v2",
        "com.delphix:extensible_dataset",
    ] {
        strip_feature(&mut pool, g);
    }
    assert_eq!(
        pool.feature_stats(TXG)
            .expect("fs")
            .get_u64("com.datto:encryption"),
        None
    );

    assert!(pool
        .feature_enable("com.datto:encryption", TXG)
        .expect("enable"));

    // The recursion enabled the dependencies too (each freshly enabled —
    // none is ACTIVATE_ON_ENABLE, so each stamps refcount 0); the already-
    // enabled `bookmarks` was skipped by the no-op check.
    let stats = pool.feature_stats(TXG).expect("fs");
    assert_eq!(stats.get_u64("com.datto:encryption"), Some(0));
    assert_eq!(stats.get_u64("com.datto:bookmark_v2"), Some(0));
    assert_eq!(stats.get_u64("com.delphix:extensible_dataset"), Some(0));
    // Three newly-enabled features (encryption, bookmark_v2,
    // extensible_dataset) → three enabled_txg increments (42 → 45).
    assert_eq!(stats.get_u64("com.delphix:enabled_txg"), Some(45));
    let et_obj = zap_obj_id(&mut pool, b"feature_enabled_txg");
    for g in [
        "com.datto:encryption",
        "com.datto:bookmark_v2",
        "com.delphix:extensible_dataset",
    ] {
        assert_eq!(
            pool.with_zap(TXG, et_obj, |zap, io| zap.lookup(g.as_bytes(), io))
                .expect("an enabled_txg record"),
            TXG.to_u64()
        );
    }
}
