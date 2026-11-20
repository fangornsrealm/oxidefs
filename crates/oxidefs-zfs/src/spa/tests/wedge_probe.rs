// SPDX-License-Identifier: MIT OR Apache-2.0
//! P08 `a2b_add` wedge forensics (W5.2b) — the offline MOS dump of the
//! wedged `p08ab` pool state.
//!
//! The C kernel wedged (panicked) at `metaslab.c:6345`,
//! `VERIFY0(zap_add(mos, vd->vdev_top_zap, VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS, …))`
//! → ENOENT, on the first `spa_sync` after re-importing the oxide-`add`ed
//! pool. This probe opens the preserved image **read-only** (no sync, no
//! writes — kernel-safe) and dumps, in oxide's own reader's view:
//!
//! 1. the MOS live-object roster (types/sizes — what the `add` allocated or
//!    freed, including whether the top-ZAP dnodes survived);
//! 2. the pool-directory (MOS obj 1) entries — `config` / `vdev_zap_map`
//!    (the AVZ) object ids;
//! 3. the **MOS config nvlist** in full (the authoritative vdev tree C
//!    rebuilds from, `spa_ld_trusted_config`) — every `vdev_*` key, the
//!    `has_per_vdev_zaps` sentinel, and each top's `vdev_zap_top`;
//! 4. the AVZ contents + the liveness and entries of every referenced
//!    per-vdev ZAP (the top ZAPs' `ms_unflushed_phys_txgs` / log-spacemap);
//! 5. the `spa_history` record stream (what the oxide `add` committed, txg
//!    by txg).
//!
//! Gated: it runs only when `P08AB_IMAGE` names the **data top** image
//! (absolute path, `p08ab_a.img`); the ordinary suite never opens it.

use super::*;

/// The pool geometry (the label's `asize`/file size; the MOS lives on the
/// data top, so one vdev is enough to open its MOS).
const IMAGE: u64 = 64 * 1024 * 1024;

/// Recursive nvlist dump (scalars inline, child nvlists indented).
fn dump_nvlist(prefix: &str, nvl: &Nvlist) {
    for (name, value) in nvl.iter() {
        match value {
            v if v.as_bool().is_some() => {
                eprintln!("{prefix}{name} = {:?}", v.as_bool().unwrap())
            }
            v if v.as_u64().is_some() => {
                eprintln!("{prefix}{name} = {}", v.as_u64().unwrap())
            }
            v if v.as_i64().is_some() => {
                eprintln!("{prefix}{name} = {}i64", v.as_i64().unwrap())
            }
            v if v.as_str().is_some() => {
                eprintln!("{prefix}{name} = {:?}", v.as_str().unwrap())
            }
            v if v.as_nvlist().is_some() => {
                eprintln!("{prefix}{name} = [nvlist]");
                dump_nvlist(&format!("{prefix}    "), v.as_nvlist().unwrap());
            }
            v if v.as_string_array().is_some() => {
                eprintln!(
                    "{prefix}{name} = [{} strings]",
                    v.as_string_array().unwrap().len()
                )
            }
            v if v.as_nvlist_array().is_some() => {
                let arr = v.as_nvlist_array().unwrap();
                eprintln!("{prefix}{name} = [{} nvlists]", arr.len());
                for (i, child) in arr.iter().enumerate() {
                    eprintln!("{prefix}  [{i}]");
                    dump_nvlist(&format!("{prefix}    "), child);
                }
            }
            v if v.as_data().is_some() => {
                eprintln!("{prefix}{name} = <{} bytes>", v.as_data().unwrap().len())
            }
            _ => eprintln!("{prefix}{name} = <unparsed>"),
        }
    }
}

/// Read a whole MOS object (every block 0..=dn_maxblkid) into one buffer.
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

/// Liveness + shape of one object id (freed dnodes decode as type 0).
fn probe_object(mos: &Objset, obj: u64) -> String {
    match mos.dnode(obj) {
        None => format!("obj {obj}: <absent from the dnode roster>"),
        Some(dn) => {
            let p = dn.phys();
            format!(
                "obj {obj}: dn_type={} nlevels={} maxblkid={} bonuslen={} used={}",
                p.dn_type, p.dn_nlevels, p.dn_maxblkid, p.dn_bonuslen, p.dn_used
            )
        }
    }
}

/// Dump a ZAP's entries (string keys printable, u64 keys as the raw value).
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
                    count += 1;
                    let key = match core::str::from_utf8(&a.name) {
                        Ok(s) => format!("{s:?}"),
                        Err(_) => format!(
                            "u64key={}",
                            u64::from_le_bytes(a.name[..8].try_into().unwrap_or([0u8; 8]))
                        ),
                    };
                    let val = if a.value_bytes.len() == 8 {
                        format!(
                            "{}",
                            u64::from_le_bytes(a.value_bytes[..8].try_into().unwrap_or([0u8; 8]))
                        )
                    } else {
                        format!("<{} bytes>", a.value_bytes.len())
                    };
                    eprintln!("    {key} = {val}");
                }
                if count == 0 {
                    eprintln!("  {label} (obj {obj}): <empty ZAP>");
                }
            }
        },
    }
}

/// Build the import leaf list from the preserved images. `P08AB_IMAGE`
/// (the data top, `id` 0, where the MOS lives) is required; `P08AB_IMAGE_B`
/// (the added top, `id` 1) is also required — a multi-top pool's
/// `ub_guid_sum` spans every top, so importing only the data top fails the
/// `BAD_GUID_SUM` check with `Corrupt`.
fn wedge_leaves() -> Option<Vec<(String, Arc<dyn BlockIo>, u64)>> {
    fn leaf(path: &std::ffi::OsStr) -> Option<(String, Arc<dyn BlockIo>, u64)> {
        let path_str = path.to_string_lossy().to_string();
        let dev =
            super::common::dev_arc(FileBlockIo::open(std::path::Path::new(&path_str), 4096).ok()?);
        Some((path_str, dev, IMAGE))
    }
    let a = std::env::var_os("P08AB_IMAGE")?;
    let mut leaves = Vec::new();
    leaves.push(leaf(&a)?);
    if let Some(b) = std::env::var_os("P08AB_IMAGE_B") {
        leaves.push(leaf(&b)?);
    }
    Some(leaves)
}

/// The MOS config is stored XDR-encoded (`nvlist_pack(..., NV_ENCODE_XDR)`
/// in C `dsl_pool_sync`); the native `unpack` rejects it. Try native first,
/// then XDR.
fn unpack_nvlist(buf: &[u8]) -> Option<Nvlist> {
    Nvlist::unpack(buf)
        .or_else(|_| Nvlist::unpack_xdr(buf))
        .ok()
}

#[test]
pub(super) fn p08ab_wedge_mos_dump() {
    let Some(leaves) = wedge_leaves() else {
        eprintln!("p08ab_wedge_mos_dump: P08AB_IMAGE unset — skipped");
        return;
    };
    let spa = Spa::import(leaves, super::common::entropy())
        .expect("import the wedged state (read-only, no sync)");

    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let ub = spa.uberblock.as_ref().expect("an uberblock");
    eprintln!("=== P08AB WEDGE FORENSICS (read-only) ===");
    eprintln!(
        "uberblock: txg={} version={} timestamp={}",
        ub.ub_txg, ub.ub_version, ub.ub_timestamp
    );

    let dsl = spa.dsl();
    let sb = dsl.sb().clone();
    let arc = dsl.arc();
    let exec = dsl.exec();
    let mut mos =
        Objset::open(sb.clone(), arc, crate::dsl::pool::MOS_OBJSET_ID, txg, exec).expect("the MOS");

    // (1) the MOS live-object roster (types/sizes).
    let mut ids: Vec<u64> = mos.object_ids().into_iter().collect();
    ids.sort_unstable();
    eprintln!("\n[1] MOS live objects ({}):", ids.len());
    for id in &ids {
        eprintln!("  {}", probe_object(&mos, *id));
    }

    // (2) the pool directory (MOS obj 1) — every entry.
    let io = crate::zap::ZapIo::new(txg, arc, exec);
    let mut dir = crate::zap::Zap::open(sb.clone(), crate::dsl::pool::MOS_OBJSET_ID, 1, &io)
        .expect("the pool dir");
    eprintln!("\n[2] pool dir (obj 1) entries:");
    let mut dir_entries = dir.cursor_init(&io).expect("pool dir cursor");
    let mut dir_map = std::collections::BTreeMap::new();
    while let Some(a) = dir_entries.next() {
        let key = String::from_utf8_lossy(&a.name).into_owned();
        dir_map.insert(key.clone(), a.value);
        eprintln!("  {key} = {}", a.value);
    }

    // (3) the MOS config nvlist — the authoritative tree C rebuilds from.
    let cfg_obj = *dir_map
        .get("config")
        .expect("the pool dir's `config` entry");
    eprintln!("\n[3] MOS config object: {cfg_obj}");
    eprintln!("  {}", probe_object(&mos, cfg_obj));
    match read_object(&mut mos, arc, exec, txg, cfg_obj) {
        Some(buf) => match unpack_nvlist(&buf) {
            Some(cfg) => {
                eprintln!("  config nvlist:");
                dump_nvlist("    ", &cfg);
            }
            None => eprintln!("  config nvlist unpack FAILED ({} bytes)", buf.len()),
        },
        None => eprintln!("  config object READ FAILED (dnode absent or unreadable)"),
    }

    // (4) the AVZ (com.delphix:vdev_zap_map) + liveness of every listed ZAP.
    match dir_map.get("com.delphix:vdev_zap_map") {
        Some(&avz_obj) => {
            eprintln!("\n[4] AVZ object: {avz_obj}");
            eprintln!("  {}", probe_object(&mos, avz_obj));
            dump_zap(&sb, arc, exec, txg, avz_obj, "AVZ");
        }
        None => eprintln!("\n[4] pool dir has NO `com.delphix:vdev_zap_map` (the AVZ is unlinked)"),
    }

    // (5) the spa_history record stream (what the oxide `add` committed).
    match dir_map.get("history") {
        Some(&hist_obj) => {
            eprintln!("\n[5] history object: {hist_obj}");
            eprintln!("  {}", probe_object(&mos, hist_obj));
            if let Some(buf) = read_object(&mut mos, arc, exec, txg, hist_obj) {
                let mut off = 0usize;
                let mut idx = 0;
                while off + 8 <= buf.len() {
                    let reclen = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()) as usize;
                    off += 8;
                    if reclen == 0 {
                        break;
                    }
                    if off + reclen > buf.len() {
                        eprintln!(
                            "  [record {idx}] TORN: reclen={reclen}, {} bytes remain",
                            buf.len() - off
                        );
                        break;
                    }
                    let record = &buf[off..off + reclen];
                    off += reclen;
                    match Nvlist::unpack(record) {
                        Ok(nvl) => {
                            eprintln!("  [record {idx}]");
                            dump_nvlist("    ", &nvl);
                        }
                        Err(e) => {
                            eprintln!("  [record {idx}] unpack failed: {e:?} (reclen={reclen})")
                        }
                    }
                    idx += 1;
                }
                if idx == 0 {
                    eprintln!("  (no decodable history records)");
                }
            }
        }
        None => eprintln!("\n[5] pool dir has NO `history` entry"),
    }
}

/// Follow-up pass (same image): for each `vdev_zap_top` / `vdev_leaf_zap` /
/// `vdev_zap_root` key in the MOS config, print liveness + the ZAP's
/// entries (the `ms_unflushed_phys_txgs` array is the panic's operand).
#[test]
pub(super) fn p08ab_wedge_zap_liveness() {
    let Some(leaves) = wedge_leaves() else {
        eprintln!("p08ab_wedge_zap_liveness: P08AB_IMAGE unset — skipped");
        return;
    };
    let spa = Spa::import(leaves, super::common::entropy())
        .expect("import the wedged state (read-only, no sync)");

    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let dsl = spa.dsl();
    let sb = dsl.sb().clone();
    let arc = dsl.arc();
    let exec = dsl.exec();
    let mut mos =
        Objset::open(sb.clone(), arc, crate::dsl::pool::MOS_OBJSET_ID, txg, exec).expect("the MOS");

    // Walk the MOS config nvlist's vdev tree, probing every zap key.
    let io = crate::zap::ZapIo::new(txg, arc, exec);
    let mut dir = crate::zap::Zap::open(sb.clone(), crate::dsl::pool::MOS_OBJSET_ID, 1, &io)
        .expect("the pool dir");
    let cfg_obj = dir
        .lookup(b"config", &io)
        .expect("the pool dir's `config` entry");
    let buf = read_object(&mut mos, arc, exec, txg, cfg_obj).expect("the MOS config");
    let cfg = unpack_nvlist(&buf).expect("the MOS config nvlist");

    eprintln!("\n[6] per-vdev ZAP liveness (from the MOS config tree):");
    let tree = match cfg.iter().find_map(|(n, v)| {
        if n == "vdev_tree" {
            v.as_nvlist()
        } else {
            None
        }
    }) {
        Some(t) => t,
        None => {
            eprintln!("  MOS config has no `vdev_tree`");
            return;
        }
    };
    let probe_vdev = |prefix: &str, vd: &Nvlist| {
        let vid = vd
            .iter()
            .find_map(|(n, v)| (n == "id").then(|| v.as_u64()))
            .flatten()
            .unwrap_or(u64::MAX);
        let vpath = vd
            .iter()
            .find_map(|(n, v)| (n == "path").then(|| v.as_str()))
            .flatten()
            .unwrap_or("?");
        eprintln!("  top id={vid} path={vpath}");
        let kids = vd
            .iter()
            .find_map(|(n, v)| (n == "children").then(|| v.as_nvlist_array()))
            .flatten()
            .unwrap_or(&[]);
        eprintln!("    children: {}", kids.len());
        for key in [
            "com.delphix:vdev_zap_top",
            "com.delphix:vdev_zap_leaf",
            "com.klarasystems:vdev_zap_root",
        ] {
            match vd
                .iter()
                .find_map(|(n, v)| (n == key).then(|| v.as_u64()))
                .flatten()
            {
                Some(zobj) => {
                    eprintln!("    {key} = {zobj}: {}", probe_object(&mos, zobj));
                    if zobj != 0 {
                        dump_zap(&sb, arc, exec, txg, zobj, &format!("{prefix}zap"));
                    }
                }
                None => eprintln!("    {key}: ABSENT from the config nvlist (C would load 0)"),
            }
        }
    };
    probe_vdev("root:", tree);
    let kids = tree
        .iter()
        .find_map(|(n, v)| (n == "children").then(|| v.as_nvlist_array()))
        .flatten()
        .unwrap_or(&[]);
    for (i, child) in kids.iter().enumerate() {
        probe_vdev(&format!("child[{i}]:"), child);
    }
}
