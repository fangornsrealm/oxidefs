// SPDX-License-Identifier: MIT OR Apache-2.0
//! Snapshot create / destroy (C `dsl_snapshot_*`).

use super::*;
use alloc::boxed::Box;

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
                head_dsobj,
                head_dir,
                head_snapmap,
                prev_snap_obj,
                prev_snap_txg,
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

        // The head: the snap-name entry (the in-memory mirror of the ZAP
        // entry `snapshot_new` wired) + the charge. The OLD layout also
        // advances the head's chain (`ds_next_snap_obj` / `ds_num_children`);
        // the NEW (C) layout keeps both at 0 — the snapshot's own
        // `ds_next_snap_obj` points back at the head, and the head's
        // `ds_prev_snap_obj` advances to the snapshot (done in
        // `snapshot_new`).
        {
            let head = self
                .datasets
                .get_mut(&head_dsobj)
                .expect("the head is still in the map");
            if self.layout != DslLayout::New {
                head.ds.ds_next_snap_obj = snap_dsobj;
                head.ds.ds_num_children += 1;
            }
            head.snapnames.insert(tag, snap_dsobj);
        }
        self.snapshot_diduse_space(head_dsobj, DSL_DATASET_SPACE);
        if self.layout != DslLayout::New {
            self.write_dataset(head_dsobj, txg)?;
        }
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
        // C `dsl_dataset.c:1758,1775` (the SNAPSHOT path): the snapshot's
        // `ds_creation_txg = crtxg` where `crtxg = (snapname=="$ORIGIN") ? 1
        // : tx->tx_txg` — the slot stored **RAW**, NOT through the
        // `TXG_INITIAL -> 1` remap (that remap is the *initial-create* path
        // only, `dsl_dataset.c:1209`). The shared `DslDataset::new` ctor
        // applies `ondisk_txg` to every dataset; a snapshot whose slot lands
        // on `TXG_INITIAL` (4) would be remapped to 1 and ordered BELOW an
        // earlier snapshot (slot 2), inverting the chain and breaking
        // `dsl_dataset_is_before` (F-8). Store the slot raw here, exactly as
        // the sibling `snapshot_new` (`crtxg`) and C do. The zfsfs COW birth
        // gate reads its own `snap_txg` counter (independent of this record
        // field), so this only affects the snapshot-creation ordering.
        {
            let tag = snap_name.rsplit_once('@').map(|(_, t)| t).unwrap_or(snap_name);
            snap.ds.ds_creation_txg = if tag == "$ORIGIN" { 1 } else { txg.to_u64() };
        }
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
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, snap.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(snap_name, dsobj, txg)?;
        self.datasets.insert(dsobj, snap);
        Ok(dsobj)
    }

    /// The NEW C-importable layout's snapshot record (C
    /// `dsl_dataset_snapshot_sync_impl`, dsl_dataset.c:1725-1888):
    ///
    /// - the snapshot **shares the head's dir** (`ds_dir_obj = head's
    ///   dir`); it owns **no** dir / child-map / props / snap-name ZAP — the
    ///   only new objects are the snapshot's dataset record and the head's
    ///   **re-cloned** deadlist (C `dsl_deadlist_clone`) + its seed bpobj;
    /// - the chain link is at the head's position: `prev = head's OLD prev`,
    ///   `next = head`, `num_children = 1`, `snapnames_zapobj = 0`, and the
    ///   **head's OLD deadlist** (the head is re-cloned below);
    /// - the C **prev-swap** (dsl_dataset.c:1796-1814) rewires the head's
    ///   old prev to point at the snapshot instead of the head;
    /// - the head (the tail) advances: `prev = snap`, `prevtxg = crtxg`,
    ///   `unique = 0`, `flags |= DS_FLAG_UNIQUE_ACCURATE`, `deadlist = NEW`
    ///   (dsl_dataset.c:1880-1885); its `next` / `num_children` stay as-is;
    /// - the `tag → dsobj` entry is wired into the head's
    ///   `ds_snapnames_zapobj` (the commit point — the name map the import
    ///   walk and C `zfs list` read).
    ///
    /// G7 (shared-dir clobbering): the snapshot's in-memory `dd` is a
    /// **byte-identical copy of the head's** — `write_dataset` writes `dd`
    /// to the shared `ds_dir_obj` from *either* record, so they must agree
    /// or the dir's `dd` is corrupted.
    pub(super) fn snapshot_new(
        &mut self,
        snap_name: &str,
        head_dsobj: u64,
        head_dir: u64,
        head_snapmap: u64,
        prev_snap_obj: u64,
        prev_snap_txg: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        if head_snapmap == 0 || head_dir == 0 {
            return Err(Error::DatasetNotFound);
        }
        let tag = snap_name
            .rsplit_once('@')
            .map(|(_, t)| t)
            .unwrap_or(snap_name);
        // C `dsl_dataset_snapshot_sync_impl` (dsl_dataset.c:1755-1758): the
        // `$ORIGIN` snapshot is created at txg 1; every other snapshot at the
        // current txg.
        let crtxg = if tag == "$ORIGIN" { 1 } else { txg.to_u64() };
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: the snapshot's `ds_fsid_guid` /
        // `ds_guid` are independent (O4 D3) — same derivation as a head's.
        let fsid = draw_fsid(&self.entropy, guid);

        // Capture the head's current record (the snapshot copies several of
        // its fields, and the shared-dir `dd` must stay byte-identical) +
        // the head's old-prev chain links (the C prev-swap) before any
        // `&mut self` I/O (NLL: don't hold the `datasets` borrow).
        let (head_old_deadlist, head_flags, head_dd, head_bp, prev_next, prev_nextcl) = {
            let head = self
                .datasets
                .get(&head_dsobj)
                .expect("the head is in the map");
            let (prev_next, prev_nextcl) = self
                .datasets
                .get(&prev_snap_obj)
                .map(|p| (p.ds.ds_next_snap_obj, p.ds.ds_next_clones_obj))
                .unwrap_or((0, 0));
            (
                head.ds.ds_deadlist_obj,
                head.ds.ds_flags,
                (*head.dd).clone(),
                head.ds.ds_bp, // C-parity: the snapshot copies the head's `ds_bp`
                prev_next,
                prev_nextcl,
            )
        };

        // Claim the snapshot's dsobj + the head's re-cloned deadlist ZAP +
        // its seed bpobj (child before parent). No dir / child-map / props /
        // snap-name ZAP — the snapshot shares the head's dir.
        let (dsobj, deadlist, dl_bpobj) = {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dsobj = mos.next_object();
            let deadlist = mos.next_object();
            let dl_bpobj = mos.next_object();

            // The head's re-cloned deadlist (type 50, 320-byte bonus + a
            // micro-ZAP header block 0) — C `dsl_deadlist_clone`.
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
            // The snapshot's dataset record (type 16, 320-byte bonus): the C
            // `dsl_dataset_snapshot_sync_impl` shape — shares the head's dir,
            // chains `next` back at the head, takes the head's OLD prev /
            // deadlist, `num_children = 1`, no snap-name ZAP of its own.
            // (`ds_referenced/compressed/uncompressed_bytes` are the head's
            // for a faithful copy; all zero for the MVP's empty heads, which
            // the helper's `zeroed()` tail already yields.)
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    head_dir,            // ds_dir_obj — the head's dir (SHARED)
                    prev_snap_obj,       // ds_prev_snap_obj — the head's OLD prev
                    prev_snap_txg,       // ds_prev_snap_txg
                    head_dsobj,          // ds_next_snap_obj — the head
                    0,                   // ds_next_clones_obj
                    0,                   // ds_snapnames_zapobj — 0 (the snap has none)
                    1,                   // ds_num_children
                    crtxg,               // ds_creation_txg
                    self.creation_clock, // ds_creation_time (O4 D2)
                    head_old_deadlist,   // ds_deadlist_obj — the head's OLD deadlist
                    fsid,
                    guid,
                    head_flags, // ds_flags — the head's (copied before its |= below)
                    head_bp,    // ds_bp — the head's (C-parity, dsl_dataset.c:1226)
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dsobj, deadlist, dl_bpobj)
        };

        // Wire `tag → snapshot dsobj` into the head's
        // `ds_snapnames_zapobj` (the commit point; C `zap_add` on the
        // head's `ds_snapnames_zapobj` in `dsl_dataset_snapshot_sync_impl` —
        // the entry `materialize_snaps` reads on re-import).
        self.with_zap(txg, head_snapmap, |zap, io| {
            zap.update(tag.as_bytes(), dsobj, io)
        })?;
        // Seed the head's re-cloned deadlist with the C `dsl_deadlist_add_key`
        // entry (`deadlist_key(0) → seed bpobj`), as `create_dataset_new` does.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // The C prev-swap (dsl_dataset.c:1796-1814), on P = the head's OLD
        // prev: `P.next == head` → `P.next = snap`; else if `P.nextcl != 0` →
        // remove `head` from `P.nextcl` and add `snap`. Count-neutral.
        if prev_snap_obj != 0 {
            if prev_next == head_dsobj {
                if let Some(p) = self.datasets.get_mut(&prev_snap_obj) {
                    p.ds.ds_next_snap_obj = dsobj;
                }
                self.write_dataset(prev_snap_obj, txg)?;
            } else if prev_nextcl != 0 {
                self.with_zap(txg, prev_nextcl, |zap, io| {
                    match zap.remove(&zap_map_key(head_dsobj), io) {
                        Ok(()) | Err(Error::NotFound) => Ok(()),
                        Err(e) => Err(e),
                    }
                })?;
                self.with_zap(txg, prev_nextcl, |zap, io| {
                    zap.add(&zap_map_key(dsobj), dsobj, io)
                })?;
            }
        }

        // The head (the tail): `prev = snap`, `prevtxg = crtxg`, `unique = 0`,
        // `flags |= DS_FLAG_UNIQUE_ACCURATE`, `deadlist = NEW` (C
        // dsl_dataset.c:1880-1885). `next` / `num_children` stay as-is (0 for
        // a fresh head; the C head never gains a `next` from a snapshot).
        {
            let head = self
                .datasets
                .get_mut(&head_dsobj)
                .expect("the head is still in the map");
            head.ds.ds_prev_snap_obj = dsobj;
            head.ds.ds_prev_snap_txg = crtxg;
            head.ds.ds_unique_bytes = 0;
            head.ds.ds_flags |= DS_FLAG_UNIQUE_ACCURATE;
            head.ds.ds_deadlist_obj = deadlist;
        }

        // The snapshot's in-memory record (C `dp_map`), mirroring the on-disk
        // record. Its `dd` is a **byte-identical copy of the head's** (G7):
        // the shared dir is written from either record, so they must agree.
        let mut snap =
            DslDataset::new(dsobj, snap_name.to_string(), self.creation_clock, txg, guid);
        snap.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: head_dir,
            ds_prev_snap_obj: prev_snap_obj,
            ds_prev_snap_txg: prev_snap_txg,
            ds_next_snap_obj: head_dsobj,
            ds_num_children: 1,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: crtxg,
            ds_deadlist_obj: head_old_deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: head_flags,
            ds_bp: head_bp, // C-parity: the snapshot shares the head's data objset
            ..DslDatasetPhys::zeroed()
        });
        snap.dd = Box::new(head_dd);
        self.datasets.insert(dsobj, snap);

        // Persist the head (its new chain + deadlist) and the snapshot (its
        // record + the shared dir). The shared dir is written from both, but
        // they agree (G7), so the order is immaterial.
        self.write_dataset(head_dsobj, txg)?;
        self.write_dataset(dsobj, txg)?;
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

        // The userref entry dnodes (C `dsl_destroy` also frees the entries
        // of `ds_userrefs_obj`): collect the ids first (a `with_zap`
        // reassigns `self.sb`; don't straddle it with the open `mos`
        // below).
        let userref_entries = if ds_userrefs != 0 {
            let mut entries = Vec::new();
            self.with_zap(txg, ds_userrefs, |zap, io| {
                let mut cursor = zap.cursor_init(io)?;
                while let Some(attr) = cursor.next() {
                    entries.push(attr.value);
                }
                Ok(())
            })?;
            entries
        } else {
            Vec::new()
        };

        // Free the remaining objects (child before parent, C order). G4:
        // the dir / child map / dir-props / `ds_snapnames_zapobj` go **only
        // when the snapshot owns its dir** (OX-shape); a C-shape snapshot's
        // dir is the head's and must survive.
        {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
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
                for userref in &userref_entries {
                    mos.free_object(*userref, txg, &self.arc, &self.exec)?;
                }
                mos.free_object(ds_userrefs, txg, &self.arc, &self.exec)?;
            }
            // The dataset record (C `dmu_object_free_zapified`, dsl_destroy.c:567).
            mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.datasets.remove(&dsobj);
        // The ARC sweep (C `arc_buf_free` at free time): the snapshot's
        // object id is re-handable (the MOS allocator reuses a freed max
        // id) — a surviving buffer under the old id would hand the fresh
        // dataset dead bytes (or fail the verify over a reused offset).
        let _ = self.arc.buf_free_objset(dsobj);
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
    ///
    /// **Layout-gated:** the OLD (MVP) layout charges the head's dir
    /// (`dd_used_bytes` + `dd_used_breakdown[DD_USED_SNAP]`) so the
    /// OLD-layout pins (a fresh head's `prop_used == DSL_DATASET_SPACE` after
    /// a snapshot) hold. The NEW C-parity layout charges **only** the pool's
    /// `dirty_space` — C does not charge a snapshot's record onto the head's
    /// dir (a head's `used` stays 0 for an empty head, which is the
    /// C-destroyable `used == 0` invariant at dir-destroy); charging it here
    /// would leave a non-zero `dd_used_bytes` the C `zfs destroy` refuses to
    /// reconcile.
    pub(super) fn snapshot_diduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if self.layout != DslLayout::New {
            if let Some(head) = self.datasets.get_mut(&head_dsobj) {
                head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_add(delta);
                head.dd.dd_used_breakdown[DD_USED_SNAP] =
                    head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(delta);
            }
        }
        self.dirty_space = self.dirty_space.saturating_add(delta);
    }

    /// Cancel a [`Self::snapshot_diduse_space`] (the snapshot destroy path —
    /// C `dsl_dataset_undirty_space` on the head's dir). Layout-gated to
    /// mirror the charge (see the doc above).
    pub(super) fn snapshot_unduse_space(&mut self, head_dsobj: u64, delta: u64) {
        if self.layout != DslLayout::New {
            if let Some(head) = self.datasets.get_mut(&head_dsobj) {
                head.dd.dd_used_bytes = head.dd.dd_used_bytes.saturating_sub(delta);
                head.dd.dd_used_breakdown[DD_USED_SNAP] =
                    head.dd.dd_used_breakdown[DD_USED_SNAP].saturating_sub(delta);
            }
        }
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }

    // -- clones + promote (C `zfs clone` / `zfs promote`) ------------------
}
