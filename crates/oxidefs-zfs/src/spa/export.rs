// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool export / destroy (C `spa_export` / `spa_destroy`).

use super::*;

impl Spa {
    /// Export the pool (C `spa_export` → `spa_export_common` → the final
    /// `spa_unload` label sync): commit the data layers for the current
    /// txg (C `txg_wait_synced`), write the config labels with
    /// `state = POOL_STATE_EXPORTED` (C `spa_unload` → `vdev_config_sync`),
    /// and close every vdev (C `spa_close`).
    ///
    /// **C invariant (export/label pair consistency).** C writes the config
    /// and the uberblock as a pair at the *same* txg (`vdev_config_sync`:
    /// `spa_config_generate(spa, vd, txg)` + `uberblock_update(ub, rvd,
    /// txg)`). C's import (`vdev_validate` → `vdev_label_read_config(vd,
    /// ub_txg)`) discards every label whose `txg` exceeds the selected
    /// uberblock's `ub_txg` — "label discarded as txg is too large" →
    /// `VDEV_STATE_CANT_OPEN` → `ENXIO` ("one or more devices is currently
    /// unavailable"). So the committed txg is stamped on the uberblock
    /// here, exactly as [`Self::sync`] does — leaving `ub_txg` at the
    /// imported value while the config carries `current_txg` is what made
    /// C unable to import an OX-exported pool.
    ///
    /// `force` mirrors C's `zc_cookie`: in the reference it only overrides
    /// the active-shared-spare refusal — spares are outside the MVP surface,
    /// so it is accepted and ignored.
    ///
    /// A second export is refused ([`Error::NotPermitted`] — C
    /// `spa_lookup`'s ENOENT once the namespace entry is dropped).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open (re-export);
    /// - the mapped ZIO error on a label write.
    pub fn export(&mut self, force: bool, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let _ = force; // C: overrides the active-shared-spare check (no spares here)

        // 1. Commit the data layers for the current txg (C `spa_sync`:
        //    `dsl_pool_sync` + the sync callbacks), with no new txg.
        let txg_number = self.txg.lock().current_txg();
        self.txg.lock().begin_sync();
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));
        self.txg.lock().run_sync_callbacks();

        // C ordering (same as [`Self::sync`]): a failed data commit never
        // publishes the label / uberblock — abort before the label sync.
        // Publishing the EXPORTED state on labels whose data layer did not
        // commit overwrites the last valid labels and trashes the pool's
        // identity (live evidence: after one failed multi-top z2ox export,
        // neither C nor oxide could import the legs again).
        if let Err(e) = dsl_result {
            self.txg.lock().complete_sync();
            return Err(e);
        }

        // 2. The label sync with the EXPORTED state (C `spa_unload` →
        //    `vdev_config_sync`): the config and the uberblock go out as a
        //    pair at the committed txg (see the C-invariant note above),
        //    mirroring [`Self::sync`]'s `ub.update`.
        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );
        // K4: same `ub_rootbp` refresh as the sync path — a dataset created
        // since the last label write must be C-visible at export.
        if let Some(root) = self.dsl.last_mos_root() {
            ub.ub_rootbp
                .copy_from_slice(&blkptr_raw_to_bytes(&root.to_raw()));
        }
        // Head `guid` = the leg's own guid per label (C `spa_config_generate`).
        let labels_result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = &self.devices[i] {
                    let config = vdev_config_generate(
                        &self.vdevs,
                        &self.name,
                        self.guid,
                        txg_number,
                        POOL_STATE_EXPORTED,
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

        // 3. Close children before parents (C `spa_close`).
        self.close_vdevs()?;

        self.state = SpaState::Closed;
        labels_result
    }

    /// Close every vdev, children before parents (C `spa_close`).
    pub(super) fn close_vdevs(&mut self) -> OxideResult<()> {
        for i in (0..self.vdevs.len()).rev() {
            vdev_close(&self.vdevs[i])?;
        }
        Ok(())
    }

    /// Destroy the pool (C `spa_destroy` → `spa_destroy_state` → the final
    /// sync): reclaim the non-root datasets when `force`
    /// (C `zpool destroy -f`), clear the labels of every leaf, and close.
    ///
    /// Unlike [`Self::export`], the label clear is the **final** step
    /// (C `spa_destroy` wipes the labels after its last sync — the pool
    /// is gone, so no `POOL_STATE_EXPORTED` state is written).
    ///
    /// Without `force`, a pool with non-root datasets is refused (C
    /// `zpool destroy` → EBUSY, “must use -f because dataset … exists”).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::TemporarilyUnavailable`] — non-root datasets remain and
    ///   `force` is false (EBUSY, C “use `-f`”);
    /// - the mapped ZIO error on a label clear.
    pub fn destroy(&mut self, force: bool) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // A "user" dataset is one named under the pool (`{pool}/...`): the
        // `$ORIGIN` specials (and the root itself) are not, so a fresh
        // C-importable pool (K2a Step 2) destroys cleanly without `-f`.
        // The prefix comes from the data layer's (original) name — a
        // rename import keeps the on-disk identity (K3).
        let prefix = format!("{}/", self.dsl.name());
        let has_datasets = self
            .dsl
            .datasets()
            .values()
            .any(|d| d.name.starts_with(&prefix));
        if has_datasets && !force {
            return Err(Error::TemporarilyUnavailable); // C: EBUSY, use -f
        }

        if force && has_datasets {
            // C `zpool destroy -f`: reclaim the top-level children (their
            // descendants ride along recursively), at the current txg. A
            // top-level child's `dd_parent_obj` is the root's **dir** object
            // (C convention; the OLD layout's root has no dir, so fall back
            // to the dsobj — matching the OLD-layout child link).
            let txg_number = self.txg.lock().current_txg();
            let root_dsobj = self.dsl.root_dsobj();
            let root_target = self
                .dsl
                .dataset(root_dsobj)
                .map(|d| d.ds.ds_dir_obj)
                .filter(|&t| t != 0)
                .unwrap_or(root_dsobj);
            let children: Vec<String> = self
                .dsl
                .datasets()
                .values()
                .filter(|d| d.name.starts_with(&prefix) && d.dd.dd_parent_obj == root_target)
                .map(|d| d.name.clone())
                .collect();
            for name in children {
                self.dsl
                    .destroy_dataset(&name, Txg::from_u64(txg_number), true, false)?;
            }
        }

        // The final sync (C `spa_destroy`'s `spa_sync`): commit the
        // queued reclaim tasks — no label sync (the labels are cleared
        // next, last).
        let txg_number = self.txg.lock().current_txg();
        self.txg.lock().begin_sync();
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));
        self.txg.lock().run_sync_callbacks();
        self.txg.lock().complete_sync();

        // Clear the leaf labels (C `vdev_label_init(..., VDEV_LABEL_REMOVE)`
        // ends with unlabelled devices) — the final step, after which the
        // pool no longer exists on these devices.
        for i in 0..self.vdevs.len() {
            if let Some(dev) = &self.devices[i] {
                vdev_label_clear(dev.as_ref(), self.psizes[i]).map_err(zio_err)?;
            }
        }

        self.close_vdevs()?;
        self.state = SpaState::Closed;
        dsl_result
    }
}
