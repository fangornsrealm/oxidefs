// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: space accounting + reservations / quotas.

use super::common::*;
use super::*;

#[test]
pub(super) fn space_willuse_boundaries_and_quota() {
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    let avail = pool.space_available();
    assert!(avail > 0);
    pool.willuse_space(root, avail)
        .expect("the exact boundary fits");
    assert!(matches!(
        pool.willuse_space(root, avail + 1),
        Err(Error::NoSpaceLeft)
    ));
    assert!(matches!(
        pool.willuse_space(999, 8),
        Err(Error::DatasetNotFound)
    ));

    // A quota is checked before the pool (C `dsl_dataset_willuse_space`).
    pool.create_dataset("a", TXG).expect("a");
    let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    pool.dataset_mut(dsobj).expect("a").dd.dd_quota = 4096;
    pool.willuse_space(dsobj, 4096)
        .expect("the quota boundary fits");
    assert!(matches!(
        pool.willuse_space(dsobj, 4097),
        Err(Error::QuotaExceeded)
    ));
}

#[test]
pub(super) fn diduse_undirty_balances_and_sync_clears_dirty() {
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    pool.diduse_space(root, 1024);
    assert_eq!(pool.dirty_space_used(), 1024);
    assert_eq!(pool.space_available(), pool.free_space() - 1024);
    // The dataset's accounting moved with the block birth.
    assert_eq!(pool.dataset(root).expect("root").prop_used(), 1024);
    pool.undirty_space(1024);
    assert_eq!(pool.dirty_space_used(), 0);
    assert_eq!(pool.space_available(), pool.free_space());
    pool.diduse_space(root, 512);
    pool.sync(TXG).expect("sync");
    assert_eq!(pool.dirty_space_used(), 0);
    assert_eq!(pool.last_sync_txg(), TXG);
}

#[test]
pub(super) fn diduse_block_head_charges_own_head_and_refer() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    // A fresh head has no used space (the dataset record charge lives in
    // the pool's `used_space`, not the head's `dd_used_bytes`).
    assert_eq!(pool.dataset(dsobj).expect("a").prop_used(), 0);

    pool.diduse_block(dsobj, 4096, 8192);

    let a = pool.dataset(dsobj).expect("a");
    assert_eq!(a.prop_refer(), 4096, "referenced grew by the on-disk size");
    assert_eq!(
        a.ds.ds_uncompressed_bytes, 8192,
        "uncompressed grew by the logical size"
    );
    assert_eq!(a.prop_used(), 4096, "the head's own used grew");
    assert_eq!(
        a.dd.dd_used_breakdown[DD_USED_HEAD], 4096,
        "charged to the HEAD slot"
    );
    assert_eq!(a.blocks_born(), 4096, "the born counter moved");
    assert_eq!(pool.dirty_space_used(), 4096, "the pool's dirty space grew");
}

#[test]
pub(super) fn diduse_block_clone_charges_own_head() {
    let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
    let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
    let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
    let dirty_before = pool.dirty_space_used();
    assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_refer(), 0);

    pool.diduse_block(clone_dsobj, 4096, 8192);

    // C model (`dsl_dataset_apply_deltas`): the clone's born block
    // charges the *clone's own* dir; the origin head is untouched
    // (its `usedrefreserv` is only ever charged by
    // `set refreservation` / snapshot / clone-swap, which the MVP
    // does not model).
    let clone = pool.dataset(clone_dsobj).expect("clone");
    assert_eq!(clone.prop_refer(), 4096, "the clone's referenced grew");
    assert_eq!(
        clone.ds.ds_uncompressed_bytes, 8192,
        "the clone's uncompressed grew"
    );
    assert_eq!(clone.prop_used(), 4096, "the clone's own used grew");
    assert_eq!(
        clone.dd.dd_used_breakdown[DD_USED_HEAD], 4096,
        "charged to the clone's HEAD slot"
    );

    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        head.prop_used(),
        head_used_before,
        "the origin head's used is untouched"
    );
    assert_eq!(
        head.prop_usedrefreserv(),
        head_refr_before,
        "the origin head's usedrefreserv is untouched"
    );
    assert_eq!(
        pool.dirty_space_used(),
        dirty_before + 4096,
        "the pool's dirty space grew"
    );
}

#[test]
pub(super) fn unduse_block_unique_releases_the_charged_slot() {
    // Head: the block's space leaves the own `DD_USED_HEAD` slot.
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    pool.diduse_block(dsobj, 4096, 4096);
    assert_eq!(pool.dataset(dsobj).expect("a").prop_refer(), 4096);
    assert_eq!(pool.dataset(dsobj).expect("a").prop_used(), 4096);
    assert_eq!(pool.dirty_space_used(), 4096);

    pool.unduse_block(dsobj, 4096, 4096, false);
    assert_eq!(
        pool.dataset(dsobj).expect("a").prop_refer(),
        0,
        "referenced back"
    );
    assert_eq!(
        pool.dataset(dsobj).expect("a").prop_used(),
        0,
        "the head's used released"
    );
    assert_eq!(
        pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_HEAD],
        0
    );
    assert_eq!(pool.dirty_space_used(), 0, "the pool's dirty space cleared");

    // Clone: the block's space leaves the clone's own `DD_USED_HEAD`
    // (C model — the origin head is never touched by a clone's block).
    let (mut pool, head_dsobj, _snap, clone_dsobj) = clone_setup();
    let head_used_before = pool.dataset(head_dsobj).expect("a").prop_used();
    let head_refr_before = pool.dataset(head_dsobj).expect("a").prop_usedrefreserv();
    pool.diduse_block(clone_dsobj, 4096, 4096);
    assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_refer(), 4096);
    assert_eq!(pool.dataset(clone_dsobj).expect("clone").prop_used(), 4096);

    pool.unduse_block(clone_dsobj, 4096, 4096, false);
    assert_eq!(
        pool.dataset(clone_dsobj).expect("clone").prop_refer(),
        0,
        "the clone's referenced back"
    );
    assert_eq!(
        pool.dataset(clone_dsobj).expect("clone").prop_used(),
        0,
        "the clone's own used released"
    );
    assert_eq!(
        pool.dataset(clone_dsobj)
            .expect("clone")
            .dd
            .dd_used_breakdown[DD_USED_HEAD],
        0
    );
    assert_eq!(
        pool.dataset(head_dsobj).expect("a").prop_used(),
        head_used_before,
        "the origin head's used untouched"
    );
    assert_eq!(
        pool.dataset(head_dsobj).expect("a").prop_usedrefreserv(),
        head_refr_before,
        "the origin head's usedrefreserv untouched"
    );
}

#[test]
pub(super) fn remap_block_moves_used_head_to_snap_without_releasing_space() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    pool.diduse_block(dsobj, 4096, 4096);
    assert_eq!(
        pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_HEAD],
        4096
    );
    assert_eq!(
        pool.dataset(dsobj).expect("a").dd.dd_used_breakdown[DD_USED_SNAP],
        0
    );
    let dirty_before = pool.dirty_space_used();

    // The block's space was unique to `a`; now a snapshot references it —
    // the dir's accounting moves `DD_USED_HEAD` → `DD_USED_SNAP` and the
    // dataset's referenced drops, but the pool's used space does not.
    pool.remap_block(dsobj, 4096, 4096);

    let a = pool.dataset(dsobj).expect("a");
    assert_eq!(
        a.dd.dd_used_breakdown[DD_USED_HEAD], 0,
        "the HEAD slot released"
    );
    assert_eq!(
        a.dd.dd_used_breakdown[DD_USED_SNAP], 4096,
        "the SNAP slot gained"
    );
    assert_eq!(
        a.prop_used(),
        4096,
        "dd_used_bytes unchanged (still referenced)"
    );
    assert_eq!(a.prop_refer(), 0, "referenced dropped (now shared)");
    assert_eq!(a.blocks_remapped(), 4096, "the remapped counter moved");
    assert_eq!(
        pool.dirty_space_used(),
        dirty_before,
        "no dirty delta (the space is still used)"
    );
}

#[test]
pub(super) fn dataset_reservation_holds_pool_space() {
    use crate::dsl::prop::prop_set_reservation;
    let mut pool = make_pool();
    pool.create_dataset("data2", TXG).expect("create the child");
    let dsobj = pool.dataset_by_name("tank/data2").expect("dataset").dsobj;
    let avail0 = pool.space_available();
    // C `dsl_dataset_set_reservation`: the reservation stays charged
    // against the pool's available space.
    prop_set_reservation(&mut pool, dsobj, 1 << 20, TXG).expect("set 1 MiB");
    assert_eq!(pool.reservations_used(), 1 << 20);
    assert_eq!(pool.space_available(), avail0 - (1 << 20));
    // The C ENOSPC gate: a value past the available space is refused
    // (the old hold is already charged, so a raise needs the delta).
    let over = pool.space_available() + (1 << 20);
    assert!(
        matches!(
            prop_set_reservation(&mut pool, dsobj, over, TXG),
            Err(Error::NoSpaceLeft)
        ),
        "a reservation the pool cannot hold is refused"
    );
    // The record is stored locally (C `zfs get reservation` → `local`).
    let ds = pool.dataset(dsobj).expect("dataset");
    assert_eq!(
        ds.props.get("reservation").expect("reservation"),
        DslPropValue::Int(1 << 20)
    );
    assert!(matches!(
        ds.props.record("reservation").expect("record").source,
        crate::dsl::prop::DslPropSource::Local
    ));
    // The C `none` (0) releases the hold back to the pool.
    prop_set_reservation(&mut pool, dsobj, 0, TXG).expect("release");
    assert_eq!(pool.reservations_used(), 0);
    assert_eq!(pool.space_available(), avail0);
}

#[test]
pub(super) fn dataset_reservation_survives_a_reopen() {
    use crate::dsl::prop::prop_set_reservation;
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
    pool.create_dataset("data2", TXG).expect("create the child");
    let dsobj = pool.dataset_by_name("tank/data2").expect("dataset").dsobj;
    prop_set_reservation(&mut pool, dsobj, 1 << 20, TXG).expect("set 1 MiB");
    let avail_held = pool.space_available();
    let _sb = pool.close();
    let pool2 = DslPool::open(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        TXG,
        entropy(),
    )
    .expect("open");
    let ds2 = pool2
        .dataset_by_name("tank/data2")
        .expect("the dataset survives a reopen");
    assert_eq!(ds2.dsobj, dsobj);
    assert_eq!(
        ds2.props.get("reservation").expect("reservation"),
        DslPropValue::Int(1 << 20)
    );
    // The hold is charged on the reopened pool too (C: the reservation
    // is a durable dnode field, not a process-local hold).
    assert_eq!(pool2.reservations_used(), 1 << 20);
    assert_eq!(pool2.space_available(), avail_held);
}

// -- available-space reporting (C `dsl_get_available`) ------------------

#[test]
pub(super) fn slop_floors_at_half_the_pool_on_small_pools() {
    let pool = make_pool();
    // The total space is the allocator's whole capacity (C
    // `spa_get_dspace`): free + used (the legacy layout keeps a
    // 1 MiB head, so this is the vdev size minus it).
    let total = pool.pool_total_space();
    assert!(total > 0);
    // C `spa_get_slop_space`: on a pool this small the `space >> 5`
    // term (256 KiB) loses to the floor `MIN(space / 2, 128 MiB)` —
    // the slop is HALF THE POOL, which is why a fresh C pool reports
    // `zfs list AVAIL` ≈ size/2.
    assert_eq!(pool.slop_space(), total / 2);
    // So the display base (C `dsl_pool_adjustedsize(NORMAL)`) is the
    // other half.
    assert_eq!(pool.pool_available_base(), total / 2);
}

#[test]
pub(super) fn available_root_is_pool_base_minus_root_used() {
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    let root_used = pool.dataset(root).expect("root").dd.dd_used_bytes;
    // C `dsl_dir_space_available` at the pool root: `quota` is capped
    // by the pool's adjusted size, so `available = base - used`.
    assert_eq!(
        pool.dataset_available(root),
        pool.pool_available_base() - root_used,
        "the root's available is the pool base minus its used"
    );
    // A quota-less child reports the parent's walk (the
    // `MIN(parentspace, quota - used)` with the unbounded quota —
    // the parent's space is the binding side here).
    pool.create_dataset("a", TXG).expect("a");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    assert_eq!(
        pool.dataset_available(a),
        pool.dataset_available(root),
        "a quota-less child walks up to its parent's space"
    );
}

#[test]
pub(super) fn child_available_bounded_by_parent_walk() {
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    pool.create_dataset("a", TXG).expect("a");
    pool.create_dataset("a/b", TXG).expect("a/b");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let b = pool.dataset_by_name("tank/a/b").expect("a/b").dsobj;
    let walk = pool
        .pool_available_base()
        .saturating_sub(pool.dataset(root).expect("root").dd.dd_used_bytes);
    // No quota anywhere: the whole chain reports the pool-root walk.
    assert_eq!(
        pool.dataset_available(a),
        walk,
        "a walks up to the pool base"
    );
    assert_eq!(pool.dataset_available(b), walk, "b walks up through a");
    // A quota on a bounds every level at and below it (C
    // `dsl_dir_set_quota` → `dd_quota`): b's `parentspace` is a's
    // bounded space.
    let q: u64 = 1 << 20;
    pool.dataset_mut(a).expect("a").dd.dd_quota = q;
    let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
    assert_eq!(
        pool.dataset_available(a),
        q - a_used,
        "a is capped at quota - used"
    );
    assert!(
        pool.dataset_available(a) < walk,
        "the quota binds below the pool walk"
    );
    assert_eq!(
        pool.dataset_available(b),
        pool.dataset_available(a),
        "b inherits a's bounded space"
    );
}

#[test]
pub(super) fn reservation_rollup_raises_parent_used_and_caps_available() {
    use crate::dsl::prop::prop_set_reservation;
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    pool.create_dataset("a", TXG).expect("a");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
    let used0 = pool.dataset(root).expect("root").dd.dd_used_bytes;
    let avail0 = pool.dataset_available(root);
    let a_avail0 = pool.dataset_available(a);
    const HOLD: u64 = 1 << 20;

    prop_set_reservation(&mut pool, a, HOLD, TXG).expect("set 1 MiB");

    // C `dsl_dir_set_reservation_sync_impl`'s delta: `MAX(used, new) -
    // MAX(used, old)` — the hold covers the used space, so the parent
    // takes `HOLD - a_used`.
    let delta = HOLD - a_used;
    let root_dd = &pool.dataset(root).expect("root").dd;
    assert_eq!(
        root_dd.dd_used_bytes,
        used0 + delta,
        "the rollup charges the parent's used"
    );
    assert_eq!(
        root_dd.dd_used_breakdown[DD_USED_CHILD_RSRV], delta,
        "the class is DD_USED_CHILD_RSRV"
    );
    // The C `ZFS_DEBUG` sum invariant: `dd_used_bytes == Σ breakdown`.
    assert_eq!(
        root_dd.dd_used_bytes,
        root_dd.dd_used_breakdown.iter().sum::<u64>(),
        "the breakdown sums to the used space"
    );
    assert_eq!(
        pool.dataset_available(root),
        avail0 - delta,
        "the same hold out of the root's available"
    );
    // The child's own available is UNCHANGED: its hold's excess over
    // the used space comes straight back as headroom (C
    // `dsl_dir_space_available`'s `dd_reserved` branch), exactly
    // offsetting the rollup.
    assert_eq!(
        pool.dataset_available(a),
        a_avail0,
        "the child's own hold is headroom, not a loss"
    );
    assert_eq!(pool.dataset(a).expect("a").dd.dd_reserved, HOLD);

    // `none` (0) rolls the hold back (C: the negative delta).
    prop_set_reservation(&mut pool, a, 0, TXG).expect("release");
    assert_eq!(
        pool.dataset(root).expect("root").dd.dd_used_bytes,
        used0,
        "the release restores the parent's used"
    );
    assert_eq!(
        pool.dataset_available(root),
        avail0,
        "the release restores the root's available"
    );
    assert_eq!(pool.dataset(a).expect("a").dd.dd_reserved, 0);
}

#[test]
pub(super) fn refreservation_rollup_and_headroom() {
    use crate::dsl::prop::prop_set_refreservation;
    let mut pool = make_pool();
    let root = pool.root_dsobj();
    pool.create_dataset("a", TXG).expect("a");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let unique = pool.dataset(a).expect("a").ds.ds_referenced_bytes;
    let a_used0 = pool.dataset(a).expect("a").dd.dd_used_bytes;
    let root_used0 = pool.dataset(root).expect("root").dd.dd_used_bytes;
    let a_avail0 = pool.dataset_available(a);
    const HOLD: u64 = 1 << 20;

    prop_set_refreservation(&mut pool, a, HOLD, TXG).expect("set 1 MiB");

    // C `dsl_dataset_set_refreservation_sync_impl`'s delta: `MAX(0,
    // new - unique) - MAX(0, old - unique)` — charged to the
    // dataset's OWN dir (the `usedrefreserv` class) and rolled up.
    let delta = (i128::from(HOLD) - i128::from(unique)).max(0) as u64;
    let a_dd = &pool.dataset(a).expect("a").dd;
    assert_eq!(
        a_dd.dd_used_breakdown[DD_USED_REFRSRV], delta,
        "the class is DD_USED_REFRSRV"
    );
    assert_eq!(
        a_dd.dd_used_bytes,
        a_used0 + delta,
        "the hold is charged to the dataset's own used (C usedrefreserv)"
    );
    assert_eq!(
        pool.dataset(root).expect("root").dd.dd_used_bytes,
        root_used0 + delta,
        "and rolled up into the parent"
    );
    // Net effect on the child's own available: unchanged — the rollup
    // is exactly offset by the `dsl_get_available` headroom (the
    // hold's excess over the unique space).
    assert_eq!(
        pool.dataset_available(a),
        a_avail0,
        "refreservation is headroom, not a loss"
    );

    // `none` (0) releases: the negative delta unwinds own + parent.
    prop_set_refreservation(&mut pool, a, 0, TXG).expect("release");
    assert_eq!(
        pool.dataset(a).expect("a").dd.dd_used_bytes,
        a_used0,
        "the release restores the dataset's used"
    );
    assert_eq!(
        pool.dataset(root).expect("root").dd.dd_used_bytes,
        root_used0,
        "and the parent's"
    );
}

#[test]
pub(super) fn refquota_caps_available() {
    use crate::dsl::prop::prop_set;
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let walk = pool.dataset_available(a);
    // C `dsl_get_available`: a non-zero `refquota` caps the available
    // at `refquota - referenced` (0 once the referenced space reaches
    // the cap).
    const CAP: u64 = 1 << 20;
    prop_set(&mut pool, a, "refquota", DslPropValue::Int(CAP), TXG).expect("set refquota");
    assert_eq!(
        pool.dataset_available(a),
        CAP,
        "referenced is 0 — the cap is the full refquota"
    );
    assert!(
        pool.dataset_available(a) < walk,
        "the cap binds below the walk"
    );
    // Exhaustion: referenced space past the cap → 0.
    pool.dataset_mut(a).expect("a").ds.ds_referenced_bytes = CAP + 4096;
    assert_eq!(
        pool.dataset_available(a),
        0,
        "an exhausted refquota leaves no space"
    );
}

#[test]
pub(super) fn quota_caps_the_dir_walk() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    // Charge used space (C `dsl_dataset_diduse_space`) so the
    // quota-exhaustion branch is reachable (a fresh dataset's dir is
    // zero-used).
    pool.diduse_space(a, 8192);
    let a_used = pool.dataset(a).expect("a").dd.dd_used_bytes;
    assert_eq!(a_used, 8192);
    // C `dsl_dir_set_quota` → `dd_quota`: the dir walk caps the
    // dataset at `quota - used`.
    let q: u64 = 1 << 20;
    pool.dataset_mut(a).expect("a").dd.dd_quota = q;
    assert_eq!(
        pool.dataset_available(a),
        q - a_used,
        "a quota caps the walk at quota - used"
    );
    // C `dsl_dir_space_available`: `used > quota → 0`.
    pool.dataset_mut(a).expect("a").dd.dd_quota = 4096; // below a_used
    assert_eq!(
        pool.dataset_available(a),
        0,
        "past the quota, the walk is 0"
    );
}

#[test]
pub(super) fn reservation_rollup_survives_a_reopen() {
    use crate::dsl::prop::prop_set_reservation;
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
    pool.create_dataset("a", TXG).expect("a");
    let root = pool.root_dsobj();
    let a = pool.dataset_by_name("tank/a").expect("a").dsobj;
    prop_set_reservation(&mut pool, a, 1 << 20, TXG).expect("set 1 MiB");
    let used_held = pool.dataset(root).expect("root").dd.dd_used_bytes;
    let avail_held = pool.dataset_available(root);
    let _sb = pool.close();
    let pool2 = DslPool::open(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        TXG,
        entropy(),
    )
    .expect("open");
    // The rollup is a dir-record fact (`dd_used_bytes` + the
    // `DD_USED_CHILD_RSRV` breakdown class), so it survives the
    // reopen: the root's used and available still reflect the hold.
    let dd = &pool2.dataset(root).expect("root").dd;
    assert_eq!(dd.dd_used_bytes, used_held, "the rollup survives a reopen");
    assert!(
        dd.dd_used_breakdown[DD_USED_CHILD_RSRV] > 0,
        "the DD_USED_CHILD_RSRV class carries the hold"
    );
    assert_eq!(
        pool2.dataset_available(root),
        avail_held,
        "the available still reflects the hold"
    );
}

// -- P3.2 (99.08): space-map invariant — C-replay safety after free+sync --
//
// After OX's free+sync (the O11 destroy path) on an A→B-imported pool, every
// non-zero metaslab's space map must remain a valid C delta log (99.08 §2
// P3.2): C's `space_map_load_length(SM_FREE)` replay passes (every ALLOC run
// inside the all-FREE base), `smp_alloc` consistent with the body, the ALLOC
// runs sorted + non-overlapping (no double-charge), and the body free of
// FREE entries (the on-disk form is a delta log over an all-FREE base — free
// space is implicit; a FREE entry would trip C's `space_map_load_callback`
// VERIFY, the kernel-wedge class 99.08 hunts). The decode seam is the same
// `fetch_space_maps` + `verify_c_replay_map` loads C's `space_map_open`
// performs (dsl/pool/croot.rs) — what a `zpool import` would replay.

#[test]
pub(super) fn destroy_free_sync_keeps_space_maps_c_replayable() {
    // The 8 MiB `VDEV` leaves no free AVAIL after the pool's own metadata
    // (see `c_props_zap_loads_mountpoint_refquota_and_sources`), so the
    // dataset create below needs the larger pool.
    const BIG_VDEV: u64 = 64 << 20;
    let mem = Arc::new(Mutex::new(vec![0u8; BIG_VDEV as usize]));
    let (mut pool, _root) = new_layout_pool_of(mem.clone(), BIG_VDEV);
    // Materialize the space maps + `metaslab_array` **before** the dataset
    // create (C's create sync does this): a post-create allocation
    // (`create_dataset`) opens a fresh MOS whose `next_object` cursor is the
    // max *persisted* object id, so an unmaterialized (deferred-to-sync)
    // space-map slot would be re-handed to the dataset's objects — an id
    // collision. Syncing first persists the canonical ids, so the dataset
    // allocates past them (C order: create sync → `zfs create`).
    pool.sync(TXG)
        .expect("create sync (materialize the space maps)");
    pool.create_dataset("data", TXG)
        .expect("create the dataset");
    pool.sync(TXG)
        .expect("sync (capture the dataset's allocations)");
    let root = pool.last_mos_root().expect("the MOS root");
    let ms_array = pool.metaslab_array_obj().expect("a metaslab array object");

    // A→B import (fresh ARC — the C-side view of the durable state).
    let mut pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        root,
        BIG_VDEV,
        Some(ASHIFT),
        None,
        Some(ms_array),
        None,
        entropy(),
    )
    .expect("open_from_c_root");
    pool2
        .restore_mos_offsets(root, TXG)
        .expect("restore the C-MOS offsets");

    // Decode one state's maps per metaslab index (the C `space_map_open`
    // loads: metaslab array body → each non-zero map's bonus + body) and
    // verify them under C's replay invariants.
    let ms_shift = metaslab_shift_for(BIG_VDEV).clamp(MS_SHIFT_MIN, MS_SHIFT_MAX);
    let snap =
        |sb: &DmuSuperblock, pool_arc: &ArcCache, exec: &DslExecutor| -> Vec<Option<VerifiedMap>> {
            let mut mos =
                Objset::open(sb.clone(), pool_arc, MOS_OBJSET_ID, TXG, exec).expect("the MOS");
            let body = mos
                .read(ms_array, 0, TXG, pool_arc, exec)
                .expect("the metaslab array body");
            let mut entries = array_from_bytes(&body).expect("decode the metaslab array");
            // The real metaslab count (`vdev_asize >> vdev_ms_shift`); the
            // block-padded body carries extra zero entries beyond it.
            let count = (BIG_VDEV >> ms_shift).max(1) as usize;
            if entries.len() < count {
                entries.resize(count, 0);
            } else {
                entries.truncate(count);
            }
            let fetched = fetch_space_maps(sb.clone(), pool_arc, exec, TXG, &entries)
                .expect("fetch the space maps");
            let present: Vec<&(SpaceMapPhys, Vec<u8>)> = fetched.values().collect();
            let ashift = resolve_ashift(Some(ASHIFT), &present);
            entries
                .iter()
                .map(|&o| {
                    fetched
                        .get(&o)
                        .map(|(phys, body)| verify_c_replay_map(phys, body, ashift, ms_shift))
                })
                .collect()
        };

    let pre = snap(&pool2.sb, &pool2.arc, &pool2.exec);
    assert!(
        pre.iter().any(|m| m.is_some()),
        "the fresh pool carries at least one space map"
    );

    // The O11 destroy path: OX's free + sync on the imported pool.
    pool2
        .destroy_dataset("data", TXG, false, false)
        .expect("destroy the dataset");
    pool2.sync(TXG).expect("sync (flush the space-map FREEs)");
    let new_root = pool2.last_mos_root().expect("a refreshed MOS root");

    // The bar: a fresh import of the durable state (a fresh ARC — the
    // `zpool import` C would perform) replays every map cleanly.
    let pool3 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        new_root,
        BIG_VDEV,
        Some(ASHIFT),
        None,
        Some(ms_array),
        None,
        entropy(),
    )
    .expect("open_from_c_root (the C re-import survives the OX free+sync)");

    let post = snap(&pool3.sb, &pool3.arc, &pool3.exec);
    assert_eq!(post.len(), pre.len(), "the metaslab count is unchanged");

    // Zero/non-zero metaslab slots must not drift between the states.
    for (i, (pre_m, post_m)) in pre.iter().zip(post.iter()).enumerate() {
        assert_eq!(
            pre_m.is_some(),
            post_m.is_some(),
            "ms {i}: zero/non-zero metaslab drift"
        );
    }

    // Both states must be valid C delta logs: the pre-state is the A→B
    // import's view, the post-state is what the C re-import replays.
    for (tag, maps) in [("pre", &pre), ("post", &post)] {
        for (i, m) in maps.iter().enumerate() {
            let Some(map) = m else {
                continue;
            };
            // C's `space_map_load_length(SM_FREE)` replay passes: every
            // ALLOC was fully inside the free space when applied (a
            // violation is the kernel-wedge class 99.08 hunts).
            assert!(map.replay_ok, "{tag} ms {i}: the SM_FREE replay passes");
            // `smp_alloc` (C's `SM_ALLOC` length counter) agrees with the body.
            assert!(
                map.smp_alloc_consistent,
                "{tag} ms {i}: smp_alloc consistent with the body"
            );
            // The ALLOC runs are sorted + non-overlapping (no double-charge:
            // two overlapping ALLOC runs would make C's `smp_nalloc` diverge
            // from the range tree on load).
            assert!(
                map.alloc_sorted_disjoint,
                "{tag} ms {i}: ALLOC runs sorted + non-overlapping"
            );
            // The body carries no FREE entries: the on-disk form is C's
            // delta log over an all-FREE base (free space is implicit), and
            // a FREE entry would trip C's `space_map_load_callback` VERIFY
            // (the kernel-wedge class).
            assert!(
                map.free_runs.is_empty(),
                "{tag} ms {i}: no FREE entries in the body"
            );
        }
    }
}
