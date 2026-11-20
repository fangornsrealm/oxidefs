// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opening OX-created pools (the new-layout walk).

use super::*;

/// The valid C `metaslab_shift` range: `zfs_vdev_min_ms_shift` ..
/// `zfs_vdev_max_ms_shift` (16 .. 34 — see [`metaslab_shift_for`]).
pub(super) const MS_SHIFT_MIN: u64 = 16;

pub(super) const MS_SHIFT_MAX: u64 = 34;

/// The space-map unit shift (`vdev_ashift`) for a C pool. C writes `smp_alloc`
/// in **bytes** but the on-disk entries in units of `2^ashift` — exactly one
/// shift in `[9, 16]` satisfies `smp_alloc == alloc_units << ashift` for every
/// map with allocated space, so the on-disk data pins it. The label hint breaks
/// an all-free pool's ambiguity; C's default (`SPA_MINBLOCKSHIFT`) is the
/// fallback (the file/disk auto-ashift both default to it).
pub(super) fn resolve_ashift(hint: Option<u64>, maps: &[&(SpaceMapPhys, Vec<u8>)]) -> u64 {
    const DEFAULT: u64 = ASHIFT_MIN;
    let hinted = hint.filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX));
    let mut matching: Vec<u64> = Vec::new();
    'candidate: for shift in ASHIFT_MIN..=ASHIFT_MAX {
        for (phys, body) in maps {
            if phys.smp_alloc == 0 {
                continue; // all-free: carries no unit-size information
            }
            let len = core::cmp::min(phys.smp_length as usize, body.len());
            if len % 8 != 0 {
                continue; // undecodable: skip this map's evidence
            }
            let alloc_units: u64 = decode_entries(&body[..len])
                .into_iter()
                .filter_map(|de| match de {
                    DecodedEntry::Data(e) if e.typ == MapType::Alloc => Some(e.run),
                    _ => None,
                })
                .sum();
            if alloc_units.checked_mul(1u64 << shift) != Some(phys.smp_alloc) {
                continue 'candidate;
            }
        }
        matching.push(shift);
    }
    match matching.len() {
        1 => matching[0],
        0 => hinted.unwrap_or(DEFAULT),
        _ => hinted
            .filter(|h| matching.contains(h))
            .unwrap_or(matching[0]),
    }
}

/// Reconstruct a pool from the OLD name-ZAP layout (the K2 MVP): full name →
/// dsobj, each dataset from its block 0 (the combined header).
pub(super) fn open_old_layout(
    mut sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, DslDataset>, u64)> {
    let io = ZapIo::new(txg, arc, exec);
    // The name map (C `dp_names`): full name → dsobj.
    let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
    let mut cursor = zap.cursor_init(&io)?;
    let mut entries: Vec<(String, u64)> = Vec::new();
    while let Some(attr) = cursor.next() {
        if attr.name == b"free_bpobj" {
            continue;
        }
        let dsname = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
        entries.push((dsname.to_string(), attr.value));
    }
    sb = zap.close();
    entries.sort(); // the cursor yields HCD order; normalize by name

    // Every dataset, from its block 0 (C `dsl_dataset_hold_obj`'s restore).
    let mut datasets = BTreeMap::new();
    let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
    for (dsname, dsobj) in entries {
        let block = mos.read(dsobj, 0, txg, arc, exec)?;
        datasets.insert(dsobj, DslDataset::from_block(dsobj, dsname, &block)?);
    }
    let _ = mos.close();

    let root_dsobj = datasets
        .values()
        .find(|d| d.name == name)
        .map(|d| d.dsobj)
        .ok_or(Error::PoolNotFound)?;
    Ok((datasets, root_dsobj))
}

/// Fold one C props-ZAP entry into [`DslProps`] (the C
/// `dsl_prop_get_ds_impl` ZAP layout): the local `<name>` record, the
/// received `<name>$recvd` record, the explicit-inherit marker
/// `<name>$inherit` (C stores a throwaway 0 value — `zap_update(…, 8, 1,
/// &dummy)`), the `$hasrecvd` sentinel, and the user properties (a C pool
/// may carry entries for properties the MVP registry does not know — C
/// gates on its own 81-property table, not this one).
pub(super) fn c_props_zap_entry(props: &mut DslProps, name: &str, value: &[u8]) -> OxideResult<()> {
    if name == HAS_RECVD {
        props.set_hasrecvd();
        return Ok(());
    }
    if name.strip_suffix(INHERIT_SUFFIX).is_some() {
        props.insert_record(name, DslPropValue::Int(0), DslPropSource::Inherited);
        return Ok(());
    }
    if name.strip_suffix(IUV_SUFFIX).is_some() {
        // C `dsl_prop_set_iuv`'s fallback slot (old-ZFS compatibility): the
        // base entry carries the readable value (for C's two specials,
        // the default — the MVP's `Str` model has no index table to decode
        // the parked value, a documented divergence). Skip the phantom
        // record so it does not pollute the map.
        return Ok(());
    }
    let (base, source) = match name.strip_suffix(RECVD_SUFFIX) {
        Some(base) => (base, DslPropSource::Received),
        None => (name, DslPropSource::Local),
    };
    let value = c_props_zap_value(base, value)?;
    props.insert_record(name, value, source);
    Ok(())
}

/// A C props-ZAP value for property `base`: a registry integer property
/// keeps its 8-byte little-endian value, and so does an unknown 8-byte
/// value (C's index-type properties outside the MVP registry are stored as
/// 8-byte integers); everything else is the raw byte string, with C's
/// NUL terminator (C's string `zap_update` is `intsz=1, numints=strlen+1`)\
/// stripped — it is not part of the value (C reads it as a C string).
pub(super) fn c_props_zap_value(base: &str, value: &[u8]) -> OxideResult<DslPropValue> {
    let is_int = match prop_desc(base) {
        Some(d) if d.kind == DslPropKind::Int => true,
        None => value.len() == 8,
        _ => false,
    };
    if is_int {
        let b: [u8; 8] = value.try_into().map_err(|_| Error::Corrupt)?;
        return Ok(DslPropValue::Int(u64::from_le_bytes(b)));
    }
    let s = String::from_utf8(value.to_vec()).map_err(|_| Error::Corrupt)?;
    // C's NUL terminator is not part of the value (C reads it as a C string);
    // our own writes carry it too (the same `intsz=1, numints=strlen+1` shape).
    let trimmed = s.strip_suffix('\0').unwrap_or(s.as_str());
    Ok(DslPropValue::Str(trimmed.to_string()))
}

/// Load a dataset's C props ZAP into [`DslProps`] (the C
/// `dsl_dataset_hold_obj` property restore: the head's
/// `dd->dd_props_zapobj`, a snapshot's `ds->ds_props_obj`). A `0` object
/// id is an empty map (C: no props ZAP → every property at its default).
pub(super) fn load_dataset_props_zap(
    sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    zapobj: u64,
) -> OxideResult<(DmuSuperblock, DslProps)> {
    let mut props = DslProps::new();
    if zapobj == 0 {
        return Ok((sb, props));
    }
    let io = ZapIo::new(txg, arc, exec);
    let mut zap = Zap::open(sb, MOS_OBJSET_ID, zapobj, &io)?;
    let mut cursor = zap.cursor_init(&io)?;
    while let Some(attr) = cursor.next() {
        let name = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
        c_props_zap_entry(&mut props, name, &attr.value_bytes)?;
    }
    let sb = zap.close();
    Ok((sb, props))
}

/// Reconstruct a pool from the NEW C-importable dir-tree layout (K2a Step 2):
/// the root dataset (from the root dir's head), the `$ORIGIN` head + origin
/// snap (from the root's `prev_snap` chain), and every user dataset (walked
/// from the root dir's child map, names `{pool}/{...}`).
pub(super) fn open_new_layout(
    mut sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, DslDataset>, u64)> {
    let io = ZapIo::new(txg, arc, exec);

    // The pool dir (MOS object 1): `root_dataset` → the root dir.
    let root_dir = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let rd = zap.lookup(b"root_dataset", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_dataset lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        rd
    };

    // The root dataset (one open→read→close pass over the MOS — the C
    // `dsl_dataset_hold_obj` restore, here over the dnode bonuses).
    let mut datasets = BTreeMap::new();
    let (root_ds, root_dir_phys, root_ds_phys, root_childmap) = {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let root_dir_phys = read_dir_bonus(&mut mos, root_dir, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_dir_bonus(root_dir={root_dir}) failed: {e:?}");
            e
        })?;
        let root_ds = root_dir_phys.dd_head_dataset_obj;
        let root_childmap = root_dir_phys.dd_child_dir_zapobj;
        let root_ds_phys = read_ds_bonus(&mut mos, root_ds, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_ds_bonus(root_ds={root_ds}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (root_ds, root_dir_phys, root_ds_phys, root_childmap)
    };
    {
        // The root dataset (name = the pool name). Its props come from the
        // dir's props ZAP (C `dsl_prop_get_ds` for a head dataset — the
        // pool's zpool properties live in the same ZAP, C
        // `dsl_pool_get_prop` → `dp_root_dir`'s props).
        let props_zapobj = root_dir_phys.dd_props_zapobj;
        let mut root = DslDataset::new(root_ds, name.to_string(), 0, txg, root_ds_phys.ds_guid);
        root.ds = root_ds_phys;
        root.dd = root_dir_phys;
        let (loaded_sb, props) =
            load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
                crate::p07ab!("P07AB_OINL load props (root) failed: {e:?}");
                e
            })?;
        root.props = props;
        datasets.insert(root_ds, root);
        sb = loaded_sb;
    }

    // The `$ORIGIN` head + origin snap. C (dsl_pool.c:288): the pool's
    // `$ORIGIN` dir is a child of the pool dir (keyed `$ORIGIN` in the
    // root's `dd_child_dir_zapobj`); the `$ORIGIN` head is that dir's
    // `dd_head_dataset_obj`, and the head's `ds_prev_snap_obj` is the origin
    // snap (C `dp_origin_snap`). Deriving these from the root's *own*
    // snapshot chain (the old way) is wrong: the root's first snapshot is a
    // real user snapshot, and where a pool's origin dsobj equals its root's
    // the lookup collides (the `$ORIGIN` head insert overwrites the root,
    // dropping it from the map). Reading the `$ORIGIN` dir is C-faithful.
    let origin_dir = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, root_childmap, &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_childmap open failed: {e:?}");
            e
        })?;
        let d = zap.lookup(b"$ORIGIN", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL $ORIGIN lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        d
    };
    {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let origin_dir_phys = read_dir_bonus(&mut mos, origin_dir, arc, txg, exec)?;
        let origin_head = origin_dir_phys.dd_head_dataset_obj;
        let origin_head_phys = read_ds_bonus(&mut mos, origin_head, arc, txg, exec)?;
        let origin_snap = origin_head_phys.ds_prev_snap_obj;
        let origin_snap_phys = read_ds_bonus(&mut mos, origin_snap, arc, txg, exec)?;
        sb = mos.close();
        // The `$ORIGIN` head + origin snap (the two specials sharing the
        // `$ORIGIN` dir; pool-prefix-free names, C `dp_map` convention).
        // Their props: the head's from the `$ORIGIN` dir's props ZAP, the
        // snap's from its `ds_props_obj` (C: snapshot props live in the
        // dataset record, not the dir's).
        let (loaded_sb, head_props) =
            load_dataset_props_zap(sb, arc, exec, txg, origin_dir_phys.dd_props_zapobj)?;
        let (loaded_sb, snap_props) =
            load_dataset_props_zap(loaded_sb, arc, exec, txg, origin_snap_phys.ds_props_obj)?;
        sb = loaded_sb;
        let mut head = DslDataset::new(
            origin_head,
            "$ORIGIN".to_string(),
            0,
            txg,
            origin_head_phys.ds_guid,
        );
        head.ds = origin_head_phys;
        head.dd = origin_dir_phys;
        head.props = head_props;
        datasets.insert(origin_head, head);
        let mut snap = DslDataset::new(
            origin_snap,
            "$ORIGIN@$ORIGIN".to_string(),
            0,
            txg,
            origin_snap_phys.ds_guid,
        );
        snap.ds = origin_snap_phys;
        snap.dd = origin_dir_phys;
        snap.props = snap_props;
        datasets.insert(origin_snap, snap);
    }

    // The root head's user snapshots (C `zfs list -t all` lists them right
    // after the head): a snapshot has no dir-tree entry (it is not in
    // `dd_child_dir_zapobj`), only the head's `ds_snapnames_zapobj` names it.
    sb = materialize_snaps(sb, root_ds, &name, &mut datasets, arc, exec, txg)?;

    // Walk the root dir's child map for the user datasets (the `$MOS` /
    // `$ORIGIN` / `$FREE` specials are skipped — the head/snap are above).
    let children = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, root_childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        if seg == b"$MOS" || seg == b"$ORIGIN" || seg == b"$FREE" {
            continue;
        }
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        sb = walk_new_dir(
            sb,
            child_dir,
            &format!("{name}/{seg}"),
            &mut datasets,
            arc,
            exec,
            txg,
        )
        .map_err(|e| {
            crate::p07ab!("P07AB_OINL walk_new_dir({seg:?}, dir={child_dir}) failed: {e:?}");
            e
        })?;
    }

    // Restore each dataset's resumable-receive state (a paused `receive -s`
    // — the NEW layout's counterpart of the OLD layout's block-0 extras):
    // the pool dir's `resume_token_<dsobj>` key (C-invisible), written by
    // `write_dataset` and diffed by `DslPool::sync`. Absent → no state.
    // Restored before the pool-open sweep, so a kept partial's resume state
    // exempts it from `destroy_inconsistent` (C
    // `dsl_dataset_has_resume_receive_state`).
    {
        let mut dir = Zap::open(sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL pool dir open (resume restore) failed: {e:?}");
            e
        })?;
        for (dsobj, ds) in datasets.iter_mut() {
            let key = format!("resume_token_{dsobj}");
            match dir.lookup_bytes(key.as_bytes(), &io) {
                Ok(bytes) => {
                    let enc = String::from_utf8(bytes).map_err(|_| Error::Corrupt)?;
                    ds.resume_state = Some(ResumeToken::decode(&enc).map_err(|_| Error::Corrupt)?);
                }
                Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let _sb = dir.close(); // read-only pass; the open's `sb` is the caller's
    }

    Ok((datasets, root_ds))
}

/// Walk one dir's head dataset + its child map (the NEW-layout open),
/// naming the dataset `{full_name}` and recursing over every child as
/// `{full_name}/{segment}`.
pub(super) fn walk_new_dir(
    mut sb: DmuSuperblock,
    dir_obj: u64,
    full_name: &str,
    datasets: &mut BTreeMap<u64, DslDataset>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<DmuSuperblock> {
    let io = ZapIo::new(txg, arc, exec);
    // The dir's head (dataset) + both records + the child map (one
    // open→read→close pass over the MOS).
    let (head, ds_phys, dir_phys, childmap) = {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let dir_phys = read_dir_bonus(&mut mos, dir_obj, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_dir_bonus(dir={dir_obj}, {full_name}) failed: {e:?}");
            e
        })?;
        let head = dir_phys.dd_head_dataset_obj;
        let childmap = dir_phys.dd_child_dir_zapobj;
        let ds_phys = read_ds_bonus(&mut mos, head, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_ds_bonus(head={head}, {full_name}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (head, ds_phys, dir_phys, childmap)
    };
    let props_zapobj = dir_phys.dd_props_zapobj;
    let mut ds = DslDataset::new(head, full_name.to_string(), 0, txg, ds_phys.ds_guid);
    ds.ds = ds_phys;
    ds.dd = dir_phys;
    // The head's props (C `dsl_dataset_hold_obj` loading the props ZAP —
    // the `mountpoint` / `refquota` / `refreservation` records a C pool
    // carries; the empty-ZAP case stays at every default).
    let (loaded_sb, props) =
        load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
            crate::p07ab!("P07AB_WND load props ({full_name}) failed: {e:?}");
            e
        })?;
    sb = loaded_sb;
    // A volume (C `zvol` dataset): its marker is the `volsize` /
    // `volblocksize` props records (the C `zfs_get_dataset_type` proxy —
    // `zfs_prop_get_int(ds, ZFS_PROP_VOLSIZE) != 0`), and the volume data
    // object is the C two-object layout (allocated immediately after the
    // dataset object — `create_volume_new`). Restore the in-memory `vol_obj`
    // link from that invariant (use the **record** presence, not
    // `props.get`, which falls back to the registry default of 0).
    if props.record("volsize").is_some() && props.record("volblocksize").is_some() {
        ds.vol_obj = head + 1;
    }
    ds.props = props;
    datasets.insert(head, ds);

    // The head's snapshots (C `dsl_dataset_snapmap`): named in the head's
    // `ds_snapnames_zapobj`, listed by C `zfs list -t all` right after the
    // head (a snapshot has no dir-tree entry of its own).
    sb = materialize_snaps(sb, head, full_name, datasets, arc, exec, txg)?;

    // Recurse into the child map (every child is a user dataset here).
    let children = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        sb = walk_new_dir(
            sb,
            child_dir,
            &format!("{full_name}/{seg}"),
            datasets,
            arc,
            exec,
            txg,
        )?;
    }
    Ok(sb)
}

/// Materialize one head's snapshots (C `dsl_dataset_snapmap`): read the
/// head's `ds_snapnames_zapobj` ZAP (`tag → snapshot dsobj`), read each
/// snapshot's ds + dir bonus records, and insert the map entry as
/// `{head_name}@{tag}` (the `DslPool::snapshot` convention). The head's
/// `snapnames` (`dsl_dataset_snap_lookup`) is filled from the same ZAP.
pub(super) fn materialize_snaps(
    mut sb: DmuSuperblock,
    head_dsobj: u64,
    head_name: &str,
    datasets: &mut BTreeMap<u64, DslDataset>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<DmuSuperblock> {
    let snapmap_obj = datasets
        .get(&head_dsobj)
        .map(|d| d.ds.ds_snapnames_zapobj)
        .unwrap_or(0);
    if snapmap_obj == 0 {
        return Ok(sb);
    }
    let io = ZapIo::new(txg, arc, exec);
    let snaps = {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, snapmap_obj, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    if snaps.is_empty() {
        return Ok(sb);
    }
    let mut new_snaps: Vec<(String, u64, DslDataset)> = Vec::new();
    {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        for (tag, snap_obj) in snaps {
            let tag = core::str::from_utf8(&tag).map_err(|_| Error::Corrupt)?;
            let snap_phys = read_ds_bonus(&mut mos, snap_obj, arc, txg, exec).map_err(|e| {
                crate::p07ab!(
                    "P07AB_MATSNAPS read_ds_bonus(snap={snap_obj}, {head_name}@{tag}) failed: {e:?}"
                );
                e
            })?;
            let snap_dir =
                read_dir_bonus(&mut mos, snap_phys.ds_dir_obj, arc, txg, exec).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_MATSNAPS read_dir_bonus(dir={:?}, {head_name}@{tag}) failed: {e:?}",
                        snap_phys.ds_dir_obj
                    );
                    e
                })?;
            let mut snap = DslDataset::new(
                snap_obj,
                format!("{head_name}@{tag}"),
                0,
                txg,
                snap_phys.ds_guid,
            );
            snap.ds = snap_phys;
            snap.dd = snap_dir;
            new_snaps.push((tag.to_string(), snap_obj, snap));
        }
        sb = mos.close();
    }
    if let Some(head) = datasets.get_mut(&head_dsobj) {
        for (tag, snap_obj, _) in &new_snaps {
            head.snapnames.insert(tag.clone(), *snap_obj);
        }
    }
    for (_tag, snap_obj, mut snap) in new_snaps {
        // The snap's own props (C: snapshots carry theirs in `ds_props_obj`,
        // not the head's dir props ZAP).
        let (loaded_sb, props) = load_dataset_props_zap(sb, arc, exec, txg, snap.ds.ds_props_obj)
            .map_err(|e| {
            crate::p07ab!("P07AB_MATSNAPS load props ({head_name}) failed: {e:?}");
            e
        })?;
        sb = loaded_sb;
        snap.props = props;
        datasets.insert(snap_obj, snap);
    }
    Ok(sb)
}

/// Read a dir's `dsl_dir_phys_t` bonus (the 256-byte record) from the MOS.
pub(super) fn read_dir_bonus(
    mos: &mut Objset,
    dir_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<DslDirPhys> {
    let bonus = match mos.bonus(dir_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DIR_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(DslDirPhys::from_bytes(&bonus))
}

/// Read a dataset's `dsl_dataset_phys_t` bonus (the 320-byte record) from the MOS.
pub(super) fn read_ds_bonus(
    mos: &mut Objset,
    ds_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<DslDatasetPhys> {
    let bonus = match mos.bonus(ds_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DATASET_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(DslDatasetPhys::from_bytes(&bonus))
}

// ─────────────────────────────────────────────────────────────────
// Tests (the PLAN §6 green gate)
// ─────────────────────────────────────────────────────────────────────
