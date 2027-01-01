// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool open / close and superblock persistence.

use super::*;

use oxidefs_kernel::{sync::Arc, EntropySource};

/// The A→B C-state fallback: the label's `ub_rootbp` (the C MOS root,
/// rebuilt by [`c_root_superblock`]) plus the per-top space surfaces
/// (each top's label fields — [`TopSpaceImport`] — `id` order) and the
/// data top's ZAP (the C log-spacemap state, [`Self::open_from_c_root`]'s
/// `top_zap`).
pub(super) struct CState {
    root: BlkPtr,
    tops: Vec<TopSpaceImport>,
    top_zap: Option<u64>,
}

/// The 15.18 `open_impl` dispatch hand-off (R6: a heap-resident struct the
/// worker trampoline reconstructs). The caller moves the owned arguments
/// into this `Box`; the worker consumes it (its fields are moved out by
/// `open_inner`) and drops the box at the end.
///
/// `Send` is required for the cross-kworker hand-off (the worker is a
/// different task). All fields are `Send`: `String`, `ArcCache` (a
/// `Box<Arc<Mutex<_>>>`), `DslExecutor` (an `Arc<dyn ZioExecutor + Send +
/// Sync>`), `Txg` (a `u64`), `Arc<dyn EntropySource>` (the source is
/// `Send + Sync`), and `Option<CState>` (`BlkPtr` + `Vec<TopSpaceImport>`
/// + `Option<u64>` are all `Send`).
#[cfg(feature = "no_std")]
pub(super) struct DeepOpenArgs {
    name: alloc::string::String,
    arc: ArcCache,
    exec: DslExecutor,
    txg: oxidefs_core::Txg,
    entropy: oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource>,
    c_state: Option<CState>,
}

impl DslPool {
    /// Open an existing pool (C `dsl_pool_open`): read the superblock, detect
    /// the on-disk layout (K2a Step 2 — the NEW C-importable dir-tree vs the
    /// OLD name-ZAP MVP), and reconstruct the dataset map from the durable
    /// state (the dir-tree walk for NEW, the name ZAP + block-0 headers for
    /// OLD). A crashed create / destroy is swept on the way in (C
    /// `dsl_destroy_inconsistent`).
    ///
    /// `entropy` — the draw source for any dataset created **after** the open
    /// (C `random_get_pseudo_bytes`, `dsl_dataset.c:1204`): the caller must
    /// supply a source that is fresh across opens — the std callers use the
    /// OS RNG (as [`Self::create`] does), so a pool re-opened by a new
    /// process draws fresh guids instead of replaying a deterministic stream
    /// (a per-open fixed seed would hand every post-open dataset in a new
    /// process the same guid, defeating the incremental-receive guid gate).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no dataset is named `name` (the wrong
    ///   pool for this device);
    /// - [`Error::Corrupt`] — a bad superblock, dir / dataset bonus, or
    ///   dataset block;
    /// - the mapped ZIO error on a read failure.
    pub fn open(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Self> {
        Self::open_impl(name, arc, exec, txg, entropy, None)
    }

    /// Open a pool whose durable state is the **C on-disk model** (the A→B
    /// import, K9 Work Item C): there is no OxideFS superblock, so the MOS is
    /// reconstructed from the label's `ub_rootbp` (the C `objset_phys_t` root
    /// — [`c_root_superblock`]), and the C space allocator is seeded from the
    /// pool's space maps (K9 Work Item D / item 3). `vdev_size` bounds the
    /// geometry. `ashift_hint` / `ms_shift_hint` are the label config's
    /// top-vdev `ashift` / `metaslab_shift` (C persists its own
    /// `vd->vdev_ashift` / `vd->vdev_ms_shift` there) — **hints**, not
    /// decode re-derives them from the pool's own data: `ashift` from the
    /// space maps' `smp_alloc` ([`resolve_ashift`]); `ms_shift` is a
    /// deterministic function of the vdev size ([`metaslab_shift_for`]), so the
    /// label hint (the same value C stored) only breaks the absent case.
    /// `metaslab_array = None` (or `0`) means a fresh pool — the group is
    /// all-free and lazy (C `vdev_metaslab_create`), otherwise its
    /// `metaslab_array` object's entries name each metaslab's space-map
    /// object. `top_zap = None` (or `0`) means no C log-spacemap state is
    /// addressable — the pool's unflushed txg array and log ZAP are skipped
    /// (all-free deltas, the B→A / no-crash state); otherwise the label's
    /// top-node `com.delphix:vdev_zap_top` object is opened for the
    /// `ms_unflushed_phys_txgs` array and the C log space maps (the
    /// `com.delphix:log_spacemap` ZAP, named by the pool dir) are replayed
    /// onto the group (C `spa_ld_log_sm_cb`).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — the root is a hole (no C MOS on disk);
    /// - [`Error::Corrupt`] — a bad `objset_phys_t` / dnode array, or a C
    ///   log-spacemap invariant violation (an unflushed txg with no log);
    /// - the mapped ZIO error on a read / verify failure.
    pub fn open_from_c_root(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        root: BlkPtr,
        vdev_size: u64,
        ashift_hint: Option<u64>,
        ms_shift_hint: Option<u64>,
        metaslab_array: Option<u64>,
        top_zap: Option<u64>,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Self> {
        // The one-top case: the top's label fields are the pool's (C's
        // one-top pools stamp the surface on the only top — byte-identical
        // to the pre-K7-4 call shape).
        Self::open_from_c_root_tops(
            name,
            arc,
            exec,
            txg,
            root,
            vec![TopSpaceImport {
                vdev_id: 0,
                vdev_size,
                ashift_hint,
                ms_shift_hint,
                metaslab_array,
                noalloc: false,
                // This one-top convenience path is used by non-dRAID tests; a
                // dRAID top goes through `open_from_c_root_tops` (the C-import
                // path, which carries `top.draid_row`). 0 = non-dRAID.
                draid_row: 0,
            }],
            top_zap,
            entropy,
        )
    }

    /// [`Self::open_from_c_root`] over **every** top (the multi-top A→B
    /// import, K7-4): `tops` carries one [`TopSpaceImport`] per top-level
    /// vdev (its label's `id` / `asize` / `ashift` / `metaslab_shift` /
    /// `metaslab_array`), each top decoding its own metaslab group from its
    /// own `metaslab_array` object (C `vd->vdev_ms_array` is per-top — a
    /// `zpool add` top owns its own array), all groups installed as one
    /// C space allocator routed by vdev id ([`crate::dmu::space::SpaSpace`]).
    ///
    /// `tops` must be non-empty (a pool always has at least one top); its
    /// order is irrelevant (the groups sort by vdev id on install) but the
    /// data top's (`id` 0) surface must be present — the log-spacemap
    /// replay anchors on it.
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — the root is a hole (no C MOS on disk);
    /// - [`Error::Corrupt`] — a bad `objset_phys_t` / dnode array, a
    ///   space map that does not decode, or a C log-spacemap invariant
    ///   violation (an unflushed txg with no log);
    /// - [`Error::InvalidArgument`] — `tops` is empty;
    /// - the mapped ZIO error on a read / verify failure.
    pub fn open_from_c_root_tops(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        root: BlkPtr,
        tops: Vec<TopSpaceImport>,
        top_zap: Option<u64>,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Self> {
        Self::open_impl(
            name,
            arc,
            exec,
            txg,
            entropy,
            Some(CState {
                root,
                tops,
                top_zap: top_zap.filter(|&t| t != 0),
            }),
        )
    }

    /// [`Self::open`] with an optional A→B C-state fallback (`c_state` =
    /// the label's `ub_rootbp` + the per-top space surfaces
    /// ([`TopSpaceImport`]) + the data top's ZAP): when the OxideFS
    /// superblock is absent / corrupt, the durable state is rebuilt from
    /// the C MOS root.
    #[inline(never)]
    /// The 15.18 seam: the **import path**'s deep work (C `dsl_pool_open` +
    /// `dsl_destroy_inconsistent` + the first sync). See [`Self::open`] for
    /// the dispatch design.
    ///
    /// # The 15.18 dispatch seam (the `open_impl` cut)
    ///
    /// In the **kernel** (`no_std`) build this method dispatches the open
    /// body ([`Self::open_inner`]) onto the **second** engine kworker
    /// (`oxidefs_kernel::deep::run_deep_raw` — `ox_engine_deep_wq`, its own
    /// 16 KiB stack) and blocks in `wait_for_completion` while the worker
    /// runs it. The caller's stack only pays for the dispatch frame; the
    /// whole `open_inner → read_superblock → c_root_superblock →
    /// destroy_inconsistent → free_dataset → … → Zio::execute →
    /// apply_transform → aes_ccm_*` chain lives on the *worker's* stack.
    ///
    /// In the **host** build the body runs inline (no box, no thread — the
    /// 3,241 tests assume inline execution and see no change).
    ///
    /// The result (`OxideResult<DslPool>`) is **heap-allocated** in the
    /// worker (a `Box<DslPool>` / `Box<Error>` whose pointer is returned
    /// across the C boundary) and **reconstructed** in the caller. `DslPool`
    /// is `Send` (the engine invariant — the `SyncJob` closures capture
    /// `&mut DslPool` and are `Send + Sync`, which requires `DslPool: Send`),
    /// so the cross-kworker hand-off is sound.
    ///
    /// # Soundness (R2/R4)
    ///
    /// * The caller holds the pool lock (or is in the import path where the
    ///   pool does not yet exist — the `DslPool` is a fresh heap object the
    ///   worker creates) and is **blocked** in `wait_for_completion` for the
    ///   whole call — it cannot touch the `DslPool` while the worker runs.
    /// * The worker does **not** acquire any lock the caller holds (R4):
    ///   `open_inner` constructs a fresh `DslPool` (no pool lock held) and
    ///   works on it without re-locking.
    #[inline(never)]
    pub(super) fn open_impl(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        entropy: Arc<dyn EntropySource>,
        c_state: Option<CState>,
    ) -> OxideResult<Self> {
        // The 15.18 seam: host build runs the body inline (no box, no thread
        // — R7: the 3,241 tests assume inline execution). Kernel build
        // dispatches it onto the second kworker (the worker's 16 KiB stack
        // pays for the open + read + sync + transform tail, not the caller's).
        #[cfg(not(feature = "no_std"))]
        {
            return Self::open_inner(name, arc, exec, txg, entropy, c_state);
        }
        #[cfg(feature = "no_std")]
        {
            return Self::open_inner_dispatch(name, arc, exec, txg, entropy, c_state);
        }
    }

    /// The kernel (`no_std`) open dispatch: run [`Self::open_inner`] on the
    /// second kworker (the 15.18 seam). See [`Self::open_impl`] for the
    /// design.
    #[inline(never)]
    #[cfg(feature = "no_std")]
    fn open_inner_dispatch(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        entropy: Arc<dyn EntropySource>,
        c_state: Option<CState>,
    ) -> OxideResult<Self> {
        use oxidefs_kernel::deep as oxdeep;
        use oxidefs_kernel::sync as oxs;

        // The hand-off args (R6: a heap-resident struct, no closure). The
        // caller moves the owned arguments into the `DeepOpenArgs` box; the
        // worker reconstructs them and runs `open_inner`, returning the
        // result as a heap-allocated pointer (`Box<DslPool>` / `Box<Error>`).
        //
        // The `name: &str` is tricky (a borrow, not owned). The caller
        // (import path) already owns the `String` (it decoded it from the
        // label); we `to_owned()` it here so the worker can reconstruct it.
        // This is one extra heap allocation (a `String`) — acceptable for the
        // import path (a rare, slow operation, not a hot loop).
        let name_owned = name.to_string();

        // The `DeepOpenArgs` box (heap-resident, `Send`). The worker drops
        // it at the end (the `Box<DeepOpenArgs>` is the worker's ownership).
        let args = Box::new(DeepOpenArgs {
            name: name_owned,
            arc,
            exec,
            txg,
            entropy,
            c_state,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        // The worker trampoline (R6: a *named* fn, no captures). Reconstructs
        // the `DeepOpenArgs` from the raw pointer, runs `open_inner`,
        // heap-allocates the result (a `Box<DslPool>` on Ok / a `Box<Error>`
        // on Err), drops the args box, and returns the result pointer.
        //
        // The signature must match the `DeepFn` type
        // (`extern "C" fn(*mut c_void) -> isize`). The result is encoded
        // as an `isize` pointer:
        //   - Ok: the `Box<DslPool>` pointer (non-null, aligned ≥ 8, bit 0
        //     clear).
        //   - Err: the `Box<Error>` pointer (non-null, aligned ≥ 8) tagged
        //     with bit 0 set (a pointer is aligned ≥ 8, so bit 0 is 0;
        //     setting it distinguishes Err from Ok). The caller clears the
        //     bit and reconstructs the `Box<Error>`.
        extern "C" fn open_deep_fn(arg: *mut core::ffi::c_void) -> isize {
            // Reconstruct the `DeepOpenArgs` (the caller moved the owned
            // arguments into it).
            let args = unsafe { Box::from_raw(arg as *mut DeepOpenArgs) };
            // Run the open body.
            let result = match DslPool::open_inner(
                &args.name,
                args.arc,
                args.exec,
                args.txg,
                args.entropy,
                args.c_state,
            ) {
                Ok(pool) => {
                    // Ok: heap-allocate the `DslPool` and return its pointer
                    // (the caller reconstructs it via `Box::from_raw`).
                    let pool_box = Box::new(pool);
                    let ptr = Box::into_raw(pool_box) as isize;
                    ptr // non-null, aligned ≥ 8, low 3 bits 0 (Ok tag)
                }
                Err(e) => {
                    // Err: heap-allocate the `Error` and return its pointer,
                    // tagged with bit 0 (Err tag — a pointer is aligned ≥ 8,
                    // so bit 0 is 0; setting it distinguishes Err from Ok).
                    let e_box = Box::new(e);
                    let ptr = (Box::into_raw(e_box) as isize) | 1;
                    ptr // bit 0 set (Err tag)
                }
            };
            // The `DeepOpenArgs` was consumed (its fields moved out by
            // `open_inner`); drop the box (the fields are already moved, so
            // the `Drop` impl is a no-op for them).
            // NOTE: `args` is dropped here (the `Box<DeepOpenArgs>` is the
            // worker's ownership). The fields were moved out by
            // `open_inner`, so the `Drop` is a no-op for them.
            result
        }

        let result_ptr = oxdeep::run_deep_raw(open_deep_fn, args_raw);
        let result_ptr = result_ptr as usize;
        if result_ptr & 1 != 0 {
            // Err: reconstruct the `Box<Error>` (clear the tag bit).
            let e_ptr = (result_ptr & !1) as *mut Error;
            let e = unsafe { *Box::from_raw(e_ptr) };
            Err(e)
        } else if result_ptr == 0 {
            // A dispatch failure (the C shim returned `-EIO` on timeout /
            // OOM — encoded as `0` by the trampoline, which never happens
            // because the trampoline always returns a non-null pointer).
            // In practice this is unreachable (the trampoline always returns
            // a non-null pointer), but handle it defensively.
            Err(Error::Io)
        } else {
            // Ok: reconstruct the `Box<DslPool>`.
            let pool_ptr = result_ptr as *mut DslPool;
            let pool = unsafe { *Box::from_raw(pool_ptr) };
            Ok(pool)
        }
    }

    /// The open body (C `dsl_pool_open`). The 15.18 seam dispatches this onto
    /// the second kworker (see [`Self::open_impl`]).
    ///
    /// # NO LOCK ACQUISITION (15.18-R4)
    ///
    /// This body constructs a **fresh** `DslPool` (no pool lock held) and
    /// works on it without re-locking. The caller is blocked in
    /// `wait_for_completion` while this runs, so any re-acquisition of a
    /// lock the caller holds would deadlock.
    #[inline(never)]
    pub(super) fn open_inner(
        name: &str,
        arc: ArcCache,
        exec: DslExecutor,
        txg: Txg,
        entropy: Arc<dyn EntropySource>,
        c_state: Option<CState>,
    ) -> OxideResult<Self> {
        if name.is_empty() {
            return Err(Error::InvalidArgument);
        }
        // The durable state: the OxideFS superblock, or (A→B) the C MOS root.
        // A C pool has no OxideFS superblock at `SUPERBLOCK_OFFSET` (its magic
        // check fails), so the legacy read falls through to the C path.
        let (mut sb, top_space_maps, log_sm_objs) = match read_superblock(&exec, txg) {
            // Heap-boxed (M3 kernel-stack budget): `DmuSuperblock` is 208 B by
            // value, and this frame already carries the 848 B `Self` local —
            // every `sb` use below goes through a clone (sret slot), so the
            // by-value local buys nothing but ~400 B of stack.
            Ok(sb) => (sb, Vec::new(), Vec::new()),
            Err(_) => {
                let c_state = c_state.ok_or(Error::PoolNotFound)?;
                let r = c_root_superblock(
                    &arc,
                    &exec,
                    txg,
                    c_state.root,
                    &c_state.tops,
                    c_state.top_zap,
                );
                match r {
                    Ok(v) => (v.0, v.1, v.2),
                    Err(e) => return Err(e),
                }
            }
        };

        // Layout detection (K2a Step 2): the NEW C-importable layout names
        // `root_dataset` in the pool dir (MOS object 1); the OLD name-ZAP
        // layout (the K2 MVP) has no such key, so it falls through to the
        // name-map reconstruction.
        let is_new = {
            let io = ZapIo::new(txg, &arc, &exec);
            let mut zap =
                Zap::open(*sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).map_err(|e| {
                    crate::p07ab!("P07AB_OI Zap::open failed: {e:?}");
                    e
                })?;
            let present = matches!(zap.lookup(b"root_dataset", &io), Ok(_));
            sb = zap.close();
            present
        };

        let (mut datasets, root_dsobj) = if is_new {
            open_new_layout(sb.clone(), &arc, &exec, txg, name).map_err(|e| {
                crate::p07ab!("P07AB_OI open_new_layout failed: {e:?}");
                e
            })?
        } else {
            open_old_layout(sb.clone(), &arc, &exec, txg, name).map_err(|e| {
                crate::p07ab!("P07AB_OI open_old_layout failed: {e:?}");
                e
            })?
        };
        let layout = if is_new {
            DslLayout::New
        } else {
            DslLayout::Old
        };

        // Derive each clone's origin name (C `dsl_dataset_origin_snapname`):
        // `dd_origin_obj` is the durable record, the name is derived from the
        // pool's name map at open — `origin_name` is not a wire field (see
        // [`DslDataset::origin_name`]), so it does not survive a reopen unless
        // resolved here.
        // Insert-per-element (not `.collect()`): the std `FromIterator`
        // fast path stable-sorts a drained `Vec` (a 4 KiB `driftsort_main`
        // stack frame past 20 datasets) — the kernel's 16 KiB task stack
        // cannot absorb that on the open path (M3 blocker). `datasets`
        // iterates in key order, so the inserts are already sorted.
        let mut obj_to_name: BTreeMap<u64, String> = BTreeMap::new();
        for (obj, d) in &datasets {
            obj_to_name.insert(*obj, d.name.clone());
        }
        // The pool's `$ORIGIN` origin snap (C `dp_origin_snap`): a dataset whose
        // `dd_origin_obj` is this snap is NOT a clone (C `dsl_dir_is_clone`,
        // dsl_dir.c:994), so its `origin` property is empty (`-` in the
        // display). C sets `dd_origin_obj = dp->dp_origin_snap` on every
        // created dataset, so this must be suppressed or every row shows the
        // `$ORIGIN` snap. The root dir's `dd_origin_obj` names it.
        let origin_snap_obj = datasets
            .get(&root_dsobj)
            .map(|d| d.dd.dd_origin_obj)
            .unwrap_or(0);
        for ds in datasets.values_mut() {
            if ds.dd.dd_origin_obj != 0 && ds.dd.dd_origin_obj != origin_snap_obj {
                if let Some(name) = obj_to_name.get(&ds.dd.dd_origin_obj) {
                    ds.origin_name = name.clone();
                }
            }
        }

        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // — recovered from the durable records so the sync's hole-filling
        // sweep exempts them across a reopen too (O1): the root dir's
        // `dd_origin_obj` names the origin snap (C `dsl_dir_phys_t`), and
        // the head is the other dataset of the snap's `$ORIGIN` dir.
        let mut origin_datasets = BTreeSet::new();
        if layout == DslLayout::New {
            if let Some(root_ds) = datasets.get(&root_dsobj) {
                let snap_obj = root_ds.dd.dd_origin_obj;
                if snap_obj != 0 {
                    if let Some(snap_ds) = datasets.get(&snap_obj) {
                        origin_datasets.insert(snap_obj);
                        let origin_dir = snap_ds.ds.ds_dir_obj;
                        for (obj, ds) in &datasets {
                            if *obj != snap_obj && ds.ds.ds_dir_obj == origin_dir {
                                origin_datasets.insert(*obj);
                                break;
                            }
                        }
                    }
                }
            }
            // C-parity clone origins beyond the `$ORIGIN` pair: every record
            // carrying a live `ds_next_clones_obj` ZAP (C
            // `dsl_dataset_create_sync_dd` allocates it on the first clone,
            // dsl_dataset.c:1257-1264, and never frees it while the snapshot
            // lives — the `l3x` pool's `data@o` record, `next_clones = 395`,
            // among them). Such an origin uses the D5 protocol — the
            // `ds_num_children` counter plus the `ds_next_clones_obj` /
            // `dd_clones` ZAPs — not the O13 `dd_clones` count, so it must be
            // registered: the clone destroy (`destroy_clone_bookkeeping`),
            // the `snap_clone_count` gate, and the G6 `dd_clones` free all
            // dispatch on [`Self::clone_bookkeeping_is_d5`] (this set **or**
            // a `ds_num_children != 0` record — the latter half covers a C
            // snapshot that has never carried a clone, both ZAP ids still 0)
            // (C `dsl_destroy_head_sync_impl`, dsl_destroy.c:1049-1099 — a
            // clone whose origin took the O13 path instead left the origin's
            // count and both ZAP entries dangling, the
            // `l3x_clone_destroy.sh` failure signature).
            // The predicate here is the ZAP, not `ds_num_children`: an OX
            // head counts its snapshots in `ds_num_children` (see
            // [`Self::snapshot`]), which a count-based filter would
            // mis-register in this set (the set also feeds the O1
            // hole-filling exemption and the G6 free, where a head member is
            // significant).
            for (obj, d) in &datasets {
                if d.ds.ds_next_clones_obj != 0 {
                    origin_datasets.insert(*obj);
                }
            }
        }
        // The on-disk record state just read (the OLD layout's block-0
        // extras restored the resume state, the NEW layout's pool-dir key
        // restore in `open_new_layout` did) is the sync's persistence
        // baseline: a later change (a receive setting / clearing the
        // `INCONSISTENT` flag or the resume state) forces the rewrite.
        // Insert-per-element (not `.collect()`): the std `FromIterator`
        // fast path stable-sorts a drained `Vec` (a 4 KiB `driftsort_main`
        // stack frame past 20 datasets) — the kernel's 16 KiB task stack
        // cannot absorb that on the open path (M3 blocker).
        let mut persisted: BTreeMap<u64, (bool, Option<crate::resume::ResumeToken>)> =
            BTreeMap::new();
        for (obj, d) in &datasets {
            persisted.insert(*obj, (d.ds.is_inconsistent(), d.resume_state.clone()));
        }
        let mut pool = Self {
            sb,
            name: name.to_string(),
            root_dsobj,
            origin_datasets,
            datasets,
            layout,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            entropy,
            creation_clock: 0,
            data_root_offs: BTreeMap::new(),
            mos_array_offs: Vec::new(),
            mos_ind_off: None,
            mos_root_off: None,
            mos_dirty: false,
            last_mos_root: None,
            dir_used_seed: None,
            data_charge: BTreeMap::new(),
            top_space_maps,
            log_sm_objs,
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
            mutate_gate: MutateGate::default(),
            persisted,
        };
        // K4: recover the recorded data-objset root offsets from the on-disk
        // `ds_bp`s (the in-memory `data_root_offs` was reset above) so a
        // re-wire at [`Self::sync`] reuses them in place. The MOS root's
        // offsets (`mos_root_off` / `mos_array_offs`) need the label's
        // `ub_rootbp`, which only the `Spa` layer holds — it calls
        // [`Self::restore_mos_offsets`] after this.
        if layout == DslLayout::New {
            for (dsobj, ds) in &pool.datasets {
                let bp = BlkPtr::from_raw(ds.ds.ds_bp);
                if !bp.is_hole() {
                    pool.data_root_offs.insert(*dsobj, bp.blk_dva[0].offset);
                }
            }
        }
        // B1 (99.08 P1.1): the pool's shared `empty_bpobj` + the
        // `features_for_write` ZAP (the `EMPTY_BPOBJ` refcount). C's
        // `dsl_pool_open` loads `dp_empty_bpobj` from the pool dir (MOS obj 1)
        // key `empty_bpobj` (bpobj.c, dmu.h:408); the refcount lives in the
        // `features_for_write` ZAP keyed by the `com.delphix:empty_bpobj` GUID
        // (zfeature.c). A B→A pool that created private per-dataset seeds has
        // no `empty_bpobj` key → `None` (the no-decrement path).
        // B5 (99.08 P1.5): the `head_errlog` top ZAPs (C `spa_errlog_init`'s
        // pool dir keys `errlog_scrub` / `errlog_last`) — absent on a B→A
        // pool (OX create writes no errlogs; C creates its own lazily).
        if layout == DslLayout::New {
            if let Ok((empty, fw, scrub, last)) = pool.with_zap(txg, NAME_ZAP_OBJ, |zap, io| {
                let empty = zap.lookup(b"empty_bpobj", io).unwrap_or(0);
                let fw = zap.lookup(b"features_for_write", io).unwrap_or(0);
                let scrub = zap.lookup(b"errlog_scrub", io).unwrap_or(0);
                let last = zap.lookup(b"errlog_last", io).unwrap_or(0);
                Ok((empty, fw, scrub, last))
            }) {
                if empty != 0 {
                    pool.empty_bpobj = Some(empty);
                }
                if fw != 0 {
                    pool.features_write_obj = Some(fw);
                }
                if scrub != 0 {
                    pool.errlog_scrub = Some(scrub);
                }
                if last != 0 {
                    pool.errlog_last = Some(last);
                }
            }
        }
        // The pool's checksum salt (C `spa_load` reads the pool dir's
        // `org.illumos:checksum_salt` — 32 bytes, the `spa_cksum_salt`): the
        // salted (keyed) checksums skein / edonr / blake3 are MACs over the
        // block data + this salt, so the ARC threads it into the ZIO
        // transform pipeline. Absent (or wrong length) → the all-zero
        // default (C: `spa_cksum_salt` is 32 zero bytes until `spa_load`
        // reads it). Not gated on the layout — C pools carry the entry on
        // both layouts, and so do OX-created ones (`create.rs`).
        let salt = pool
            .with_zap(txg, NAME_ZAP_OBJ, |zap, io| {
                zap.lookup_bytes(b"org.illumos:checksum_salt", io)
            })
            .unwrap_or_default();
        if salt.len() == 32 {
            pool.arc.set_cksum_salt(salt.try_into().expect("32 bytes"));
        }
        // P3.1 (99.08): the refuse-never-corrupt gate — evaluate the pool's
        // active feature set (the pool dir's `features_for_read` /
        // `features_for_write` ZAPs) and every dataset's `dedup` /
        // `encryption` / `compression` against OX's modeled set (the meta-
        // rule's "never corrupt" invariant, 99.08 §0): a pool outside it
        // refuses every mutating verb ([`Self::check_mutate_gate`]) rather
        // than risk a silent corruption — no silent writes.
        pool.mutate_gate = evaluate_mutate_gate(&pool, txg);
        pool.destroy_inconsistent(txg)?;
        Ok(pool)
    }

    /// Close the pool (C `dsl_pool_close`), handing back the superblock.
    /// Every write is already durable (write-through), so this is a
    /// hand-off, not a flush.
    #[must_use]
    pub fn close(self) -> DmuSuperblock {
        *self.sb
    }

    // -- accessors ---------------------------------------------------------

    /// Persist the pool superblock (the durable state's commit point, the
    /// crash-consistent order's last data step: an old superblock never
    /// references a missing record).
    ///
    /// A C-model pool's [`DmuSuperblock::persist`] is a no-op — the legacy
    /// blob at [`SUPERBLOCK_OFFSET`] must not exist (C allocates from asize 0
    /// up); a legacy (Old-layout) pool writes it to [`SUPERBLOCK_OFFSET`].
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure (legacy pools only).
    pub(crate) fn persist_superblock(&self, txg: Txg) -> OxideResult<()> {
        self.sb.persist(txg, &self.exec)
    }

    /// The root [`BlkPtr`] of the last-assembled C-visible MOS (`None` until
    /// the first assembly) — the `ub_rootbp` refresh the `Spa` sync / export
    /// paths apply after [`Self::sync`] (K4, C `spa_sync`'s rootbp update).
    #[must_use]
    pub(crate) const fn last_mos_root(&self) -> Option<BlkPtr> {
        self.last_mos_root
    }

    /// The data top's (`top_space_maps[0]`'s) `metaslab_array` object id
    /// (C `vd->vdev_ms_array`; `None` until the first [`Self::sync`] that
    /// persisted the space maps) — the value the `Spa` create/sync paths
    /// stamp into the vdev config (K9 item 5).
    #[must_use]
    pub fn metaslab_array_obj(&self) -> Option<u64> {
        self.top_space_maps
            .first()
            .and_then(|t| t.metaslab_array_obj)
    }

    /// Drop `vdev`'s group from the pool's space allocator — the inverse of
    /// the import's per-top install (`c_root_superblock` → `set_c_space_multi`):
    /// a `zpool remove`'d top's space leaves the pool (C `zpool remove` →
    /// `vdev_free` frees the vdev's metaslabs — the space is neither
    /// allocatable nor counted as free), and the space-map sync stops
    /// materializing the top's `metaslab_array` / space maps (a removed top
    /// must not grow fresh MOS objects on its removal's commit sync).
    /// `false` when the pool has no C-model allocator or no such top.
    pub fn remove_space_group(&self, vdev: u64) -> bool {
        self.sb.remove_c_space_group(vdev)
    }

    /// Rewrite the MOS config object (C `DMU_POOL_CONFIG`)'s body with a new
    /// XDR-packed nvlist, refreshing the 8-byte `nvsize` bonus (K9 item 5):
    /// after the first [`Self::sync`] creates the `metaslab_array` object,
    /// the trusted config a C `zpool import` reads must carry its id — a
    /// stale `0` makes C re-seed all-free space maps and double-allocate.
    ///
    /// Crash-consistent order: the body block first, then the bonus (the
    /// dnode record) as the commit point — the inverse of
    /// [`Self::create_with_config`]'s config-object write.
    ///
    /// Both writes land on blocks already packed into the C-MOS (the
    /// record's bytes and its body block change after the last pack), so
    /// the packed array's checksums are stale until the next
    /// [`Self::assemble_mos_root`] — the caller re-packs (in place) before
    /// committing any label that references this C-MOS.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `config` exceeds the 16 KiB block;
    /// - the MOS write error.
    pub(crate) fn rewrite_mos_config(&mut self, config: &[u8], txg: Txg) -> OxideResult<()> {
        if config.len() > SPA_CONFIG_BLOCKSIZE as usize {
            return Err(Error::InvalidArgument);
        }
        // Resolve the config object's id from the pool dir (MOS obj 1, the
        // `config` key): it is allocated at create by the chunk-model order
        // (not a fixed constant), and C resolves it exactly this way — by
        // name in the pool dir (C `DMU_POOL_CONFIG` lookup) — so both a B→A
        // pool and an imported pool (where C placed it wherever its allocator
        // did) name it the same object.
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let (config_obj, sb) = {
            let mut dir = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io)?;
            let obj = dir.lookup(b"config", &io)?;
            (obj, dir.close())
        };
        let mut mos = Objset::open(*sb, &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        let mut config_block = vec![0u8; SPA_CONFIG_BLOCKSIZE as usize];
        config_block[..config.len()].copy_from_slice(config);
        mos.write(config_obj, 0, config_block, txg, &self.arc, &self.exec)?;
        mos.set_bonus(
            config_obj,
            &(config.len() as u64).to_le_bytes(),
            &self.arc,
            txg,
            &self.exec,
        )?;
        // The packed C-MOS is stale (the record + body changed after the
        // last pack) — the C-visible MOS must be re-packed before it is
        // referenced by any label.
        self.mos_dirty = true;
        self.sb = mos.close();
        Ok(())
    }

    /// Read the pool's registered hot spares from the MOS (C
    /// `spa_ld_open_aux_vdevs` + `load_nvlist`, spa.c:5547-5580 /
    /// 2708-2737): the pool dir (MOS object 1) names the `spares` key (C
    /// `DMU_POOL_SPARES`); its value is a `DMU_OT_PACKED_NVLIST` object
    /// whose bonus is the 8-byte `nvsize` and whose body is the packed
    /// nvlist carrying a `spares` array. `None` when the pool has no
    /// `spares` entry (a spare-less pool — C's `spa_dir_prop` ENOENT
    /// branch); `Ok(vec![])` when the entry exists with an empty array
    /// (C's `spa_sync_aux_dev` `sav_count == 0` shape).
    ///
    /// Each returned pair is `(path, guid)` — the same shape
    /// [`Self::sync_aux_spares`] persists.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the object's bonus / body is malformed;
    /// - the MOS read error.
    pub(crate) fn read_aux_spares(&self, txg: Txg) -> OxideResult<Option<Vec<(String, u64)>>> {
        use oxidefs_nvpair::Nvlist;

        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let spare_obj: u64 = {
            let mut dir = match Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io) {
                Ok(d) => d,
                Err(_) => return Ok(None), // no pool dir → no spares
            };
            match dir.lookup(b"spares", &io) {
                Ok(o) => o,
                Err(_) => return Ok(None), // no `spares` key (C ENOENT)
            }
        };
        let nvlist_bytes = {
            let mut mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )?;
            // The bonus (the 8-byte `nvsize`).
            let bonus = mos.bonus(spare_obj, &self.arc, txg, &self.exec)?;
            if bonus.len() != 8 {
                return Err(Error::Corrupt);
            }
            let nvsize = u64::from_le_bytes(bonus.try_into().unwrap());
            // The body block (C `load_nvlist` reads exactly `nvsize` bytes).
            let mut bytes = mos.read(spare_obj, 0, txg, &self.arc, &self.exec)?;
            if (bytes.len() as u64) < nvsize {
                return Err(Error::Corrupt);
            }
            // The block is the full `dblksz` (C `spa_sync_nvlist` zero-pads
            // to the block size); only the first `nvsize` bytes are the
            // packed nvlist — the C `load_nvlist` unpacks exactly `nvsize`.
            bytes.truncate(nvsize as usize);
            bytes
        };
        let nv = Nvlist::unpack_xdr(&nvlist_bytes).map_err(|_| Error::Corrupt)?;
        let Some(arr) = nv.get_nvlist_array("spares") else {
            return Err(Error::Corrupt);
        };
        let mut out = Vec::with_capacity(arr.len());
        for e in arr {
            if let (Some(path), Some(guid)) = (e.get_string("path"), e.get_u64("guid")) {
                out.push((path.to_string(), guid));
            }
        }
        Ok(Some(out))
    }

    /// Persist the pool's registered hot spares (C `spa_sync_aux_dev`,
    /// spa.c:10225-10266, the `ZPOOL_CONFIG_SPARES`/`DMU_POOL_SPARES`
    /// pair) — a `DMU_OT_PACKED_NVLIST` object in the MOS with a
    /// `spares` nvlist array, named in the pool dir (MOS object 1) by the
    /// `spares` key (C `spa_dir_prop(spa, DMU_POOL_SPARES, ...)` on
    /// import, spa.c:5561).
    ///
    /// Each array entry is the C `vdev_config_generate` shape for
    /// `VDEV_CONFIG_SPARE` (vdev_label.c:458-502): `type` = `"spare"`,
    /// `guid`, `path`, `is_spare` = 1, and a `vdev_stats` array (a fresh
    /// spare is healthy, zero error counters). The `id` key is **omitted**
    /// (C suppresses it for `VDEV_CONFIG_SPARE`).
    ///
    /// Crash-consistent order (the inverse of `rewrite_mos_config`'s): the
    /// body block first, then the bonus (the 8-byte `nvsize` the C
    /// `load_nvlist` reads, spa.c:2708) as the commit point — the packed
    /// C-MOS is stale afterwards (the record + body changed after the last
    /// pack), so the C-visible MOS must be re-packed before it is
    /// referenced by any label.
    ///
    /// `spares` — the (path, guid) pairs to persist; an **empty** list
    /// clears the entry (C `spa_sync_aux_dev` with `sav_count == 0` writes
    /// an empty array and keeps the object — the object is not freed on a
    /// spare-less pool, only its array is emptied).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the packed nvlist exceeds the 16 KiB
    ///   block;
    /// - the MOS write error.
    pub(crate) fn sync_aux_spares(
        &mut self,
        spares: &[(String, u64)],
        txg: Txg,
    ) -> OxideResult<()> {
        use oxidefs_nvpair::Nvlist;

        let mut nv = Nvlist::with_capacity(spares.len().max(1));
        let mut arr = alloc::vec::Vec::with_capacity(spares.len());
        for (path, guid) in spares {
            let mut e = Nvlist::with_capacity(6);
            e.set_string("type", "spare");
            e.set_u64("guid", *guid);
            e.set_string("path", path);
            e.set_u64("is_spare", 1);
            // C `vdev_config_generate` (vdev_label.c:501-502): `is_spare`.
            // The `vdev_stats` array: a fresh spare is healthy
            // (vs_state = VDEV_STATE_HEALTHY = 7 at index 1,
            // vs_aux = VDEV_AUX_NONE = 0 at index 2) with zero error
            // counters (C `spa_load_spares` re-stamps the stats on import
            // from the opened vdev — the fresh shape is the MVP source).
            let mut stats = [0u64; 35];
            stats[1] = 7;
            e.set_u64_array("vdev_stats", &stats);
            arr.push(e);
        }
        nv.set_nvlist_array("spares", arr);
        let packed = nv.pack_xdr();
        if packed.len() > 16 * 1024 {
            return Err(Error::InvalidArgument);
        }
        // C `spa_sync_nvlist` (spa.c:10192-10208): zero-pad the packed nvlist
        // to the full 16 KiB block before `dmu_write` — the dnode's `dblksz`
        // is 16 KiB, so a read-back decompresses to that size; a 544-byte
        // block would fail the checksum (the `lsize` vs `dblksz` mismatch).
        let mut body = vec![0u8; 16 * 1024];
        body[..packed.len()].copy_from_slice(&packed);

        let nvsize = packed.len() as u64;
        // Look up the pool-dir `spares` key (C `spa_sync_aux_dev`'s
        // `sav->sav_object` check): `Some(obj)` when the pool already
        // carries one (a spare removal re-syncs the same object),
        // `None` on the fresh allocation below.
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let existing: Option<u64> = {
            let mut dir = match Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io) {
                Ok(d) => d,
                Err(e) => return Err(e),
            };
            dir.lookup(b"spares", &io).ok()
        };
        // One `Objset` instance per the `create_dataset` / `rewrite_mos_config`
        // pattern (allocate + body + bonus in the same instance — a body
        // block allocated by a *different* instance than the dnode lands on a
        // mismatched offset and reads back as a checksum failure). A fresh
        // spares object is named in the pool dir **after** its data is
        // durable (the C `zap_update` commits with the same transaction; the
        // name-only write is separate here, matching `create_dataset`'s
        // write-then-`name_add` order).
        let sb2 = match existing {
            None => {
                // Fresh (C `sav->sav_object == 0`, spa.c:10232-10241):
                // allocate the dnode with the 8-byte `nvsize` bonus of
                // type `DMU_OT_PACKED_NVLIST_SIZE` (C's
                // `dmu_object_alloc(..., DMU_OT_PACKED_NVLIST, 1 << 14,
                // DMU_OT_PACKED_NVLIST_SIZE, sizeof(uint64_t), tx)` — bonus
                // **length** 8; C fills it after the body), then the body
                // (C `spa_sync_nvlist`'s `dmu_write`), then the bonus
                // (the 8-byte `nvsize` the C `load_nvlist` reads) as the
                // commit point — all in this one instance.
                let obj = self.mos_next_object();
                let sb = {
                    let mut mos = Objset::open(
                        (*self.sb).clone(),
                        &self.arc,
                        MOS_OBJSET_ID,
                        txg,
                        &self.exec,
                    )?;
                    mos.create_object(
                        obj,
                        16384,
                        ot::PACKED_NVLIST,
                        ot::PACKED_NVLIST_SIZE,
                        &[0u8; 8],
                        txg,
                        &self.exec,
                    )?;
                    mos.write(obj, 0, body, txg, &self.arc, &self.exec)?;
                    mos.set_bonus(obj, &nvsize.to_le_bytes(), &self.arc, txg, &self.exec)?;
                    mos.close()
                };
                let mut dir = Zap::open(*sb, MOS_OBJSET_ID, 1, &io)?;
                dir.update(b"spares", obj, &io)?;
                dir.close()
            }
            Some(obj) => {
                // Existing: body first (C `spa_sync_nvlist`), then the
                // bonus (the 8-byte `nvsize`) as the commit point.
                let mut mos = Objset::open(
                    (*self.sb).clone(),
                    &self.arc,
                    MOS_OBJSET_ID,
                    txg,
                    &self.exec,
                )?;
                mos.write(obj, 0, body, txg, &self.arc, &self.exec)?;
                mos.set_bonus(obj, &nvsize.to_le_bytes(), &self.arc, txg, &self.exec)?;
                mos.close()
            }
        };
        self.mos_dirty = true;
        self.sb = sb2;
        Ok(())
    }

    /// Read the pool's registered L2ARC (cache) vdevs (C
    /// `spa_ld_open_aux_vdevs` + `load_nvlist`, spa.c:5583-5598; the MOS
    /// `l2cache` object — C `DMU_POOL_L2CACHE`, a `PACKED_NVLIST` named in
    /// the pool dir by the `l2cache` key). The inverse of
    /// [`Self::sync_aux_l2cache`].
    ///
    /// Each array entry carries the C `vdev_config_generate` shape for
    /// `VDEV_CONFIG_L2CACHE` (vdev_label.c): `type` (the leaf's op type —
    /// `"disk"` or `"file"`), `guid`, `path`, and `ashift`. The returned
    /// `(path, guid, ashift)` triples are the identity + the entry's
    /// `ashift` (the device + kind are resolved by the caller against the
    /// open leaves, exactly as [`Self::read_aux_spares`]'s caller does).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a malformed object (a bad `nvsize` bonus or a
    ///   missing `l2cache` array);
    /// - the MOS read error.
    pub(crate) fn read_aux_l2cache(
        &self,
        txg: Txg,
    ) -> OxideResult<Option<Vec<(String, u64, u8)>>> {
        use oxidefs_nvpair::Nvlist;

        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let l2cache_obj: u64 = {
            let mut dir = match Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io) {
                Ok(d) => d,
                Err(_) => return Ok(None), // no pool dir → no cache
            };
            match dir.lookup(b"l2cache", &io) {
                Ok(o) => o,
                Err(_) => return Ok(None), // no `l2cache` key (C ENOENT)
            }
        };
        let nvlist_bytes = {
            let mut mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )?;
            let bonus = mos.bonus(l2cache_obj, &self.arc, txg, &self.exec)?;
            if bonus.len() != 8 {
                return Err(Error::Corrupt);
            }
            let nvsize = u64::from_le_bytes(bonus.try_into().unwrap());
            let mut bytes = mos.read(l2cache_obj, 0, txg, &self.arc, &self.exec)?;
            if (bytes.len() as u64) < nvsize {
                return Err(Error::Corrupt);
            }
            bytes.truncate(nvsize as usize);
            bytes
        };
        let nv = Nvlist::unpack_xdr(&nvlist_bytes).map_err(|_| Error::Corrupt)?;
        let Some(arr) = nv.get_nvlist_array("l2cache") else {
            return Err(Error::Corrupt);
        };
        let mut out = Vec::with_capacity(arr.len());
        for e in arr {
            if let (Some(path), Some(guid)) = (e.get_string("path"), e.get_u64("guid")) {
                let ashift = e.get_u64("ashift").unwrap_or(0) as u8;
                out.push((path.to_string(), guid, ashift));
            }
        }
        Ok(Some(out))
    }

    /// Persist the pool's registered L2ARC (cache) vdevs (C `spa_sync_aux_dev`
    /// with `config = ZPOOL_CONFIG_L2CACHE`, `entry = DMU_POOL_L2CACHE`,
    /// spa.c:10225-10266 — the **same** mechanism as [`Self::sync_aux_spares`],
    /// only the dir key `l2cache` and the config array key `l2cache` differ
    /// from `spares`): a `DMU_OT_PACKED_NVLIST` object in the MOS with an
    /// `l2cache` nvlist array, named in the pool dir (MOS object 1) by the
    /// `l2cache` key (C `spa_dir_prop(spa, DMU_POOL_L2CACHE, ...)` on import,
    /// spa.c:5583).
    ///
    /// Each array entry is the C `vdev_config_generate` shape for
    /// `VDEV_CONFIG_L2CACHE` (vdev_label.c): `type` = the leaf's op type
    /// (`"disk"` or `"file"` — `vdev_getops` (vdev.c:271) does not register a
    /// `"l2cache"` op, so a literal `"l2cache"` here would be an `EINVAL` at
    /// C import), `guid`, `path`, and `ashift` (C emits it unconditionally
    /// for a cache entry). `id`, the top-only surface
    /// (`metaslab_array` / `asize` / `min_alloc` / `is_log`), and any
    /// `is_l2cache` key are **omitted** (C gates them on
    /// `!(flags & (VDEV_CONFIG_SPARE | VDEV_CONFIG_L2CACHE))`; there is no
    /// `ZPOOL_CONFIG_IS_L2CACHE` constant).
    ///
    /// Crash-consistent order: the body block first, then the bonus (the
    /// 8-byte `nvsize` the C `load_nvlist` reads) as the commit point.
    ///
    /// `l2cache` — the (path, guid, ashift) entries to persist; an **empty**
    /// list writes an empty array (C `spa_sync_aux_dev` with
    /// `sav_count == 0`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the packed nvlist exceeds the 16 KiB
    ///   block;
    /// - the MOS write error.
    pub(crate) fn sync_aux_l2cache(
        &mut self,
        l2cache: &[(String, u64, u8, &str)],
        txg: Txg,
    ) -> OxideResult<()> {
        use oxidefs_nvpair::Nvlist;

        let mut nv = Nvlist::with_capacity(l2cache.len().max(1));
        let mut arr = alloc::vec::Vec::with_capacity(l2cache.len());
        for (path, guid, ashift, ty) in l2cache {
            let mut e = Nvlist::with_capacity(6);
            e.set_string("type", ty);
            e.set_u64("guid", *guid);
            e.set_string("path", path);
            // C `vdev_config_generate` (vdev_label.c): `if (flags &
            // VDEV_CONFIG_L2CACHE) fnvlist_add_uint64(nv,
            // ZPOOL_CONFIG_ASHIFT, vd->vdev_ashift)`.
            e.set_u64("ashift", *ashift as u64);
            arr.push(e);
        }
        nv.set_nvlist_array("l2cache", arr);
        let packed = nv.pack_xdr();
        if packed.len() > 16 * 1024 {
            return Err(Error::InvalidArgument);
        }
        let mut body = vec![0u8; 16 * 1024];
        body[..packed.len()].copy_from_slice(&packed);

        let nvsize = packed.len() as u64;
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let existing: Option<u64> = {
            let mut dir = match Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io) {
                Ok(d) => d,
                Err(e) => return Err(e),
            };
            dir.lookup(b"l2cache", &io).ok()
        };
        let sb2 = match existing {
            None => {
                let obj = self.mos_next_object();
                let sb = {
                    let mut mos = Objset::open(
                        (*self.sb).clone(),
                        &self.arc,
                        MOS_OBJSET_ID,
                        txg,
                        &self.exec,
                    )?;
                    mos.create_object(
                        obj,
                        16384,
                        ot::PACKED_NVLIST,
                        ot::PACKED_NVLIST_SIZE,
                        &[0u8; 8],
                        txg,
                        &self.exec,
                    )?;
                    mos.write(obj, 0, body, txg, &self.arc, &self.exec)?;
                    mos.set_bonus(obj, &nvsize.to_le_bytes(), &self.arc, txg, &self.exec)?;
                    mos.close()
                };
                let mut dir = Zap::open(*sb, MOS_OBJSET_ID, 1, &io)?;
                dir.update(b"l2cache", obj, &io)?;
                dir.close()
            }
            Some(obj) => {
                let mut mos = Objset::open(
                    (*self.sb).clone(),
                    &self.arc,
                    MOS_OBJSET_ID,
                    txg,
                    &self.exec,
                )?;
                mos.write(obj, 0, body, txg, &self.arc, &self.exec)?;
                mos.set_bonus(obj, &nvsize.to_le_bytes(), &self.arc, txg, &self.exec)?;
                mos.close()
            }
        };
        self.mos_dirty = true;
        self.sb = sb2;
        Ok(())
    }

    /// The pool's **real** per-vdev ZAP object ids, read from the MOS's
    /// trusted config (the `DMU_POOL_CONFIG` nvlist's `vdev_tree` zap keys —
    /// the same values a C `zpool import` loads into `vd->vdev_top_zap` /
    /// `vd->vdev_leaf_zap` / `vd->vdev_root_zap`; C `vdev_alloc`'s
    /// VDEV_ALLOC_LOAD, vdev.c:1002-1047).
    ///
    /// C allocates the per-vdev ZAPs wherever its own allocator places them
    /// (the p08ab forensics: the C-created pool's real ZAPs are 64-67, not
    /// the canonical 128+ block) — so an import must carry the config's real
    /// ids into the add re-emit ([`crate::spa::Spa`] `commit_mos_config`),
    /// not a fresh derive: stamping the derived block names freed objects
    /// and the C re-import panics on the first `zap_add` (the P08 `a2b_add`
    /// wedge, `metaslab.c:6345`).
    ///
    /// `None` when the pool has no `has_per_vdev_zaps` sentinel, the config
    /// tree carries no zap keys, or any named object is not a live dnode (a
    /// dangling emit — the reader must never hand out a dead id). Read-only:
    /// no dnode is allocated or freed.
    #[must_use]
    pub fn read_real_vdev_zaps(&self, txg: Txg) -> Option<(u64, alloc::vec::Vec<u64>, u64)> {
        // (top, leaves in pre-order, root) — the caller stamps them onto the
        // import's [`crate::vdev::label::VdevZapLayout`].
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let cfg_obj = {
            let mut dir = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io).ok()?;
            dir.lookup(b"config", &io).ok()?
        };
        let mut mos = Objset::open(
            (*self.sb).clone(),
            &self.arc,
            MOS_OBJSET_ID,
            txg,
            &self.exec,
        )
        .ok()?;
        let buf = {
            let dn = mos.dnode(cfg_obj)?;
            let maxblkid = dn.phys().dn_maxblkid;
            let mut buf = alloc::vec::Vec::new();
            for blkid in 0..=maxblkid {
                buf.extend_from_slice(&mos.read(cfg_obj, blkid, txg, &self.arc, &self.exec).ok()?);
            }
            buf
        };
        // The config is stored XDR-packed (`nvlist_pack(..., NV_ENCODE_XDR)`,
        // C `dsl_pool_sync`) — the native `unpack` rejects it; try native
        // first, then XDR.
        let cfg = Nvlist::unpack(&buf)
            .or_else(|_| Nvlist::unpack_xdr(&buf))
            .ok()?;
        if cfg.get_bool("com.delphix:has_per_vdev_zaps") != Some(true) {
            return None;
        }
        let tree = cfg.get_nvlist("vdev_tree")?;
        let mut top = None;
        let mut leaves = alloc::vec::Vec::new();
        // Pre-order walk (the config tree is the same pre-order as the
        // vdev table, `node_config`'s recursion): the first top's
        // `vdev_zap_top` (C stamps it on the allocating top only) plus every
        // leaf's `vdev_zap_leaf`, in order.
        fn walk(vd: &Nvlist, top: &mut Option<u64>, leaves: &mut alloc::vec::Vec<u64>) {
            if top.is_none() {
                *top = vd.get_u64("com.delphix:vdev_zap_top");
            }
            if let Some(z) = vd.get_u64("com.delphix:vdev_zap_leaf") {
                leaves.push(z);
            }
            if let Some(kids) = vd.get_nvlist_array("children") {
                for k in kids {
                    walk(k, top, leaves);
                }
            }
        }
        walk(tree, &mut top, &mut leaves);
        let Some(top) = top else {
            return None;
        };
        let root = tree.get_u64("com.klarasystems:vdev_zap_root")?;
        if leaves.is_empty() {
            return None;
        }
        // Every named object must be a live dnode — a freed id is the
        // dangling emit this fix exists to catch (C panics on the first
        // `zap_add` at it); refusing hands the caller the derive fallback.
        let live = |id: u64| mos.dnode(id).is_some();
        if !live(top) || !live(root) || !leaves.iter().copied().all(live) {
            return None;
        }
        let _ = mos.close();
        Some((top, leaves, root))
    }

    /// Per-top **allocation-bias** entries, read from each top's top ZAP (C
    /// `vdev_load`, vdev.c:3888: `zap_lookup(spa_meta_objset, vd->vdev_top_zap,
    /// VDEV_TOP_ZAP_ALLOCATION_BIAS, ...)`). This is the import's source of
    /// `vdev_alloc_bias` — C reads it from the top ZAP, **never** from the
    /// config (the label / MOS config are both `getstats=false` and carry no
    /// `alloc_bias`, vdev_label.c:532 + zfs.h:880 `/* not stored on disk */`).
    ///
    /// C reads **each** top's ZAP independently and applies whatever bias
    /// entry it finds (the data top's ZAP has none → `ENOENT` → stays
    /// `VDEV_BIAS_NONE`; the special top's ZAP carries `"special"`). The
    /// engine mirrors that: walk the MOS config's top nodes, and for each
    /// that carries `com.delphix:vdev_zap_top` + a readable bias entry,
    /// return `(top guid, bias)` so the caller applies it to the matching
    /// vdev (matched by guid — the config node and the vdev table share the
    /// same guids, both from `node_config`).
    ///
    /// Returns an empty vec when the pool has no top with a bias entry
    /// (a single-top pool), or the config is unreadable. Read-only: no dnode
    /// is allocated or freed.
    #[must_use]
    pub fn read_top_biases(
        &self,
        txg: Txg,
    ) -> Option<alloc::vec::Vec<(u64, alloc::string::String)>> {
        use alloc::vec::Vec;
        // Collect the (zap id, guid) of every top node in the config tree,
        // then read each one's bias entry (the data top has none → skipped).
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let cfg_obj = {
            let mut dir = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, 1, &io).ok()?;
            dir.lookup(b"config", &io).ok()?
        };
        let buf = {
            let mut mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )
            .ok()?;
            let dn = mos.dnode(cfg_obj)?;
            let maxblkid = dn.phys().dn_maxblkid;
            let mut buf = Vec::new();
            for blkid in 0..=maxblkid {
                buf.extend_from_slice(&mos.read(cfg_obj, blkid, txg, &self.arc, &self.exec).ok()?);
            }
            buf
        };
        let cfg = Nvlist::unpack(&buf)
            .or_else(|_| Nvlist::unpack_xdr(&buf))
            .ok()?;
        if cfg.get_bool("com.delphix:has_per_vdev_zaps") != Some(true) {
            return Some(Vec::new());
        }
        let tree = cfg.get_nvlist("vdev_tree")?;
        // (top guid, top ZAP id) for every node carrying both.
        let mut tops = Vec::new();
        fn walk(vd: &Nvlist, acc: &mut Vec<(u64, u64)>) {
            if let (Some(g), Some(z)) = (vd.get_u64("guid"), vd.get_u64("com.delphix:vdev_zap_top")) {
                acc.push((g, z));
            }
            if let Some(kids) = vd.get_nvlist_array("children") {
                for k in kids {
                    walk(k, acc);
                }
            }
        }
        walk(tree, &mut tops);
        // Read each top's bias entry (C `vdev_load`, per-top, vdev.c:3888).
        let mut out = Vec::new();
        for (guid, zap_id) in tops {
            let bias = (|| {
                let mut mos = Objset::open(
                    (*self.sb).clone(),
                    &self.arc,
                    MOS_OBJSET_ID,
                    txg,
                    &self.exec,
                )
                .ok()?;
                let mut z = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, zap_id, &io).ok()?;
                z.lookup_bytes(b"org.zfsonlinux:allocation_bias", &io).ok()
            })();
            if let Some(bias) = bias {
                // C stores the bias NUL-terminated (`zap_add(..., 1,
                // strlen + 1, "special")`, vdev.c:3587); strip a trailing
                // NUL if present.
                let b = if bias.last() == Some(&0) {
                    &bias[..bias.len() - 1]
                } else {
                    &bias[..]
                };
                out.push((guid, alloc::string::String::from_utf8_lossy(b).into_owned()));
            }
        }
        Some(out)
    }

    /// Recover the last-assembled C-visible MOS block offsets (K4):
    /// [`Self::open`] resets the offset tracking, so without this the first
    /// re-assembly at [`Self::sync`] would allocate **fresh** blocks and
    /// orphan the previous ones — defeating the in-place intent of
    /// [`Self::assemble_mos_root`] (a stale label's `ub_rootbp` stays valid
    /// across a crash, and the allocator cursor does not advance). `root` is
    /// the caller's durable record of the last assembly (C `spa_load`'s
    /// `ub_rootbp`); a HOLE root (a pool without a C-MOS) or an OLD-layout
    /// pool is a no-op.
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a read failure.
    pub(crate) fn restore_mos_offsets(&mut self, root: BlkPtr, txg: Txg) -> OxideResult<()> {
        if self.layout != DslLayout::New || root.is_hole() {
            return Ok(());
        }
        // Restore the root reservation on any real allocation (`asize`
        // above the 512-byte minimum alloc). Both C and oxide store the
        // `objset_phys_t` LZ4-compressed (a few hundred bytes `asize` against
        // the 4 KiB logical size), so the reservation is smaller than the
        // logical block by design. Whether the reservation is big enough for
        // *this* pass's stored bytes is decided authoritatively in
        // [`Self::assemble_mos_root`] (`m.asize >= stored` — it allocates a
        // fresh block instead of overflowing the reservation), and a C-owned
        // reservation is never freed (leaked into C's space map rather than
        // double-allocated), so restoring it unconditionally is safe.
        const MIN_ALLOC: u64 = 1 << 9;
        if root.blk_dva[0].asize >= MIN_ALLOC {
            self.mos_root_off = Some(MosBlock {
                offs: replica_offsets(&root),
                // `MosBlock.asize` is the block's **stored psize** (C
                // `BP_GET_PSIZE`): the `assemble_mos_root` in-place guard
                // (`m.asize >= stored`) and the `free_block_replicas` path
                // (which scales psize → asize internally via
                // `psize_to_asize`) both assume psize units. The DVA `asize`
                // is the RAID-Z reservation (`psize_to_asize(psize)`); storing
                // it here instead of the psize let a block whose stored size
                // grew past the prior psize (but still within the reservation
                // for nparity≥2) be rewritten in place on an nparity=1 pool
                // whose reservation is only 2× the psize — overflowing into the
                // neighbor and surfacing as `BadChecksum` on re-open.
                asize: root.psize,
                ours: false,
            });
        }
        // The `objset_phys_t` and the interior block go through the ARC
        // (decompress + checksum-verify — the A→B C pools carry LZ4-compressed
        // roots, whose raw bytes are not a parseable `objset_phys_t`; the
        // same bookmark keying as [`c_root_superblock`] / the B→A writer).
        let root_bytes = self
            .arc
            .read(
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
                &root,
                txg,
                &self.exec,
            )
            .map_err(zio_err)?;
        if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
            return Err(Error::Corrupt);
        }
        let mdn = ObjsetPhys::meta_dnode_at(&root_bytes);
        if (mdn.dn_nlevels as usize) <= 1 {
            // One level: the level-0 blocks are the meta-dnode tail. Restore
            // every real reservation (a compressed dnode-array block's `asize`
            // is well below the 16 KiB logical size — see the root guard
            // above for the safety argument).
            const MIN_ALLOC: u64 = 1 << 9;
            for i in 0..mdn.dn_nblkptr as usize {
                let bp = mdn.blkptr(i);
                if bp.is_hole() {
                    continue;
                }
                if bp.blk_dva[0].asize >= MIN_ALLOC {
                    self.mos_array_offs.push(MosBlock {
                        offs: replica_offsets(&bp),
                        // stored psize, not the DVA reservation — see the
                        // `mos_root_off` note above (guard + free expect psize).
                        asize: bp.psize,
                        ours: false,
                    });
                }
            }
        } else {
            // Two levels: `dn_nblkptr > 1` means several interior blocks
            // (C `dn_blkptr[3]`) — their level-0 blkptrs concatenate in
            // blkptr order, so walk them all. Only the **first** non-hole
            // interior can be reused by [`Self::assemble_mos_root`] (it writes
            // a single 128 KiB interior block); the rest are already accounted
            // as allocated in the C space map, so leaving them in place is safe
            // (no double-allocation, a little space left behind). The bookmark
            // matches [`c_root_superblock`] / the B→A writer keying `(MOS,0,1,i)`.
            //
            const MIN_ALLOC: u64 = 1 << 9;
            for i in 0..mdn.dn_nblkptr as usize {
                let ind = mdn.blkptr(i);
                if ind.is_hole() {
                    continue;
                }
                if self.mos_ind_off.is_none() && ind.blk_dva[0].asize >= MIN_ALLOC {
                    self.mos_ind_off = Some(MosBlock {
                        offs: replica_offsets(&ind),
                        // stored psize, not the DVA reservation — see the
                        // `mos_root_off` note above (guard + free expect psize).
                        asize: ind.psize,
                        ours: false,
                    });
                }
                let bytes = self
                    .arc
                    .read(
                        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, i as u64),
                        &ind,
                        txg,
                        &self.exec,
                    )
                    .map_err(zio_err)?;
                for chunk in bytes.chunks_exact(mem::size_of::<BlkPtrRaw>()) {
                    let bp = BlkPtr::from_raw(blkptr_raw_from_bytes(chunk));
                    if bp.is_hole() {
                        // C frees a level-0 block without shifting the rest, so
                        // the interior carries interior holes — skip them and
                        // keep walking (a `break` here dropped every later
                        // block, desyncing `mos_array_offs`).
                        continue;
                    }
                    // Restore every real reservation (see the root guard above
                    // — the size check against this pass's stored bytes lives in
                    // [`Self::assemble_mos_root`]).
                    if bp.blk_dva[0].asize >= MIN_ALLOC {
                        self.mos_array_offs.push(MosBlock {
                            offs: replica_offsets(&bp),
                            // stored psize, not the DVA reservation — see the
                            // `mos_root_off` note above (guard + free expect psize).
                            asize: bp.psize,
                            ours: false,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Adopt the superblock a caller advanced over this pool's MOS (C
    /// `dmu_objset_close`'s hand-off, the way [`Self::create_volume`] /
    /// [`Self::write_dataset`] take `mos.close()` back). The Layer 9 volume
    /// read/write path runs the same open→use→close dance over the pool's MOS
    /// from the sibling `zvol` module; it hands the refreshed superblock
    /// (the advanced allocator cursor) back through this so the pool's space
    /// accounting stays in step with the durable state.
    pub(crate) fn adopt_superblock(&mut self, sb: DmuSuperblock) {
        self.sb = Box::new(sb);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// P3.1 (99.08) — the refuse-never-corrupt gate
// ─────────────────────────────────────────────────────────────────────────────

/// P3.1 (99.08): evaluate the refuse-never-corrupt gate over a freshly-opened
/// pool's durable state (99.08 §2 P3.1; the meta-rule's "never corrupt"
/// invariant, §0):
///
/// - **features** (NEW layout only — the OLD MVP layout has no feature ZAPs
///   and is OX's own create shape): every entry of the pool dir's
///   `features_for_read` / `features_for_write` ZAPs must be a feature of
///   the 47-feature table ([`POOL_FEATURES`]), and a known feature may be
///   **active** (refcount > 0) only while it is in OX's modeled set — the
///   fresh-pool active refcounts (the twelve) plus the `empty_bpobj`
///   protocol (C `bpobj_alloc_empty`'s refcount increments, 0 at create);
/// - **dataset props** (every layout): `dedup` at its modeled `off` value,
///   `encryption` at any cipher the layer implements (G-2: no longer
///   gated — the ARC key registry + free path are modeled), and
///   `compression` at any codec the layer
///   implements — `off`, `lz4`, `zle`, `lzjb`, `zstd`, and the `gzip-N`
///   levels (G-1: the gate queries
///   [`crate::compress::ZioCompress::from_name`] + `is_implemented`
///   directly, so it tracks the codec layer and the two cannot drift;
///   `on` / `inherit` / `empty` and the level-suffixed `gzip` / `zstd-N`
///   spellings remain unmodeled). C stores these only in the dataset's
///   props ZAP (the dnode bonus carries the ZAP id — `dd_props_zapobj` /
///   `ds_props_obj`), so the loaded `DslProps` records are the
///   authoritative state.
///
/// A violation is not corrupting *open* — the gate only blocks the mutating
/// verbs ([`DslPool::check_mutate_gate`]) — but any of them would rewrite
/// the pool's free path over state OX cannot model, so the refusal is the
/// only safe answer (meta-rule 3: refuse, never corrupt).
pub(super) fn evaluate_mutate_gate(pool: &DslPool, txg: Txg) -> MutateGate {
    if let Some(reason) = feature_gate_reason(pool, txg) {
        return MutateGate::Refused(reason);
    }
    if let Some(reason) = props_gate_reason(&pool.datasets) {
        return MutateGate::Refused(reason);
    }
    MutateGate::Modeled
}

/// The gate's feature half: the first feature ZAP violation, or `None`.
/// `None` for an OLD-layout pool (no feature ZAPs) and for a pool dir that
/// does not carry the feature keys (a synthetic minimal MOS — C would flag
/// such a pool `ZPOOL_STATUS_FEAT_DISABLED` on import, so refusing to
/// mutate it is strictly safer).
fn feature_gate_reason(pool: &DslPool, txg: Txg) -> Option<String> {
    if !pool.layout_is_new() {
        return None;
    }
    let io = ZapIo::new(txg, pool.arc(), pool.exec());
    let mut dir = match Zap::open(pool.sb().clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io) {
        Ok(dir) => dir,
        Err(_) => return None,
    };
    let for_read = match dir.lookup(b"features_for_read", &io) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let for_write = match dir.lookup(b"features_for_write", &io) {
        Ok(v) => v,
        Err(_) => return None,
    };
    dir.close();
    for zap_obj in [for_read, for_write] {
        if zap_obj == 0 {
            continue;
        }
        let mut zap = match Zap::open(pool.sb().clone(), MOS_OBJSET_ID, zap_obj, &io) {
            Ok(zap) => zap,
            Err(_) => return None,
        };
        let Some(mut cursor) = zap.cursor_init(&io).ok() else {
            return None;
        };
        while let Some(attr) = cursor.next() {
            let guid = String::from_utf8_lossy(&attr.name).into_owned();
            let refcount = attr.value;
            let Some(f) = POOL_FEATURES.iter().find(|f| f.guid == guid) else {
                return Some(format!(
                    "feature {guid} is outside OX's 47-feature table (refcount {refcount})"
                ));
            };
            if refcount > 0 && f.refcount == 0 && guid != "com.delphix:empty_bpobj" {
                return Some(format!(
                    "feature {guid} is active (refcount {refcount}) outside OX's modeled set"
                ));
            }
        }
        zap.close();
    }
    None
}

/// The gate's dataset-props half: the first `dedup` / `compression`
/// violation, or `None` (`encryption` is no longer gated — G-2). The
/// values are the stored records as
/// loaded by `c_props_zap_entry` (C's props-ZAP shapes: a string property
/// its NUL-stripped C string, an integer property its u64).
fn props_gate_reason(datasets: &BTreeMap<u64, Box<DslDataset>>) -> Option<String> {
    for (dsobj, ds) in datasets {
        if let Some(rec) = ds.props.record("dedup") {
            if !gate_is_off(&rec.value) {
                return Some(format!(
                    "dataset {dsobj} ({}) has dedup={:?} (not off) — OX's free path cannot model it",
                    ds.name, rec.value
                ));
            }
        }
        // G-2: `encryption` is no longer a gate violation — the codec layer
        // implements every cipher (`ZioCrypt::is_implemented`), and the
        // data path (the ARC key registry, `zpl_mount_c`, the snapshot/
        // clone/destroy free path) is fully modeled. A dataset whose
        // `encryption` is not `off` carries either an OX `keydata` bundle
        // (the `create_dataset_crypt` path) or a C **CKO** ZAP (the A→B
        // import path); both are keyed against the ARC registry before any
        // data-plane read, and the free path releases space by blkptr —
        // the same as the unencrypted path — so lifting the check is safe
        // (verified end-to-end by `encrypted_dataset_roundtrip_and_key_
        // gating` and the G-2 gate tests).
        if let Some(rec) = ds.props.record("compression") {
            // G-1: the modeled set is exactly the codec layer's implemented
            // set — `ZioCompress::is_implemented()` (Off, Lz4, Zle, Lzjb,
            // Zstd, and every Gzip level) — so the gate and the codecs can
            // never drift. `on` / `inherit` / `empty` and every
            // `zstd-<level>` row are unmodeled and refuse as before.
            let modeled = match &rec.value {
                DslPropValue::Str(s) => match s.as_str() {
                    "off" => true,
                    _ => crate::compress::ZioCompress::from_name(s).is_some_and(|c| c.is_implemented()),
                },
                DslPropValue::Int(0) => true,
                _ => false,
            };
            if !modeled {
                return Some(format!(
                    "dataset {dsobj} ({}) has compression={:?} — only the implemented codecs (off, lz4, zle, lzjb, zstd, gzip-1..9) are modeled",
                    ds.name, rec.value
                ));
            }
        }
    }
    None
}

/// A gate property value at its modeled `off` (C's default: the string
/// `off`, or the integer `0` — `zfs set dedup=off`'s `ZPROP_STR_VAL("off")`
/// vs. an index-type encoding).
fn gate_is_off(value: &DslPropValue) -> bool {
    matches!(value, DslPropValue::Str(s) if s == "off") || *value == DslPropValue::Int(0)
}
