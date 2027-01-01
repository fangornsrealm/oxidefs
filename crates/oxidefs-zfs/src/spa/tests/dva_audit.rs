// SPDX-License-Identifier: MIT OR Apache-2.0
//! F-2 DVA audit (generalization of [`super::dva_check::dva_crosscheck`]).
//!
//! For **every** objset (MOS + datasets) and **every** dnode, walk the whole
//! btree (top blkptrs + all indirect levels, recursively) and verify that
//! each non-hole, non-embedded DVA's offset is ALLOCATED in OX's own
//! per-top space map. A DVA pointing at a unit OX's map marks FREE is a
//! dangling pointer: C imports the pool, loads the space map (unit free),
//! then frees a block it believes was allocated there (or the dnode's own
//! block during write-back — the 2026-12-31 dmesg stack
//! `dbuf_write_done → dsl_dataset_block_kill → zio_free → metaslab_free →
//! metaslab_free_concrete → zfs_range_tree_add_impl` PANIC).
//!
//! Reports, per vdev top: the metaslab count + free/alloc per OX's
//! in-memory group; and classifies every failing DVA as
//!   - `unmodeled`: the DVA names a vdev OX does not model at all
//!     (an import that dropped a top — the G-6 class), or
//!   - `dangling`: the vdev is modeled but the unit is not in the ALLOC
//!     set (the 15.43 class of bug, now on the data pool).
//!
//! Gated on `DVA_AUDIT_DIR` (a directory of leg `.img` files, as the
//! lifecycle harness lays them out — the whole pool is imported
//! read-only).

use super::*;

use oxidefs_kernel::blockio::{BlockIo, FileBlockIo};

/// Check one DVA against OX's space map for `vdev`; returns
/// `(group_present, unit_allocated)`.
fn check_dva(
    c_space: Option<&Arc<crate::dmu::space::SpaSpace>>,
    vdev: u64,
    offset: u64,
) -> (bool, bool) {
    let Some(space) = c_space else {
        return (false, false); // legacy pool (Old layout) — not C-shape
    };
    match space.get(vdev) {
        Some(group) => (true, group.is_allocated(offset)),
        None => (false, false), // vdev not modeled by OX
    }
}

#[derive(Default)]
struct Stats {
    checked: u64,
    unmodeled: u64,
    dangling: u64,
    first_bad: Vec<String>,
    /// The raw dangling DVAs (vdev, offset, asize) — for the encode probe.
    bad_dvas: Vec<(u64, u64, u64)>,
}

/// Recursively audit the btree block `(objid, level, blkid)` and everything
/// below it. `level` is the block's own indirect level: 0 = leaf (the DVA is
/// audited), >0 = indirect (the block content is a blkptr array at
/// `level-1`).
fn walk(
    os: &mut Objset,
    c_space: Option<&Arc<crate::dmu::space::SpaSpace>>,
    txg: Txg,
    arc: &crate::arc::ArcCache,
    exec: &crate::dsl::pool::DslExecutor,
    objid: u64,
    level: u64,
    blkid: u64,
    stats: &mut Stats,
) {
    let Some(dn) = os.dnode(objid) else {
        return;
    };
    let Some(bp) = dn.block(level, blkid) else {
        return;
    };
    if bp.is_hole() || bp.is_embedded() {
        return;
    }
    let dva = bp.blk_dva[0];
    if dva.asize == 0 {
        return;
    }
    if level == 0 {
        let (present, alloc) = check_dva(c_space, dva.vdev, dva.offset);
        stats.checked += 1;
        if !present {
            stats.unmodeled += 1;
            if stats.first_bad.len() < 40 {
                stats
                    .first_bad
                    .push(format!("obj {objid} blk{blkid}: vdev {} NOT modeled by OX (off={:#x} asize={:#x})", dva.vdev, dva.offset, dva.asize));
            }
        } else if !alloc {
            stats.dangling += 1;
            stats.bad_dvas.push((dva.vdev, dva.offset, dva.asize));
            if stats.first_bad.len() < 40 {
                stats
                    .first_bad
                    .push(format!("obj {objid} blk{blkid}: DVA vdev={} off={:#x} asize={:#x} NOT ALLOC per OX", dva.vdev, dva.offset, dva.asize));
            }
        }
    } else {
        // Indirect: read the block (an array of level-1 blkptrs).
        let Ok(buf) = os.read(objid, blkid, txg, arc, exec) else {
            return;
        };
        let n = (buf.len() as u64) / 128;
        for j in 0..n {
            walk(os, c_space, txg, arc, exec, objid, level - 1, j, stats);
        }
    }
}

#[test]
pub(super) fn dva_audit() {
    let dir = match std::env::var("DVA_AUDIT_DIR") {
        Ok(d) => d,
        Err(_) => {
            eprintln!("dva_audit: DVA_AUDIT_DIR unset — skipped");
            return;
        }
    };
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .expect("read DVA_AUDIT_DIR")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map_or(false, |x| x == "img"))
        .collect();
    if paths.is_empty() {
        eprintln!("dva_audit: no .img in {dir} — skipped");
        return;
    }
    paths.sort();

    let leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = paths
        .iter()
        .map(|p| {
            let path = p.to_string_lossy().into_owned();
            (
                path.clone(),
                super::common::dev_arc(
                    FileBlockIo::open(std::path::Path::new(&path), 4096).expect("open"),
                ),
                std::fs::metadata(p).expect("stat").len(),
            )
        })
        .collect();
    eprintln!("=== DVA AUDIT: {} legs ===", leaves.len());
    for (p, _, s) in &leaves {
        eprintln!("  {p} ({s} bytes)");
    }

    let spa = Spa::import(leaves, super::common::entropy()).expect("import (read-only)");
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    eprintln!("txg={txg}");

    let dsl = spa.dsl();
    let sb = dsl.sb().clone();
    let arc = dsl.arc();
    let exec = dsl.exec();
    let c_space = sb.c_space.as_ref();

    if let Some(space) = c_space {
        eprintln!("c_space: {} tops", space.count());
        for id in 0..space.count() as u64 {
            if let Some(g) = space.get(id) {
                eprintln!(
                    "  vdev {id}: {} metaslabs, free={:#x} alloc={:#x}",
                    g.num_metaslabs(),
                    g.free_space(),
                    g.alloc_space()
                );
            }
        }
        // BOX-SAFE SPACE-MAP DUMP (F-7 2026-12-31): print every metaslab's
        // ALLOC runs (bytes, absolute) + the per-metaslab all-free state.
        // Enabled by DVA_AUDIT_SM_DUMP=1 — no C import, no box risk. The
        // dump is the OX *encoded* map (what OX would write / what a re-import
        // reads), per metaslab: the surface a C import reconciles.
        if std::env::var("DVA_AUDIT_SM_DUMP").is_ok() {
            eprintln!("=== SPACE-MAP DUMP (encoded ALLOC runs per metaslab) ===");
            for id in 0..space.count() as u64 {
                let Some(g) = space.get(id) else { continue };
                let bounds = g.metaslab_bounds();
                for (m, (ms_start, ms_size, _ms_shift)) in bounds.iter().enumerate() {
                    match g.encode_map(m, 4096) {
                        Some((phys, body)) => {
                            let allocs = alloc_runs_of(&body);
                            let mut runs = String::new();
                            for (s, e) in &allocs {
                                if !runs.is_empty() {
                                    runs.push_str(" ");
                                }
                                runs.push_str(&format!("[{:#x}..{:#x})", s, e));
                            }
                            if runs.is_empty() {
                                runs = "<all-free (no object / empty)>".into();
                            }
                            eprintln!(
                                "  vdev {id} ms{m} (start={ms_start:#x} size={ms_size:#x}): smp_alloc={:#x} smp_length={:#x} ALLOC runs: {runs}",
                                phys.smp_alloc, phys.smp_length
                            );
                        }
                        None => eprintln!(
                            "  vdev {id} ms{m} (start={ms_start:#x} size={ms_size:#x}): <all-free, no object>"
                        ),
                    }
                    // RAW decoded entries (the exact unit runs, raw order) —
                    // the surface C decodes from the on-disk body.
                    let objs = dsl.top_space_maps();
                    let objs = objs.iter().find(|(v, _)| *v == id).map(|(_, o)| o.clone()).unwrap_or_default();
                    if let Some(objid) = objs.get(m).copied().filter(|o| *o != 0) {
                        let mut mos = Objset::open(
                            sb.clone(),
                            arc,
                            crate::dsl::pool::MOS_OBJSET_ID,
                            txg,
                            exec,
                        )
                        .expect("MOS");
                        let bonus = mos.bonus(objid, arc, txg, exec).expect("bonus");
                        let phys = crate::dmu::spacemap::SpaceMapPhys::from_bytes(&bonus).expect("phys");
                        let len = phys.smp_length as usize;
                        let mut body = Vec::with_capacity(len);
                        let mut blk = 0u64;
                        while body.len() < len {
                            body.extend_from_slice(&mos.read(objid, blk, txg, arc, exec).expect("body"));
                            blk += 1;
                        }
                        body.truncate(len);
                        let mut entries_str = String::new();
                        for de in crate::dmu::spacemap::decode_entries(&body) {
                            let crate::dmu::spacemap::DecodedEntry::Data(e) = de else { continue };
                            if e.run == 0 { continue; }
                            if !entries_str.is_empty() { entries_str.push_str(" "); }
                            entries_str.push_str(&format!("[{}o{:#x}+{:#x})", if e.typ == crate::dmu::spacemap::MapType::Alloc {"A"} else {"F"}, e.offset, e.run));
                        }
                        eprintln!("    RAW ms{m} obj={objid}: smp_alloc={:#x} smp_length={:#x} entries: {}", phys.smp_alloc, phys.smp_length, entries_str);
                    }
                }
            }
        }
    } else {
        eprintln!("c_space: None (legacy pool)");
    }

    let objset_ids: Vec<u64> = sb.objsets.keys().copied().collect();
    eprintln!("objsets ({}): {objset_ids:?}", objset_ids.len());

    // ── c_views DVA check (C-pool dnode record locations) ──────────────
    // In a C pool, the datasets' dnode records live inside C dnode-array
    // blocks. `sb.c_views` maps (objset_id, objid) → (blkptr, slot).
    // Each blkptr's DVA is a dnode record location that must be ALLOC.
    let mut stats = Stats::default();
    let mut cv_checked = 0u64;
    let mut cv_bad = 0u64;
    if let Some(space) = c_space {
        for ((osid, oid), (bp, _slot)) in &sb.c_views {
            cv_checked += 1;
            let dva = bp.blk_dva[0];
            if dva.asize == 0 {
                continue;
            }
            let (present, alloc) = check_dva(Some(space), dva.vdev, dva.offset);
            if !present || !alloc {
                cv_bad += 1;
                if stats.first_bad.len() < 60 {
                    stats.first_bad.push(format!(
                        "c_views os={osid} obj={oid}: vdev={} off={:#x} asize={:#x} present={present} alloc={alloc}",
                        dva.vdev, dva.offset, dva.asize
                    ));
                }
            }
        }
    }
    eprintln!(
        "c_views: {cv_checked} dnode records, {cv_bad} bad (vdev not modeled or unit not ALLOC)"
    );

    let mut per_objset: Vec<(u64, u64, u64)> = Vec::new(); // (objset, checked, dangling)
    for oid in objset_ids {
        let mut os = Objset::open(sb.clone(), arc, oid, txg, exec).expect("open objset");
        let before = (stats.checked, stats.dangling);
        let ids = os.object_ids();
        for obj in ids {
            if obj == 0 {
                continue; // DMU meta dnode
            }
            let Some(dn) = os.dnode(obj) else {
                continue; // claimed but not materialized
            };
            let p = dn.phys();
            if p.dn_nlevels == 0 {
                continue; // empty dnode
            }
            let top = p.dn_nlevels as u64 - 1;
            for blkid in 0..=(p.dn_maxblkid as u64) {
                walk(&mut os, c_space, txg, arc, exec, obj, top, blkid, &mut stats);
            }
        }
        per_objset.push((oid, stats.checked - before.0, stats.dangling - before.1));
    }

    eprintln!("=== {} DVAs checked ===", stats.checked);
    eprintln!("  per objset (oid, checked, dangling): {per_objset:?}");
    eprintln!("  unmodeled (top not modeled by OX): {}", stats.unmodeled);
    eprintln!("  dangling (vdev modeled, unit NOT ALLOC): {}", stats.dangling);
    for line in &stats.first_bad {
        eprintln!("  *** {line}");
    }

    // ── ENCODE PROBE + RAW ON-DISK DUMP per dangling DVA ───────────────
    // For each dangling DVA:
    //  (a) in-memory group's ALLOC state (mem_alloc) + its encode (enc_keeps),
    //  (b) the RAW on-disk space-map body (C's bytes, pre-decode) — does IT
    //      contain the unit? (separates an OX decode bug from a genuine
    //      on-disk inconsistency left by C's export / OX's import)
    if let Some(space) = c_space {
        eprintln!("=== ENCODE PROBE + RAW ON-DISK DUMP (dangling DVAs) ===");
        // vdev → [objid per metaslab] (the raw space-map objects).
        let mut sm_objs: std::collections::BTreeMap<u64, Vec<u64>> =
            std::collections::BTreeMap::new();
        for (vid, objs) in dsl.top_space_maps() {
            sm_objs.insert(vid, objs);
        }
        for (vdev, off, asize) in &stats.bad_dvas {
            let Some(g) = space.get(*vdev) else {
                eprintln!("  vdev {vdev} off={off:#x}: not modeled");
                continue;
            };
            let bounds = g.metaslab_bounds();
            let entry = bounds
                .iter()
                .position(|(s, sz, _sh)| *s <= *off && *off < *s + *sz);
            let Some(pos) = entry else {
                eprintln!("  vdev {vdev} off={off:#x}: NOT in any metaslab's range");
                continue;
            };
            let (ms_start, _ms_size, ms_shift) = bounds[pos];
            let ms_id = pos;
            let unit = (*off - ms_start) >> ms_shift;
            let asize_units = *asize >> ms_shift;
            let mem_alloc = g.is_allocated(*off);
            let (enc_keeps, smp_alloc, _smp_length, _n_runs) =
                match g.encode_map(ms_id, 4096) {
                    Some((phys, body)) => {
                        let runs = alloc_runs_of(&body);
                        (
                            runs.iter().any(|&(s, e)| s <= unit && unit < e),
                            phys.smp_alloc,
                            phys.smp_length,
                            runs.len(),
                        )
                    }
                    None => (false, 0, 0, 0),
                };
            let runs_str: String = g
                .encode_map(ms_id, 4096)
                .map(|(_p, b)| {
                    let rs = alloc_runs_of(&b);
                    let mut out = String::new();
                    for (s, e) in &rs {
                        if !out.is_empty() { out.push_str(" "); }
                        out.push_str(&format!("[{s:#x}..{e:#x})"));
                    }
                    out
                })
                .unwrap_or_default();
            eprintln!(
                "  vdev {vdev} off={off:#x} asize={asize:#x} → ms{ms_id} unit={unit:#x} (+{asize_units}u): mem_alloc={mem_alloc} enc_keeps={enc_keeps} smp_alloc={smp_alloc:#x} runs=[{runs_str}]"
            );
            // RAW ON-DISK body for this metaslab.
            let objs = sm_objs.get(vdev).cloned().unwrap_or_default();
            match objs.get(ms_id).copied().filter(|o| *o != 0) {
                Some(objid) => {
                    let mut mos = Objset::open(
                        sb.clone(),
                        arc,
                        crate::dsl::pool::MOS_OBJSET_ID,
                        txg,
                        exec,
                    )
                    .expect("MOS");
                    let bonus = mos.bonus(objid, arc, txg, exec).expect("bonus");
                    let phys = crate::dmu::spacemap::SpaceMapPhys::from_bytes(&bonus).expect("phys");
                    let len = phys.smp_length as usize;
                    let mut body = Vec::with_capacity(len);
                    let mut blk = 0u64;
                    while body.len() < len {
                        body.extend_from_slice(&mos.read(objid, blk, txg, arc, exec).expect("body"));
                        blk += 1;
                    }
                    body.truncate(len);
                    let raw_runs = alloc_runs_of(&body);
                    let raw_free = free_runs_of(&body);
                    // TRACE: replicate SpaceMap::decode step-by-step and find the loss.
            if std::env::var("DVA_TRACE").is_ok() {
                use crate::dmu::spacemap as sm;
                let mut total_alloc_raw = 0u64;
                for rr in &raw_runs { total_alloc_raw += rr.1 - rr.0; }
                eprintln!("    TRACE raw total ALLOC units = {total_alloc_raw} (C smp_alloc={:#x}={})", phys.smp_alloc, phys.smp_alloc);
                // Walk decode_entries in order, applying to a free base, printing each step.
                let (ms_start_b, ms_size_b, ms_shift_b) = bounds[ms_id];
                let ashift_b = 9u64; // these legs are ashift 9 (512B); for a byte-level unit trace use the same shift as the map units (512B = 2^9)
                let size_units = ms_size_b >> ashift_b;
                let _ = (ms_start_b, ms_shift_b);
                let mut entries = vec![sm::SpaceMapEntry { typ: sm::MapType::Free, vdev: 0, offset: 0, run: size_units }];
                let mut step = 0u32;
                for de in sm::decode_entries(&body) {
                    let sm::DecodedEntry::Data(e) = de else { continue };
                    if e.run == 0 { continue; }
                    let end = e.offset + e.run;
                    // replicate convert_range + coalesce by hand (minimal):
                    let mut out: Vec<sm::SpaceMapEntry> = Vec::new();
                    for ee in &entries {
                        let es=ee.offset; let ee2=ee.offset+ee.run;
                        if ee2<=e.offset || es>=end { out.push(*ee); continue; }
                        if es<e.offset { out.push(sm::SpaceMapEntry{typ:ee.typ,vdev:ee.vdev,offset:es,run:e.offset-es}); }
                        if ee2>end { out.push(sm::SpaceMapEntry{typ:ee.typ,vdev:ee.vdev,offset:end,run:ee2-end}); }
                    }
                    out.push(sm::SpaceMapEntry{typ:e.typ,vdev:0,offset:e.offset,run:end-e.offset});
                    out.sort_unstable_by_key(|x|x.offset);
                    step+=1;
                    let at:u64=out.iter().filter(|x|x.typ==sm::MapType::Alloc).map(|x|x.run).sum();
                    if step<=90 {
                        eprintln!("    step {step}: in off={:#x} run={:#x} typ={:?} -> alloc_units={at} (runs={})", e.offset, e.run, e.typ, out.len());
                    }
                    entries=out;
                }
                let final_alloc:u64=entries.iter().filter(|x|x.typ==sm::MapType::Alloc).map(|x|x.run).sum();
                eprintln!("    TRACE final alloc units after SpaceMap::decode = {final_alloc} (OX memory has {:#x})", smp_alloc);
            }
            let in_alloc = raw_runs.iter().any(|&(s, e)| s <= unit && unit + asize_units <= e);
                    let in_free = raw_free.iter().any(|&(s, e)| s <= unit && unit + asize_units <= e);
                    eprintln!(
                        "    RAW on-disk obj={objid} smp_length={:#x} smp_alloc={:#x}: ALLOC({}) | unit in ALLOC={in_alloc} in FREE={in_free}",
                        phys.smp_length, phys.smp_alloc, raw_runs.len(),
                    );
                    if !in_alloc {
                        eprintln!("    >>> RAW: unit ABSENT from the on-disk ALLOC set → the on-disk state itself marks it FREE");
                    }
                }
                None => eprintln!(
                    "    RAW: vdev {vdev} ms{ms_id} has no on-disk space-map object (all-free / lazy) → unit is implicitly FREE on disk"
                ),
            }
        }
    }
}

/// ALLOC runs (offset, end) decoded from a space-map body (units).
fn alloc_runs_of(body: &[u8]) -> Vec<(u64, u64)> {
    crate::dmu::spacemap::decode_entries(body)
        .into_iter()
        .filter_map(|de| match de {
            crate::dmu::spacemap::DecodedEntry::Data(e) => (e.typ == crate::dmu::spacemap::MapType::Alloc && e.run > 0).then(|| (e.offset, e.offset + e.run)),
            _ => None,
        })
        .collect()
}

/// FREE runs (offset, end) decoded from a space-map body (units).
fn free_runs_of(body: &[u8]) -> Vec<(u64, u64)> {
    crate::dmu::spacemap::decode_entries(body)
        .into_iter()
        .filter_map(|de| match de {
            crate::dmu::spacemap::DecodedEntry::Data(e) => (e.typ == crate::dmu::spacemap::MapType::Free && e.run > 0).then(|| (e.offset, e.offset + e.run)),
            _ => None,
        })
        .collect()
}
