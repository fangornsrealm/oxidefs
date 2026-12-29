// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dataset destruction and object freeing (C `dsl_dataset_destroy`).

use super::*;

impl DslPool {
    /// Destroy a dataset (C `dsl_dataset_destroy`, dsl_dataset.c:647): the
    /// pool root is refused (C `zfs destroy` → `EPERM`), a held dataset is
    /// refused (C `dsl_destroy_head_check` → `EBUSY`), a non-empty dataset
    /// is refused without `recursive` (C `zfs_dataset_destroy`'s
    /// "has children" check → `EBUSY`), a head with snapshots is refused
    /// without `recursive` (C `zfs destroy head` → `EBUSY`, the
    /// `busy_message` wording); otherwise the snapshots and the children
    /// are freed deepest-first and the dataset itself is reclaimed (the
    /// name-map entry first, then the MOS object — the C `dsl_destroy_sync`
    /// order).
    ///
    /// A `head@tag` name routes to the snapshot destroy (C `zfs destroy
    /// head@tag` → `dsl_dataset_destroy`'s snapshot path) — the head's
    /// unchain + charge-back ride on it.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotPermitted`] — the pool root;
    /// - [`Error::NotSupported`] — a `head@tag` name on a snapshot head;
    /// - [`Error::TemporarilyUnavailable`] — held, or children / snapshots
    ///   without `recursive` (all EBUSY in C);
    /// - the mapped ZIO error on a failure.
    pub fn destroy_dataset(
        &mut self,
        name: &str,
        txg: Txg,
        recursive: bool,
        defer: bool,
    ) -> OxideResult<()> {
        self.check_mutate_gate()?;
        let full_name = self.resolve_name(name)?;
        // `zfs destroy head@tag` — the snapshot path (C routes `@`-names to
        // the snapshot destroy; the head's chain + charge-back ride on it).
        // C's `-d` is snapshot-only (`type = ZFS_TYPE_SNAPSHOT`), so only
        // this branch honors `defer`.
        if let Some((head, tag)) = full_name.rsplit_once('@') {
            return self.destroy_snaps(head, vec![tag.to_string()], txg, defer);
        }
        let dsobj = self
            .dataset_by_name(&full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        if dsobj == self.root_dsobj {
            return Err(Error::NotPermitted);
        }
        user_hold_check(self, dsobj)?;

        // The head's snapshots (C `zfs destroy head` → `EBUSY` without `-r`;
        // with `-r`, destroyed before the head).
        let snap_tags: Vec<String> = self
            .datasets
            .values()
            .find(|d| d.name == full_name)
            .map(|h| h.snapnames.keys().cloned().collect())
            .unwrap_or_default();
        if !snap_tags.is_empty() && !recursive {
            let _ = busy_message("destroy", &full_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }

        let prefix = format!("{full_name}/");
        let children: Vec<String> = self
            .datasets
            .values()
            .filter(|d| d.name.starts_with(&prefix))
            .map(|d| d.name.clone())
            .collect();
        if !children.is_empty() && !recursive {
            let _ = busy_message("destroy", &full_name); // the OpenZFS EBUSY wording
            return Err(Error::TemporarilyUnavailable);
        }
        if recursive {
            // Deepest first: in lexicographic order a dataset's
            // descendants always sort after it, so reverse = deepest first.
            // The `children` filter above also matched SNAPSHOT names
            // (`head/b@tag` starts with `head/`) — snapshots are not child-map
            // entries, so they must go through the snapshot path (C
            // `zfs destroy -r`: each head's snapshots are destroyed with
            // that head), not `destroy_full` (whose commit point removes the
            // name from the parent child map — a snapshot name is not there,
            // so the `zap_remove` reads ENOENT and the destroy fails).
            let mut heads: Vec<String> = children
                .into_iter()
                .filter(|name| !name.contains('@'))
                .collect();
            heads.sort_unstable();
            heads.reverse();
            // The head's own snapshots first (destroyed before the head
            // itself), then each child head's (deepest first).
            for tag in snap_tags {
                self.destroy_one_snap(dsobj, &tag, txg, defer)?;
            }
            for head in &heads {
                let (child_dsobj, child_snap_tags) = self
                    .datasets
                    .values()
                    .find(|d| d.name == *head)
                    .map(|h| {
                        let tags: Vec<String> = h.snapnames.keys().cloned().collect();
                        (h.dsobj, tags)
                    })
                    .ok_or(Error::DatasetNotFound)?;
                for tag in child_snap_tags {
                    self.destroy_one_snap(child_dsobj, &tag, txg, defer)?;
                }
                self.destroy_full(head, txg)?;
            }
        }
        self.free_dataset(&full_name, dsobj, txg)
    }

    /// Destroy by full name, re-checking existence (the recursive path's
    /// entry point — the gates were already passed by the caller).
    pub(super) fn destroy_full(&mut self, full_name: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self
            .dataset_by_name(full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?;
        self.free_dataset(full_name, dsobj, txg)
    }

    // -- D5/O13 clone-bookkeeping protocol dispatch -------------------------

    /// Reclaim one dataset (C `dsl_destroy_sync`'s durable order). The
    /// destroyed dataset's holds are released to its parent **first** (C
    /// reserves early — `dsl_destroy.c:1037`), then the record is reclaimed
    /// (layout-dispatched, child before parent): on the NEW C-importable
    /// layout via [`Self::free_dataset_new`] (which carries the clone
    /// bookkeeping + rmorigin), on the OLD name-ZAP layout the name-map
    /// entry + the volume / dataset objects are freed, then the clone
    /// bookkeeping.
    ///
    /// A destroyed **clone** releases one clone ref from its origin
    /// snapshot ([`Self::destroy_clone_bookkeeping`], protocol-dispatched):
    /// the pool's origin snap (D5, O10) gets the C-parity `ds_num_children--`
    /// and `zap_remove` bookkeeping; a non-origin snap (O13) gets the
    /// `dd_clones` counter decrement. Either way a formerly-cloned snapshot
    /// becomes destroyable again (the [`Self::destroy_one_snap`] gate).
    pub(super) fn free_dataset(
        &mut self,
        full_name: &str,
        dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        // The destroyed dataset's holds + parent, captured before the record
        // goes (NLL: the free below removes it from `self.datasets`, and
        // `dataset_chain` is empty afterwards). The parent's dsobj falls
        // back to the name prefix for OLD-layout clones (which leave
        // `dd_parent_obj` 0).
        let (
            origin_snap_dsobj,
            origin_head_dsobj,
            parent_dsobj,
            extra,
            referenced,
            refr_excess,
            rsrv_excess,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let origin_snap_dsobj = d.dd.dd_origin_obj;
            let parent_dsobj = self.parent_dataset_of(d).map(|p| p.dsobj).or_else(|| {
                d.name.rsplit_once('/').and_then(|(prefix, _)| {
                    self.datasets
                        .values()
                        .find(|x| x.name == prefix)
                        .map(|x| x.dsobj)
                })
            });
            // The volume's `volsize` (charged to the parent at create), else 0.
            let extra = if d.vol_obj != 0 {
                d.props
                    .get("volsize")
                    .ok()
                    .and_then(|v| match v {
                        DslPropValue::Int(i) => Some(i),
                        _ => None,
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let referenced = d.ds.ds_referenced_bytes;
            let reservation = d
                .props
                .get("reservation")
                .ok()
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            let refreservation = d
                .props
                .get("refreservation")
                .ok()
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            let used = d.dd.dd_used_bytes;
            // C destroy release: `refreservation` excess over the unique space
            // (MVP proxy: `referenced`), and the `reservation` excess over the
            // used space — both were rolled into the parent at set time.
            let refr_excess = (i128::from(refreservation) - i128::from(referenced)).max(0) as u64;
            let rsrv_excess = (i128::from(reservation) - i128::from(used)).max(0) as u64;
            // The clone's origin head (K5 D3.3) — captured before the record
            // goes, so the clone-space release below can charge it.
            let origin_head_dsobj = self.origin_head_of(dsobj).unwrap_or(0);
            (
                origin_snap_dsobj,
                origin_head_dsobj,
                parent_dsobj,
                extra,
                referenced,
                refr_excess,
                rsrv_excess,
            )
        };
        // Release the destroyed dataset's holds to its parent (C
        // `dsl_destroy.c`'s reservation release — C does this EARLY, before
        // the data/deadlist frees, dsl_destroy.c:1037): the creation overhead
        // + `volsize` + the `refreservation` excess under `DD_USED_CHILD`, the
        // `reservation` excess under `DD_USED_CHILD_RSRV`. Charged to the
        // parent directly (never routed through the child, whose own
        // reservation floor would zero the release).
        if let Some(parent) = parent_dsobj {
            self.release_destruction(parent, extra, refr_excess, rsrv_excess, txg)?;
        }
        // The record reclaim (layout-dispatched, child before parent).
        if self.layout == DslLayout::New {
            // The NEW layout's clone bookkeeping (G3) + rmorigin (G2) live
            // inside `free_dataset_new` (C interleaves the bookkeeping
            // between the data free and the snapnames free —
            // dsl_destroy.c:1087-1099).
            //
            // Space-side close of the in-pool data plane (K5 FUSE leg): a
            // dataset the FUSE `oxidefsd` mount wrote (its superblock adopted
            // into the pool by `ZplMount::commit`) left its znodes + data
            // blocks allocated in `c_space` — free them AFTER the record
            // reclaim: the reclaim's re-pack frees the dataset's structural
            // blocks (the dnode-array blocks the object records live in), so
            // the record-zeroing must run against the post-repack array
            // blocks, and the reclaim removed the record from the pool's
            // `sb.objsets` (an `Objset::open` over it would panic) while the
            // in-memory object registry is preserved. A C-created dataset the
            // data plane never touched carries no registry, so this is a
            // no-op there.
            self.free_dataset_new(full_name, dsobj, txg)?;
            self.free_dataset_objset_objects(dsobj, txg)?;
        } else {
            let vol_obj = self.datasets.get(&dsobj).map(|d| d.vol_obj).unwrap_or(0);
            self.name_remove(full_name, txg)?;
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            if vol_obj != 0 {
                mos.free_object(vol_obj, txg, &self.arc, &self.exec)?;
            }
            mos.free_object(dsobj, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.datasets.remove(&dsobj);
            // Durable-root contract (99.08 §6.2 / audit §6.2): if the freed
            // records are MOS C-views (`free_object` → `sync_c_view_in_place`),
            // the in-place primary-only rewrite leaves the durable root's
            // blkptr checksum stale — mark the MOS dirty so `sync` re-packs and
            // repoints it, exactly as the `New` branch does via
            // `free_dataset_new`.
            self.mos_dirty = true;
            // The OLD layout's clone bookkeeping (G3): release this clone's
            // ref from the origin snap (protocol-dispatched — the O13
            // `dd_clones` decrement, since the OLD layout has no D5 origin).
            self.destroy_clone_bookkeeping(origin_snap_dsobj, dsobj, txg)?;
        }
        // A destroyed **clone** releases the space it used against its own
        // dir (K5 D3.3 — the inverse of [`Self::diduse_block`]'s charge):
        // its `referenced` (its unique space) already left its own
        // `dd_used_bytes` at block-kill time, so only the pool's dirty
        // space is released here. The origin itself is untouched (C model —
        // a clone's writes never charged the head's `usedrefreserv`).
        if origin_head_dsobj != 0 && referenced > 0 {
            self.dirty_space = self.dirty_space.saturating_sub(referenced);
        }
        Ok(())
    }

    /// C `bpobj_decr_empty` (bpobj.c:60-75): decrement the `EMPTY_BPOBJ`
    /// feature refcount in the `features_for_write` ZAP (keyed by the
    /// `com.delphix:empty_bpobj` GUID), then — on reaching 0 — `zap_remove`
    /// the pool dir's `empty_bpobj` key **and** free the shared bpobj object
    /// (C order: the key first, then the object), dropping the pool's cached
    /// id (`dp_empty_bpobj = 0`).
    ///
    /// This is the B1 (99.08) fix: the M1 corruption was the unconditional
    /// `free_object` of a pool-**shared** bpobj on the first dataset's
    /// destroy — the second destroy then freed an already-freed object
    /// (`Objset::free_object` → `NotFound` → "dataset does not exist"). C
    /// never frees the shared object until the last refcount drops; a
    /// double-free of it is even a C panic (`bpobj_free`'s
    /// `ASSERT(obj != dp_empty_bpobj)`).
    ///
    /// The refcount semantics are C `feature_do_action` / `feature_sync`
    /// (zfeature.c): `VERIFY refcount != 0`, decrement, and `zap_update` the
    /// **new** count — the entry **stays** in the ZAP (even at 0; the next
    /// `bpobj_alloc_empty` re-activates the feature on a fresh object).
    ///
    /// A B→A pool that created private per-dataset seeds has `empty_bpobj =
    /// None` (no pool dir key): nothing to decrement — the caller only
    /// reaches this when a deadlist entry names the cached shared id, so the
    /// `None` guard is belt-and-braces.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the `EMPTY_BPOBJ` refcount entry is missing or
    ///   already 0 (C's `VERIFY3U(refcount, !=, 0)` panic, mapped);
    /// - the mapped ZIO error on a ZAP / object-free failure.
    pub(super) fn bpobj_decr_empty(&mut self, txg: Txg) -> OxideResult<()> {
        let empty = match self.empty_bpobj {
            Some(e) => e,
            None => return Ok(()),
        };
        let fw = match self.features_write_obj {
            Some(f) => f,
            // A live `empty_bpobj` key implies a C-origin pool, which always
            // carries the `features_for_write` ZAP (C pool create stamps every
            // feature into it); the guard covers the unmodeled shape only.
            None => return Ok(()),
        };
        let new_count = self.with_zap(txg, fw, |zap, io| {
            let cur = zap
                .lookup(EMPTY_BPOBJ_GUID, io)
                .map_err(|_| Error::Corrupt)?; // C VERIFY: the entry exists
            if cur == 0 {
                return Err(Error::Corrupt); // C `VERIFY3U(refcount, !=, 0)`
            }
            let next = cur - 1;
            zap.update(EMPTY_BPOBJ_GUID, next, io)?; // C `feature_sync`
            Ok(next)
        })?;
        if new_count == 0 {
            // C `bpobj_decr_empty`'s inactive branch: the pool dir key goes
            // first, then the object (`dp->dp_empty_bpobj = 0`).
            self.with_zap(txg, NAME_ZAP_OBJ, |zap, io| zap.remove(b"empty_bpobj", io))?;
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(empty, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
            self.empty_bpobj = None;
        }
        Ok(())
    }

    /// C `dsl_deadlist_free` (dsl_deadlist.c:388-415): iterate **all** of the
    /// deadlist ZAP's entries; each value names a bpobj — the pool's shared
    /// `empty_bpobj` (the `com.delphix:empty_bpobj` feature) is
    /// refcount-decremented ([`Self::bpobj_decr_empty`], B1 99.08), every
    /// other bpobj is freed; finally the deadlist ZAP object itself is freed
    /// (C line 414).
    ///
    /// The OLD `deadlist_seed_bpobj` path read only the `mintxg 0` seed entry
    /// and freed it unconditionally — the M1 bug on a C-origin pool's shared
    /// bpobj. This iterates the whole table (C `zap_cursor_retrieve` loop),
    /// which is also the shape for deadlists that accumulated entries before
    /// the destroy.
    ///
    /// NEW-layout deadlists are always a ZAP (C `dsl_deadlist_alloc` is
    /// `zap_create`; C's `doi_type == DMU_OT_BPOBJ` early return covers legacy
    /// pools OX never writes).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a refcount violation in the shared-bpobj case
    ///   (see [`Self::bpobj_decr_empty`]);
    /// - [`Error::NotFound`] — a deadlist entry names an object that is not
    ///   in the MOS registry (a crashed create); the C cursor loop would
    ///   `VERIFY0(bpobj_open)`-panic on it;
    /// - the mapped ZIO error on a ZAP / object-free failure.
    pub(super) fn destroy_deadlist(&mut self, deadlist: u64, txg: Txg) -> OxideResult<()> {
        if deadlist == 0 {
            return Ok(());
        }
        let objs: Vec<u64> = self.with_zap(txg, deadlist, |zap, io| {
            let mut cursor = zap.cursor_init(io)?;
            let mut objs = Vec::new();
            while let Some(attr) = cursor.next() {
                objs.push(attr.value);
            }
            Ok(objs)
        })?;
        for obj in objs {
            if self.empty_bpobj == Some(obj) {
                self.bpobj_decr_empty(txg)?;
            } else if obj != 0 {
                let mut mos =
                    Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
                mos.free_object(obj, txg, &self.arc, &self.exec)?;
                self.sb = mos.close();
            }
        }
        // The deadlist ZAP itself (C `dmu_object_free(os, dlobj)`, line 414).
        let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.free_object(deadlist, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        Ok(())
    }

    /// C `delete_dataset_errlog` (spa_errlog.c:1342-1365) over one top ZAP:
    /// find the entry whose key decodes to `dsobj` (C `zap_update_int_key` —
    /// the same `"%llx"` hex form as [`zap_map_key`], decoded by C
    /// `name_to_object`'s base-16 `zfs_strtonum`), `zap_remove` it, and free
    /// the per-dataset errlog ZAP it names.
    ///
    /// B5 (99.08): the `head_errlog` leak — C frees the destroyed head's
    /// per-ds errlog ZAP as the **last** object of the destroy (`spa_delete_
    /// dataset_errlog`, dsl_destroy.c:1177, after the dir record). Without
    /// this, a C-origin pool accumulates an unbounded per-destroy leak (the
    /// top ZAP's entry outlives every destroy of its head).
    ///
    /// A top ZAP with no matching entry is a no-op (C `break`s on the match;
    /// a fresh C pool's top ZAPs are empty). `top_obj == 0` / absent key is a
    /// B→A pool (no errlogs on disk) — the C `spa_err_obj == 0` early return.
    ///
    /// # Errors
    ///
    /// - the mapped ZIO error on a ZAP / object-free failure.
    pub(super) fn delete_dataset_errlog(
        &mut self,
        top_obj: u64,
        dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if top_obj == 0 {
            return Ok(());
        }
        let (name, per_ds): (Vec<u8>, u64) = self.with_zap(txg, top_obj, |zap, io| {
            let mut cursor = zap.cursor_init(io)?;
            while let Some(attr) = cursor.next() {
                // The key is C `zap_add_int_key`'s hex ASCII (NUL-padded to
                // 8); decode base-16 (C `name_to_object` → `zfs_strtonum`).
                let end = attr
                    .name
                    .iter()
                    .position(|b| *b == 0)
                    .unwrap_or(attr.name.len());
                let head_ds = match core::str::from_utf8(&attr.name[..end]) {
                    Ok(s) => match u64::from_str_radix(s, 16) {
                        Ok(v) => v,
                        Err(_) => continue, // not an int key (pre-HEAD_ERRLOG name)
                    },
                    Err(_) => continue,
                };
                if head_ds == dsobj {
                    return Ok((attr.name, attr.value));
                }
            }
            Ok((Vec::new(), 0))
        })?;
        if name.is_empty() {
            return Ok(());
        }
        // C order: the entry goes first, then the per-ds ZAP object.
        self.with_zap(txg, top_obj, |zap, io| zap.remove(&name, io))?;
        if per_ds != 0 {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(per_ds, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        Ok(())
    }

    /// Return `dsobj`'s entire data-objset to the pool's allocator (C
    /// `dsl_dataset_destroy_sync`'s data half). Blocks are freed **with the
    /// C birth gate** (`free_object_gated`): only blocks born strictly after
    /// `snap_txg` (the dataset's `ds_prev_snap_txg`) are released — the shared
    /// blocks (born `<= snap_txg`) that a snapshot / origin still references
    /// survive (B2, 99.08; C `traverse_dataset(ds, ds_prev_snap_txg, …)`).
    /// For a dataset whose data is all unique (born after its origin — the
    /// normal C case), this is the full free the "no leak" invariants expect.
    ///
    /// Each object's data blocks (the dnode's full bptree — `load_dnode`'s
    /// `load_blocks` walks the interior levels, so `free_object` returns them
    /// too; the C-view branch of [`Objset::free_object_gated`] leaves the
    /// shared-array record to the array block's own free below), the dnode-
    /// array level-0 blocks, the interior chain, and the `objset_phys_t` root.
    ///
    /// A hole `ds_bp` (a created-but-never-synced dataset) allocates no
    /// data blocks — the free is a no-op (C: the root was never written).
    ///
    /// Must run **before** the dataset record and the objset's registry go
    /// ([`Self::free_dataset_new`]'s `datasets.remove` / the object frees)
    /// and before the next [`Self::sync`] (a destroyed dataset left in
    /// `data_dirty` would re-pack — and re-wire a `ds_bp` for — a dataset
    /// whose MOS record is gone).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj` and no
    ///   registered objset either;
    /// - [`Error::Corrupt`] — a hole `ds_bp` on a registered objset, or a
    ///   bad data-objset root / dnode array;
    /// - the mapped ZIO error on a read / free failure.
    pub(super) fn free_data_objset_blocks(
        &mut self,
        dsobj: u64,
        txg: Txg,
        snap_txg: Txg,
    ) -> OxideResult<()> {
        let root_bp = match self.datasets.get(&dsobj) {
            Some(ds) => BlkPtr::from_raw(ds.ds.ds_bp),
            None => return Ok(()),
        };
        if root_bp.is_hole() {
            return Ok(());
        }
        // **Last-reference gate (C objset refcounting).** A dataset's data
        // objset is shared with its head / snapshots / clones — they all
        // carry the same `ds_bp`, so the shared dnode records and structural
        // blocks belong to every survivor too. C frees them only when the
        // LAST live dataset referencing the objset is destroyed; freeing
        // them for a clone or snapshot (or a head with survivors) corrupts
        // the sharing dataset (`oxide-clone-destroy-broke-live-read`).
        let my_bp = root_bp.to_raw();
        let last_ref = !self
            .datasets
            .values()
            .any(|o| o.dsobj != dsobj && o.ds.ds_bp == my_bp);
        if !last_ref {
            return Ok(());
        }
        // 1) Each object's data blocks (the full bptree, child-before-parent
        //    order is irrelevant — the frees are allocator bookkeeping only,
        //    the durable step is the space-map pass at the next sync). The
        //    birth gate (`free_object_gated`) keeps the shared blocks that a
        //    snapshot / origin still references (B2).
        let mut os = self.open_dataset_objset(dsobj, txg)?;
        let objects: Vec<u64> = self
            .sb
            .objset(dsobj)
            .expect("the objset just registered")
            .objects
            .keys()
            .copied()
            .collect();
        for objid in objects {
            os.free_object_gated(objid, txg, snap_txg, &self.arc, &self.exec)?;
        }
        self.sb = os.close();
        // 2) The structural blocks: the level-0 dnode-array blocks, the
        //    interior chain, and the objset root (deduped by offset — a
        //    valid C tree references each exactly once, but the guard is
        //    cheap insurance against a corrupted double reference).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
        if let Some(offs) = self.data_offs.get(&dsobj) {
            let ind_size = 1u64 << offs.indblkshift;
            let mut freed = BTreeSet::new();
            for off in offs.level0.iter().flatten() {
                if freed.insert(*off) {
                    self.sb.free_block(0, *off, DNODE_ARRAY_BLK)?;
                }
            }
            for off in offs.interior.iter().flatten() {
                if freed.insert(*off) {
                    self.sb.free_block(0, *off, ind_size)?;
                }
            }
            if let Some(off) = offs.root {
                if freed.insert(off) {
                    // Free at the root's **stored** size (its blkptr `psize`),
                    // not the logical `OBJSET_PHYS_SIZE_V3`: the root is
                    // created LZ4-compressed (C `zio_write_compress` reserves
                    // the *stored* size — `psize_to_asize(stored)`), so
                    // freeing at the logical 4096 over-charges
                    // `psize_to_asize(4096) − psize_to_asize(stored)` draid
                    // rows, marking rows that still hold live blocks as FREE.
                    // Those rows get re-allocated and overwrite the root
                    // (surfacing as the next read's `BadChecksum`). An
                    // in-place rewrite re-compresses the root, so `psize` is
                    // always the current stored size — the exact charge.
                    let root_psize = root_bp.psize.max(1);
                    self.sb.free_block(0, off, root_psize)?;
                }
            }
            // The charged reservations the reuse guards withheld (the `None`
            // slots — compressed blocks the re-pack superseded with fresh
            // full-size blocks, leaving the old reservations charged in the
            // space map). The last-reference gate above already ran (no
            // other dataset references this objset), so the superseded tree
            // is unreachable — return each reservation at its own persisted
            // `asize` (the exact charge — never the logical size, which
            // would mis-free a compressed block). Deduped by offset: a block
            // the re-pack rewrote in place (the root, a full-size array) was
            // already freed above.
            for (off, asize) in &offs.charged {
                if freed.insert(*off) {
                    // The `charged` entry carries the DVA's `asize` — the
                    // *already-scaled* reservation (`psize_to_asize(stored)`).
                    // Free it at that exact asize; running `psize_to_asize`
                    // over it again (via `free_block`) double-scales
                    // (`psize_to_asize²(stored)`), over-returning rows that
                    // still hold live blocks — the draid1 tiny-shape
                    // promote/destroy clobber.
                    self.sb.free_block_asize(0, *off, *asize)?;
                }
            }
        }
        Ok(())
    }

    /// Reclaim one dataset on the NEW C-importable layout, in C's commit
    /// order (B4, 99.08): birth-gated data free (B2) → deadlist (B1) →
    /// clone bookkeeping (G3) → snapnames ZAP → ds record → childmap ZAP →
    /// props ZAP → the head's own `dd_clones` ZAP (G6) → **name `zap_remove`
    /// from the parent childmap (the LAST durable write — the commit
    /// point)** → dir record → rmorigin (G2) → the head errlog (B5, the
    /// LAST object of C's destroy, dsl_destroy.c:1177).
    ///
    /// C's order (dsl_destroy.c:1074 data/deadlist → 1087-1099 clone
    /// bookkeeping → 1157 snapnames → 1165 ds record → `dsl_dir_destroy_sync`
    /// 868 childmap → 869 props → 870-871 `dd_clones` → 874 name → 879 dir →
    /// 1169-1175 rmorigin → 1177 errlog) is the **only** order whose
    /// mid-sequence failure is retryable: the name (the destroy's identity
    /// in C's `dsl_dataset_hold_name` / `dp_map`) survives until the commit
    /// point, so a crashed destroy is re-openable and a fresh destroy
    /// completes it (C `dsl_destroy_inconsistent` sweeps the remainder). OX
    /// is write-through (no atomic tx), so the ordering — not a transaction —
    /// is the retry guarantee.
    ///
    /// The clone bookkeeping (G3) moves here from the outer
    /// [`Self::free_dataset`] (C interleaves it between the data free and
    /// the snapnames free — dsl_destroy.c:1087-1099). The **rmorigin** (G2)
    /// fires when this destroy is the LAST clone of a parked (deferred)
    /// origin snap: the snap is reclaimed after the dir record (C
    /// `dsl_destroy_head_sync_impl`'s `dsl_destroy_snapshot_sync_impl(prev,
    /// B_FALSE, tx)`, dsl_destroy.c:1169-1175) — reachable only for OX-shape
    /// origin snaps (the C-shape pool root is a NotPermitted remaining clone).
    pub(super) fn free_dataset_new(
        &mut self,
        full_name: &str,
        dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        // Capture the dataset's seven objects + the parent's child map + the
        // birth-gate threshold (`ds_prev_snap_txg`) + the clone/origin
        // bookkeeping before any `mut self` I/O (NLL: don't hold the
        // `datasets` borrow).
        let (
            dir,
            childmap,
            props,
            snapmap,
            deadlist,
            parent_childmap,
            snap_txg,
            origin_dd_clones,
            origin_snap_dsobj,
            origin_snap_name,
        ) = {
            let d = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let dir = d.ds.ds_dir_obj;
            let childmap = d.dd.dd_child_dir_zapobj;
            let props = d.dd.dd_props_zapobj;
            let snapmap = d.ds.ds_snapnames_zapobj;
            let deadlist = d.ds.ds_deadlist_obj;
            // The C birth-gate threshold (B2, 99.08): blocks born <= this are
            // shared with the dataset's origin / previous snapshot and survive
            // the destroy (C `traverse_dataset(ds, ds_prev_snap_txg, …)`).
            let snap_txg = Txg::from_u64(d.ds.ds_prev_snap_txg);
            let parent_childmap = full_name
                .rsplit_once('/')
                .and_then(|(prefix, _)| self.datasets.values().find(|p| p.name == prefix))
                .map(|p| p.dd.dd_child_dir_zapobj)
                .unwrap_or(0);
            // G6: the destroyed dataset's own `dd_clones` (a ZAP id in the D5
            // C-parity origin; the O13 clone count otherwise).
            let origin_dd_clones = d.dd.dd_clones;
            // G2: this dataset's origin snapshot (if it is a clone) + its
            // name (for the rmorigin's head/tag resolution).
            let origin_snap_dsobj = d.dd.dd_origin_obj;
            let origin_snap_name = (origin_snap_dsobj != 0)
                .then(|| {
                    self.datasets
                        .get(&origin_snap_dsobj)
                        .map(|s| s.name.clone())
                })
                .flatten();
            (
                dir,
                childmap,
                props,
                snapmap,
                deadlist,
                parent_childmap,
                snap_txg,
                origin_dd_clones,
                origin_snap_dsobj,
                origin_snap_name,
            )
        };

        // G2 (C `dsl_destroy.c:1029-1033`): rmorigin = this destroy is the
        // LAST clone of a parked (deferred) origin snap. Computed BEFORE the
        // clone bookkeeping below (which decrements the clone count) — the
        // "last clone" predicate reads the pre-decrement count.
        let rmorigin = origin_snap_dsobj != 0
            && self.datasets.get(&origin_snap_dsobj).is_some_and(|s| {
                s.ds.ds_flags & DS_FLAG_DEFER_DESTROY != 0 && s.userholds.is_empty()
            })
            && matches!(self.snap_clone_count(origin_snap_dsobj, txg), Ok(1));

        // 1) The dataset's data-objset blocks, birth-gated (B2): the unique
        //    blocks (born after `snap_txg`) go back to the allocator, the
        //    shared blocks a snapshot / origin still references survive
        //    (C `dsl_destroy_head_sync_impl`'s data half — C frees the
        //    deadlist a hair earlier; the two are independent frees, and the
        //    name removal below is the only order a retry depends on).
        self.free_data_objset_blocks(dsobj, txg, snap_txg)?;

        // 2) The deadlist (B1: the pool-shared `empty_bpobj` is
        //    refcount-decremented — never double-freed — the rest freed;
        //    the deadlist ZAP freed last, C dsl_deadlist.c:414).
        self.destroy_deadlist(deadlist, txg)?;

        // 2.5) G3 (C dsl_destroy.c:1087-1099): release this clone's ref from
        //      the origin snap (the `ds_num_children--` / `dd_clones--` +
        //      the `zap_remove` bookkeeping, protocol-dispatched).
        self.destroy_clone_bookkeeping(origin_snap_dsobj, dsobj, txg)?;

        // 3) The snapnames ZAP (C dsl_destroy.c:1157) + the ds record
        //    (C 1165) + the childmap ZAP (C 868) + the props ZAP (C 869) +
        //    the head's own `dd_clones` ZAP (G6, C 870-871) — freed **by
        //    slot** (the C-view branch of `Objset::free_object` skips the
        //    record free — the shared array block is re-packed, not freed,
        //    by the `assemble_mos_root` at the next sync).
        {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            for obj in [snapmap, dsobj, childmap, props] {
                if obj != 0 {
                    mos.free_object(obj, txg, &self.arc, &self.exec)?;
                }
            }
            // G6 (C `dsl_dir_destroy_sync`, dsl_destroy.c:870-871): the
            // head's own `dd_clones` ZAP. Only for a D5 C-parity origin
            // (where `dd_clones` is a ZAP id, not the O13 clone count —
            // freeing a count would be a corruption).
            if self.origin_datasets.contains(&dsobj) && origin_dd_clones != 0 {
                mos.free_object(origin_dd_clones, txg, &self.arc, &self.exec)?;
            }
            self.sb = mos.close();
        }

        // 4) **The commit point (the LAST durable write, B4)**: unwire the
        //    segment from the parent's child map (C `zap_remove` on the
        //    parent's `dd_child_dir_zapobj`, dsl_destroy.c:874). A failure
        //    before this leaves the name present — the dataset is still
        //    visible, still named, and a fresh destroy completes it.
        if parent_childmap != 0 {
            if let Some((_, segment)) = full_name.rsplit_once('/') {
                self.with_zap(txg, parent_childmap, |zap, io| {
                    zap.remove(segment.as_bytes(), io)
                })?;
            }
        }

        // 5) The dir record (C dsl_destroy.c:879 — after the name removal).
        if dir != 0 {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.free_object(dir, txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }

        // 5.5) G2 (C dsl_destroy.c:1169-1175): rmorigin — the last clone of
        //      a parked origin snap triggers the snap's destroy (after the
        //      dir record, before the errlog). Resolve the head + tag from
        //      the origin snap's name (`head@tag`).
        if rmorigin {
            if let Some((head_name, tag)) =
                origin_snap_name.as_deref().and_then(|n| n.rsplit_once('@'))
            {
                let head_name = head_name.to_string();
                let tag = tag.to_string();
                if let Some(head_dsobj) = self
                    .datasets
                    .values()
                    .find(|d| d.name == head_name)
                    .map(|d| d.dsobj)
                {
                    self.free_snap_and_unchain(head_dsobj, &tag, txg)?;
                }
            }
            // The origin snap is gone (freed above); drop it from the O1
            // hole-filling exemption set. The origin HEAD stays (it still
            // needs the exemption).
            self.origin_datasets.remove(&origin_snap_dsobj);
        }

        // 6) The head errlog — the LAST object of C's destroy (B5,
        //    dsl_destroy.c:1177): the head's entry in each `head_errlog`
        //    top ZAP + its per-ds errlog ZAP (a no-op on a B→A pool — OX
        //    create writes no errlogs).
        if let Some(scrub) = self.errlog_scrub {
            self.delete_dataset_errlog(scrub, dsobj, txg)?;
        }
        if let Some(last) = self.errlog_last {
            self.delete_dataset_errlog(last, dsobj, txg)?;
        }

        // 7) In-memory cleanup.
        self.datasets.remove(&dsobj);
        // The freed dataset's data-objset root is no longer referenced
        // (the re-packed dnode array drops its slots) and the dataset
        // graph changed: refresh the C-visible MOS at the next sync (K4).
        self.data_root_offs.remove(&dsobj);
        // The destroyed dataset's per-dataset state must not outlive it:
        // a lingering `data_dirty` entry would re-pack (and re-wire a
        // `ds_bp` for — `assemble_data_root` → `wire_dataset_bp` →
        // `Corrupt`) a dataset whose MOS record is gone, and a lingering
        // registry / view would answer `open_dataset_objset` for a dead id.
        self.data_offs.remove(&dsobj);
        self.data_dirty.remove(&dsobj);
        self.sb.objsets.remove(&dsobj);
        self.sb.c_views.retain(|(os_id, _), _| *os_id != dsobj);
        // 8) The ARC sweep (C `arc_buf_free` at free time): the dataset's
        //    blocks are gone and its object id is re-handable (the MOS
        //    allocator reuses a freed max id) — a surviving buffer under
        //    the old id would hand the fresh dataset dead bytes (or fail
        //    the verify over a reused offset). The key space covers the
        //    data-objset chain (`(dsobj, 0, …)`), the object bodies, and
        //    the ZIL alike.
        let _ = self.arc.buf_free_objset(dsobj);
        self.mos_dirty = true;
        Ok(())
    }

    // -- snapshots (C `zfs snapshot` / `zfs destroy head@*`) ---------------
}
