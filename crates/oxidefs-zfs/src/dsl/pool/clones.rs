// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clone bookkeeping, clone create / destroy and promote (C `dsl_clone_*`).

use super::*;
use alloc::boxed::Box;

impl DslPool {
    /// Whether `origin_dsobj`'s clone bookkeeping uses the **D5**
    /// (C-parity) protocol — the `ds_num_children` counter plus the
    /// `ds_next_clones_obj` / `dd_clones` ZAPs — instead of the **O13**
    /// `dd_clones` count (the sites: [`Self::snap_clone_count`],
    /// [`Self::destroy_clone_bookkeeping`], the create-side half of
    /// [`Self::clone_dataset_new`]).
    ///
    /// A member of [`Self::origin_datasets`] (the `$ORIGIN` pair and the
    /// imported snapshots carrying a `ds_next_clones_obj` ZAP) always does.
    /// So does any record with `ds_num_children != 0`: the fork stamps
    /// `ds_num_children = 1` on every snapshot it creates (the head counts
    /// as its first child, C `dsl_dataset.c:1773`) and a fork snapshot's
    /// `dd_clones` field is a `DSL_CLONES` ZAP id (type 52), never a count —
    /// so a non-zero `ds_num_children` unambiguously marks the C protocol,
    /// including an imported C snapshot that has never carried a clone
    /// (both ZAP ids still 0 — its D5 bookkeeping must lazily create them,
    /// C `dsl_dataset_create_sync_dd`). OX-native snapshots keep
    /// `ds_num_children == 0` (their O13 clone count lives in `dd_clones`).
    ///
    /// **Callers must pass a snapshot dsobj** (a clone origin — the sites
    /// above all do): an OX *head* counts its snapshots in
    /// `ds_num_children` too, but a head is never a clone origin, so it
    /// never reaches this predicate.
    pub(super) fn clone_bookkeeping_is_d5(&self, origin_dsobj: u64) -> bool {
        self.origin_datasets.contains(&origin_dsobj)
            || self
                .datasets
                .get(&origin_dsobj)
                .is_some_and(|d| d.ds.ds_num_children != 0)
    }

    /// Ensure the origin snapshot's two clone-bookkeeping ZAPs exist, lazily
    /// creating each absent one (C `dsl_dataset_create_sync_dd`,
    /// dsl_dataset.c:1257-1274, `zap_create`s each on the first clone), and
    /// return the two ids. The record's `ds_next_clones_obj` / `dd_clones`
    /// fields are updated in memory; the caller persists them with
    /// [`Self::write_dataset`] **after** seeding the entries — the record
    /// referencing the ZAPs is the final write, so a crash before it leaves
    /// C's pre-state (plus at most leaked ZAPs), never a record pointing at
    /// a ZAP C cannot find.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `origin_dsobj`;
    /// - the mapped ZIO error on a create/write failure.
    pub(super) fn ensure_clone_bookkeeping_zaps(
        &mut self,
        origin_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<(u64, u64)> {
        let mut next_clones_zap = self
            .datasets
            .get(&origin_dsobj)
            .ok_or(Error::DatasetNotFound)?
            .ds
            .ds_next_clones_obj;
        let mut clones_zap = self
            .datasets
            .get(&origin_dsobj)
            .ok_or(Error::DatasetNotFound)?
            .dd
            .dd_clones;
        if next_clones_zap != 0 && clones_zap != 0 {
            return Ok((next_clones_zap, clones_zap));
        }
        {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if next_clones_zap == 0 {
                let z = mos.next_object();
                mos.create_object(
                    z,
                    MOS_BLOCKSIZE,
                    ot::NEXT_CLONES,
                    ot::NONE,
                    &[],
                    txg,
                    &self.exec,
                )?;
                mos.write(
                    z,
                    0,
                    zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
                next_clones_zap = z;
            }
            if clones_zap == 0 {
                let z = mos.next_object();
                mos.create_object(
                    z,
                    MOS_BLOCKSIZE,
                    ot::DSL_CLONES,
                    ot::NONE,
                    &[],
                    txg,
                    &self.exec,
                )?;
                mos.write(
                    z,
                    0,
                    zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
                clones_zap = z;
            }
            self.sb = mos.close();
        }
        if let Some(snap) = self.datasets.get_mut(&origin_dsobj) {
            snap.ds.ds_next_clones_obj = next_clones_zap;
            snap.dd.dd_clones = clones_zap;
        }
        Ok((next_clones_zap, clones_zap))
    }

    /// Propagate the origin snapshot's `dd_clones` (the clones-ZAP id) to
    /// every other dataset that **shares its dir** (G7, shared-dir
    /// clobbering): [`Self::write_dataset`] writes `dd` to the shared
    /// `ds_dir_obj` from *either* record, so every sharer must hold a
    /// byte-identical `dd`. [`Self::ensure_clone_bookkeeping_zaps`] sets
    /// `dd.dd_clones` on the origin snapshot only; its head (the usual
    /// sharer) still carries the old value, and a later
    /// `write_dataset(head)` would clobber the shared dir's `dd_clones`.
    /// C's `zfs destroy` of the clone then trips the unguarded
    /// `VERIFY0(zap_remove_int(P_dir->dd_clones, obj))` (dsl_destroy.c:
    /// 1096-1098) — a kernel PANIC (the D9 site). Called after
    /// [`Self::ensure_clone_bookkeeping_zaps`] + the `ds_num_children` bump,
    /// before `write_dataset` persists the (now-synced) origin.
    pub(super) fn sync_shared_dir_clones(&mut self, origin_dsobj: u64) {
        let (dir, dd_clones) = match self.datasets.get(&origin_dsobj) {
            Some(d) => (d.ds.ds_dir_obj, d.dd.dd_clones),
            None => return,
        };
        if dir == 0 {
            return;
        }
        for d in self.datasets.values_mut() {
            if d.dsobj != origin_dsobj && d.ds.ds_dir_obj == dir {
                d.dd.dd_clones = dd_clones;
            }
        }
    }

    /// Count the live clones of an origin snapshot (protocol-dispatched —
    /// the OX read-side of C `dsl_dataset_phys(ds)->ds_num_children > 1`,
    /// the "has clones" test):
    ///
    /// - **D5** (a C-parity origin — [`Self::clone_bookkeeping_is_d5`]: the
    ///   `$ORIGIN` pair, any imported snapshot carrying a
    ///   `ds_next_clones_obj` ZAP, or any C snapshot with
    ///   `ds_num_children != 0`): the
    ///   `ds_next_clones_obj` ZAP's entry count (C `zap_count`; the ZAP is
    ///   lazily allocated, so a non-zero id with count 0 means the last
    ///   clone's entry was already removed — and a zero id, a C snapshot
    ///   with no clones, reads 0);
    /// - **O13** (an OX snapshot's clone counter): the `dd_clones` count
    ///   field.
    ///
    /// Feeds the [`Self::destroy_one_snap`] gate and the
    /// [`Self::free_dataset_new`] rmorigin "last clone" predicate.
    pub(super) fn snap_clone_count(&mut self, snap_dsobj: u64, txg: Txg) -> OxideResult<u64> {
        let (is_d5, next_clones, dd_clones) = {
            let d = self
                .datasets
                .get(&snap_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            (
                self.clone_bookkeeping_is_d5(snap_dsobj),
                d.ds.ds_next_clones_obj,
                d.dd.dd_clones,
            )
        };
        if is_d5 {
            if next_clones == 0 {
                Ok(0)
            } else {
                self.with_zap(txg, next_clones, |zap, io| zap.count(io))
            }
        } else {
            Ok(dd_clones)
        }
    }

    /// Release one clone ref from the origin snapshot (C
    /// `dsl_destroy_head_sync_impl`'s clone bookkeeping, dsl_destroy.c:1050-1101).
    /// Two protocols share this spot (the [`Self::origin_datasets`] dispatch):
    ///
    /// - **D5** (a C-parity origin, [`Self::clone_bookkeeping_is_d5`]):
    ///   the origin snap's
    ///   `ds_num_children--` plus a `zap_remove` from BOTH the origin snap's
    ///   `ds_next_clones_obj` ZAP and the origin dir's `dd_clones` ZAP (C
    ///   tolerates `ENOENT` on the removal — the upgrade path).
    /// - **O13** (an OX snapshot's clone counter): the `dd_clones` count
    ///   decrement.
    ///
    /// The origin may already be gone (a deferred destroy freed it first);
    /// the write is guarded by the same lookup (`write_dataset` would
    /// otherwise error `DatasetNotFound` on the freed dsobj).
    pub(super) fn destroy_clone_bookkeeping(
        &mut self,
        origin_snap_dsobj: u64,
        clone_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if origin_snap_dsobj == 0 || !self.datasets.contains_key(&origin_snap_dsobj) {
            return Ok(());
        }
        if self.clone_bookkeeping_is_d5(origin_snap_dsobj) {
            let (next_clones_zap, clones_zap) = self
                .datasets
                .get(&origin_snap_dsobj)
                .map(|o| (o.ds.ds_next_clones_obj, o.dd.dd_clones))
                .unwrap_or((0, 0));
            if let Some(snap) = self.datasets.get_mut(&origin_snap_dsobj) {
                snap.ds.ds_num_children = snap.ds.ds_num_children.saturating_sub(1);
            }
            self.write_dataset(origin_snap_dsobj, txg)?;
            for zobj in [next_clones_zap, clones_zap] {
                if zobj == 0 {
                    continue;
                }
                match self.with_zap(txg, zobj, |zap, io| {
                    zap.remove(&zap_map_key(clone_dsobj), io)
                }) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(snap) = self.datasets.get_mut(&origin_snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_sub(1);
            self.write_dataset(origin_snap_dsobj, txg)?;
        }
        Ok(())
    }

    /// Reclaim a snapshot record + unchain it from its head (the free +
    /// unchain half of [`Self::destroy_one_snap`]; the gates — the defer-park
    /// and the EBUSY clone/hold checks — stay in `destroy_one_snap`). Also
    /// called by the [`Self::free_dataset_new`] rmorigin (C
    /// `dsl_destroy_head_sync_impl`'s `dsl_destroy_snapshot_sync_impl(prev,
    /// B_FALSE, tx)` after the dir destroy, dsl_destroy.c:1169-1175).
    pub(super) fn free_snap_and_unchain(
        &mut self,
        head_dsobj: u64,
        tag: &str,
        txg: Txg,
    ) -> OxideResult<()> {
        // Capture the snap's identity + the chain links before any `mut self`
        // I/O (NLL: don't hold the `datasets` borrow).
        let (snap_name, snap_dsobj, snap_next, snap_prev, snap_prev_txg) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{}@{}", head.name, tag);
            let (snap_next, snap_prev, snap_prev_txg) = self
                .datasets
                .get(&snap_dsobj)
                .map(|s| {
                    (
                        s.ds.ds_next_snap_obj,
                        s.ds.ds_prev_snap_obj,
                        s.ds.ds_prev_snap_txg,
                    )
                })
                .unwrap_or((0, 0, 0));
            (snap_name, snap_dsobj, snap_next, snap_prev, snap_prev_txg)
        };
        // The record reclaim (layout-dispatched, child before parent).
        if self.layout == DslLayout::New {
            self.free_snapshot_new(&snap_name, snap_dsobj, txg)?;
        } else {
            self.name_remove(&snap_name, txg)?;
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(snap_dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.datasets.remove(&snap_dsobj);
            // Durable-root contract (99.08 §6.2 / audit §6.2): if this record
            // is a MOS C-view (`free_object` → `sync_c_view_in_place`), the
            // in-place primary-only rewrite leaves the durable root's blkptr
            // checksum stale — mark the MOS dirty so `sync` re-packs and
            // repoints it, exactly as the `New` branch does via
            // `free_snapshot_new`.
            self.mos_dirty = true;
        }

        if self.layout == DslLayout::New {
            // -- NEW layout: the C `dsl_destroy_snapshot_sync_impl` unchain
            //    (dsl_destroy.c:369-398) — operate on the snapshot's own
            //    chain links (`prev` / `next`), not the head's (the C head's
            //    `ds_next_snap_obj` is 0).
            //
            // P = the snapshot's prev (the older snapshot). Invert the
            // create-time prev-swap (dsl_dataset.c:1796-1814): `P.next ==
            // snap` → `P.next = snap.next`; else if `P.nextcl != 0` → remove
            // `snap` from `P.nextcl` and add `snap.next`. Count-neutral.
            if snap_prev != 0 {
                let (p_next, p_nextcl) = self
                    .datasets
                    .get(&snap_prev)
                    .map(|p| (p.ds.ds_next_snap_obj, p.ds.ds_next_clones_obj))
                    .unwrap_or((0, 0));
                if p_next == snap_dsobj {
                    if let Some(p) = self.datasets.get_mut(&snap_prev) {
                        p.ds.ds_next_snap_obj = snap_next;
                    }
                    self.write_dataset(snap_prev, txg)?;
                } else if p_nextcl != 0 {
                    self.with_zap(txg, p_nextcl, |zap, io| {
                        match zap.remove(&zap_map_key(snap_dsobj), io) {
                            Ok(()) | Err(Error::NotFound) => Ok(()),
                            Err(e) => Err(e),
                        }
                    })?;
                    if snap_next != 0 {
                        self.with_zap(txg, p_nextcl, |zap, io| {
                            zap.add(&zap_map_key(snap_next), snap_next, io)
                        })?;
                    }
                }
            }
            // N = the snapshot's next (the newer dataset, usually the head):
            // `N.prev = snap.prev`, `N.prevtxg = snap.prevtxg` (C
            // dsl_destroy.c:412-421).
            if snap_next != 0 {
                if let Some(n) = self.datasets.get_mut(&snap_next) {
                    n.ds.ds_prev_snap_obj = snap_prev;
                    n.ds.ds_prev_snap_txg = snap_prev_txg;
                }
                self.write_dataset(snap_next, txg)?;
            }
            // The head's snap-name entry (C `dsl_dataset_snap_remove`,
            // dsl_destroy.c:530-535) + the charge-back (layout-gated to the
            // pool's dirty space; the head's `dd` is untouched).
            if let Some(head) = self.datasets.get_mut(&head_dsobj) {
                let _ = head.snapnames.remove(tag);
            }
            self.snapshot_unduse_space(head_dsobj, DSL_DATASET_SPACE);
        } else {
            // -- OLD layout: the OX newest-first unchain (via the head's
            //    `ds_next_snap_obj`) + the charge-back.
            {
                let head = self
                    .datasets
                    .get_mut(&head_dsobj)
                    .ok_or(Error::DatasetNotFound)?;
                head.ds.ds_num_children = head.ds.ds_num_children.saturating_sub(1);
                if head.ds.ds_next_snap_obj == snap_dsobj {
                    head.ds.ds_next_snap_obj = snap_next;
                }
                // G5 (C `dsl_destroy.c:465-467`): the C-convention two-way
                // chain also rewires the head's `ds_prev_snap_obj` (its
                // newest-snap link) — for a head's only snap this clears it
                // to the snap's own (older) link (0). Mutually exclusive with
                // the OX `ds_next_snap_obj` guard above (the C-shape head's
                // `ds_next_snap_obj` is 0).
                if head.ds.ds_prev_snap_obj == snap_dsobj {
                    head.ds.ds_prev_snap_obj = snap_prev;
                    head.ds.ds_prev_snap_txg = snap_prev_txg;
                }
                let _ = head.snapnames.remove(tag);
            }
            let survivors: Vec<u64> = self
                .dataset(head_dsobj)
                .map(|h| h.snapnames.values().copied().collect())
                .unwrap_or_default();
            for survivor in survivors {
                if let Some(snap) = self.datasets.get_mut(&survivor) {
                    if snap.ds.ds_next_snap_obj == snap_dsobj {
                        snap.ds.ds_next_snap_obj = snap_next;
                        self.write_dataset(survivor, txg)?;
                    }
                }
            }
            self.snapshot_unduse_space(head_dsobj, DSL_DATASET_SPACE);
            self.write_dataset(head_dsobj, txg)?;
        }
        Ok(())
    }

    /// Create a clone of a snapshot (C `zfs clone` → `zfs_do_clone` →
    /// `zfs_ioc_clone` → `dsl_dataset_create_sync_dd` over the origin):
    /// `origin` is a `head@tag` snapshot (C `ENOTSUP`: "cannot clone, it is
    /// not a snapshot"), `target` is the new writable dataset's name (C
    /// `EEXIST`: "already exists"), and the target's parent must exist (C
    /// `ENOENT`). The clone is a **record**, not data: the MVP lays down the
    /// clone's own object set (NEW layout) or block-0 record (OLD layout),
    /// stamp `dd_origin_obj` = the snapshot's dsobj (the `origin` property),
    /// links `ds_prev_snap_obj/txg` to the snapshot, and books the clone on
    /// the origin — protocol-dispatched ([`Self::origin_datasets`]): a
    /// C-parity origin gets the D5 `ds_num_children++` + both clone
    /// bookkeeping ZAP entries, an OX snapshot the `dd_clones` count (the
    /// [`Self::destroy_one_snap`] gate reads it, so a cloned snapshot is
    /// `EBUSY`). C does **not** charge the head
    /// on clone create (the live probe pinned `usedrefreserv == 0` — that
    /// breakdown slot is the `refreservation` property, not clone space).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::NotSupported`] — the origin is not a `head@tag` snapshot;
    /// - [`Error::AlreadyExists`] — the target exists;
    /// - [`Error::DatasetNotFound`] — the origin snapshot, or the target's
    ///   parent, does not exist;
    /// - the mapped ZIO error on a write failure.
    pub fn clone_dataset(
        &mut self,
        origin_snap_name: &str,
        target_name: &str,
        txg: Txg,
    ) -> OxideResult<()> {
        self.check_mutate_gate()?;
        // -- check phase (C `zfs_do_clone`'s checks) ----------------------
        let origin_full = self.resolve_name(origin_snap_name)?;
        let (origin_head, tag) = origin_full.rsplit_once('@').ok_or(Error::NotSupported)?;
        let target_full = self.resolve_name(target_name)?;
        if self.datasets.values().any(|d| d.name == target_full) {
            return Err(Error::AlreadyExists);
        }
        let (parent_name, segment) = target_full
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string();
        // Capture the origin snapshot + the target's parent before any
        // `&mut self` I/O (NLL: don't hold the `datasets` borrow).
        let (snap_dsobj, snap_name, parent_dsobj, parent_dir, parent_childmap) = {
            let head = self
                .datasets
                .values()
                .find(|d| d.name == origin_head)
                .ok_or(Error::DatasetNotFound)?;
            let snap_dsobj = head.snap_lookup(tag).ok_or(Error::DatasetNotFound)?;
            let snap_name = format!("{origin_head}@{tag}");
            let parent = self
                .datasets
                .values()
                .find(|d| d.name == parent_name)
                .ok_or(Error::DatasetNotFound)?;
            (
                snap_dsobj,
                snap_name,
                parent.dsobj,
                parent.ds.ds_dir_obj,
                parent.dd.dd_child_dir_zapobj,
            )
        };

        // -- sync phase (C `dsl_dataset_create_sync_dd` over the origin) ---
        if self.layout == DslLayout::New {
            self.clone_dataset_new(
                &target_full,
                &segment,
                &snap_name,
                snap_dsobj,
                parent_dir,
                parent_childmap,
                txg,
            )
        } else {
            self.clone_dataset_old(&target_full, &snap_name, snap_dsobj, parent_dsobj, txg)
        }
    }

    /// The NEW C-importable layout's clone record (C
    /// `dsl_dataset_create_sync_dd` with `origin` set): the full dir +
    /// dataset + ZAPs object set, the dir's `dd_origin_obj` = the snapshot's
    /// dsobj, the dataset's `ds_prev_snap_obj/txg` = the snapshot's, and the
    /// segment wired into the parent dir's child map (the commit point).
    pub(super) fn clone_dataset_new(
        &mut self,
        target_full: &str,
        segment: &str,
        snap_name: &str,
        snap_dsobj: u64,
        parent_dir: u64,
        parent_childmap: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if parent_dir == 0 || parent_childmap == 0 {
            return Err(Error::DatasetNotFound);
        }
        // The snapshot's creation txg (C `dsl_dataset.c:1217` — the origin's
        // `ds_creation_txg`, not the clone's create txg).
        let origin_creation_txg = self
            .dataset(snap_dsobj)
            .map(|s| s.ds.ds_creation_txg)
            .unwrap_or(0);
        // C-parity (dsl_dataset.c:1226): the clone copies the origin's `ds_bp`
        // (which itself copied the head's), so the clone's origin snapshot,
        // and the origin head all share ONE data-objset root — the destroy's
        // last-reference gate and the re-pack's sibling re-wire both rely on it.
        let origin_bp = self
            .dataset(snap_dsobj)
            .map(|s| s.ds.ds_bp)
            .unwrap_or(BlkPtrRaw::ZERO);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: the clone's `ds_fsid_guid` / `ds_guid`
        // are independent (O4 D3) — same derivation as a head's.
        let fsid = draw_fsid(&self.entropy, guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent), exactly as `create_dataset_new` does —
        // but the dir carries the origin (the 6th `dsl_dir_bonus` arg).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            let dl_bpobj = mos.next_object();

            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    self.creation_clock, // `dd_creation_time` — C dsl_dir.c:974
                    dsobj,
                    parent_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    snap_dsobj, // `dd_origin_obj` — the clone's origin
                    0,
                ),
                txg,
                &self.exec,
            )?;
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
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
                zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                txg,
                &self.arc,
                &self.exec,
            )?;
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset: a clone of the origin snapshot (`ds_prev_snap_obj`
            // = the snapshot's dsobj, `ds_prev_snap_txg` = its creation txg).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    snap_dsobj,
                    origin_creation_txg,
                    0,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                    origin_bp, // ds_bp — the origin's (C-parity, dsl_dataset.c:1226)
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire the segment into the parent dir's child map (the commit point;
        // C `zap_update` on the parent's `dd_child_dir_zapobj`).
        self.with_zap(txg, parent_childmap, |zap, io| {
            zap.update(segment.as_bytes(), dir, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // The in-memory record (C `dp_map`), mirroring the on-disk records.
        let mut clone = DslDataset::new(
            dsobj,
            target_full.to_string(),
            self.creation_clock,
            txg,
            guid,
        );
        clone.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: snap_dsobj,
            ds_prev_snap_txg: origin_creation_txg,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ds_bp: origin_bp, // C-parity: the clone shares the origin's data objset
            ..DslDatasetPhys::zeroed()
        });
        clone.dd = Box::new(DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: parent_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: snap_dsobj,
            ..DslDirPhys::zeroed()
        });
        clone.origin_name = snap_name.to_string();
        self.datasets.insert(dsobj, clone);
        // The origin snapshot gains a clone. Protocol-dispatched on
        // [`Self::clone_bookkeeping_is_d5`] (symmetric with
        // [`Self::destroy_clone_bookkeeping`]):
        //
        // - **D5** (a C-parity origin): the `ds_num_children++` plus the
        //   clone's dsobj into BOTH the origin snap's `ds_next_clones_obj`
        //   ZAP and the origin dir's `dd_clones` ZAP (C
        //   `dsl_dataset_create_sync_dd`, dsl_dataset.c:1244-1285 — the
        //   O13 count would land in the `dd_clones` ZAP-id field and
        //   corrupt it, and a C `zfs destroy` of the clone would then trip
        //   the `ASSERT(ds_num_children >= 2)` / `zap_count` invariants in
        //   `dsl_dataset_remove_from_next_clones` and the unguarded
        //   `VERIFY0(zap_remove_int(dd_clones))`, dsl_destroy.c:1096-1098);
        // - **O13** (an OX snapshot): the `dd_clones` count (the
        //   `destroy_one_snap` gate reads it, so a cloned snapshot is
        //   `EBUSY`).
        if self.clone_bookkeeping_is_d5(snap_dsobj) {
            // C lazily `zap_create`s each absent bookkeeping ZAP before
            // seeding (dsl_dataset.c:1257-1274) — an origin with zero
            // clones has both ids 0, and a C `zfs destroy` of this clone
            // would then trip the unguarded
            // `VERIFY0(zap_remove_int(dd_clones))` (dsl_destroy.c:
            // 1096-1098): a kernel PANIC. The record's new ZAP ids go
            // durable in the `write_dataset` below (after the seeding),
            // the final write.
            let (next_clones_zap, clones_zap) =
                self.ensure_clone_bookkeeping_zaps(snap_dsobj, txg)?;
            self.with_zap(txg, next_clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.with_zap(txg, clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
                snap.ds.ds_num_children = snap.ds.ds_num_children.saturating_add(1);
            }
            // G7: the origin's `dd.dd_clones` is now the clones-ZAP id, but
            // the origin's head (its dir sharer) still holds the old value —
            // sync every sharer so a later `write_dataset` of the head can't
            // clobber the shared dir's `dd_clones` (the D9 `VERIFY0` site).
            self.sync_shared_dir_clones(snap_dsobj);
        } else if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_add(1);
        }
        self.write_dataset(snap_dsobj, txg)?;

        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array) at the next sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// The OLD name-ZAP layout's clone record (C `dsl_dataset_create_sync`
    /// over `dp_names`): one MOS object, block 0 = the combined header with
    /// `dd_origin_obj` set, then the name-map entry (C durability order).
    pub(super) fn clone_dataset_old(
        &mut self,
        target_full: &str,
        snap_name: &str,
        snap_dsobj: u64,
        parent_dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.mos_next_object();
        let guid = self.next_guid();
        let mut clone = DslDataset::new(dsobj, target_full.to_string(), 0, txg, guid);
        clone.ds.ds_prev_snap_obj = snap_dsobj;
        clone.ds.ds_prev_snap_txg = self
            .dataset(snap_dsobj)
            .map(|s| s.ds.ds_creation_txg)
            .unwrap_or(0);
        clone.dd.dd_origin_obj = snap_dsobj;
        clone.origin_name = snap_name.to_string();
        // Durability: the record object, then the name-map entry.
        {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, clone.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(target_full, dsobj, txg)?;
        self.datasets.insert(dsobj, clone);
        // C charges the clone's creation overhead to the pool root; the MVP
        // lands it on the direct parent's `usedchild` (symmetric with the
        // `free_dataset` release).
        self.charge_creation(parent_dsobj, 0, txg)?;
        // The origin snapshot gains a clone (same gate as the NEW layout).
        if let Some(snap) = self.datasets.get_mut(&snap_dsobj) {
            snap.dd.dd_clones = snap.dd.dd_clones.saturating_add(1);
        }
        self.write_dataset(snap_dsobj, txg)?;
        Ok(())
    }

    /// Promote a clone (C `zfs promote` → `zfs_do_promote` →
    /// `dsl_dataset_promote_check`/`_sync`): the clone is a clone (C `EXDEV`:
    /// "cannot promote 'NAME': not a cloned filesystem"), a **swap** of roles
    /// — the clone becomes the head, the origin head becomes a clone of the
    /// (renamed) snapshot, and the snapshot moves from the origin head's
    /// `snapnames`/`ds_snapnames_zapobj` to the clone's (so `prop_type` /
    /// `dataset_by_name` / `--snaps` listing follow it). The snapshot's name
    /// changes from `origin_head@tag` to `clone@tag` (C: the snap name is
    /// derived from the containing dir — the promoted clone is now the
    /// containing head). `dd_clones` on the snapshot is unchanged (it still
    /// counts one live clone — now the old head).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::NotSupported`] — the target is a snapshot, or not a clone
    ///   (both `cannot promote 'NAME': ...` in C);
    /// - [`Error::DatasetNotFound`] — the clone's origin snapshot is gone;
    /// - [`Error::AlreadyExists`] — the clone head already has a snapshot
    ///   under the moved tag (C `dsl_dataset_promote_check` → EEXIST,
    ///   "conflicting snapshot ... from parent ...");
    /// - the mapped ZIO error on a write failure.
    pub fn promote_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.check_mutate_gate()?;
        let clone_full = self.resolve_name(name)?;
        if clone_full.contains('@') {
            // A snapshot can not be promoted (C
            // "cannot promote 'NAME': snapshots can not be promoted").
            let _ = busy_message("promote", &clone_full);
            return Err(Error::NotSupported);
        }
        let clone_dsobj = self
            .dataset_by_name(&clone_full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        // Capture the clone's origin + the origin head/snapshot before any
        // `&mut self` I/O (NLL).
        let (origin_snap_dsobj, origin_head_name) = {
            let clone = self
                .datasets
                .get(&clone_dsobj)
                .expect("the clone is in the map");
            let origin_snap_dsobj = clone.dd.dd_origin_obj;
            if origin_snap_dsobj == 0 {
                let _ = busy_message("promote", &clone_full);
                return Err(Error::NotSupported); // not a cloned filesystem
            }
            // The origin head is the snapshot's containing head: resolve it
            // from the snapshot's name (`origin_head@tag`).
            let origin_head_name = self
                .dataset(origin_snap_dsobj)
                .map(|s| s.name.rsplit_once('@').map(|(h, _)| h.to_string()))
                .flatten()
                .unwrap_or_default();
            (origin_snap_dsobj, origin_head_name)
        };
        let origin_head_dsobj = self
            .dataset_by_name(&origin_head_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        let (tag, snap_next) = {
            let head = self
                .datasets
                .get(&origin_head_dsobj)
                .expect("the origin head is in the map");
            let (tag, snap_next) = head
                .snapnames
                .iter()
                .find(|(_, o)| **o == origin_snap_dsobj)
                .map(|(t, _)| (t.clone(), 0))
                .unwrap_or_else(|| (String::new(), 0));
            (tag, snap_next)
        };
        if tag.is_empty() {
            return Err(Error::DatasetNotFound);
        }
        // C `dsl_dataset_promote_check` (the per-shared-snapshot loop): if
        // the clone head already owns a snapshot under the moved tag, the
        // promote is refused (EEXIST — C `zfs_promote` renders "conflicting
        // snapshot 'tag' from parent 'head@tag'" with the name in
        // `zc_string`); moving it over would silently overwrite the clone's
        // own snapshot record. The moved snapshot *is* the origin's, so
        // checking the clone's own `snapnames` for that tag is the exact
        // condition.
        if self
            .dataset(clone_dsobj)
            .is_some_and(|c| c.snap_lookup(&tag).is_some())
        {
            return Err(Error::AlreadyExists);
        }
        // (K5 D3.4, C model) The used-accounting is promotion-neutral: under
        // C's model (`dsl_dataset_apply_deltas` / `dsl_dir_diduse_transfer_space`)
        // each dir already holds its own space — the clone charged its own
        // `DD_USED_HEAD`, the head is untouched — so promoting merely swaps
        // roles and moves no space. The pre-refactor "flip" (clone's space
        // ← the head's, and vice versa) is gone with the divergent model.

        // -- the swap (C `dsl_dataset_promote_sync`) ----------------------
        // (1) Swap the origin bookkeeping: the clone takes the origin head's
        //     old origin (usually 0 → the new head is a "root"); the origin
        //     head becomes a clone of the (renamed) snapshot.
        let clone_old_origin = {
            let clone = self.datasets.get_mut(&clone_dsobj).expect("the clone");
            let old = clone.dd.dd_origin_obj;
            clone.dd.dd_origin_obj = 0;
            clone.origin_name.clear();
            old
        };
        let new_snap_name = format!("{clone_full}@{tag}");
        {
            let head = self.datasets.get_mut(&origin_head_dsobj).expect("the head");
            head.dd.dd_origin_obj = origin_snap_dsobj;
            head.origin_name = new_snap_name.clone();
        }
        let _ = clone_old_origin; // C: the clone inherits the head's old origin; MVP: 0

        // (2) Move the snapshot record from the origin head to the clone.
        {
            let head = self.datasets.get_mut(&origin_head_dsobj).expect("the head");
            let _ = head.snapnames.remove(&tag);
            head.ds.ds_num_children = head.ds.ds_num_children.saturating_sub(1);
            if self.layout != DslLayout::New && head.ds.ds_next_snap_obj == origin_snap_dsobj {
                // The OLD layout (OX newest-first): the head's `next` is its
                // newest snapshot — clear it when the snapshot moves.
                head.ds.ds_next_snap_obj = snap_next;
            }
        }
        {
            let clone = self.datasets.get_mut(&clone_dsobj).expect("the clone");
            clone.snapnames.insert(tag.clone(), origin_snap_dsobj);
            clone.ds.ds_num_children = clone.ds.ds_num_children.saturating_add(1);
            if self.layout != DslLayout::New {
                // The OLD layout (OX newest-first): the clone is the new
                // head — its `next` becomes the moved snapshot.
                clone.ds.ds_next_snap_obj = origin_snap_dsobj;
            } else {
                // The NEW C chain (C `dsl_dataset_promote_sync`): the clone
                // is the new head — its `ds_prev_snap_obj` is the snapshot
                // (already set at clone creation, C `dsl_dataset_clone`
                // `ds_prev_snap_obj = snap`; reaffirm it) and its
                // `ds_next_snap_obj` stays 0 (a C head is the chain tail).
                clone.ds.ds_prev_snap_obj = origin_snap_dsobj;
            }
        }
        if self.layout == DslLayout::New {
            // The NEW C chain: the snapshot's `ds_next_snap_obj` points at
            // its head — repoint it from the origin head to the promoted
            // clone. The origin head keeps `prev = snap`: the same value
            // now reads as its clone-origin link (a C clone's
            // `ds_prev_snap_obj` IS the origin snapshot — the
            // `ds_prev_snap_txg` birth gate and the [`Self::objset_owner`]
            // walk both rely on it). Leaving the snapshot's `next` on the
            // origin head makes `objset_owner` loop (snap → head → origin →
            // snap) and the snapshot destroy's unchain writes the
            // already-freed origin head (`DatasetNotFound`).
            let snap = self
                .datasets
                .get_mut(&origin_snap_dsobj)
                .expect("the snapshot");
            snap.ds.ds_next_snap_obj = clone_dsobj;
        }
        // (3) Rename the snapshot + repoint its containing dir (the clone),
        //     and swap the clone bookkeeping onto the old head.
        let (clone_dir, clone_dd) = self
            .dataset(clone_dsobj)
            .map(|c| (c.ds.ds_dir_obj, (*c.dd).clone()))
            .unwrap_or((0, DslDirPhys::zeroed()));
        if self.layout == DslLayout::New {
            // The clone bookkeeping swap (count-neutral — one clone out, the
            // old head in; the promote contract: the origin's clone count
            // stays one, "now the old head"). The [`Self::snap_clone_count`]
            // gate reads the origin snap's `ds_next_clones_obj` ZAP, so its
            // membership must follow the role swap: keeping the promoted
            // clone's entry would pin the renamed snapshot as "has clones"
            // forever (its new ref-holder, the old head, releases a key the
            // gate would not find there). The `dd_clones` ZAP is kept in
            // sync, as the create side does.
            let (next_clones, clones_zap) = self
                .dataset(origin_snap_dsobj)
                .map(|s| (s.ds.ds_next_clones_obj, s.dd.dd_clones))
                .unwrap_or((0, 0));
            for zobj in [next_clones, clones_zap] {
                if zobj == 0 {
                    continue;
                }
                self.with_zap(txg, zobj, |zap, io| {
                    match zap.remove(&zap_map_key(clone_dsobj), io) {
                        Ok(()) => Ok(()),
                        // ENOENT-tolerant, as [`Self::destroy_clone_bookkeeping`].
                        Err(Error::NotFound) => Ok(()),
                        Err(e) => Err(e),
                    }
                })?;
                self.with_zap(txg, zobj, |zap, io| {
                    zap.update(&zap_map_key(origin_head_dsobj), origin_head_dsobj, io)
                })?;
            }
            // The dir move (G7, shared-dir clobbering): the snapshot's `dd`
            // must become the clone's dir phys — every sharer of a dir holds
            // a byte-identical `dd` ([`Self::write_dataset`] writes it to
            // the shared `ds_dir_obj` from whichever record persists last),
            // and the reopen derives the head from the dir's
            // `dd_head_dataset_obj`. Carrying the old head's dir phys into
            // the clone's dir would clobber that dir's head pointer (the
            // clone would be unresolvable on reopen); leaving the snapshot
            // in the old head's dir would let its stale `dd` clobber the
            // head's new `dd_origin_obj` (the origin would resolve to `-`).
            let snap = self
                .datasets
                .get_mut(&origin_snap_dsobj)
                .expect("the snapshot");
            snap.name = new_snap_name.clone();
            snap.ds.ds_dir_obj = clone_dir;
            snap.dd = Box::new(clone_dd);
        } else {
            let snap = self
                .datasets
                .get_mut(&origin_snap_dsobj)
                .expect("the snapshot");
            snap.name = new_snap_name.clone();
        }

        // (4) Move the snap-name entry (C `dsl_dataset_promote_sync`:
        //     `dsl_dataset_snap_remove` from the origin head's
        //     `ds_snapnames_zapobj` + `zap_add` into the clone's — both
        //     created empty at dataset creation; layout-dispatched).
        if self.layout == DslLayout::New {
            let (head_snapmap, clone_snapmap) = {
                let head = self.datasets.get(&origin_head_dsobj).expect("the head");
                let clone = self.datasets.get(&clone_dsobj).expect("the clone");
                (head.ds.ds_snapnames_zapobj, clone.ds.ds_snapnames_zapobj)
            };
            if head_snapmap != 0 {
                self.with_zap(txg, head_snapmap, |zap, io| {
                    match zap.remove(tag.as_bytes(), io) {
                        Ok(()) => Ok(()),
                        // C: a missing entry is tolerated (the count adjust is
                        // the observable half of `dsl_dataset_snap_remove`).
                        Err(Error::NotFound) => Ok(()),
                        Err(e) => Err(e),
                    }
                })?;
            }
            if clone_snapmap != 0 {
                self.with_zap(txg, clone_snapmap, |zap, io| {
                    zap.update(tag.as_bytes(), origin_snap_dsobj, io)
                })?;
            }
        } else {
            let old_snap_name = format!("{origin_head_name}@{tag}");
            self.name_remove(&old_snap_name, txg)?;
            self.name_add(&new_snap_name, origin_snap_dsobj, txg)?;
        }

        // (5) Persist all three records + the graph change.
        self.write_dataset(clone_dsobj, txg)?;
        self.write_dataset(origin_head_dsobj, txg)?;
        self.write_dataset(origin_snap_dsobj, txg)?;
        self.mos_dirty = true;
        Ok(())
    }
}
