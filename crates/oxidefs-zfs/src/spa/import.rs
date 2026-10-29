// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool import (C `spa_import` / `vdev_open`).

use super::*;

impl Spa {
    /// Import (open) an existing pool over `leaves` — the engine bridge's
    /// fast path ([`crate::SpaPool::open`]'s re-import).
    ///
    /// Reads the best label config from the first device, rebuilds the vdev
    /// table from `vdev_tree`, matches leaves by path, loads the best
    /// uberblock, and verifies the guid sum (C `BAD_GUID_SUM`).
    ///
    /// Check-free by design: no guid verification, no rename, and the
    /// ACTIVE-state gate is bypassed — this is the re-import fast path
    /// (the bridge has already committed to this pool; C's registered-pool
    /// open never requires `-F`). A `POOL_STATE_DESTROYED` pool is
    /// refused on **every** path (C never re-imports a destroyed pool
    /// except via `zpool import -Df`, which is unsupported). Use
    /// [`Self::import_opts`] for the `zpool import` option surface.
    pub fn import(leaves: Vec<(String, Arc<dyn BlockIo>, u64)>) -> OxideResult<Spa> {
        Self::import_opts(leaves, None, None, true)
    }

    /// Probe for importable pools (C `spa_tryimport`): read each leaf's
    /// best label config (read-only — nothing is opened, written, or
    /// mutated), keep the configs that carry a pool name + guid (C's
    /// tryimport nvlist: `POOL_NAME` + `pool_guid`), and dedupe by
    /// `pool_guid` (a mirror's legs all report the same pool).
    ///
    /// The result is sorted by pool name (deterministic CLI rendering).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no devices;
    /// - the mapped ZIO error on a label read.
    pub fn tryimport(leaves: Vec<(String, Arc<dyn BlockIo>, u64)>) -> OxideResult<Vec<Nvlist>> {
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut candidates: BTreeMap<u64, Nvlist> = BTreeMap::new();
        for (_, dev, psize) in &leaves {
            let config = match vdev_label_read_best_config(dev.as_ref(), *psize).map_err(zio_err)? {
                Some(config) => config,
                None => continue,
            };
            // C `zpool import` never lists a destroyed pool as a
            // candidate (only `zpool import -Df` sees it, which this
            // probe has no surface for) — skip it, so a pool C
            // `zpool destroy`ed stays out of the scan (C: "no pools
            // available to import").
            if config.get_u64("state") == Some(POOL_STATE_DESTROYED) {
                continue;
            }
            // A parsable pool config carries both (C `spa_tryimport`
            // nvlist: `POOL_NAME` + `pool_guid`); a partial one is not a
            // candidate.
            match config.get_string("name") {
                Some(n) if !n.is_empty() => {}
                _ => continue,
            }
            let guid = match config.get_u64("pool_guid") {
                Some(guid) => guid,
                None => continue,
            };
            candidates.entry(guid).or_insert_with(|| config.clone());
        }
        let mut out: Vec<Nvlist> = candidates.into_values().collect();
        out.sort_by(|a, b| {
            a.get_string("name")
                .unwrap_or("")
                .cmp(b.get_string("name").unwrap_or(""))
        });
        Ok(out)
    }

    /// Import (open) an existing pool over `leaves` with the
    /// `zpool import` option surface (C `zfs_ioc_pool_import` →
    /// `spa_import`):
    ///
    /// - `expect_guid` — when `Some`, the label's `pool_guid` must match
    ///   (C `zfs_ioctl.c`: `zc_guid` must equal the config's guid →
    ///   EINVAL);
    /// - `rename` — import under a different name (C's `newname` pool
    ///   property). The on-disk dataset identity (the MOS name map / dir
    ///   tree) keeps the **original** name — only the namespace name
    ///   changes;
    /// - `force` — import a pool whose labels still say ACTIVE (C
    ///   `zpool import -F`: "force import of an active or exported pool");
    ///   without it, an ACTIVE-state pool is refused (EBUSY).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no parsable pool on the first device
    ///   (the caller probes with [`Self::tryimport`]), or the label says
    ///   `POOL_STATE_DESTROYED` (C never imports a destroyed pool on the
    ///   non-`-D` path, regardless of `force`);
    /// - [`Error::InvalidArgument`] — a guid mismatch or a bad rename;
    /// - [`Error::TemporarilyUnavailable`] — the labels say ACTIVE and
    ///   `force` is false (EBUSY, C's "use -F");
    /// - [`Error::Corrupt`] — a bad label / guid sum;
    /// - the mapped ZIO error on a label read.
    pub fn import_opts(
        leaves: Vec<(String, Arc<dyn BlockIo>, u64)>,
        expect_guid: Option<u64>,
        rename: Option<&str>,
        force: bool,
    ) -> OxideResult<Spa> {
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // ── Best config from the first device (`vdev_label_read_config`)
        let config = vdev_label_read_best_config(leaves[0].1.as_ref(), leaves[0].2)
            .map_err(zio_err)?
            .ok_or(Error::PoolNotFound)?;

        let label_name = config
            .get_string("name")
            .ok_or_else(|| {
                crate::p07ab!("P07AB_IMP no name");
                Error::Corrupt
            })?
            .to_string();
        let pool_guid = config.get_u64("pool_guid").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no pool_guid");
            Error::Corrupt
        })?;
        let cfg_txg = config.get_u64("txg").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no txg");
            Error::Corrupt
        })?;
        let tree = config.get_nvlist("vdev_tree").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no vdev_tree");
            Error::Corrupt
        })?;

        // C `zfs_ioc_pool_import`: the userland-passed guid (from the
        // tryimport result) must match the label's pool guid.
        if let Some(expected) = expect_guid {
            if expected != pool_guid {
                return Err(Error::InvalidArgument);
            }
        }

        // C `zpool import -F`: refuse a pool whose labels still say ACTIVE
        // unless forced (it is live on this host — exporting it first is
        // the sanctioned path).
        if !force && config.get_u64("state") == Some(POOL_STATE_ACTIVE) {
            return Err(Error::TemporarilyUnavailable);
        }

        // C `zpool destroy` stamps `POOL_STATE_DESTROYED` in the surviving
        // labels and frees the MOS objects; C's `zpool import` refuses
        // such a pool on every non-`-D` path (the userland state filter,
        // and `vdev_validate`'s `state != POOL_STATE_ACTIVE` gate —
        // EBADF). `-Df` (verbatim import) is unsupported here, so a
        // destroyed pool never imports — even with `force`.
        if config.get_u64("state") == Some(POOL_STATE_DESTROYED) {
            return Err(Error::PoolNotFound);
        }

        // The namespace name (C's `newname`): the rename, or the label's.
        let name = match rename {
            Some(new) if !new.is_empty() => new.to_string(),
            _ => label_name.clone(),
        };

        // `create_txg` is stamped on the top vdev node (oracle label); older
        // labels carry it at the top level — prefer the node's copy.
        let create_txg = tree
            .get_u64("create_txg")
            .or_else(|| config.get_u64("create_txg"))
            .unwrap_or(cfg_txg);

        // ── Rebuild the flat pre-order table ──────────────────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        if tree.get_string("type") == Some("root") {
            // `spa_sync` form: the tree starts at the root vdev.
            build_node(tree, None, &leaves, &mut vdevs, &mut devices, &mut psizes).map_err(
                |e| {
                    crate::p07ab!("P07AB_IMP build_node(root) {e:?}");
                    e
                },
            )?;
        } else {
            // `vdev_label_init` form: the tree starts at the top vdev;
            // synthesize the root.
            let mut root = Vdev::new_root()?;
            root.guid = pool_guid;
            vdevs.push(root);
            devices.push(None);
            psizes.push(0);
            let top = build_node(
                tree,
                // `1` always fits; the `Option` form keeps this panic-free.
                NonZeroU64::try_from(1).ok(),
                &leaves,
                &mut vdevs,
                &mut devices,
                &mut psizes,
            )
            .map_err(|e| {
                crate::p07ab!(
                    "P07AB_IMP build_node(top type={:?}) {e:?}",
                    tree.get_string("type")
                );
                e
            })?;
            vdevs[0].children = vec![top];
        }

        // guid sums, bottom-up (must match the label's ub_guid_sum).
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i]).map_err(|e| {
                crate::p07ab!("P07AB_IMP vdev_open[{i}] kind={:?} {e:?}", vdevs[i].kind);
                e
            })?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // The top vdev's label-config hints (Klaras stamps `ashift`,
        // `metaslab_shift`, `asize`, `metaslab_array` on the top node): the
        // pool's own settings — install-time tunables that differ per C
        // installation (`vdev_file_logical_ashift`, the auto-ashift bounds,
        // `zfs_vdev_default_ms_shift`, …). They are the first source of truth
        // but are never *assumed*: the uberblock ring (below) and the space
        // maps (`c_root_superblock`'s `resolve_ms_shift` / `resolve_ashift`)
        // are on-disk evidence that confirms or overrides them.
        let top_node = if tree.get_string("type") == Some("root") {
            tree.get_nvlist_array("children")
                .ok_or_else(|| {
                    crate::p07ab!("P07AB_IMP root tree has no children array");
                    Error::Corrupt
                })?
                .first()
                .ok_or_else(|| {
                    crate::p07ab!("P07AB_IMP root tree children empty");
                    Error::Corrupt
                })?
        } else {
            &tree
        };
        let c_ashift_hint = top_node.get_u64("ashift");
        let c_ms_shift_hint = top_node.get_u64("metaslab_shift");
        let c_ms_array = top_node.get_u64("metaslab_array").filter(|&a| a != 0);
        let c_asize_hint = top_node.get_u64("asize").filter(|&a| a > 0);
        // The label top-node's `com.delphix:vdev_zap_top` (the vdev ZAP map's
        // parent — the ZAP holding `ms_unflushed_phys_txgs` / the log ZAP
        // pointer): addresses the C log-spacemap import state (K9 G3.3).
        let c_top_zap = top_node
            .get_u64("com.delphix:vdev_zap_top")
            .filter(|&z| z != 0);

        // ── Best uberblock across all leaves (`vdev_uberblock_load`) ─
        // The uberblock ring's slot size is `1 << (ashift + 1)` — a function
        // of the pool's `vdev_ashift`, an install-time tunable. C loads each
        // slot with its own ashift (a pool written with
        // `vdev_file_logical_ashift = 12` has 8 KiB slots that a hardcoded-9
        // read rejects at the embedded checksum → `PoolNotFound`), so probe
        // the valid range (label hint first, `ashift_candidates`) and keep the
        // best valid uberblock across every (leaf, candidate) pair. The
        // candidate that wins is the pool's actual ashift — apply it to the
        // leaves so the sync path writes matching slot sizes.
        let mut ub = None;
        let mut ub_ashift: Option<u64> = None;
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                for candidate in ashift_candidates(c_ashift_hint) {
                    let loaded = match vdev_uberblock_load(
                        dev.as_ref(),
                        psizes[i],
                        candidate as u32,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            crate::p07ab!(
                                    "P07AB_IMP vdev_uberblock_load leaf[{i}] psize={:#x} ashift={candidate} ERR {e:?} -> {:?}",
                                    psizes[i],
                                    zio_err(e)
                                );
                            return Err(zio_err(e));
                        }
                    };
                    if let Some(loaded) = loaded {
                        let better = ub
                            .as_ref()
                            .map_or(true, |b| Uberblock::compare(&loaded, b) > Ordering::Equal);
                        if better {
                            ub = Some(loaded);
                            ub_ashift = Some(candidate);
                        }
                    }
                }
            }
        }
        let ub = ub.ok_or(Error::PoolNotFound)?;
        // Apply the winning ashift to every leaf (all legs of a pool share one
        // ashift — C propagates the max up to the mirror/root): the sync path
        // keys the uberblock slot size and the metaslab / space-map units off
        // it, so it must match what the pool was written with.
        if let Some(a) = ub_ashift {
            for i in 0..vdevs.len() {
                if vdevs[i].children.is_empty() {
                    vdevs[i].set_ashift(a as u32);
                    vdevs[i].set_min_asize(1u64 << a);
                }
            }
            propagate_ashift(&vdevs);
        }

        // C `BAD_GUID_SUM`: the on-disk guid sum must match the rebuilt tree.
        if ub.ub_guid_sum != vdevs[0].guid_sum {
            #[cfg(not(feature = "no_std"))]
            {
                crate::p07ab!(
                    "P07AB_GS ub.guid_sum={:#x} tree.guid_sum={:#x}",
                    ub.ub_guid_sum,
                    vdevs[0].guid_sum
                );
                for (i, v) in vdevs.iter().enumerate() {
                    crate::p07ab!(
                        "P07AB_GS vdev[{i}] guid={:#x} sum={:#x} children={:?}",
                        v.guid,
                        v.guid_sum,
                        v.children
                    );
                }
            }
            return Err(Error::Corrupt);
        }

        // A fresh open txg (C `spa_sync` on the next change).
        //
        // C `spa_ld_select_uberblock_done`: the open txg continues from the
        // loaded uberblock's txg + 1 — stamping a lower txg makes the
        // best-uberblock selection (max `ub_txg`) ignore this sync's `ub_rootbp`
        // on every later import (the A→B dataset-create-loss defect).
        let txg = Arc::new(Mutex::new(TxgManager::new_with_txg(&label_name, ub.ub_txg)));
        let txg_number = txg.lock().open().lock().number;

        // ── The pool's data layers (C `spa_load` → `dsl_pool_init`) ──
        // Rebuild the MOS + name map + datasets from the data region.
        // The data layers keep the **original** label name: the MOS name
        // map / dir tree on disk is rooted at it (a rename import changes
        // only the namespace name — C `spa_import`'s `newname`), and the
        // OLD layout's root match is by that name.
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let data_region_size = if is_raidz {
            // A RAID-Z's pool address space is its **data capacity** (C
            // `vdev_raidz_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — mirroring [`Self::create`]
            // so an imported pool's allocator matches the one at create time.
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        // The allocator's offset space is the top's **full asize** (C's
        // space maps cover `vd->vdev_asize` — parity included for a RAID-Z
        // top), capped by the label's `asize` (the pool's own accounting);
        // the reported data capacity above stays decoupled from it. For a
        // non-RAID-Z top the two are the same value (C
        // `vdev_default_asize`: asize == psize).
        let mut space_asize = if is_raidz {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        if let Some(a) = c_asize_hint {
            space_asize = a.min(space_asize);
        }
        if space_asize < DATA_START {
            return Err(Error::PoolNotFound); // no allocatable data region on these leaves
        }
        // The per-block reservation scale (C `vdev_psize_to_asize` at the
        // metaslab layer), mirrored from create time so the imported
        // allocator's free / alloc accounting matches the one that made the
        // on-disk space maps. Non-RAID-Z tops reserve psize 1:1.
        let raidz_scale = is_raidz.then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: vdevs[top_idx].children.len() as u64,
        });
        let arc_target = default_arc_target(data_region_size);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        // The C MOS root (the label's `ub_rootbp`): both the A→B import
        // fallback (K9 Work Item C) and K4's `restore_mos_offsets` key off it.
        let c_root = crate::io::blkptr::BlkPtr::from_raw(blkptr_raw_from_bytes(&ub.ub_rootbp));
        let mut dsl = match DslPool::open(
            &label_name,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs.clone()),
            Txg::from_u64(txg_number),
        ) {
            Ok(dsl) => dsl,
            // `e` is consumed only by `p07ab!` in the std build (the macro is
            // inert under `no_std`, which would otherwise leave it unused).
            #[allow(unused_variables)]
            Err(e) => {
                // A→B import (K9 Work Item C): there is no OxideFS superblock
                // at `SUPERBLOCK_OFFSET`, so the durable state is the C MOS —
                // rebuild the pool from the label's `ub_rootbp`. A hole rootbp
                // means there is no C-MOS either (nothing to import).
                crate::p07ab!("P07AB_IMP DslPool::open failed: {e:?}");
                if c_root.is_hole() {
                    return Err(Error::PoolNotFound);
                }
                match DslPool::open_from_c_root(
                    &label_name,
                    ArcCache::new(arc_target),
                    dsl_executor(top_idx, &vdevs, legs),
                    Txg::from_u64(txg_number),
                    c_root,
                    space_asize,
                    c_ashift_hint,
                    c_ms_shift_hint,
                    c_ms_array,
                    c_top_zap,
                ) {
                    Ok(d) => d,
                    Err(e) => {
                        crate::p07ab!("P07AB_IMP open_from_c_root failed: {e:?}");
                        return Err(e);
                    }
                }
            }
        };
        // The RAID-Z reservation scale must be installed before any DMU
        // mutation (alloc *or* free) the import performs from here on — the
        // space maps were made with it at create time, so every accounting
        // entry point must use the same scale (C `vdev_psize_to_asize`).
        dsl.set_raidz_scale(raidz_scale);
        // K4: recover the last-assembled C-visible MOS block offsets from
        // the label's `ub_rootbp` (C `spa_load`'s rootbp): without this the
        // first re-assembly at sync would allocate fresh blocks and orphan
        // the previous ones (the in-place rewrite intent — a stale label's
        // rootbp stays valid across a crash, and the cursor does not
        // advance). A HOLE rootbp (a pool without a C-MOS) is a no-op.
        dsl.restore_mos_offsets(c_root, Txg::from_u64(txg_number))
            .map_err(|e| {
                crate::p07ab!("P07AB_IMP restore_mos_offsets failed: {e:?}");
                e
            })?;

        Ok(Spa {
            name,
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg,
            data_region_size,
            arc_target,
            dsl,
            scan: None,
        })
    }
}
