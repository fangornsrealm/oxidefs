// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool sync / freeze (C `spa_sync`).

use super::*;

impl Spa {
    /// Sync the pool: commit the data layers, then write config +
    /// uberblock for the current txg (C `spa_sync`: `dsl_pool_sync` →
    /// `vdev_config_sync` — the data first, the identity last; PLAN §7.4).
    pub fn sync(&mut self, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // C parity: a synced txg is retired, so a fresh one is opened here
        // (a second `sync` under one import must take a new txg → a new
        // uberblock ring slot, not clobber the previous sync's fallback).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.txg.lock().begin_sync();

        // 1. The data layers (C `spa_sync` → `dsl_pool_sync`): run the
        //    queued sync tasks over the MOS.
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));

        // 1.7 C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the spares — the MOS `spares` object (C
        // `DMU_POOL_SPARES`, a `PACKED_NVLIST` named in the pool dir) is a
        // **separate** pool-dir entry, not part of the vdev-tree config.
        // Commit it before the label sync so a crash never leaves a pool
        // whose labels point at a C-MOS that lacks the spares entry (C's
        // order: `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit).
        // 1.7 C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the spares — the MOS `spares` object (C
        // `DMU_POOL_SPARES`, a `PACKED_NVLIST` named in the pool dir) is a
        // **separate** pool-dir entry, not part of the vdev-tree config.
        // Commit it before the label sync so a crash never leaves a pool
        // whose labels point at a C-MOS that lacks the spares entry (C's
        // order: `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit). The
        // spare object's dnode record changed after the last pack — re-pack
        // the C-visible MOS array (the same contract as
        // `rewrite_mos_config` / `commit_mos_config`); the fresh root bp
        // refreshes `ub.ub_rootbp` below.
        let spare_root: Option<crate::io::blkptr::BlkPtr> = if !self.spares.is_empty() {
            let spares = self
                .spares
                .iter()
                .map(|s| (s.path.clone(), s.guid))
                .collect::<Vec<_>>();
            self.dsl.sync_aux_spares(&spares, Txg::from_u64(txg_number))?;
            match self.dsl.assemble_mos_root(Txg::from_u64(txg_number)) {
                Ok(b) => Some(b),
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        // 1.7b C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the L2ARC (cache) vdevs — the MOS
        // `l2cache` object (C `DMU_POOL_L2CACHE`, a `PACKED_NVLIST` named
        // in the pool dir) is a **separate** pool-dir entry, exactly like
        // the spares object, committed before the label sync (C's order:
        // `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit). When
        // **both** spares and a cache are present the l2cache object is
        // allocated *after* the spares object, so its `assemble_mos_root`
        // is the freshest root and takes precedence in the `ub.ub_rootbp`
        // choice below (it `or`s the spares root, mirroring C's
        // `spa_sync_aux_dev` convergence — the last pack wins).
        let l2cache_root: Option<crate::io::blkptr::BlkPtr> = if !self.l2cache.is_empty() {
            let caches = self
                .l2cache
                .iter()
                .map(|c| (c.path.clone(), c.guid, c.ashift, c.kind.name()))
                .collect::<Vec<_>>();
            self.dsl.sync_aux_l2cache(&caches, Txg::from_u64(txg_number))?;
            Some(self.dsl.assemble_mos_root(Txg::from_u64(txg_number))?)
        } else {
            None
        };

        // 1.7c C `spa_flush_metaslabs` (spa.c:10806) runs in the convergence
        // loop **after** `spa_sync_aux_dev` — the space maps are flushed
        // *after* the aux (spare/l2cache) MOS nvlist's data block is
        // allocated, so the durable map records that allocation. The older
        // oxide ordering flushed the maps inside `dsl.sync` (line 23) and
        // only then allocated the aux block, leaving the on-disk space map
        // inconsistent with the aux object's blkptr. A C `zpool import` of
        // such a pool loaded the stale map (the aux block's unit = free),
        // then its first sync allocated/freed that unit and collided with
        // the aux object's real block in `ms_allocatable` (the
        // `zfs_range_tree_add_impl` overlap panic in `metaslab_sync_done`).
        // Re-flush the space maps now (a no-op when nothing changed): this
        // is the C `spa_flush_metaslabs` that must run after the aux alloc.
        if !self.spares.is_empty() || !self.l2cache.is_empty() {
            self.dsl.flush_space_maps(Txg::from_u64(txg_number))?;
        }

        // 1.5 The txg sync callbacks registered for this txg run during
        //     sync, before the identity (config/uberblock) is committed.
        self.txg.lock().run_sync_callbacks();

        // K7-6 / K7-2: drive the active scan (C `spa_sync` order: scan check
        // → data sync → scan sync → config sync). No-op when no scan is in
        // progress (the hook must be transparent to existing callers). A
        // RESILVER advances one bounded slice per sync (the `replacing`
        // window observable across syncs) and settles the `replacing` node
        // on the completing slice; a SCRUB processes the remaining blocks
        // (the K7-6 single-slice completion).
        self.drive_active_scan(time)?;

        // 2. The label config sync (C `vdev_config_sync`). The head
        // `guid` of each leg's label is **that leg's own guid** (C
        // `spa_config_generate`: `guid = vd->vdev_guid` for the vdev being
        // labelled), so the config is generated per leaf.
        //
        // C ordering (`spa_sync`: `dsl_pool_sync` **before**
        // `vdev_config_sync` — a failed data commit never publishes the
        // label / uberblock): abort before the label sync. Publishing a new
        // txg on labels whose data layer did not commit makes the next open
        // pick the higher-txg label and read a missing commit — and a
        // failed export would overwrite the last valid labels, trashing the
        // pool's identity (live evidence: after one failed multi-top z2ox
        // export, neither C nor oxide could import the legs again).
        if let Err(e) = dsl_result {
            self.txg.lock().complete_sync();
            return Err(e);
        }
        // K7-2 re-import safety (C's mirror invariant: every leg is a full
        // replica at a sync boundary — C writes each block to all legs).
        // The fan-out executor's leg list is frozen at create / import, so
        // during an in-progress RESILVER window the non-fan-out legs (a
        // mirror-leg survivor, a fresh leg) still carry pre-window data
        // while their labels already point at this sync's `ub_rootbp` — a
        // re-import reading from them would be `Corrupt` (a top attach
        // survives only because its old leg leads the config order). Converge
        // every current leg to the fan-out source's data region at the
        // boundary (an over-copy — the RESILVER's slices and the settle's
        // catch-up copy the same bytes; idempotent). No-op once the window
        // has settled (the `replacing` node is gone).
        if self.has_replacing_node() {
            if let Err(e) = self.catch_up_unreached_legs(None) {
                self.txg.lock().complete_sync();
                return Err(e);
            }
        }
        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );
        // K4: the DSL sync may have re-assembled the C-visible MOS (a new
        // dataset's `ds_bp` wiring + the re-packed dnode array) — refresh
        // `ub_rootbp` so the labels C reads point at the new root (C
        // `spa_sync`'s rootbp update). `last_mos_root` is the **freshest**
        // pack: the 1.7c `flush_space_maps` (which re-packs after the aux
        // block is recorded in the maps) runs *after* `l2cache_root` /
        // `spare_root` were captured, and its `assemble_mos_root` updates
        // `last_mos_root` (reusing the K4-stable array offsets). Prefer it,
        // falling back to the captured aux roots if the flush was a no-op
        // and `last_mos_root` is somehow stale.
        let root = self
            .dsl
            .last_mos_root()
            .or(l2cache_root)
            .or(spare_root);
        if let Some(root) = root {
            ub.ub_rootbp
                .copy_from_slice(&blkptr_raw_to_bytes(&root.to_raw()));
        }

        let labels_result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = &self.devices[i] {
                    let config = vdev_config_generate(
                        &self.vdevs,
                        &self.name,
                        self.guid,
                        txg_number,
                        POOL_STATE_ACTIVE,
                        self.create_txg,
                        self.dsl.metaslab_array_obj(),
                        self.vdevs[i].guid,
                        false,
                    );
                    vdev_config_sync(
                        dev.as_ref(),
                        self.psizes[i],
                        self.vdevs[i].ashift(),
                        &config,
                        &ub,
                    )
                    .map_err(zio_err)?;
                }
            }
            Ok(())
        })();

        self.txg.lock().complete_sync();
        self.uberblock = Some(ub);
        labels_result
    }

    /// Freeze the pool after an unrecoverable error (the **freeze-and-stop**
    /// requirement):
    ///
    /// 1. **Flush** — while the pool is still open, [`Self::sync`] the
    ///    current txg so the pool's last correct state is durable (the C
    ///    freeze path also syncs before stopping: data first, state last).
    ///    A flush failure is logged conclusively but does **not** abort the
    ///    freeze — the freeze must always complete.
    /// 2. **Stop** — transition to [`SpaState::Closed`]. Every subsequent
    ///    operation on this pool (`sync`, `vdev_add`, `vdev_attach`,
    ///    `export`, `destroy`, and all I/O routed through this `Spa`) is
    ///    refused by its `state != Open` guard with [`Error::NotPermitted`].
    /// 3. **Log** — emit a conclusive `log::error!` naming the pool, the
    ///    last committed txg, and the reason, so the system log
    ///    distinguishes "catastrophic failure" from "clean unmount".
    ///
    /// A frozen pool holds its last correct state: in memory (this `Spa`
    /// refuses further mutation) and on disk (the labels and uberblock from
    /// the final sync remain valid; after a reboot the operator can inspect
    /// and decide how to proceed). This mirrors C ZFS's frozen pool, which
    /// likewise stops I/O rather than destroying anything.
    ///
    /// # Idempotence
    ///
    /// Freezing a pool that is already closed is a logged no-op.
    ///
    /// # Errors
    ///
    /// This method always returns `Ok(())`: it is a safety action and must
    /// never fail. Only the flush may fail, and that is reported through
    /// the conclusive log (the state transition itself is in-memory).
    pub fn freeze(&mut self, time: &dyn TimeSource, reason: &str) -> OxideResult<()> {
        let last_txg = self.txg.lock().current_txg();

        if self.state != SpaState::Open {
            // Already stopped (exported, destroyed, or frozen earlier):
            // the state is final either way — record it and be done.
            log::error!(
                "spa: FATAL — pool '{}' already closed; freeze (txg {last_txg}) recorded: {reason}",
                self.name
            );
            return Ok(());
        }

        // 1. Flush the last correct state. A failure here means the on-disk
        //    state may lag the in-memory one — conclusive, but the stop
        //    (step 2) is what protects the pool; proceed with it.
        if let Err(e) = self.sync(time) {
            log::error!(
                "spa: FATAL — pool '{}': final flush failed at txg {last_txg}: {e}; freezing anyway",
                self.name
            );
        }

        // 2. Stop: refuse all further mutation / I/O (the `state` guards).
        self.state = SpaState::Closed;

        // 3. The conclusive message (requirement: "a conclusive message in
        //    the system log").
        log::error!(
            "spa: FATAL — freezing pool '{}' at txg {last_txg}: {reason}; \
             all further I/O on this pool will be refused",
            self.name
        );
        Ok(())
    }
}
