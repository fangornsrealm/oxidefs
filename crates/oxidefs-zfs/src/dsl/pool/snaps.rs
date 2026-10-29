// SPDX-License-Identifier: MIT OR Apache-2.0
//! Snapshot create / destroy (C `dsl_snapshot_*`).

use super::*;

impl DslPool {
    /// Create a snapshot (C `zfs snapshot` → `dsl_dataset_create_snapshot`
    /// → `dsl_dataset_snapshot_sync`): the head exists and is not itself a
    /// snapshot, the tag is unique among the head's snapshots, and the head
    /// passes the space gate. The snapshot is a **record**, not data: the
    /// MVP persists the snapshot's own record object(s) (OLD layout: one
    /// MOS object + the name-ZAP entry `pool/head@tag`; NEW layout: the
    /// full dir + dataset + ZAPs object set, named in the head's
    /// `ds_snapnames_zapobj` under the `tag`) — all data blocks stay in the
    /// head's dnode (the COW'd-out blocks are the K6 deadlist/bpobj territory).
    ///
    /// Space: the record's [`DSL_DATASET_SPACE`] is charged to the **head's**
    /// dir (`dd_used_bytes` + `dd_used_breakdown[DD_USED_SNAP]` + the pool's
    /// dirty space — not `block_born`, which would also bump the head's
    /// `referenced_bytes`, which a snapshot (all shared) does not), and to
    /// the snapshot's own dir under `DD_USED_HEAD` (its own record).
    ///
    /// Chain: the new record takes the head's position in the snapshot
    /// chain (newest-first: `snap.ds_prev_snap_obj/txg` = the head's, `snap.
    /// ds_next_snap_obj` = the head's old next) and the head's
    /// `ds_next_snap_obj` advances to the new record (C
    /// `dsl_dataset_snapshot_sync`'s prev/next wiring); the head's
    /// `ds_num_children` counts the new snapshot.
    ///
    /// Returns the snapshot's dsobj.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag (empty, `/`,
    ///   `@`, `*`);
    /// - [`Error::DatasetNotFound`] — no such head;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists;
    /// - [`Error::QuotaExceeded`] / [`Error::NoSpaceLeft`] — the space gate;
    /// - the mapped ZIO error on a write failure.
    pub fn snapshot(&mut self, head_name: &str, tag: &str, txg: Txg) -> OxideResult<u64> {
        self.check_mutate_gate()?;
        // -- check phase (C `dsl_dataset_create_snapshot`'s checks) --------
        if tag.is_empty() || tag.contains('/') || tag.contains('@') || tag.contains('*') {
            return Err(Error::InvalidArgument);
        }
        let head_full = self.resolve_name(head_name)?;
        if head_full.contains('@') {
            // A snapshot of a snapshot (C: "cannot create snapshot ... "
            // with the `@`-name rejected at the libzfs layer).
            return Err(Error::NotSupported);
        }
        let head_dsobj = self
            .datasets
            .values()
            .find(|d| d.name == head_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        if self
            .dataset(head_dsobj)
            .is_some_and(|d| d.snap_lookup(tag).is_some())
        {
            return Err(Error::AlreadyExists);
        }
        self.willuse_space(head_dsobj, DSL_DATASET_SPACE)?;

        // The head's chain + dir + snapname map, captured before the
        // `&mut self` I/O (NLL).
        let (head_dir, head_snapmap, prev_snap_obj, prev_snap_txg, next_snap_obj) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .expect("the head is in the map");
            (
                head.ds.ds_dir_obj,
                head.ds.ds_snapnames_zapobj,
                head.ds.ds_prev_snap_obj,
                head.ds.ds_prev_snap_txg,
                head.ds.ds_next_snap_obj,
            )
        };
        let tag = tag.to_string();
        let snap_name = format!("{head_full}@{tag}");

        // -- sync phase (C `dsl_dataset_snapshot_sync`) ---------------------
        let snap_dsobj = if self.layout == DslLayout::New {
            self.snapshot_new(
                &snap_name,
                head_dir,
                head_snapmap,
                prev_snap_obj,
                prev_snap_txg,
                next_snap_obj,
                txg,
            )?
        } else {
            self.snapshot_old(
                &snap_name,
                head_dsobj,
                prev_snap_obj,
                prev_snap_txg,
                next_snap_obj,
                txg,
            )?
        };

        // The head: the snap-name entry + the chain advance + the charge,
        // persisted (C `dsl_dataset_snapshot_sync`'s dir-bump +
        // `dsl_dataset_snap_add`).
        {
            let head = self
                .datasets
                .get_mut(&head_dsobj)
                .expect("the head is still in the map");
            head.ds.ds_next_snap_obj = snap_dsobj;
            head.ds.ds_num_children += 1;
            head.snapnames.insert(tag, snap_dsobj);
        }
        self.snapshot_diduse_space(head_dsobj, DSL_DATASET_SPACE);
        self.write_dataset(head_dsobj, txg)?;
        Ok(snap_dsobj)
    }

    /// The OLD name-ZAP layout's snapshot record (C `dsl_dataset_create_sync`
    /// over `dp_names`): one MOS object, block 0 = the combined header, then
    /// the name-map entry (C durability order: record before name). The
    /// parent link is the head's dsobj (C `dd_parent_obj` = the head's
    /// dnode), so the snapshot chains to its head ([`Self::dataset_chain`]).
    pub(super) fn snapshot_old(
        &mut self,
        snap_name: &str,
        head_dsobj: u64,
        prev_snap_obj: u64,
        prev_snap_txg: u64,
        next_snap_obj: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        let dsobj = self.mos_next_object();
        let guid = self.next_guid();
        let mut snap = DslDataset::new(dsobj, snap_name.to_string(), 0, txg, guid);
        snap.dd.dd_parent_obj = head_dsobj;
        snap.ds.ds_prev_snap_obj = prev_snap_obj;
        snap.ds.ds_prev_snap_txg = prev_snap_txg;
        snap.ds.ds_next_snap_obj = next_snap_obj;
        // Its own record's charge: the snapshot's dir `used` = its own
        // [`DSL_DATASET_SPACE`] (the record object), under `DD_USED_HEAD`.
        snap.dd.dd_used_bytes = DSL_DATASET_SPACE;
        snap.dd.dd_used_breakdown[DD_USED_HEAD] = DSL_DATASET_SPACE;
        snap.dd.dd_flags = DD_FLAG_USED_BREAKDOWN;
        // Durability: the record object, then the name-map entry.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, snap.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(snap_name, dsobj, txg)?;
        self.datasets.insert(dsobj, snap);
        Ok(dsobj)
    }

    /// The NEW C-importable layout's snapshot record (C
    /// `dsl_dataset_create_sync_dd` + `dsl_dataset_snapshot_sync`): the full
    /// dir + dataset + ZAPs object set, the dir's head = the snapshot's own
    /// dsobj (parent = the head's dir), and the `tag → dsobj` entry wired
    /// into the head's `ds_snapnames_zapobj` (the commit point — the name
    /// map the import walk and C `zfs list` read; the head dir's child map
    /// holds child *datasets* only, never snapshots).
    pub(super) fn snapshot_new(
        &mut self,
        snap_name: &str,
        head_dir: u64,
        head_snapmap: u64,
        prev_snap_obj: u64,
        prev_snap_txg: u64,
        next_snap_obj: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        if head_snapmap == 0 || head_dir == 0 {
            return Err(Error::DatasetNotFound);
        }
        let tag = snap_name
            .rsplit_once('@')
            .map(|(_, t)| t)
            .unwrap_or(snap_name);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: the snapshot's `ds_fsid_guid` /
        // `ds_guid` are independent (O4 D3) — same derivation as a head's.
        let fsid = fsid_from_guid(guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent: the ZAPs + deadlist + seed bpobj +
        // dataset before the child-map wiring below references the dir).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            let dl_bpobj = mos.next_object();

            // The dir (type 12, 256-byte bonus): the head = the snapshot's
            // own dsobj, the parent = the head's dir, the child-map and
            // props ZAPs.
            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    dsobj,
                    head_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    0,
                    0,
                ),
                txg,
                &self.exec,
            )?;
            // The empty ZAPs: child map (type 13), props (type 15), snap-name
            // map (type 14) — each with a real ZAP type + a micro block 0.
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            // The deadlist (type 50, 320-byte bonus + a micro-ZAP header
            // block 0) — the MVP's empty deadlist; C `dsl_deadlist_clone` of
            // the head's is the D5/K6 work.
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE),
                txg,
                &self.arc,
                &self.exec,
            )?;
            // The seed bpobj (type 5, the 48-byte `bpobj_phys_t` bonus, no
            // data block — an empty bpobj's record lives in the bonus).
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset (type 16, 320-byte bonus): the chain link at the
            // head's position, `DS_FLAG_UNIQUE_ACCURATE` (not
            // `DS_FLAG_INCONSISTENT`).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    prev_snap_obj,
                    prev_snap_txg,
                    next_snap_obj,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire `tag → snapshot dsobj` into the head's
        // `ds_snapnames_zapobj` (the commit point; C `zap_add` on the
        // head's `ds_snapnames_zapobj` in `dsl_dataset_snapshot_sync` —
        // the entry `materialize_snaps` reads on re-import).
        self.with_zap(txg, head_snapmap, |zap, io| {
            zap.update(tag.as_bytes(), dsobj, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry
        // (`mintxg 0 -> empty bpobj`), as `create_dataset_new` does.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // The in-memory record (C `dp_map`), mirroring the on-disk records.
        let mut snap =
            DslDataset::new(dsobj, snap_name.to_string(), self.creation_clock, txg, guid);
        snap.ds = DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: prev_snap_obj,
            ds_prev_snap_txg: prev_snap_txg,
            ds_next_snap_obj: next_snap_obj,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        };
        snap.dd = DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: head_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_used_bytes: DSL_DATASET_SPACE,
            dd_used_breakdown: [DSL_DATASET_SPACE, 0, 0, 0, 0],
            ..DslDirPhys::zeroed()
        };
        self.datasets.insert(dsobj, snap);
        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array) at the next sync (K4).
        self.mos_dirty = true;
        Ok(dsobj)
    }

    /// Destroy the head's snapshots (C `zfs destroy head@tag` /
    /// `zfs destroy head@*`): `tags` empty (or containing `*`) = all of the
    /// head's snapshots. Each destroy runs through the snapshot path (the
    /// unchain + charge-back the head depends on); the per-tag destroys are
    /// independent (S03's order-independence — each snapshot carries its
    /// own charge, so the convergent end-state does not depend on order).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such head, or a tag the head does
    ///   not have;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::TemporarilyUnavailable`] — a held or cloned snapshot
    ///   (EBUSY, [`busy_message`]'s wording);
    /// - the mapped ZIO error on a failure.
    pub fn destroy_snaps(
        &mut self,
        head_name: &str,
        tags: Vec<String>,
        txg: Txg,
        defer: bool,
    ) -> OxideResult<()> {
        self.check_mutate_gate()?;
        let head_full = self.resolve_name(head_name)?;
        if head_full.contains('@') {
            return Err(Error::NotSupported);
        }
        let head_dsobj = self
            .datasets
            .values()
            .find(|d| d.name == head_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        let doomed: Vec<String> = if tags.is_empty() || tags.iter().any(|t| t == "*") {
            self.dataset(head_dsobj)
                .expect("the head is in the map")
                .snapnames
                .keys()
                .cloned()
                .collect()
        } else {
            for tag in &tags {
                if self
                    .dataset(head_dsobj)
                    .is_some_and(|h| h.snap_lookup(tag).is_some())
                {
                    continue;
                }
                return Err(Error::DatasetNotFound);
            }
            tags
        };
        for tag in doomed {
            self.destroy_one_snap(head_dsobj, &tag, txg, defer)?;
        }
        Ok(())
    }

    /// Destroy one snapshot of the head (C `zfs destroy head@tag` →
    /// `dsl_dataset_destroy`'s snapshot path): the gates, the
    /// layout-dispatched record reclaim, and the head's unchain + charge-back
    /// (C `dsl_dataset_destroy_snap_sync`).
    ///
    /// `defer` (C `zfs destroy -d` → `lzc_destroy_snaps(nv, defer, &err)`,
    /// the park branch at `dsl_destroy.c:323-333`): a deferred destroy of a
    /// snapshot that has a hold or a live clone **parks** it — the
    /// `DS_FLAG_DEFER_DESTROY` flag is set and the record **survives**
    /// (nothing is freed; the last clone's later destroy reclaims it via the
    /// [`Self::free_dataset_new`] rmorigin). A deferred destroy of a snap
    /// with **no** holds and **no** clones is freed inline (C frees it at
    /// once). The non-defer path refuses a held or cloned snap with EBUSY
    /// (C reports the clone case as `EEXIST`; OX reports both as EBUSY +
    /// [`busy_message`] — the documented O11 divergence).
    pub(super) fn destroy_one_snap(
        &mut self,
        head_dsobj: u64,
        tag: &str,
        txg: Txg,
        defer: bool,
    ) -> OxideResult<()> {
        // Capture the snap's identity + its hold state before any `mut self`
        // I/O (NLL: don't hold the `datasets` borrow).
        let (snap_name, snap_dsobj, has_holds) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{}@{}", head.name, tag);
            let has_holds = self
                .datasets
                .get(&snap_dsobj)
                .is_some_and(|s| !s.userholds.is_empty());
            (snap_name, snap_dsobj, has_holds)
        };
        // The "has clones" gate (C `dsl_destroy.c:86-90`'s
        // `ds_num_children > 1`), protocol-dispatched ([`Self::snap_clone_count`]).
        let has_clones = self.snap_clone_count(snap_dsobj, txg)? > 0;
        if defer {
            // G1 (C `dsl_destroy.c:323-333`): a deferred destroy of a held or
            // cloned snap parks it — set `DS_FLAG_DEFER_DESTROY`, persist, and
            // leave the record in place (the clone's destroy later reclaims it).
            if has_holds || has_clones {
                let snap = self
                    .datasets
                    .get_mut(&snap_dsobj)
                    .ok_or(Error::DatasetNotFound)?;
                snap.ds.ds_flags |= DS_FLAG_DEFER_DESTROY;
                self.write_dataset(snap_dsobj, txg)?;
                return Ok(());
            }
            // defer + no holds + no clones: C frees it now — fall through to
            // the inline reclaim.
        } else if has_holds || has_clones {
            // The gates (C `EBUSY` for a hold; the clone case is `EEXIST` in
            // C, `EBUSY` in OX — the documented O11 divergence).
            let _ = busy_message("destroy", &snap_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }
        // The record reclaim + unchain (the shared helper).
        self.free_snap_and_unchain(head_dsobj, tag, txg)
    }

    /// Reclaim one NEW-layout snapshot record (C `dsl_dataset_destroy_snap_
    /// sync`, dsl_destroy.c:390-567): free the deadlist (B1: the pool-shared
    /// `empty_bpobj` is refcount-decremented, never double-freed), unwire the
    /// `tag` entry from the head's `ds_snapnames_zapobj` (the commit point),
    /// free the snapshot's own `ds_next_clones_obj` (C's G7 `ASSERT0(
    /// zap_count == 0)` guard), the `ds_props_obj` / `ds_userrefs_obj`, and
    /// the dataset record.
    ///
    /// **G4** — the dir, child map, dir-props, and `ds_snapnames_zapobj`
    /// belong to the **dir**, not the snapshot: an OX-created snapshot
    /// ([`Self::snapshot_new`]) owns its dir, so those go too; a C-shape
    /// origin snapshot **shares** the head's dir and C `dsl_dir_rele`s it
    /// (dsl_destroy.c:565) — it is never freed. Freeing the shared dir's
    /// objects here would free the head's live child map / props.
    pub(super) fn free_snapshot_new(
        &mut self,
        snap_name: &str,
        dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        // Capture the snapshot's objects + the head's snapname map + the
        // shared-dir discriminator before any `mut self` I/O (NLL: don't
        // hold the `datasets` borrow).
        let (
            dir,
            childmap,
            dir_props,
            snapmap,
            deadlist,
            head_snapmap,
            next_clones,
            ds_props,
            ds_userrefs,
            shared_dir,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let dir = d.ds.ds_dir_obj;
            let childmap = d.dd.dd_child_dir_zapobj;
            let dir_props = d.dd.dd_props_zapobj;
            let snapmap = d.ds.ds_snapnames_zapobj;
            let deadlist = d.ds.ds_deadlist_obj;
            let next_clones = d.ds.ds_next_clones_obj;
            let ds_props = d.ds.ds_props_obj;
            let ds_userrefs = d.ds.ds_userrefs_obj;
            // The head (`snap_name` is `head@tag`) — its dir (G4) + snapname
            // map (the commit-point unwire).
            let (head_dir, head_snapmap) = snap_name
                .rsplit_once('@')
                .and_then(|(head, _)| {
                    self.datasets
                        .values()
                        .find(|p| p.name == head)
                        .map(|p| (p.ds.ds_dir_obj, p.ds.ds_snapnames_zapobj))
                })
                .unwrap_or((0, 0));
            // G4: the snapshot **shares** the head's dir (a C-shape origin
            // snapshot) iff both `ds_dir_obj` agree and are non-zero — an
            // OX-created snapshot owns a distinct dir.
            let shared_dir = dir != 0 && dir == head_dir;
            (
                dir,
                childmap,
                dir_props,
                snapmap,
                deadlist,
                head_snapmap,
                next_clones,
                ds_props,
                ds_userrefs,
                shared_dir,
            )
        };

        // Unwire the `tag` entry from the head's `ds_snapnames_zapobj` (C
        // `dsl_dataset_snap_remove`, dsl_destroy.c:530-535).
        if head_snapmap != 0 {
            let tag = snap_name
                .rsplit_once('@')
                .map(|(_, t)| t)
                .unwrap_or(snap_name);
            self.with_zap(txg, head_snapmap, |zap, io| zap.remove(tag.as_bytes(), io))?;
        }

        // The deadlist (C `dsl_deadlist_free`, dsl_destroy.c:437; B1: the
        // pool-shared `empty_bpobj` is refcount-decremented, never
        // double-freed).
        self.destroy_deadlist(deadlist, txg)?;

        // G7 (C `dsl_destroy.c:550-558`): the snapshot's `ds_next_clones_obj`
        // ZAP must be **empty** before it is freed — C
        // `ASSERT0(zap_count(..., dsl_dataset_phys(ds)->ds_next_clones_obj,
        // &count) && count == 0)` (a live clone would be a C panic). A
        // non-empty ZAP is the mapped `Corrupt`. Checked before the `mos`
        // session below (a `with_zap` reassigns `self.sb`; don't straddle it
        // with an open `mos`).
        let free_next_clones = if next_clones != 0 {
            let count = self.with_zap(txg, next_clones, |zap, io| zap.count(io))?;
            if count != 0 {
                return Err(Error::Corrupt);
            }
            true
        } else {
            false
        };

        // Free the remaining objects (child before parent, C order). G4:
        // the dir / child map / dir-props / `ds_snapnames_zapobj` go **only
        // when the snapshot owns its dir** (OX-shape); a C-shape snapshot's
        // dir is the head's and must survive.
        {
            let mut mos = Objset::open(self.sb.clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if !shared_dir {
                for obj in [childmap, dir_props, snapmap, dir] {
                    if obj != 0 {
                        mos.free_object(obj, txg, &self.arc, &self.exec)?;
                    }
                }
            }
            if free_next_clones {
                mos.free_object(next_clones, txg, &self.arc, &self.exec)?;
            }
            if ds_props != 0 {
                mos.free_object(ds_props, txg, &self.arc, &self.exec)?;
            }
            if ds_userrefs != 0 {
                mos.free_object(ds_userrefs, txg, &self.arc, &self.exec)?;
            }
            // The dataset record (C `dmu_object_free_zapified`, dsl_destroy.c:567).
            mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.datasets.remove(&dsobj);
        // The dataset graph changed: refresh the C-visible MOS at the next
        // sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// The snapshot-creation charge to the head's dir (C
    /// `dsl_dataset_diduse_space` on the snapshot's record, accounted under
    /// the head's `DD_USED_SNAP`): `dd_used_bytes` + the breakdown + the
    /// pool's dirty space. Not [`DslDataset::block_born`] — that would also
    /// bump the head's `referenced_bytes`, which a snapshot (all shared) does
    /// not.
    pub(super) fn snapshot_diduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if let Some(head) = self.datasets.get_mut(&head_dsobj) {
            head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_add(delta);
            head.dd.dd_used_breakdown[DD_USED_SNAP] =
                head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(delta);
        }
        self.dirty_space = self.dirty_space.saturating_add(delta);
    }

    /// Cancel a [`Self::snapshot_diduse_space`] (the snapshot destroy path —
    /// C `dsl_dataset_undirty_space` on the head's dir).
    pub(super) fn snapshot_unduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if let Some(head) = self.datasets.get_mut(&head_dsobj) {
            head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_sub(delta);
            head.dd.dd_used_breakdown[DD_USED_SNAP] =
                head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_sub(delta);
        }
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }

    // -- clones + promote (C `zfs clone` / `zfs promote`) ------------------
}
