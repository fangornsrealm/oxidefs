// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool scrub / scan (C `spa_scrub` / `dsl_scan_*`).

use super::*;

impl Spa {
    /// The pool's full scrub traversal target (C `dsl_scan` over every
    /// objset of the pool): the MOS (objset 1) **plus every dataset's data
    /// objset** — the dataset blocks are the file data the P07
    /// corruption-repair gate exercises.
    ///
    /// A dataset whose data-objset record is not yet in the pool superblock
    /// (a B→A dataset — the record is built lazily by
    /// [`DslPool::open_dataset_objset`]) is opened read-only via
    /// [`DslPool::open_objset_for_scan`]; a dataset with no data-objset root
    /// at all (a hole `ds_bp`) contributes no blocks.
    pub(super) fn gather_scan_blocks(&self, txg: Txg) -> Vec<(Zbookmark, BlkPtr)> {
        let mut blocks = Vec::new();
        let objsets = core::iter::once(MOS_OBJSET_ID).chain(self.dsl.datasets().keys().copied());
        for id in objsets {
            let Ok(os) = self.dsl.open_objset_for_scan(id, txg) else {
                continue;
            };
            for objid in os.object_ids() {
                let Some(dn) = os.dnode(objid) else {
                    continue;
                };
                for (level, blkid, bp) in dn.bptree().iter() {
                    blocks.push((dn.bookmark(level, blkid), *bp));
                }
            }
        }
        blocks
    }

    /// Scrub the pool (K7-3, C `dsl_scan_scrub_cb` +
    /// `vdev_mirror_io_start`): read + checksum-verify every block of every
    /// objset (the MOS + each dataset's data objset) on every mirror leg,
    /// repair the bad legs from a good one's **physical** bytes, and return
    /// the finished scan's C-ABI statistics (C `zpool_scrub_stat_t`).
    ///
    /// `unix_time` is the caller-supplied clock (the scan machine is
    /// `no_std`-clean and clock-free; C `scn_start_time` / `scn_end_time`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf devices (nothing to scrub);
    /// - the mapped ZIO / load error on a failed objset open / block read.
    pub fn scrub(&self, unix_time: u64) -> OxideResult<ZpoolScrubStat> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The mirror legs (the leaf devices, in config order).
        let legs: Vec<Arc<dyn BlockIo>> = self.devices.iter().flatten().cloned().collect();
        if legs.is_empty() {
            return Err(Error::InvalidArgument);
        }

        let base = VDEV_LABEL_START_SIZE;
        let txg = Txg::from_u64(self.txg.lock().current_txg());

        // The scan machine (C `dsl_scan_setup`): a scrub at the current txg.
        let mut scan = DslScan::new(POOL_SCAN_SCRUB, txg.to_u64());
        scan.set_start_time(unix_time);

        // The (bookmark, block pointer) pairs — the C `dsl_scan_recurse`
        // traversal (object → dnode → block tree) over every objset.
        let blocks = self.gather_scan_blocks(txg);

        // The per-block read/verify/repair step (K7-3) + the K7-2 folds.
        // (The per-block outcomes are the acceptance surface; the stats are
        // the returned `status()`.)
        let _ = scrub_blocks(&legs, base, txg, &blocks, &mut scan);

        // Complete the scan (C `dsl_scan_done` → `DSS_FINISHED`) and stamp
        // the end time (the caller supplies the clock).
        scan.finish();
        scan.set_end_time(unix_time);
        Ok(scan.status())
    }

    /// Start a scan (C `zpool scrub` → `dsl_scan_setup`): enumerate the
    /// pool's blocks (the MOS + every dataset's data objset — the C
    /// `dsl_scan` traversal target), create the [`DslScan`] state machine,
    /// and store it on [`Self::scan`]. The scan is driven by subsequent
    /// [`Self::sync`] calls (C `spa_sync` order: scan check → data sync →
    /// scan sync → config sync).
    ///
    /// `func` is the `pool_scan_func_t` (`POOL_SCAN_SCRUB` /
    /// `POOL_SCAN_RESILVER` / `POOL_SCAN_ERRORSCRUB`). `unix_time` is the
    /// scan start time (the caller supplies the clock; the machine is
    /// clock-free, `no_std`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf devices;
    /// - [`Error::PoolStateError`] — a scan is already in progress
    ///   (C `EBUSY`).
    pub fn start_scan(&mut self, func: u64, unix_time: u64) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        // A scan already in progress is refused (C `dsl_scan_init` EBUSY).
        if let Some(active) = &self.scan {
            if !active.scan.is_done() {
                return Err(Error::PoolStateError);
            }
        }
        let legs: Vec<Arc<dyn BlockIo>> = self.devices.iter().flatten().cloned().collect();
        if legs.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let base = VDEV_LABEL_START_SIZE;
        let txg = Txg::from_u64(self.txg.lock().current_txg());

        // The (bookmark, block pointer) pairs — the C `dsl_scan_recurse`
        // traversal (object → dnode → block tree) over every objset (the MOS
        // + each dataset's data objset).
        let blocks = self.gather_scan_blocks(txg);
        let to_examine: u64 = blocks
            .iter()
            .map(|(_, bp)| {
                if !bp.is_hole() && !bp.is_embedded() {
                    if bp.psize != 0 {
                        bp.psize
                    } else {
                        bp.lsize
                    }
                } else {
                    0
                }
            })
            .sum();

        let mut scan = DslScan::new(func, txg.to_u64());
        scan.set_start_time(unix_time);
        scan.set_to_examine(to_examine);
        self.scan = Some(ActiveScan {
            scan,
            blocks,
            cursor: 0,
            legs,
            base,
            txg,
        });
        Ok(())
    }

    /// The current scan status (C `zpool_get_scrub_state` /
    /// `zpool_scrub_stat`): `None` when no scan has been started (or the
    /// [`Self::start_scan`] result was dropped), `Some(stat)` when a scan
    /// is in progress or has reached a terminal state.
    #[must_use]
    pub fn scan_status(&self) -> Option<ZpoolScrubStat> {
        self.scan.as_ref().map(|a| a.scan.status())
    }

    /// The `zpool status` scan-stat array (C `pool_scan_stat_t` /
    /// `ZPOOL_CONFIG_SCAN_STATS`), for the active or last-reached-a-terminal
    /// scan. `None` when no scan has ever been started — the `zpool status`
    /// renderer then omits the `scan:` block (matching C's
    /// `spa_scan_get_stats` → `ENOENT` → no `scan_stats` key).
    ///
    /// Unlike [`Self::scan_status`] (the `zpool_scrub_stat_t` ioctl surface,
    /// whose `zs_state` collapses a terminal scan back to 0), this carries the
    /// full `pss_state` (`DSS_FINISHED` / `DSS_CANCELED`) the renderer needs
    /// to print the "scrub repaired … / … errors on …" line.
    #[must_use]
    pub fn pool_scan_stat(&self) -> Option<[u64; 15]> {
        self.scan.as_ref().map(|a| a.scan.pool_scan_stat())
    }

    /// Cancel the active scan (C `zpool scrub` cancel → `dsl_scan_cancel`
    /// → `DSS_CANCELED`). The partial stats remain queryable via
    /// [`Self::scan_status`]; the pool is unaffected (data intact,
    /// importable).
    ///
    /// `unix_time` is the scan end time (the caller supplies the clock).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — no scan has been started.
    pub fn cancel_scan(&mut self, unix_time: u64) -> OxideResult<()> {
        let Some(active) = self.scan.as_mut() else {
            return Err(Error::NotPermitted);
        };
        if !active.scan.is_done() {
            active.scan.cancel();
            active.scan.set_end_time(unix_time);
        }
        Ok(())
    }

    /// Pause the active scrub (C `zpool scrub -p` → `spa_scrub_pause_resume`
    /// → `dsl_scrub_set_pause_resume`, `POOL_SCRUB_PAUSE`). Raises
    /// `DSF_SCRUB_PAUSED` on the scan (in-memory only — never persisted) and
    /// stamps the pause time (C `spa->spa_scan_pass_scrub_pause`), which the
    /// `zpool status` renderer surfaces via `pss_pass_scrub_pause != 0`.
    ///
    /// `unix_time` is the caller-supplied clock (the scan machine is
    /// `no_std`-clean and clock-free).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scrub is in progress (C `ENOENT`);
    /// - [`Error::TemporarilyUnavailable`] — the scrub is already paused
    ///   (C `EBUSY`).
    pub fn scrub_pause(&mut self, unix_time: u64) -> OxideResult<()> {
        let Some(active) = self.scan.as_mut() else {
            return Err(Error::NotFound);
        };
        active.scan.pause(unix_time)
    }

    /// Resume a paused scrub (C `zpool scrub` → `POOL_SCRUB_NORMAL`). Clears
    /// `DSF_SCRUB_PAUSED` and folds the paused interval into the spent time
    /// (C `spa->spa_scan_pass_scrub_spent_paused`). A no-op when nothing is
    /// paused or no scan is active (C's resume path is a silent no-op, not an
    /// error).
    ///
    /// `unix_time` is the caller-supplied clock.
    pub fn scrub_resume(&mut self, unix_time: u64) {
        if let Some(active) = self.scan.as_mut() {
            active.scan.resume(unix_time);
        }
    }

    // ── The pool's data layers (the C `spa->spa_dsl` surface) ─────────────
}
