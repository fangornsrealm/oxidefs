// SPDX-License-Identifier: MIT OR Apache-2.0
//! Forensics of the oxide cache pool the C kernel panics on — read-only,
//! no sync, no writes. Gated on `CBAR_IMAGE` (the data top image).
//!
//! Dumps the exact on-disk MOS state C reads: the pool dir (incl.
//! `free_bpobj` / `sync_bplist` — the free-replay state), the metaslab
//! table, every space map's entries (decoded), and the Klaras per-vdev
//! ZAPs (top / leaf / root).

use super::*;

/// The pool geometry (the label's `asize` / file size).
const IMAGE: u64 = 512 * 1024 * 1024;

/// Read a whole MOS object (blocks 0..=dn_maxblkid) into one buffer.
fn read_object(
    mos: &mut Objset,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    obj: u64,
) -> Option<Vec<u8>> {
    let dn = mos.dnode(obj)?;
    let maxblkid = dn.phys().dn_maxblkid;
    let mut buf = Vec::new();
    for blkid in 0..=maxblkid {
        buf.extend_from_slice(&mos.read(obj, blkid, txg, arc, exec).ok()?);
    }
    Some(buf)
}

/// Recursively find a u64 nvlist field.
fn find_u64(nvl: &Nvlist, key: &str) -> Option<u64> {
    if let Some(v) = nvl.get(key).and_then(|v| v.as_u64()) {
        return Some(v);
    }
    for (_k, v) in nvl.iter() {
        if let Some(child) = v.as_nvlist() {
            if let Some(r) = find_u64(child, key) {
                return Some(r);
            }
        }
    }
    None
}

/// Recursive config dump.
fn dump_config(nvl: &Nvlist, pre: &str) {
    for (k, v) in nvl.iter() {
        if let Some(u) = v.as_u64() {
            eprintln!("{pre}{k} = {u}");
        } else if let Some(st) = v.as_str() {
            eprintln!("{pre}{k} = {st:?}");
        } else if let Some(c) = v.as_nvlist() {
            eprintln!("{pre}{k} = [nvlist]");
            dump_config(c, &format!("{pre}  "));
        } else if v.as_bool().is_some() {
            eprintln!("{pre}{k} = bool");
        }
    }
}

/// Dump a ZAP's entries.
fn dump_zap(
    sb: &crate::dmu::space::DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    obj: u64,
    label: &str,
) {
    let io = crate::zap::ZapIo::new(txg, arc, exec);
    match crate::zap::Zap::open(sb.clone(), crate::dsl::pool::MOS_OBJSET_ID, obj, &io) {
        Err(e) => eprintln!("  {label} (obj {obj}): open failed: {e:?}"),
        Ok(mut zap) => match zap.cursor_init(&io) {
            Err(e) => eprintln!("  {label} (obj {obj}): cursor failed: {e:?}"),
            Ok(mut cur) => {
                let mut count = 0;
                while let Some(a) = cur.next() {
                    let key = String::from_utf8_lossy(&a.name).into_owned();
                    let val = if a.value_bytes.len() == 8 {
                        format!("{}", u64::from_le_bytes(a.value_bytes[..8].try_into().unwrap_or([0u8; 8])))
                    } else {
                        format!("<{} bytes>", a.value_bytes.len())
                    };
                    eprintln!("  {label}[{key}] = {val}");
                    count += 1;
                }
                if count == 0 {
                    eprintln!("  {label} (obj {obj}): <empty ZAP>");
                }
            }
        },
    }
}

/// Decode a space-map body (1-word entries) into ALLOC runs (units).
/// Bit layout (oxide/c: prefix=bits 62-63, type=bit 15 [0=ALLOC,1=FREE],
/// offset=bits 16-62 [47b], run-1=bits 0-14 [15b]).
fn decode_alloc_runs(body: &[u8], smp_length: u64) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let real = body.len().min(smp_length as usize);
    let mut i = 0usize;
    while i + 8 <= real {
        let w0 = u64::from_le_bytes(body[i..i + 8].try_into().unwrap());
        let pfx = (w0 >> 62) & 0x3;
        match pfx {
            0b01 => {
                let typ = (w0 >> 15) & 0x1; // 0 = ALLOC
                let off = (w0 >> 16) & 0x7fff_ffff;
                let run = (w0 & 0x7fff) + 1;
                if typ == 0 {
                    runs.push((off, run));
                }
                i += 8;
            }
            0b10 => {
                i += 16; // two-word entry
            }
            _ => {
                i += 8; // debug pad
            }
        }
    }
    runs
}

#[test]
pub(super) fn cbar_cache_forensics() {
    let Some(image) = std::env::var_os("CBAR_IMAGE") else {
        eprintln!("cbar_cache_forensics: CBAR_IMAGE unset — skipped");
        return;
    };
    let path = image.to_string_lossy().into_owned();
    let dev = super::common::dev_arc(FileBlockIo::open(std::path::Path::new(&path), 4096).expect("open image"));
    let leaves = vec![(path, dev, IMAGE)];
    let spa = Spa::import(leaves, super::common::entropy())
        .expect("import the oxide cache pool (read-only, no sync)");

    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let dsl = spa.dsl();
    let sb = dsl.sb().clone();
    let arc = dsl.arc();
    let exec = dsl.exec();
    let mut mos = Objset::open(sb.clone(), arc, crate::dsl::pool::MOS_OBJSET_ID, txg, exec)
        .expect("the MOS");

    eprintln!("=== CBAR CACHE-POOL FORENSICS (read-only) txg={txg} ===");

    let io = crate::zap::ZapIo::new(txg, arc, exec);

    // (1) pool dir.
    let mut dir = crate::zap::Zap::open(sb.clone(), crate::dsl::pool::MOS_OBJSET_ID, 1, &io)
        .expect("pool dir");
    eprintln!("\n[1] pool dir entries:");
    let mut dir_map = std::collections::BTreeMap::new();
    let mut cur = dir.cursor_init(&io).expect("cursor");
    while let Some(a) = cur.next() {
        let key = String::from_utf8_lossy(&a.name).into_owned();
        dir_map.insert(key.clone(), a.value);
        eprintln!("  {key} = {}", a.value);
    }

    // (2) MOS config — the vdev-relevant u64 fields.
    if let Some(&cfg_obj) = dir_map.get("config") {
        if let Some(buf) = read_object(&mut mos, arc, exec, txg, cfg_obj) {
            let cfg = Nvlist::unpack(&buf).or_else(|_| Nvlist::unpack_xdr(&buf)).expect("config");
            eprintln!("\n[2] MOS config (all u64/str keys, recursive):");
            dump_config(&cfg, "");
            // The allocation_bias is a string, not a u64.
            if let Some(v) = cfg.get("org.zfsonlinux:allocation_bias") {
                if let Some(s2) = v.as_str() {
                    eprintln!("  org.zfsonlinux:allocation_bias = {s2:?}");
                }
            }
        }
    }

    // (3) free_bpobj + sync_bplist: bonus (bpl_next_object) + body (entries).
    for key in ["free_bpobj", "sync_bplist"] {
        if let Some(&obj) = dir_map.get(key) {
            eprintln!("\n[3] {key} (obj {obj}):");
            match mos.bonus(obj, arc, txg, exec) {
                Ok(b) => {
                    for (n, c) in b.chunks(8).enumerate() {
                        let w = u64::from_le_bytes(c.try_into().unwrap_or([0u8; 8]));
                        eprintln!("  bonus[{n}] = {w}");
                    }
                }
                Err(e) => eprintln!("  bonus read failed: {e:?}"),
            }
            match read_object(&mut mos, arc, exec, txg, obj) {
                Some(buf) => {
                    let nonzero = buf.iter().filter(|&&b| b != 0).count();
                    eprintln!("  body: {} bytes, {} nonzero", buf.len(), nonzero);
                    for (n, i) in (0..buf.len()).step_by(8).enumerate().take(16) {
                        let w = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap_or([0u8; 8]));
                        if w != 0 {
                            eprintln!("    entry[{n}] = {w}");
                        }
                    }
                }
                None => eprintln!("  body read failed"),
            }
        } else {
            eprintln!("\n[3] {key}: NOT in the pool dir");
        }
    }

    // (4) the per-vdev ZAPs (Klaras vdev_zaps_v2): top / leaf / root + the
    //     metaslab_array they name. C reads the leaf's allocation params from
    //     these, so a stale per-metaslab entry here is the divergence.
    // Discover the leaf ZAP id from the config's root, then dump top/leaf/root.
    let leaf_ids: Vec<(u64, &str)> = (128..=136u64)
        .map(|o| (o, "zap"))
        .collect();
    for (obj, label) in leaf_ids {
        if mos.dnode(obj).is_some() {
            eprintln!("\n[4] {label} obj {obj}:");
            dump_zap(&sb, arc, exec, txg, obj, label);
        }
    }

    // (5) the metaslab_array body (obj 132 = DMU_OT_OBJECT_ARRAY, type 2).
    for obj in 128u64..=136u64 {
        if let Some(dn) = mos.dnode(obj) {
            if dn.phys().dn_type == 2 {
                eprintln!("\n[5] metaslab_array (obj {obj}) body:");
                if let Some(buf) = read_object(&mut mos, arc, exec, txg, obj) {
                    let n = (buf.len() / 8).min(64);
                    let mut nonz = 0;
                    for m in 0..n {
                        let w = u64::from_le_bytes(buf[m * 8..m * 8 + 8].try_into().unwrap_or([0u8; 8]));
                        if w != 0 { nonz += 1; eprintln!("  ms[{m}] → {w}"); }
                    }
                    eprintln!("  {nonz}/{n} metaslabs have space maps");
                }
            }
        }
    }

    // (6) all space maps named by the metaslab_array — decode ALLOC runs.
    let mut sm_objs: Vec<u64> = Vec::new();
    for obj in 128u64..=136u64 {
        if let Some(dn) = mos.dnode(obj) {
            if dn.phys().dn_type == 2 {
                if let Some(buf) = read_object(&mut mos, arc, exec, txg, obj) {
                    for m in 0..(buf.len() / 8) {
                        let w = u64::from_le_bytes(buf[m * 8..m * 8 + 8].try_into().unwrap_or([0u8; 8]));
                        if w != 0 {
                            sm_objs.push(w);
                        }
                    }
                }
            }
        }
    }
    sm_objs.sort();
    sm_objs.dedup();
    for obj in sm_objs {
        if let Some(dn) = mos.dnode(obj) {
            if dn.phys().dn_type == 8 {
                let bonus = mos.bonus(obj, arc, txg, exec).unwrap_or_default();
                let phys = crate::dmu::spacemap::SpaceMapPhys::from_bytes(&bonus)
                    .unwrap_or_else(|_| crate::dmu::spacemap::SpaceMapPhys::zeroed());
                let sm_buf = read_object(&mut mos, arc, exec, txg, obj).unwrap_or_default();
                // C DMU: the bonus is in the dnode; block 0 = the entry words.
                let body = &sm_buf[..sm_buf.len().min(phys.smp_length as usize)];
                let real = body.len();
                eprintln!("\n[6] space map obj {obj}: smp_length={:#x} smp_alloc={:#x} (units of 512B)",
                    phys.smp_length, phys.smp_alloc);
                // Raw words.
                let mut rw = Vec::new();
                for w in 0..(real / 8).min(12) {
                    rw.push(u64::from_le_bytes(body[w * 8..w * 8 + 8].try_into().unwrap()));
                }
                eprintln!("  raw: {}", rw.iter().map(|x| format!("{x:016x}")).collect::<Vec<_>>().join(" "));
                // Oxide's own decode.
                match crate::dmu::spacemap::SpaceMap::decode(body, 0, (1u64 << 24) >> 9, 9) {
                    Ok(sm) => {
                        for e in sm.entries().iter().take(12) {
                            eprintln!("  entry: {:?} off={:#x} run={} → bytes [{:#x}..{:#x})",
                                e.typ, e.offset, e.run, e.offset << 9, (e.offset + e.run) << 9);
                        }
                    }
                    Err(e) => eprintln!("  decode failed: {e:?}"),
                }
            }
        }
    }

    // (6) the MOS object roster (what exists, types).
    let mut ids: Vec<u64> = mos.object_ids().into_iter().collect();
    ids.sort_unstable();
    eprintln!("\n[6] MOS live objects ({}):", ids.len());
    for id in &ids {
        if let Some(dn) = mos.dnode(*id) {
            let p = dn.phys();
            eprintln!("  obj {id}: type={} nlevels={} maxblkid={} bonuslen={} used={}",
                p.dn_type, p.dn_nlevels, p.dn_maxblkid, p.dn_bonuslen, p.dn_used);
        }
    }
    eprintln!("=== done ===");
}
