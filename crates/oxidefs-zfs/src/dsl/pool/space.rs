// SPDX-License-Identifier: MIT OR Apache-2.0
//! Space accounting (C `dsl_pool_space_*` / `dsl_dataset_*_space`).

use super::*;

impl DslPool {
    /// The pool's free space (C `dsl_pool_free_space` — the allocator).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.sb.free_space()
    }

    /// The pool's C-model space allocator's first metaslab group (vdev 0 —
    /// the single-top pools), as its ALLOC runs `(start, size)` in vdev-byte
    /// order — the DTL a fresh leg must be resilvered (C `vdev_resilver`'s
    /// dirty-txg-list over the allocated blocks, not the whole device).
    /// `None` for a legacy (non-C) pool (the RESILVER caller then falls back
    /// to the whole data region — the only such pools are pre-C, which the
    /// attach/replace paths reject anyway).
    #[must_use]
    pub fn allocated_runs(&self) -> Option<Vec<(u64, u64)>> {
        let space = self.sb.c_space.as_ref()?;
        let g = space.first()?;
        Some(g.allocated_runs())
    }

    /// Exclude top `vdev` from the pool's **normal-class** allocation rotor,
    /// keeping its group present (routable / freeable). C
    /// `spa_preferred_class` (`spa_misc.c:2138-2180`) keeps a `Special` / `Log`
    /// top in its *own* metaslab class, out of the normal class, so the pool's
    /// own MOS / dataset blocks are not allocated onto it — the G-11 Bug 2
    /// cross-top replica spread (a single top-agnostic rotor triplicated a
    /// block's replicas across the data and special tops, double-allocating).
    /// No-op when the pool has no C-model allocator or no such top.
    pub fn exclude_from_rotor(&self, vdev: u64) {
        if let Some(space) = &self.sb.c_space {
            space.clear_rotor(vdev);
        }
    }

    /// The pool's used space (C `dsl_pool_space_used`): the bytes held by
    /// objects. A C-model pool (`c_space` set) is its space map's allocated
    /// space — the allocator uses the full `asize`, from 0 up, so there is no
    /// `DATA_START` headroom to exclude. A legacy (Old-layout) pool is the free
    /// space subtracted from the allocatable region past `DATA_START`.
    #[must_use]
    pub fn used_space(&self) -> u64 {
        if let Some(group) = &self.sb.c_space {
            return group.alloc_space();
        }
        (self.sb.vdev_size - DATA_START).saturating_sub(self.sb.free_space())
    }

    /// Finding #3 (C `dsl_dataset_block_born`, dsl_dataset.c:139): charge one
    /// data-objset block — `used` = the Σ `dva.asize` (the C `bp_get_dsize_sync`,
    /// every replica), `comp` = the stored `psize` (`BP_GET_PSIZE`, once),
    /// `uncomp` = the `ucsize` (`BP_GET_UCSIZE`, == `psize` for these metadata
    /// blocks). Accumulates into [`Self::data_charge`] for the owning dataset —
    /// the honest OX charge (C's target is LZ4-derived and differs; Finding #1).
    pub(super) fn charge_data_block(&mut self, dsobj: u64, bp: &BlkPtr) {
        let used = bp.blk_dva.iter().map(|d| d.asize).sum::<u64>();
        let c = self.data_charge.entry(dsobj).or_insert((0, 0, 0));
        c.0 = c.0.saturating_add(used);
        c.1 = c.1.saturating_add(bp.psize);
        c.2 = c.2.saturating_add(bp.psize);
    }

    /// Finding #3: the pool's total data charge (the Σ over every dataset's
    /// data-objset blocks) as `(used, comp, uncomp)` — the head datasets'
    /// `DD_USED_HEAD` breakdown class and `ds_referenced` / `ds_compressed` /
    /// `ds_uncompressed` (a fresh dataset's `ds_unique` == its `ds_referenced`)
    /// — the C `dsl_dataset_block_born` charge for the non-MOS space.
    #[must_use]
    pub(super) fn data_charge_total(&self) -> (u64, u64, u64) {
        self.data_charge
            .values()
            .fold((0u64, 0u64, 0u64), |(mu, mc, mun), e| {
                (
                    mu.saturating_add(e.0),
                    mc.saturating_add(e.1),
                    mun.saturating_add(e.2),
                )
            })
    }

    /// Space dirtied since the last [`Self::sync`] (C `dp_dirty_sync`).
    #[must_use]
    pub const fn dirty_space_used(&self) -> u64 {
        self.dirty_space
    }

    /// Space a new write may still use (C `dsl_pool_space_available`): the
    /// free space, minus the dirty (sync-pending) portion, and minus the
    /// datasets' `reservation` holds (C `dsl_dataset_set_reservation` — a
    /// reservation stays charged against the pool's available space until
    /// it is lowered, so `zfs set reservation=X` over the available space
    /// is the C ENOSPC gate). This is the **set/write gate** — distinct
    /// from the `zfs list AVAIL` / `zfs get available` *reporting* surface
    /// ([`Self::dataset_available`]), the way C keeps
    /// `dsl_pool_space_available` (the gate) separate from
    /// `dsl_get_available` (the display).
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.sb
            .free_space()
            .saturating_sub(self.dirty_space)
            .saturating_sub(self.reservations_used())
    }

    /// The sum of the datasets' `reservation` and `refreservation` properties
    /// (C `dsl_dataset_space_reservation` across the pool): the guaranteed
    /// minimum the pool keeps free for those datasets. Both the directory
    /// reservation (C `dsl_dir_set_reservation`) and the referenced
    /// reservation (C `dsl_dataset_set_refreservation`) hold pool space, so
    /// both feed this single `space_available()` gate.
    #[must_use]
    pub fn reservations_used(&self) -> u64 {
        self.datasets.values().fold(0, |mut sum, ds| {
            for name in ["reservation", "refreservation"] {
                if let Ok(DslPropValue::Int(v)) = ds.props.get(name) {
                    sum = sum.saturating_add(v);
                }
            }
            sum
        })
    }

    // -- available-space reporting (C `dsl_get_available`) -----------------

    /// The pool's total allocatable space (free + used) — the MVP's
    /// `spa_get_dspace` (the allocator's whole capacity).
    #[must_use]
    pub fn pool_total_space(&self) -> u64 {
        self.free_space().saturating_add(self.used_space())
    }

    /// The pool's slop space (C `spa_get_slop_space`, spa_misc.c:1968):
    /// `MIN(total >> spa_slop_shift, spa_max_slop)`, floored at
    /// `MIN(total / 2, spa_min_slop)` — on small pools the slop is *half
    /// the pool*, which is why a freshly created C pool reports
    /// `zfs list AVAIL` ≈ size/2 − used. C's embedded-log term has no MVP
    /// counterpart (no slog), and the `ZFS_SPACE_CHECK_*` policy scaling of
    /// `dsl_pool_adjustedsize` is a write-gate concern (not this display
    /// surface, which is `ZFS_SPACE_CHECK_NORMAL`).
    #[must_use]
    pub fn slop_space(&self) -> u64 {
        const SPA_SLOP_SHIFT: u32 = 5; // C `spa_slop_shift` default
        const SPA_MIN_SLOP: u64 = 128 * 1024 * 1024;
        const SPA_MAX_SLOP: u64 = 128 * 1024 * 1024 * 1024;
        let space = self.pool_total_space();
        if space == 0 {
            return 0;
        }
        let slop = (space >> SPA_SLOP_SHIFT).min(SPA_MAX_SLOP);
        // C: `slop = MAX(slop, MIN(space >> 1, spa_min_slop))`.
        slop.max((space >> 1).min(SPA_MIN_SLOP))
    }

    /// C `dsl_pool_adjustedsize(dp, ZFS_SPACE_CHECK_NORMAL)` (dsl_pool.c:917):
    /// the pool's total space minus the slop (the MVP has no checkpoint or
    /// deferred-free space — the allocator has neither).
    #[must_use]
    pub fn pool_available_base(&self) -> u64 {
        self.pool_total_space().saturating_sub(self.slop_space())
    }

    /// C `dsl_dir_space_available(dd, NULL, 0, TRUE)` (dsl_dir.c:1199) — the
    /// ondiskonly display walk up the parent chain: each level's space is
    /// `min(parentspace, quota - used)`; `quota` is the dataset's `quota`
    /// (`dd_quota`), capped by the pool's adjusted size at the pool root,
    /// and a `dd_reserved` hold above `used` adds its `dd_reserved - used`
    /// headroom to the parent's space (skipped at the root, where
    /// `parentspace` is unlimited — C-probed: a root reservation adds no
    /// headroom of its own).
    pub(super) fn dir_available_of(&self, ds: &DslDataset) -> u64 {
        let parent = self.parent_dataset_of(ds);
        let mut quota = u64::MAX;
        let mut parent_space = u64::MAX;
        if let Some(parent_ds) = parent {
            parent_space = self.dir_available_of(parent_ds);
        }
        if ds.dd.dd_quota != 0 {
            quota = ds.dd.dd_quota;
        }
        let used = ds.dd.dd_used_bytes;
        if parent.is_none() {
            quota = quota.min(self.pool_available_base());
        }
        if ds.dd.dd_reserved > used && parent_space != u64::MAX {
            parent_space = parent_space.saturating_add(ds.dd.dd_reserved - used);
        }
        if used > quota {
            0
        } else {
            parent_space.min(quota - used)
        }
    }

    /// C `dsl_get_available(ds)` (dsl_dataset.c:2656) — the `zfs list AVAIL`
    /// / `zfs get available` value: the dir walk's space, plus the
    /// `refreservation` headroom (C `ds->ds_reserved - ds_unique_bytes`, applied
    /// when `refreservation > unique`; `ds->ds_reserved` is the `refreservation`
    /// property), and capped by `refquota` when set (`min(avail, refquota -
    /// referenced)`, or 0 once the quota is exhausted).
    ///
    /// The `refreservation` property is C's canonical headroom source, but the
    /// import path does not load the dir props ZAP into [`DslDataset::props`],
    /// so a C-imported volume (where C reserves `refreservation = volsize` at
    /// `zfs create -V`) carries the headroom only in the on-disk
    /// `dd_used_breakdown[DD_USED_REFRSRV]` charge. C keeps
    /// `usedbyrefreservation == refreservation - unique`, so that charge is the
    /// faithful headroom source for imported datasets; the larger of the two is
    /// the boost (covers both C-imported and OX-created volumes).
    #[must_use]
    pub fn dataset_available(&self, dsobj: u64) -> u64 {
        let Some(ds) = self.datasets.get(&dsobj) else {
            return 0;
        };
        let mut avail = self.dir_available_of(ds);
        let refreservation = match ds.props.get("refreservation") {
            Ok(DslPropValue::Int(v)) => v,
            _ => 0,
        };
        let unique = ds.ds.ds_referenced_bytes; // MVP proxy for `ds_unique_bytes`
        let boost_from_prop = if refreservation > unique {
            refreservation - unique
        } else {
            0
        };
        let boost_from_disk = ds.dd.dd_used_breakdown[DD_USED_REFRSRV];
        let boost = boost_from_prop.max(boost_from_disk);
        if boost != 0 {
            avail = avail.saturating_add(boost);
        }
        let refquota = match ds.props.get("refquota") {
            Ok(DslPropValue::Int(v)) => v,
            _ => 0,
        };
        if refquota != 0 {
            let refd = ds.ds.ds_referenced_bytes;
            if refd < refquota {
                avail = avail.min(refquota - refd);
            } else {
                avail = 0;
            }
        }
        avail
    }

    /// C `dsl_dir_diduse_space_impl` (dsl_dir.c:1573) + the
    /// `dsl_dir_diduse_transfer_space_impl` parent-propagation chain:
    /// charge a signed `delta` (a reservation release is negative) to
    /// `dsobj`'s dir under the `breakdown` class, then propagate the
    /// reservation-floor-aware delta (C `parent_delta`, dsl_dir.c:1156:
    /// `MAX(used + d, dd_reserved) - MAX(used, dd_reserved)`) up the parent
    /// chain, each level under `DD_USED_CHILD`. `dd_used_bytes` and the
    /// breakdown class move together, so the C `ZFS_DEBUG` sum invariant
    /// (`dd_used_bytes == Σ dd_used_breakdown`) holds at every level.
    pub fn dir_diduse_space(&mut self, dsobj: u64, breakdown: usize, delta: i64) {
        if delta == 0 {
            return;
        }
        let chain = self.dataset_chain(dsobj);
        let mut d = delta as i128;
        for (i, &obj) in chain.iter().enumerate() {
            let Some(ds) = self.datasets.get_mut(&obj) else {
                continue;
            };
            // C `parent_delta` for the level above (the floor is *this*
            // dir's `dd_reserved`, taken before the mutation).
            if i + 1 < chain.len() {
                let used = i128::from(ds.dd.dd_used_bytes);
                let reserved = i128::from(ds.dd.dd_reserved);
                d = (used + d).max(reserved) - used.max(reserved);
                if d == 0 {
                    break;
                }
            }
            let class = if i == 0 { breakdown } else { DD_USED_CHILD };
            let used = i128::from(ds.dd.dd_used_bytes) + d;
            ds.dd.dd_used_bytes = used.clamp(0, i128::from(u64::MAX)) as u64;
            let b = i128::from(ds.dd.dd_used_breakdown[class]) + d;
            ds.dd.dd_used_breakdown[class] = b.clamp(0, i128::from(u64::MAX)) as u64;
        }
    }

    /// Release a destroyed dataset's holds to its parent (C `dsl_destroy.c`):
    /// the creation overhead + `volsize` (`extra`) + the `refreservation`
    /// excess under `DD_USED_CHILD`, and the `reservation` excess under
    /// `DD_USED_CHILD_RSRV`, then persist the affected dirs. The inverse of
    /// [`Self::charge_creation`] + the `prop_set_*reservation` rollups.
    pub(super) fn release_destruction(
        &mut self,
        parent_dsobj: u64,
        extra: u64,
        refr_excess: u64,
        rsrv_excess: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let child_delta =
            i128::from(DSL_DATASET_SPACE) + i128::from(extra) + i128::from(refr_excess);
        let rsrv_delta = i128::from(rsrv_excess);
        if child_delta == 0 && rsrv_delta == 0 {
            return Ok(());
        }
        if child_delta > 0 {
            self.dir_diduse_space(
                parent_dsobj,
                DD_USED_CHILD,
                -(child_delta.clamp(0, i128::from(i64::MAX)) as i64),
            );
        }
        if rsrv_delta > 0 {
            self.dir_diduse_space(
                parent_dsobj,
                DD_USED_CHILD_RSRV,
                -(rsrv_delta.clamp(0, i128::from(i64::MAX)) as i64),
            );
        }
        for obj in self.dataset_chain(parent_dsobj) {
            self.write_dataset(obj, txg)?;
        }
        Ok(())
    }

    /// `dsl_dataset_willuse_space` — would `delta` bytes fit for `dsobj`?
    /// The quota (C `dd_quota`) is checked first, then the pool.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::QuotaExceeded`] — past the dataset's quota;
    /// - [`Error::NoSpaceLeft`] — past the pool's available space.
    pub fn willuse_space(&self, dsobj: u64, delta: u64) -> OxideResult<()> {
        let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
        let quota = ds.dd.dd_quota;
        if quota != 0 && ds.dd.dd_used_bytes + delta > quota {
            return Err(Error::QuotaExceeded);
        }
        if delta > self.space_available() {
            return Err(Error::NoSpaceLeft);
        }
        Ok(())
    }

    /// `dsl_dataset_diduse_space` — `delta` bytes are now used by `dsobj`
    /// (dirty until the next [`Self::sync`]). Delegates to
    /// [`Self::diduse_block`] (the volume path — `used == uncompressed`).
    pub fn diduse_space(&mut self, dsobj: u64, delta: u64) {
        self.diduse_block(dsobj, delta, delta);
    }

    /// The head containing `dsobj`'s origin snapshot, if `dsobj` is a
    /// clone (K5 D3.3): `dd_origin_obj` names the snapshot, and the
    /// snapshot's name `head@tag` names the head (the same resolution
    /// [`Self::promote_dataset] uses).
    #[must_use]
    pub fn origin_head_of(&self, dsobj: u64) -> Option<u64> {
        let snap_dsobj = self.datasets.get(&dsobj)?.dd.dd_origin_obj;
        if snap_dsobj == 0 {
            return None;
        }
        let head_name = self
            .dataset(snap_dsobj)?
            .name
            .rsplit_once('@')?
            .0
            .to_string();
        self.datasets
            .values()
            .find(|d| d.name == head_name)
            .map(|d| d.dsobj)
    }

    /// `dsl_dataset_diduse_space` over a born block (K5 D3.3): the
    /// dataset's `block_born` counters (referenced / uncompressed /
    /// `blocks_born`), its own dir's used under `DD_USED_HEAD` (C
    /// `dsl_dataset_apply_deltas` → `dsl_dir_diduse_transfer_space`: a
    /// born block's unique space grows the *writing* dataset's own dir —
    /// the same for a clone as for a head; the head's `usedrefreserv` is
    /// only ever charged by `set refreservation` / snapshot / clone-swap,
    /// which the MVP does not model), and the pool's dirty space.
    /// `dd_used_bytes` and the breakdown move together, so the
    /// C `ZFS_DEBUG` sum invariant (`dd_used_bytes == Σ dd_used_breakdown`)
    /// holds at every level.
    pub fn diduse_block(&mut self, dsobj: u64, used: u64, uncompressed: u64) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_born(used, uncompressed);
            ds.dd.dd_used_bytes = ds.dd.dd_used_bytes.saturating_add(used);
            ds.dd.dd_used_breakdown[DD_USED_HEAD] =
                ds.dd.dd_used_breakdown[DD_USED_HEAD].saturating_add(used);
        }
        self.dirty_space = self.dirty_space.saturating_add(used);
    }

    /// `dsl_dataset_unduse_space` over a killed block (K5 D3.3) — the
    /// inverse of [`Self::diduse_block`]. `shared` is `true` when a
    /// snapshot still references the block: the accounting then moves
    /// within the dataset's own dir from `DD_USED_HEAD` to
    /// `DD_USED_SNAP` (`dd_used_bytes` unchanged — the space is still
    /// referenced, now shared); otherwise it is released from the
    /// dataset's own `DD_USED_HEAD` (the slot `diduse_block` charged —
    /// a clone charges its own dir, as in C).
    pub fn unduse_block(&mut self, dsobj: u64, used: u64, uncompressed: u64, shared: bool) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_kill(used, uncompressed, shared);
        }
        if shared {
            // The block is still referenced (a snapshot holds it): the dir's
            // total used is unchanged, so the space merely moves
            // `DD_USED_HEAD` → `DD_USED_SNAP` within the dataset's own dir
            // and the pool's dirty space stays put — the block is not freed,
            // so no pool space is released (the inverse `diduse_block`
            // charged it once; the shared kill cancels nothing).
            if let Some(d) = self.datasets.get_mut(&dsobj) {
                d.dd.dd_used_breakdown[DD_USED_SNAP] =
                    d.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(used);
                d.dd.dd_used_breakdown[DD_USED_HEAD] =
                    d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
            }
        } else {
            // Unique: the block is freed — released from the dataset's own
            // `DD_USED_HEAD` (the slot `diduse_block` charged), and the
            // pool's dirty space with it.
            if let Some(d) = self.datasets.get_mut(&dsobj) {
                d.dd.dd_used_bytes = d.dd.dd_used_bytes.saturating_sub(used);
                d.dd.dd_used_breakdown[DD_USED_HEAD] =
                    d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
            }
            self.dirty_space = self.dirty_space.saturating_sub(used);
        }
    }

    /// `dsl_dataset_block_remapped` over `dsobj`'s space (K5 D3.3): its
    /// unique space has become shared (a snapshot was taken over it, or it
    /// was cloned) — the dir's accounting moves `DD_USED_HEAD` →
    /// `DD_USED_SNAP` (`dd_used_bytes` unchanged, so no pool dirty-space
    /// delta) and the dataset's referenced / uncompressed counters drop.
    /// The K6 send seam reads the born / remapped / killed counters.
    pub fn remap_block(&mut self, dsobj: u64, used: u64, uncompressed: u64) {
        if let Some(ds) = self.datasets.get_mut(&dsobj) {
            ds.block_remapped(used, uncompressed);
        }
        if let Some(d) = self.datasets.get_mut(&dsobj) {
            d.dd.dd_used_breakdown[DD_USED_SNAP] =
                d.dd.dd_used_breakdown[DD_USED_SNAP].saturating_add(used);
            d.dd.dd_used_breakdown[DD_USED_HEAD] =
                d.dd.dd_used_breakdown[DD_USED_HEAD].saturating_sub(used);
        }
    }

    /// `dsl_pool_undirty_space` — cancel a [`Self::diduse_space`] (the C
    /// undirty path on a rolled-back write).
    pub fn undirty_space(&mut self, delta: u64) {
        self.dirty_space = self.dirty_space.saturating_sub(delta);
    }
}
