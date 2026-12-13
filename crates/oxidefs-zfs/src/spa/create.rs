// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool creation (C `spa_create` / `vdev_create`).

use super::*;

use alloc::boxed::Box;

impl Spa {
    /// Create a new RAID-Z pool over `leaves` with `nparity` parity columns
    /// (C `zpool create raidz <parity>… <data>…`).
    ///
    /// `nparity` is `1..=3` (C `VDEV_RAIDZ_MAXPARITY`); the first `nparity`
    /// legs are the parity columns and the rest are data. The pool needs at
    /// least `nparity + 1` legs (one data column plus the parity) — C
    /// `vdev_raidz_open`'s `EINVAL` on `vdev_children < nparity + 1`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] — a parity outside `1..=3`, or fewer than
    /// `nparity + 1` legs (C "invalid vdev specification");
    /// plus [`Self::create`]'s errors.
    pub fn create_raidz(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        nparity: u8,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let max = crate::vdev::raidz_math::VDEV_RAIDZ_MAXPARITY as u8;
        if nparity < 1 || nparity > max || leaves.len() < nparity as usize + 1 {
            return Err(Error::InvalidArgument);
        }
        Self::create_impl(name, leaves, nparity, time, entropy)
    }

    /// Create a new pool over `leaves` (each `(path, kind, device, psize)`).
    ///
    /// Each leaf kind must be [`VdevKind::Disk`] or [`VdevKind::File`]; one
    /// leaf produces `root → leaf`; more than one produces `root → mirror →
    /// leaves` (the MVP surface). Use [`Self::create_raidz`] for a RAID-Z
    /// pool (`root → raidz → leaves`).
    ///
    /// Mirrors the C create path: build the vdev table, open the vdevs, open
    /// txg 1, generate the config, then the duplicate-leg check and the
    /// per-leaf in-use check; then
    /// `dsl_pool_create` (the MOS + name map + root dataset, written to the
    /// data region); then — per leaf — `vdev_label_init` and
    /// `vdev_config_sync` (even labels → uberblock → odd labels). The data
    /// lands before the identity: the pool is importable only after the
    /// final config sync has written the real uberblock.
    pub fn create(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::create_impl(name, leaves, 0, time, entropy)
    }

    /// The shared create body. `parity == 0` is the mirror/single surface;
    /// `parity > 0` builds a RAID-Z pool (see [`Self::create_raidz`]).
    ///
    /// 15.17 — split into two functions to reduce the kernel stack frame.
    /// The previous single function was 4,456 B of stack (measured at
    /// `c048715b`); the `create_pool` chain totaled 16,344 B on a 16,384 B
    /// kworker stack → overflow. The first half (setup: validate, vdev table,
    /// guid sums, open, txg, uberblock, checks) is now `create_setup`, and
    /// the second half (DSL + labels) is `create_dsl_and_labels`. Each half
    /// has fewer live locals at any point, so the compiler can keep the
    /// frame smaller. The split is at a natural boundary: after the in-use
    /// check, before the data-region / MOS-config computation.
    #[inline(never)]
    pub(super) fn create_impl(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        parity: u8,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        // ── Phase 1: setup (validate, vdev table, open, txg, uberblock) ──
        let setup = Self::create_setup(name, leaves, parity, time, &entropy)?;
        // ── Phase 2: DSL + labels (the deep engine path) ──────────────
        Self::create_dsl_and_labels(setup, entropy)
    }

    /// Phase 1 of `create_impl` (15.17): validate the leaves, build the vdev
    /// table (root → mirror/raidz → leaves), compute guid sums, open the
    /// vdevs, open txg 1, build the uberblock, and run the duplicate-leg and
    /// in-use checks. Returns the computed state for Phase 2.
    ///
    /// This function's frame is small: it has no `DslPool`, no `mos_config`,
    /// no `config_packed`, no `label_leaves`, no `rollback` — those live in
    /// Phase 2. The vdev table (`vdevs`/`devices`/`psizes`) and the
    /// uberblock (`ub`) are heap-backed (the `Vec`/`Uberblock` values are
    /// small: a pointer + length + capacity, and a fixed-size struct).
    #[inline(never)]
    fn create_setup(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        parity: u8,
        time: &dyn TimeSource,
        entropy: &Arc<dyn EntropySource>,
    ) -> OxideResult<CreateSetup> {
        if name.is_empty() || leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // Only disk and file leaves can be created (OpenZFS `S_ISBLK` vs
        // `S_ISREG`); the rest of the kind set is import-only / refused.
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        let pool_guid = random_guid(&entropy);
        // The constants 1 and 2 always fit; the `let-else` form keeps the
        // conversion panic-free (a panic here would be a kernel oops).
        let Ok(top_id) = NonZeroU64::try_from(2) else {
            return Err(Error::InvalidArgument);
        };
        let Ok(root_id) = NonZeroU64::try_from(1) else {
            return Err(Error::InvalidArgument);
        };

        // ── Flat pre-order vdev table (root at index 0) ──────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        let mut root = Vdev::new_root()?;
        root.guid = pool_guid;
        vdevs.push(root);
        devices.push(None);
        psizes.push(0);

        if parity == 0 && leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
            // Single-leaf pool: the leaf is its own vdev top.
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            vdevs.push(leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        } else if parity > 0 {
            // A RAID-Z top (C `zpool create raidz`): `root → raidz → legs`.
            // The first `parity` legs are the parity columns, the rest data
            // (the legs keep the user's config order; the executor maps window
            // `0..parity` → parity, `parity..` → data).
            let mut raidz = crate::vdev::raidz::raidz_new(None, random_guid(&entropy))?;
            raidz.nparity = parity;
            raidz.top = Some(top_id); // the raidz is its own top
            raidz.parent = Some(root_id);
            vdevs.push(raidz);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let raidz_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - raidz_idx - 1);
            for i in raidz_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[raidz_idx].children = children;
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = random_guid(&entropy);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            vdevs.push(mirror);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let mirror_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - mirror_idx - 1);
            for i in mirror_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[mirror_idx].children = children;
        }
        vdevs[0].children = vec![top_id];

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────────────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i])?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // ── txg 1 ────────────────────────────────
        let txg = Arc::new(Mutex::new(TxgManager::new(name)));
        let txg_number = txg.lock().open().lock().number;

        // ── uberblock (the first `spa_sync`'s payload) ──────────────────
        let mut ub = Uberblock::new();
        // C `spa_create` seeds the template with `spa_uberblock.ub_version =
        // version` (SPA_VERSION); `uberblock_update` deliberately leaves
        // `ub_version` alone, so the stamped value survives into every sync.
        ub.ub_version = crate::vdev::label::SPA_VERSION;
        ub.update(
            txg_number,
            vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        // ── In-call duplicate leaves (C: `zpool create` rejects the same
        //    device twice) ────────────────────────────────────
        // The per-leaf `vdev_inuse` check below only sees *existing*
        // labels; a device passed as two legs of one create is still
        // fresh at check time, so detect the shared allocation before
        // anything is written (the old label-first ordering caught this
        // as a side effect of leg 1's label write).
        let legs_arcs: Vec<&Arc<dyn BlockIo>> = devices.iter().flatten().collect();
        for i in 0..legs_arcs.len() {
            for j in (i + 1)..legs_arcs.len() {
                if Arc::ptr_eq(legs_arcs[i], legs_arcs[j]) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── Per leaf: in-use check (C `vdev_inuse` ordering) ────────
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                if vdev_label_read_best_config(dev.as_ref(), psizes[i])
                    .map_err(zio_err)?
                    .is_some()
                {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── Phase 1 complete: return the computed state for Phase 2 ────
        // (15.17 — the DSL + labels phase moved to `create_dsl_and_labels`,
        // which has its own (smaller) stack frame. The `CreateSetup` struct
        // carries the heap-backed state (the `Vec`s and `Arc`s are
        // pointers, not the data — the data is already on the heap).)
        let now = time.wallclock_ns() / NANOS_PER_SEC;
        Ok(CreateSetup {
            name: name.to_string(),
            pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: ub,
            now,
        })
    }

    /// Phase 2 of `create_impl` (15.17): compute the data region, generate
    /// the MOS config, call `DslPool::create_with_config` (the deep engine
    /// path), assemble + sync the MOS root, write the per-leaf labels, and
    /// construct the final `Spa`. This function's frame is smaller than the
    /// old single `create_impl` because it does not carry Phase 1's locals
    /// (the vdev table is *received* as a parameter, not built here, and the
    /// `mos_config`/`config_packed`/`label_leaves`/`rollback` locals are
    /// scoped to this function's body).
    #[inline(never)]
    /// Phase 2 of the pool create (15.18): the two-sub-phase dispatcher —
    /// kept minimal so its frame is tiny (kernel stack budget, M3).
    #[inline(never)]
    fn create_dsl_and_labels(
        setup: CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let phase = Self::create_mos(&setup, entropy)?;
        Self::create_labels(setup, phase)
    }

    /// Phase 2a of the pool create (15.18): write the MOS + C-root to the
    /// data region — the deep path (`DslPool::create_with_config` →
    /// `assemble_mos_root` → `sync` → `persist_superblock`).
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn create_mos(
        setup: &CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<MosPhase>> {
        let name = setup.name.as_str();
        let pool_guid = setup.pool_guid;
        let vdevs = &setup.vdevs;
        let devices = &setup.devices;
        let psizes = &setup.psizes;
        let txg_number = setup.txg_number;
        let now = setup.now;
        let mut ub = setup.uberblock.clone();


        // ── The pool's data layers (C `spa_create` → `dsl_pool_create`) ─
        // The MOS (objset 1), the name map, and the root dataset are
        // written to the data region *before* the pool's identity is
        // committed to the labels — the crash-consistent order: the data
        // first, the identity last (PLAN §7.4).
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let data_region_size = if is_raidz {
            // A RAID-Z's pool address space is its **data capacity** (C
            // `vdev_raidz_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — the DMU must not hand out
            // more data than the data legs hold.
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        if data_region_size < DATA_START {
            return Err(Error::NoSpaceLeft); // the leaf is too small for the pool
        }
        // The space-map / allocator offset space is the top's **full asize**
        // (C `vdev_raidz_map_alloc` indexes legs by asize rows across all
        // columns — parity included; the metaslab covers `vd->vdev_asize`),
        // decoupled from the reported pool size (the data capacity above).
        // `data_region_size` is passed through unchanged for non-RAID-Z tops
        // (C `vdev_default_asize`: asize == psize).
        let space_asize = if is_raidz {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        // The per-block reservation scale (C `vdev_psize_to_asize` at the
        // metaslab layer): a block reserves its data sectors plus its rows'
        // parity sectors — what keeps two adjacent asize blocks from aliasing
        // the same leg region. Non-RAID-Z tops reserve psize 1:1.
        let raidz_scale = is_raidz.then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: vdevs[top_idx].children.len() as u64,
        });
        let arc_target = default_arc_target(data_region_size);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        // The per-vdev ZAP layout: a single source of truth for the D1/D2
        // objects this create allocates (the per-vdev ZAPs, the metaslab
        // array, the log-spacemap ZAP, the space maps, and
        // the `ms_unflushed` object). The MOS config keys it stamps and the
        // dnodes `create_with_config` allocates must reference the **same**
        // ids, so both derive from this layout (computed once here, threaded
        // into the two `vdev_mos_config_generate` calls and the
        // `create_with_config` below — the `has_per_vdev_zaps` sentinel and
        // the `vdev_zap_map` object land together, as the C import gate
        // requires). `now` is the wall-clock seconds used for the history
        // record and the crrd `txg_log_time` tables
        // (C `gethrestime_sec()`).
        // The metaslab count is the group's geometry (the same
        // `metaslab_shift_for(space_asize)` shift `create_with_config`
        // derives for its allocator — the layout's space-map set must name
        // exactly the metaslabs the group owns).
        let ms_count =
            (space_asize >> crate::vdev::metaslab_shift_for(space_asize)).max(1) as usize;
        let vdev_zaps = VdevZapLayout::for_vdevs(&vdevs, ms_count);
        // `now` is carried in `CreateSetup` (computed in Phase 1, so the
        // history record and the `create` config use the same wall-clock
        // seconds — C `gethrestime_sec()`).
        // The C-importable MOS object graph (K2a Step 2): the pool dir, the
        // special dirs ($MOS/$ORIGIN/$FREE), the root + $ORIGIN datasets, the
        // free bpobj, the D1/D2 objects, and the packed config nvlist — the full
        // layout a C `zpool import` reads.
        //
        // The MOS config object (`DMU_POOL_CONFIG`) carries the **MOS** flavor
        // (`vd == rvd`): the `vdev_tree` starts at the *root* vdev, there is no
        // pool-level `guid`/`top_guid`, and it stamps the `has_per_vdev_zaps`
        // sentinel plus the per-vdev `vdev_zap_*` keys (the `[`VdevZapLayout`]`
        // objects above). A C `zpool import` reads this as its trusted config
        // and sets `spa_root_vdev` to the tree's top node, so that node's guid
        // (the root's, == `pool_guid`) must equal the label's `pool_guid`. The
        // vdev-label config (`config`, the `vd != rvd` flavor) is written to the
        // labels below and stays separate.
        let mos_config = vdev_mos_config_generate(
            &vdevs,
            &name,
            pool_guid,
            txg_number,
            POOL_STATE_ACTIVE,
            txg_number,
            Some(vdev_zaps.ms_array), // the dnode materializes at the first sync
            &vdev_zaps,
        );
        let config_packed = mos_config.pack_xdr();
        // The `DslPool::create_with_config` below is the first write to the
        // leaves; anything from here to the final label sync that fails must
        // not leave half-labelled devices (the pool would be neither
        // importable nor fresh). The guard owns that rollback for every
        // remaining `?` in this function, and is disowned on success.
        let mut dsl = DslPool::create_with_config(
            &name,
            &config_packed,
            space_asize,
            vdevs[0].ashift() as u64,
            raidz_scale,
            &vdev_zaps,
            now,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs),
            Arc::clone(&entropy),
            Txg::from_u64(txg_number),
        )?;

        // ── The C-compatible MOS root (K8a, PLAN_K8 §2 Step 1) ───────
        // Assemble + write the `objset_phys_t` (the MOS meta-dnode + the
        // dnode-array block(s) holding the MOS object dnodes) to the data
        // region, then point the uberblock's `ub_rootbp` at it. This keeps
        // the crash-consistent order: the data first, then the identity that
        // references it (PLAN §7.4 — the labels are written after, below).
        // Without this, `ub_rootbp` is a HOLE and a C `zpool import` panics
        // in `zio_buf_alloc(0)` (the K8a first-hop wedge).
        //
        // The per-dataset data objset (K8b): a fresh pool has a second
        // objset (`os_type == DMU_OST_ZFS`) for the root dataset, wired
        // through its `ds_bp` — otherwise a C `zfs list` / `zfs get type`
        // reads a zero objset and `abort()`s. Assembled + wired **before**
        // `assemble_mos_root` so the patched bonus is the one packed into the
        // MOS dnode array C reads.
        let dsl_txg = Txg::from_u64(txg_number);
        let data_root_bp = dsl.assemble_data_objset_root(dsl_txg)?;
        dsl.wire_root_dataset_bp(dsl_txg, data_root_bp)?;
        dsl.assemble_mos_root(dsl_txg)?;
        dsl.sync(dsl_txg)?;
        // K9 item 5 (config stamp): the `metaslab_array` object created by
        // the sync above must be named in both configs the C reader sees —
        // the vdev-label config (written below) and the MOS config object
        // (the trusted config a C `zpool import` prefers over the labels).
        // A stale `0` makes C re-seed all-free space maps and
        // double-allocate the C-MOS blocks.
        let ms_array = dsl.metaslab_array_obj();
        if let Some(ms_array) = ms_array {
            let updated_mos_config = vdev_mos_config_generate(
                &vdevs,
                &name,
                pool_guid,
                txg_number,
                POOL_STATE_ACTIVE,
                txg_number,
                Some(ms_array),
                &vdev_zaps,
            );
            dsl.rewrite_mos_config(&updated_mos_config.pack_xdr(), dsl_txg)?;
            // The rewrite changed packed bytes (the config record + body
            // block) after the sync's last pack — re-pack in place to
            // refresh the array's checksums over the new bytes (a C reader
            // verifies the record's block checksum when it reads the
            // config object; the stale one would fail verify).
            dsl.assemble_mos_root(dsl_txg)?;
        }
        // The sync above (and the config stamp, when it ran) repacked the
        // C-MOS in place — the last pack is now the pool's final durable
        // root. The label's `ub_rootbp` must be *that* root: the
        // pre-sync root carried here before would hold stale block
        // checksums (the sync's pack re-wrote the array with the
        // space-map objects' records), and the import's root read would
        // fail verify (`BadChecksum`). The offset is stable (in-place);
        // only the checksums refresh.
        // A C-model pool has a packed root after the sync above; the
        // `let-else` form keeps this failure panic-free (a panic here would
        // be a kernel oops).
        let Some(mos_root) = dsl.last_mos_root() else {
            return Err(Error::Io);
        };
        // The durable allocator state must account for the C-MOS blocks
        // just allocated: without this commit, a reopen resumes the bump
        // cursor at the C-MOS zone's start and hands those blocks to new
        // objects (the K4 B→A clobber — the child dataset's objects
        // overwrote the C-visible dnode array). Crash order: the data is
        // all durable now, so the superblock (the data's commit point)
        // precedes the labels that reference it.
        dsl.persist_superblock(dsl_txg)?;
        ub.ub_rootbp
            .copy_from_slice(&blkptr_raw_to_bytes(&mos_root.to_raw()));

        Ok(Box::new(MosPhase {
            dsl,
            ms_array,
            template: Uberblock::new(),
            vdev_zaps: vdev_zaps.clone(),
            data_region_size,
            arc_target,
            uberblock: ub,
        }))
    }

    /// Phase 2b of the pool create (15.18): write the per-leaf labels
    /// (`vdev_label_init` + `vdev_config_sync`), disown the rollback
    /// guard, and assemble the final `Box<Spa>`.
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn create_labels(
        setup: CreateSetup,
        phase: Box<MosPhase>,
    ) -> OxideResult<Box<Spa>> {
        let CreateSetup {
            name,
            pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: _ub_original,
            now: _now,
        } = setup;
        let MosPhase {
            dsl,
            ms_array,
            template,
            vdev_zaps,
            data_region_size,
            arc_target,
            uberblock: ub,
        } = *phase;
        // The rollback guard (the first `DslPool::create_with_config` write
        // committed to the leaves) is constructed here — its borrow sources
        // (the `label_leaves` list + `name`) are local to this phase, so it
        // owns the "wipe half-labelled leaves on failure" obligation for
        // every remaining `?` in this function and is disowned on success.
        let label_leaves: Vec<(Arc<dyn BlockIo>, u64)> = devices
            .iter()
            .zip(psizes.iter())
            .filter_map(|(dev, psize)| dev.as_ref().map(|d| (Arc::clone(d), *psize)))
            .collect();
        let mut rollback = CreateRollback::new(&label_leaves, &name);

        // ── Per leaf: label init, then the config sync protocol ────────
        // `vdev_label_init` writes the spa uberblock template with its
        // txg forced to 0; a fresh pool has a zeroed uberblock.
        // The head `guid` of each leg's label is **that leg's own guid**
        // (C `spa_config_generate`: `guid = vd->vdev_guid` for the vdev
        // being labelled), so the config is generated per leaf.
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    &name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                );
                vdev_label_init(dev.as_ref(), psizes[i], &config, &template).map_err(zio_err)?;
            }
        }
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    &name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                );
                vdev_config_sync(dev.as_ref(), psizes[i], vdevs[i].ashift(), &config, &ub)
                    .map_err(zio_err)?;
            }
        }

        // The identity is committed to every leaf; the pool is importable and
        // the rollback obligation is over.
        rollback.disown();

        // The executor's leg list is frozen here (see `Spa::fanout_legs`):
        // at create, the current table **is** the fan-out set.
        let fanout_legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();

        Ok(Box::new(Spa {
            name: name.to_string(),
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg: txg_number,
            vdev_zaps,
            data_region_size,
            arc_target,
            dsl: Box::new(dsl),
            fanout_legs,
            scan: None,
        }))
    }
}

/// Phase 1 state for `Spa::create_impl` (15.17): the computed vdev table,
/// uberblock, txg, and wall-clock seconds. Carried between `create_setup`
/// (Phase 1) and `create_dsl_and_labels` (Phase 2). All fields are heap-backed
/// (the `Vec`s are pointers + the data on the heap; the `Arc`s are pointers;
/// the `Uberblock` is a fixed-size struct), so the struct itself is small
/// (a handful of pointers + a few `u64`s) and can be passed by value without
/// blowing the kernel stack.
struct CreateSetup {
    name: String,
    pool_guid: u64,
    vdevs: Vec<Vdev>,
    devices: Vec<Option<Arc<dyn BlockIo>>>,
    psizes: Vec<u64>,
    txg: Arc<Mutex<TxgManager>>,
    txg_number: u64,
    uberblock: Uberblock,
    now: u64,
}

/// Phase 2a output of [`Spa::create_mos`] (15.18): the deep-path state —
/// the open `DslPool`, the `ms_array` object id, the label
/// [`Uberblock`] template, and the computed geometry
/// (`VdevZapLayout` + data-region / ARC target). The rollback guard is not
/// carried here: `CreateRollback` borrows its `label_leaves` / `name`
/// sources, so it is (re)constructed in [`Spa::create_labels`] where those
/// are local.
struct MosPhase {
    dsl: DslPool,
    ms_array: Option<u64>,
    template: Uberblock,
    vdev_zaps: VdevZapLayout,
    data_region_size: u64,
    arc_target: u64,
    uberblock: Uberblock,
}

/// A non-zero 64-bit random draw (C `spa_generate_guid`: 8 random bytes,
/// `random_get_pseudo_bytes`, retry while zero — the pool / top / leaf
/// guids). The fallback keeps the (effectively dead) entropy-error path
/// panic-free (the no-panics kernel invariant).
fn random_guid(entropy: &Arc<dyn EntropySource>) -> u64 {
    loop {
        let v = entropy.u64().unwrap_or(1);
        if v != 0 {
            return v;
        }
    }
}
