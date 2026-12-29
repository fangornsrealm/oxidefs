// SPDX-License-Identifier: MIT OR Apache-2.0
//! Vdev topology ops (C `vdev_*`: add / remove / attach / detach / replace / split).

use super::*;

impl Spa {
    /// Add a new top-level vdev to the pool (C `spa_vdev_add` →
    /// `vdev_create`): a single disk/file leaf, or a mirror of several, becomes
    /// a **new child of the root** (a new vdev top). A single device
    /// (`zpool add` with no grouping keyword) becomes its own top; two or more
    /// (`mirror`, or the MVP's keyword-less multi-device form) become one
    /// mirror top. For a RAID-Z top use [`Self::vdev_add_raidz`]. The pool's
    /// config is regenerated to carry the new top, the new leaves' labels are
    /// initialized, and the identity (the config + the uberblock with the
    /// **recomputed** `ub_guid_sum`) is committed to every leaf by the
    /// following sync.
    ///
    /// # MVP scope (config / identity)
    ///
    /// This single-address-space architecture (the DMU/DSL layers address the
    /// pool as one contiguous `[0, data_region_size)`, the DVA's `vdev` field
    /// is always 0, and the space allocator is one global `MetaslabGroup`)
    /// cannot yet give an added top its **own** allocatable space — that
    /// requires the DVA vdev-id routing + per-top metaslabs C uses, which is
    /// out of scope here. K7-4 therefore commits the new top to the pool's
    /// **config / identity**: it appears in the config (`vdev_tree`), in
    /// [`Self::status`], in the uberblock's `ub_guid_sum`, and survives export
    /// → re-import. It is **not** yet wired into the pool's allocatable space,
    /// and its leaves start unpopulated (a scrub, K7-5, would replicate them).
    /// The existing data is untouched (the I/O path is unchanged).
    ///
    /// Mirrors the C crash-consistent order: the new leaves' labels are
    /// initialized, then the config + uberblock (the new identity) are synced
    /// to **every** leaf (C `vdev_config_sync`), so a crash never leaves a pool
    /// whose identity references a vdev its labels do not carry.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no devices;
    /// - [`Error::NotSupported`] — a leaf kind other than disk / file;
    /// - [`Error::AlreadyExists`] — a device is passed twice, is already in the
    ///   pool, or already carries a pool label (C `vdev_add`'s EBUSY duplicate
    ///   / in-use checks);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_add(
        &mut self,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        self.vdev_add_impl(leaves, 0, None, time)
    }

    /// Add a new **RAID-Z** top to the pool (C `zpool add pool raidz[N]…`):
    /// the leaves become one `raidz` composite with `nparity` parity columns
    /// (`1..=3`) followed by the data columns. The same config-only / identity
    /// contract as [`Self::vdev_add`] applies (the top is non-allocating, W1).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `nparity` outside `1..=3`, or fewer
    ///   than `nparity + 1` leaves (C `vdev_raidz_open`'s `EINVAL`);
    /// - [`Self::vdev_add`]'s errors.
    pub fn vdev_add_raidz(
        &mut self,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        nparity: u8,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if nparity == 0 {
            return Err(Error::InvalidArgument);
        }
        self.vdev_add_impl(leaves, nparity, None, time)
    }

    /// Add a new **DRAID** top to the pool (C `zpool add pool draid[N]…`):
    /// the leaves become one `draid` composite with the geometry
    /// `(ndata, nparity, nspares, ngroups)`. The same config-only / identity
    /// contract as [`Self::vdev_add`] applies (the top is non-allocating, W1),
    /// and the draid keys (`ndata` / `nparity` / `nspares` / `ngroups`) are
    /// carried in the top's label so a re-import round-trips them (C
    /// `vdev_draid_init` reads `draid_ndata` / `draid_nparity` /
    /// `draid_nspares` / `draid_ngroups`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the geometry fails C `vdev_draid_init`'s
    ///   gates or the `build_config` divisibility check (a map must exist for
    ///   the child count), or `ndata == 0`;
    /// - [`Self::vdev_add`]'s errors.
    pub fn vdev_add_draid(
        &mut self,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if ndata == 0 || nparity == 0 {
            return Err(Error::InvalidArgument);
        }
        self.vdev_add_impl(leaves, 0, Some((ndata, nparity, nspares, ngroups)), time)
    }

    fn vdev_add_impl(
        &mut self,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        nparity: u8,
        draid: Option<(u8, u8, u8, u8)>,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }
        if nparity > 0 {
            let max = crate::vdev::raidz_math::VDEV_RAIDZ_MAXPARITY as u8;
            if nparity < 1 || nparity > max || leaves.len() < nparity as usize + 1 {
                return Err(Error::InvalidArgument);
            }
        }
        if let Some((ndata, d_nparity, nspares, ngroups)) = draid {
            // C `vdev_draid_init` gates (vdev_draid.c:2224) + the
            // `build_config` divisibility check — the same the create path
            // enforces: a fixed map must exist for the child count, and the
            // group layout must divide evenly.
            if crate::vdev::draid_types::lookup_map(leaves.len() as u64).is_none()
                || crate::vdev::draid_types::build_config(
                    ndata as u64,
                    d_nparity as u64,
                    nspares as u64,
                    ngroups as u64,
                    leaves.len() as u64,
                )
                .is_none()
            {
                return Err(Error::InvalidArgument);
            }
        }
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        // In-call duplicate legs (C: the same device twice in one add is
        // refused) — against each other and against the pool's existing legs.
        let new_arcs: Vec<&Arc<dyn BlockIo>> = leaves.iter().map(|l| &l.2).collect();
        for i in 0..new_arcs.len() {
            for j in (i + 1)..new_arcs.len() {
                if Arc::ptr_eq(new_arcs[i], new_arcs[j]) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
            for existing in self.devices.iter().flatten() {
                if Arc::ptr_eq(new_arcs[i], existing) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // Per-leaf in-use check (C `vdev_inuse`): the device already carries a
        // pool label (it belongs to a pool).
        for (_, _, dev, psize) in &leaves {
            if vdev_label_read_best_config(dev.as_ref(), *psize)
                .map_err(zio_err)?
                .is_some()
            {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }

        // ── Build the new top vdev + its leaves (a new child of the root) ──
        // The new top's index in the *final* table (root(0) + existing(1..len)
        // + new entries), and its internal id (index + 1).
        let top_index = self.vdevs.len();
        let root_id = NonZeroU64::try_from(1).expect("constant fits");
        let top_id = NonZeroU64::try_from(top_index as u64 + 1).expect("vdev id fits");

        let mut new_vdevs: Vec<Vdev> = Vec::new();
        let mut new_devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut new_psizes: Vec<u64> = Vec::new();

        if let Some((ndata, d_nparity, nspares, ngroups)) = draid {
            // A DRAID top (C `zpool add pool draid[N]…`): `root → draid → legs`,
            // the same shape the create path builds in
            // [`Self::create_setup_draid`] — `draid_new` + the `ndata` /
            // `nparity` / `nspares` / `ngroups` keys (the import reads them
            // back from the label's `draid_*` keys, C `vdev_draid_init`).
            let mut draid =
                crate::vdev::draid::draid_new(None, guid_from_seed(&self.name, top_index as u64))?;
            draid.ndata = ndata;
            draid.nparity = d_nparity;
            draid.nspares = nspares;
            draid.ngroups = ngroups;
            draid.top = Some(top_id); // the draid is its own top
            draid.parent = Some(root_id);
            // oxide's MVP add is **config-only** (no metaslabs / space maps,
            // W1): mark the top non-allocating so the re-emit is faithful and
            // C's `vdev_metaslab_init` skips it (vdev.c:1632).
            draid.noalloc = true;
            new_vdevs.push(draid);
            new_devices.push(None);
            new_psizes.push(0);
            for (path, kind, dev, psize) in &leaves {
                let index = top_index + new_vdevs.len();
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, index as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                new_vdevs.push(leaf);
                new_devices.push(Some(Arc::clone(dev)));
                new_psizes.push(*psize);
            }
            let children = (top_index + 1..top_index + new_vdevs.len())
                .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
                .collect();
            new_vdevs[0].children = children;
        } else if nparity > 0 {
            // A RAID-Z top (C `zpool add pool raidz[N]…`): `root → raidz → legs`.
            // The first `nparity` legs are the parity columns, the rest data
            // (the legs keep the user's config order; the executor maps window
            // `0..nparity` → parity, `nparity..` → data) — the same shape the
            // create path builds in [`Self::create_raidz`].
            let mut raidz =
                crate::vdev::raidz::raidz_new(None, guid_from_seed(&self.name, top_index as u64))?;
            raidz.nparity = nparity;
            raidz.top = Some(top_id); // the raidz is its own top
            raidz.parent = Some(root_id);
            // oxide's MVP add is **config-only** (no metaslabs / space maps,
            // W1): mark the top non-allocating so the re-emit is faithful and
            // C's `vdev_metaslab_init` skips it (vdev.c:1632).
            raidz.noalloc = true;
            new_vdevs.push(raidz);
            new_devices.push(None);
            new_psizes.push(0);
            for (path, kind, dev, psize) in &leaves {
                let index = top_index + new_vdevs.len();
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, index as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                new_vdevs.push(leaf);
                new_devices.push(Some(Arc::clone(dev)));
                new_psizes.push(*psize);
            }
            let children = (top_index + 1..top_index + new_vdevs.len())
                .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
                .collect();
            new_vdevs[0].children = children;
        } else if leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, guid_from_seed(path, top_index as u64))?;
            // Single-disk add: the leaf is its own vdev top (C `vd == vdev_top`).
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            // oxide's MVP add is **config-only**: it commits config/identity,
            // not metaslabs / space maps (W1). Mark the top non-allocating so
            // a re-emit is faithful and C's `vdev_metaslab_init` (vdev.c:1632)
            // skips it instead of wedging `metaslab_sync`.
            leaf.noalloc = true;
            new_vdevs.push(leaf);
            new_devices.push(Some(Arc::clone(dev)));
            new_psizes.push(*psize);
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = guid_from_seed(&self.name, top_index as u64);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            // oxide's MVP add is **config-only** (no metaslabs / space maps,
            // W1): mark the top non-allocating so the re-emit is faithful and
            // C's `vdev_metaslab_init` skips it (vdev.c:1632).
            mirror.noalloc = true;
            new_vdevs.push(mirror);
            new_devices.push(None);
            new_psizes.push(0);
            for (path, kind, dev, psize) in &leaves {
                let index = top_index + new_vdevs.len();
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, index as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                new_vdevs.push(leaf);
                new_devices.push(Some(Arc::clone(dev)));
                new_psizes.push(*psize);
            }
            let children = (top_index + 1..top_index + new_vdevs.len())
                .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
                .collect();
            new_vdevs[0].children = children;
        }

        // ── Append to the pool's table (the new top is a new child of the root)
        self.vdevs.extend(new_vdevs);
        self.devices.extend(new_devices);
        self.psizes.extend(new_psizes);
        self.vdevs[0].children.push(top_id);

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum` — the parity trap:
        //    the root's sum grows with the new top, and the uberblock's
        //    `ub_guid_sum` must match the rebuilt tree on every re-import).
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // ── Open the new vdevs (children before parents) ─────────────
        for i in (top_index..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // ── The new leaves' labels (C `vdev_label_init`), then the identity
        //    (config + uberblock with the new guid sum) is synced to every
        //    leaf by the following sync (C `vdev_config_sync`).
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        // The head `guid` of each new leg's label is the leg's own guid
        // (C `spa_config_generate`), so generate per leaf.
        for i in top_index..self.vdevs.len() {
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
                vdev_label_init(dev.as_ref(), self.psizes[i], &config, &template)
                    .map_err(zio_err)?;
            }
        }

        // ── The MOS config object (C's trusted config) ────────────────
        // C's `zpool import` reads the `DMU_POOL_CONFIG` object as its
        // trusted vdev tree (C `spa_ld_trusted_config`), re-parses it, and
        // fails `BAD_GUID_SUM` → `ENXIO` when the tree's root `vdev_guid_sum`
        // does not match the labels' `ub_guid_sum`. The create path stamps
        // that object with top A only; an added top must be reflected in it,
        // or C sees one top where the labels say two (the ox2z `ENXIO`).
        // C's own `zpool add` keeps the MOS config fresh via
        // `spa_sync_nvlist` on every sync. Crash-consistent order: the data
        // (the MOS rewrite) is committed **before** the identity (the labels
        // + uberblock) by the sync below, and the sync re-packs the C-MOS so
        // the labels' `ub_rootbp` points at the refreshed root. See
        // [`Self::commit_mos_config`] for the full contract.
        self.commit_mos_config(txg_number)?;

        // Commit the identity to every leaf (config + uberblock, new guid sum).
        self.sync(time)
    }

    /// Remove a top-level vdev and its entire subtree from the pool — the
    /// inverse of [`Self::vdev_add`] (C `zpool remove` →
    /// `vdev_remove` → `vdev_free`):
    ///
    /// - the target must be a **top** (a direct child of the root) — a leg
    ///   of the pool's data-holding top has no removal surface here (C
    ///   `zpool remove` also only takes top-level vdevs; a leg's inverse
    ///   is [`Self::vdev_detach`]);
    /// - the pool must keep **at least one** top (C's "pool must contain
    ///   at least one vdev"), and the target must **not** be the pool's
    ///   first top — the one the data region is rooted at (in this
    ///   single-address-space model only tops added after it carry no
    ///   data, K7-4);
    /// - the removed top's leaves have their labels **cleared** (the
    ///   devices are freed — C `vdev_free` unlabels them).
    ///
    /// In this single-address-space model an added top carries **no**
    /// allocatable space of its own (K7-4), so the removal is a pure
    /// config / identity change: the subtree leaves the vdev table, the
    /// guid sums are recomputed, and the identity (the new config + the
    /// uberblock with the new `ub_guid_sum`) is committed to the surviving
    /// legs by the final sync — the existing data is untouched.
    ///
    /// Returns the removed leaves' paths (for the caller's registry
    /// bookkeeping — the pool's own state is complete after this call).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no removable top (removing
    ///   the last top would leave the pool deviceless, or the target is the
    ///   pool's first / data-holding top);
    /// - [`Error::InvalidArgument`] — no top (or leg of a top) has the
    ///   given path (C's `zpool remove` target miss);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_remove(&mut self, path: &str, time: &dyn TimeSource) -> OxideResult<Vec<String>> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The pool must keep at least one top (C: a pool without any vdev
        // is a destroyed pool, not a removed one).
        if self.vdevs[0].children.len() < 2 {
            return Err(Error::NotSupported);
        }

        // The target is a top (a direct child of the root); a leg of a top
        // resolves to its top (C's vdev lookup is by id — a leg's id
        // removes the leg's top).
        let top_idx = self.vdevs[0]
            .children
            .iter()
            .map(|id| id.get() as usize - 1)
            .find(|i| {
                let span = self.subtree_span(*i);
                (*i..*i + span).any(|j| self.vdevs[j].path.as_deref() == Some(path))
            })
            .ok_or(Error::InvalidArgument)?;
        // The pool's first top roots the single global address space (the
        // data region) — only tops added after it (no data of their own,
        // K7-4) may be removed.
        if top_idx == self.vdevs[0].children[0].get() as usize - 1 {
            return Err(Error::NotSupported);
        }
        let top_id = NonZeroU64::try_from(top_idx as u64 + 1).expect("vdev id fits");
        let span = self.subtree_span(top_idx);

        // Free the removed top's devices first (C `vdev_free` unlabels
        // every leaf of the freed subtree): the surviving legs' labels are
        // re-synced at the end, so clearing now never shadows the pool's
        // identity.
        let mut removed_paths = Vec::new();
        for j in top_idx..top_idx + span {
            if let (Some(dev), Some(p)) = (&self.devices[j], &self.vdevs[j].path) {
                removed_paths.push(p.clone());
                vdev_label_clear(dev.as_ref(), self.psizes[j]).map_err(zio_err)?;
            }
        }

        // Drop the whole subtree (pre-order: a contiguous block).
        self.vdevs.drain(top_idx..top_idx + span);
        self.devices.drain(top_idx..top_idx + span);
        self.psizes.drain(top_idx..top_idx + span);

        // The removed top itself is out of the root's child list — first,
        // so the renumbering below cannot collide with its old id.
        self.vdevs[0].children.retain(|c| *c != top_id);

        // Renumber the surviving ids after the removed block (pre-order
        // shift: every surviving vdev after it moves up exactly `span`
        // slots, and its stored id references — `children`, and the
        // `top` / `parent` of its own subtree — move with it. Survivors'
        // ancestor references always point before the removed block (the
        // root) or inside their own subtree (after it), so `>= after`
        // picks exactly the shifted ids).
        let removed = top_id.get();
        let after = removed + span as u64;
        for vd in &mut self.vdevs {
            for c in vd.children.iter_mut() {
                if c.get() >= after {
                    *c = NonZeroU64::new(c.get() - span as u64).expect("ids are nonzero");
                }
            }
            if let Some(t) = vd.top {
                if t.get() >= after {
                    vd.top = Some(NonZeroU64::new(t.get() - span as u64).expect("ids are nonzero"));
                }
            }
            if let Some(p) = vd.parent {
                if p.get() >= after {
                    vd.parent =
                        Some(NonZeroU64::new(p.get() - span as u64).expect("ids are nonzero"));
                }
            }
        }

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // The removed top's space leaves the pool (C `zpool remove` →
        // `vdev_free`: the vdev's metaslabs are freed — the space is neither
        // allocatable nor counted as free). Drop it from the space allocator
        // **before** the commit sync: the sync must not still see the top's
        // group (it would materialize the top's `metaslab_array` / space maps
        // as fresh MOS objects on the removal's own sync), and the pool's free
        // space must stop counting the freed device.
        self.dsl.remove_space_group(top_id.get() - 1);

        // Re-open the surviving vdevs — idempotent (C re-runs `vdev_open`
        // on a topology change).
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // Commit the MOS config (C's trusted tree) + the identity (the new
        // config + the uberblock with the new guid sum) to every surviving
        // leg (C `vdev_config_sync`).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.commit_mos_config(txg_number)?;
        self.sync(time)?;

        Ok(removed_paths)
    }

    /// The number of vdev table slots a node occupies (itself + all
    /// descendants): in the flat pre-order table a node's descendants form
    /// a contiguous block right after it.
    pub(super) fn subtree_span(&self, idx: usize) -> usize {
        let mut span = 1usize;
        for &c in &self.vdevs[idx].children {
            span += self.subtree_span(c.get() as usize - 1);
        }
        span
    }

    /// Attach a new disk/file to a single-disk top, converting it into a
    /// two-leg mirror and resilvering the new leg from the source leg (C
    /// `spa_vdev_attach` → `vdev_create` on a `replacing` parent). In this
    /// single-contiguous-address-space model the source leg and the fresh leg
    /// occupy the **same** offsets, so "resilver" is exactly K7-3's physical
    /// copy (read the source leg's good bytes, write them to the fresh leg),
    /// and the pool's space allocator (one global `MetaslabGroup`) stays
    /// valid — no re-layout, unlike a new top's own address space
    /// ([`Self::vdev_add`]).
    ///
    /// # MVP scope (per-txg single→mirror + `replacing` window)
    ///
    /// The resilver runs as a **per-txg scan** (K7-2 / K7-5): the call
    /// returns once the in-progress `replacing` tree is committed, and the
    /// fresh leg is copied one bounded slice per subsequent [`Self::sync`]
    /// (C `dsl_scan_setup_check`'s per-txg hook) until it is a full replica;
    /// the `replacing` node then settles to a `mirror` ([`Self::finish_resilver`]).
    /// The fresh leg is not yet wired into the pool's write fan-out (the
    /// [`PoolExecutor`] leg list is fixed at create): a write landing during
    /// the resilver reaches the source leg and is carried over by the final
    /// slice (the copy reads the source's current bytes), plus the
    /// [`Self::catch_up_unreached_legs`] sweep after settlement. While the
    /// window is open, [`Self::sync`] also converges every current leg to
    /// the fan-out source's data region at the sync boundary (C's mirror
    /// invariant: all legs are full replicas at a sync point) — so a
    /// re-import mid-window reads consistent data from **any** leg, not
    /// just the config-leading one. The in-progress
    /// `replacing` config + identity are committed to every leg by the sync
    /// before the data is replicated (C `vdev_config_sync`), so a crash never
    /// leaves a pool whose identity references a leg its labels do not carry;
    /// a drop / crash mid-resilver re-imports the `replacing` node as a mirror
    /// alias (K7-6), and the bridge's `pending_resilver` registry flag drives
    /// [`Self::resume_resilver`] to re-drive the scan (C
    /// `dsl_scan_restart_resilver`) — the per-txg scan is in-memory engine
    /// state, so the resume restarts the copy from offset 0 (a safe
    /// over-copy). Attaching to a pool whose top is already a mirror is
    /// refused (C `spa_vdev_attach`'s `!vdev_op_leaf` → `ENOTSUP`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the top is not a single disk/file leaf, or
    ///   the new device's kind is not disk/file (C `ENOTSUP` / `EINVAL`);
    /// - [`Error::NoSpaceLeft`] — the new leg is smaller than the source leg
    ///   (it could not hold the pool's data);
    /// - [`Error::AlreadyExists`] — the new device is already in the pool or
    ///   already carries a pool label (C `vdev_add`'s EBUSY duplicate / in-use
    ///   checks);
    /// - the mapped ZIO error on a label write, block read, or repair write.
    pub fn vdev_attach(
        &mut self,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // Only a disk / file leg can be attached (C `vdev_op_leaf` kind gate).
        if !matches!(kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }

        // The attach target must be a **single disk/file leaf** (C
        // `spa_vdev_attach`'s `!vdev_op_leaf(vd) → ENOTSUP`): exactly one top,
        // and that top is itself a leaf. A mirror top (or a multi-top pool) is
        // refused.
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if !matches!(self.vdevs[top_idx].kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }

        // The new leg must be at least as large as the source leg (C
        // `vdev_attach`: the new device must hold the pool's data) — a smaller
        // leg would shrink the mirror's allocatable space and invalidate
        // already-allocated space.
        if psize < self.psizes[top_idx] {
            return Err(Error::NoSpaceLeft);
        }

        // The new device must not already be in the pool (C `vdev_add` EBUSY
        // duplicate) or carry a pool label (C `vdev_inuse`).
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }
        if vdev_label_read_best_config(dev.as_ref(), psize)
            .map_err(zio_err)?
            .is_some()
        {
            return Err(Error::AlreadyExists); // C: EBUSY
        }

        // ── Topology transform: single-leaf top → mirror of two legs ──────
        // Current table: `[root(0), source-leaf(1)]`. New table:
        // `[root(0), mirror(1), source-leaf(2), fresh-leg(3)]`. The root's
        // single child (id 2) now points at the mirror; the source keeps its
        // guid (the same vdev, re-parented under the mirror); the fresh leg is
        // a new leaf under the mirror. The address space is unchanged (the
        // same offsets) — only the identity (top = mirror) moves.
        let top_id = NonZeroU64::try_from(2).expect("constant fits");
        let root_id = NonZeroU64::try_from(1).expect("constant fits");

        // Pull the source leaf out (index 1 = the single top) — it becomes
        // the mirror's first child (index 2).
        let mut source = self.vdevs.remove(top_idx);
        let source_dev = self
            .devices
            .remove(top_idx)
            .expect("a single-leaf top has a device");
        let source_psize = self.psizes.remove(top_idx);

        // The new `replacing` node at index 1 (id 2): its own top, child of
        // the root. In-progress it is a `replacing` (C `VDEV_TYPE_REPLACING`,
        // a mirror alias); on the completing sync it settles to a `mirror`
        // ([`Self::finish_resilver`]).
        let mut replacing = Vdev::new_replacing()?;
        replacing.guid = guid_from_seed(&self.name, 1);
        replacing.top = Some(top_id);
        replacing.parent = Some(root_id);
        self.vdevs.push(replacing);
        self.devices.push(None);
        self.psizes.push(0);

        // The source leaf re-parented under the mirror (index 2, id 3).
        source.top = Some(top_id);
        source.parent = Some(top_id);
        source.children.clear();
        self.vdevs.push(source);
        self.devices.push(Some(Arc::clone(&source_dev)));
        self.psizes.push(source_psize);

        // The fresh leg (index 3, id 4), a new leaf under the mirror.
        let new_child_idx = self.vdevs.len();
        let mut new_child = new_leaf(kind, &path, guid_from_seed(&path, new_child_idx as u64))?;
        new_child.top = Some(top_id);
        new_child.parent = Some(top_id);
        self.vdevs.push(new_child);
        self.devices.push(Some(Arc::clone(&dev)));
        self.psizes.push(psize);

        // Wire the topology: the mirror owns both legs; the root's single
        // child is the mirror (id 2).
        self.vdevs[1].children = vec![
            NonZeroU64::try_from(3).expect("vdev id fits"),
            NonZeroU64::try_from(4).expect("vdev id fits"),
        ];
        self.vdevs[0].children = vec![top_id];

        // The fresh leg starts as "fully un-resilvered" (its DTL is one
        // `[0, data_region_size)` range — C a `replacing` child's initial DTL).
        self.vdevs[new_child_idx]
            .dtl
            .lock()
            .full_range(self.data_region_size);

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // ── Open the new vdevs (the mirror is trivial; the fresh leaf opens
        //    like a disk; the source is re-opened idempotently). ──────────
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // ── The fresh leg's label (C `vdev_label_init`) ───────────────────
        // Head `guid` = the fresh leg's own guid (C `spa_config_generate`).
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        let config = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[new_child_idx].guid,
            false,
        );
        vdev_label_init(dev.as_ref(), psize, &config, &template).map_err(zio_err)?;

        // Commit the MOS config (C's trusted tree) + the identity (the
        // in-progress `replacing` config + uberblock with the new guid sum)
        // to every leg (C `vdev_config_sync`) — the crash-consistent step
        // before the data is replicated.
        self.commit_mos_config(txg_number)?;
        self.sync(time)?;

        // ── Start the RESILVER scan (K7-2 / K7-5) ──────────────
        // The fresh leg becomes a replica of the source leg's **allocated**
        // space (C `zpool attach`'s rebuild: the DTL — the dirty-txg-list
        // over the allocated blocks, *not* the whole device). Driven as a
        // per-txg scan (C `dsl_scan_setup_check` — the `replacing` window is
        // observable across syncs, and a crash mid-resilver resumes from the
        // stored cursor). The DTL is the pool's allocated runs (the metaslab
        // group's space map — the single source of truth for every MOS /
        // dataset / ZIL allocation, so it covers the MOS root, the
        // meta-dnode's dnode-array blocks, and every dataset's data blocks).
        // On the completing sync the `replacing` node settles to a `mirror`
        // ([`Self::finish_resilver`]).
        let runs = self
            .dsl
            .allocated_runs()
            .ok_or(Error::NotSupported)?;
        self.start_resilver_scan(
            source_dev,
            dev,
            runs,
            ResilverCompletion::Attach { replacing_idx: 1 },
            time.wallclock_ns() / NANOS_PER_SEC,
        )?;

        Ok(())
    }

    /// Detach a leg from the pool's single mirror top — the inverse of
    /// [`Self::vdev_attach`] (C `zpool detach`):
    ///
    /// - a **two-leg** mirror collapses back to a single-leaf top (the
    ///   surviving leg is re-parented under the root and keeps its
    ///   identity — the same vdev, as C's `vdev_detach` re-parents the
    ///   original leg);
    /// - a **wider** mirror (≥ 3 legs, a `zpool create` mirror pool) simply
    ///   loses the named leg and stays a mirror.
    ///
    /// The detached leg's labels are **cleared** (the device is freed — C
    /// `zpool detach` unlabels the leg), and the identity (the new config
    /// + the uberblock with the **recomputed** `ub_guid_sum`) is committed
    /// to every surviving leg by the final sync, so a crash never leaves a
    /// pool whose identity still references the freed leg.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no single mirror top
    ///   (a single-leaf top, a multi-top pool, or a non-mirror top has no
    ///   detachable leg — C's ENOTSUP);
    /// - [`Error::InvalidArgument`] — no leg under the top has the given
    ///   path (C's `zpool detach` target miss);
    /// - the mapped ZIO error on a label write.
    pub fn vdev_detach(&mut self, path: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // The detach target is a leg of the pool's single mirror top
        // (C `zpool detach`: the target must be a vdev whose parent is a
        // mirror with another leg to hold the data).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if self.vdevs[top_idx].kind != VdevKind::Mirror {
            return Err(Error::NotSupported);
        }
        let nlegs = self.vdevs[top_idx].children.len();
        if nlegs < 2 {
            return Err(Error::NotSupported);
        }

        // Find the leg to free by path (C `zpool detach`'s vdev lookup).
        let leg_id = *self.vdevs[top_idx]
            .children
            .iter()
            .find(|id| self.vdevs[id.get() as usize - 1].path.as_deref() == Some(path))
            .ok_or(Error::InvalidArgument)?;
        let mut leg_idx = leg_id.get() as usize - 1;

        // Free the detached leg's device first (C `zpool detach` clears the
        // leg's labels so it can host a fresh pool): the surviving legs'
        // labels are re-synced at the end, so clearing now never shadows
        // the pool's identity.
        let leg_dev = self.devices[leg_idx].clone().expect("a leaf has a device");
        let leg_psize = self.psizes[leg_idx];
        vdev_label_clear(leg_dev.as_ref(), leg_psize).map_err(zio_err)?;

        if nlegs == 2 {
            // ── Two-leg mirror → single-leaf top ──────────────────────
            // Current table: `[root(0), mirror(1), legA(2), legB(3)]`.
            // New table: `[root(0), survivor(1)]` — the surviving leg is
            // its own top again (the pre-attach shape, so the config / id
            // re-imports as a single disk).
            let survivor_id = *self.vdevs[top_idx]
                .children
                .iter()
                .find(|id| **id != leg_id)
                .expect("a two-leg mirror has the other leg");
            let survivor_idx = survivor_id.get() as usize - 1;

            let mut survivor = self.vdevs.remove(survivor_idx);
            let survivor_dev = self
                .devices
                .remove(survivor_idx)
                .expect("a leaf has a device");
            let survivor_psize = self.psizes.remove(survivor_idx);

            // The detached leg sits one slot off when it followed the
            // survivor in pre-order — drop it from the table.
            if survivor_idx < leg_idx {
                leg_idx -= 1;
            }
            self.vdevs.remove(leg_idx);
            self.devices.remove(leg_idx);
            self.psizes.remove(leg_idx);

            // The mirror node is gone — the table is `[root]` again.
            self.vdevs.remove(top_idx);
            self.devices.remove(top_idx);
            self.psizes.remove(top_idx);

            // The survivor re-parents under the root (C `vdev_detach`'s
            // collapse): index 1, id 2, its own top.
            survivor.top = Some(NonZeroU64::try_from(2).expect("constant fits"));
            survivor.parent = Some(NonZeroU64::try_from(1).expect("constant fits"));
            survivor.children.clear();
            self.vdevs.push(survivor);
            self.devices.push(Some(Arc::clone(&survivor_dev)));
            self.psizes.push(survivor_psize);
            self.vdevs[0].children = vec![NonZeroU64::try_from(2).expect("constant fits")];
        } else {
            // ── Wider mirror: remove the leg, the top stays a mirror ───
            self.vdevs.remove(leg_idx);
            self.devices.remove(leg_idx);
            self.psizes.remove(leg_idx);
            self.vdevs[top_idx].children.retain(|c| *c != leg_id);

            // Pre-order renumber: every vdev after the removed leg moved up
            // one slot (its id is its index + 1), so any child id above the
            // removed leg's shifts down by one. Ancestors' ids are always
            // below the leg's (pre-order), so `top` / `parent` never move.
            let removed = leg_id.get();
            for vd in &mut self.vdevs {
                for c in vd.children.iter_mut() {
                    let n = c.get();
                    if n > removed {
                        *c = NonZeroU64::new(n - 1).expect("ids are nonzero");
                    }
                }
            }
        }

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }

        // Re-open the (possibly re-parented) vdevs — idempotent for the
        // untouched legs (C re-runs `vdev_open` on a topology change).
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);

        // Commit the MOS config (C's trusted tree) + the identity (the new
        // config + the uberblock with the new guid sum) to every surviving
        // leg (C `vdev_config_sync`).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.commit_mos_config(txg_number)?;
        self.sync(time)?;

        // The executor's leg list is frozen (see [`Self::catch_up_unreached_legs`]):
        // a survivor that is not a fan-out leg (the attach-added leg of a
        // single-disk replace) missed this sync's C-MOS re-pack. Its data is
        // still a valid copy of the just-freed leg's (a full mirror replica),
        // so copy from there when the fan-out source is gone from the table.
        self.catch_up_unreached_legs(Some((leg_dev, leg_psize)))?;

        Ok(())
    }

    /// Replace an existing vdev with a new one (C `zpool replace` →
    /// `spa_vdev_replace`), composing the already-verified attach/detach
    /// transforms:
    ///
    /// - a **single-disk** top (`old` is that disk): attach the new leg
    ///   (single → mirror, resilvering it from the old leg) and then detach
    ///   the old leg (mirror → single, freeing the old disk) — the pool's
    ///   single disk is swapped for the new one, its data preserved, and the
    ///   new disk takes over the old disk's guid (C `vdev.c:1482-1490`, the
    ///   `orig_guid` mechanism) so the pool identity (`ub_guid_sum` ==
    ///   `vdevs[0].guid_sum`) is invariant across the replace;
    /// - a **mirror** top (`old` is one of its legs): add the new leg to the
    ///   mirror, resilver it from the old leg, free the old leg's labels, and
    ///   drop the old leg — the mirror keeps the same leg count, and the new
    ///   leg is a full replica.
    ///
    /// In both cases the new leg must hold the pool's data (be at least as
    /// large as the old leg), must not already be in the pool, and must not
    /// carry a pool label (C `vdev_add`'s EBUSY / in-use gates).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the pool has no single top, the top is not
    ///   a disk/file leaf or a ≥ 2-leg mirror, or the new device's kind is
    ///   not disk/file;
    /// - [`Error::NoSpaceLeft`] — the new leg is smaller than the old leg (it
    ///   could not hold the pool's data);
    /// - [`Error::AlreadyExists`] — the new device is already in the pool or
    ///   carries a pool label;
    /// - [`Error::InvalidArgument`] — no vdev (single top or mirror leg) has
    ///   the given `old` path (C's `zpool replace` target miss);
    /// - the mapped ZIO error on a label write, block read, or repair write.
    pub fn vdev_replace(
        &mut self,
        old_path: &str,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if !matches!(kind, VdevKind::Disk | VdevKind::File) {
            return Err(Error::NotSupported);
        }
        // Exactly one top (C `spa_vdev_replace`'s single-vdev MVP scope).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;

        match self.vdevs[top_idx].kind {
            VdevKind::Disk | VdevKind::File => {
                // A single-disk top: `old` must be that disk. Replace is the
                // in-progress `replacing` tree (the new leg added under a
                // `replacing` node wrapping the old leg) + a per-txg RESILVER
                // scan, settling to a single-disk swap on the new device — C
                // `zpool replace` on a single-disk pool, netting a single-disk
                // swap with the new disk taking over the old disk's guid (C
                // `vdev.c:1482-1490`).
                if self.vdevs[top_idx].path.as_deref() != Some(old_path) {
                    return Err(Error::InvalidArgument);
                }
                // The new leg must hold the pool's data (≥ the old leg it
                // replaces).
                if psize < self.psizes[top_idx] {
                    return Err(Error::NoSpaceLeft);
                }
                // The new device must not already be in the pool (C `vdev_add`
                // EBUSY) or carry a pool label (C `vdev_inuse`).
                for existing in self.devices.iter().flatten() {
                    if Arc::ptr_eq(&dev, existing) {
                        return Err(Error::AlreadyExists); // C: EBUSY
                    }
                }
                // A registered hot spare of THIS pool is exempt (C
                // `spa_spare_activate`, spa.c:8597 — the spare path of
                // `spa_vdev_attach` never runs the `vdev_inuse` label check;
                // the SPARE label `register_spare` wrote IS the device's own
                // pool membership, which C reads back at import).
                let is_registered_spare = self
                    .spares
                    .iter()
                    .any(|s| Arc::ptr_eq(&s.dev, &dev));
                if !is_registered_spare
                    && vdev_label_read_best_config(dev.as_ref(), psize)
                        .map_err(zio_err)?
                        .is_some()
                {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
                // C `vdev.c:1482-1490` (top-replace guid preservation): the pool
                // identity — `ub_guid_sum` == `vdevs[0].guid_sum` — is invariant
                // across the replace. The new disk takes over the old disk's guid
                // (the `orig_guid` mechanism); the hand-off runs on the completing
                // sync ([`Self::finish_resilver`]), so the pool identity is
                // invariant across the whole op.
                let old_guid = self.vdevs[top_idx].guid;
                let old_dev = self.devices[top_idx].clone().expect("a leaf has a device");
                let old_psize = self.psizes[top_idx];

                // ── Topology: [root, old] → [root, replacing, old, new] ──────
                // The in-progress (C `replacing`) shape: the `replacing` node (a
                // mirror alias) takes the old leg's position (index 1), the old
                // leg is its first child (index 2), the fresh leg its second
                // (index 3). On the completing sync the old leg is removed, the
                // `replacing` node is dropped, and the new leg is promoted to the
                // old leg's position, taking over the old leg's guid (C
                // `vdev_replacement_remove` → the single-disk settle).
                let mut replacing = Vdev::new_replacing()?;
                replacing.guid = guid_from_seed(&self.name, 1);
                replacing.top = Some(NonZeroU64::try_from(2).expect("id fits"));
                replacing.parent = Some(NonZeroU64::try_from(1).expect("id fits"));
                replacing.children = vec![
                    NonZeroU64::try_from(3).expect("id fits"), // the old leg
                    NonZeroU64::try_from(4).expect("id fits"), // the fresh leg
                ];
                self.vdevs.insert(1, replacing);
                self.devices.insert(1, None);
                self.psizes.insert(1, 0);
                // The old leg is now at index 2: re-parent it under the
                // `replacing` node (its stored `top` was its own id 2 — still
                // correct; its `parent` was the root — now the `replacing` node).
                self.vdevs[2].top = Some(NonZeroU64::try_from(2).expect("id fits"));
                self.vdevs[2].parent = Some(NonZeroU64::try_from(2).expect("id fits"));
                // The fresh leg (index 3): a new leaf under the `replacing` node,
                // initially "fully un-resilvered" (C a `replacing` child's initial
                // DTL).
                let mut new_leaf = new_leaf(kind, &path, guid_from_seed(&path, 3))?;
                new_leaf.top = Some(NonZeroU64::try_from(2).expect("id fits"));
                new_leaf.parent = Some(NonZeroU64::try_from(2).expect("id fits"));
                new_leaf.dtl.lock().full_range(self.data_region_size);
                self.vdevs.push(new_leaf);
                self.devices.push(Some(Arc::clone(&dev)));
                self.psizes.push(psize);
                // The root's single child is the `replacing` node (id 2) — it
                // already was, since the `replacing` node took the old leg's slot
                // (index 1, id 2).

                // guid sums, re-open, propagate geometry.
                self.recompute_guids_and_reopen()?;

                // The fresh leg's label (C `vdev_label_init`), then the identity
                // (the in-progress `replacing` config + uberblock with the new guid
                // sum) is committed to every leg by the sync (C `vdev_config_sync`)
                // — before the data is replicated, so a crash never references a
                // leg its labels omit.
                let txg_number = self.txg.lock().ensure_open_txg();
                let template = Uberblock::new();
                let config = vdev_config_generate(
                    &self.vdevs,
                    &self.name,
                    self.guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    self.create_txg,
                    self.dsl.metaslab_array_obj(),
                    self.vdevs[3].guid,
                    false,
                );
                vdev_label_init(dev.as_ref(), psize, &config, &template).map_err(zio_err)?;
                self.commit_mos_config(txg_number)?;
                self.sync(time)?;

                // ── Start the RESILVER scan (K7-2 / K7-5) ──────────────────
                // The new leg becomes a replica of the old leg's **allocated**
                // space (C `zpool replace`'s rebuild: the DTL over the allocated
                // blocks, not the whole device), one bounded slice per
                // [`Self::sync`] (C `dsl_scan_setup_check` — the `replacing`
                // window observable across syncs). On the completing sync the old
                // leg is freed, the `replacing` node is dropped, the new leg is
                // promoted to the old leg's position, and takes over the old leg's
                // guid ([`Self::finish_resilver`]).
                let runs = self.dsl.allocated_runs().ok_or(Error::NotSupported)?;
                self.start_resilver_scan(
                    old_dev,
                    dev,
                    runs,
                    ResilverCompletion::Replace {
                        replacing_idx: 1,
                        old_idx: 2,
                        new_idx: 3,
                        old_guid: Some(old_guid),
                        old_psize,
                    },
                    time.wallclock_ns() / NANOS_PER_SEC,
                )
            }
            VdevKind::Mirror => {
                self.replace_mirror_leg(top_idx, old_path, (path, kind, dev, psize), time)
            }
            _ => Err(Error::NotSupported),
        }
    }

    /// The mirror-leg form of [`Self::vdev_replace`]: emit a
    /// `replacing(old, new)` node into the mirror (K7-2), drive the rebuild
    /// as a per-txg RESILVER scan, and on the completing sync free the old
    /// leg, drop the `replacing` node, and promote the fresh leg into the
    /// old leg's slot ([`Self::finish_resilver`]) — the mirror keeps the
    /// same leg count.
    pub(super) fn replace_mirror_leg(
        &mut self,
        top_idx: usize,
        old_path: &str,
        (path, kind, dev, psize): (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        // A detachable mirror: ≥ 2 legs (C `zpool replace` on a mirror leg).
        if self.vdevs[top_idx].children.len() < 2 {
            return Err(Error::NotSupported);
        }

        // Find the old leg by path (C `zpool replace`'s vdev lookup).
        let old_id = *self.vdevs[top_idx]
            .children
            .iter()
            .find(|id| self.vdevs[id.get() as usize - 1].path.as_deref() == Some(old_path))
            .ok_or(Error::InvalidArgument)?;
        let old_idx = old_id.get() as usize - 1;

        // The new leg must hold the pool's data (≥ the old leg it replaces).
        if psize < self.psizes[old_idx] {
            return Err(Error::NoSpaceLeft);
        }
        // The new device must not already be in the pool (C `vdev_add` EBUSY)
        // or carry a pool label (C `vdev_inuse`).
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists); // C: EBUSY
            }
        }
        // A registered hot spare of THIS pool is exempt (C `spa_spare_activate`,
        // spa.c:8597 — the spare path of `spa_vdev_attach` never runs the
        // `vdev_inuse` label check; the SPARE label `register_spare` wrote IS
        // the device's own pool membership, which C reads back at import).
        let is_registered_spare = self
            .spares
            .iter()
            .any(|s| Arc::ptr_eq(&s.dev, &dev));
        if !is_registered_spare
            && vdev_label_read_best_config(dev.as_ref(), psize)
                .map_err(zio_err)?
                .is_some()
        {
            return Err(Error::AlreadyExists); // C: EBUSY
        }

        // Capture the old leg's device (the resilver source) before any
        // mutation touches the table.
        let old_dev = self.devices[old_idx].clone().expect("a leaf has a device");
        let old_psize = self.psizes[old_idx];

        // ── In-progress topology: the mirror leg → `replacing(old, new)` ──
        // Current table (two-leg mirror): `[root(0), mirror(1), legA(2),
        // legB(3)]`. New table: `[root, mirror, legA, replacing, old, new]`
        // — the `replacing` node (a mirror alias, C `VDEV_TYPE_REPLACING`)
        // takes the old leg's slot in the mirror, the old leg is re-seated
        // under it, and the fresh leg is its second child. The three are
        // contiguous in pre-order, so on the completing sync
        // [`Self::finish_resilver`] promotes `new` into the `replacing`
        // slot and drops `replacing` + `old` — the mirror's child pointer
        // that named `replacing` now names `new`, so no renumbering is
        // needed.
        let mirror_id = NonZeroU64::try_from(top_idx as u64 + 1).expect("vdev id fits");

        // Pull the old leg out (it is re-seated under the `replacing` node,
        // right after the `replacing` node itself).
        let mut old_leaf = self.vdevs.remove(old_idx);
        self.devices.remove(old_idx);
        self.psizes.remove(old_idx);
        self.vdevs[top_idx].children.retain(|c| *c != old_id);

        // Pre-order renumber: every vdev after the removed old leg moved up
        // one slot — its stored id references (`children`, `top`, `parent`)
        // with id > old_id shift down by one. The mirror's own id (the
        // removed leg's ancestor) is always below old_id, so it never moves.
        let removed = old_id.get();
        for vd in &mut self.vdevs {
            for c in vd.children.iter_mut() {
                let n = c.get();
                if n > removed {
                    *c = NonZeroU64::new(n - 1).expect("ids are nonzero");
                }
            }
            if let Some(t) = vd.top {
                if t.get() > removed {
                    vd.top = Some(NonZeroU64::new(t.get() - 1).expect("ids are nonzero"));
                }
            }
            if let Some(p) = vd.parent {
                if p.get() > removed {
                    vd.parent = Some(NonZeroU64::new(p.get() - 1).expect("ids are nonzero"));
                }
            }
        }

        // The `replacing` node (a mirror alias) at the end of the table, a
        // child of the mirror.
        let replacing_idx = self.vdevs.len();
        let replacing_id = NonZeroU64::try_from(replacing_idx as u64 + 1).expect("vdev id fits");
        let mut replacing = Vdev::new_replacing()?;
        replacing.guid = guid_from_seed(&self.name, replacing_idx as u64);
        replacing.top = Some(mirror_id);
        replacing.parent = Some(mirror_id);
        self.vdevs.push(replacing);
        self.devices.push(None);
        self.psizes.push(0);

        // The old leg, re-seated as the `replacing` node's first child.
        let old_idx = self.vdevs.len();
        let old_id = NonZeroU64::try_from(old_idx as u64 + 1).expect("vdev id fits");
        old_leaf.top = Some(mirror_id);
        old_leaf.parent = Some(replacing_id);
        old_leaf.children.clear();
        self.vdevs.push(old_leaf);
        self.devices.push(Some(Arc::clone(&old_dev)));
        self.psizes.push(old_psize);

        // The fresh leg, the `replacing` node's second child — starting
        // "fully un-resilvered" (its DTL is one `[0, data_region_size)`
        // range — C a `replacing` child's initial DTL).
        let new_idx = self.vdevs.len();
        let new_id = NonZeroU64::try_from(new_idx as u64 + 1).expect("vdev id fits");
        let mut new_vdev = new_leaf(kind, &path, guid_from_seed(&path, new_idx as u64))?;
        new_vdev.top = Some(mirror_id);
        new_vdev.parent = Some(replacing_id);
        self.vdevs.push(new_vdev);
        self.devices.push(Some(Arc::clone(&dev)));
        self.psizes.push(psize);

        // Wire the topology: the `replacing` node owns [old, new]; the
        // mirror gains the `replacing` node as a child (the old leg's slot).
        self.vdevs[replacing_idx].children = vec![old_id, new_id];
        self.vdevs[top_idx].children.push(replacing_id);

        self.vdevs[new_idx]
            .dtl
            .lock()
            .full_range(self.data_region_size);

        // guid sums, re-open, propagate geometry.
        self.recompute_guids_and_reopen()?;

        // The fresh leg's label (C `vdev_label_init`), then the identity
        // (the in-progress `replacing` config + the uberblock with the new
        // guid sum) is committed to every leg by the sync (C
        // `vdev_config_sync`) — before the data is replicated, so a crash
        // never references a leg its labels omit.
        let txg_number = self.txg.lock().ensure_open_txg();
        let template = Uberblock::new();
        // Head `guid` = the fresh leg's own guid (C `spa_config_generate`).
        let config = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[new_idx].guid,
            false,
        );
        vdev_label_init(dev.as_ref(), psize, &config, &template).map_err(zio_err)?;
        self.commit_mos_config(txg_number)?;
        self.sync(time)?;

        // ── Start the RESILVER scan (K7-2 / K7-5) ──────────────
        // The fresh leg becomes a replica of the old leg's **allocated**
        // space (C `zpool replace`'s rebuild: the DTL over the allocated
        // blocks, not the whole device) — driven as a per-txg scan: one
        // bounded slice per [`Self::sync`] (the `replacing` window is
        // observable across syncs, and a crash mid-resilver resumes from the
        // stored cursor). On the completing sync the old leg is freed, the
        // `replacing` node is dropped, and the fresh leg is promoted into
        // the old leg's slot ([`Self::finish_resilver`]) — the mirror keeps
        // the same leg count.
        let runs = self.dsl.allocated_runs().ok_or(Error::NotSupported)?;
        self.start_resilver_scan(
            old_dev,
            dev,
            runs,
            ResilverCompletion::Replace {
                replacing_idx,
                old_idx,
                new_idx,
                old_guid: None,
                old_psize,
            },
            time.wallclock_ns() / NANOS_PER_SEC,
        )
    }

    /// Whether the pool's tree currently carries an in-progress `replacing`
    /// node (a RESILVER in flight — the bridge compares this across
    /// [`Self::sync`] to detect the settling sync and finish the registry
    /// bookkeeping the `replace` verb defers).
    #[must_use]
    pub fn has_replacing_node(&self) -> bool {
        self.vdevs.iter().any(|v| v.kind == VdevKind::Replacing)
    }

    /// Resume an in-progress RESILVER after a re-import (K7-2, C
    /// `dsl_scan_restart_resilver`): a pool dropped mid-attach/replace
    /// re-imports its in-progress `replacing` node as a mirror alias (K7-6),
    /// but the per-txg scan is in-memory engine state — a re-import before
    /// the scan settled would otherwise leave the fresh leg un-resilvered
    /// and the pool stuck in `replacing`. This re-drives the scan from the
    /// tree: locate the `replacing` node (its first child is the good leg to
    /// read from, its second the fresh leg to write to), re-seed the fresh
    /// leg's DTL (the copy's progress was in-memory and is lost — a full
    /// range is the conservative, correct state), and restart the scan over
    /// the good leg's data region.
    ///
    /// The settlement action is reconstructed from the tree + the op kind
    /// (the caller's registry records the attach-vs-replace bit — the two
    /// are structurally identical for a top op, while a mirror-leg replace
    /// is self-describing: a `replacing` under a `mirror`):
    ///
    /// - attach → [`ResilverCompletion::Attach`] (the node settles to a
    ///   mirror, both legs remain);
    /// - a top replace → [`ResilverCompletion::Replace`] with the old leg's
    ///   guid handed over (C `vdev.c:1482-1490`);
    /// - a mirror-leg replace → [`ResilverCompletion::Replace`] with a
    ///   fresh guid.
    ///
    /// Re-copying from offset 0 is a safe over-copy (the fresh leg already
    /// carries the pre-drop slices; the copy is idempotent).
    ///
    /// A no-op `Ok(())` when no `replacing` node is present (the pool
    /// already settled — the resume stays idempotent across repeated
    /// re-imports), or when a scan is already in flight (a prior re-import
    /// resumed it and it will settle on its own).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::PoolStateError`] — a `replacing` node is present but is
    ///   not a two-leaf `replacing(old, new)` with both legs open (a
    ///   C-mid-replace `replacing { old, mirror { new } }` is not resumable
    ///   here);
    /// - a [`Self::start_resilver_scan`] error (the pool is not open, or a
    ///   scan is already in progress — C `dsl_scan_setup_check` `EBUSY`).
    pub fn resume_resilver(&mut self, is_attach: bool, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        // Locate the in-progress node (K7-6: re-imported as a `replacing`
        // mirror alias — the tree shape is the only in-progress signal the
        // labels carry; the DTL is runtime-only, not in the config).
        let Some(replacing_idx) = self
            .vdevs
            .iter()
            .position(|v| v.kind == VdevKind::Replacing)
        else {
            return Ok(()); // already settled — an idempotent resume
        };
        // A scan already in flight — a prior re-import resumed it (the
        // registry flag clear raced a failure); it will settle on its own.
        if self.scan.as_ref().is_some_and(|a| !a.scan.is_done()) {
            return Ok(());
        }
        let replacing = &self.vdevs[replacing_idx];
        if replacing.children.len() != 2 {
            return Err(Error::PoolStateError);
        }
        let old_idx = replacing.children[0].get() as usize - 1;
        let new_idx = replacing.children[1].get() as usize - 1;
        // Both legs must be open leaves (a C-mid-replace `replacing { old,
        // mirror { new } }` has a composite new leg — not resumable here).
        let Some(old_dev) = self.devices[old_idx].clone() else {
            return Err(Error::PoolStateError);
        };
        let Some(new_dev) = self.devices[new_idx].clone() else {
            return Err(Error::PoolStateError);
        };
        let old_psize = self.psizes[old_idx];
        let Some(data_size) = old_psize.checked_sub(VDEV_LABEL_START_SIZE) else {
            return Err(Error::PoolStateError);
        };
        // Top vs. mirror-leg: the parent decides (a top op's `replacing` is
        // a child of the root; a mirror-leg replace's is under the mirror).
        // The indices are contiguous in pre-order (`replacing`, `old`, `new`
        // at `r`, `r+1`, `r+2`) — the same invariant
        // [`Self::finish_resilver`] settles against.
        let is_top = replacing.parent.is_some_and(|p| p.get() == 1);
        let old_guid = self.vdevs[old_idx].guid;
        // The fresh leg's DTL: the copy's progress was in-memory and is
        // lost with the drop — one `[0, data_region_size)` range is the
        // conservative, correct state (the same seed the verbs use).
        self.vdevs[new_idx]
            .dtl
            .lock()
            .full_range(self.data_region_size);
        let completion = if is_attach {
            ResilverCompletion::Attach { replacing_idx }
        } else {
            ResilverCompletion::Replace {
                replacing_idx,
                old_idx,
                new_idx,
                old_guid: is_top.then_some(old_guid),
                old_psize,
            }
        };
        // The DTL (the allocated runs) is reconstructed at import: the pool's
        // space maps are reinstalled from the durable `metaslab_array` /
        // space-map objects before [`Self::resume_resilver`] runs (the open
        // path completes first), so `self.dsl.allocated_runs()` recovers the
        // exact allocated set — the resilver rebuilds the DTL (C
        // `dsl_scan_restart_resilver`'s dirty-txg-list), not the whole device.
        // A conservative full-region fallback (a safe over-copy) only when the
        // pool has no C-model space allocator (a legacy pool — which the
        // attach/replace verbs reject anyway, so this is the only such path).
        let runs = self
            .dsl
            .allocated_runs()
            .unwrap_or_else(|| vec![(0u64, data_size)]);
        self.start_resilver_scan(
            old_dev,
            new_dev,
            runs,
            completion,
            time.wallclock_ns() / NANOS_PER_SEC,
        )
    }

    /// Split the pool's two-leg mirror into two independent single-disk
    /// pools (C `zpool split` → `zpool_do_split`): the original pool keeps
    /// its name, its guid, and the mirror's first leg; the new pool (a
    /// fresh name + guid, the same `guid_from_seed(name, 0)` derivation as
    /// [`Self::create`]) takes the mirror's second leg. The split leg's
    /// labels are rewritten to the new pool's identity (a single-disk
    /// config + an uberblock with the new tree's guid sum); its data region
    /// is untouched (the mirror leg was a full replica, so the new pool's
    /// data is byte-identical). Both pools then import independently.
    ///
    /// MVP scope (C `zpool_do_split`'s gate): exactly one top, a two-leg
    /// mirror (no multi-top pools, no wider mirrors).
    ///
    /// Returns the split leg's path (for the caller's registry
    /// bookkeeping — it now belongs to the new pool).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — `new_name` is empty or is the pool's
    ///   own name;
    /// - [`Error::NotSupported`] — the top is not a two-leg mirror;
    /// - the mapped ZIO error on a label write.
    pub fn vdev_split(&mut self, new_name: &str, time: &dyn TimeSource) -> OxideResult<String> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if new_name.is_empty() || new_name == self.name {
            return Err(Error::InvalidArgument);
        }

        // C `zpool_do_split`'s gate: a single mirror top with exactly two
        // legs (each leg a full replica of the pool's data).
        if self.vdevs[0].children.len() != 1 {
            return Err(Error::NotSupported);
        }
        let top_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        if self.vdevs[top_idx].kind != VdevKind::Mirror || self.vdevs[top_idx].children.len() != 2 {
            return Err(Error::NotSupported);
        }

        // The mirror's second leg (config order) goes to the new pool; the
        // first leg stays with the original (C `zpool split` hands `pool2`
        // the mirror's second device).
        let leg_id = *self.vdevs[top_idx]
            .children
            .iter()
            .nth(1)
            .expect("two legs");
        let leg_idx = leg_id.get() as usize - 1;
        let leg_path = self.vdevs[leg_idx].path.clone().expect("a leaf has a path");

        // The new pool's identity: its own guid (derived from its name, as
        // `create` does) over the same data. The uberblock is captured
        // **after** the detach (below): the detach's sync re-packs the MOS
        // root at its stable offset (K4) and re-commits it on every leg the
        // write path still reaches — including the split leg's snapshot — so
        // only the post-detach `ub_rootbp` matches the block the split leg
        // now holds. A pre-detach rootblkptr (a stale checksum) would fail
        // the split leg's import.
        let new_guid = guid_from_seed(new_name, 0);
        let new_leaf_guid = self.vdevs[leg_idx].guid;

        // Capture the leg's identity + geometry before the detach rewrites
        // the table (the device handle survives the drop).
        let leg_kind = self.vdevs[leg_idx].kind;
        let leg_dev = self.devices[leg_idx].clone().expect("a leaf has a device");
        let leg_psize = self.psizes[leg_idx];

        // ── The original pool keeps its first leg (C `zpool detach`) ───
        // The detach collapse: the mirror drops the split leg (its labels
        // are freed), the first leg re-parents as a single-disk top, and
        // the original pool's identity (name, guid, config, uberblock) is
        // committed to the surviving leg.
        self.vdev_detach(&leg_path, time)?;

        // The detach's final sync re-packed the C-MOS to the single-disk
        // topology and committed it to the pool's fan-out leg (the survivor);
        // the split leg — detached **before** that re-pack — still holds the
        // pre-detach (mirror) C-MOS, while its label (rewritten below) points
        // at the post-detach root. A re-import reading the split leg's C-MOS
        // root at that `ub_rootbp` would verify the mirror-state block
        // (`Corrupt`). Copy the survivor's data region over so the split leg
        // holds the same single-disk C-MOS as its label names (C `zpool split`
        // hands `pool2` a full replica of `pool1`'s current state). Harmless
        // (a byte-identical copy) when the pool was created as a mirror and
        // both legs already carry the post-detach C-MOS.
        let survivor_idx = self.vdevs[0].children.first().expect("one top").get() as usize - 1;
        let survivor_dev = self.devices[survivor_idx]
            .as_ref()
            .expect("a leaf has a device");
        let survivor_psize = self.psizes[survivor_idx];
        let data_size = survivor_psize.saturating_sub(VDEV_LABEL_START_SIZE);
        resilver_full_region(survivor_dev, &leg_dev, VDEV_LABEL_START_SIZE, data_size)
            .map_err(zio_err)?;

        // The new pool's uberblock: the post-detach one (its `ub_rootbp`
        // names the re-committed MOS root the split leg's snapshot now holds,
        // byte-for-byte), with the new tree's guid sum in place of the
        // survivor's.
        let mut new_ub = self.uberblock.clone().unwrap_or_else(Uberblock::new);
        new_ub.ub_guid_sum = new_guid.wrapping_add(new_leaf_guid);

        // ── The split leg becomes the new pool's sole disk ─────────────
        // Rebuild the single-leaf table (the new pool's `vdevs`):
        // `[root, leg]`, the leg its own top — the shape `import` re-derives
        // from a single-disk label config (the leg keeps its stored guid,
        // so the new tree's guid sum is `new_guid + leg_guid`).
        let mut new_root = Vdev::new_root()?;
        new_root.guid = new_guid;
        let mut new_leaf = new_leaf(leg_kind, &leg_path, new_leaf_guid)?;
        new_leaf.top = Some(NonZeroU64::try_from(2).expect("constant fits"));
        new_leaf.parent = Some(NonZeroU64::try_from(1).expect("constant fits"));
        new_root.children = vec![NonZeroU64::try_from(2).expect("constant fits")];
        let new_vdevs = vec![new_root, new_leaf];
        // The leaf's geometry surface (the config's `ashift` / `asize` /
        // `metaslab_shift`), exactly as `create` establishes it.
        vdev_open(&new_vdevs[1], leg_psize)?;
        propagate_ashift(&new_vdevs);
        propagate_asize(&new_vdevs);

        // The new pool's label config (a single-disk tree under the new name
        // + guid, the shared `create_txg` + metaslab array). Single-disk
        // pool: the leg is its own top, so leg guid == top guid.
        let config = vdev_config_generate(
            &new_vdevs,
            new_name,
            new_guid,
            new_ub.ub_txg,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            new_leaf_guid,
            false,
        );

        // The label writes — the C `vdev_label_init` + `vdev_config_sync`
        // sequence (the same one `vdev_attach`'s fresh leg goes through):
        // the init stamps the config + a txg-0 template uberblock on all
        // four labels; the sync stamps the real uberblock (the new guid sum,
        // the current `ub_rootbp`) in its txg slot.
        vdev_label_init(leg_dev.as_ref(), leg_psize, &config, &Uberblock::new())
            .map_err(zio_err)?;
        vdev_config_sync(
            leg_dev.as_ref(),
            leg_psize,
            new_vdevs[1].ashift(),
            &config,
            &new_ub,
        )
        .map_err(zio_err)?;

        Ok(leg_path)
    }

    /// Recompute every vdev's `guid_sum` bottom-up (C `vdev->vdev_guid_sum`),
    /// re-open the (possibly re-parented) vdevs, and propagate ashift/asize
    /// (C re-runs `vdev_open` + `vdev_propagate` on a topology change).
    pub(super) fn recompute_guids_and_reopen(&mut self) -> OxideResult<()> {
        for i in (0..self.vdevs.len()).rev() {
            let mut sum = self.vdevs[i].guid;
            for &c in &self.vdevs[i].children {
                sum = sum.wrapping_add(self.vdevs[c.get() as usize - 1].guid_sum);
            }
            self.vdevs[i].guid_sum = sum;
        }
        for i in (1..self.vdevs.len()).rev() {
            vdev_open(&self.vdevs[i], self.psizes[i])?;
        }
        propagate_ashift(&self.vdevs);
        propagate_asize(&self.vdevs);
        Ok(())
    }

    /// The DSL executor's leg list is frozen at create / import time (a later
    /// [`Self::vdev_attach`] leg is "not yet wired into the pool's write
    /// fan-out"), so a topology op whose final `sync` re-packs the C-MOS
    /// **after** the executor was built writes the re-packed blocks only to the
    /// legs the executor reaches ([`Self::fanout_legs`]) — the other current
    /// legs (an attach-added survivor, a replace's new leg) keep the
    /// pre-rewrite data. Their labels, however, already point at the new
    /// `ub_rootbp` (the sync's label loop covers the current table), so a
    /// re-import reading from them hits stale blocks (`Corrupt`).
    ///
    /// This closes that gap: it copies the data region (everything past the
    /// start label region — the MOS data blocks **and** the C-MOS root) from a
    /// known-good leg to every current leg the fan-out did not reach. It is a
    /// no-op when every current leg is a fan-out leg (nothing to catch up —
    /// the common `vdev_split` / wider-mirror cases).
    ///
    /// `fallback` is the good source to use when none of the fan-out legs is
    /// still in the pool (a `vdev_detach` of the original leg, the single-disk
    /// replace): the fan-out source was just freed, but its data region — a
    /// full mirror replica — is still valid, so it is a valid copy source:
    /// `(device, psize)`.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the pool has no top, or there is neither a
    ///   fan-out leg in the pool nor a `fallback` to copy from;
    /// - the mapped ZIO error on a bulk copy.
    pub(super) fn catch_up_unreached_legs(
        &self,
        fallback: Option<(Arc<dyn BlockIo>, u64)>,
    ) -> OxideResult<()> {
        let top_idx = self.vdevs[0]
            .children
            .first()
            .ok_or(Error::NotSupported)?
            .get() as usize
            - 1;
        // The data top's leaf indices (a single-disk top is its own leaf).
        // A `replacing` child is a mirror alias whose leaf children are the
        // in-progress pair — they are current legs too (a mid-window
        // re-import safety sweep must reach them: the mid-window mirror-leg
        // shape's good source sits under the `replacing` node).
        let top = &self.vdevs[top_idx];
        let leg_idxs: Vec<usize> = if top.children.is_empty() {
            vec![top_idx]
        } else {
            top.children
                .iter()
                .flat_map(|c| {
                    let i = c.get() as usize - 1;
                    if self.vdevs[i].kind == VdevKind::Replacing {
                        self.vdevs[i]
                            .children
                            .iter()
                            .map(|g| g.get() as usize - 1)
                            .collect::<Vec<_>>()
                    } else {
                        vec![i]
                    }
                })
                .collect()
        };
        let current: Vec<(Arc<dyn BlockIo>, u64)> = leg_idxs
            .iter()
            .filter_map(|&i| {
                self.devices[i]
                    .as_ref()
                    .map(|d| (Arc::clone(d), self.psizes[i]))
            })
            .collect();
        // No-op: every current leg is a fan-out leg (it received the final
        // sync's re-pack).
        if current
            .iter()
            .all(|(d, _)| self.fanout_legs.iter().any(|f| Arc::ptr_eq(f, d)))
        {
            return Ok(());
        }
        // The good source: a fan-out leg still in the pool; else the fallback
        // (a just-freed leg whose replica data region is still valid).
        let source: (Arc<dyn BlockIo>, u64) = current
            .iter()
            .find(|(d, _)| self.fanout_legs.iter().any(|f| Arc::ptr_eq(f, d)))
            .cloned()
            .or(fallback)
            .ok_or(Error::NotSupported)?;
        // Copy the source's data region to every current leg it did not reach.
        for (dst, dst_psize) in &current {
            if Arc::ptr_eq(dst, &source.0) {
                continue;
            }
            if self.fanout_legs.iter().any(|f| Arc::ptr_eq(f, dst)) {
                continue; // already up to date
            }
            // The copy region is the **intersection** of both legs' data
            // regions: a destination leg larger than the source must not
            // make the copy read past the source's end (C copies the
            // source's data region — the new leg's surplus stays
            // unallocated).
            let data_size =
                core::cmp::min(source.1, *dst_psize).saturating_sub(VDEV_LABEL_START_SIZE);
            resilver_full_region(&source.0, dst, VDEV_LABEL_START_SIZE, data_size)
                .map_err(zio_err)?;
        }
        Ok(())
    }

    /// Regenerate the MOS pool config object (C `DMU_POOL_CONFIG`) over the
    /// current vdev table and stage it for the commit sync that follows
    /// (C `spa_sync` rewrites the pool config on every topology change —
    /// `vdev->vdev_config_dirty` → `dsl_pool_sync`).
    ///
    /// C's `zpool import` reads this object as its **trusted** vdev tree
    /// (C `spa_ld_trusted_config`: it discards the label-derived tree, opens
    /// the MOS tree, and `spa_ld_verify_mos` fails `BAD_GUID_SUM` → `ENXIO`
    /// when the MOS tree's root `vdev_guid_sum` does not match the labels'
    /// `ub_guid_sum`). Every topology transform (attach / detach / replace /
    /// remove) therefore rewrites it before the identity sync, or C imports
    /// the **previous** topology against the new labels' guid sum (the ox2z
    /// single-cell `ENXIO` after `zpool attach`). [`Self::vdev_add`] keeps
    /// the same contract; the added top's vdevs carry no `vdev_zap_*` keys
    /// (the layout names the create-time ZAPs only — see
    /// [`vdev_mos_config_generate`]); the `has_per_vdev_zaps` sentinel +
    /// `vdev_zap_map` stay present, which the import gate requires.
    pub(super) fn commit_mos_config(&mut self, txg_number: u64) -> OxideResult<()> {
        let mos_config = vdev_mos_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            &self.vdev_zaps,
        );
        self.dsl
            .rewrite_mos_config(&mos_config.pack_xdr(), Txg::from_u64(txg_number))
    }

    /// Settle a finished RESILVER (K7-2 / K7-5, C: the `replacing` node
    /// settles — the old leg is removed for a replace, both legs remain for an
    /// attach — and, for a top-replace, the new leg takes over the old leg's
    /// guid, C `vdev.c:1482-1490`): run the [`ResilverCompletion`] table
    /// surgery, clear the fresh leg's DTL, re-commit the MOS config (C's
    /// trusted tree) to the **settled** tree, and re-sync the identity (config
    /// + uberblock) to every leg (C `vdev_config_sync`).
    ///
    /// The outer [`Self::sync`] ran its `dsl.sync` **before** the scan hook
    /// fired, so the settled tree is re-committed here on a fresh txg (the
    /// nested [`Self::sync`] re-syncs the labels redundantly — acceptable for
    /// the MVP; the scan is `Finished` so the hook no-ops).
    pub(super) fn finish_resilver(
        &mut self,
        completion: ResilverCompletion,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        // The catch-up fallback: a replace frees its old leg (a full replica
        // whose data region is still valid) — the source to copy from when no
        // fan-out leg is left in the pool (the single-disk top-replace). An
        // attach keeps the source leg (a fan-out leg), so no fallback.
        let fallback = match &completion {
            ResilverCompletion::Attach { .. } => None,
            ResilverCompletion::Replace {
                old_idx, old_psize, ..
            } => Some((
                self.devices[*old_idx]
                    .clone()
                    .expect("the old leg has a device"),
                *old_psize,
            )),
        };
        match completion {
            ResilverCompletion::Attach { replacing_idx } => {
                // Settle the `replacing` node into a `mirror` (both legs
                // remain its children) — the in-progress and settled shapes
                // differ only in the node's kind (C `vdev_replacing_ops`
                // settles to `vdev_mirror_ops`). The fresh leg is a full
                // replica now (the copy completed) — empty its DTL (C the
                // leg's DTL is empty once the scan finishes).
                self.vdevs[replacing_idx].kind = VdevKind::Mirror;
                let fresh_idx = self.vdevs[replacing_idx]
                    .children
                    .last()
                    .expect("a replacing node carries the fresh leg")
                    .get() as usize
                    - 1;
                self.vdevs[fresh_idx].dtl.lock().full_range(0);
            }
            ResilverCompletion::Replace {
                replacing_idx,
                old_idx,
                new_idx,
                old_guid,
                old_psize,
            } => {
                // The `replacing`, `old`, `new` nodes are contiguous in
                // pre-order (`replacing` at `replacing_idx`, its children
                // `old` then `new` at `old_idx` / `new_idx`). Promote `new`
                // into `replacing`'s slot and drop `replacing` + `old`: since
                // `new` takes over `replacing`'s exact index, the parent's
                // child pointer (which named `replacing`) now names `new` —
                // no renumbering is needed.
                debug_assert_eq!(new_idx, replacing_idx + 2, "new follows replacing + old");
                let new_parent = self.vdevs[replacing_idx]
                    .parent
                    .expect("a replacing node has a parent");
                // Free the old leg's labels (C `vdev_free` unlabels the leg).
                let old_dev = self.devices[old_idx]
                    .clone()
                    .expect("the old leg has a device");
                vdev_label_clear(old_dev.as_ref(), old_psize).map_err(zio_err)?;
                // Remove `old` (right after `replacing`), then the
                // `replacing` node. `new` (originally right after `old`) now
                // sits at `replacing_idx`.
                self.vdevs.remove(old_idx);
                self.devices.remove(old_idx);
                self.psizes.remove(old_idx);
                self.vdevs.remove(replacing_idx);
                self.devices.remove(replacing_idx);
                self.psizes.remove(replacing_idx);
                // The new leg is now at `replacing_idx`: re-parent it (its
                // stored `top` / `parent` still named the removed `replacing`
                // node), hand over the guid (top-replace, C `vdev.c:1482-1490`),
                // and empty its DTL (the fresh leg is a full replica now —
                // C the leg's DTL is empty once the scan finishes).
                let new = &mut self.vdevs[replacing_idx];
                let new_id = (replacing_idx as u64) + 1;
                new.parent = Some(new_parent);
                new.top = Some(if new_parent.get() == 1 {
                    NonZeroU64::new(new_id).expect("vdev id fits")
                } else {
                    new_parent
                });
                if let Some(g) = old_guid {
                    new.orig_guid = g;
                    new.guid = g;
                }
                new.dtl.lock().full_range(0);
                self.recompute_guids_and_reopen()?;
            }
        }
        // Re-commit the MOS config (C's trusted tree) to the **settled**
        // tree, then the identity (config + uberblock) to every leg
        // (C `vdev_config_sync`).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.commit_mos_config(txg_number)?;
        self.sync(time)?;
        // The executor's leg list is frozen: a new leg that is not a fan-out
        // leg missed this sync's C-MOS re-pack — copy from a good leg.
        self.catch_up_unreached_legs(fallback)?;
        Ok(())
    }

    /// Fault a leg (C `zpool fault <pool> <leg>` / `spa_vdev_fault`): the
    /// leg's state becomes `Faulted` (C `vdev_state_update`) and its
    /// [`crate::spa::executor::FaultedBlockIo`] flag is set, so the next
    /// I/O on that leg returns `BlockIoError::Io` — the row read path
    /// (RAID-Z combrec / DRAID per-group reconstruction) then serves the
    /// block from the surviving columns (the transparent-recovery path the
    /// rebuild / spare acceptance bar exercises).
    ///
    /// `path` is the leg's configured path (the pool-relative or absolute
    /// path the pool was created / imported with) — C `zpool fault`'s
    /// `zpool_lookup_vdev` lookup. The top's state is recomputed from its
    /// children (C `vdev_mirror_state_change` / `vdev_raidz_state_change` /
    /// `vdev_draid_state_change`): a draid top stays `Degraded` while its
    /// fault count is within the parity budget, `CantOpen` once past it.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf leg named `path` in the pool.
    pub fn fault_leg(&mut self, path: &str) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let leaf_idx = self
            .vdevs
            .iter()
            .position(|v| v.children.is_empty() && v.path.as_deref() == Some(path))
            .ok_or(Error::InvalidArgument)?;
        let flag = self
            .fault_flags
            .get(leaf_idx)
            .and_then(Option::as_ref)
            .ok_or(Error::InvalidArgument)?;
        // Flip the shared flag (C `vdev_state_update`'s child state change)
        // — the executor's `FaultedBlockIo` reads this on the next I/O.
        flag.store(true, core::sync::atomic::Ordering::Release);
        // The vdev state (C `vdev_state`): `Faulted` + `IoFailure` aux.
        crate::vdev::vdev_fault(&self.vdevs[leaf_idx]);
        // The top's state recomputed from its children (C
        // `vdev_mirror_state_change` / `vdev_raidz_state_change` /
        // `vdev_draid_state_change`). The top is the leaf's `top` ancestor
        // (the leaf's own `top` field, set at import — C `vd->vdev_top`).
        let top_idx = self.vdevs[leaf_idx].top.map(|t| t.get() as usize - 1);
        if let Some(top_idx) = top_idx {
            // Recompute the top's state from its children (C
            // `vdev_mirror_state_change` / `vdev_raidz_state_change` /
            // `vdev_draid_state_change`). The state_change fns take `&[Vdev]`
            // (owned slice) — since `Vdev` is not `Clone`, compute the
            // result inline instead (identical logic to the pub fns).
            let top = &self.vdevs[top_idx];
            let children_states: Vec<crate::vdev::VdevState> = top
                .children
                .iter()
                .map(|c| self.vdevs[c.get() as usize - 1].state())
                .collect();
            let (state, aux) = match top.kind {
                VdevKind::Mirror => {
                    let all_healthy = children_states.iter().all(|s| *s == crate::vdev::VdevState::Healthy);
                    let any_usable = children_states.iter().any(|s| *s == crate::vdev::VdevState::Healthy || *s == crate::vdev::VdevState::Degraded);
                    let s = if all_healthy { crate::vdev::VdevState::Healthy }
                              else if any_usable { crate::vdev::VdevState::Degraded }
                              else { crate::vdev::VdevState::Faulted };
                    (s, crate::vdev::VdevAux::None)
                }
                VdevKind::Raidz | VdevKind::Draid => {
                    let nparity = top.nparity as usize;
                    let faulted = children_states.iter().filter(|s| **s == crate::vdev::VdevState::Faulted || **s == crate::vdev::VdevState::CantOpen).count();
                    let degraded = children_states.iter().filter(|s| **s == crate::vdev::VdevState::Degraded).count();
                    let s = if faulted > nparity { crate::vdev::VdevState::CantOpen }
                              else if degraded + faulted != 0 { crate::vdev::VdevState::Degraded }
                              else { crate::vdev::VdevState::Healthy };
                    let a = if s == crate::vdev::VdevState::CantOpen { crate::vdev::VdevAux::NoReplicas } else { crate::vdev::VdevAux::None };
                    (s, a)
                }
                _ => (top.state(), top.r#dyn().aux),
            };
            // Re-set the top's state (C `vdev_state_update` for the top).
            self.vdevs[top_idx].set_state(state, aux, 0);
        }
        Ok(())
    }
}
