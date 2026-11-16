// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool accessors + dataset operations.

use super::*;

impl Spa {
    /// Pool status: the current pool config (C `spa_get_stats` /
    /// `spa_config_generate`), plus the capacity surface (C
    /// `spa_pool_size` / `spa_free` / `spa_space_update`):
    ///
    /// - `size` — the pool's address space (one leg's data region; a
    ///   mirror's is bounded by its smallest leg);
    /// - `allocated` / `free` — from the pool's data layers (C
    ///   `dsl_pool_space_used` / `dsl_pool_free_space`).
    #[must_use]
    pub fn status(&self) -> Nvlist {
        // Display only (no leg owns this config): the head `guid` is the
        // top vdev's guid (leaf == top for the single-disk pools here).
        let top_idx = if self.vdevs[0].children.len() == 1 {
            self.vdevs[0].children[0].get() as usize - 1
        } else {
            0
        };
        let mut nv = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            self.txg.lock().current_txg(),
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[top_idx].guid,
        );
        nv.set_u64("size", self.data_region_size);
        nv.set_u64("allocated", self.dsl.used_space());
        nv.set_u64("free", self.dsl.free_space());
        // The pool's `feature_stats` (C `spa_get_stats` unconditionally calls
        // `spa_add_feature_stats`): the `zpool status` `FEAT_DISABLED` gate
        // (libzfs `zpool_status_reason`) reads this key — a healthy pool
        // carries all module features, so the block is suppressed. A read
        // failure omits the key, which is C-equivalent (a pre-features /
        // broken pool shows the block) and keeps `status()` infallible.
        let txg = self.txg.lock().current_txg();
        if let Ok(features) = self.dsl.feature_stats(Txg::from_u64(txg)) {
            nv.set_nvlist("feature_stats", features);
        }
        nv
    }

    /// The pool's dataset layer (C `spa->spa_dsl`).
    #[must_use]
    pub const fn dsl(&self) -> &DslPool {
        &self.dsl
    }

    /// Mutable access to the pool's dataset layer. Pair with
    /// [`Self::sync`] to commit any queued sync tasks.
    #[must_use]
    pub fn dsl_mut(&mut self) -> &mut DslPool {
        &mut self.dsl
    }

    /// The pool's free space (C `dsl_pool_free_space`).
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.dsl.free_space()
    }

    /// The pool's used space (C `dsl_pool_space_used`).
    #[must_use]
    pub fn used_space(&self) -> u64 {
        self.dsl.used_space()
    }

    /// Space a new write may still use (C `dsl_pool_space_available`).
    #[must_use]
    pub fn space_available(&self) -> u64 {
        self.dsl.space_available()
    }

    /// The pool's `spa_max_alloc` (C `vdev_spa_set_alloc`, module/zfs/
    /// vdev.c:1593/2422): the max over the pool's top vdevs of
    /// `vdev_get_min_alloc` — `1 << ashift` for every top kind OX builds
    /// (file / disk / mirror / RAID-Z carry `vdev_op_min_alloc == NULL` in
    /// the 2.4.4 ops tables — vdev_raidz.c:5489; only dRAID overrides, and
    /// OX refuses dRAID), floored at `SPA_MINBLOCKSIZE` (512). This is the
    /// `asize` C's `zfs create -V` default `volblocksize` loop runs on
    /// (`ZPOOL_CONFIG_MAX_ALLOC`, spa_config.c:376; `default_volblocksize`,
    /// cmd/zfs/zfs_main.c:999-1000).
    #[must_use]
    pub fn max_alloc(&self) -> u64 {
        const SPA_MINBLOCKSIZE: u64 = 512;
        let mut max_alloc = SPA_MINBLOCKSIZE;
        for &top in &self.vdevs[0].children {
            // `children` ids are 1-based flat indices into `self.vdevs`
            // (same convention as `status()` above).
            let top = &self.vdevs[top.get() as usize - 1];
            let min_alloc = 1u64 << top.r#dyn().ashift;
            if min_alloc > max_alloc {
                max_alloc = min_alloc;
            }
        }
        max_alloc
    }

    /// `dsobj`'s own available space (C `dsl_get_available`) — the
    /// `zfs list AVAIL` / `zfs get available` display value (the dir walk +
    /// the `refreservation` headroom − the `refquota` cap), distinct from the
    /// write-gate [`Self::space_available`].
    #[must_use]
    pub fn dataset_available(&self, dsobj: u64) -> u64 {
        self.dsl.dataset_available(dsobj)
    }

    /// The pool's datasets: `dsobj → dataset` (C `dp_map`).
    #[must_use]
    pub fn datasets(&self) -> &BTreeMap<u64, DslDataset> {
        self.dsl.datasets()
    }

    /// Create a dataset under the pool root at the current txg (C
    /// `zfs create` → `dsl_dataset_create`). The composition root's time
    /// source seeds the record's `ds_creation_time` (C's
    /// `gethrestime_sec()` at create, dsl_dataset.c:1208 — O4 D2).
    pub fn create_dataset(&mut self, name: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl
            .create_dataset(name, Txg::from_u64(self.txg.lock().ensure_open_txg()))
    }

    /// Create a volume dataset under the pool root at the current txg (C
    /// `zfs create -V -s <size>` → `dsl_dataset_create` +
    /// `dsl_dataset_diduse_space`): the whole `volsize` is reserved up
    /// front, the volume data object carries `dblksz == volblocksize` and
    /// the `{volsize, volblocksize}` bonus. See
    /// [`DslPool::create_volume`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`DslPool::create_volume`].
    pub fn create_volume(
        &mut self,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        time: &dyn TimeSource,
    ) -> OxideResult<u64> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl.create_volume(
            name,
            volsize,
            volblocksize,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Set `name`'s `refreservation` at the current txg (C `zfs set` →
    /// `dsl_dataset_set_refreservation`; the C `zfs create -V` sets the
    /// synthetic `zvol_volsize_to_reservation` value this way at create
    /// time — zfs_main.c:1250-1272). The value is the pool's guaranteed
    /// minimum for the dataset; a value past the pool's available space is
    /// the C ENOSPC.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::DatasetNotFound`] — no dataset with the name;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space.
    pub fn set_refreservation(
        &mut self,
        name: &str,
        value: u64,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let full = self.dsl.resolve_name(name)?;
        let dsobj = self
            .dsl
            .dataset_by_name(&full)
            .ok_or(Error::DatasetNotFound)?
            .dsobj;
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        crate::dsl::prop_set_refreservation(
            &mut self.dsl,
            dsobj,
            value,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Create an **encrypted** dataset under the pool root (C `zfs create
    /// -o encryption=<cipher>`) at the current txg: the dataset record plus
    /// the wrapped key bundle (the hidden `keydata` property) generated
    /// under the caller's raw root key. See
    /// [`DslPool::create_dataset_crypt`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — a non-cipher `crypt` or a mis-sized
    ///   root key;
    /// - as [`Self::create_dataset`].
    pub fn create_dataset_crypt(
        &mut self,
        name: &str,
        crypt: crate::crypt::ZioCrypt,
        root_key: &[u8],
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl.create_dataset_crypt(
            name,
            crypt,
            root_key,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Create a snapshot at the current txg (C `zfs snapshot` →
    /// `dsl_dataset_create_snapshot` → `dsl_dataset_snapshot_sync`): the
    /// pool's open txg stamps the record, never a caller-supplied one (a
    /// stale txg would misorder the head's snapshot chain against the
    /// pool's last sync). The time source seeds the snapshot's
    /// `ds_creation_time` (C's `gethrestime_sec()`, dsl_dataset.c:1774).
    pub fn snapshot(&mut self, name: &str, tag: &str, time: &dyn TimeSource) -> OxideResult<u64> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl
            .snapshot(name, tag, Txg::from_u64(self.txg.lock().ensure_open_txg()))
    }

    /// Destroy a dataset of the pool at the current txg (C
    /// `zfs destroy` → `dsl_dataset_destroy`).
    pub fn destroy_dataset(&mut self, name: &str, recursive: bool, defer: bool) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.destroy_dataset(
            name,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
            recursive,
            defer,
        )
    }

    /// Clone a snapshot into a new writable dataset (C `zfs clone` →
    /// `dsl_dataset_create` + `dsl_clone`): the clone shares all blocks with
    /// the origin (COW) — its record stamps `dd_origin_obj` = the snapshot.
    /// At the current txg, from the composition root's time source (C
    /// `gethrestime_sec()` at clone, dsl_dataset.c:1208 — O4 D2).
    pub fn clone(
        &mut self,
        origin_snap: &str,
        target: &str,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl.clone_dataset(
            origin_snap,
            target,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Enable one pool feature (C `zpool set feature@<name>=enabled` →
    /// `spa_feature_enable` → `feature_enable_sync`): enable it (and its
    /// dependencies) at the current txg, then commit.
    ///
    /// Returns `true` when the feature was newly enabled, `false` when it was
    /// already present (C's no-op branch).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the feature is not in the pool's feature
    ///   table;
    /// - as [`DslPool::feature_enable`] and [`Self::sync`].
    pub fn enable_feature(&mut self, guid: &str, time: &dyn TimeSource) -> OxideResult<bool> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let newly = self
            .dsl
            .feature_enable(guid, Txg::from_u64(self.txg.lock().ensure_open_txg()))?;
        if newly {
            self.sync(time)?;
        }
        Ok(newly)
    }

    /// Enable every pool feature `zpool upgrade` would (C `upgrade_enable_all`,
    /// zpool_main.c): iterate the table in registration order, skip the
    /// `NO_UPGRADE` features and the already-enabled, and enable the rest — a
    /// single commit at the end.
    ///
    /// Returns the names newly enabled (C `zpool upgrade`'s display names,
    /// C `zfeature_uname`), in that order — empty for a pool whose
    /// features are all already enabled (the `zpool upgrade` "already has all
    /// supported and requested features enabled" path).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as [`Self::enable_feature`].
    pub fn upgrade_features(&mut self, time: &dyn TimeSource) -> OxideResult<Vec<String>> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let txg = Txg::from_u64(self.txg.lock().ensure_open_txg());
        let mut enabled = Vec::new();
        for f in crate::dsl::feature::POOL_FEATURES {
            if f.no_upgrade {
                continue;
            }
            if self.dsl.feature_enable(f.guid, txg)? {
                enabled.push(crate::dsl::feature::feature_uname(f.guid).to_owned());
            }
        }
        if !enabled.is_empty() {
            self.sync(time)?;
        }
        Ok(enabled)
    }
}
