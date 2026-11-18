// SPDX-License-Identifier: MIT OR Apache-2.0
//! A.2 (spine #3, 14.18) — the live-C check's OX phase: emit a C-importable
//! pool image over a 64 MiB file vdev with one byte-copy dataset.
//!
//! Gated: it runs only when `OXA2_IMAGE` names the backing file (absolute
//! path); the ordinary suite never creates a 64 MiB image or touches the
//! C side. The C phase — `tests/parity/i2a2_live_c.sh` — imports the same
//! file exactly once (`zpool import` + `zfs list` + `zdb -dddd`), under
//! the hazard protocol (timeout-bounded, single attempt, teardown
//! verified, dmesg guarded).
//!
//! The emitted pool is the K8a NEW-layout surface the spine #3 increments
//! build on: the C-importable MOS (pool dir, the special dirs, the
//! D1/D2 objects, the packed config — `create_impl` K2a Step 2), the
//! root dataset's wired data objset (K8b), and — the A.2 subject — the
//! `i2a2probe/data` dataset whose data objset is the byte-copy golden
//! skeleton (the I2 decode bar's exact bytes, now on a real file device).

use super::*;

/// 64 MiB — the C kernel floor (`vdev.c` rejects leaves < `SPA_MINDEVSIZE`)
/// and the size the `new_layout_pool_of` doc treats as the Klaras
/// shift-floor-24 / 4-metaslab geometry.
pub(super) const IMAGE: u64 = 64 * 1024 * 1024;

/// The A.2 pool name (unique against the host's control pools: cgt,
/// cko_gt, ckopool, ectest).
pub(super) const POOL: &str = "i2a2probe";

#[test]
pub(super) fn a2_emit_live_c_pool() {
    let Some(image) = std::env::var_os("OXA2_IMAGE") else {
        eprintln!("a2_emit_live_c_pool: OXA2_IMAGE unset — skipped (the C-phase harness sets it)");
        return;
    };
    let path = std::path::PathBuf::from(&image);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the cell dir");
    }
    let path_str = path.display().to_string();
    super::common::pre_size(&path, IMAGE);
    let dev = super::common::dev_arc(FileBlockIo::open(&path, 4096).expect("open the file vdev"));
    let time = oxidefs_kernel::linux::LinuxTime::new();

    // The K8a NEW-layout pool over the file (C-importable MOS + labels,
    // the root dataset's wired data objset — create_impl's commit).
    let mut spa = Spa::create(
        POOL,
        vec![(path_str.clone(), VdevKind::File, dev, IMAGE)],
        &time,
        super::common::entropy(),
    )
    .expect("create the 64 MiB file pool");

    // The A.2 subject: the child dataset — its data objset is the
    // byte-copy golden skeleton (the I2 decode bar), wired by the K4
    // sync below (the same `create_dataset` → `sync` pair the in-memory
    // I2 test pins).
    spa.create_dataset("data", &time)
        .expect("create i2a2probe/data (the byte-copy data objset)");
    spa.sync(&time)
        .expect("sync (K4 wires the child data objset + repacks the MOS array)");

    // File-device invariants only (the full byte-level decode bar is the
    // I2 in-memory test over the same emission): the child is C-visible
    // — its record carries a non-HOLE `ds_bp` of the data-objset root.
    let child = spa
        .datasets()
        .values()
        .find(|d| d.name == format!("{POOL}/data"))
        .expect("the child dataset");
    let bp = crate::io::blkptr::BlkPtr::from_raw(child.ds.ds_bp);
    assert!(!bp.is_hole(), "child ds_bp non-HOLE after sync");
    assert_eq!(
        bp.type_,
        crate::dmu::dnode::ot::OBJSET,
        "child ds_bp type == DMU_OT_OBJSET"
    );

    // The C-importable state: the EXPORTED label/uberblock pair at the
    // committed txg (the `create_file_pool_and_import` bar's surface).
    spa.export(false, &time)
        .expect("export (the C-importable label/uberblock pair)");
    eprintln!("A2 IMAGE EMITTED: {path_str} (pool {POOL} + dataset {POOL}/data)");
}

/// Diagnostics (I2 A.2 follow-up): the `com.delphix:spacemap_histogram`
/// feature refcount read back from the MOS's `features_for_write` ZAP at
/// each stage of the a2 flow (after create / after create_dataset+sync /
/// after export+import) — C's `zdb -dddd` refcount bar saw `8` on the
/// emitted image while the create-time table value is `6`; this localizes
/// the write. Gated on `OXA2_DIAG` (absolute image path).
#[test]
pub(super) fn a2_diag_feature_refcount() {
    let Some(image) = std::env::var_os("OXA2_DIAG") else {
        eprintln!("a2_diag_feature_refcount: OXA2_DIAG unset — skipped");
        return;
    };
    let path = std::path::PathBuf::from(&image);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the cell dir");
    }
    let path_str = path.display().to_string();
    // A stale pool on this file (a prior run's image) makes `Spa::create`
    // fail with `AlreadyExists`; clear it before `pre_size` (which only
    // `create(true)` + `set_len` and does not truncate contents).
    let _ = std::fs::remove_file(&path);
    super::common::pre_size(&path, IMAGE);
    let dev = super::common::dev_arc(FileBlockIo::open(&path, 4096).expect("open the file vdev"));
    let time = oxidefs_kernel::linux::LinuxTime::new();

    let read_hist = |spa: &Spa| -> Option<u64> {
        let txg = Txg::from_u64(spa.txg.lock().current_txg());
        spa.dsl()
            .feature_stats(txg)
            .ok()?
            .get_u64("com.delphix:spacemap_histogram")
    };

    let mut spa = Spa::create(
        "i2a2diag",
        vec![(path_str.clone(), VdevKind::File, dev, IMAGE)],
        &time,
        super::common::entropy(),
    )
    .expect("create the 64 MiB file pool");
    eprintln!(
        "after create:            spacemap_histogram = {:?}",
        read_hist(&spa)
    );

    spa.create_dataset("data", &time).expect("create the child");
    spa.sync(&time).expect("sync");
    eprintln!(
        "after create_ds+sync:    spacemap_histogram = {:?}",
        read_hist(&spa)
    );

    spa.export(false, &time).expect("export");
    drop(spa);

    let dev2 = super::common::dev_arc(FileBlockIo::open(&path, 4096).expect("reopen"));
    let spa2 =
        Spa::import(vec![(path_str, dev2, IMAGE)], super::common::entropy()).expect("import");
    eprintln!(
        "after export+import:     spacemap_histogram = {:?}",
        read_hist(&spa2)
    );
}

/// Forensics (I2 A.2 refcount): read the **on-disk** `com.delphix:spacemap_histogram`
/// refcount, the MOS space-map object topology, and the full `spa_history`
/// record stream from an already-emitted pool image — localizing the A.2
/// `expected 8 != actual 5` failure without touching the C side.
///
/// The engine imports a **copy** read-only (no create / sync / export, no C
/// `zpool import`): `Spa::import` only loads the uberblock + MOS, and the
/// test issues no sync. The `spa_history` object (C `spa_history.c`) is the
/// pool's append-only op log — every engine or C op lands here framed as
/// `[LE64 reclen][packed nvlist]` — so decoding it on a C-touched image shows
/// exactly which C ops ran between the engine's emit and the A.2 `zdb`.
///
/// Gated on `OXA2_FORENSIC` (absolute path to a COPY of the image — never
/// the original `scratch/parity/i2a2/i2a2probe.img` and never a host
/// control pool).
#[test]
pub(super) fn a2_forensic_refcount_image() {
    let Some(image) = std::env::var_os("OXA2_FORENSIC") else {
        eprintln!("a2_forensic_refcount_image: OXA2_FORENSIC unset — skipped");
        return;
    };
    let path = std::path::PathBuf::from(&image);
    let path_str = path.display().to_string();
    let dev = super::common::dev_arc(FileBlockIo::open(&path, 4096).expect("open the copy"));
    // Probe first (read-only, the `zpool import` candidate scan): confirms the
    // labels are visible and reports the pool's on-disk name / txg / state /
    // geometry (the `build_node` leaf match below keys off the label's
    // recorded path basename, so the copy must keep the original basename).
    let probe = Spa::tryimport(vec![(path_str.clone(), dev.clone(), IMAGE)]);
    if let Ok(cands) = &probe {
        for c in cands {
            eprintln!(
                "  label: name={:?} txg={:?} state={:?} guid={:?} meta_arr={:?} ms_shift={:?}",
                c.get_string("name"),
                c.get_u64("txg"),
                c.get_u64("state"),
                c.get_u64("pool_guid"),
                c.get_nvlist("vdev_tree")
                    .and_then(|t| t.get_u64("metaslab_array")),
                c.get_nvlist("vdev_tree")
                    .and_then(|t| t.get_u64("metaslab_shift")),
            );
        }
    } else {
        eprintln!("  tryimport: {probe:?}");
    }
    let spa = match Spa::import(vec![(path_str, dev, IMAGE)], super::common::entropy()) {
        Ok(s) => s,
        Err(e) => panic!("import the copy (read-only): {e:?}"),
    };

    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let ub = spa.uberblock.as_ref().expect("an uberblock");
    eprintln!("=== forensic: {} ===", path.display());
    eprintln!(
        "uberblock: txg={} version={} timestamp={}",
        ub.ub_txg, ub.ub_version, ub.ub_timestamp
    );

    // (a) the on-disk refcount — the `features_for_write` ZAP value C's
    //     `zdb verify_spacemap_refcounts` reads as `expected` (the cache is
    //     seeded from this exact value at import: `spa.c:5260-5281`).
    let hist = spa
        .dsl()
        .feature_stats(txg)
        .ok()
        .and_then(|s| s.get_u64("com.delphix:spacemap_histogram"));
    eprintln!("on-disk spacemap_histogram refcount (C `expected`) = {hist:?}");

    let dsl = spa.dsl();
    // (b) the MOS space-map object topology — `dn_type == DMU_OT_SPACE_MAP`
    //     (8). C's `zdb` sums these (metaslab + log) as `actual`.
    let mut mos = Objset::open(
        dsl.sb().clone(),
        dsl.arc(),
        crate::dsl::pool::MOS_OBJSET_ID,
        txg,
        dsl.exec(),
    )
    .expect("the MOS");
    let mut sm_objs = Vec::new();
    for objid in mos.object_ids() {
        if let Some(dn) = mos.dnode(objid) {
            if dn.phys().dn_type == crate::dmu::dnode::ot::SPACE_MAP {
                sm_objs.push(objid);
            }
        }
    }
    sm_objs.sort_unstable();
    eprintln!(
        "MOS space-map objects (dn_type==8): {}  {sm_objs:?}",
        sm_objs.len()
    );

    // (c) the spa_history record stream — the pool's append-only op log.
    let io = crate::zap::ZapIo::new(txg, dsl.arc(), dsl.exec());
    let mut dir = crate::zap::Zap::open(dsl.sb().clone(), crate::dsl::pool::MOS_OBJSET_ID, 1, &io)
        .expect("the pool dir");
    let hist_obj = dir
        .lookup(b"history", &io)
        .expect("the pool dir's `history` entry");
    eprintln!("history object id = {hist_obj}");

    let Some(hdn) = mos.dnode(hist_obj) else {
        eprintln!("history dnode not present — no record stream to decode");
        return;
    };
    let maxblkid = hdn.phys().dn_maxblkid;
    let mut buf = Vec::new();
    for blkid in 0..=maxblkid {
        let block = mos
            .read(hist_obj, blkid, txg, dsl.arc(), dsl.exec())
            .expect("read a history block");
        buf.extend_from_slice(&block);
    }
    eprintln!(
        "history: {} block(s), maxblkid={maxblkid}, {} logical bytes",
        maxblkid + 1,
        buf.len()
    );

    // Decode the `[LE64 reclen][packed nvlist]` stream (C
    // `spa_history_log_sync`: the `le_len` little-endian prefix, then the
    // `nvlist_pack` payload). Records are written contiguously from offset 0
    // (`sh_pool_create_len` is 0 for the first, kept-forever create record),
    // so a linear walk reassembles any record that spans a block boundary.
    let mut off = 0usize;
    let mut idx = 0usize;
    while off + 8 <= buf.len() {
        let reclen = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as usize;
        off += 8;
        if reclen == 0 {
            break; // zero-padding after the last record
        }
        if off + reclen > buf.len() {
            eprintln!(
                "  [record {idx}] TORN: reclen={reclen} but only {} bytes remain — sh_records_lost",
                buf.len() - off
            );
            break;
        }
        let record = &buf[off..off + reclen];
        off += reclen;
        match Nvlist::unpack(record) {
            Ok(nvl) => {
                eprintln!("  [record {idx}] ({} pairs):", nvl.len());
                for (name, value) in nvl.iter() {
                    eprintln!("      {name} = {}", hist_value(value));
                }
            }
            Err(e) => eprintln!("  [record {idx}] unpack failed: {e:?} (reclen={reclen})"),
        }
        idx += 1;
    }
    if idx == 0 {
        eprintln!("  (no decodable history records — the stream is empty or corrupt)");
    }
}

/// Format a single history-record nvpair value for the forensic dump (the
/// record's `"history command"` / `"history txg"` / `"dsname"` / … fields).
fn hist_value(value: &oxidefs_nvpair::NvpairValue) -> String {
    if let Some(s) = value.as_str() {
        return format!("{s:?}");
    }
    if let Some(u) = value.as_u64() {
        return format!("{u}");
    }
    if let Some(i) = value.as_i64() {
        return format!("{i}");
    }
    if value.as_bool().is_some() || value.as_bool_value().is_some() {
        return "bool".to_string();
    }
    if let Some(d) = value.as_data() {
        return format!("data[{} bytes]", d.len());
    }
    if let Some(n) = value.as_nvlist() {
        return format!("nvlist[{} pairs]", n.len());
    }
    if let Some(a) = value.as_string_array() {
        return format!("string_array[{}]", a.len());
    }
    "(other)".to_string()
}
