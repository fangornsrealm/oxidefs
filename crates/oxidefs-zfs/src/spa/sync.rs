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

        // 1.5 The txg sync callbacks registered for this txg run during
        //     sync, before the identity (config/uberblock) is committed.
        self.txg.lock().run_sync_callbacks();

        // K7-6: drive the active scan (C `spa_sync` order: scan check →
        // data sync → scan sync → config sync). No-op when no scan is in
        // progress (the hook must be transparent to existing callers); each
        // block dispatches to its top's repair semantics (mirror copy vs
        // RAID-Z combrec) and a repaired block's bad legs fold into the
        // owning leaf vdevs' checksum stat (C `vs_checksum`).
        if let Some(active) = self.scan.as_mut() {
            if active.scan.state() == DslScanState::Scanning {
                let remaining = &active.blocks[active.cursor..];
                if !remaining.is_empty() {
                    for (bm, bp) in remaining {
                        let (_, bad) = super::scan::scan_block_step(
                            &active.tops,
                            active.base,
                            active.txg,
                            *bm,
                            bp,
                            &mut active.scan,
                        );
                        if let Some((t, legs)) = bad {
                            for &leg in &legs {
                                if let Some(vi) = active.leaf_vdevs.get(t).and_then(|v| v.get(leg))
                                {
                                    self.vdevs[*vi as usize].stats.lock().checksum_errors += 1;
                                }
                            }
                        }
                    }
                    active.cursor = active.blocks.len();
                }
                active.scan.finish();
                active
                    .scan
                    .set_end_time(time.wallclock_ns() / NANOS_PER_SEC);
            }
        }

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
        // `spa_sync`'s rootbp update).
        if let Some(root) = self.dsl.last_mos_root() {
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
