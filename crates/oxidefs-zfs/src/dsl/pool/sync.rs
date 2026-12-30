// SPDX-License-Identifier: MIT OR Apache-2.0
//! The sync engine (C `dsl_pool_sync` / `dsl_sync_task`).

use super::*;

/// The heap-resident context for [`DslPool::sync_dispatch`] (the 15.18 §2.1-B
/// sync seam). The kernel build boxes this and passes it to the **sync**
/// worker as a raw pointer (R6: heap-resident, no stack local crosses the
/// seam).
///
/// * `pool` — the raw pointer to the caller's `DslPool` (the caller holds
///   unique `&mut` access and is blocked in `wait_for_completion` for the
///   whole dispatch — R2, so the worker's reconstructed `&mut DslPool` is
///   the only accessor).
/// * `txg` — the txg to sync (`Txg` is `Copy`, moved in by value).
///
/// A raw pointer is `!Send`, but that is fine: the box is moved across the
/// seam as a `*mut c_void` (no `Send` bound at the `run_sync_raw` FFI), and
/// the worker reconstructs `&mut DslPool` from it under the R2 blocked-caller
/// invariant. `DslPool: Send` itself is asserted at
/// `dsl::pool::tests::dsl_pool_is_send_assert`.
#[cfg(feature = "no_std")]
struct SyncPoolArgs {
    pool: *mut DslPool,
    txg: Txg,
}

impl DslPool {
    /// The last txg that completed a [`Self::sync`] ([`Txg::INITIAL`] until
    /// the first one).
    #[must_use]
    pub const fn last_sync_txg(&self) -> Txg {
        self.last_sync_txg
    }

    /// The pool-open sweep (C `dsl_destroy_inconsistent`, dsl_pool.c:930):
    /// a crashed create / destroy leaves `DS_FLAG_INCONSISTENT` datasets
    /// behind; reclaim them. The pool root is never swept (it cannot be
    /// inconsistent in the MVP; a root failure is a pool failure).
    ///
    /// A `DS_FLAG_INCONSISTENT` dataset that carries a resumable-receive
    /// state is **kept**, not reclaimed (C `dsl_destroy_inconsistent`:
    /// `if (dsl_dataset_has_resume_receive_state(ds)) need_destroy = B_FALSE;`)
    /// — it is a resumable receive paused mid-stream (K6-7), not a crashed
    /// create / destroy, and `zfs send -t` + `zfs receive` resume it.
    pub fn destroy_inconsistent(&mut self, txg: Txg) -> OxideResult<()> {
        let doomed: Vec<(u64, String)> = self
            .datasets
            .values()
            .filter(|d| {
                d.ds.ds_flags & DS_FLAG_INCONSISTENT != 0
                    && d.dsobj != self.root_dsobj
                    && !d.has_resume_receive_state()
            })
            .map(|d| (d.dsobj, d.name.clone()))
            .collect();
        // C: `(void) dsl_destroy_head_sync(dp, ds, NULL, txg)` — the sweep
        // stops at (and reports) the first hard failure.
        let mut first_err: Option<Error> = None;
        if !doomed.is_empty() {
            crate::p07ab!("P07AB_DI doomed datasets: {doomed:?}");
        }
        for (dsobj, name) in doomed {
            if first_err.is_some() {
                continue;
            }
            if let Err(e) = self.free_dataset(&name, dsobj, txg) {
                crate::p07ab!("P07AB_DI free_dataset({dsobj}, {name:?}) failed: {e:?}");
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // -- the sync engine (C `dsl_sync_task` / `dsl_pool_sync`) -------------

    /// Queue (or, with `wait`, run immediately) a sync task (C
    /// `dsl_sync_task` / `dsl_sync_task_nowait`, dsl_synctask.c): the check
    /// phase runs first (and its failure aborts the task without running
    /// the sync phase), the sync phase runs at [`Self::sync`] over the
    /// already-resolved argument.
    ///
    /// The argument is handed to both closures by value (C: `void *arg`
    /// resolved once) — the type bound is `T: Clone + Send + Sync + 'static` (the
    /// nowait path boxes the closures, which must cross threads — see
    /// [`SyncJob`]).
    pub fn sync_task<T>(
        &mut self,
        txg: Txg,
        check: impl FnOnce(&mut DslPool, T) -> OxideResult<()> + Send + Sync + 'static,
        sync: impl FnOnce(&mut DslPool, T, Txg) -> OxideResult<()> + Send + Sync + 'static,
        arg: T,
        wait: bool,
    ) -> OxideResult<()>
    where
        T: Clone + Send + Sync + 'static,
    {
        if wait {
            // C `dsl_sync_task` (wait): run both phases inline, no queue.
            check(self, arg.clone())?;
            sync(self, arg, txg)?;
            return Ok(());
        }
        // C `dsl_sync_task_nowait`: erase into the queue (one copy of the
        // argument per closure — both cannot move the same value).
        let arg_check = arg.clone();
        self.sync_jobs.push(SyncJob {
            check: Box::new(move |pool: &mut DslPool| check(pool, arg_check)),
            sync: Box::new(move |pool: &mut DslPool, txg: Txg| sync(pool, arg, txg)),
        });
        Ok(())
    }

    /// Queue an early sync task (C `dsl_early_sync_task` /
    /// `dsl_early_sync_task_nowait`) — run before the regular queue at
    /// [`Self::sync`].
    pub fn early_sync_task<T>(
        &mut self,
        txg: Txg,
        check: impl FnOnce(&mut DslPool, T) -> OxideResult<()> + Send + Sync + 'static,
        sync: impl FnOnce(&mut DslPool, T, Txg) -> OxideResult<()> + Send + Sync + 'static,
        arg: T,
        wait: bool,
    ) -> OxideResult<()>
    where
        T: Clone + Send + Sync + 'static,
    {
        if wait {
            check(self, arg.clone())?;
            sync(self, arg, txg)?;
            return Ok(());
        }
        let arg_check = arg.clone();
        self.early_jobs.push(SyncJob {
            check: Box::new(move |pool: &mut DslPool| check(pool, arg_check)),
            sync: Box::new(move |pool: &mut DslPool, txg: Txg| sync(pool, arg, txg)),
        });
        Ok(())
    }

    // -- K9 item 4: the space-map sync (C `space_map_sync`) ----------------

    /// The space-map sync (K9 item 4, B→A persistence — C `space_map_sync`
    /// and `vdev_sync`'s `metaslab_group_sync` / `vdev_metaslab_array_sync`):
    /// make a C-model pool's space allocator durable in the MOS —
    ///
    /// - one **space-map object** per metaslab that is not all-free (the C
    ///   lazy-open contract: an all-free metaslab has no object and its
    ///   `metaslab_array` entry stays `0`), with the 320-byte
    ///   `space_map_phys_t` bonus (the header) and the entry-word body
    ///   written as full 128 KiB blocks;
    /// - the **`metaslab_array` object** (a `DMU_OT_OBJECT_ARRAY`, one LE u64
    ///   per metaslab) written as full 512-byte blocks.
    ///
    /// The write is a **fixed point** (C re-syncs the txg until no new space
    /// is allocated): writing a map body — and the array body — allocates
    /// blocks from *this same* group, so every write dirties the maps until
    /// the allocations land on blocks the maps already record (in-place
    /// rewrites, converging in a couple of passes). A map whose encoding
    /// matches its last write is never re-written (C `space_map_sync` skips
    /// a stable map).
    ///
    /// Crash-consistent order per object: body blocks first, then the dnode
    /// record (the bonus header) as the commit point — a crash in between
    /// orphans body blocks, never leaves a header referencing a missing body.
    ///
    /// A legacy (non-C) pool (no `c_space`) is a no-op.
    ///
    /// Returns `(added, wrote)`: whether this call **created** new MOS
    /// objects (the `metaslab_array` or a space-map object), and whether it
    /// **(re)wrote** any map body / header — a pack that ran before those
    /// writes copied stale dnode records into the C-MOS array (the packed
    /// slot's blkptr checksum no longer verifies), so the pack must run
    /// again after the last write.
    ///
    /// # Errors
    ///
    /// - [`Error::Internal`] — the maps do not reach a fixed point within
    ///   [`SYNC_SPACE_MAP_MAX_PASSES`] passes (a runaway map);
    /// - the MOS write error.
    pub(super) fn sync_space_maps(&mut self, txg: Txg) -> OxideResult<(bool, bool)> {
        // C `metaslab_sync` iterates **every** top's metaslabs: each top's
        // maps are synced to its own `metaslab_array` object through its
        // own group (a single-top pool is the one-entry case — vdev 0,
        // byte-identical to the pre-K7-4 single-group sync).
        let Some(space) = self.sb.c_space.as_ref() else {
            return Ok((false, false));
        };
        if self.top_space_maps.is_empty() {
            return Ok((false, false));
        }

        let mut mos = Objset::open(
            (*self.sb).clone(),
            &self.arc,
            MOS_OBJSET_ID,
            txg,
            &self.exec,
        )
        .map_err(|e| e)?;
        let mut added = false;
        let mut wrote = false;

        // The fixed point (C re-syncs the txg until no new space is
        // allocated): each pass — for every top — re-writes that top's
        // `metaslab_array` body (cheap, in-place once the blocks exist),
        // then re-encodes its maps; a map whose encoding moved (its own
        // body's first write, or the array body's) is re-written, and a
        // stable set ends the loop. A map whose encoding matches its last
        // write is skipped (C `space_map_sync` never re-writes a map that
        // allocated nothing new).
        //
        // The pass is global across the tops (not per-top): a map write
        // allocates through the rotor, which may land on **another** top's
        // group, so one top's stability is not the pool's.
        let mut passes = 0;
        loop {
            passes += 1;
            let mut changed = false;

            for top in self.top_space_maps.iter_mut() {
                // A top with no group in the space allocator (or no
                // metaslabs) has nothing to sync.
                let Some(group) = space.get(top.vdev_id) else {
                    continue;
                };
                if top.space_map_objs.is_empty() {
                    continue;
                }
                // The top's `metaslab_array` object (C `vd->vdev_ms_array`):
                // ensure it exists — a `DMU_OT_OBJECT_ARRAY`, no bonus,
                // `MIN_BLKSIZE` blocks. A create-time pool **pre-wires** the
                // layout's canonical id but materializes no dnode, so the
                // `Some` arm must still create it (once) — an imported pool's
                // id names an existing dnode and is left untouched.
                let array_obj = match top.metaslab_array_obj {
                    Some(objid) => objid,
                    None => {
                        let objid = mos.next_object();
                        top.metaslab_array_obj = Some(objid);
                        objid
                    }
                };
                if !mos.contains_object(array_obj) {
                    mos.create_object(
                        array_obj,
                        METASLAB_ARRAY_BLOCKSIZE,
                        ot::OBJECT_ARRAY,
                        ot::NONE,
                        &[],
                        txg,
                        &self.exec,
                    )?;
                    added = true;
                }

                // The top's `metaslab_array` body: entry `m` = the space-map
                // object id for metaslab `m` (`0` = still all-free), padded
                // to full blocks. A pre-wired slot whose dnode does not exist
                // yet must read as `0` (a non-zero entry naming a missing
                // object would fail a C `zpool import` with ENOENT).
                let entries: Vec<u64> = top
                    .space_map_objs
                    .iter()
                    .map(|o| o.filter(|id| mos.contains_object(*id)).unwrap_or(0))
                    .collect();
                let mut array_body = array_to_bytes(&entries);
                let array_blksz = METASLAB_ARRAY_BLOCKSIZE as usize;
                if array_body.len() % array_blksz != 0 {
                    array_body.resize(
                        ((array_body.len() + array_blksz - 1) / array_blksz) * array_blksz,
                        0,
                    );
                }
                // Skip the array body write when the bytes are unchanged
                // since the last write (C `space_map_sync`'s "an unchanged
                // map is never re-written" contract). The write rewrites
                // the top's `metaslab_array` dnode record in place
                // (`sync_dnode_record` → `sync_c_view_in_place`), which
                // rewrites the packed MOS dnode-array block and changes its
                // checksum; a stable pass is where the sync loop converges
                // (`added`/`wrote` both false), so a re-write here would
                // desync the root's level-0 blkptr (still carrying the last
                // `assemble_mos_root`'s checksum) and the import would fail
                // `BadChecksum`. Writing only on change keeps the last pack's
                // parent checksum authoritative.
                if top.metaslab_array_body.as_deref() != Some(array_body.as_slice()) {
                    write_full_blocks(
                        &mut mos,
                        &self.arc,
                        &self.exec,
                        array_obj,
                        &array_body,
                        array_blksz,
                        txg,
                    )
                    .map_err(|e| e)?;
                    top.metaslab_array_body = Some(array_body);
                }

                // The top's space-map objects (body blocks first, then the
                // header as the commit point).
                for (m, slot) in top.space_map_objs.iter_mut().enumerate() {
                    let Some((mut phys, body)) = group
                        .encode_maps(SPACE_MAP_BLOCKSIZE)
                        .get(m)
                        .cloned()
                        .flatten()
                    else {
                        let Some(objid) = *slot else {
                            continue;
                        };
                        // C `metaslab_sync` (metaslab.c:4245) never frees a
                        // metaslab's space-map object once it is allocated:
                        // a drained metaslab is always condensed to the
                        // all-free shape (`metaslab_should_condense`,
                        // metaslab.c:3836 — "We always condense metaslabs
                        // that are empty"; `space_map_truncate`,
                        // space_map.c:860). A materialized slot must
                        // therefore be drained in place, not cleared —
                        // clearing would orphan the created dnode (body
                        // blocks leaked, `metaslab_array` entry dangling).
                        //
                        // Guard on the dnode type: if the slot id was
                        // re-handed to a non-space-map object, the slot is
                        // stale — clear it. Otherwise `set_bonus` of a
                        // 320-byte header on a dnode with `dn_bonuslen <
                        // 320` would fail (`InvalidArgument`).
                        if mos.object_type(objid) != Some(ot::SPACE_MAP) {
                            *slot = None;
                            continue;
                        }
                        let (mut all_free, body) = group
                            .encode_map(m, SPACE_MAP_BLOCKSIZE)
                            .expect("a slot exists for metaslab m");
                        all_free.smp_object = objid;
                        let header = all_free.to_bytes().to_vec();
                        if top.space_map_state[m].as_ref() == Some(&(header.clone(), body.clone()))
                        {
                            continue;
                        }
                        let bonus = mos.bonus(objid, &self.arc, txg, &self.exec)?;
                        let prev_len = SpaceMapPhys::from_bytes(&bonus)
                            .map(|p| p.smp_length)
                            .unwrap_or(0);
                        if prev_len > 0 {
                            mos.free_range(objid, 0, prev_len, txg, &self.arc, &self.exec)?;
                        }
                        // The all-free header is the commit point (the body
                        // is now hole, so the record is C's empty shape:
                        // `nblk=1` hole bp, `used=0`, bonus preserved).
                        mos.set_bonus(objid, &header, &self.arc, txg, &self.exec)?;
                        top.space_map_state[m] = Some((header, body));
                        changed = true;
                        wrote = true;
                        continue;
                    };
                    // C `space_map_write` maintains `smp_object == the SM's
                    // object id` ("for backwards compatibility"), so a
                    // byte-compatible header names the object — stamp it
                    // before serializing (the id is the pre-wired canonical
                    // one or freshly handed out; a fresh object is created
                    // below carrying the stamped header). Pre-wired but not
                    // yet materialized (the create pool's first sync) is a
                    // fresh object at its canonical id.
                    let mut objid = slot.unwrap_or_else(|| mos.next_object());
                    // Stale pre-wired slot: the id is now a non-space-map
                    // object (re-handed before the map was materialized).
                    // The drain path clears such a slot at the top of this
                    // loop; the fresh path must too — otherwise `set_bonus`
                    // of the 320-byte header on the foreign dnode fails
                    // (`InvalidArgument`). Hand out a fresh id instead of
                    // failing the sync.
                    if slot.is_some()
                        && mos.contains_object(objid)
                        && mos.object_type(objid) != Some(ot::SPACE_MAP)
                    {
                        *slot = None;
                        objid = mos.next_object();
                    }
                    let fresh = slot.is_none() || !mos.contains_object(objid);
                    phys.smp_object = objid;
                    // The `com.delphix:spacemap_histogram` feature is active
                    // on this pool, so C reads the full 320-byte
                    // `space_map_phys_t` (`SPACE_MAP_PHYS_SIZE`). Emitting the
                    // 24-byte V0 form made C's `metaslab_set_fragmentation`
                    // see a short record and force-condense the space map,
                    // which — over the shared `metaslab_array` — is what
                    // panicked `metaslab_sync` (metaslab.c:4518). The
                    // histogram is already populated by `SpaceMap::encode`,
                    // so the 320-byte header is complete.
                    let header = phys.to_bytes().to_vec();
                    if !fresh
                        && top.space_map_state[m].as_ref() == Some(&(header.clone(), body.clone()))
                    {
                        continue; // unchanged since the last write
                    }
                    changed = true;
                    wrote = true;
                    if fresh {
                        // The header is fully precomputable, so create the
                        // object carrying it; the loop corrects it later if
                        // the body grows. Registered after a successful
                        // create (a failed create must not leave a dangling
                        // slot).
                        mos.create_object(
                            objid,
                            SPACE_MAP_BLOCKSIZE,
                            ot::SPACE_MAP,
                            ot::SPACE_MAP_HEADER,
                            &header,
                            txg,
                            &self.exec,
                        )
                        .map_err(|e| e)?;
                        // C `space_map_alloc` hands its dnode
                        // `space_map_ibs = 14` (space_map.c:61) instead of
                        // the `zfs_default_ibs = 17` `create_object` left on
                        // it — set before the record sync below so the
                        // 512-byte record on disk carries 14.
                        mos.set_indblkshift(objid, SPACE_MAP_IBS).map_err(|e| e)?;
                        *slot = Some(objid);
                        added = true;
                    }
                    // The body's entry words are zero-padded to full 128 KiB
                    // blocks — `sync_block` allocates `data.len()` bytes, so
                    // an unpadded (e.g. 16-byte) body would hand out a
                    // sub-512-byte block (an underflowing blkptr) instead of
                    // the oracle `dblksz` block.
                    let body_blksz = SPACE_MAP_BLOCKSIZE as usize;
                    let mut body_padded = body.clone();
                    if body_padded.len() % body_blksz != 0 {
                        body_padded.resize(
                            ((body_padded.len() + body_blksz - 1) / body_blksz) * body_blksz,
                            0,
                        );
                    }
                    write_full_blocks(
                        &mut mos,
                        &self.arc,
                        &self.exec,
                        objid,
                        &body_padded,
                        body_blksz,
                        txg,
                    )
                    .map_err(|e| e)?;
                    // Commit: the header (the dnode record) last.
                    mos.set_bonus(objid, &header, &self.arc, txg, &self.exec)
                        .map_err(|e| e)?;
                    top.space_map_state[m] = Some((header, body));
                }
            }

            if !changed {
                break;
            }
            if passes >= SYNC_SPACE_MAP_MAX_PASSES {
                self.sb = mos.close();
                return Err(Error::Internal);
            }
        }

        // A→B log-spacemap neutralization (one-shot, K9 G3.3): empty the
        // bodies of the C log space maps replayed at import so a later C
        // import has nothing to replay (its `spa_ld_log_sm_cb` applies only
        // `smp_length` bytes — zeroed out) while C's import *invariants*
        // still hold: the `log_spacemap_zap` ZAP entries and the
        // `ms_unflushed` array are left untouched (C fails the import —
        // ENOENT — if an unflushed txg has no log at it). C bumps its
        // unflushed txg at its next sync, so the old empty logs are then
        // skipped forever (`log_txg < unflushed_txg`). Body first, bonus as
        // the commit point (the same crash order as the map writes above);
        // the writes dirty the dnode records, so `wrote` forces the
        // `assemble_mos_root` re-pack that makes the root checksums cover
        // them (the G3.2 class of bug).
        if !self.log_sm_objs.is_empty() {
            for &log_obj in &self.log_sm_objs {
                // Zero the whole body (the original `smp_length` may span
                // several `dblksz` blocks; at least the first one).
                let bonus = mos
                    .bonus(log_obj, &self.arc, txg, &self.exec)
                    .map_err(|e| e)?;
                let orig_len = SpaceMapPhys::from_bytes(&bonus)
                    .map(|p| p.smp_length)
                    .unwrap_or(0) as usize;
                let body_blksz = SPACE_MAP_BLOCKSIZE as usize;
                let blocks = ((orig_len + body_blksz - 1) / body_blksz).max(1);
                let zeros = vec![0u8; blocks * body_blksz];
                write_full_blocks(
                    &mut mos, &self.arc, &self.exec, log_obj, &zeros, body_blksz, txg,
                )?;
                // Commit: the bonus (the dnode record) last, sized to the
                // dnode's actual bonuslen (`set_bonus` rejects longer),
                // with `smp_object = the id` and `smp_length = 0`.
                let mut header = vec![0u8; bonus.len()];
                if header.len() >= 8 {
                    header[0..8].copy_from_slice(&log_obj.to_le_bytes());
                }
                mos.set_bonus(log_obj, &header, &self.arc, txg, &self.exec)?;
            }
            wrote = true;
            self.log_sm_objs.clear();
        }

        self.sb = mos.close();
        Ok((added, wrote))
    }

    /// Re-stamp the `com.delphix:spacemap_histogram` feature refcount to the
    /// pool's **live** space-map object count (I2 A.2, C `zdb`
    /// `verify_spacemap_refcounts`).
    ///
    /// C models this refcount as a net-allocation counter: `space_map_alloc`
    /// bumps it (`spa_feature_incr`) and `space_map_free_obj` drops it
    /// (`spa_feature_decr`), so a healthy pool's on-disk value equals the
    /// number of space-map objects it currently holds — exactly what `zdb`
    /// re-derives as `actual` (metaslab + log + dtl + obsolete + checkpoint
    /// SMs, all `DMU_OT_SPACE_MAP` objects in the MOS). `zdb` compares the
    /// stamped value (C's `expected`, read verbatim from the
    /// `features_for_write` ZAP) against that live count.
    ///
    /// The create path stamps the **table constant** (`feature.rs` `refcount`,
    /// the `refc` reference pool's geometry — `6` for this build), which is
    /// geometry-independent and does not match a 64 MiB pool's `3` metaslab
    /// SMs. That mismatch is the A.2 `expected 8 != actual 5` failure: C's
    /// import is symmetric (each log SM it allocates both increments the
    /// counter **and** adds an on-disk SM), so it preserves the gap rather
    /// than closing it. Re-stamping the live count on every sync makes
    /// `expected == actual` at export; C's import then churns both sides by
    /// the same amount and the equality holds.
    ///
    /// The engine never frees space-map objects (it neutralizes imported log
    /// SMs by emptying their bodies, leaving the objects), so the live count
    /// **is** the net-allocation count — counting live objects is the
    /// C-correct counter, not an approximation.
    ///
    /// A no-op (no write, no `mos_dirty`) when the value is already correct,
    /// so a stable sync pass converges. When it does write, the ZAP leaf and
    /// its dnode record are rewritten **in place** (same block, same size —
    /// no allocation), and `mos_dirty` is raised so the caller's repack
    /// ([`Self::assemble_mos_root`]) re-points the durable root at the fresh
    /// record checksum (the C-view durable-root contract in `Objset`'s
    /// record-sync path).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the pool dir or `features_for_write` ZAP is
    ///   missing (an OLD-layout pool, which has no feature ZAPs);
    /// - the mapped ZIO error on a read / write failure.
    pub(super) fn update_spacemap_refcount(&mut self, txg: Txg) -> OxideResult<()> {
        // (1) The live space-map count: every `DMU_OT_SPACE_MAP` object in the
        //     MOS (the metaslab SMs `sync_space_maps` materializes, plus any
        //     log / dtl / obsolete / checkpoint SMs). `object_type` is `None`
        //     for an id that is claimed but not yet materialized, so those
        //     (not on disk) are correctly excluded.
        let count = {
            let mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )?;
            mos.object_ids()
                .iter()
                .filter(|&&objid| mos.object_type(objid) == Some(ot::SPACE_MAP))
                .count() as u64
        };
        // (2) Stamp it into the `features_for_write` ZAP (C `feature_sync`),
        //     reading the current value first so an already-correct stamp is a
        //     no-op. The `io` borrows `self.arc` / `self.exec` (disjoint from
        //     `self.sb` / `self.mos_dirty`), so the `self` mutation below is
        //     legal once `io` and `zap` are dropped at the block's end.
        let (sb, changed) = {
            let io = ZapIo::new(txg, &self.arc, &self.exec);
            let mut dir = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io)?;
            let for_write = dir.lookup(b"features_for_write", &io)?;
            let sb = dir.close();
            let mut zap = Zap::open(*sb, MOS_OBJSET_ID, for_write, &io)?;
            let current = zap
                .lookup(b"com.delphix:spacemap_histogram", &io)
                .unwrap_or(0);
            let changed = current != count;
            if changed {
                zap.update(b"com.delphix:spacemap_histogram", count, &io)?;
            }
            let sb = zap.close();
            (sb, changed)
        };
        self.sb = sb;
        if changed {
            // The ZAP dnode record was rewritten: force the repack so the
            // C-visible array carries the fresh checksum (durable-root
            // contract).
            self.mos_dirty = true;
        }
        Ok(())
    }

    /// Resolve the head that owns the data-objset `dsobj`'s `ds_bp` must
    /// point at (C `dsl_dataset.c`): a **snapshot** points at its head
    /// (`ds_next_snap_obj` — set only on a snapshot in the C-shape), and a
    /// **clone** (a head of its own tree) points at its origin's head — so
    /// the clone, its origin snapshot, and the origin head all share ONE
    /// `ds_bp`. The walk stops at a head whose `dd_origin_obj` names the
    /// pool's `$ORIGIN` origin snap: that is D5 bookkeeping (every OX-created
    /// head carries `dd_origin_obj =` it, C `dsl_dataset.c:774`), not a clone
    /// origin, so such a head owns its own fresh objset. (Following that
    /// origin instead would sink the head into the `$ORIGIN` group and leave
    /// its `ds_bp` a HOLE.)
    fn objset_owner(&self, dsobj: u64) -> OxideResult<u64> {
        let bound = self.datasets.len() + 1;
        let mut cur = dsobj;
        for _ in 0..bound {
            let d = self.datasets.get(&cur).ok_or(Error::Corrupt)?;
            if d.ds.ds_next_snap_obj != 0 {
                cur = d.ds.ds_next_snap_obj;
                continue;
            }
            let origin = d.dd.dd_origin_obj;
            if origin != 0 && !self.origin_datasets.contains(&origin) {
                cur = origin;
                continue;
            }
            return Ok(cur);
        }
        Err(Error::Corrupt)
    }

    /// The txg sync (C `dsl_pool_sync` → `dsl_pool_sync_done`): run the
    /// early queue, then the regular queue, each FIFO, each task's check
    /// phase before its sync phase. The batch is atomic: the first failure
    /// stops the sync (the remaining jobs are dropped) and the txg is not
    /// recorded; on success the ZILs are synced + cleaned (C
    /// `zil_sync` / `zil_clean`, from the objset's txg-sync path and
    /// `dsl_pool_sync_done`), the datasets whose ZIL header changed — or
    /// whose receive state changed (the `INCONSISTENT` flag / resume state,
    /// C `dmu_recv_begin_sync` / `save_resume_state` / `dmu_recv_end_sync`
    ///'s `dsl_dataset_write`) — are persisted, the dirty space is cleared,
    /// and `txg` becomes the last synced txg.
    ///
    /// # Errors
    ///
    /// The first task's check / sync error.
    #[inline(never)]
    pub fn sync(&mut self, txg: Txg) -> OxideResult<()> {
        self.sync_inner(txg)
    }

    /// The **15.18 §2.1-B sync dispatch seam** — the 6th 15.18 cut, added
    /// 2026-12-30 to fix the create-path kworker stack overflow (the
    /// `assemble_mos_root → convert_range → quicksort` double-fault on the
    /// deep worker's 16 KiB stack during `Spa::create_mos` → `DslPool::sync`).
    ///
    /// # Why this is a separate method (NOT a dispatcher inside `sync`)
    ///
    /// `DslPool::sync` is called from **two** workers:
    ///   * the **create** path (`Spa::create_mos`, on the *deep* kworker) —
    ///     where the overflow happened;
    ///   * the **sync** path (`Spa::sync_inner`, on the *single-slot sync*
    ///     kworker) — which must stay **inline**.
    /// If `DslPool::sync` itself dispatched to a kworker, the sync worker
    /// would queue its own `sync_inner` onto the single-slot sync pool and
    /// block on it → **self-dispatch deadlock**. (This is the 15.20 trap:
    /// `stack_audit.py` listed `DslPool::sync` as a phantom seam *without*
    /// the trampoline ever being implemented, masking the create chain's
    /// true depth.)
    ///
    /// So the cut lives here, at the method level, and **only** the create
    /// call site (`spa/create.rs`) invokes it. The sync call site
    /// (`spa/sync.rs`) keeps calling [`Self::sync`] inline — it fits,
    /// because the sync worker's stack never carries the `create_mos` /
    /// `create_dsl_and_labels_inner` / `create_deep_fn` frames (~3.5 KiB)
    /// that pushed the create path over budget.
    ///
    /// # Kernel build
    ///
    /// `self` is moved into a heap `Box<DslPool>` (R6: heap-resident
    /// context, not a stack local), the `sync_inner` body is dispatched
    /// onto the **sync** kworker (C's `dp_sync_taskq` — the same pool
    /// `Spa::sync` already uses for its sync body), and the caller (the
    /// create worker on the *deep* pool) blocks in `wait_for_completion`
    /// for the whole call (R2). This is a clean **forward cross-pool**
    /// dispatch (deep → sync) — **not** a nested same-pool dispatch,
    /// because the create worker is already on the deep pool (so a
    /// deep-pool target would be a head-of-line stall competing with the
    /// zio leaves). `DslPool: Send` is asserted at
    /// `dsl::pool::tests::dsl_pool_is_send_assert`. The trampoline
    /// reconstructs `&mut DslPool` (unique — no other thread can observe
    /// the pool mid-sync, R4) and runs [`Self::sync_inner`].
    ///
    /// **Deadlock-safe**: the only caller of this method is
    /// `Spa::create_mos` (on the deep worker). The sync worker
    /// (`Spa::sync_inner`) keeps calling [`Self::sync`] *inline* — never
    /// this method — so the single-slot sync pool never dispatches onto
    /// itself (which would be a self-wait deadlock).
    ///
    /// # Host build
    ///
    /// Runs [`Self::sync`] inline (no box, no thread — the 3,000+ tests
    /// assume inline execution, R7). Byte-identical behavior to
    /// [`Self::sync`], so every `DslPool::sync`-driven test exercises this
    /// path exactly as before.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] on a dispatch failure (`-ENOMEM` / `-EIO` from the
    /// kworker), or the first task's check / sync error from
    /// [`Self::sync_inner`] (the same as [`Self::sync`]).
    #[inline(never)]
    pub fn sync_dispatch(&mut self, txg: Txg) -> OxideResult<()> {
        #[cfg(not(feature = "no_std"))]
        {
            return self.sync(txg);
        }
        #[cfg(feature = "no_std")]
        {
            // The trampoline returns (a) `0` on Ok, (b) a heap `Error`
            // pointer with bit 0 set on the sync's own failure, or (c) a
            // negative errno (`-ENOMEM` / `-EIO`) if the kworker dispatch
            // itself failed / timed out — mirror `Spa::sync`'s three-way
            // decode (the errno is NOT a pointer; decoding it as one would
            // be UB).
            let ptr = Self::sync_dispatch_sync(self, txg) as usize;
            if ptr & 1 != 0 {
                Err(unsafe { *Box::from_raw((ptr & !1) as *mut Error) })
            } else if ptr == 0 {
                Ok(())
            } else {
                Err(Error::Io)
            }
        }
    }

    /// The kernel dispatch for [`Self::sync_dispatch`]: box `self`, hand the
    /// box to [`sync_pool_sync_fn`], block in `run_sync_raw` (the sync
    /// kworker runs `sync_inner` on its own 16 KiB stack), recover the
    /// tagged result pointer, and rebuild the `&mut DslPool` from the raw
    /// pointer the trampoline returned. The `Box<DslPool>` is moved into
    /// the args box (R6: heap-resident, `Send`), so the caller's stack pays
    /// only the dispatch frame — not the `sync_inner → assemble_mos_root
    /// → convert_range → quicksort` subtree.
    #[inline(never)]
    #[cfg(feature = "no_std")]
    fn sync_dispatch_sync(this: &mut DslPool, txg: Txg) -> isize {
        use oxidefs_kernel::deep as oxdeep;

        // (R7: `DslPool: Send` — asserted at
        // `dsl::pool::tests::dsl_pool_is_send_assert`; `Box<DslPool>` is
        // moved into the heap args box, so it crosses to the worker.)
        let args = Box::new(SyncPoolArgs {
            pool: this as *mut DslPool,
            txg,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        extern "C" fn sync_pool_sync_fn(arg: *mut core::ffi::c_void) -> isize {
            let args = unsafe { Box::from_raw(arg as *mut SyncPoolArgs) };
            let pool = unsafe { &mut *args.pool };
            let result = pool.sync_inner(args.txg);
            // The `DslPool` box is still owned by the caller (recovered from
            // the raw pointer below) — drop only the args box.
            drop(args);
            match result {
                Ok(()) => 0,
                Err(e) => {
                    let e_box = Box::new(e);
                    (Box::into_raw(e_box) as isize) | 1
                }
            }
        }

        oxdeep::run_sync_raw(sync_pool_sync_fn, args_raw)
    }

    /// The txg-sync dispatch body (the C `dsl_pool_sync` → `dsl_pool_sync_done`
    /// work the kernel build runs on the second engine kworker — see the
    /// contract on [`Self::sync`]).
    ///
    /// `// NO LOCK ACQUISITION (15.18-R4)` — this body works on `&mut self`
    /// only and must **never** re-acquire a lock the *blocked* caller holds
    /// (the pool `Mutex`, the `Spa` lock, or the pool-registry the caller's
    /// lock protects). In the kernel build the caller dispatches the *outer*
    /// seam (create / open / a future sync dispatch) onto a kworker and is
    /// blocked in `wait_for_completion` for the whole call, so any
    /// re-acquisition of one of those locks by the worker would wedge it
    /// forever. A grep test (`dsl::pool::tests::r4_no_lock_acquisition`,
    /// 15.18-R4) enforces this.
    ///
    /// (Corrected 15.20: the earlier text claimed `DslPool` is not `Send`
    /// because the `sync_jobs`/`early_jobs` closures are not — false. The
    /// `SyncJob` closures are `Send + Sync`, and `DslPool` is auto-`Send`
    /// (every field is `Arc` / `Mutex` / `Box` / `BTreeMap` over `Send`
    /// types; `EntropySource: Send + Sync`). The
    /// `dsl::pool::tests::dsl_pool_is_send_assert` guard proves it at
    /// compile time. That means a real second-kworker sync dispatch *is*
    /// implementable if ever needed — but `sync` is currently inline by
    /// design, and `tools/stack-audit/stack_audit.py` must NOT list it as
    /// a seam while it is.)
    #[inline(never)]
    fn sync_inner(&mut self, txg: Txg) -> OxideResult<()> {
        for job in core::mem::take(&mut self.early_jobs) {
            let check = job.check;
            let sync = job.sync;
            check(self).map_err(|e| e)?;
            sync(self, txg).map_err(|e| e)?;
        }
        for job in core::mem::take(&mut self.sync_jobs) {
            let check = job.check;
            let sync = job.sync;
            check(self).map_err(|e| e)?;
            sync(self, txg).map_err(|e| e)?;
        }
        // The ZIL sync / clean step (C `dmu_objset_sync` → `zil_sync` +
        // `dsl_pool_sync_done` → `zil_clean`): per dataset, mark `txg`'s
        // itxs synced, free the synced log blocks back to the pool's
        // superblock, and collect the datasets whose ZIL header changed so
        // the caller of `write_dataset` (after the loop) persists them.
        let txg64 = txg.to_u64();
        let mut changed: Vec<u64> = Vec::new();
        for (dsobj, ds) in self.datasets.iter_mut() {
            let before = ds.zil.lock().header;
            ds.zil_sync(txg64, &mut *self.sb).map_err(|e| e)?;
            let zil_changed = ds.zil.lock().header != before;
            // The dataset record's receive state (C `dmu_recv_begin_sync` /
            // `save_resume_state` / `dmu_recv_end_sync` each write the
            // dataset when the `INCONSISTENT` flag or the resume state
            // changes — a `-s` truncation keeps the partial, a completed
            // resume clears both): diff against the last-persisted baseline
            // (a dataset created this session has none, so `(false, None)`
            // is its baseline and creation never forces a write).
            let current = (ds.ds.is_inconsistent(), ds.resume_state.clone());
            let persisted = self.persisted.get(dsobj).cloned().unwrap_or((false, None));
            if zil_changed || current != persisted {
                changed.push(*dsobj);
            }
        }
        for dsobj in &changed {
            self.write_dataset(*dsobj, txg)?;
        }
        // The writes above are idempotent for the ZIL-changed set too, so
        // every rewritten record's current state is now its on-disk state:
        // refresh the persistence baseline.
        for dsobj in &changed {
            if let Some(ds) = self.datasets.get(dsobj) {
                self.persisted
                    .insert(*dsobj, (ds.ds.is_inconsistent(), ds.resume_state.clone()));
            }
        }

        // K4: the C-visible MOS refresh (C `spa_sync`'s `ub_rootbp`
        // update): datasets whose `ds_bp` is still a hole get a real
        // data-objset root (a C `zfs list` aborts on the zero one a fresh
        // [`Self::create_dataset_new`] leaves behind), and a changed
        // dataset graph (create / destroy) re-packs the MOS dnode array
        // and `objset_phys_t`. The rewrite is **in place** (the recorded
        // offsets), so a stale label's `ub_rootbp` stays valid across a
        // crash.
        //
        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // are **exempt** (O1): C's own pools carry them with a HOLE
        // `ds_bp` (empty datasets — a C `zfs create` copies the HOLE into
        // the new dataset and allocates a fresh data objset of its own,
        // C `dmu_objset.c:1074`); wiring them instead makes C COW the
        // origin's OX-written chain on `zfs create` and oops in
        // `dbuf_write` (`module/zfs/dbuf.c:5411`).
        if self.layout == DslLayout::New {
            // C shares ONE data-objset per chain (C `dsl_dataset.c`: a
            // snapshot copies its head's `ds_bp`, a clone copies its origin's;
            // only a fresh head allocates one — C `dmu_objset_create`), so
            // group the HOLE datasets by the head that owns their objset
            // (`objset_owner`), wire that head to a single root, and point
            // every member (snapshot / clone) at the same `bp`. The pool's
            // `$ORIGIN` origin datasets stay HOLE (their owner is one of
            // them — see [`Self::objset_owner`]).
            let holes: Vec<u64> = self
                .datasets
                .iter()
                .filter(|(_, ds)| ds.ds.ds_bp == BlkPtrRaw::ZERO)
                .map(|(dsobj, _)| *dsobj)
                .collect();
            let mut chains: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
            for dsobj in holes {
                let head = self.objset_owner(dsobj).map_err(|e| e)?;
                chains.entry(head).or_default().push(dsobj);
            }
            for (head, members) in chains {
                if self.origin_datasets.contains(&head) {
                    continue;
                }
                let head_bp = self.datasets.get(&head).ok_or(Error::Corrupt)?.ds.ds_bp;
                let bp = if head_bp == BlkPtrRaw::ZERO {
                    self.wire_dataset_data_root(head, txg).map_err(|e| e)?
                } else {
                    BlkPtr::from_raw(head_bp)
                };
                for member in members {
                    if member != head {
                        self.wire_dataset_bp(member, txg, bp).map_err(|e| e)?;
                    }
                }
            }
            // K9 item 4 (B→A persistence) + item 3 (A→B import): the
            // C-model pool's space allocator lives only in the space-map
            // objects, and the durable C-MOS (which the import reads) is
            // the *packed* dnode array — so the two must be reconciled:
            //
            //   map pass → pack → map pass → … until the maps are stable.
            //
            // The map pass may create objects (first sync) and may write
            // bodies after the pack (capturing the pack's own
            // allocations — C `vdev_sync` runs `space_map_sync` after all
            // `dmu`/`dsl` work, exactly this order). A pack that runs
            // before a map write copies stale dnode records into the
            // array (the packed slot's blkptr checksum no longer verifies
            // — the import's `BadChecksum`), so the pack re-runs after the
            // last write. Once a map pass writes nothing, the last pack
            // holds the final records and the loop ends. Each pack after
            // the first allocates nothing (recorded offsets are reused),
            // so the sequence converges; the guard is the runaway brake.
            let mut guard = 0;
            loop {
                guard += 1;
                // G3.1: the dirty datasets' data-objsets are re-packed
                // **before** the space-map pass — their fresh allocations (a
                // C block too small to rewrite in place) must land in this
                // pass's maps, and a re-wired `ds_bp` (mos_dirty) must be
                // packed into the MOS array in the same pass. A failed pack
                // leaves the flag for the next sync (the loop aborts on the
                // error).
                let data_dirty: Vec<u64> = self.data_dirty.iter().copied().collect();
                for dsobj in &data_dirty {
                    self.assemble_data_root(*dsobj, txg).map_err(|e| e)?;
                }
                let (added, wrote) = self.sync_space_maps(txg).map_err(|e| e)?;
                // The `com.delphix:spacemap_histogram` refcount must equal the
                // pool's live space-map count (C's net-alloc counter — see
                // [`Self::update_spacemap_refcount`]). The create path stamps a
                // geometry-independent table constant; re-stamp the live count
                // now that this pass's maps have settled. A changed stamp raises
                // `mos_dirty`, so the repack below carries the rewritten dnode
                // record into the C-visible array.
                self.update_spacemap_refcount(txg)?;
                if self.mos_dirty || added || wrote || !data_dirty.is_empty() {
                    self.assemble_mos_root(txg).map_err(|e| e)?;
                } else {
                    break;
                }
                if guard >= 4 {
                    return Err(Error::Internal);
                }
            }
        } else {
            // A legacy pool has no `c_space`; the call is a no-op, but keep
            // it so the space-map path is exercised identically everywhere.
            self.sync_space_maps(txg)?;
        }

        // Commit the durable state (the ZIL step above may have advanced
        // the allocator; the refresh just wrote new blocks) before the
        // labels — the crash-consistent order (data first, identity last).
        self.persist_superblock(txg).map_err(|e| e)?;

        self.dirty_space = 0;
        self.last_sync_txg = txg;
        Ok(())
    }

    /// The open/mount path's ZIL step (C `zil_reset` / `zil_replay` at
    /// `zfs_mount` / `zvol_open`): per dataset, replay the pending
    /// intent-log records through the dataset's installed
    /// [`Replay`](crate::zil::Replay) vector (the consumer seam — C
    /// `zl_replayfunc`) and crash-clean, freeing the replayed blocks back to
    /// the pool and resetting the header to a clean state. The datasets
    /// whose header changed are persisted. A fresh dataset (hole log, no
    /// `ZIL_REPLAY_NEEDED`) is a no-op.
    ///
    /// The pool's open path ([`Self::open`]) deliberately does **not** call
    /// this — C re-plays the ZIL at the consumer's mount (`zfs_mount`,
    /// `zvol_open`), where the replay vector is installed, not at pool open.
    ///
    /// Re-flush the C-model space maps + re-pack the C-visible MOS root,
    /// converging to the same fixed point the [`Self::sync`] loop reaches.
    ///
    /// **Why this exists (C parity, `spa_sync_iterate_to_convergence`,
    /// spa.c:10773-10806):** C's order per convergence pass is
    /// `spa_sync_aux_dev` (the spares / l2cache MOS nvlist — its **data
    /// block is allocated here**) → `dsl_pool_sync` → **`spa_flush_metaslabs`**
    /// (the space-map sync). The space maps are therefore written *after*
    /// the aux object's block is allocated, so the durable map records that
    /// allocation. The older oxide ordering flushed the maps *inside*
    /// `dsl.sync` and only then allocated the aux block (re-packing the
    /// dnode array via `assemble_mos_root` but **not** re-flushing the maps)
    /// — leaving a pool whose aux object's blkptr pointed at a unit its own
    /// space map still marked FREE. A C `zpool import` of such a pool loaded
    /// the map (unit = free), then its first sync allocated/freed that unit
    /// and collided with the aux object's real block in `ms_allocatable`
    /// (`zfs_range_tree_add_impl` overlap panic, `metaslab_sync_done`).
    ///
    /// This method is the `spa_flush_metaslabs` that must run **after** the
    /// aux allocation: it re-runs the space-map pass (now seeing the aux
    /// block's allocation in the in-memory group) and re-packs the C-visible
    /// root if the maps moved. Idempotent — a no-op when the maps are
    /// already stable. Called by the `Spa::sync` aux path between
    /// `sync_aux_*` and the label sync.
    ///
    /// # Errors
    ///
    /// - [`Error::Internal`] — the maps do not reach a fixed point within
    ///   the guard (a runaway map);
    /// - the MOS write error.
    pub fn flush_space_maps(&mut self, txg: Txg) -> OxideResult<()> {
        let Some(_space) = self.sb.c_space.as_ref() else {
            // A legacy (non-C-model) pool has no metaslab maps; the aux
            // block went to the legacy bump allocator, so there is nothing
            // to re-flush (C `spa_flush_metaslabs` is a no-op there too).
            return Ok(());
        };
        let mut guard = 0;
        loop {
            guard += 1;
            let (added, wrote) = self.sync_space_maps(txg)?;
            self.update_spacemap_refcount(txg)?;
            if self.mos_dirty || added || wrote {
                self.assemble_mos_root(txg)?;
            } else {
                break;
            }
            if guard >= 4 {
                return Err(Error::Internal);
            }
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Propagates the replay vector's errors (a failed replay aborts the
    /// open).
    pub fn reset_zils(&mut self, txg: Txg) -> OxideResult<()> {
        let mut changed: Vec<u64> = Vec::new();
        for (dsobj, ds) in self.datasets.iter_mut() {
            let before = ds.zil.lock().header;
            ds.zil_reset(&mut *self.sb, &self.exec)?;
            if ds.zil.lock().header != before {
                changed.push(*dsobj);
            }
        }
        for dsobj in changed {
            self.write_dataset(dsobj, txg)?;
        }
        Ok(())
    }

    // -- space accounting (C `dsl_pool_space_*`) ----------------------------
}
