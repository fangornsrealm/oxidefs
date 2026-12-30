// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool accessors + dataset operations.

use super::*;
use alloc::boxed::Box;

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
            true,
        );
        nv.set_u64("size", self.data_region_size);
        nv.set_u64("allocated", self.dsl.used_space());
        nv.set_u64("free", self.dsl.free_space());
        // C `spa_config_generate` (spa.c:6924) → `spa_add_spares` (spa.c:6699):
        // the `spares` nvlist array on the `vdev_tree` root. The `zpool
        // status` `spares:` section renders from this (C `print_spares`,
        // zpool_main.c:10413). The `zpool status` renderer in
        // `oxidefs-user` reads `vdev_tree.spares` and renders each entry
        // with the C spare-state rule (zpool_main.c:2904-2910: `INUSE` for
        // `vs_aux == VDEV_AUX_SPARED`, `AVAIL` for a healthy spare).
        // C `spa_add_spares` (spa.c:6724-6735) stamps `CANT_OPEN`/`SPARED`
        // for a spare that has been swapped in (`spa_spare_exists` →
        // `aux_pool != 0`): the spare's device is now a leg of the pool.
        // The check is by **path** (not Arc pointer): `opool status` is a
        // fresh import — the `SpareInfo.dev` Arc and the leg's Arc are
        // different file handles, but the vdev table carries the same path.
        crate::spa::spare::attach_spares(&mut nv, &self.spares, |spare| {
            self
                .vdevs
                .iter()
                .any(|v| v.path.as_deref() == Some(spare.path.as_str()))
        });
        // C `spa_config_generate` (spa.c:6924-6930) → `spa_add_l2cache`
        // (spa.c:6746-6800, after `spa_add_spares`): the `l2cache` nvlist
        // array on the `vdev_tree` root — the `zpool status` `cache:`
        // section renders from it (C `print_l2cache`, zpool_main.c:10433).
        // A cache device is never a leg of the pool (C `spa_load_l2cache`
        // opens it outside the vdev tree), so the entries are always
        // rendered as active cache devices.
        crate::spa::l2cache::attach_l2cache(&mut nv, &self.l2cache);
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

    /// The pool's status config **without** the `feature_stats` MOS read
    /// (everything [`Self::status`] does, minus the one call that performs
    /// I/O — `dsl.feature_stats`). Identical in every other key: the same
    /// `vdev_tree` (data top + the special / log add-on tops as root
    /// children), the same `spares` / `l2cache` arrays, the same capacity
    /// surface.
    ///
    /// **Why this exists (the 2026-12-30 G-7 kernel-leg deadlock):**
    /// `dsl.feature_stats` opens the MOS feature ZAPs (`Zap::open` →
    /// `Zio::execute`), which in the kernel build dispatches a leaf onto
    /// the **deep** engine kworker (`oxidefs_kernel::deep::run_deep_raw`).
    /// The `PoolStats` ioctl handler (`handle_pool_stats`) runs *on* that
    /// deep worker, so the inner `Zio::execute` is a self-dispatch the
    /// deep worker is already servicing — a deadlock that the 30 s
    /// dispatch timeout surfaces as
    /// `FATAL — engine dispatch timed out after 30 s (kworker parked /
    /// dead)` and the subsequent `rmmod` then blocks in D state behind
    /// the parked worker. The `create` and data-plane paths do no such
    /// MOS read (verified: create mirror + special + data plane md5-MATCH
    /// in the kernel leg), so they are unaffected.
    ///
    /// The `feature_stats` nvlist is the `zpool status` `FEAT_DISABLED`
    /// gate (C `libzfs zpool_status_reason`); a healthy pool carries all
    /// module features and the block is suppressed — omitting the key
    /// renders **exactly the same** output for the pools this module
    /// creates (C-equivalent to a pre-features / broken pool, which the
    /// `if let Ok(…)` already tolerates). The C `zpool status`
    /// `special:` / `logs:` / `spares:` sections (G-7) render from the
    /// `vdev_tree` + `spares` / `l2cache` keys, all of which this method
    /// still emits.
    #[must_use]
    pub fn status_no_io(&self) -> Nvlist {
        let top_idx = if self.vdevs[0].children.len() == 1 {
            self.vdevs[0].children[0].get() as usize - 1
        } else {
            0
        };
        let txg = self.txg.lock().current_txg();
        let mut nv = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg,
            POOL_STATE_ACTIVE,
            self.create_txg,
            self.dsl.metaslab_array_obj(),
            self.vdevs[top_idx].guid,
            true,
        );
        nv.set_u64("size", self.data_region_size);
        nv.set_u64("allocated", self.dsl.used_space());
        nv.set_u64("free", self.dsl.free_space());
        crate::spa::spare::attach_spares(&mut nv, &self.spares, |spare| {
            self
                .vdevs
                .iter()
                .any(|v| v.path.as_deref() == Some(spare.path.as_str()))
        });
        crate::spa::l2cache::attach_l2cache(&mut nv, &self.l2cache);
        // Stamp `vdev_stats` (the `zpool status` STATE / READ / WRITE /
        // CKSUM columns) on the tree: `vdev_config_generate` (label-only)
        // does not, and the renderer reads `vdev_stats[1]` (VS_STATE) to
        // decide ONLINE vs UNKNOWN (a missing array renders UNKNOWN —
        // the 2026-12-30 kernel-leg `state: UNKNOWN` gap). The server
        // leg stamps the same array on import (`inject_vdev_stats`,
        // `oxidefs-server/spa_engine.rs`); this is the engine-leg
        // equivalent — HEALTHY (7) for every vdev, with each vdev's live
        // checksum-error count folded into CKSUM (index 22) from the
        // in-memory vdev table (no I/O). The `spares` / `l2cache`
        // entries attach their own arrays (`attach_spares` /
        // `attach_l2cache`), and are stamped below (they are root
        // children of the `vdev_tree`, reached by the recursion).
        let tree = nv
            .get_nvlist("vdev_tree")
            .map(|t| inject_vdev_stats_live(t.clone(), &self.vdevs))
            .expect("vdev_config_generate always emits a vdev_tree");
        nv.set_nvlist("vdev_tree", tree);
        // `version = 0`: `status` (the feature-capable path) stamps
        // `SPA_VERSION`, which arms the renderer's `FEAT_DISABLED` gate
        // (a pool with `version >= SPA_VERSION_FEATURES` and a
        // `feature_stats` nvlist shorter than the build's feature table —
        // or none at all — renders the "Some supported and requested
        // features are not enabled" block). This method has no
        // `feature_stats` by design, so report a pre-features version:
        // the gate is suppressed and the render is identical (the
        // `version` key is display-only — nothing in the engine reads it
        // back).
        nv.set_u64("version", 0);
        nv
    }

    /// The pool's dataset layer (C `spa->spa_dsl`).
    #[must_use]
    /// The pool's registered hot spares (C `spa->spa_spares.sav_vdevs[]`):
    /// the `SpaPool::replace` bridge cross-references a replace's new device
    /// against this list to run the "spare in" path (C
    /// `zpool_find_vdev`'s `avail_spare` gate — a replace whose new device
    /// is a registered spare activates it, `spa_spare_activate`).
    #[must_use]
    pub fn spares(&self) -> &[crate::spa::spare::SpareInfo] {
        &self.spares
    }

    pub const fn dsl(&self) -> &DslPool {
        &self.dsl
    }

    /// Mutable access to the pool's dataset layer. Pair with
    /// [`Self::sync`] to commit any queued sync tasks.
    #[must_use]
    pub fn dsl_mut(&mut self) -> &mut DslPool {
        &mut self.dsl
    }
    // `Box<DslPool>` auto-deref keeps both returning `&DslPool` /
    // `&mut DslPool` unchanged.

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
    pub fn datasets(&self) -> &BTreeMap<u64, Box<DslDataset>> {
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
    ///
    /// The 2026-12-20 double-fault class (8 KiB kernel stack, no guard
    /// page): `DslPool::destroy_dataset` is the heaviest record op (C
    /// `dsl_dataset_destroy` → `free_dataset` → `destroy_deadlist` → the
    /// MOS I/O leaf — a single-execution path of ~6.7 KiB *below* the
    /// ioctl's `dispatch → BorrowedNvlist → Spa` frames, ~7.3 KiB). Running
    /// it inline on the ioctl thread (2664 + 3032 + … + 6.7 KiB) is the
    /// 14.5 KiB `oxidefs_engine_dispatch` chain that double-faults. This
    /// wrapper therefore dispatches the body to a **deep worker** (16
    /// workers, fresh 8 KiB kernel stack) — the C `dp_sync_taskq`
    /// equivalent — exactly as [`Self::open`]/[`Self::create`] already do
    /// (`open_deep_fn` / `create_deep_fn`). The ioctl thread only pays the
    /// dispatch + wait frame; the worker's fresh stack runs the destroy
    /// body + leaf.
    ///
    /// Deadlock-free: the destroy body runs inline I/O
    /// (`z.execute(executor)`, no worker barrier) and never re-dispatches,
    /// so the deep worker cannot self-wait. `Spa: Send` is asserted by the
    /// compiler at the `run_deep_raw` call site (the `*mut Spa` hand-off
    /// is the same model as [`Self::sync`]). The host build runs the
    /// trampoline inline (the tests' no-op contract, R7), so the 1507-test
    /// suite exercises the body exactly as before.
    pub fn destroy_dataset(&mut self, name: &str, recursive: bool, defer: bool) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        use oxidefs_kernel::deep as oxdeep;

        // The heap-resident hand-off (R6: a named, heap-resident context,
        // no closure). `spa: *mut Spa` — the caller holds `&mut self` for
        // the whole dispatch (unique access; the `UserPinGuard` at the
        // ioctl entry pins the module, so `rmmod` cannot free it
        // mid-dispatch). `name` is owned by the worker (the caller moves
        // it in). `Spa: Send` is asserted by the compiler at the
        // `run_deep_raw` call site (the same model as `Spa::sync`).
        // `name` is owned by the worker (the caller borrows it here; the
        // `String::from` copies it across the thread hand-off — the same
        // model as `Spa::sync`'s `time: &dyn TimeSource` hand-off).
        let args = Box::new(DeepDestroyArgs {
            spa: self as *mut Spa,
            name: String::from(name),
            recursive,
            defer,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        let result_ptr = oxdeep::run_deep_raw(destroy_dataset_deep_fn, args_raw);
        let result_ptr = result_ptr as usize;
        if result_ptr & 1 != 0 {
            // Err: reconstruct the `Box<Error>` (clear the tag bit).
            let e_ptr = (result_ptr & !1) as *mut Error;
            let e = unsafe { *Box::from_raw(e_ptr) };
            Err(e)
        } else if result_ptr == 0 {
            Ok(())
        } else {
            // Defensive: a trampoline bug (untagged non-null pointer).
            Err(Error::Io)
        }
    }

    /// The deep `Spa::destroy_dataset` body — byte-for-byte the C
    /// `dsl_dataset_destroy` record op that used to live inline in
    /// `destroy_dataset`. Runs on a deep worker's fresh 8 KiB kernel stack
    /// in the kernel build (via the wrapper's dispatch); inline in the
    /// host build (the tests' no-op contract, R7). The refactor is
    /// dispatch-only — the logic is unchanged.
    pub(super) fn destroy_dataset_inner(&mut self, name: &str, recursive: bool, defer: bool) -> OxideResult<()> {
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

    /// Promote a clone to the head (C `zfs promote` →
    /// `dsl_dataset_promote`): the clone becomes the head, the origin head
    /// becomes a clone of the (renamed) snapshot. Record-level — the SPA
    /// backend has no per-dataset vdev to claim (see [`Self::clone`]).
    /// At the current txg, from the composition root's time source.
    pub fn promote(&mut self, name: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        self.dsl
            .promote_dataset(name, Txg::from_u64(self.txg.lock().ensure_open_txg()))
    }

    /// Take a user hold on the snapshot `name` (C `zfs hold` →
    /// `dsl_dataset_user_hold`) at the current txg. The composition root's
    /// time source is the wall-clock hold moment (C's `gethrestime_sec()`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`crate::dsl::user_hold`].
    pub fn user_hold(&mut self, name: &str, tag: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let secs = time.wallclock_ns() / NANOS_PER_SEC;
        self.dsl.set_now(secs);
        let dsobj = self.resolve_dsobj(name)?;
        crate::dsl::user_hold(
            &mut self.dsl,
            dsobj,
            tag,
            secs,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Release a user hold from the snapshot `name` (C `zfs release` →
    /// `dsl_dataset_user_release`) at the current txg.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`crate::dsl::user_release`].
    pub fn user_release(
        &mut self,
        name: &str,
        tag: &str,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        let dsobj = self.resolve_dsobj(name)?;
        crate::dsl::user_release(
            &mut self.dsl,
            dsobj,
            tag,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// `zfs hold -r <tag> <head>@<snap>` (C `zfs_hold` over the head's
    /// filesystem tree): hold `tag` on the head snapshot and every
    /// descendant `child@snap` that exists — all-or-nothing (C
    /// `dsl_dataset_user_hold`'s check phase). A zero-entry collection is
    /// [`Error::DatasetNotFound`] (C `zfs_hold`'s ENOENT).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`crate::dsl::user_hold_many`].
    pub fn user_hold_recursive(
        &mut self,
        snap_name: &str,
        tag: &str,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        let secs = time.wallclock_ns() / NANOS_PER_SEC;
        self.dsl.set_now(secs);
        let dsobjs = self.recursive_snap_dsobjs(snap_name)?;
        if dsobjs.is_empty() {
            return Err(Error::DatasetNotFound);
        }
        crate::dsl::user_hold_many(
            &mut self.dsl,
            &dsobjs,
            tag,
            secs,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// `zfs release -r <tag> <head>@<snap>` (C `zfs_release` over the head's
    /// filesystem tree): release `tag` from the head snapshot and every
    /// descendant snapshot that is held; an empty release set reports the
    /// last node's error (C `ha.error`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`crate::dsl::user_release_many`].
    pub fn user_release_recursive(
        &mut self,
        snap_name: &str,
        tag: &str,
        time: &dyn TimeSource,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        self.dsl.set_now(time.wallclock_ns() / NANOS_PER_SEC);
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.dsl.resolve_name(head)?;
        crate::dsl::user_release_many(
            &mut self.dsl,
            &full_head,
            snap,
            tag,
            Txg::from_u64(self.txg.lock().ensure_open_txg()),
        )
    }

    /// Resolve a caller name (`pool/...` or relative) to its dataset object
    /// id (C `zfs_open`'s dataset lookup).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    fn resolve_dsobj(&self, name: &str) -> OxideResult<u64> {
        let full = self.dsl.resolve_name(name)?;
        self.dsl
            .dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)
    }

    /// The dsobjs of every node in `snap_name`'s head tree carrying the
    /// snapshot (C `zfs_iter_filesystems_v2` over the truncated head): head
    /// first, then the descendants in name order; a node without the
    /// snapshot is skipped (C adds each "if it exists").
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` has no `head@snap` form;
    /// - [`Error::DatasetNotFound`] — the head dataset is missing.
    fn recursive_snap_dsobjs(&self, snap_name: &str) -> OxideResult<Vec<u64>> {
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.dsl.resolve_name(head)?;
        let heads = self.dsl.descendants_of(&full_head)?;
        let mut dsobjs = Vec::new();
        for fs in &heads {
            let snap_full = format!("{fs}@{snap}");
            if let Some(ds) = self.dsl.dataset_by_name(&snap_full) {
                dsobjs.push(ds.dsobj);
            }
        }
        Ok(dsobjs)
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
                enabled.push(String::from(crate::dsl::feature::feature_uname(f.guid)));
            }
        }
        if !enabled.is_empty() {
            self.sync(time)?;
        }
        Ok(enabled)
    }
}

// ─────────────────────────────────────────────────────────────────────
// The `Spa::destroy_dataset` deep-worker trampoline (the 2026-12-20
// stack-frame fix — the C `dp_sync_taskq` equivalent for the heaviest
// record op, `dsl_dataset_destroy`).
//
// The host build runs this inline (the tests' no-op contract, R7) — the
// trampoline body is identical in both builds; only the dispatch differs
// (`run_deep_raw` is a no-op in the host build).
// ─────────────────────────────────────────────────────────────────────

/// The heap-resident `DeepDestroyArgs` the deep-worker trampoline
/// reconstructs its `&mut Spa` / `name` / `recursive` / `defer` from
/// (R6: a named, heap-resident context, no closure).
///
/// `spa: *mut Spa` — the caller holds `&mut self` for the whole dispatch
/// (unique access; the `UserPinGuard` at the ioctl entry pins the module
/// for the whole ioctl, so `rmmod` cannot free it mid-dispatch).
/// `name: String` is owned by the worker. `Spa: Send` is asserted by the
/// compiler at the `run_deep_raw` call site.
struct DeepDestroyArgs {
    spa: *mut Spa,
    name: String,
    recursive: bool,
    defer: bool,
}

/// The trampoline (R6: a *named* fn, no captures). Reconstructs the
/// `DeepDestroyArgs`, calls `Spa::destroy_dataset_inner`, and returns the
/// result as a tagged heap pointer (the same Ok/Err encoding as
/// `open_deep_fn` / `spa_sync_deep_fn`): Ok = 0, Err = a `Box<Error>`
/// pointer tagged with bit 0.
///
/// # Safety
///
/// - `arg` must be a valid `*mut DeepDestroyArgs` (the caller's
///   `Box<DeepDestroyArgs>`).
/// - `DeepDestroyArgs.spa` must point to a valid `Spa` the caller holds
///   `&mut` access to (unique — no other thread can use the pool
///   mid-destroy).
/// Stamp `vdev_stats` (the `zpool status` STATE / CKSUM columns) on `nv`
/// and every `children` node, from the live in-memory vdev table (the
/// engine-leg equivalent of the server leg's `inject_vdev_stats`, which
/// does the same on import). Every node starts HEALTHY (VS_STATE = 7,
/// `vdev_state_to_name` → `ONLINE`); a node whose `guid` matches a vdev
/// in `vdevs` carries that vdev's live checksum-error count in CKSUM
/// (index 22, zero for the common healthy path) and its live DTL size
/// (`vdev_dtl_bytes`, C `zpool status -v`). No I/O: both fields are
/// in-memory counters (`vdev.stats` / `vdev.dtl`), so this is safe in
/// the kernel deep-kworker context (the G-7 box-killer was a MOS read —
/// `Zio` dispatch — and this function performs none).
fn inject_vdev_stats_live(mut nv: Nvlist, vdevs: &[Vdev]) -> Nvlist {
    const VS_STATE: usize = 1;
    const VS_CHECKSUM_ERRORS: usize = 22;
    const VDEV_STATS_LEN: usize = 35;
    let mut stats = [0u64; VDEV_STATS_LEN];
    stats[VS_STATE] = 7; // VDEV_STATE_HEALTHY (ONLINE)
    if let Some(guid) = nv.get_u64("guid") {
        if let Some(vdev) = vdevs.iter().find(|v| v.guid == guid) {
            stats[VS_CHECKSUM_ERRORS] = vdev.stats.lock().checksum_errors;
            let dtl_bytes = vdev.dtl.lock().size_bytes();
            if dtl_bytes != 0 {
                nv.set_u64("vdev_dtl_bytes", dtl_bytes);
            }
        }
    }
    nv.set_u64_array("vdev_stats", &stats);
    if let Some(children) = nv.get_nvlist_array("children") {
        let mut cloned = children.to_vec();
        for child in &mut cloned {
            *child = inject_vdev_stats_live(core::mem::take(child), vdevs);
        }
        nv.set_nvlist_array("children", cloned);
    }
    nv
}

extern "C" fn destroy_dataset_deep_fn(arg: *mut core::ffi::c_void) -> isize {
    // SAFETY: see `destroy_dataset_deep_fn`'s caller (`Spa::destroy_dataset`
    // dispatch site): `arg` is a valid `Box<DeepDestroyArgs>` with unique
    // `&mut Spa` access held for the whole dispatch.
    unsafe {
        let a: Box<DeepDestroyArgs> = Box::from_raw(arg as *mut DeepDestroyArgs);
        let spa = &mut *a.spa;
        let result = spa.destroy_dataset_inner(&a.name, a.recursive, a.defer);
        drop(a);
        match result {
            Ok(()) => 0,
            Err(e) => (Box::into_raw(Box::new(e)) as isize) | 1,
        }
    }
}
