// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool scrub / scan (C `spa_scrub` / `dsl_scan_*`).

use super::*;

/// The per-block scrub dispatch (C `dsl_scan_scrub_cb` picks the repair
/// hook on the top's vdev kind): the block's DVA `vdev` (the top's 0-based
/// child index in the root — the [`super::PoolExecutor::legs_for`] routing;
/// a DVA-less block falls back to top 0) selects the top, and that top's
/// repair semantics run — the mirror per-leg copy or the RAID-Z combrec
/// write-back.
///
/// Returns the outcome plus, when a repair landed, `Some((top, legs))` —
/// the top's index and the legs that carried the bad copy — so the caller
/// can fold the checksum increment into the owning leaf vdevs (C
/// `vdev_handle_error`'s per-leaf `vs_checksum`).
pub(crate) fn scan_block_step(
    tops: &[ScanTop],
    base: u64,
    txg: Txg,
    bm: Zbookmark,
    bp: &BlkPtr,
    scan: &mut DslScan,
) -> (ScrubBlockOutcome, Option<(usize, Vec<usize>)>) {
    let vdev = if bp.blk_dva[0].is_empty() {
        0
    } else {
        bp.blk_dva[0].vdev
    };
    let Some((i, top)) = tops.get(vdev as usize).map(|t| (vdev as usize, t)) else {
        // A block naming a top this pool does not model (C
        // `vdev_lookup_top` -> NULL -> EIO): an error, no repair.
        let psize = if bp.is_hole() || bp.is_embedded() {
            0
        } else if bp.psize != 0 {
            bp.psize
        } else {
            bp.lsize
        };
        scan.record_error();
        scan.visit(bm, psize, false);
        return (ScrubBlockOutcome::Unrecoverable, None);
    };
    match top {
        ScanTop::Mirror { legs } => (scrub_block(legs, base, txg, bm, bp, scan), None),
        ScanTop::Raidz { exec } => {
            let (outcome, bad) = scrub_block_raidz(exec, txg, bm, bp, scan);
            (outcome, if bad.is_empty() { None } else { Some((i, bad)) })
        }
        ScanTop::Draid { exec } => {
            let (outcome, bad) = crate::dsl::scrub::scrub_block_draid(exec, txg, bm, bp, scan);
            (outcome, if bad.is_empty() { None } else { Some((i, bad)) })
        }
    }
}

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
                    blocks.push((dn.bookmark(level, blkid), bp));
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

        // The pool's tops (per-top repair semantics — the mirror per-leg
        // copy or the RAID-Z combrec write-back); nothing to scrub when no
        // top has a leaf device.
        let (tops, leaf_vdevs) = self.build_scan_tops();
        let total_legs: usize = tops
            .iter()
            .map(|t| match t {
                ScanTop::Mirror { legs } => legs.len(),
                ScanTop::Raidz { exec } => exec.leaves().len(),
                ScanTop::Draid { exec } => exec.leaves().len(),
            })
            .sum();
        if total_legs == 0 {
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

        // The per-block read/verify/repair step (K7-3) + the K7-2 folds,
        // dispatched per top (the per-block outcomes are the acceptance
        // surface; the stats are the returned `status()`); a repaired
        // block's bad legs fold into the owning leaf vdevs' checksum stat.
        for (bm, bp) in &blocks {
            let (_, bad) = scan_block_step(&tops, base, txg, *bm, bp, &mut scan);
            if let Some((t, legs)) = bad {
                for &leg in &legs {
                    if let Some(vi) = leaf_vdevs.get(t).and_then(|v| v.get(leg)) {
                        self.vdevs[*vi as usize].stats.lock().checksum_errors += 1;
                    }
                }
            }
        }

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
    /// C `dsl_scan` (dsl_scan.c:1043): a scrub start command against a
    /// **paused** scrub RESUMES it (`dsl_scrub_set_pause_resume`
    /// `POOL_SCRUB_NORMAL`) and succeeds — it is not an error.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf devices;
    /// - [`Error::PoolStateError`] — a scan is already in progress and is
    ///   not a paused scrub (C `dsl_scan_setup_check` `EBUSY`).
    pub fn start_scan(&mut self, func: u64, unix_time: u64) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if let Some(active) = self.scan.as_mut() {
            if !active.scan.is_done() {
                // C `dsl_scan` (dsl_scan.c:1043): "got scrub start cmd,
                // resume paused scrub" — the start command is the resume.
                if func == POOL_SCAN_SCRUB && active.scan.is_paused_scrub() {
                    active.scan.resume(unix_time);
                    return Ok(());
                }
                // A scan already in progress is refused (C
                // `dsl_scan_setup_check` EBUSY).
                return Err(Error::PoolStateError);
            }
        }
        // The pool's tops (per-top repair semantics); nothing to scan when
        // no top has a leaf device.
        let (tops, leaf_vdevs) = self.build_scan_tops();
        let total_legs: usize = tops
            .iter()
            .map(|t| match t {
                ScanTop::Mirror { legs } => legs.len(),
                ScanTop::Raidz { exec } => exec.leaves().len(),
                ScanTop::Draid { exec } => exec.leaves().len(),
            })
            .sum();
        if total_legs == 0 {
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
            tops,
            leaf_vdevs,
            base,
            txg,
            resilver: None,
        });
        Ok(())
    }

    /// Start a RESILVER (rebuild) scan (K7-2 / K7-5, C `zpool attach` /
    /// `zpool replace`'s `vdev_replacing` + `dsl_scan` `POOL_SCAN_RESILVER`):
    /// copy the source (good) leg's data region to the destination (fresh)
    /// leg, **one bounded slice per [`Self::sync`]** (C
    /// `dsl_scan_setup_check`'s per-txg hook — the `replacing` window is
    /// observable across syncs, and a crash mid-resilver resumes from the
    /// stored offset rather than re-running the whole copy). When the copy
    /// completes, [`Self::finish_resilver`] settles the `replacing` node (the
    /// old leg is removed for a replace, both legs remain for an attach) and
    /// re-commits the MOS config + identity to the settled tree.
    ///
    /// `source` is the good leg to read from, `dest` the fresh leg to write
    /// to, and `runs` the **allocated runs** to copy — `(start, size)` in
    /// data-region-relative bytes, offset order (the DTL: the allocated
    /// blocks a fresh leg must be rebuilt, C `vdev_resilver`'s dirty-txg
    /// list over the allocated space, *not* the whole device). `completion`
    /// is the tree-settlement action to run when the copy finishes.
    /// `unix_time` is the scan start time (the caller supplies the clock; the
    /// machine is clock-free, `no_std`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::PoolStateError`] — a scan is already in progress (C
    ///   `dsl_scan_setup_check` `EBUSY`).
    pub(super) fn start_resilver_scan(
        &mut self,
        source: Arc<dyn BlockIo>,
        dest: Arc<dyn BlockIo>,
        runs: Vec<(u64, u64)>,
        completion: ResilverCompletion,
        unix_time: u64,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        // A scan already in progress is refused (C `dsl_scan_setup_check`
        // EBUSY) — a RESILVER is never resumed by a start command.
        if let Some(active) = self.scan.as_mut() {
            if !active.scan.is_done() {
                return Err(Error::PoolStateError);
            }
        }
        let base = VDEV_LABEL_START_SIZE;
        let txg = Txg::from_u64(self.txg.lock().current_txg());
        let total: u64 = runs.iter().map(|(_, s)| *s).sum();
        let mut scan = DslScan::new(POOL_SCAN_RESILVER, txg.to_u64());
        scan.set_start_time(unix_time);
        scan.set_to_examine(total);
        self.scan = Some(ActiveScan {
            scan,
            blocks: Vec::new(),
            cursor: 0,
            tops: Vec::new(),
            leaf_vdevs: Vec::new(),
            base,
            txg,
            resilver: Some(ResilverCtx {
                source,
                dest,
                runs,
                cursor_run: 0,
                cursor_off: 0,
                quantum: RESILVER_QUANTUM,
                completion: Some(completion),
            }),
        });
        Ok(())
    }

    /// Drive the active scan one step (the C `spa_sync` per-txg scan hook —
    /// C `spa_sync` order: scan check → data sync → scan sync → config sync):
    ///
    /// - a **RESILVER** advances one bounded slice of the fresh-leg copy
    ///   ([`RESILVER_QUANTUM`] bytes, C `dsl_scan_setup_check`'s per-txg hook),
    ///   so the `replacing` window is observable across syncs; when the slice
    ///   completes the copy, the scan [`DslScan::finish`]es and
    ///   [`Self::finish_resilver`] settles the `replacing` node;
    /// - a **SCRUB** processes the remaining blocks (the K7-6 single-slice
    ///   completion — the path the existing scrub pins exercise).
    ///
    /// A no-op when no scan is in progress (the hook must be transparent to
    /// existing `Spa::sync` callers). The RESILVER slice copy runs as a free
    /// function ([`resilver_copy_slice`]) under no `self` borrow — the owned
    /// leg handles are extracted first — so the borrow checker sees the
    /// `self.scan` advance (touching only `self.scan`) and the
    /// [`Self::finish_resilver`] settlement (touching `self.vdevs`) as
    /// disjoint, sequential borrows.
    pub(super) fn drive_active_scan(&mut self, time: &dyn TimeSource) -> OxideResult<()> {
        let scanning = self
            .scan
            .as_ref()
            .map(|a| a.scan.state() == DslScanState::Scanning)
            .unwrap_or(false);
        if !scanning {
            return Ok(());
        }
        if self
            .scan
            .as_ref()
            .expect("a scanning scan")
            .resilver
            .is_some()
        {
            // ── RESILVER: copy the allocated runs, ≤ `quantum` bytes per sync ─
            // Loop: take the next sub-slice (up to the remaining per-sync
            // budget, clamped to the run end), copy it (a free function — no
            // `self` borrow), advance the cursor past it (only after a
            // successful copy — a failure leaves the cursor at the slice start
            // so a retry re-copies it), and repeat until the **per-sync
            // quantum budget** is spent or the last run is exhausted. The
            // budget (not the slice count) bounds the work per [`Self::sync`]
            // (C `dsl_scan_setup_check`'s per-txg hook) — a DTL spanning many
            // quanta is therefore driven across that many syncs.
            let mut budget = self
                .scan
                .as_ref()
                .expect("a scanning scan")
                .resilver
                .as_ref()
                .expect("a resilver ctx")
                .quantum;
            let mut copied = 0u64;
            loop {
                if budget == 0 {
                    break; // per-sync quantum spent: the rest is next sync's
                }
                // Peek the next slice + extract the leg handles under a
                // temporary mutable borrow (dropped before the copy).
                let (source, dest, base, slice) = {
                    let a = self.scan.as_mut().expect("a scanning scan");
                    let r = a.resilver.as_mut().expect("a resilver ctx");
                    (
                        Arc::clone(&r.source),
                        Arc::clone(&r.dest),
                        a.base,
                        r.next_slice(),
                    )
                };
                let Some((offset, len)) = slice else {
                    break; // done
                };
                // Cap the slice at the remaining per-sync budget.
                let take = core::cmp::min(len, budget);
                let c = resilver_copy_slice(&source, &dest, base, offset, take).map_err(zio_err)?;
                budget -= c;
                copied += c;
                // Advance the cursor past the copied slice.
                self.scan
                    .as_mut()
                    .expect("a scanning scan")
                    .resilver
                    .as_mut()
                    .expect("a resilver ctx")
                    .advance(c);
            }
            // Account for this sync's copy; when the cursor has passed the last
            // run, finish the scan and take the settlement action.
            let completion = {
                let a = self.scan.as_mut().expect("a scanning scan");
                if copied > 0 {
                    a.scan.visit(Zbookmark::default(), copied, false);
                    a.scan.record_processed(copied);
                }
                let r = a.resilver.as_mut().expect("a resilver ctx");
                if r.done() {
                    a.scan.finish();
                    a.scan.set_end_time(time.wallclock_ns() / NANOS_PER_SEC);
                    r.completion.take()
                } else {
                    None
                }
            };
            // Settle the `replacing` node (mutates `self.vdevs`) — after the
            // `self.scan` borrow above is dropped.
            if let Some(c) = completion {
                self.finish_resilver(c, time)?;
            }
        } else {
            // ── SCRUB: process the remaining blocks (the K7-6 path) ────
            // The disjoint-field borrow (`self.scan` + `self.vdevs`) the
            // existing inline hook relied on.
            let Some(active) = self.scan.as_mut() else {
                return Ok(());
            };
            if active.scan.state() == DslScanState::Scanning {
                let remaining = &active.blocks[active.cursor..];
                if !remaining.is_empty() {
                    for (bm, bp) in remaining {
                        let (_, bad) = scan_block_step(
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

    /// Cancel the active scan (C `zpool scrub -s` → `dsl_scan_cancel`
    /// → `DSS_CANCELED`). The partial stats remain queryable via
    /// [`Self::scan_status`]; the pool is unaffected (data intact,
    /// importable).
    ///
    /// `unix_time` is the scan end time (the caller supplies the clock).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scan is **in progress** (C
    ///   `dsl_scan_cancel_check` ENOENT — the same for a scan that has
    ///   already reached a terminal state; C `zpool_scrub` renders the
    ///   ENOENT as `EZFS_NO_SCRUB`, "there is no active scrub").
    pub fn cancel_scan(&mut self, unix_time: u64) -> OxideResult<()> {
        let Some(active) = self.scan.as_mut() else {
            return Err(Error::NotFound);
        };
        if active.scan.is_done() {
            // C `dsl_scan_cancel_check`: a finished scan is not running →
            // ENOENT, not a silent success.
            return Err(Error::NotFound);
        }
        active.scan.cancel();
        active.scan.set_end_time(unix_time);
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

    /// The pool's scrub tops (one per root child, in the `dva.vdev` order)
    /// plus, per top, its leaf vdev table indices (0-based, into
    /// [`Spa::vdevs`]) in leg order — the checksum-stat targets a repaired
    /// block's bad legs fold into.
    ///
    /// A top's legs are its leaf descendants (pre-order; a single-disk top
    /// is its own leaf); a missing leaf device (an offline leg) is excluded
    /// from the legs and the stat mapping alike, so the two stay aligned.
    /// A RAID-Z top (C `vdev_raidz`) wraps its legs in a
    /// [`RaidzExecutor`]; every other top keeps the mirror per-leg
    /// semantics (a single disk is a one-leg mirror).
    fn build_scan_tops(&self) -> (Vec<ScanTop>, Vec<Vec<u64>>) {
        fn collect_leaf_ids(vdevs: &[Vdev], id: usize, out: &mut Vec<u64>) {
            if vdevs[id].children.is_empty() {
                out.push(id as u64);
                return;
            }
            for &c in &vdevs[id].children {
                collect_leaf_ids(vdevs, c.get() as usize - 1, out);
            }
        }
        let mut tops: Vec<ScanTop> = Vec::new();
        let mut leaf_vdevs: Vec<Vec<u64>> = Vec::new();
        for &child in &self.vdevs[0].children {
            let top_idx = child.get() as usize - 1;
            let mut ids: Vec<u64> = Vec::new();
            collect_leaf_ids(&self.vdevs, top_idx, &mut ids);
            let mut legs: Vec<Arc<dyn BlockIo>> = Vec::new();
            let mut top_leaf_vdevs: Vec<u64> = Vec::new();
            for &i in &ids {
                if let Some(dev) = &self.devices[i as usize] {
                    legs.push(Arc::clone(dev));
                    top_leaf_vdevs.push(i);
                }
            }
            if self.vdevs[top_idx].kind == VdevKind::Raidz && self.vdevs[top_idx].nparity >= 1 {
                tops.push(ScanTop::Raidz {
                    exec: RaidzExecutor::new(
                        legs,
                        self.vdevs[top_idx].nparity as usize,
                        self.vdevs[top_idx].ashift() as u32,
                        VDEV_LABEL_START_SIZE,
                    ),
                });
            } else if self.vdevs[top_idx].kind == VdevKind::Draid {
                // DRAID top (VDEV-3): the executor reads each group row's data
                // windows fresh and reconstructs any missing window from that
                // row's parity (C `vdev_raidz_reconstruct` applied per draid
                // group), so a leg whose fault flag is set is treated as
                // missing by the row read path and the scrub repairs the
                // region from the surviving columns.
                let top = &self.vdevs[top_idx];
                let ashift = top.ashift() as u32;
                match crate::spa::executor::DraidExecutor::new(
                    legs.clone(),
                    ashift,
                    VDEV_LABEL_START_SIZE,
                    top.ndata as u64,
                    top.nparity as u64,
                    top.nspares as u64,
                    top.ngroups as u64,
                ) {
                    Some(exec) => tops.push(ScanTop::Draid { exec }),
                    None => tops.push(ScanTop::Mirror { legs }),
                }
            } else {
                tops.push(ScanTop::Mirror { legs });
            }
            leaf_vdevs.push(top_leaf_vdevs);
        }
        (tops, leaf_vdevs)
    }
}
