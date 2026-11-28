// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: pool creation + MOS / data-objset assembly.

use super::common::*;
use super::*;

#[test]
pub(super) fn create_with_config_lays_down_the_c_object_graph() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");

    // The object ids follow the chunk-model allocation order (parity plan
    // §1.8-A): the pool dir is the reserved obj 1, then the dirs
    // (32–44), the `$ORIGIN` head (45) + snapmap (46) + pre-snapshot
    // deadlist (47), the `$ORIGIN` origin snap (48), the head's deadlist
    // (49) + seed bpobj (50), the feature tables (51–53), and the
    // **zapified root dataset** (54) + its snapmap / deadlist /
    // seed bpobj / clone tables (55–59).
    assert_eq!(pool.root_dsobj, 54);
    assert_eq!(pool.datasets.len(), 3);

    // The root dataset's dir is the root dir (obj 32) and the root is a
    // clone of the `$ORIGIN` origin snap (obj 48) — the C
    // `dsl_dataset.c:774` invariant chain: root.prev = snap 48,
    // head.prev = snap 48, snap.children = 2.
    let root = &pool.datasets[&54];
    assert_eq!(root.ds.ds_dir_obj, 32);
    assert_eq!(root.ds.ds_prev_snap_obj, 48);
    assert_eq!(root.ds.ds_flags, DS_FLAG_UNIQUE_ACCURATE);
    assert_ne!(root.ds.ds_guid, 0);
    assert_eq!(pool.datasets[&45].ds.ds_prev_snap_obj, 48);
    assert_eq!(pool.datasets[&48].ds.ds_num_children, 2);
    assert_eq!(pool.datasets[&48].ds.ds_next_snap_obj, 45);
}

// -- L4 parity pins: the D1 (pool-dir extras) / D2 (per-vdev ZAPs) --
// on-disk shape, asserted object-by-object from a fresh create (99.01 /
// 99.02; the L1 diff's DELTAs these close).

/// The O4 D2 pin (C `dsl_dataset.c:1208`): a child's `ds_creation_time`
/// is the pool's wall clock at create (C `gethrestime_sec()`, epoch
/// seconds — seeded here by `create_with_config`'s `now`) and is **not**
/// 0. Pinned byte-for-byte at the C offset (the 7th field, offset 48)
/// as well as through the decoded record, in both the on-disk 320-byte
/// `dsl_dataset_phys_t` bonus and the in-memory `dp_map` record.
#[test]
pub(super) fn parity_o4_d2_child_creation_time_is_the_pool_clock() {
    let mut pool = create_tank();
    pool.create_dataset("data", TXG).expect("create the child");
    let child = pool.dataset_by_name("tank/data").expect("tank/data");

    // The in-memory record (C `dp_map`).
    assert_eq!(
        child.ds.ds_creation_time, NOW,
        "the in-memory ds_creation_time"
    );

    // The on-disk bonus, byte-for-byte at the C offsets (the 320-byte
    // shape is pinned by the L1 layout diff; `ds_creation_txg` at 56).
    let mut mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    let bonus = mos
        .bonus(child.dsobj, &pool.arc, TXG, &pool.exec)
        .expect("the bonus");
    assert_eq!(bonus.len(), DSL_DATASET_PHYS_SIZE, "the 320-byte record");
    let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
    assert_eq!(le(48), NOW, "ds_creation_time at offset 48");
    assert_eq!(le(56), TXG.to_u64(), "ds_creation_txg at offset 56");

    // And through the decoded record (the same layout, named fields).
    let phys = DslDatasetPhys::from_bytes(&bonus);
    assert_eq!(phys.ds_creation_time, NOW, "the decoded ds_creation_time");
}

/// The O4 D3 pin (C `dsl_dataset.c:1202-1204`): `ds_fsid_guid` (the
/// mutable 56-bit `unique_create()` id) and `ds_guid` (the immutable
/// 64-bit guid) are **independent** — the fsid never equals the guid and
/// always fits the `UNIQUE_MASK` 56-bit space — pinned at the C offsets
/// (104 / 112) in both the bonus and the in-memory record.
#[test]
pub(super) fn parity_o4_d3_fsid_guid_independent_from_guid() {
    let mut pool = create_tank();
    pool.create_dataset("data", TXG).expect("create the child");
    let child = pool.dataset_by_name("tank/data").expect("tank/data");

    // The in-memory record: distinct, 56-bit, guid set.
    assert_ne!(child.ds.ds_fsid_guid, child.ds.ds_guid, "fsid != guid");
    assert!(
        child.ds.ds_fsid_guid <= UNIQUE_MASK,
        "fsid fits the 56-bit unique space"
    );
    assert_ne!(child.ds.ds_guid, 0, "the guid is set");

    // The on-disk bonus, byte-for-byte at the C offsets (fsid 104 / guid
    // 112) — the two values are distinct on disk, not just in memory.
    let mut mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    let bonus = mos
        .bonus(child.dsobj, &pool.arc, TXG, &pool.exec)
        .expect("the bonus");
    let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
    assert_ne!(le(104), le(112), "the bonus fsid (104) != guid (112)");
    assert!(le(104) <= UNIQUE_MASK, "the bonus fsid fits 56 bits");
    let phys = DslDatasetPhys::from_bytes(&bonus);
    assert_ne!(phys.ds_fsid_guid, phys.ds_guid, "the decoded fsid != guid");
}

/// The O4 D2/D3 pins for the `snapshot_new` path (C dsl_dataset.c:1767/
/// 1774): a snapshot's `ds_creation_time` and independent
/// `ds_fsid_guid` / `ds_guid` carry the same shape as a head's.
#[test]
pub(super) fn parity_o4_d2_d3_snapshot_carries_the_same_shape() {
    let mut pool = create_tank();
    pool.create_dataset("data", TXG).expect("create the child");
    pool.snapshot("data", "snap", TXG)
        .expect("snapshot the head");
    let snap = pool
        .dataset_by_name("tank/data@snap")
        .expect("tank/data@snap");

    assert_eq!(
        snap.ds.ds_creation_time, NOW,
        "the snapshot's ds_creation_time"
    );
    assert_ne!(snap.ds.ds_fsid_guid, snap.ds.ds_guid, "fsid != guid");
    assert!(
        snap.ds.ds_fsid_guid <= UNIQUE_MASK,
        "fsid fits the 56-bit unique space"
    );
}

/// The D1 `history` object (C `spa_history_create_obj`,
/// `spa_history.c`): type 29 data / type 30 bonus / the 128 KiB
/// `SPA_OLD_MAXBLOCKSIZE` block, the 40-byte `spa_history_phys_t`
/// bonus, and the single create record at block 0 (`LE64(reclen)` +
/// the native-packed nvlist — C `spa_history_log_sync`).
#[test]
pub(super) fn parity_o1_d1_history_object_shape_and_record() {
    use crate::vdev::label::HISTORY_OBJECT;
    let pool = create_tank();
    let mut mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");

    // The dnode shape (the L1 type histogram pins this): data type 29
    // (`DMU_OT_SPA_HISTORY`), bonus type 30 (`DMU_OT_SPA_HISTORY_`
    // `OFFSETS`), the 128 KiB block floor.
    assert_eq!(
        mos.object_type(HISTORY_OBJECT),
        Some(ot::SPA_HISTORY),
        "the history object's data type"
    );
    assert_eq!(
        mos.object_bonus_type(HISTORY_OBJECT),
        Some(ot::SPA_HISTORY_OFFSETS),
        "the history object's bonus type"
    );
    assert_eq!(
        mos.object_blocksize(HISTORY_OBJECT),
        Some(OLD_MAXBLOCKSIZE),
        "the history object's block size (SPA_OLD_MAXBLOCKSIZE)"
    );

    // The bonus (C `spa_history_phys_t`, `spa_impl.h:77` — the field
    // order): `sh_pool_create_len = sh_bof = sh_eof = 8 + reclen` (the
    // create record's span, C `spa_history_log_sync` sets all three
    // equal on the first write), `sh_phys_max_off` at the 128 KiB
    // floor, `sh_records_lost = 0`.
    let bonus = mos
        .bonus(HISTORY_OBJECT, &pool.arc, TXG, &pool.exec)
        .expect("the bonus");
    assert_eq!(bonus.len(), 40, "the 40-byte spa_history_phys_t bonus");
    let le = |i: usize| u64::from_le_bytes(bonus[i..i + 8].try_into().expect("8 bytes"));
    let (create_len, max_off, bof, eof, lost) = (le(0), le(8), le(16), le(24), le(32));
    assert_eq!(max_off, OLD_MAXBLOCKSIZE, "sh_phys_max_off");
    assert_eq!(lost, 0, "sh_records_lost");

    // Block 0: the single create record — the `LE64(reclen)` prefix,
    // then the record — within the span the bonus names.
    let block0 = mos
        .read(HISTORY_OBJECT, 0, TXG, &pool.arc, &pool.exec)
        .expect("block 0");
    assert_eq!(
        block0.len(),
        OLD_MAXBLOCKSIZE as usize,
        "a full 128 KiB block"
    );
    let reclen = u64::from_le_bytes(block0[..8].try_into().expect("8 bytes")) as usize;
    assert_eq!(
        create_len,
        8 + reclen as u64,
        "sh_pool_create_len = 8 + reclen"
    );
    assert_eq!(bof, create_len, "sh_bof = the create span");
    assert_eq!(eof, create_len, "sh_eof = the create span");

    // The record unpacks to **exactly** the five create keys (C
    // `ZPOOL_HIST_*`, `zfs.h:1744`): `internal_name = "create"`, the
    // `history internal str`, and the txg / time / hostname triple.
    let hist = Nvlist::unpack(&block0[8..8 + reclen]).expect("the record unpacks");
    assert_eq!(hist.len(), 5, "exactly the five create-record keys");
    assert_eq!(hist.get_string("internal_name"), Some("create"));
    let expected = format!(
        "pool version 5000; software version zfs-2.4.4; uts {}",
        system_hostname()
    );
    assert_eq!(
        hist.get_string("history internal str"),
        Some(expected.as_str())
    );
    assert_eq!(hist.get_u64("history txg"), Some(TXG.to_u64()));
    assert_eq!(hist.get_u64("history time"), Some(NOW));
    assert_eq!(
        hist.get_string("history hostname"),
        Some(system_hostname().as_str())
    );
}

/// The D1 pool-dir (obj 1) multi-byte entries — the `history` /
/// `vdev_zap_map` / `log_spacemap_zap` pointers, the 32-byte
/// `org.illumos:checksum_salt`, and the three crrd `txg_log_time`
/// tables — plus the map / log-spacemap dnode shape (type 196).
#[test]
pub(super) fn parity_o1_d1_pool_dir_salt_and_crrd() {
    let pool = create_tank();
    let zaps = test_zaps();

    // The pool-dir object pointers (C `zap_add` u64 entries) — the
    // `vdev_zap_map` is the import gate the config's
    // `has_per_vdev_zaps` sentinel couples to.
    let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
    let mut zap =
        Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).expect("the pool dir");
    assert_eq!(
        zap.lookup(b"history", &io).expect("the history entry"),
        crate::vdev::label::HISTORY_OBJECT,
        "the pool dir's `history` entry"
    );
    assert_eq!(
        zap.lookup(b"com.delphix:vdev_zap_map", &io)
            .expect("the map entry"),
        zaps.vdev_zap_map,
        "the pool dir's `com.delphix:vdev_zap_map` entry"
    );
    assert_eq!(
        zap.lookup(b"com.delphix:log_spacemap_zap", &io)
            .expect("the log_sm entry"),
        zaps.log_spacemap_zap,
        "the pool dir's `com.delphix:log_spacemap_zap` entry"
    );

    // The multi-byte entries (the ones that drive the micro→fat
    // upgrade): read back through the cursor's full `value_bytes`.
    let mut cursor = zap.cursor_init(&io).expect("the cursor");
    let mut entries = alloc::collections::BTreeMap::new();
    while let Some(attr) = cursor.next() {
        entries.insert(attr.name.clone(), attr.value_bytes.clone());
    }
    let want_flat = txg_log_time_table(NOW, TXG.to_u64(), false);
    let want_months = txg_log_time_table(NOW, TXG.to_u64(), true);
    // The pool-dir `checksum_salt` is 32 random bytes (C
    // `random_get_pseudo_bytes`): the value is volatile (Component 4), so
    // pin the shape only — a 32-byte entry.
    assert_eq!(
        entries
            .get(b"org.illumos:checksum_salt" as &[u8])
            .map(|b| b.len()),
        Some(32),
        "the org.illumos:checksum_salt entry is 32 bytes"
    );
    assert_eq!(
        entries.get(b"com.klarasystems:txg_log_time:minutes" as &[u8]),
        Some(&want_flat),
        "the crrd minutes table (all-zero for a fresh pool)"
    );
    assert_eq!(
        entries.get(b"com.klarasystems:txg_log_time:days" as &[u8]),
        Some(&want_flat),
        "the crrd days table (all-zero for a fresh pool)"
    );
    assert_eq!(
        entries.get(b"com.klarasystems:txg_log_time:months" as &[u8]),
        Some(&want_months),
        "the crrd months table (the single create entry)"
    );
    drop(zap);

    // The map and the log-spacemap ZAP's dnode shape (C
    // `vdev_create_link_zap` → `zap_create`: `DMU_OTN_ZAP_METADATA`, the
    // 512 B micro block — finding #4: C's micro ZAPs start at
    // `SPA_MINBLOCKSIZE` (C `dnode_allocate`, `dnode.c:733`), not the
    // objset's 4 KiB default).
    let mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    for obj in [zaps.vdev_zap_map, zaps.log_spacemap_zap] {
        assert_eq!(
            mos.object_type(obj),
            Some(ot::ZAP_METADATA),
            "ZAP {obj}: type 196"
        );
        assert_eq!(
            mos.object_blocksize(obj),
            Some(MIN_BLKSIZE),
            "ZAP {obj}: the 512 B micro block"
        );
    }
}

/// The D2 per-vdev ZAPs: the six type-196 ZAPs + the type-195
/// `ms_unflushed` object (their dnode shapes), the top ZAP's single
/// `ms_unflushed` pointer, the root / leaf ZAPs' emptiness, and the
/// `vdev_zap_map`'s `{hex(z): z}` contents (count = 2 + nleaf).
#[test]
pub(super) fn parity_o1_d2_per_vdev_zaps() {
    let pool = create_tank();
    let zaps = test_zaps();

    // The dnode shapes (the L1 type histogram pins these): the six vdev
    // ZAPs (C `vdev_construct_zaps` / `vdev_create_link_zap` →
    // `zap_create`: `DMU_OTN_ZAP_METADATA`, the 512 B micro block —
    // finding #4) and the `ms_unflushed` object (C
    // `metaslab_update_ondisk_flush_data`: `DMU_OTN_UINT64_METADATA`, the
    // 128 KiB `SPA_OLD_MAXBLOCKSIZE` block).
    let mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    for obj in [zaps.root_zap, zaps.top_zap]
        .into_iter()
        .chain(zaps.leaf_zaps.iter().copied())
    {
        assert_eq!(
            mos.object_type(obj),
            Some(ot::ZAP_METADATA),
            "ZAP {obj}: type 196"
        );
        assert_eq!(
            mos.object_blocksize(obj),
            Some(MIN_BLKSIZE),
            "ZAP {obj}: the 512 B micro block"
        );
    }
    assert_eq!(
        mos.object_type(zaps.ms_unflushed),
        Some(ot::UINT64_METADATA),
        "ms_unflushed: type 195"
    );
    assert_eq!(
        mos.object_blocksize(zaps.ms_unflushed),
        Some(OLD_MAXBLOCKSIZE),
        "ms_unflushed: the 128 KiB block"
    );

    // The top ZAP carries exactly the `ms_unflushed` object pointer (C
    // `zap_add(vd->vdev_top_zap, VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS,`
    // `sizeof (uint64_t), 1, &object)`); the root and leaf ZAPs stay
    // empty (C `vdev_create_link_zap` creates them bare — no bias, no
    // other entries on a fresh pool).
    let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
    let mut zap =
        Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, zaps.top_zap, &io).expect("the top ZAP");
    let mut cursor = zap.cursor_init(&io).expect("the cursor");
    let mut top_entries: Vec<(Vec<u8>, u64)> = Vec::new();
    while let Some(attr) = cursor.next() {
        top_entries.push((attr.name, attr.value));
    }
    assert_eq!(
        top_entries.len(),
        1,
        "the top ZAP carries exactly the ms_unflushed pointer"
    );
    assert_eq!(
        top_entries[0].0,
        b"com.delphix:ms_unflushed_phys_txgs".to_vec(),
        "the top ZAP's key"
    );
    assert_eq!(
        top_entries[0].1, zaps.ms_unflushed,
        "the top ZAP's ms_unflushed entry"
    );
    drop(zap);
    for obj in core::iter::once(zaps.root_zap).chain(zaps.leaf_zaps.iter().copied()) {
        let mut zap = Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, obj, &io).expect("the ZAP");
        let mut cursor = zap.cursor_init(&io).expect("the cursor");
        assert!(
            cursor.next().is_none(),
            "ZAP {obj} is empty (C vdev_create_link_zap creates it bare)"
        );
    }

    // The `vdev_zap_map` contents (C `vdev_create_link_zap` →
    // `zap_add_int`: `{zapobj: zapobj}`, the key as the 8-byte hex
    // string C's `snprintf(name, "%llx", zapobj)` + `zap_add(..., 8,`
    // `...)` produces) — exactly the root + top + one-per-leaf set (count
    // = 2 + nleaf).
    let mut zap = Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, zaps.vdev_zap_map, &io)
        .expect("the vdev_zap_map");
    let mut cursor = zap.cursor_init(&io).expect("the cursor");
    let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
    while let Some(attr) = cursor.next() {
        entries.push((attr.name, attr.value));
    }
    let mut want: Vec<(Vec<u8>, u64)> = [zaps.root_zap, zaps.top_zap]
        .into_iter()
        .chain(zaps.leaf_zaps.iter().copied())
        .map(|z| (alloc::format!("{:x}", z).into_bytes(), z))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        entries, want,
        "the vdev_zap_map is {{hex(z): z}} for the root/top/leaf ZAPs (count = 2 + nleaf)"
    );
}

/// The D2 config sentinel: the MOS config object (obj 23) carries the
/// `com.delphix:has_per_vdev_zaps` sentinel and the per-vdev `vdev_zap_*`
/// keys naming the [`VdevZapLayout`] objects — the import gate a C
/// `zpool import` reads (the sentinel without the `vdev_zap_map` object
/// is a C `VERIFY` panic, the map without the sentinel destroys the
/// pool — so both land in this one create).
#[test]
pub(super) fn parity_o1_d2_config_sentinel_and_per_vdev_keys() {
    use crate::vdev::label::{vdev_mos_config_generate, POOL_STATE_ACTIVE};
    use crate::vdev::Vdev;
    use core::num::NonZeroU64;

    // The vdev table the pin pool models (root → top → 2 leaves — the
    // shape [`test_zaps`] = `VdevZapLayout::new(2)` assumes), and the
    // MOS config generated from it exactly as `Spa::create_impl` does:
    // the `vd == rvd` flavor, the sentinel stamped from the same
    // layout.
    let mut root = Vdev::new_root().expect("root");
    root.guid = 1000;
    root.children = alloc::vec![NonZeroU64::new(2).expect("id 2")];
    let mut mirror = Vdev::new_mirror().expect("mirror");
    mirror.guid = 2000;
    mirror.top = Some(NonZeroU64::new(2).expect("id 2"));
    mirror.parent = Some(NonZeroU64::new(1).expect("id 1"));
    mirror.set_ashift(12);
    mirror.children = alloc::vec![
        NonZeroU64::new(3).expect("id 3"),
        NonZeroU64::new(4).expect("id 4"),
    ];
    let mut disk0 = Vdev::new_disk("/dev/d0", 3000).expect("disk 0");
    disk0.top = Some(NonZeroU64::new(2).expect("id 2"));
    disk0.parent = Some(NonZeroU64::new(2).expect("id 2"));
    disk0.set_ashift(12);
    let mut disk1 = Vdev::new_disk("/dev/d1", 4000).expect("disk 1");
    disk1.top = Some(NonZeroU64::new(2).expect("id 2"));
    disk1.parent = Some(NonZeroU64::new(2).expect("id 2"));
    disk1.set_ashift(12);
    let vdevs = alloc::vec![root, mirror, disk0, disk1];
    let zaps = test_zaps();
    let config = vdev_mos_config_generate(
        &vdevs,
        "tank",
        1000,
        TXG.to_u64(),
        POOL_STATE_ACTIVE,
        TXG.to_u64(),
        None,
        &zaps,
    );
    let config_bytes = config.pack_xdr();

    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let pool = DslPool::create_with_config(
        "tank",
        &config_bytes,
        VDEV,
        ASHIFT,
        None,
        &zaps,
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");

    let mut mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");

    // The config object's id is allocated at create (the chunk-model order,
    // obj 53 here), not a fixed constant — resolve it from the pool dir
    // (MOS obj 1, the `config` key) the way C does.
    let config_obj = {
        let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
        let mut dir = Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, 1, &io).expect("the pool dir");
        dir.lookup(b"config", &io).expect("the config key")
    };

    // The config object's dnode shape (C `spa_sync_nvlist`: type 3
    // `DMU_OT_PACKED_NVLIST`, the 8-byte `DMU_OT_PACKED_NVLIST_SIZE`
    // bonus = the packed size, 16 KiB `SPA_CONFIG_BLOCKSIZE` blocks).
    assert_eq!(
        mos.object_type(config_obj),
        Some(ot::PACKED_NVLIST),
        "the config object's data type"
    );
    assert_eq!(
        mos.object_blocksize(config_obj),
        Some(SPA_CONFIG_BLOCKSIZE),
        "the config object's block size"
    );
    let bonus = mos
        .bonus(config_obj, &pool.arc, TXG, &pool.exec)
        .expect("the bonus");
    assert_eq!(bonus.len(), 8, "the 8-byte packed-size bonus");
    let nvsize = u64::from_le_bytes(bonus.try_into().expect("8 bytes")) as usize;
    assert_eq!(
        nvsize,
        config_bytes.len(),
        "the bonus names the packed size"
    );

    // Block 0 is the XDR-packed nvlist (C `nvlist_pack(...,`
    // `NV_ENCODE_XDR`), zero-padded to the 16 KiB block; it carries the
    // `has_per_vdev_zaps` sentinel and the `vdev_tree` that names the
    // layout's ZAPs.
    let block0 = mos
        .read(config_obj, 0, TXG, &pool.arc, &pool.exec)
        .expect("block 0");
    assert_eq!(
        block0.len(),
        SPA_CONFIG_BLOCKSIZE as usize,
        "a full 16 KiB block"
    );
    let cfg = Nvlist::unpack_xdr(&block0[..nvsize]).expect("the XDR config unpacks");
    assert_eq!(
        cfg.get_bool("com.delphix:has_per_vdev_zaps"),
        Some(true),
        "the per-vdev-zaps sentinel"
    );
    let tree = cfg.get_nvlist("vdev_tree").expect("the vdev_tree");
    let mut leaf = 0;
    let mut saw = [false, false]; // [root seen, top seen]
    pin_vdev_tree(tree, &zaps, &mut leaf, &mut saw);
    assert!(
        saw[0],
        "the root vdev carries com.klarasystems:vdev_zap_root"
    );
    assert!(saw[1], "the top vdev carries com.delphix:vdev_zap_top");
    assert_eq!(
        leaf,
        zaps.leaf_zaps.len(),
        "one com.delphix:vdev_zap_leaf per leaf, in pre-order"
    );
}

/// D4: the MOS root block pointer (`ub_rootbp`) carries three DVAs, the
/// three replicas are byte-identical (C's ditto invariant: one payload,
/// three home slots), and the shape is exactly the ditto triple
/// (C `os_copies = spa_max_replication = 3`, `dmu_objset.c:651`).
#[test]
pub(super) fn parity_o1_d4_rootbp_nv_dva() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (pool, root) = new_layout_pool(mem.clone());
    assert_eq!(
        pool.last_mos_root().expect("the final root"),
        root,
        "last_mos_root names the committed root"
    );

    assert!(!root.is_hole(), "the root is non-HOLE");
    assert_ditto_shape(root, "rootbp");

    // All three replicas hold the same 4096-byte payload.
    let b0 = read_block(&mem, root.blk_dva[0].offset, OBJSET_PHYS_SIZE_V3);
    for i in 1..3 {
        let b = read_block(&mem, root.blk_dva[i].offset, OBJSET_PHYS_SIZE_V3);
        assert_eq!(b, b0, "root replica {i} is byte-identical");
    }
}

/// D4: the meta-dnode's dnode-array blkptr — and every non-HOLE data
/// blkptr of the objects packed in the array — carries the same ditto
/// triple (the L1 `mos.meta_dnode` / `mos.objects[*].blkptrs[*]` rows),
/// with byte-identical replicas. The MOS blocks are LZ4-compressed (D3),
/// so the raw stored bytes are decompressed before the array is parsed.
#[test]
pub(super) fn parity_o1_d4_mos_blkptrs_nv_dva() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (_pool, root) = new_layout_pool(mem.clone());

    let raw_root = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let os = ObjsetPhys::from_bytes(
        &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
    );
    let mdn = os.os_meta_dnode;

    // The meta-dnode is level 2 (the C `dnode_new_blkid` promotion: the
    // 43-dnode MOS now overflows the level-1 tail capacity) — `tail[0]`
    // names the interior (`dn_indblkshift == 17` → 128 KiB, body is the
    // ordered set of leaf blkptrs), `tail[1]` / `tail[2]` are HOLE (the
    // `dn_nblkptr == 3` capacity, DVA-empty per the fork's `BP_IS_HOLE`,
    // `spa.h:592`).
    let ind = mdn.blkptr(0);
    assert!(!ind.is_hole(), "the interior blkptr (tail 0) is non-HOLE");
    assert_ditto_shape(ind, "meta_dnode interior blkptr");
    assert!(
        mdn.blkptr(1).is_hole() && mdn.blkptr(2).is_hole(),
        "tail 1 / tail 2 are HOLE (unused capacity)"
    );
    let ind_raw = read_block(&mem, ind.blk_dva[0].offset, ind.psize as usize);
    for i in 1..3 {
        let b = read_block(&mem, ind.blk_dva[i].offset, ind.psize as usize);
        assert_eq!(b, ind_raw, "interior replica {i} is byte-identical");
    }
    let ind_bytes = lz4_decompress(&ind_raw, ind.lsize as usize).expect("interior decompresses");

    // Walk the interior's ordered leaf blkptrs (object order preserved —
    // the C interior body is the `blkid`-ordered child set).
    let mut leaves: Vec<BlkPtr> = Vec::new();
    for chunk in ind_bytes.chunks_exact(core::mem::size_of::<BlkPtrRaw>()) {
        let bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
        if bp.is_hole() {
            break;
        }
        leaves.push(bp);
    }
    assert!(!leaves.is_empty(), "the interior names at least one leaf");

    // Every leaf carries the ditto triple (byte-identical replicas), and
    // every non-HOLE top-level blkptr of every live object packed in a
    // leaf carries the same triple (object 0 lives in the `objset_phys_t`
    // and is not packed; its slot reads zeroed).
    let mut data_bps = 0;
    for (li, leaf) in leaves.iter().enumerate() {
        assert!(!leaf.is_hole(), "leaf {li} non-HOLE");
        assert_ditto_shape(*leaf, &alloc::format!("meta_dnode leaf {li}"));
        let raw = read_block(&mem, leaf.blk_dva[0].offset, leaf.psize as usize);
        for i in 1..3 {
            let b = read_block(&mem, leaf.blk_dva[i].offset, leaf.psize as usize);
            assert_eq!(b, raw, "leaf {li} replica {i} is byte-identical");
        }
        let block = lz4_decompress(&raw, leaf.lsize as usize).expect("leaf decompresses");
        let slots = leaf.lsize as usize / DNODE_MIN_SIZE;
        for slot in 0..slots {
            let rec =
                DnodePhys::from_bytes(&block[slot * DNODE_MIN_SIZE..(slot + 1) * DNODE_MIN_SIZE]);
            if rec.dn_type == 0 {
                continue; // free slot (or object 0's reserved slot)
            }
            for i in 0..(rec.dn_nblkptr.min(DN_MAX_NBLKPTR as u8) as usize) {
                let bp = rec.blkptr(i);
                if bp.is_hole() {
                    continue;
                }
                assert_ditto_shape(bp, &alloc::format!("leaf {li} slot {slot} blkptr {i}"));
                data_bps += 1;
            }
        }
    }
    assert!(
        data_bps >= 1,
        "at least one packed object carries a data blkptr"
    );
}

// -- L4 parity pins: the D3 (LZ4 MOS compression) on-disk shape --------
// (the L1 DELTA `selection.rootbp.comp: A=2 (OFF) B=15 (LZ4)` this
// closes — C compresses the MOS blocks, `dmu_objset.c:648`).

/// D3: the MOS root blkptr is LZ4 (`comp == 15`), stored at the
/// C-exact stored size (the C capture's `psize == 0x200` — the 4 KiB
/// `objset_phys_t` is ~all zeros and compresses below the 512-byte min
/// alloc, so C stores it at the min alloc, `zio.c:1784`/`1983`), and the
/// stored bytes decode to a valid `objset_phys_t`.
#[test]
pub(super) fn parity_o1_d3_rootbp_lz4() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (_pool, root) = new_layout_pool(mem.clone());

    assert!(!root.is_hole(), "the root is non-HOLE");
    assert_eq!(
        root.compress,
        ZioCompress::Lz4.as_u8(),
        "rootbp comp == 15 (LZ4)"
    );
    assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
    assert_eq!(
        root.psize, LZ4_MIN_ALLOC as u64,
        "psize == 512 (C capture 0x200)"
    );
    assert_eq!(
        root.psize % (LZ4_MIN_ALLOC as u64),
        0,
        "psize is an alloc-unit multiple"
    );

    // The stored bytes decode as an LZ4 block expanding to a valid
    // `objset_phys_t` (the shape C reads back through the ARC decompress
    // path).
    let raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let os = ObjsetPhys::from_bytes(
        &lz4_decompress(&raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
    );
    assert_eq!(os.os_type, 1, "os_type == DMU_OST_META (1)");
    assert_eq!(
        os.os_meta_dnode.dn_type,
        ot::DNODE,
        "os_meta_dnode type == DMU_OT_DNODE"
    );
}

/// D3: every level-0 dnode-array blkptr of the MOS meta-dnode is LZ4
/// (`comp == 15`) at its 16 KiB logical size, stored at an alloc-unit
/// multiple below the logical size, and the stored bytes decode to a 16
/// KiB array holding live dnodes (C compresses every MOS block — the
/// root, the dnode array, and the interior alike).
#[test]
pub(super) fn parity_o1_d3_dnode_array_lz4() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (_pool, root) = new_layout_pool(mem.clone());

    let raw_root = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let os = ObjsetPhys::from_bytes(
        &lz4_decompress(&raw_root, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
    );
    let mdn = os.os_meta_dnode;
    assert_eq!(
        mdn.dn_nlevels, 2,
        "this pool's meta-dnode is level 2 (the leaves live one level down)"
    );
    assert_eq!(
        mdn.dn_nblkptr, 3,
        "the meta-dnode carries the C `dn_nblkptr == 3` capacity"
    );

    // tail[0] is the interior (level-1 block); tail[1] / tail[2] are the
    // unused capacity slots (HOLE — DVA-empty, the fork's `BP_IS_HOLE`
    // form, `spa.h:592`). The interior is LZ4 at its 128 KiB logical size
    // (`dn_indblkshift == 17`), stored at an alloc-unit multiple.
    let ind = mdn.blkptr(0);
    assert!(!ind.is_hole(), "interior (tail 0) non-HOLE");
    assert!(mdn.blkptr(1).is_hole(), "tail 1 is HOLE");
    assert!(mdn.blkptr(2).is_hole(), "tail 2 is HOLE");
    assert_eq!(
        ind.compress,
        ZioCompress::Lz4.as_u8(),
        "interior comp == 15 (LZ4)"
    );
    assert_eq!(
        ind.lsize,
        1 << 17,
        "interior lsize == 128 KiB (dn_indblkshift 17)"
    );
    assert!(
        ind.psize > 0 && ind.psize < ind.lsize,
        "interior: 0 < psize < lsize (LZ4 stored)"
    );
    assert_eq!(
        ind.psize % (LZ4_MIN_ALLOC as u64),
        0,
        "interior psize is an alloc-unit multiple"
    );

    // Walk the interior's ordered leaves and pin each of them (C compresses
    // every MOS block — the root, the dnode array, and the interior alike).
    let ind_bytes = lz4_decompress(
        &read_block(&mem, ind.blk_dva[0].offset, ind.psize as usize),
        ind.lsize as usize,
    )
    .expect("interior decompresses");
    let mut leaves: Vec<BlkPtr> = Vec::new();
    for chunk in ind_bytes.chunks_exact(core::mem::size_of::<BlkPtrRaw>()) {
        let bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
        if bp.is_hole() {
            break;
        }
        leaves.push(bp);
    }
    assert!(!leaves.is_empty(), "the interior names at least one leaf");

    let mut total_live = 0u64;
    for (i, bp) in leaves.iter().enumerate() {
        assert_eq!(
            bp.compress,
            ZioCompress::Lz4.as_u8(),
            "dnode-array {i} comp == 15 (LZ4)"
        );
        assert_eq!(bp.lsize, 1 << 14, "dnode-array {i} lsize == 16 KiB");
        assert!(
            bp.psize > 0 && bp.psize < bp.lsize,
            "dnode-array {i}: 0 < psize < lsize (LZ4 stored)"
        );
        assert_eq!(
            bp.psize % (LZ4_MIN_ALLOC as u64),
            0,
            "dnode-array {i} psize is an alloc-unit multiple"
        );
        // The stored bytes decode to a 16 KiB array; the leaf's `fill`
        // names its live-dnode count (empty ranges — the 64–127 slot
        // churn — allocate the block with `fill == 0`).
        let raw = read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize);
        let block = lz4_decompress(&raw, 1 << 14).expect("dnode-array decompresses");
        let live = (0..((1 << 14) / DNODE_MIN_SIZE))
            .filter(|&slot| {
                DnodePhys::from_bytes(&block[slot * DNODE_MIN_SIZE..(slot + 1) * DNODE_MIN_SIZE])
                    .dn_type
                    != ot::NONE
            })
            .count() as u64;
        assert_eq!(live, bp.fill, "dnode-array {i}: live slots == fill");
        total_live += live;
    }
    // The interior's `fill` is the sum of its children's fills (C
    // `dnode.c` interior accounting, not a child count) — the whole
    // live-dnode set of the MOS.
    assert_eq!(
        ind.fill, total_live,
        "interior fill == sum of the leaf fills"
    );
    assert!(
        total_live >= 1,
        "the dnode array holds at least one live dnode"
    );
}

/// D5: the root dataset is **zapified** — its dnode type is
/// `DMU_OTN_ZAP_METADATA` (196, C `dsl_dataset_activate_feature` →
/// `dmu_object_zapify`, dmu_object.c:459) with the `dsl_dataset_phys_t`
/// bonus type (16) intact (the oracle image's obj 54) — and its
/// per-dataset feature ZAP carries the two `PER_DATASET` seed entries
/// (`userobj_accounting` / `project_quota`, C `zfeature_common.c:617-662`),
/// both value `0`.
#[test]
pub(super) fn parity_o1_d5_root_ds_zapified() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (pool, root) = new_layout_pool(mem.clone());
    let root_ds = pool.root_dsobj();

    let dn = mos_dnodes(&mem, &root)
        .into_iter()
        .find(|(id, _, _)| *id == root_ds)
        .expect("the root ds dnode is in the array");
    assert_eq!(
        dn.1,
        ot::ZAP_METADATA,
        "the root ds dnode type == 196 (zapified)"
    );
    assert_eq!(
        dn.2,
        ot::DSL_DATASET,
        "the root ds bonus type == 16 (dsl_dataset_phys)"
    );
    // Finding #4: the zapified root ds dnode's block is the 512 B micro
    // size (C `dsl_dataset_activate_feature` → `dmu_object_zapify` →
    // `zap_create` → `blocksize == 0` → `SPA_MINBLOCKSIZE`,
    // `dnode.c:733`) — not the objset's 4 KiB default.
    let mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    assert_eq!(
        mos.object_blocksize(root_ds),
        Some(MIN_BLKSIZE),
        "the root ds ZAP block == 512 B micro"
    );

    // Its per-dataset feature ZAP (the oracle's root-ds block 0) holds the
    // two `PER_DATASET` seed entries, both value `0` (C `zap_add(..., 8,
    // 1, &zero)`). The other per-dataset feature (`encryption`) is
    // inactive on a fresh unencrypted pool, so it is absent.
    let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
    let mut zap =
        Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, root_ds, &io).expect("the root ds ZAP opens");
    assert_eq!(
        zap.lookup(b"org.zfsonlinux:userobj_accounting", &io)
            .expect("userobj_accounting"),
        0,
        "userobj_accounting seed == 0"
    );
    assert_eq!(
        zap.lookup(b"org.zfsonlinux:project_quota", &io)
            .expect("project_quota"),
        0,
        "project_quota seed == 0"
    );
}

/// D5: the origin snapshot's clone bookkeeping — its
/// `ds_next_clones_obj` (a `DMU_OT_NEXT_CLONES` ZAP, type 37) and the
/// origin dir's `dd_clones` (a `DMU_OT_DSL_CLONES` ZAP, type 52) — each
/// seeded with exactly the clone's dsobj (the root ds, C
/// `zap_add_int(dsobj)`, dsl_dataset.c:1256-1285), and the root dir's
/// `dd_origin_obj` naming the origin snap (the oracle image's obj 54/58/59
/// wiring).
#[test]
pub(super) fn parity_o1_d5_clone_zaps_seeded() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (pool, root) = new_layout_pool(mem.clone());
    let root_ds = pool.root_dsobj();

    let datasets = pool.datasets();
    let origin_head = datasets
        .iter()
        .find(|(_, d)| d.name == "$ORIGIN")
        .map(|(k, _)| *k)
        .expect("the $ORIGIN head dataset");
    let origin_snap = datasets
        .iter()
        .find(|(_, d)| d.name == "$ORIGIN@$ORIGIN")
        .map(|(k, _)| *k)
        .expect("the $ORIGIN origin snap");
    let origin_dir = datasets.get(&origin_head).expect("the head").ds.ds_dir_obj;
    let root_dir = datasets.get(&root_ds).expect("the root").ds.ds_dir_obj;

    // The on-disk wiring (read back through the MOS, not the in-memory
    // map): the origin snap's bonus names the NEXT_CLONES ZAP, the origin
    // dir's bonus names the DSL_CLONES ZAP, and the root dir's bonus names
    // the origin snap as its origin.
    let mut mos =
        Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec).expect("the MOS");
    let snap_phys = DslDatasetPhys::from_bytes(
        &mos.bonus(origin_snap, &pool.arc, TXG, &pool.exec)
            .expect("origin snap bonus"),
    );
    let next_clones = snap_phys.ds_next_clones_obj;
    assert_ne!(next_clones, 0, "the origin snap names its NEXT_CLONES ZAP");
    let odir_phys = DslDirPhys::from_bytes(
        &mos.bonus(origin_dir, &pool.arc, TXG, &pool.exec)
            .expect("origin dir bonus"),
    );
    let clones = odir_phys.dd_clones;
    assert_ne!(clones, 0, "the origin dir names its DSL_CLONES ZAP");
    let rdir_phys = DslDirPhys::from_bytes(
        &mos.bonus(root_dir, &pool.arc, TXG, &pool.exec)
            .expect("root dir bonus"),
    );
    assert_eq!(
        rdir_phys.dd_origin_obj, origin_snap,
        "the root dir's origin is the origin snap"
    );

    // The two ZAPs' dnodes carry the exact C types (37 / 52)...
    let dnodes = mos_dnodes(&mem, &root);
    let nc_type = dnodes
        .iter()
        .find(|(id, _, _)| *id == next_clones)
        .map(|(_, t, _)| *t)
        .expect("the NEXT_CLONES ZAP is a dnode");
    assert_eq!(
        nc_type,
        ot::NEXT_CLONES,
        "the origin snap's next_clones is a type-37 ZAP"
    );
    let cl_type = dnodes
        .iter()
        .find(|(id, _, _)| *id == clones)
        .map(|(_, t, _)| *t)
        .expect("the DSL_CLONES ZAP is a dnode");
    assert_eq!(
        cl_type,
        ot::DSL_CLONES,
        "the origin dir's dd_clones is a type-52 ZAP"
    );

    // ...and each holds exactly one entry: `{hex(root_ds) -> root_ds}`
    // (C `zap_add_int(dsobj)` — `snprintf("%llx", dsobj)` + `zap_add(...,
    // name, 8, 1, &value)`).
    let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
    for zobj in [next_clones, clones] {
        let mut zap =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, zobj, &io).expect("the clone ZAP opens");
        assert_eq!(
            zap.count(&io).expect("count"),
            1,
            "clone ZAP {zobj} holds exactly one entry"
        );
        let key = zap_map_key(root_ds);
        assert_eq!(
            zap.lookup(&key, &io).expect("the seed entry"),
            root_ds,
            "clone ZAP {zobj} names the clone (the root ds)"
        );
    }
}

/// D5: the raw on-disk type histogram closes the four L1 DELTAs against
/// the C oracle — the root ds moves off `DSL_DATASET` (16) onto
/// `ZAP_METADATA` (196), and the two clone ZAPs add `NEXT_CLONES` (37)
/// and `DSL_CLONES` (52): 16×2, 37×1, 52×1, 196×11 (the zapified root ds
/// + the four feature ZAPs + the four vdev ZAPs + the two leaf ZAPs).
#[test]
pub(super) fn parity_o1_d5_type_histogram() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let (_pool, root) = new_layout_pool(mem.clone());
    let dnodes = mos_dnodes(&mem, &root);
    let count = |t: u8| dnodes.iter().filter(|(_, ty, _)| *ty == t).count();
    assert_eq!(
        count(ot::DSL_DATASET),
        2,
        "exactly 2 plain DSL_DATASET dnodes (the $ORIGIN head + snap)"
    );
    assert_eq!(
        count(ot::NEXT_CLONES),
        1,
        "exactly 1 NEXT_CLONES (type 37) ZAP"
    );
    assert_eq!(
        count(ot::DSL_CLONES),
        1,
        "exactly 1 DSL_CLONES (type 52) ZAP"
    );
    assert_eq!(
        count(ot::ZAP_METADATA),
        11,
        "11 ZAP-META (type 196) dnodes (the zapified root ds + the 10 ZAPs)"
    );
}

#[test]
pub(super) fn create_with_config_seeds_the_deadlists() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");

    // The root's and `$ORIGIN` head's deadlist ZAPs carry the C
    // `dsl_deadlist_add_key` seed entry — mintxg `0` (C `zap_add_int_key`:
    // ASCII hex, NUL-padded to 8 bytes) naming an empty bpobj (C
    // `bpobj_alloc` form: the 48-byte `bpobj_phys_t` bonus; a deadlist's
    // own would be 320). `0` (the origin snapshot's `ds_prev_snap_txg`)
    // is strictly below every blkptr birth (>= 1), which C's
    // `dsl_deadlist_insert` requires as the entry *before* the birth —
    // a lone key AT the birth still panics — so this entry is a C parity
    // pin.
    let io = ZapIo::new(TXG, &pool.arc, &pool.exec);
    for (dlist, dlbp) in [(56u64, 57u64), (49u64, 50u64)] {
        let mut zap =
            Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, dlist, &io).expect("the deadlist ZAP opens");
        let key = deadlist_key(0);
        let value = zap
            .lookup(&key, &io)
            .unwrap_or_else(|_| panic!("deadlist {dlist} is missing the mintxg-0 seed key"));
        assert_eq!(
            value, dlbp,
            "deadlist {dlist}'s seed key names its empty bpobj"
        );
        let mut mos = Objset::open((*pool.sb).clone(), &pool.arc, MOS_OBJSET_ID, TXG, &pool.exec)
            .expect("the MOS");
        assert_eq!(
            mos.bonus(dlbp, &pool.arc, TXG, &pool.exec)
                .map(|b| b.len())
                .unwrap_or(0),
            FREE_BPOBJ_BONUS_LEN,
            "the seed value is a bpobj (48-byte bonus), not the deadlist ZAP (320)"
        );
    }

    // The origin snap's deadlist (obj 47 — the head's pre-snapshot
    // deadlist, now the snap's) is the C-parity **empty** ZAP:
    // no seed entry at all (the snapshot inherits the head's
    // pre-snapshot, empty, deadlist — C allocates no bpobj for it).
    let mut zap =
        Zap::open((*pool.sb).clone(), MOS_OBJSET_ID, 47, &io).expect("the snap deadlist ZAP opens");
    assert!(
        zap.lookup(&deadlist_key(0), &io).is_err(),
        "the origin snap's deadlist stays empty (no seeded key)"
    );
}

#[test]
pub(super) fn create_installs_the_c_space_allocator() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");

    // A B→A-created pool installs the C-compatible space allocator as the
    // pool's source of truth for space (K9 Work Item E), replacing the
    // legacy bump allocator and the superblock blob at `SUPERBLOCK_OFFSET`.
    let group = pool
        .sb()
        .c_space
        .as_ref()
        .and_then(|s| s.first())
        .expect("a B→A-created pool installs a C space allocator");

    // The MOS object graph (the dnode records + C-MOS blocks allocated
    // during create) consumed space — a created pool is NOT "entirely
    // free" (the C allocator hands out space from asize 0 up as the graph
    // is built, unlike the legacy bump allocator's 1 MiB `DATA_START`).
    assert!(group.num_metaslabs() >= 1, "at least one metaslab");
    assert!(
        group.alloc_space() > 0,
        "the MOS object graph consumed space"
    );
    // The front unit (asize 0) is the first real allocation (C allocates
    // from asize 0 up — OX's replica arrays store offsets +1, so a live
    // replica at offset 0 is distinguishable from the "no replica" sentinel
    // and needs no permanent reservation).
    assert!(
        group.is_allocated(0),
        "asize 0 is the first real allocation (C allocates from asize 0 up)"
    );

    // The space accounting is self-consistent: free + alloc == the pool's
    // total (the geometry's `asize`).
    assert_eq!(
        group.free_space() + group.alloc_space(),
        VDEV,
        "free + alloc == the pool's total space"
    );
}

#[test]
pub(super) fn create_allocates_via_the_c_map() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");
    let before = pool.free_space();

    // A new allocation routes to the C space map (not the legacy bump
    // allocator) and is marked allocated there.
    let (vdev, off) = pool.sb.alloc_block(4096).expect("the allocation");
    assert_eq!(vdev, 0, "single-top pool allocates from top 0");
    {
        let group = pool
            .sb()
            .c_space
            .as_ref()
            .and_then(|s| s.first())
            .expect("the C space allocator");
        assert!(
            group.is_allocated(off),
            "the allocated offset is marked in the C space map"
        );
    }
    assert_eq!(
        pool.free_space(),
        before - 4096,
        "the free space decreases by the allocated size"
    );

    // The metaslab holding the allocation is no longer all-free, so
    // `encode_maps` emits a space-map object for it (the lazy-open
    // contract: an all-free metaslab has no object, a dirty one does).
    {
        let group = pool
            .sb()
            .c_space
            .as_ref()
            .and_then(|s| s.first())
            .expect("the C space allocator");
        assert!(
            group.encode_maps(1 << 14).iter().any(|m| m.is_some()),
            "a dirty metaslab produces a space-map object"
        );
    }
}

#[test]
pub(super) fn create_alloc_free_roundtrip_is_consistent() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");
    let before = pool.free_space();

    // Allocate two blocks through the routing entry point; each lowers the
    // free space by exactly its (unit-rounded) size.
    let a = pool.sb.alloc_block(4096).expect("alloc a");
    let b = pool.sb.alloc_block(8192).expect("alloc b");
    assert_ne!(a.1, b.1, "distinct allocations land at distinct offsets");
    assert_eq!(
        pool.free_space(),
        before - 4096 - 8192,
        "the free space tracks the two allocations"
    );

    // Free one block: exactly its space returns (no leak, no double count).
    pool.sb.free_block(a.0, a.1, 4096).unwrap();
    assert_eq!(
        pool.free_space(),
        before - 8192,
        "freeing one block restores exactly its space"
    );
}

#[test]
pub(super) fn create_yields_root_dataset_and_name_zap() {
    let mut pool = make_pool();
    assert_eq!(pool.datasets().len(), 1);
    let root = pool.root_dsobj();
    let ds = pool.dataset(root).expect("root dataset");
    assert_eq!(ds.name, "tank");
    assert_eq!(ds.dd.dd_head_dataset_obj, root);
    assert_eq!(
        ds.props.get("mountpoint").expect("mountpoint"),
        DslPropValue::Str("/".to_string())
    );
    // MOS holds exactly the name ZAP and the root dataset.
    assert_eq!(pool.used_space(), 2 * DSL_DATASET_SPACE);
    assert_eq!(
        pool.name_lookup("free_bpobj", TXG).expect("name map"),
        Some(1)
    );
    assert_eq!(pool.name_lookup("tank", TXG).expect("name map"), Some(root));
    assert_eq!(pool.name_lookup("nope", TXG).expect("name map"), None);
}

#[test]
pub(super) fn feature_stats_is_the_union_of_both_feature_zaps() {
    let mem = Arc::new(Mutex::new(alloc::vec![0u8; VDEV as usize]));
    let pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        entropy(),
        TXG,
    )
    .expect("create_with_config");

    let stats = pool.feature_stats(TXG).expect("feature_stats");
    // A fresh OX pool enables all 47 module features (25 for_read + 22
    // for_write), so the union has exactly 47 GUID entries — the count
    // `zpool status`'s `FEAT_DISABLED` gate (libzfs `ZPOOL_FEATURE_STATS_
    // REQUIRED`) requires to suppress the block.
    assert_eq!(stats.len(), 47, "fresh pool carries all 47 module features");
    // Spot-check the union spans both ZAPs with their on-disk refcounts
    // (C `feature_sync`: `zap_update(zh, fi_guid, 8, 1, \u0026refcount)`).
    assert_eq!(
        stats.get_u64("org.illumos:lz4_compress"),
        Some(1),
        "a for_read feature is in the union with its refcount"
    );
    assert_eq!(
        stats.get_u64("com.delphix:spacemap_histogram"),
        Some(6),
        "a for_write feature is in the union with its refcount"
    );
}

// -- K8a: the C-compatible MOS root (PLAN_K8 §2 Step 1) --------------

#[test]
pub(super) fn assemble_mos_root_is_a_valid_objset_header() {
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
    let root = pool.assemble_mos_root(TXG).expect("assemble mos root");

    // The root blkptr (for `ub_rootbp`): a non-HOLE, LZ4-compressed,
    // Fletcher4-verified, level-0 `DMU_OT_OBJSET` block stored at its
    // alloc-unit-rounded compressed size (C `zio_write_compress`,
    // `dmu_objset.c:648` compress = ON for the MOS).
    assert!(!root.is_hole(), "root must be non-HOLE");
    assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
    assert_eq!(root.level, 0, "root is a level-0 block");
    assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
    assert_eq!(
        root.psize % (LZ4_MIN_ALLOC as u64),
        0,
        "psize is an alloc-unit multiple"
    );
    assert!(
        root.psize > 0 && root.psize < root.lsize,
        "0 < psize < lsize (LZ4 stored)"
    );
    assert_eq!(
        root.checksum,
        ZioChecksum::Fletcher4.as_u8(),
        "checksum == fletcher4"
    );
    assert_eq!(root.compress, ZioCompress::Lz4.as_u8(), "LZ4-compressed");

    // The stored bytes at the root DVA decode as an LZ4 block that
    // expands to an `objset_phys_t` whose `os_meta_dnode` is a valid
    // `DMU_OT_DNODE` dnode (the shape C's `dmu_objset_open_impl` →
    // `dnode_special_open` expects; C reads it back through the ARC
    // decompress path).
    let raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let os = ObjsetPhys::from_bytes(
        &lz4_decompress(&raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
    );
    assert_eq!(os.os_type, 1, "MOS os_type == DMU_OST_META (1)");
    let mdn = os.os_meta_dnode;
    assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
    assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
    assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
    assert_eq!(mdn.dn_datablkszsec, 32, "dn_datablkszsec == 32");
    // The live objects are 1 (name ZAP skeleton) and 32 (the root dataset —
    // the chunk model's first allocation, parity plan §1.8-A; ids 2–31 are
    // C's never-allocated churn). Object ids index the array sparsely (slot
    // = objid × 512), so 33 slots span two 16 KiB blocks (slots 0–31 and
    // 32–63): block 0 holds obj 1, block 1 holds obj 32.
    assert_eq!(
        mdn.dn_nlevels, 1,
        "two array blocks fit in the tail's level"
    );
    assert_eq!(
        mdn.dn_nblkptr, 2,
        "one level-0 block per 32 slots: objs 1 and 32"
    );
    assert_eq!(
        mdn.dn_maxblkid, 1,
        "largest allocated array-block id (obj 32 is in block 1; C's \
         dn_maxblkid bounds level-0 block ids, not object ids)"
    );
    let l0 = mdn.blkptr(0);
    assert!(
        !l0.is_hole(),
        "meta-dnode blkptr[0] (the dnode array) non-HOLE"
    );
    assert_eq!(
        l0.type_,
        ot::DNODE,
        "dnode-array block type == DMU_OT_DNODE"
    );
    assert_eq!(l0.level, 0, "dnode-array is level 0");
    assert_eq!(l0.lsize, 1 << 14, "dnode-array block is 16 KiB");
    assert_eq!(l0.checksum, ZioChecksum::Fletcher4.as_u8());
    assert_eq!(
        l0.compress,
        ZioCompress::Lz4.as_u8(),
        "dnode-array block LZ4-compressed (C compresses every MOS block)"
    );
    assert_eq!(
        l0.psize % (LZ4_MIN_ALLOC as u64),
        0,
        "dnode-array psize is an alloc-unit multiple"
    );
    assert!(
        l0.psize > 0 && l0.psize < l0.lsize,
        "0 < dnode-array psize < lsize (LZ4 stored)"
    );
    // The stored leaf decodes back to a full 16 KiB dnode-array block
    // (the legacy `DslPool::create` pool may pack zero live dnodes into it —
    // the shape pins, not a specific object count).
    let raw0 = read_block(&mem, l0.blk_dva[0].offset, l0.psize as usize);
    let leaf = lz4_decompress(&raw0, 1 << 14).expect("leaf decompresses");
    assert_eq!(leaf.len(), 1 << 14, "the leaf expands to the full 16 KiB");
}

#[test]
pub(super) fn data_objset_is_a_valid_zfs_objset_and_wired() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create_with_config(
        "tank",
        &[1, 2, 3, 4],
        VDEV,
        ASHIFT,
        None,
        &test_zaps(),
        NOW,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
        TXG,
    )
    .expect("create_with_config");
    let root = pool
        .assemble_data_objset_root(TXG)
        .expect("assemble data objset");
    pool.wire_root_dataset_bp(TXG, root).expect("wire ds_bp");

    // A non-HOLE, level-0 `DMU_OT_OBJSET` block — the per-dataset data
    // objset (distinct from the MOS root). C `dmu_write_policy` (`ismd`:
    // the objset root is a metadata block) ⇒ **LZ4** even on a
    // `compression=off` pool (Finding #1) — the same stored shape as the MOS
    // root (the 4 KiB `objset_phys_t` is ~all zeros and compresses to the
    // 512-byte min alloc).
    assert!(!root.is_hole(), "data objset root must be non-HOLE");
    assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
    assert_eq!(root.level, 0, "root is a level-0 block");
    assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
    assert_eq!(
        root.compress,
        ZioCompress::Lz4.as_u8(),
        "rootbp comp == 15 (LZ4) — Finding #1"
    );
    assert!(
        root.psize < root.lsize && root.psize % (LZ4_MIN_ALLOC as u64) == 0,
        "0 < psize < lsize, an alloc-unit multiple (LZ4 stored)"
    );

    // The block decompresses to an `objset_phys_t` with `os_type == 2`
    // (DMU_OST_ZFS) and the golden ZPL meta-dnode (C's fresh-dataset
    // shape: `dn_nlevels == 6`, 128 KiB interiors, 16 KiB dnode arrays).
    let raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let bytes = lz4_decompress(&raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses");
    let os = ObjsetPhys::from_bytes(&bytes);
    assert_eq!(os.os_type, 2, "data objset os_type == DMU_OST_ZFS (2)");
    assert_eq!(
        root.fill,
        crate::dsl::zpl_fixture::ROOT_FILL,
        "root fill == 6 (C's value for this tree)"
    );
    let mdn = os.os_meta_dnode;
    assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
    assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
    assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
    assert_eq!(mdn.dn_nlevels, 6, "golden ZPL tree: dn_nlevels == 6");
    // C's fresh meta-dnode exposes all `DN_MAX_NBLKPTR == 3` top-level
    // slots (slot 0 → L5, slots 1/2 holes); `0` trips C's open-path
    // `dn_nblkptr >= 1` check (the `zdb` `SIGABRT`).
    assert_eq!(
        mdn.dn_nblkptr, DN_MAX_NBLKPTR as u8,
        "DN_MAX_NBLKPTR top-level slots (C dnode_allocate)"
    );
    // Slot 0 is the level-5 block (C: `type == DNODE`, `level == 5`,
    // `fill == 6`); the other two slots are holes.
    let l5 = mdn.blkptr(0);
    assert!(!l5.is_hole(), "meta-dnode slot 0 (L5) non-HOLE");
    assert_eq!(l5.type_, ot::DNODE, "slot 0 type == DMU_OT_DNODE");
    assert_eq!(l5.level, 5, "slot 0 points at level 5");
    assert_eq!(
        l5.fill,
        crate::dsl::zpl_fixture::LEVEL_FILL,
        "slot 0 fill == 6"
    );
    assert!(mdn.blkptr(1).is_hole(), "slot 1 is a hole");
    assert!(mdn.blkptr(2).is_hole(), "slot 2 is a hole");

    // The root dataset's (obj 15) bonus now points at the data objset
    // (C `dmu_objset_hold` reads `ds_bp` to open the per-dataset objset
    // instead of a zero one — the SIGABRT fix).
    let root_ds = pool.root_dsobj();
    let ds = pool.dataset(root_ds).expect("root dataset");
    let bp = BlkPtr::from_raw(ds.ds.ds_bp);
    assert!(!bp.is_hole(), "ds_bp must be non-HOLE after wiring");
    assert_eq!(bp.blk_dva[0].offset, root.blk_dva[0].offset);
}

/// I2 decode bar — the B→A **child** path: a `create_dataset`-made (non-root)
/// dataset, once `sync` wires its data objset, decodes to the full I0 golden
/// ZPL skeleton. This is the exact invariant I2 must preserve (and replace
/// with a native emission): the meta-dnode tree, the six live dnode records
/// (type / block size / bonus / bonus-type / extent), the 13-entry master
/// node with its C object-number values, the 22-entry SA registry, and the
/// 1-entry SA layouts fat ZAP.
///
/// Object ids are the golden's here (the byte-copy re-emits the fixed
/// skeleton verbatim); the assertions are structural (types, sizes, counts,
/// values) — I2's native emission claims fresh ids, so nothing below is
/// id-pinned (the same bar the I1 `create_zpl` test applies to the live
/// engine path).
#[test]
pub(super) fn child_dataset_data_objset_decodes_to_the_golden_skeleton() {
    use crate::zap::abi::{MzapEntPhys, MzapHeader, ZapHeader, ZAP_MAGIC, ZBT_HEADER, ZBT_MICRO};

    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _mos_root) = new_layout_pool(mem.clone());
    pool.create_dataset("data", TXG).expect("create tank/data");
    // The K4 sync: wire the child's data objset (the byte-copy) + re-pack the
    // MOS dnode array so the child is C-visible (`zfs list` won't abort on a
    // HOLE `ds_bp`).
    pool.sync(TXG)
        .expect("sync (K4 wires the child data objset)");

    // The child's wired data-objset root (the C-visible `ds_bp`).
    let child_dsobj = pool
        .datasets
        .values()
        .find(|d| d.name == "tank/data")
        .expect("tank/data")
        .dsobj;
    let root = BlkPtr::from_raw(
        pool.dataset(child_dsobj)
            .expect("the child dataset")
            .ds
            .ds_bp,
    );
    assert!(!root.is_hole(), "child ds_bp non-HOLE after sync");
    assert_eq!(root.type_, ot::OBJSET, "root block type == DMU_OT_OBJSET");
    assert_eq!(root.level, 0, "root is a level-0 block");
    assert_eq!(root.lsize, OBJSET_PHYS_SIZE_V3 as u64, "lsize == 4096");
    assert_eq!(
        root.compress,
        ZioCompress::Lz4.as_u8(),
        "root is LZ4 (C `dmu_write_policy` `ismd`)"
    );

    // 1) The objset root: `os_type == 2` + the golden 6-level meta-dnode.
    let root_bytes = lz4_decompress(
        &read_block(&mem, root.blk_dva[0].offset, root.psize as usize),
        OBJSET_PHYS_SIZE_V3,
    )
    .expect("root decompresses");
    let os = ObjsetPhys::from_bytes(&root_bytes);
    assert_eq!(os.os_type, 2, "os_type == DMU_OST_ZFS (2)");
    let mdn = os.os_meta_dnode;
    assert_eq!(mdn.dn_type, ot::DNODE, "meta-dnode type == DMU_OT_DNODE");
    assert_eq!(mdn.dn_nlevels, 6, "dn_nlevels == 6 (golden ZPL tree)");
    assert_eq!(mdn.dn_indblkshift, 17, "interior block shift == 128 KiB");
    assert_eq!(mdn.dblksz(), 1 << 14, "data block size == 16 KiB");
    assert_eq!(
        mdn.dn_nblkptr, DN_MAX_NBLKPTR as u8,
        "DN_MAX_NBLKPTR top slots"
    );
    let l5 = mdn.blkptr(0);
    assert!(!l5.is_hole(), "meta slot 0 (L5) non-HOLE");
    assert_eq!(l5.type_, ot::DNODE, "L5 block type");
    assert_eq!(l5.level, 5, "L5 block level");
    assert!(mdn.blkptr(1).is_hole(), "meta slot 1 is a hole");
    assert!(mdn.blkptr(2).is_hole(), "meta slot 2 is a hole");

    // 2) Descend the single chain L5 → … → L1 → [leafA, leafB]. Each interior
    //    is a 128 KiB block whose slot 0 is the next child; L1's blkptrs are
    //    the two dnode-array leaves.
    const BPRAW: usize = core::mem::size_of::<BlkPtrRaw>();
    let ind_size = (1u64 << mdn.dn_indblkshift) as usize;
    let mut bp = l5;
    let mut lvl = 5;
    let mut leaves: Vec<BlkPtr> = Vec::new();
    loop {
        let blk = lz4_decompress(
            &read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize),
            ind_size,
        )
        .unwrap_or_else(|e| panic!("L{lvl} decompresses: {e:?}"));
        if lvl == 1 {
            for chunk in blk.chunks_exact(BPRAW) {
                let lbp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
                if lbp.is_hole() {
                    break;
                }
                leaves.push(lbp);
            }
            break;
        }
        bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(&blk[..BPRAW]));
        assert!(!bp.is_hole(), "L{lvl} slot 0 (L{}) non-HOLE", lvl - 1);
        lvl -= 1;
    }
    assert_eq!(leaves.len(), 2, "the two dnode-array leaves (leafA, leafB)");

    // Decode one dnode record from its leaf (slot = objid % 32, leaf index
    // = objid / 32) and one external block (decompressed to the blkptr's
    // logical size).
    let leaf_bytes = |leaf: &BlkPtr| -> Vec<u8> {
        lz4_decompress(
            &read_block(&mem, leaf.blk_dva[0].offset, leaf.psize as usize),
            (1u64 << 14) as usize,
        )
        .expect("leaf decompresses")
    };
    let dnode_at = |objid: u64| -> DnodePhys {
        let leaf = &leaves[(objid / 32) as usize];
        let slot = (objid % 32) as usize;
        let bytes = leaf_bytes(leaf);
        let off = slot * DNODE_MIN_SIZE;
        DnodePhys::from_bytes(&bytes[off..off + DNODE_MIN_SIZE])
    };
    let ext_block = |bp: &BlkPtr| -> Vec<u8> {
        lz4_decompress(
            &read_block(&mem, bp.blk_dva[0].offset, bp.psize as usize),
            bp.lsize as usize,
        )
        .expect("external block decompresses")
    };
    // The used inline entries of a micro ZAP block, as (name, value).
    let micro_entries = |block: &[u8]| -> Vec<(String, u64)> {
        let hdr = MzapHeader::from_bytes(&block[..64]);
        assert_eq!(hdr.mz_block_type, ZBT_MICRO, "a micro ZAP block");
        let mut out = Vec::new();
        for chunk in block[64..].chunks_exact(64) {
            let ent = MzapEntPhys::from_bytes(chunk);
            if ent.is_used() {
                out.push((
                    String::from_utf8_lossy(ent.name()).into_owned(),
                    ent.mze_value,
                ));
            }
        }
        out
    };

    // 3) The six live dnode records (the golden's object set).
    // obj 1 — the master node (a 1 KiB micro ZAP, one external block).
    let o1 = dnode_at(1);
    assert_eq!(
        o1.dn_type,
        ot::MASTER_NODE,
        "obj 1 type == MASTER_NODE (21)"
    );
    assert_eq!(o1.dblksz(), 1024, "obj 1 dblksz == 1 KiB");
    assert_eq!(
        o1.dn_maxblkid, 0,
        "obj 1 extent: one external block (blkid 0)"
    );
    assert_eq!(o1.dn_bonuslen, 0, "obj 1: no bonus");
    // obj 32 — the SA master node (512 B, embedded in the dnode).
    let o32 = dnode_at(32);
    assert_eq!(
        o32.dn_type,
        ot::SA_MASTER_NODE,
        "obj 32 type == SA_MASTER_NODE (45)"
    );
    assert_eq!(o32.dblksz(), 512, "obj 32 dblksz == 512");
    assert_eq!(o32.dn_maxblkid, 0, "obj 32: embedded (no external block)");
    assert_eq!(o32.dn_bonuslen, 0, "obj 32: no bonus");
    // obj 33 — the delete queue (512 B, embedded).
    let o33 = dnode_at(33);
    assert_eq!(
        o33.dn_type,
        ot::UNLINKED_SET,
        "obj 33 type == UNLINKED_SET (22)"
    );
    assert_eq!(o33.dblksz(), 512, "obj 33 dblksz == 512");
    assert_eq!(o33.dn_maxblkid, 0, "obj 33: embedded");
    // obj 34 — the root znode (an SA bonus, the ZPL layout-2 shape).
    let o34 = dnode_at(34);
    assert_eq!(
        o34.dn_type,
        ot::DIRECTORY_CONTENTS,
        "obj 34 type == DIRECTORY_CONTENTS (20)"
    );
    assert_eq!(o34.dblksz(), 512, "obj 34 dblksz == 512");
    assert_eq!(o34.dn_maxblkid, 0, "obj 34: embedded");
    // NOTE — 168 vs 176 (RESOLVED: C-source-grounded + A.2 live-C
    // confirmed). The bonus is the root dir's SA layout-2 record: 8-byte
    // `sa_hdr_phys_t` (magic `0x2F505A`, layout 2, var-len ACL length) +
    // 136 B fixed in-band attrs + the variable-length `ZPL_DACL_ACES`
    // attr (the root dir's POSIX ACL). Each ACE is 8 B (`zfs_ace_hdr_t`:
    // `z_type` u16 + `z_flags` u16 + `z_access_mask` u32,
    // `zfs-2.4.4/include/sys/zfs_acl.h:68`). The byte-copy fixture
    // (`zzz4`) carries a 3-ACE ACL (24 B → bonuslen 168); the I0 golden
    // zdb (`tests/parity/golden/i0_golden_data.dddd.txt`) records a
    // 4-ACE ACL (32 B → bonuslen 176, the extra ACE being a mask entry).
    // Both are valid C 2.4.4 root-dir ACL shapes — a per-pool
    // configuration difference, NOT a stale field. A.2's live-C check
    // (`zdb -dddd i2a2probe/data`, rc=0, line 77 "168 bonus System
    // attributes") empirically confirmed C 2.4.4 accepts the byte-copy's
    // 168-byte / 3-ACE bonus. We assert the byte-copy's actual value
    // (168); the decode bar verifies the shape (magic, layout, hdr size,
    // fixed in-band), so the ACE count is the only free variable.
    assert_eq!(
        o34.dn_bonuslen, 168,
        "obj 34 bonuslen == 168 (byte-copy `zzz4`, A.2 live-C confirmed; the I0 golden zdb says 176 — a 4-ACE vs 3-ACE ACL difference, both C-valid)"
    );
    assert_eq!(
        o34.dn_bonustype,
        ot::SA,
        "obj 34 bonustype == DMU_OT_SA (44)"
    );
    // The bonus itself (the SA layout-2 shape): it sits at `DN_BONUS`,
    // after the `dn_nblkptr` blkptr_t's (128 B each in this fork) following
    // the 64-byte core — i.e. core + dn_nblkptr × 128 — and is the root
    // dir's SA record: 8-byte `sa_hdr_phys_t` + 136 B fixed in-band + the
    // variable-length root-dir ACL (`ZPL_DACL_ACES`).
    use crate::sa::abi as sa;
    let leafb = lz4_decompress(
        &read_block(&mem, leaves[1].blk_dva[0].offset, leaves[1].psize as usize),
        (1u64 << 14) as usize,
    )
    .expect("leafB decompresses");
    let o34_raw = &leafb[2 * DNODE_MIN_SIZE..2 * DNODE_MIN_SIZE + DNODE_MIN_SIZE];
    let nblkptr = o34_raw[3] as usize; // `dn_nblkptr`, core offset 3 (fork dnode_phys_t)
    let bonus_start = 64 + nblkptr * 128; // `DN_BONUS`, `sizeof(blkptr_t) == 128`
    let bonuslen = u16::from_le_bytes(o34_raw[10..12].try_into().unwrap()) as usize;
    let bonus = &o34_raw[bonus_start..bonus_start + bonuslen];
    assert_eq!(
        sa::sa_hdr_magic(bonus),
        sa::SA_MAGIC,
        "obj 34 bonus: the SA magic (0x2F505A)"
    );
    assert_eq!(
        sa::sa_layout_num(bonus),
        2,
        "obj 34 bonus: the ZPL layout (2)"
    );
    assert_eq!(
        sa::sa_hdr_size_bytes(bonus) as usize,
        8,
        "obj 34 bonus: an 8-byte sa_hdr_phys_t (one var-len attr)"
    );
    assert_eq!(
        sa::sa_length(bonus, 0) as usize,
        bonuslen - 8 - 136,
        "obj 34 bonus: the ACL length = bonuslen − 8-byte hdr − 136 B fixed in-band"
    );
    // obj 35 — the SA attribute registry (a 1.5 KiB micro ZAP, one block).
    let o35 = dnode_at(35);
    assert_eq!(
        o35.dn_type,
        ot::SA_ATTR_REGISTRATION,
        "obj 35 type == SA_ATTR_REGISTRATION (46)"
    );
    assert_eq!(o35.dblksz(), 1536, "obj 35 dblksz == 1.5 KiB");
    assert_eq!(
        o35.dn_maxblkid, 0,
        "obj 35 extent: one external block (blkid 0)"
    );
    assert_eq!(o35.dn_bonuslen, 0, "obj 35: no bonus");
    // obj 36 — the SA attribute layouts (a 2-block fat ZAP, 16 KiB blocks).
    let o36 = dnode_at(36);
    assert_eq!(
        o36.dn_type,
        ot::SA_ATTR_LAYOUTS,
        "obj 36 type == SA_ATTR_LAYOUTS (47)"
    );
    assert_eq!(o36.dblksz(), 1 << 14, "obj 36 dblksz == 16 KiB");
    assert_eq!(
        o36.dn_maxblkid, 1,
        "obj 36 extent: two external blocks (blkids 0..1)"
    );
    assert_eq!(o36.dn_bonuslen, 0, "obj 36: no bonus");

    // 4) The master node (obj 1): 13 entries, the C object-number values.
    let master = micro_entries(&ext_block(&o1.blkptr(0)));
    assert_eq!(master.len(), 13, "master node: 13 entries");
    let mval = |name: &str| master.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
    assert_eq!(mval("ROOT"), Some(34), "master ROOT == 34");
    assert_eq!(mval("SA_ATTRS"), Some(32), "master SA_ATTRS == 32");
    assert_eq!(mval("DELETE_QUEUE"), Some(33), "master DELETE_QUEUE == 33");
    assert_eq!(mval("VERSION"), Some(5), "master VERSION == 5");

    // 5) The SA registry (obj 35): the 22 `ZPL_*` attributes.
    let reg = micro_entries(&ext_block(&o35.blkptr(0)));
    assert_eq!(reg.len(), 22, "registry: 22 entries");
    for (name, _) in &reg {
        assert!(
            name.starts_with("ZPL_"),
            "registry entry {name} is a ZPL_* attr"
        );
    }

    // 6) The SA layouts (obj 36): a fat ZAP, one entry, a 10-bit pointer table.
    let fhdr = ZapHeader::from_bytes(&ext_block(&o36.blkptr(0))[..104]);
    assert_eq!(fhdr.zap_block_type, ZBT_HEADER, "layouts: a fat ZAP header");
    assert_eq!(fhdr.zap_magic, ZAP_MAGIC, "layouts: the ZAP magic");
    assert_eq!(fhdr.zap_num_entries, 1, "layouts: one entry");
    assert_eq!(fhdr.zap_num_leafs, 1, "layouts: one leaf");
    assert_eq!(
        fhdr.zap_ptrtbl.zt_shift, 10,
        "layouts: a 1024-element pointer table"
    );
}

/// Defect #2 / Finding #3 oracle — the used-space seed: after the full
/// C-MOS commit + sync + final pack, the packed dnode-array block's
/// root-dir (obj 32) and $MOS-dir (obj 35) records must byte-match the
/// in-memory bonuses and carry the honest C `dp_mos_used_delta` seed — the
/// pool's `used_space()` split into the data share (the root dataset's
/// charged ZPL blocks, the root dir's `DD_USED_HEAD` class) and the MOS
/// share (the root dir's `DD_USED_CHILD` / the $MOS dir's `DD_USED_HEAD`),
/// with `comp = used / copies` for the triplicated MOS. The root dataset
/// bonus carries the data share as its ref/comp/uncomp/unique charge
/// (C `dsl_dataset_block_born`). Prints the exact divergent bonus-relative
/// byte ranges on failure.
#[test]
pub(super) fn oracle_root_and_mos_dir_records_match_in_memory() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.sync(TXG).expect("sync");
    pool.rewrite_mos_config(&[9, 9, 9, 9], TXG)
        .expect("config stamp");
    pool.assemble_mos_root(TXG).expect("final pack");
    let root = pool.last_mos_root().expect("final root");

    let root_raw = read_block(&mem, root.blk_dva[0].offset, root.psize as usize);
    let os = ObjsetPhys::from_bytes(
        &lz4_decompress(&root_raw, OBJSET_PHYS_SIZE_V3).expect("root decompresses"),
    );
    let mdn = os.os_meta_dnode;
    // The meta-dnode is level 2 (the C `dnode_new_blkid` promotion): the
    // dnode array lives one level down, behind the `tail[0]` interior. The
    // interior's body is the blkid-ordered set of 16 KiB leaf blocks
    // (arrays 0–4 = objids 0–31, 32–63, 64–95, 96–127, 128–159), so
    // concatenating them in that order keeps the absolute
    // `objid × DNODE_MIN_SIZE` indexing below valid (object ids index the
    // array sparsely, slot = objid × 512; obj 1 alone in array 0, the
    // dirs checked below in array 1).
    let ind = mdn.blkptr(0);
    assert!(!ind.is_hole(), "the interior (tail 0) is non-HOLE");
    let ind_bytes = lz4_decompress(
        &read_block(&mem, ind.blk_dva[0].offset, ind.psize as usize),
        ind.lsize as usize,
    )
    .expect("interior decompresses");
    let mut leaves: Vec<BlkPtr> = Vec::new();
    for chunk in ind_bytes.chunks_exact(core::mem::size_of::<BlkPtrRaw>()) {
        let bp = BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(chunk));
        if bp.is_hole() {
            break;
        }
        leaves.push(bp);
    }
    assert!(
        !leaves.is_empty(),
        "the interior names at least one array block"
    );
    let mut arr = Vec::with_capacity(leaves.len() * (1 << 14));
    for leaf in &leaves {
        let raw = read_block(&mem, leaf.blk_dva[0].offset, leaf.psize as usize);
        arr.extend_from_slice(
            &lz4_decompress(&raw, (1 << 14) as usize).expect("array block decompresses"),
        );
    }

    // The used-space seed (C `dp_mos_used_delta` + `dsl_dataset_block_born`,
    // Finding #3): the pool's space splits into the **data** (the root
    // dataset's charged data objset — the root dir's `DD_USED_HEAD` class)
    // and the **MOS** (the `$MOS` child — the root dir's `DD_USED_CHILD`)
    // : `used = data + mos`, `comp = data_comp + mos_used / copies` (a
    // triplicated MOS block reserves `copies` × its stored size), and the
    // MOS metadata share carries `comp == uncomp`.
    let used = pool.used_space();
    assert!(used > 0, "a fresh pool has allocated space");
    let (data_used, data_comp, data_uncomp) = pool.data_charge_total();
    assert!(data_used > 0, "the ZPL tree's blocks were charged");
    let copies = pool.sb.mos_copies().max(1) as u64;
    let mos_used = used.saturating_sub(data_used);
    let mos_comp = mos_used / copies;
    let root_comp = data_comp.saturating_add(mos_comp);
    let root_uncomp = data_uncomp.saturating_add(mos_comp);
    let check = |objid: u64,
                 expected: &DslDirPhys,
                 label: &str,
                 used_v: u64,
                 comp_v: u64,
                 uncomp_v: u64,
                 head_v: u64,
                 child_v: u64| {
        let rec = &arr[(objid as usize) * DNODE_MIN_SIZE..(objid as usize + 1) * DNODE_MIN_SIZE];
        let phys = DnodePhys::from_bytes(rec);
        assert_eq!(phys.dn_type, ot::DSL_DIR, "{label}: type is dsl_dir");
        assert_eq!(
            phys.dn_bonuslen as usize, DSL_DIR_PHYS_SIZE,
            "{label}: bonuslen == 256"
        );
        assert_eq!(phys.dn_nblkptr, 1, "{label}: nblkptr == 1 (bonus)");
        let on_disk = &rec[192..192 + DSL_DIR_PHYS_SIZE];
        let in_mem = expected.to_bytes();
        if on_disk != in_mem.as_slice() {
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            let mut i = 0;
            while i < on_disk.len() {
                if on_disk[i] != in_mem[i] {
                    let start = i;
                    while i < on_disk.len() && on_disk[i] != in_mem[i] {
                        i += 1;
                    }
                    ranges.push((start, i));
                } else {
                    i += 1;
                }
            }
            panic!("{label}: bonus mismatch; divergent bonus-relative ranges: {ranges:?}");
        }
        // The used-space seed: used / compressed / uncompressed carry the
        // dir's honest split, and the `DD_USED_HEAD` / `DD_USED_CHILD`
        // breakdown classes (offsets 104 / 120) carry the data / MOS
        // shares — summed across both they equal `used_space()`.
        let triple = [used_v, comp_v, uncomp_v]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<u8>>();
        assert_eq!(
            &in_mem[40..64],
            triple.as_slice(),
            "{label}: used/comp/uncomp == honest split"
        );
        assert_eq!(
            &on_disk[40..64],
            triple.as_slice(),
            "{label}: on-disk used/comp/uncomp == honest split"
        );
        assert_eq!(
            &in_mem[104..112],
            &head_v.to_le_bytes(),
            "{label}: breakdown[HEAD] == data share"
        );
        assert_eq!(
            &in_mem[120..128],
            &child_v.to_le_bytes(),
            "{label}: breakdown[CHILD] == MOS share"
        );
    };

    check(
        32,
        &pool.dataset(pool.root_dsobj()).expect("root dataset").dd,
        "root dir (obj 32)",
        used,
        root_comp,
        root_uncomp,
        data_used,
        mos_used,
    );
    // The $MOS dir (obj 35) has no head dataset (no `DslDataset` view),
    // but it carries its own MOS footprint under `DD_USED_HEAD` (used =
    // `mos_used`, comp/uncomp = `mos_used / copies`), so the packed
    // on-disk bytes must carry those.
    let mos_rec = &arr[35 * DNODE_MIN_SIZE..36 * DNODE_MIN_SIZE];
    assert_eq!(
        DnodePhys::from_bytes(mos_rec).dn_type,
        ot::DSL_DIR,
        "obj 35 is dsl_dir"
    );
    let mos_bonus = &mos_rec[192..192 + DSL_DIR_PHYS_SIZE];
    let mos_triple = [mos_used, mos_comp, mos_comp]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect::<Vec<u8>>();
    assert_eq!(
        &mos_bonus[40..64],
        mos_triple.as_slice(),
        "$MOS dir: on-disk used/comp/uncomp == (mos_used, mos_comp, mos_comp)"
    );
    assert_eq!(
        &mos_bonus[104..112],
        &mos_used.to_le_bytes(),
        "$MOS dir: on-disk breakdown[HEAD] == mos_used"
    );

    // The root dataset's own charge (C `dsl_dataset_block_born`, Finding
    // #3): referenced / compressed / uncompressed = the data share, and a
    // fresh dataset's unique == its referenced (every block is unique to
    // the head — no snapshots yet).
    let root_ds = pool.dataset(pool.root_dsobj()).expect("root dataset");
    assert_eq!(
        root_ds.ds.ds_referenced_bytes, data_used,
        "root ds referenced == data charge"
    );
    assert_eq!(
        root_ds.ds.ds_compressed_bytes, data_comp,
        "root ds compressed == data charge"
    );
    assert_eq!(
        root_ds.ds.ds_uncompressed_bytes, data_uncomp,
        "root ds uncompressed == data charge"
    );
    assert_eq!(
        root_ds.ds.ds_unique_bytes, data_used,
        "root ds unique == referenced (fresh dataset)"
    );
}

#[test]
pub(super) fn objset_phys_to_bytes_from_bytes_roundtrip() {
    let mut os = ObjsetPhys::zeroed();
    os.os_meta_dnode.dn_type = ot::DNODE;
    os.os_meta_dnode.dn_maxblkid = 7;
    let mut bp = BlkPtr::ZERO;
    bp.blk_dva[0] = Dva {
        asize: 16384,
        vdev: 3,
        offset: 0xdead_be00, // 512-aligned (Dva stores offset >> SPA_MINBLOCKSHIFT)
        gang: false,
    };
    bp.lsize = 16384;
    bp.psize = 16384;
    os.os_meta_dnode.set_blkptr(0, bp);
    os.os_type = 42;
    let back = ObjsetPhys::from_bytes(&os.to_bytes());
    assert_eq!(back.os_meta_dnode.dn_type, ot::DNODE);
    assert_eq!(back.os_meta_dnode.dn_maxblkid, 7);
    assert_eq!(back.os_meta_dnode.blkptr(0).blk_dva[0].offset, 0xdead_be00);
    assert_eq!(back.os_meta_dnode.blkptr(0).blk_dva[0].vdev, 3);
    assert_eq!(back.os_type, 42);
}

// -- K4: the C-visible MOS refresh + the B→A clobber regression --------

#[test]
pub(super) fn create_then_sync_wires_ds_bp_and_packs_mos() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, root) = new_layout_pool(mem.clone());

    // A fresh child's `ds_bp` is still a hole until the sync commit.
    pool.create_dataset("data", TXG).expect("create the child");
    let child_dsobj = pool.dataset_by_name("tank/data").expect("the child").dsobj;
    assert_eq!(
        pool.dataset(child_dsobj).expect("the child").ds.ds_bp,
        BlkPtrRaw::ZERO,
        "the child ds_bp is a hole before sync"
    );

    pool.sync(TXG).expect("sync");

    // The sync committed the child's data-objset root (a C `zfs list`
    // aborts on the zero one) and re-packed the MOS dnode array.
    assert_ne!(
        pool.dataset(child_dsobj).expect("the child").ds.ds_bp,
        BlkPtrRaw::ZERO,
        "the child ds_bp is wired at sync"
    );
    let new_root = pool.last_mos_root().expect("the MOS root after sync");
    // In-place means the root's *offset* is stable (a stale label's
    // `ub_rootbp` stays valid across a crash); the blkptr checksum may
    // change — the array content legitimately did (the new child).
    assert_eq!(
        new_root.blk_dva[0].offset, root.blk_dva[0].offset,
        "the sync re-writes the C-MOS in place (a stale label's rootbp stays valid)"
    );
    assert_cmos_consistent(&mem, &pool, &new_root, &[child_dsobj]);
}
