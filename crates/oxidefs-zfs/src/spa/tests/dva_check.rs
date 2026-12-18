// SPDX-License-Identifier: MIT OR Apache-2.0
//! DVA cross-check: for every MOS dnode's block pointer, verify the DVA's
//! unit is ALLOCATED in oxide's own space map. A dnode pointing at a unit
//! oxide's map marks FREE is a dangling pointer — C will free it and
//! overlap a free segment (the range-tree panic).
//!
//! Gated on `DVA_IMAGE` (the data top image). Read-only.

use super::*;

const IMAGE: u64 = 512 * 1024 * 1024;

/// Decode a space-map body into a set of ALLOC unit ranges.
fn alloc_set(body: &[u8]) -> std::collections::BTreeSet<(u64, u64)> {
    let mut out = std::collections::BTreeSet::new();
    for de in crate::dmu::spacemap::decode_entries(body) {
        let crate::dmu::spacemap::DecodedEntry::Data(e) = de else {
            continue;
        };
        if e.typ == crate::dmu::spacemap::MapType::Alloc && e.run > 0 {
            out.insert((e.offset, e.offset + e.run));
        }
    }
    out
}

fn in_alloc(set: &std::collections::BTreeSet<(u64, u64)>, off: u64, run: u64) -> bool {
    // Every unit in [off, off+run) must be covered by an ALLOC run.
    for u in off..off + run {
        if !set.iter().any(|&(s, e)| s <= u && u < e) {
            return false;
        }
    }
    true
}

#[test]
pub(super) fn dva_crosscheck() {
    let Some(image) = std::env::var_os("DVA_IMAGE") else {
        eprintln!("dva_crosscheck: DVA_IMAGE unset — skipped");
        return;
    };
    let path = image.to_string_lossy().into_owned();
    let dev = super::common::dev_arc(FileBlockIo::open(std::path::Path::new(&path), 4096).expect("open"));
    let spa = Spa::import(vec![(path, dev, IMAGE)], super::common::entropy())
        .expect("import (read-only)");
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let dsl = spa.dsl();
    let sb = dsl.sb().clone();
    let arc = dsl.arc();
    let exec = dsl.exec();
    let mut mos = Objset::open(sb.clone(), arc, crate::dsl::pool::MOS_OBJSET_ID, txg, exec)
        .expect("MOS");

    // Build the space maps (metaslab_array → per-ms decode).
    // Find the metaslab_array object (type 2) + the metaslab shift from the
    // group (the space allocator knows it).
    let space = dsl.sb().c_space.as_ref().expect("c_space");
    let group = space.get(0).expect("vdev 0 group");

    eprintln!("=== DVA CROSSCHECK txg={txg} ===");
    eprintln!(
        "group: {} metaslabs, free={:#x} alloc={:#x}",
        group.num_metaslabs(),
        group.free_space(),
        group.alloc_space()
    );

    // For a given vdev offset (bytes), find the metaslab + unit and check.
    let ms_shift = 24u64; // known from the pool
    let check = |off_bytes: u64, run_bytes: u64| -> (bool, u64) {
        let ms = (off_bytes >> ms_shift) as usize;
        let within = off_bytes & ((1u64 << ms_shift) - 1);
        let unit = within >> 9; // 512-byte units
        let run_units = run_bytes >> 9;
        // The group's metaslab m's map.
        if let Some((phys, body)) = group.encode_map(ms, 1) {
            let set = alloc_set(&body);
            let ok = in_alloc(&set, unit, run_units);
            (ok, ms as u64)
        } else {
            (false, ms as u64)
        }
    };

    let mut bad = 0usize;
    let mut checked = 0usize;
    let ids = mos.object_ids();
    for obj in ids {
        let dn = match mos.dnode(obj) {
            Some(d) => d,
            None => continue,
        };
        let p = dn.phys();
        // Top-level blkptrs.
        for i in 0..(p.dn_nblkptr as usize).min(12) {
            let bp = p.blkptr(i);
            if bp.blk_dva[0].asize == 0 {
                continue; // hole
            }
            let off = bp.blk_dva[0].offset;
            let asize = bp.blk_dva[0].asize;
            let is_hole = bp.level == 0 && bp.lsize == 0 && bp.psize == 0;
            checked += 1;
            let (ok, ms) = check(off, asize.max(512));
            if !ok && !is_hole {
                bad += 1;
                eprintln!(
                    "  *** obj {obj} top[{i}]: DVA off={off:#x} asize={asize:#x} → ms{ms} unit={:#x} NOT in oxide's ALLOC set",
                    off >> 9
                );
            }
        }
        // Indirect blocks (level 1 dnodes): read the block, decode its blkptrs.
        if p.dn_nlevels >= 2 {
            for i in 0..(p.dn_nblkptr as usize).min(4) {
                let bp = p.blkptr(i);
                if bp.blk_dva[0].asize == 0 {
                    continue;
                }
                let ind = match mos.read(obj, i as u64, txg, arc, exec) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let n = (ind.len() / 128).min(128);
                for j in 0..n {
                    let w0 = u64::from_le_bytes(ind[j * 128..j * 128 + 8].try_into().unwrap());
                    let w1 = u64::from_le_bytes(ind[j * 128 + 8..j * 128 + 16].try_into().unwrap());
                    // dva_t word0: asize units in bits 0-23, word1: offset units in bits 0-62 (units ×512).
                    let dva0_asize = ((w0 & 0xffffff) as u64) * 512;
                    let dva0_off = (w1 & 0x7fff_ffff_ffff_ffff) * 512;
                    if dva0_asize == 0 {
                        continue;
                    }
                    checked += 1;
                    let (ok, ms) = check(dva0_off, dva0_asize.max(512));
                    if !ok {
                        bad += 1;
                        eprintln!(
                            "  *** obj {obj} ind[{i}] blk[{j}]: DVA off={dva0_off:#x} asize={dva0_asize:#x} → ms{ms} NOT ALLOC per oxide",
                        );
                    }
                }
            }
        }
    }
    eprintln!("=== {checked} DVAs checked, {bad} dangling (not in oxide's ALLOC set) ===");
    // Direct check: is 0x3000200 ALLOC per the in-memory group?
    eprintln!("group.is_allocated(0x3000200) = {}", group.is_allocated(0x3000200));
    eprintln!("group.allocated_runs near 0x3000000:");
    for (s2, r) in group.allocated_runs() {
        if s2 < 0x4000000 && s2 + r > 0x2000000 {
            eprintln!("  [{s2:#x}..{:x}) run={r:#x}", s2 + r);
        }
    }
    // And the ENCODED map for ms3: does it contain 0x3000200?
    if let Some((phys, body)) = group.encode_map(3, 1) {
        let set = alloc_set(&body);
        let unit = 0x3000200u64 >> 9;
        eprintln!("encoded ms3: is unit {unit:#x} in ALLOC set? {}", in_alloc(&set, unit, 1));
        eprintln!("encoded ms3 smp_alloc={:#x}", phys.smp_alloc);
    }
}
