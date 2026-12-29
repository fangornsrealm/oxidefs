// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: snapshots.

use super::common::*;
use super::*;

#[test]
pub(super) fn snapshot_create_charges_head_and_links_the_chain() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let free_before = pool.free_space();
    assert_eq!(
        pool.dataset(head_dsobj).expect("a").prop_used(),
        0,
        "a fresh head has no used space"
    );

    let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
    assert_ne!(s1, head_dsobj);

    // The head: the charge under `DD_USED_SNAP` (refer + 512K), the
    // chain advance, the snap-name entry, the child count.
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        head.prop_used(),
        DSL_DATASET_SPACE,
        "head used == refer + 512K"
    );
    assert_eq!(
        head.prop_refer(),
        0,
        "the snapshot adds no referenced bytes"
    );
    assert_eq!(
        head.dd.dd_used_breakdown[DD_USED_SNAP], DSL_DATASET_SPACE,
        "the charge is under DD_USED_SNAP"
    );
    assert_eq!(
        head.ds.ds_next_snap_obj, s1,
        "the head's chain advances to the new record"
    );
    assert_eq!(head.ds.ds_num_children, 1, "the head counts its snapshot");
    assert_eq!(head.snap_lookup("s1"), Some(s1));

    // The snapshot: its own record's charge under `DD_USED_HEAD`, zero
    // referenced (all shared with the head), the chain link at the
    // head's (empty) position. (`prop_used()` on a snapshot follows C
    // `dsl_get_used` — `ds_unique_bytes`, which is 0 here — so the
    // accounting is asserted on the dir record directly.)
    let snap = pool.dataset(s1).expect("the snapshot");
    assert_eq!(snap.name, "tank/a@s1");
    assert_eq!(
        snap.dd.dd_used_bytes, DSL_DATASET_SPACE,
        "the snapshot's own record"
    );
    assert_eq!(
        snap.prop_refer(),
        0,
        "a snapshot shares all data with the head"
    );
    assert_eq!(
        snap.ds.ds_prev_snap_obj, 0,
        "the head had no previous snapshot"
    );
    assert_eq!(snap.ds.ds_prev_snap_txg, 0);
    assert_eq!(snap.ds.ds_next_snap_obj, 0, "the head had no next snapshot");
    assert_eq!(snap.ds.ds_creation_txg, TXG.to_u64());

    // Resolvable by `@` name — both the in-memory map and the name ZAP.
    assert_eq!(pool.dataset_by_name("tank/a@s1").expect("@ name").dsobj, s1);
    assert_eq!(
        pool.name_lookup("tank/a@s1", TXG).expect("name map"),
        Some(s1),
        "the name ZAP carries the snapshot"
    );

    // The pool's free space: exactly one record object's worth.
    assert_eq!(free_before - pool.free_space(), DSL_DATASET_SPACE);

    // A second snapshot: the chain is newest-first — the head points to
    // the new one, which links to the old one.
    let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        head.ds.ds_next_snap_obj, s2,
        "the head's chain: newest first"
    );
    assert_eq!(head.ds.ds_num_children, 2);
    assert_eq!(
        pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
        s1,
        "s2 links to the previous snapshot"
    );
    assert_eq!(head.prop_used(), 2 * DSL_DATASET_SPACE, "both charges");
    assert_eq!(free_before - pool.free_space(), 2 * DSL_DATASET_SPACE);
}

#[test]
pub(super) fn snapshot_rejects_bad_tags_existing_and_snapshot_heads() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    pool.snapshot("a", "s1", TXG).expect("s1");

    // Already exists (C `zfs snapshot` → `EEXIST`).
    assert!(matches!(
        pool.snapshot("a", "s1", TXG),
        Err(Error::AlreadyExists)
    ));
    // Malformed tags.
    for tag in ["", "x/y", "a@b", "*"] {
        assert!(
            matches!(pool.snapshot("a", tag, TXG), Err(Error::InvalidArgument)),
            "tag {tag:?} must be rejected"
        );
    }
    // A snapshot of a snapshot (C: not a filesystem).
    assert!(matches!(
        pool.snapshot("a@s1", "x", TXG),
        Err(Error::NotSupported)
    ));
    assert!(matches!(
        pool.snapshot("tank/a@s1", "x", TXG),
        Err(Error::NotSupported)
    ));
    // No such head.
    assert!(matches!(
        pool.snapshot("nope", "s1", TXG),
        Err(Error::DatasetNotFound)
    ));
    // The gates left the pool unchanged.
    assert_eq!(pool.datasets().len(), 3, "root + a + a@s1");
}

#[test]
pub(super) fn snapshot_destroy_by_tag_unchains_and_returns_the_charge() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let free_before = pool.free_space();
    let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
    let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
    assert_ne!(s1, s2, "distinct snapshot objects");

    // Destroy the oldest (s1): the head's chain (newest-first) keeps
    // pointing at s2, and s2's link skips the freed record.
    pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
        .expect("destroy s1");
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        head.ds.ds_next_snap_obj, s2,
        "the head still points at the newest"
    );
    assert_eq!(
        pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
        0,
        "s2 skips s1"
    );
    assert_eq!(head.ds.ds_num_children, 1);
    assert_eq!(head.prop_used(), DSL_DATASET_SPACE, "s2's charge remains");
    assert_eq!(head.dd.dd_used_breakdown[DD_USED_SNAP], DSL_DATASET_SPACE);
    assert!(head.snap_lookup("s1").is_none(), "s1's name is gone");
    assert!(
        pool.dataset_by_name("tank/a@s1").is_none(),
        "no longer resolvable"
    );
    assert_eq!(
        pool.name_lookup("tank/a@s1", TXG).expect("name map"),
        None,
        "the name ZAP entry is gone"
    );
    assert_eq!(
        free_before - pool.free_space(),
        DSL_DATASET_SPACE,
        "exactly s2's record remains"
    );
    assert_eq!(pool.datasets().len(), 3, "root + a + a@s2");

    // Destroy of a missing tag (C `zfs destroy a@nope` → `ENOENT`), and
    // a partial failure does not touch the survivors.
    assert!(matches!(
        pool.destroy_snaps("a", vec!["nope".to_string()], TXG, false),
        Err(Error::DatasetNotFound)
    ));
    assert_eq!(pool.datasets().len(), 3, "nothing was freed");

    // Destroy the last one: the head is fully clean again.
    pool.destroy_snaps("a", vec!["s2".to_string()], TXG, false)
        .expect("destroy s2");
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(head.prop_used(), 0, "all charges back");
    assert_eq!(head.dd.dd_used_breakdown[DD_USED_SNAP], 0);
    assert_eq!(head.ds.ds_next_snap_obj, 0, "the chain is empty");
    assert_eq!(head.ds.ds_num_children, 0);
    assert_eq!(pool.free_space(), free_before, "the free space converged");
    assert_eq!(pool.datasets().len(), 2, "root + a");
}

#[test]
pub(super) fn snapshot_destroy_wildcard_and_at_name_routing() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let free_before = pool.free_space();
    for tag in ["s1", "s2", "s3"] {
        pool.snapshot("a", tag, TXG).expect(tag);
    }
    assert_eq!(pool.datasets().len(), 5, "root + a + 3 snapshots");

    // `@*` (wildcard) reclaims every snapshot.
    pool.destroy_snaps("a", vec!["*".to_string()], TXG, false)
        .expect("destroy @*");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    assert_eq!(pool.dataset(head_dsobj).expect("a").prop_used(), 0);
    assert_eq!(pool.free_space(), free_before, "all three charges back");
    assert_eq!(pool.datasets().len(), 2, "root + a");

    // `destroy_dataset` with an `@` name routes to the snapshot path.
    pool.snapshot("a", "s4", TXG).expect("s4");
    pool.destroy_dataset("a@s4", TXG, false, false)
        .expect("destroy via @");
    assert_eq!(pool.datasets().len(), 2);
    assert_eq!(pool.free_space(), free_before);

    // And an empty tag list is the wildcard too.
    pool.snapshot("a", "s5", TXG).expect("s5");
    pool.snapshot("a", "s6", TXG).expect("s6");
    pool.destroy_snaps("a", vec![], TXG, false)
        .expect("destroy (all)");
    assert_eq!(pool.datasets().len(), 2);
    assert_eq!(pool.free_space(), free_before);
}

#[test]
pub(super) fn snapshot_destroy_is_busy_for_holds_and_clones() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    let s1 = pool.snapshot("a", "s1", TXG).expect("s1");

    // A user hold (C `EBUSY`: "cannot destroy 'NAME': dataset is busy").
    user_hold(&mut pool, s1, "h", 1, TXG).expect("hold");
    assert!(matches!(
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
        Err(Error::TemporarilyUnavailable)
    ));
    assert_eq!(
        busy_message("destroy", "tank/a@s1"),
        "cannot destroy 'tank/a@s1': dataset is busy",
        "the OpenZFS EBUSY wording"
    );
    assert_eq!(pool.datasets().len(), 3, "the gate freed nothing");
    user_release(&mut pool, s1, "h", TXG).expect("release");

    // A clone (C `EBUSY` — `dd_clones` stays 0 until the D5 clone op).
    pool.dataset_mut(s1).expect("s1").dd.dd_clones = 1;
    assert!(matches!(
        pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false),
        Err(Error::TemporarilyUnavailable)
    ));
    assert_eq!(pool.datasets().len(), 3);
    pool.dataset_mut(s1).expect("s1").dd.dd_clones = 0;

    // With both gates clear the destroy goes through.
    pool.destroy_snaps("a", vec!["s1".to_string()], TXG, false)
        .expect("destroy after the gates clear");
    assert_eq!(pool.datasets().len(), 2, "root + a");
}

#[test]
pub(super) fn snapshot_destroy_is_order_independent() {
    // S03: destroying s1→s2 and s2→s1 must converge to the same
    // used / refer / chain / free-space state.
    let run = |order: (&str, &str)| {
        let mut pool = make_pool();
        pool.create_dataset("a", TXG).expect("a");
        let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
        pool.snapshot("a", "s1", TXG).expect("s1");
        pool.snapshot("a", "s2", TXG).expect("s2");
        pool.destroy_snaps("a", vec![order.0.to_string()], TXG, false)
            .expect(order.0);
        pool.destroy_snaps("a", vec![order.1.to_string()], TXG, false)
            .expect(order.1);
        let head = pool.dataset(head_dsobj).expect("a");
        (
            head.prop_used(),
            head.prop_refer(),
            head.ds.ds_next_snap_obj,
            head.ds.ds_num_children,
            pool.free_space(),
            pool.datasets().len(),
        )
    };
    assert_eq!(
        run(("s1", "s2")),
        run(("s2", "s1")),
        "S03: the destroy order must not change the convergent state"
    );
}

#[test]
pub(super) fn new_layout_snapshot_roundtrip() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem);
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    let free_after_a = pool.free_space();
    let head_dir = pool.dataset(head_dsobj).expect("a").ds.ds_dir_obj;

    let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
    let head = pool.dataset(head_dsobj).expect("a");
    let head_parent_dir = head.dd.dd_parent_obj;
    // C-shape (dsl_dataset_snapshot_sync_impl): the head is untouched in
    // `next` / `num_children` and advances only in `prev`; the snapshot
    // shares the head's dir and links `next` back at the head.
    assert_eq!(head.prop_used(), 0, "C-shape: no charge to the head");
    assert_eq!(
        head.ds.ds_next_snap_obj, 0,
        "C-shape: the head's next stays 0"
    );
    assert_eq!(
        head.ds.ds_num_children, 0,
        "C-shape: the head's nchild stays 0"
    );
    assert_eq!(
        head.ds.ds_prev_snap_obj, s1,
        "the head advances to the snap"
    );
    let snap = pool.dataset(s1).expect("s1");
    assert_eq!(snap.name, "tank/a@s1");
    assert_eq!(
        snap.ds.ds_dir_obj, head_dir,
        "the snapshot shares the head's dir"
    );
    assert_eq!(
        snap.ds.ds_next_snap_obj, head_dsobj,
        "the snapshot links back at the head"
    );
    assert_eq!(
        snap.ds.ds_num_children, 1,
        "the head counts as the snapshot's child"
    );
    assert_eq!(
        snap.ds.ds_snapnames_zapobj, 0,
        "the snapshot owns no snap-name ZAP"
    );
    assert_eq!(
        snap.dd.dd_parent_obj, head_parent_dir,
        "snap.dd == head.dd (byte-identical, G7)"
    );
    assert_eq!(
        snap.dd.dd_head_dataset_obj, head_dsobj,
        "snap.dd == head.dd (the head's dir head)"
    );
    assert_eq!(pool.dataset_by_name("tank/a@s1").expect("@ name").dsobj, s1);
    assert!(
        pool.free_space() < free_after_a,
        "the record objects allocate space"
    );

    // `@`-name destroy routes through the snapshot path and converges
    // (the seed bpobj is freed with the rest).
    pool.destroy_dataset("a@s1", TXG, false, false)
        .expect("destroy via @");
    assert_eq!(pool.datasets().len(), 4, "base (root + $ORIGIN pair) + a");
    assert_eq!(pool.free_space(), free_after_a, "the space converged");
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(head.prop_used(), 0);
    assert_eq!(head.ds.ds_num_children, 0);
    assert_eq!(head.ds.ds_next_snap_obj, 0);

    // The head-with-snapshots gate holds on the NEW layout too, and the
    // full recursive destroy converges.
    pool.snapshot("a", "s2", TXG).expect("s2");
    assert!(matches!(
        pool.destroy_dataset("a", TXG, false, false),
        Err(Error::TemporarilyUnavailable)
    ));
    pool.destroy_dataset("a", TXG, true, false)
        .expect("destroy -r");
    assert_eq!(
        pool.datasets().len(),
        3,
        "only the base (root + $ORIGIN pair) remains"
    );
}

#[test]
pub(super) fn new_layout_snapshot_chain_survives_reopen() {
    // The K5 durability gate (the `write_dataset` fix's consequence 2):
    // the head's snapshot-chain fields are persisted to the dnode bonus
    // (not a dead block 0), so a reopen reconstructs the chain.
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.create_dataset("a", TXG).expect("a");
    let head_dsobj = pool.dataset_by_name("tank/a").expect("a").dsobj;
    // The head `a` is a clone of the root's `$ORIGIN` — the oldest snapshot
    // links back to it (the head's original `prev`), not to 0.
    let origin = pool
        .dataset_by_name("tank")
        .expect("root")
        .ds
        .ds_prev_snap_obj;
    let s1 = pool.snapshot("a", "s1", TXG).expect("s1");
    let s2 = pool.snapshot("a", "s2", TXG).expect("s2");
    pool.sync(TXG).expect("sync");
    // Precondition: the C-shape chain — head.prev -> s2 ->(prev) s1 ->(prev)
    // tail, each snap's `next` pointing forward (s1 -> s2 -> head).
    let head = pool.dataset(head_dsobj).expect("a");
    assert_eq!(
        head.ds.ds_next_snap_obj, 0,
        "C-shape: the head's next stays 0"
    );
    assert_eq!(
        head.ds.ds_num_children, 0,
        "C-shape: the head's nchild stays 0"
    );
    assert_eq!(
        head.ds.ds_prev_snap_obj, s2,
        "the head points at the newest (prev)"
    );
    assert_eq!(
        pool.dataset(s2).expect("s2").ds.ds_prev_snap_obj,
        s1,
        "the newest links to the older (prev)"
    );
    assert_eq!(
        pool.dataset(s1).expect("s1").ds.ds_prev_snap_obj,
        origin,
        "the oldest links back to the origin (the head's original prev)"
    );
    assert_eq!(
        pool.dataset(s1).expect("s1").ds.ds_next_snap_obj,
        s2,
        "the oldest links forward to the newer"
    );
    assert_eq!(
        pool.dataset(s2).expect("s2").ds.ds_next_snap_obj,
        head_dsobj,
        "the newest links forward to the head"
    );

    let root = pool.last_mos_root().expect("root");
    let ms_array = pool.metaslab_array_obj();
    let pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        root,
        VDEV,
        Some(ASHIFT),
        None,
        ms_array,
        None,
        entropy(),
    )
    .expect("reopen");

    // The chain survived the reopen (the bonus, not a dead block 0, is
    // the durable record — the consequence-2 regression this guards).
    let head2 = pool2.dataset(head_dsobj).expect("a");
    assert_eq!(
        head2.ds.ds_next_snap_obj, 0,
        "C-shape: the head's next stays 0 (survives)"
    );
    assert_eq!(
        head2.ds.ds_num_children, 0,
        "C-shape: the head's nchild stays 0 (survives)"
    );
    assert_eq!(
        head2.ds.ds_prev_snap_obj, s2,
        "the head's newest link survives"
    );
    assert_eq!(
        pool2.dataset(s2).expect("s2").ds.ds_prev_snap_obj,
        s1,
        "the newest still links to the older (prev)"
    );
    assert_eq!(
        pool2.dataset(s1).expect("s1").ds.ds_prev_snap_obj,
        origin,
        "the oldest still links back to the origin"
    );
    assert_eq!(
        pool2.dataset(s1).expect("s1").ds.ds_next_snap_obj,
        s2,
        "the oldest still links forward to the newer"
    );
    assert_eq!(
        pool2.dataset(s2).expect("s2").ds.ds_next_snap_obj,
        head_dsobj,
        "the newest still links forward to the head"
    );
}

// -- K5 clones + promote (the S02 gate) ----------------------------

#[test]
pub(super) fn new_layout_snapshot_survives_reopen() {
    // C `dsl_dataset_snapshot_sync` names the snapshot in the head's
    // `ds_snapnames_zapobj` (`tag → dsobj`); the re-import walk
    // (`materialize_snaps`) reads exactly that ZAP — so a snapshot must
    // be visible after a sync + reopen (root and child heads alike).
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.create_dataset("a", TXG).expect("a");
    let root_snap = pool.snapshot("tank", "s1", TXG).expect("tank@s1");
    let child_snap = pool.snapshot("a", "b", TXG).expect("a@b");
    pool.sync(TXG).expect("the commit");

    // Reopen from the label's committed root (the `Spa` import path),
    // as `reopen_then_create_twice_does_not_clobber_cmos` does.
    let root = pool.last_mos_root().expect("the MOS root after the sync");
    let ms_array = pool.metaslab_array_obj();
    let mut pool = DslPool::open_from_c_root(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        TXG,
        root,
        VDEV,
        Some(ASHIFT),
        None,
        ms_array,
        None,
        entropy(),
    )
    .expect("reopen the pool");
    pool.restore_mos_offsets(root, TXG)
        .expect("restore the C-MOS offsets");

    assert_eq!(
        pool.dataset_by_name("tank")
            .expect("the root head")
            .snap_lookup("s1"),
        Some(root_snap),
        "the root's snap-name entry survives the reopen"
    );
    assert_eq!(
        pool.dataset_by_name("tank@s1").map(|d| d.dsobj),
        Some(root_snap),
        "the root snapshot is named after the reopen"
    );
    assert_eq!(
        pool.dataset_by_name("tank/a")
            .expect("the child head")
            .snap_lookup("b"),
        Some(child_snap),
        "the child's snap-name entry survives the reopen"
    );
    assert_eq!(
        pool.dataset_by_name("tank/a@b").map(|d| d.dsobj),
        Some(child_snap),
        "the child snapshot is named after the reopen"
    );
}

// -- dataset `reservation` (C `dsl_dataset_set_reservation`) ---------


// -- G-1: the mutate gate's compression allow-half ------------------------

/// G-1 — the modeled-compression allow-half: a dataset whose stored
/// `compression` is any codec `ZioCompress::is_implemented()` covers
/// (`zle`, `lzjb`, `gzip-6`, `zstd` — plus the always-modeled `lz4` /
/// `off`) keeps the gate OPEN (the mutating verbs run). The gate queries
/// `ZioCompress::from_name` + `is_implemented` — the single source of
/// truth the codec layer owns — so the two cannot drift.
#[test]
pub(super) fn gate_allows_every_implemented_compression_codec() {
    use crate::compress::ZioCompress;
    use crate::dsl::prop::prop_set;
    for name in ["off", "lz4", "zle", "lzjb", "gzip-1", "gzip-6", "gzip-9", "zstd"] {
        // The codec layer itself must agree: the gate's predicate is
        // `from_name(name).is_implemented()` (or `off`), so if the codec
        // says it is unimplemented, the gate would refuse — pin both at
        // once so the two layers cannot drift apart.
        assert!(
            name == "off"
                || ZioCompress::from_name(name)
                    .is_some_and(|c| c.is_implemented()),
            "the codec layer must implement {name} for the gate to allow it"
        );

        let mut pool = make_pool();
        let dsobj = pool
            .dataset_by_name("tank")
            .expect("the root head")
            .dsobj;
        prop_set(
            &mut pool,
            dsobj,
            "compression",
            DslPropValue::Str(name.into()),
            TXG,
        )
        .expect("set compression");
        // The gate is evaluated at open over the stored props — the
        // production seam (`open_impl`) — so re-evaluate it here the same
        // way `DslPool::open` does after the stored record changed.
        pool.mutate_gate = crate::dsl::pool::open::evaluate_mutate_gate(&pool, TXG);
        pool.check_mutate_gate()
            .unwrap_or_else(|e| panic!("gate must allow compression={name}: {e:?}"));
        drop(pool);
    }
}

/// G-1 — the refusal half stays intact: `on` / `inherit` (the
/// `needs_transform` aliases) and the level-suffixed C-table spellings
/// (`gzip`, `zstd-1`, `zstd-fast`) are outside the modeled set — the gate
/// must keep refusing them (meta-rule 3: refuse, never corrupt) rather
/// than widening past the implemented codecs.
#[test]
pub(super) fn gate_refuses_unmodeled_compression_spellings() {
    use crate::compress::ZioCompress;
    use crate::dsl::prop::prop_set;
    for name in ["on", "inherit", "empty", "gzip", "zstd-1", "zstd-fast", "bogus"] {
        assert!(
            ZioCompress::from_name(name).is_none_or(|c| !c.is_implemented()),
            "from_name({name}) must not be in the modeled set"
        );
        let mut pool = make_pool();
        let dsobj = pool
            .dataset_by_name("tank")
            .expect("the root head")
            .dsobj;
        prop_set(
            &mut pool,
            dsobj,
            "compression",
            DslPropValue::Str(name.into()),
            TXG,
        )
        .expect("set compression");
        pool.mutate_gate = crate::dsl::pool::open::evaluate_mutate_gate(&pool, TXG);
        assert!(
            pool.check_mutate_gate().is_err(),
            "compression={name} must keep the gate closed"
        );
        drop(pool);
    }
}
