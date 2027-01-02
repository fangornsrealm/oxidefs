// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool import (C `spa_import` / `vdev_open`).

use super::*;

use alloc::boxed::Box;


/// Phase-1 output of [`Spa::import_setup`]: the computed import state,
/// all heap-backed (small on the stack — a handful of pointers + the
/// 216 B `Uberblock`). Carried between the two import phases.
struct ImportSetup {
    name: String,
    pool_guid: u64,
    label_name: String,
    vdevs: Vec<Vdev>,
    devices: Vec<Option<Arc<dyn BlockIo>>>,
    psizes: Vec<u64>,
    txg: Arc<Mutex<TxgManager>>,
    txg_number: u64,
    uberblock: Uberblock,
    create_txg: u64,
    data_region_size: u64,
    space_asize: u64,
    arc_target: u64,
    raidz_scale: Option<crate::vdev::raidz::RaidzScale>,
    c_ashift_hint: Option<u64>,
    c_asize_hint: Option<u64>,
    c_top_zap: Option<u64>,
    candidates: Vec<Nvlist>,
    /// Registered hot spares (C `spa->spa_spares.sav_vdevs[]`, read from
    /// the `spares` array on the `vdev_tree` root). These are **not** in
    /// the vdev table — they are separate AVAIL spares (C `spa_load_spares`).
    spares: Vec<SpareInfo>,
    /// The **provided** device list (path + device + size): the spare
    /// matching in phase 2 is against this (C `spa_load_spares` opens each
    /// named spare among the caller's devices), **not** the vdev table
    /// (a spare is not in the tree — the table only has the data legs).
    provided_leaves: Vec<(String, Arc<dyn BlockIo>, u64)>,
}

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
    ///
    /// `entropy` — the draw source for datasets created after the import
    /// (C `random_get_pseudo_bytes`): std callers pass the OS RNG so a
    /// re-import in a new process draws fresh guids (see
    /// [`DslPool::open`]).
    pub fn import(
        leaves: Vec<(String, Arc<dyn BlockIo>, u64)>,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::import_opts(leaves, None, None, true, entropy)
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
        out.sort_unstable_by(|a, b| {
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
    /// Phase 1 of [`Self::import_opts`]: read the labels, validate, build
    /// the vdev table, load the uberblock, and compute the data-region
    /// geometry. Returns the computed state on the heap.
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn import_setup(
        leaves: &[(String, Arc<dyn BlockIo>, u64)],
        expect_guid: Option<u64>,
        rename: Option<&str>,
        force: bool,
    ) -> OxideResult<ImportSetup> {
        let leaves: &[(String, Arc<dyn BlockIo>, u64)] = leaves;
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // ── Best config per device (`vdev_label_read_config`)

        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // ── Best config per device (`vdev_label_read_config`)
        //
        // A pool's legs can describe different toplevel vdevs (`top_guid`) —
        // a multi-top pool (C `zpool add`) writes a **per-top** label to each
        // leg (C `vdev_config_generate` / `spa_config_generate` with `vd !=
        // rvd`): the label's `vdev_tree` is **that top's subtree only**, its
        // `top_guid` the top's guid, and `vdev_children` the pool's total top
        // count. C's import (`zutil_import.c` `add_config` + `get_configs`)
        // therefore **groups the legs by `top_guid`**, picks the best
        // per-top config, and synthesizes the pool's root over the collected
        // tops in `id` order. A single-top pool is the degenerate case
        // (one top, `vdev_children` = 1).
        //
        // Reading only `leaves[0]`'s `vdev_tree` (the prior behavior) rebuilt
        // a single-top tree from a multi-top label and then failed the
        // `ub_guid_sum` check below (the label's guid sum spans every top) —
        // the "data corrupt or checksum mismatch" on every oxide multi-top
        // re-import (the pool could not re-open after `zpool add`).
        let mut configs: Vec<Nvlist> = Vec::new();
        for (_path, dev, psize) in leaves {
            match vdev_label_read_best_config(dev.as_ref(), *psize) {
                Ok(Some(cfg)) => configs.push(cfg),
                Ok(None) => {}
                Err(e) => return Err(zio_err(e)),
            }
        }
        // The reference config (the first parsable label) supplies the
        // pool-level fields (name / state / the `create_txg` fallback).
        let Some(config) = configs.first() else {
            return Err(Error::PoolNotFound); // no parsable pool on these devices
        };
        let pool_guid = config.get_u64("pool_guid").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no pool_guid");
            Error::Corrupt
        })?;
        let label_name = config
            .get_string("name")
            .ok_or_else(|| {
                crate::p07ab!("P07AB_IMP no name");
                Error::Corrupt
            })?
            .to_string();
        let cfg_txg = config.get_u64("txg").ok_or_else(|| {
            crate::p07ab!("P07AB_IMP no txg");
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

        // ── Per-top assembly (C `zutil_import.c` `get_configs`) ───────
        // Group the legs by `top_guid`, pick each top's best config
        // (highest `txg`), and keep one subtree per distinct top. A
        // single-top pool is the one-top case; a multi-top pool (C
        // `zpool add`) is N tops, each leg's `vdev_tree` carrying only its
        // own top's subtree.
        let mut tops: Vec<(u64, Nvlist)> = Vec::new();
        for c in &configs {
            // A shared device can hold several pools (C `add_config`
            // groups by `pool_guid`): skip labels from another pool.
            if c.get_u64("pool_guid").unwrap_or(0) != pool_guid {
                continue;
            }
            let tree = match c.get_nvlist("vdev_tree") {
                Some(t) => t,
                None => continue, // not a pool config (no `vdev_tree`)
            };
            let tg = c.get_u64("top_guid").unwrap_or(0);
            let txg = c.get_u64("txg").unwrap_or(0);
            match tops.iter_mut().find(|(g, _)| *g == tg) {
                // Keep the highest-txg config for a given top (C's
                // best-per-top selection); equal txgs keep the first.
                Some((_, t)) if t.get_u64("txg").unwrap_or(0) >= txg => {}
                Some((_, t)) => *t = (*tree).clone(),
                None => tops.push((tg, (*tree).clone())),
            }
        }
        if tops.is_empty() {
            crate::p07ab!("P07AB_IMP no vdev_tree");
            return Err(Error::Corrupt);
        }

        // The data top's subtree (`id` = 0): the source for the
        // pool-level `create_txg` hint and the top-node tunables below.
        let top0_tree = tops
            .iter()
            .min_by_key(|(id, _)| *id)
            .map(|(_, t)| (*t).clone())
            .unwrap();
        // `create_txg` is stamped on the top vdev node (oracle label); older
        // labels carry it at the top level — prefer the node's copy.
        let create_txg = top0_tree
            .get_u64("create_txg")
            .or_else(|| config.get_u64("create_txg"))
            .unwrap_or(cfg_txg);

        // The geometry / metaslab hints (`ashift`, `metaslab_shift`, `asize`,
        // `metaslab_array`) live on the top vdev — Klaras stamps them on the
        // top node. They are the first source of truth but are never
        // *assumed*: the uberblock ring (below) and the space maps
        // (`c_root_superblock`'s `resolve_ms_shift` / `resolve_ashift`) are
        // on-disk evidence that confirms or overrides them.
        //
        // Per top (K7-4): a C pool stamps the **real** surface on **every**
        // top — `zpool add` tops included (`zdb` on a C multi-top mirror:
        // top A owns `metaslab_array` object 133, top B its own 899 — the
        // "pool-wide array" assumption is wrong). The `candidates` list
        // (owned: the build loop below moves `tops`) feeds the per-top
        // [`TopSpaceImport`] build at the C-root open (below), where each
        // top decodes its metaslab group from its own `metaslab_array`
        // object. The pool-level hints anchor on the data top — the one C
        // stamps `com.delphix:vdev_zap_top` on (an added top owns no
        // per-vdev ZAP) — selected by the `metaslab_array != 0` scan
        // (falling back to the first candidate for a fresh pool —
        // `metaslab_array: 0` on all tops). An OX-stamped multi-top label
        // (B→A) instead marks the added tops non-allocating (`metaslab
        // _array: 0`, `metaslab_shift: 0`): the per-top decode treats a
        // zeroed surface as all-free + lazy, and a `0` shift as absent
        // (`c_root_superblock` re-derives it from the top's size, C
        // `vdev_metaslab_init`).
        let (candidates, c_ashift_hint, c_asize_hint, c_top_zap) = {
            let candidates: Vec<Nvlist> = if top0_tree.get_string("type") == Some("root") {
                let children = top0_tree.get_nvlist_array("children").ok_or_else(|| {
                    crate::p07ab!("P07AB_IMP root tree has no children array");
                    Error::Corrupt
                })?;
                if children.is_empty() {
                    crate::p07ab!("P07AB_IMP root tree children empty");
                    return Err(Error::Corrupt);
                }
                children.iter().cloned().collect()
            } else {
                tops.iter().map(|(_, t)| (*t).clone()).collect()
            };
            let first: &Nvlist = candidates.first().expect("at least one top");
            let data_top: &Nvlist = candidates
                .iter()
                .find(|t| t.get_u64("metaslab_array").unwrap_or(0) != 0)
                .unwrap_or(first);
            let c_ashift_hint = data_top.get_u64("ashift");
            let c_asize_hint = data_top.get_u64("asize").filter(|&a| a > 0);
            let c_top_zap = data_top
                .get_u64("com.delphix:vdev_zap_top")
                .filter(|&z| z != 0);
            (candidates, c_ashift_hint, c_asize_hint, c_top_zap)
        };

        // ── Rebuild the flat pre-order table (root + the tops in `id` order)
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        if top0_tree.get_string("type") == Some("root") {
            // `spa_sync` / MOS form: the tree starts at the root vdev and
            // already carries every top as a child — build it verbatim.
            build_node(
                &top0_tree,
                None,
                &leaves,
                &mut vdevs,
                &mut devices,
                &mut psizes,
            )
            .map_err(|e| {
                crate::p07ab!("P07AB_IMP build_node(root) {e:?}");
                e
            })?;
        } else {
            // `vdev_label_init` form: each top's subtree (no `root` wrapper);
            // synthesize the pool's root over them (C `get_configs`).
            let mut root = Vdev::new_root()?;
            root.guid = pool_guid;
            vdevs.push(root);
            devices.push(None);
            psizes.push(0);
            let mut top_ids: Vec<(u64, NonZeroU64)> = Vec::new();
            for (_tg, tree) in tops {
                let id = tree.get_u64("id").unwrap_or(0);
                let top = build_node(
                    &tree,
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
                top_ids.push((id, top));
            }
            // The data top (`id` = 0) must lead — the single-address-space
            // model routes every block to the root's first child.
            top_ids.sort_by_key(|(id, _)| *id);
            vdevs[0].children = top_ids.into_iter().map(|(_, t)| t).collect();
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
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let is_draid = vdevs[top_idx].kind == VdevKind::Draid;
        let data_region_size = if is_raidz {
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else if is_draid {
            // A DRAID's pool address space is its data capacity (C
            // `vdev_draid_asize_to_psize` over the top's `asize`) — the
            // allocatable bytes, parity excluded (the same invariant as
            // RAID-Z).
            crate::vdev::draid::draid_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        let mut space_asize = if is_raidz || is_draid {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        if let Some(a) = c_asize_hint {
            space_asize = a.min(space_asize);
        }
        if space_asize < DATA_START {
            return Err(Error::PoolNotFound);
        }
        // A DRAID top reserves at its **DRAID** row stride (C
        // `vdev_draid_psize_to_asize`): `draid = Some(ndata)` selects that form,
        // keeping two adjacent blocks on disjoint physical rows (the RAID-Z
        // `nparity+1`-rounding is too narrow for the DRAID row stride).
        let raidz_scale = (is_raidz || is_draid).then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: if is_draid {
                (vdevs[top_idx].ndata + vdevs[top_idx].nparity) as u64
            } else {
                vdevs[top_idx].children.len() as u64
            },
            draid: is_draid.then_some(vdevs[top_idx].ndata as u64),
        });
        let arc_target = default_arc_target(data_region_size);

        // ── Hot spares (C `spa_load_spares`, spa.c:2433-2554) ──────────
        // C persists the spare list in the MOS `DMU_POOL_SPARES` object
        // (a `PACKED_NVLIST` named `spares` in the pool dir, C
        // `spa_sync_aux_dev` spa.c:10225-10266; read on import by
        // `spa_ld_open_aux_vdevs` → `load_nvlist`, spa.c:5547-5580). It is
        // **not** in the label config's `vdev_tree` (C's `spa_add_spares`
        // operates on the in-memory `zpool_get_config` only,
        // spa.c:6699-6736). The object is read in phase 2
        // ([`Self::import_dsl_and_labels`]) after the `DslPool` is open
        // (the MOS is the object's owner), and the spares are matched
        // against the provided leaves (a spare not among them has no open
        // device — C `vdev_open` fails and the spare is `UNAVAIL`, but the
        // pool still imports). They never fold into `guid_sum` (C
        // computes it over `spa->spa_vdev`'s children only).
        Ok(ImportSetup {
            name,
            pool_guid,
            label_name,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: ub,
            create_txg,
            data_region_size,
            space_asize,
            arc_target,
            raidz_scale,
            c_ashift_hint,
            c_asize_hint,
            c_top_zap,
            candidates,
            spares: Vec::new(),
            provided_leaves: leaves.to_vec(),
        })
    }

    /// Phase 2 of [`Self::import_opts`]: open the DSL pool (the deep path),
    /// assemble the MOS, and build the final `Box<Spa>`.
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn import_dsl_and_labels(
        setup: ImportSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let ImportSetup {
            name,
            pool_guid,
            label_name,
            mut vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: ub,
            create_txg,
            data_region_size,
            space_asize,
            arc_target,
            raidz_scale,
            c_ashift_hint: _,
            c_asize_hint: _,
            c_top_zap,
            candidates,
            spares: _, // the phase-1 placeholder; the real list is read from
                       // the MOS spares object below (`read_aux_spares`).
            provided_leaves,
        } = setup;

        let top_idx = vdevs[0].children[0].get() as usize - 1;
        // Wrap every leaf in a `FaultedBlockIo` (the `opool fault` →
        // transparent-recovery path; see `wrap_devices_with_faults`).
        // Every downstream use of `devices` (the executor legs, the
        // `fanout_legs` list, the `Spa::devices` table) then shares the
        // same per-leaf fault flag as `fault_flags`.
        let (devices, fault_flags) = super::build::wrap_devices_with_faults(&devices);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        let c_root = crate::io::blkptr::BlkPtr::from_raw(blkptr_raw_from_bytes(&ub.ub_rootbp));
        let mut dsl = match DslPool::open(
            &label_name,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs.clone()),
            Txg::from_u64(txg_number),
            entropy.clone(),
        ) {
            Ok(dsl) => dsl,
            Err(e) => {
                // A→B import (K9 Work Item C): there is no OxideFS superblock
                // at `SUPERBLOCK_OFFSET`, so the durable state is the C MOS —
                // rebuild the pool from the label's `ub_rootbp`. A hole rootbp
                // means there is no C-MOS either (nothing to import).
                crate::p07ab!("P07AB_IMP DslPool::open failed: {e:?}");
                if c_root.is_hole() {
                    return Err(Error::PoolNotFound);
                }
                // The per-top space surfaces (K7-4): each top's label fields
                // as one [`TopSpaceImport`], sorted by the label `id` so the
                // data top (`id` 0) leads — its surface is the pool's primary
                // one (`c_root_superblock`'s `sb.vdev_size` + the log-spacemap
                // anchor). A top with a zeroed `metaslab_array` is all-free +
                // lazy (C `vdev_metaslab_create`); a top without a label
                // `asize` falls back to the pool-level `space_asize` bound.
                let mut c_tops: Vec<TopSpaceImport> = candidates
                    .iter()
                    .map(|t| TopSpaceImport {
                        vdev_id: t.get_u64("id").unwrap_or(0),
                        vdev_size: t.get_u64("asize").filter(|&a| a > 0).unwrap_or(space_asize),
                        ashift_hint: t.get_u64("ashift"),
                        // A `0` shift is the non-allocating-top sentinel (an
                        // OX-stamped label), not a valid value — treat it as
                        // absent and let `c_root_superblock` re-derive it
                        // from the top's size (C `vdev_metaslab_init`).
                        ms_shift_hint: t.get_u64("metaslab_shift").filter(|&s| s != 0),
                        metaslab_array: t.get_u64("metaslab_array").filter(|&a| a != 0),
                        // A config-only added top (C `vd->vdev_nonallocating`):
                        // no metaslab in C (`vdev_metaslab_init` early
                        // returns) — the import must not install an
                        // allocatable group for it (it would re-enter the
                        // rotor and C `zpool destroy` would meet the
                        // double-allocation class this flag exists to
                        // prevent).
                        noalloc: t.get_u64("nonallocating").unwrap_or(0) != 0,
                        // dRAID group-width row (C `vdev_draid_metaslab_init`):
                        // `groupwidth << ashift` where `groupwidth = ndata +
                        // nparity` (`draid_ndata` + the draid node's `nparity`).
                        // 0 for a non-dRAID top. Read per-top (the pool-level
                        // `raidz_scale` only describes the data top). Needed
                        // so the import applies the same metaslab-boundary
                        // rounding C applies — the space-map entries are
                        // relative to `sm_start`, so the boundaries must match
                        // C's exactly (F-7).
                        draid_row: {
                            let ashift = t.get_u64("ashift").unwrap_or(0);
                            let ndata = t.get_u64("draid_ndata").unwrap_or(0);
                            if ndata == 0 {
                                0
                            } else {
                                (ndata + t.get_u64("nparity").unwrap_or(0)) << ashift
                            }
                        },
                    })
                    .collect();
                c_tops.sort_by_key(|t| t.vdev_id);
                match DslPool::open_from_c_root_tops(
                    &label_name,
                    ArcCache::new(arc_target),
                    dsl_executor(top_idx, &vdevs, legs),
                    Txg::from_u64(txg_number),
                    c_root,
                    c_tops,
                    c_top_zap,
                    entropy,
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

        // ── Hot spares (C `spa_ld_open_aux_vdevs` + `load_nvlist`,
        // spa.c:5547-5580 / 2708-2737) ──────────────────────────────────
        // Read the MOS `spares` object (the B→A source of truth — C
        // persists the spare list in the MOS pool dir, not the label
        // config) into `Spa::spares`. The spares are **outside** the
        // vdev table (they never fold into `guid_sum`, C computes it over
        // `spa->spa_vdev`'s children only). A spare entry whose device is
        // not among the open leaves is skipped (C `vdev_open` fails → the
        // spare is `UNAVAIL`, not added to `sav_vdevs`; the pool still
        // imports). `setup.spares` is the pre-DslOpen empty placeholder
        // (phase 1 cannot read the MOS); the real list is read here.
        let spares: Vec<SpareInfo> = {
            // C `spa_load_spares` (spa.c:2433-2554): each named spare is
            // opened **among the caller's provided devices** (a spare is
            // not in the vdev table — the table only has the data legs), so
            // the match is against `provided_leaves`, not the vdev table.
            match dsl.read_aux_spares(Txg::from_u64(txg_number)) {
                Ok(Some(entries)) => entries
                    .into_iter()
                    .filter_map(|(path, guid)| {
                        let (_, dev, psize) = provided_leaves
                            .iter()
                            .find(|(p, _, _)| p.as_str() == path)
                            .or_else(|| {
                                let base = path.rsplit('/').next();
                                provided_leaves.iter().find(|(p, _, _)| {
                                    p.as_str().rsplit('/').next() == base
                                })
                            })?
                            .clone();
                        // C `spa_load_spares` derives the spare's device
                        // class from the opened device (a regular file is
                        // `file`, a block device `disk`) — `vdev_replace`
                        // emits the node with that `type`, so a file-backed
                        // spare must be `File` or the re-emit is `disk` and
                        // C/Rust refuse to open a file as a block device.
                        let kind = if dev.is_block_device() {
                            VdevKind::Disk
                        } else {
                            VdevKind::File
                        };
                        Some(SpareInfo {
                            path,
                            kind,
                            dev,
                            psize,
                            guid,
                        })
                    })
                    .collect(),
                Ok(None) => Vec::new(),
                // A corrupt spares object is a C `VDEV_AUX_CORRUPT_DATA`
                // (spa.c:5571) — refuse the import.
                Err(e) => return Err(e),
            }
        };

        // ── L2ARC (cache) vdevs (C `spa_ld_open_aux_vdevs` +
        // `spa_load_l2cache`, spa.c:5583-5598 / 2555-2700) ──────────────
        // Read the MOS `l2cache` object (C `DMU_POOL_L2CACHE`) into
        // `Spa::l2cache`. Exactly the spare mechanism — the pool dir key
        // (`l2cache`) and config array key (`l2cache`) differ, and the
        // entry's `ashift` is carried (C `VDEV_CONFIG_L2CACHE` emits it) —
        // but the object shape is the same `PACKED_NVLIST`. A cache entry
        // whose device is not among the open leaves is skipped (C
        // `vdev_open` fails → the cache is not added to `sav_vdevs`; the
        // pool still imports).
        let l2cache: Vec<L2CacheInfo> = {
            match dsl.read_aux_l2cache(Txg::from_u64(txg_number)) {
                Ok(Some(entries)) => entries
                    .into_iter()
                    .filter_map(|(path, guid, ashift)| {
                        let (_, dev, psize) = provided_leaves
                            .iter()
                            .find(|(p, _, _)| p.as_str() == path)
                            .or_else(|| {
                                let base = path.rsplit('/').next();
                                provided_leaves.iter().find(|(p, _, _)| {
                                    p.as_str().rsplit('/').next() == base
                                })
                            })?
                            .clone();
                        let kind = if dev.is_block_device() {
                            VdevKind::Disk
                        } else {
                            VdevKind::File
                        };
                        Some(L2CacheInfo {
                            path,
                            kind,
                            dev,
                            psize,
                            guid,
                            ashift,
                        })
                    })
                    .collect(),
                Ok(None) => Vec::new(),
                // A corrupt l2cache object is a C `VDEV_AUX_CORRUPT_DATA`
                // (spa.c:5590) — refuse the import.
                Err(e) => return Err(e),
            }
        };

        // An imported pool's per-vdev ZAP ids are the MOS config's **real**
        // ids (C `vdev_alloc`'s VDEV_ALLOC_LOAD loads the same keys, vdev.c:
        // 1002-1047): C allocates the ZAPs wherever its own allocator places
        // them — not the canonical 128+ block — so a K7-4 `vdev_add`'s
        // re-emit (`commit_mos_config`) must stamp the live real ids for the
        // pre-existing vdevs (an added top's vdevs still get no ZAP key —
        // the bound-check in `vdev_mos_config_generate` handles that).
        // Stamping the derive for a C-created pool names freed objects and a
        // C re-import panics on the first `zap_add` (the P08 `a2b_add`
        // wedge). The derive is the fallback only: a config without a live
        // zap layout (no `has_per_vdev_zaps` sentinel, no keys, or a
        // dangling id) falls back to the leaf-count-derivation.
        // Computed before `vdevs` is moved into the struct below.
        let top_asize = if vdevs[top_idx].asize() > 0 {
            vdevs[top_idx].asize()
        } else {
            space_asize
        };
        let ms_shift = vdevs[top_idx]
            .ms_shift
            .unwrap_or_else(|| crate::vdev::metaslab_shift_for(top_asize));
        let ms_count = (top_asize >> ms_shift).max(1) as usize;
        let mut vdev_zaps = VdevZapLayout::for_vdevs(&vdevs, ms_count);
        if let Some((top, leaves, root)) = dsl.read_real_vdev_zaps(Txg::from_u64(txg_number)) {
            vdev_zaps.top_zap = top;
            vdev_zaps.leaf_zaps = leaves;
            vdev_zaps.root_zap = root;
        }

        // The allocation-class bias (C `vdev_load`, vdev.c:3888): read from
        // each top's **top ZAP**, not the config (the label / MOS config are
        // both `getstats=false` and carry no `alloc_bias` — vdev_label.c:532
        // + zfs.h:880 `/* not stored on disk */`). C reads each top's ZAP
        // independently and applies whatever bias entry it finds: the data
        // top's ZAP has none (`ENOENT` → stays `VDEV_BIAS_NONE`), the
        // special top's ZAP carries `"special"` (→ `VDEV_BIAS_SPECIAL`).
        // `build_node` leaves `alloc_bias` at `NONE` (C-faithful: the config
        // node carries no `alloc_bias`); this read is the import's source,
        // exactly as C's `vdev_load` is. The bias is applied by **guid**
        // (the config node's `guid` and the vdev table's `guid` are the
        // same value — both from `node_config`), never by position.
        if let Some(biases) = dsl.read_top_biases(Txg::from_u64(txg_number)) {
            for (guid, bias) in biases {
                if let Some(b) = AllocBias::from_str(&bias) {
                    for v in vdevs.iter_mut() {
                        if v.guid == guid && v.alloc_bias == AllocBias::None {
                            v.alloc_bias = b;
                        }
                    }
                    // G-11 Bug 2: a Special / Log top is C's *own* metaslab
                    // class (spa_preferred_class), not the pool's normal class —
                    // so the pool's own MOS / dataset blocks are not allocated
                    // onto it. The C-root open path installed its group in the
                    // general rotor (c_root_superblock → set_c_space_multi),
                    // which triplicated OX's own blocks *across* the data and
                    // special tops (the cross-top spread → double allocation →
                    // BadChecksum on the special / log data plane). Keep the
                    // group present (so a block C placed on the special top is
                    // still routable / freeable — the F-1 C-import stays green)
                    // but pull it out of the normal-class rotor. The bias is
                    // resolved by guid here (C vdev.c:3888); the top's vdev id
                    // (the DVA vdev the rotor stamps) comes from the import's
                    // per-top candidate that owns this guid.
                    if !matches!(b, AllocBias::None) {
                        if let Some(c) = candidates.iter().find(|c| c.get_u64("guid") == Some(guid)) {
                            if let Some(id) = c.get_u64("id") {
                                dsl.exclude_from_rotor(id);
                            }
                        }
                    }
                }
            }
        }

        // The executor's leg list is frozen here (see `Spa::fanout_legs`):
        // at import, the current table **is** the fan-out set.
        let fanout_legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();

        Ok(Box::new(Spa {
            name,
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            fault_flags,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg,
            vdev_zaps,
            data_region_size,
            arc_target,
            dsl: Box::new(dsl),
            fanout_legs,
            scan: None,
            spares,
            l2cache,
        }))
        }

    /// Import (open) an existing pool over `leaves` with the
    /// `zpool import` option surface — two-phase dispatch to keep each
    /// frame small (kernel stack budget, M3).
    #[inline(never)]
    pub fn import_opts(
        leaves: Vec<(String, Arc<dyn BlockIo>, u64)>,
        expect_guid: Option<u64>,
        rename: Option<&str>,
        force: bool,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let setup = Self::import_setup(leaves.as_slice(), expect_guid, rename, force)?;
        Self::import_dsl_and_labels(setup, entropy)
    }

}
