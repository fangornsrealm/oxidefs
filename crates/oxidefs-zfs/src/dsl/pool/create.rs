// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool creation and MOS / data-objset assembly (C `dsl_pool_create` et al.).

use super::*;
use alloc::boxed::Box;

impl DslPool {
    /// Create a fresh pool (C `dsl_pool_create` + `dsl_dataset_create` for
    /// the root dataset): a MOS (objset 1, 4096-byte blocks), the name ZAP
    /// (MOS object 1, the reserved skeleton) seeded with `free_bpobj` and
    /// the root name, and the root dataset (MOS object 32 — the first
    /// chunk-model allocation, §1.8-A, block 0 = the combined header +
    /// extras).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed pool name;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the MOS.
    pub fn create(
        name: &str,
        vdev_size: u64,
        arc: ArcCache,
        exec: DslExecutor,
        entropy: Arc<dyn EntropySource>,
        txg: Txg,
    ) -> OxideResult<Self> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let mut mos = Objset::create(vdev_size, MOS_BLOCKSIZE)?;

        // The name ZAP (C `dp_names`): the objset's reserved skeleton object 1
        // (a fresh objset's first *allocated* id is 32 — parity plan §1.8-A —
        // but the OLD layout's readers hardcode object 1, so it reserves the
        // skeleton slot the way the NEW layout's pool dir does).
        let zap_obj = 1;
        let header = MzapHeader::micro(draw_zap_salt(&entropy), 0).to_bytes();
        let mut zap_block0 = vec![0u8; MOS_BLOCKSIZE as usize];
        zap_block0[..header.len()].copy_from_slice(&header);
        mos.write(zap_obj, 0, zap_block0, txg, &arc, &exec)?;

        // The root dataset (C `dsl_dataset_create_sync_dd`): the next object.
        let root_dsobj = mos.next_object();
        let mut root = DslDataset::new(root_dsobj, name.to_string(), 0, txg, draw_guid(&entropy));
        root.props
            .set("mountpoint", DslPropValue::Str("/".to_string()))?;
        mos.write(root_dsobj, 0, root.header_bytes(), txg, &arc, &exec)?;

        let mut sb = mos.close();

        // Register the names (C `dsl_dataset_create_sync`'s name-map write).
        let io = ZapIo::new(txg, &arc, &exec);
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, zap_obj, &io)?;
        zap.update(b"free_bpobj", 1, &io)?;
        zap.add(name.as_bytes(), root_dsobj, &io)?;
        sb = zap.close();

        Ok(Self {
            sb: sb,
            name: name.to_string(),
            root_dsobj,
            origin_datasets: BTreeSet::new(),
            datasets: BTreeMap::from([(root_dsobj, root)]),
            layout: DslLayout::Old,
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
            top_space_maps: Vec::new(),
            log_sm_objs: Vec::new(),
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
            mutate_gate: MutateGate::default(),
            persisted: BTreeMap::new(),
        })
    }

    /// Create a **C-importable** pool (C `dsl_pool_create` + `dsl_dataset_create`
    /// for the root dataset and the `$ORIGIN` origin snap / head — K2a Step 2):
    /// lays down the full C-compatible MOS object graph so a C `zpool import`
    /// reaches `CLASS=IMPORTED`. Every object carries the exact C object type
    /// and bonus the real 2.4.4 oracle (`zdb -dddd`) has — the K2 FUSE `create`
    /// above uses the default (type 19) dnodes, which a C import rejects.
    ///
    /// The object graph (object ids are allocated in order — the base graph
    /// is 1..=29, then the per-vdev ZAPs (D1/D2), the `ms_unflushed` object,
    /// and the two D5 clone-bookkeeping ZAPs):
    /// the **pool dir** (obj 1) holds `root_dataset` → the root *dir*,
    /// `config`, `features_for_read` / `_write` / `_descriptions`,
    /// `free_bpobj`, and the deferred-free `sync_bplist` bpobj (obj 27,
    /// required by the C import — `spa_ld_get_props` reads it, spa.c:5342);
    /// the **root dir** (obj 2) holds the child map naming `$MOS` / `$ORIGIN`
    /// / `$FREE`; the **`$ORIGIN` dir** (obj 12) holds the
    /// `$ORIGIN` head (obj 18) and, through it, the `$ORIGIN` origin snap
    /// (obj 19). The three datasets (root obj 15, head obj 18, snap obj 19)
    /// are all clones of the origin snap (`prev_snap = obj 19`), so the C
    /// `dsl_dataset.c:774` invariant holds for all of them. The root ds is
    /// additionally **zapified** (D5): dnode type `DMU_OTN_ZAP_METADATA`
    /// (196) with a per-dataset feature micro-ZAP seeded with the two
    /// `PER_DATASET` features (`userobj_accounting` / `project_quota`, value
    /// `0` — C `dsl_dataset_activate_feature`, dsl_dataset.c:1124-1152), and
    /// the clone bookkeeping the C oracle carries (C
    /// `dsl_dataset_create_sync_dd`, dsl_dataset.c:1253-1280): the origin
    /// snap's `NEXT_CLONES` ZAP (type 37) and the origin dir's `DSL_CLONES`
    /// ZAP (type 52), each seeded with exactly the root dsobj
    /// (`zap_add_int`), plus `dd_origin_obj` on the root dir. Each
    /// dataset's
    /// deadlist ZAP (obj 17 / 21 / 22); the root's and `$ORIGIN` head's
    /// carry the C `dsl_deadlist_add_key` seed entry (`mintxg 0 -> empty
    /// bpobj`, obj 28 / 29 — strictly below any blkptr birth, the entry
    /// *before* the birth that C's `dsl_deadlist_insert` requires), and the
    /// origin snap's stays an empty ZAP (C allocates no bpobj for it).
    /// `config` is the
    /// XDR-packed pool config nvlist (C `nvlist_pack(..., NV_ENCODE_XDR)`),
    /// the payload of the config object's block 0.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed pool name;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the MOS;
    /// - the mapped ZIO error on a write failure.
    ///
    /// The 15.18 seam (the 5th cut — the 2026-12-14 create-worker
    /// overflow, `sort_unstable_by` in `find_valid_locked` on the deep
    /// kworker): host build runs the body inline (no box, no thread — R7:
    /// the 3,241 tests assume inline execution). Kernel build dispatches it
    /// onto the second kworker (the worker's 16 KiB stack pays for the
    /// `create_with_config → Zap → Objset → Dnode → Arc` chain, not the
    /// 4th-seam worker's `create_mos` frame).
    #[inline(never)]
    pub fn create_with_config(
        name: &str,
        config: &[u8],
        vdev_size: u64,
        ashift: u64,
        raidz: Option<crate::vdev::raidz::RaidzScale>,
        vdev_zaps: &VdevZapLayout,
        now: u64,
        arc: ArcCache,
        exec: DslExecutor,
        entropy: Arc<dyn EntropySource>,
        txg: Txg,
    ) -> OxideResult<Self> {
        #[cfg(not(feature = "no_std"))]
        {
            return Self::create_with_config_inner(
                name, config, vdev_size, ashift, raidz, vdev_zaps, now, arc, exec, entropy, txg,
            );
        }
        #[cfg(feature = "no_std")]
        {
            return Self::create_with_config_dispatch(
                name, config, vdev_size, ashift, raidz, vdev_zaps, now, arc, exec, entropy, txg,
            );
        }
    }

    /// The kernel (`no_std`) create-with-config dispatch (the 15.18 5th
    /// seam): run [`Self::create_with_config_inner`] on the second kworker.
    /// See [`Self::create_with_config`] for the design.
    #[inline(never)]
    #[cfg(feature = "no_std")]
    fn create_with_config_dispatch(
        name: &str,
        config: &[u8],
        vdev_size: u64,
        ashift: u64,
        raidz: Option<crate::vdev::raidz::RaidzScale>,
        vdev_zaps: &VdevZapLayout,
        now: u64,
        arc: ArcCache,
        exec: DslExecutor,
        entropy: Arc<dyn EntropySource>,
        txg: Txg,
    ) -> OxideResult<Self> {
        use oxidefs_kernel::deep as oxdeep;

        let args = Box::new(DeepCreateWithConfigArgs {
            name: name.to_string(),
            config: config.to_vec(),
            vdev_size,
            ashift,
            raidz,
            vdev_zaps: vdev_zaps.clone(),
            now,
            arc,
            exec,
            entropy,
            txg,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        extern "C" fn create_with_config_deep_fn(arg: *mut core::ffi::c_void) -> isize {
            let args = unsafe { Box::from_raw(arg as *mut DeepCreateWithConfigArgs) };
            let result = match DslPool::create_with_config_inner(
                &args.name,
                &args.config,
                args.vdev_size,
                args.ashift,
                args.raidz,
                &args.vdev_zaps,
                args.now,
                args.arc,
                args.exec,
                args.entropy,
                args.txg,
            ) {
                Ok(pool) => Box::into_raw(Box::new(pool)) as isize,
                Err(e) => (Box::into_raw(Box::new(e)) as isize) | 1,
            };
            result
        }

        let ptr = oxdeep::run_deep_raw(create_with_config_deep_fn, args_raw);
        if ptr & 1 != 0 {
            Err(unsafe { *Box::from_raw((ptr & !1) as *mut Error) })
        } else if ptr == 0 {
            Err(Error::Io)
        } else {
            Ok(unsafe { *Box::from_raw(ptr as *mut DslPool) })
        }
    }

    /// The create-with-config body (C `dsl_pool_create` + `dsl_dataset_create`
    /// for the root dataset). The 15.18 seam (5th cut) dispatches this onto
    /// the second kworker (see [`Self::create_with_config`] for the 04:47
    /// live-bluescreen motivation).
    #[inline(never)]
    fn create_with_config_inner(
        name: &str,
        config: &[u8],
        vdev_size: u64,
        ashift: u64,
        raidz: Option<crate::vdev::raidz::RaidzScale>,
        vdev_zaps: &VdevZapLayout,
        now: u64,
        arc: ArcCache,
        exec: DslExecutor,
        entropy: Arc<dyn EntropySource>,
        txg: Txg,
    ) -> OxideResult<Self> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let mut mos = Objset::create(vdev_size, MOS_BLOCKSIZE)?;

        // RAID-Z psize→asize reservation (C `vdev_psize_to_asize` at the
        // metaslab layer): installed before any DMU allocation below (the MOS
        // object graph) reserves space, so the space maps account for parity
        // overhead from the first allocation. `None` = identity (the
        // non-RAID-Z default).
        if let Some(scale) = raidz {
            mos.set_raidz_scale(Some(scale));
        }

        // K9 Work Item E (B→A seeding): install the C-compatible space
        // allocator as the pool's source of truth for space. The geometry is
        // the C one, in the C **asize** space (C allocates from asize 0 up —
        // `data_start = 0`, `asize = vdev_size` = C `asize`), metaslabs of
        // `2^metaslab_shift_for(vdev_size)` (the C `vdev_metaslab_init` shift)
        // and unit `2^ashift` (`sm_shift = vdev_ashift`). From here on every
        // MOS / ZIL / dataset allocation routes through the group's space maps
        // (C policy + `2^ashift` rounding), and the legacy [`DmuSpace`] bump
        // allocator (and the superblock blob at [`SUPERBLOCK_OFFSET`]) are
        // inert — a C-model pool must not write that blob, or it would clobber
        // C-managed space at offset 0 (`DmuSuperblock::persist` no-ops it).
        // The group's `vd` is this top's vdev id — **0** for a single-top pool
        // (C `metaslab_group_alloc`'s per-copy demotion + uniqueness compare
        // the group's own vdev id against the earlier copies' `zd_vdev`:
        // `metaslab.c:5020-5030` / `metaslab_is_unique` at `:4704`). It must
        // match the id the group is later registered under (`set_c_space` wraps
        // a single top as vdev 0), or `alloc_dva_locked`'s `Some(vd) == my_vd`
        // checks never fire and every ditto copy stays PRIMARY — the sticky
        // primary absorbs all replicas into one metaslab instead of spreading
        // PRIMARY / SECONDARY / CLAIM across distinct ones (C parity).
        // The dRAID metaslab row width (C `vdev_draid_metaslab_init`,
        // `vdev_draid_get_astart`): `groupwidth << ashift`, where `groupwidth
        // = ndata + nparity` is `RaidzScale::ncols` for a dRAID top (`Some`
        // in `RaidzScale::draid` selects the DRAID form). A non-dRAID top
        // (`raidz` `None`) or a dRAID-1 whose row divides the metaslab size is
        // a no-op; only a parity-≥2 dRAID whose row does not divide it shifts
        // the boundaries (F-7 — the draid2 import panic). C applies this to
        // *every* dRAID top regardless of parity, so we pass it whenever the
        // top is a dRAID.
        let draid_row = raidz
            .as_ref()
            .and_then(|s| s.draid.map(|_| s.ncols << s.ashift))
            .unwrap_or(0);
        let group = MetaslabGroup::from_geometry_row(
            Some(0), // vd: the top's vdev id (single-top pools are root child 0)
            ashift,
            metaslab_shift_for(vdev_size),
            0,         // data_start: the C asize space (C allocates from 0 up)
            vdev_size, // asize
            draid_row,
        )?;
        // The allocator hands out space from **asize 0 up**, exactly as C does
        // (C allocates from asize 0 — its first block lands at offset 0). The
        // replica arrays store offsets +1 (0 in a slot = "no replica"), so a
        // live replica at asize 0 is distinguishable from the sentinel and
        // needs no reservation: the earlier front-unit workaround consumed
        // unit 0 and pushed OX's first real allocation to unit 1, where C
        // places it at unit 0 — the source of the 1-unit offset. Asize 0 is
        // now allocable; the first MOS block takes it.
        // The per-metaslab bookkeeping arrays (K9 item 4) are sized to the
        // group's metaslab count — the `metaslab_array` entry count C
        // checks on import.
        let ms_count = group.metaslab_count() as usize;
        mos.set_c_space(Arc::new(group));

        // MOS metadata blocks are triplicated (C `os_copies =
        // spa_max_replication(spa)` = 3 for this fork's enabled ditto-blocks
        // feature): every non-embedded block the DMU writes now reserves three
        // distinct allocations and carries three DVAs — the O1 L1
        // `selection.rootbp.nv_dva == 3` shape. Installed before the object
        // ids below are handed out so the first DMU allocation already reserves
        // the replicas. Dataset-data blocks (a separate objset's
        // `os_copies == 1`) are not triplicated and never read this field.
        mos.set_mos_copies(3);

        // Allocate the MOS object ids in the C **canonical order** (parity plan
        // §1.8-C, decode-verified from `img2_0.img` via `lc_mos.py` /
        // `lc_obj54.py`).
        //
        // The pool dir is C's reserved `DMU_POOL_DIRECTORY_OBJECT = 1` — a
        // skeleton object, not handed out by the allocator (parity plan
        // §1.8-F.1: reserve obj 0 the meta-dnode and obj 1 the pool dir).
        // Every other MOS object comes from the chunk-model allocator, whose
        // first hand-out is **32** (the 1→32 boundary, §1.8-A).
        //
        // The **create phase** fills the first chunk (32–63, the create
        // thread's per-CPU slot): for every dir the C `dsl_dir_create_sync`
        // order is `dir → props → childmap`; the `$ORIGIN` head / snap cluster
        // (45–50) precedes the feature ZAPs (51–53); the root dataset is
        // **zapified** (54, type 196, no data block, no entries) and its
        // cluster is 54–59; then `history` (60), `config` (61), `sync_bpobj`
        // (62), and `feature_enabled_txg` (63) — the last four after the ZPL
        // objset in C's trace.
        //
        // The **sync phase** objects (the per-vdev ZAPs, the metaslab array,
        // the log-spacemap ZAP, and `ms_unflushed`) land in the second chunk
        // (128+): the 63→128 jump is the per-CPU slot-migration boundary
        // (§1.8-B) — the create thread's slot stopped at 63 and the sync
        // thread's fresh slot fetches a new chunk. The ids 64–127 are never
        // allocated (the slot-migration gap).
        let pool_dir = 1; // reserved (C `DMU_POOL_DIRECTORY_OBJECT`)
                          // The four dirs, each `dir → props → childmap` (C `dsl_dir_create_sync`).
        let root_dir = mos.next_object(); // 32
        let root_props = mos.next_object(); // 33
        let root_childmap = mos.next_object(); // 34
        let mos_dir = mos.next_object(); // 35
        let mos_props = mos.next_object(); // 36
        let mos_childmap = mos.next_object(); // 37
        let free_dir = mos.next_object(); // 38
        let free_props = mos.next_object(); // 39
        let free_childmap = mos.next_object(); // 40
        let free_bpobj = mos.next_object(); // 41
        let origin_dir = mos.next_object(); // 42
        let origin_props = mos.next_object(); // 43
        let origin_childmap = mos.next_object(); // 44
                                                 // The `$ORIGIN` head / snap cluster (decode-verified: 45 = head, 48 =
                                                 // snap). The head's deadlist is 49 (post-snapshot) and its seed bpobj
                                                 // is 50 (allocated, unreferenced — C `dsl_deadlist_add_key`);
                                                 // 47 is the head's pre-snapshot deadlist which becomes the snap's.
        let origin_head = mos.next_object(); // 45 ($ORIGIN head)
        let head_snapmap = mos.next_object(); // 46 (head's snap map)
        let head_pre_deadlist = mos.next_object(); // 47 (→ snap's deadlist)
        let origin_snap = mos.next_object(); // 48 ($ORIGIN origin snap)
        let head_deadlist = mos.next_object(); // 49 (head's deadlist)
        let head_dl_bpobj = mos.next_object(); // 50 (head's seed bpobj)
                                               // The pool feature ZAPs (51–53) precede the root dataset (54).
        let feat_read = mos.next_object(); // 51
        let feat_write = mos.next_object(); // 52
        let feat_desc = mos.next_object(); // 53
                                           // The root dataset (54) is **zapified** (type 196, no data block, no
                                           // entries) with its cluster 54–59: snap map (55), deadlist (56),
                                           // seed bpobj (57), and the D5 clone-bookkeeping ZAPs (58, 59).
        let root_ds = mos.next_object(); // 54 (zapified root dataset)
        let root_snapmap = mos.next_object(); // 55
        let root_deadlist = mos.next_object(); // 56
        let root_dl_bpobj = mos.next_object(); // 57 (root's seed bpobj)
                                               // The D5 clone-bookkeeping ZAPs (C `dsl_dataset_create_sync_dd`):
                                               // the origin snap's `ds_next_clones_obj` (type 37) and the origin dir's
                                               // `dd_clones` (type 52). In the Klaras fork the `zap_add_int` seed
                                               // calls are suppressed — both stay **empty** (no `{54:54}` entry).
        let next_clones = mos.next_object(); // 58
        let clones = mos.next_object(); // 59
                                        // The last four create-phase objects (60–63): history, config,
                                        // sync_bpobj, feature_enabled_txg (after the ZPL objset in C's trace).
        let history = mos.next_object(); // 60
        let config_obj = mos.next_object(); // 61
                                            // The deferred-free bpobj (C `sync_bplist`). Required by the C import:
                                            // `spa_ld_get_props` (spa.c:5342) does
                                            // `spa_dir_prop(spa, DMU_POOL_SYNC_BPOBJ, &obj, B_TRUE)` — required,
                                            // unlike the ENOENT-tolerated optional pool-dir entries — and
                                            // `bpobj_open`s it as the pool's deferred-frees bpobj. C's
                                            // create-time shape (spa.c:7304): a `bpobj_alloc` (16 KiB,
                                            // **compression off** — `comp=2`, the 2.4.4 oracle value) wired into
                                            // the pool dir.
        let sync_bpobj = mos.next_object(); // 62
        let feat_enabled_txg = mos.next_object(); // 63

        // The D1/D2 **sync-phase** objects (C `vdev_construct_zaps` /
        // `metaslab_array_alloc` / `space_map_alloc` /
        // `metaslab_update_ondisk_flush_data` / `spa_generate_syncing_log_sm`):
        // the per-vdev ZAPs (type 196) — `vdev_zap_map`, `log_spacemap_zap`,
        // and the root / top / leaf ZAPs — the metaslab array (type 2), the
        // log-SM id (type 8, lazy — no dnode; the OX create pool's
        // `ms_unflushed` is zero, so a C import looks no log up), the
        // per-metaslab space maps (type 8 — `sm_first` + one per remaining
        // metaslab; dnodes materialized at the first sync), and the
        // `ms_unflushed` object (type 195, between `sm_first` and the rest —
        // the C create-sync order). These land in the second chunk (128+):
        // the 63→128 jump is the per-CPU slot-migration boundary (§1.8-B).
        // A C `zpool import` looks each up by name / entry, never by number,
        // so the ids themselves are allocation-class (the layout just fixes
        // *our* order so the config keys and the pool-dir entries reference
        // the same objects).
        debug_assert_eq!(
            vdev_zaps.sm_rest.len() + 1,
            ms_count,
            "the layout's space-map set names the group's metaslabs"
        );
        let vdev_zap_map = mos.next_object(); // 128
        let top_zap = mos.next_object(); // 129
        let leaf_zaps: Vec<u64> = (0..vdev_zaps.leaf_zaps.len())
            .map(|_| mos.next_object())
            .collect(); // 130+
        let root_zap = mos.next_object();
        let ms_array = mos.next_object();
        let log_spacemap_zap = mos.next_object();
        let log_sm = mos.next_object(); // the create sync's log SM (C §1.8; lazy here)
        let sm_first = mos.next_object(); // metaslab 0's space map
        let ms_unflushed = mos.next_object();
        let sm_rest: Vec<u64> = (0..vdev_zaps.sm_rest.len())
            .map(|_| mos.next_object())
            .collect(); // metaslabs 1..ms_count
        debug_assert_eq!(vdev_zap_map, vdev_zaps.vdev_zap_map);
        debug_assert_eq!(top_zap, vdev_zaps.top_zap);
        debug_assert_eq!(leaf_zaps, vdev_zaps.leaf_zaps);
        debug_assert_eq!(root_zap, vdev_zaps.root_zap);
        debug_assert_eq!(ms_array, vdev_zaps.ms_array);
        debug_assert_eq!(log_spacemap_zap, vdev_zaps.log_spacemap_zap);
        debug_assert_eq!(log_sm, vdev_zaps.log_sm);
        debug_assert_eq!(sm_first, vdev_zaps.sm_first);
        debug_assert_eq!(ms_unflushed, vdev_zaps.ms_unflushed);
        debug_assert_eq!(sm_rest, vdev_zaps.sm_rest);

        // The pool directory (C `dsl_pool_create`: `zap_create_claim(
        // DMU_POOL_DIRECTORY_OBJECT = 1, DMU_OT_OBJECT_DIRECTORY,
        // DMU_OT_NONE, 0)` — MOS object 1; holds `root_dataset`, `config`,
        // the feature tables, and `free_bpobj`).
        mos.create_object(
            pool_dir,
            MOS_BLOCKSIZE,
            ot::OBJECT_DIRECTORY,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            pool_dir,
            0,
            zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;

        // The four dirs (C `dsl_dir_create`: type 12, 256-byte bonus). The
        // root dir's head is the root dataset; `$MOS` / `$FREE` have no head;
        // the `$ORIGIN` dir's head is the `$ORIGIN` head dataset.
        mos.create_object(
            root_dir,
            MIN_BLKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                now, // `dd_creation_time` — C dsl_dir.c:974 gethrestime_sec()
                root_ds,
                0,
                root_childmap,
                root_props,
                DD_FLAG_USED_BREAKDOWN,
                origin_snap, // `dd_origin_obj` — the root ds is a clone of the origin snap (D5)
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            mos_dir,
            MIN_BLKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                now, // `dd_creation_time` — C dsl_dir.c:974 gethrestime_sec()
                0,
                root_dir,
                mos_childmap,
                mos_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            free_dir,
            MIN_BLKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                now, // `dd_creation_time` — C dsl_dir.c:974 gethrestime_sec()
                0,
                root_dir,
                free_childmap,
                free_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                0,
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            origin_dir,
            MIN_BLKSIZE,
            ot::DSL_DIR,
            ot::DSL_DIR,
            &dsl_dir_bonus(
                now, // `dd_creation_time` — C dsl_dir.c:974 gethrestime_sec()
                origin_head,
                root_dir,
                origin_childmap,
                origin_props,
                DD_FLAG_USED_BREAKDOWN,
                0,
                clones, // `dd_clones` — the origin's DSL_CLONES ZAP (D5)
            ),
            txg,
            &exec,
        )?;

        // The dir child-map ZAPs (type 13) and props ZAPs (type 15), empty:
        // each needs a real ZAP type + a micro block 0 (never the default 19).
        for zobj in [root_childmap, mos_childmap, free_childmap, origin_childmap] {
            mos.create_object(
                zobj,
                MIN_BLKSIZE,
                ot::DSL_DIR_CHILD_MAP,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(
                zobj,
                0,
                zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                txg,
                &arc,
                &exec,
            )?;
        }
        for pobj in [root_props, mos_props, free_props, origin_props] {
            mos.create_object(pobj, MIN_BLKSIZE, ot::DSL_PROPS, ot::NONE, &[], txg, &exec)?;
            mos.write(
                pobj,
                0,
                zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                txg,
                &arc,
                &exec,
            )?;
        }

        // The free bpobj (C `free_bpobj` — type 5, 48-byte bonus, the 2.4.4
        // oracle value; the record lives in the bonus, so no data block).
        mos.create_object(
            free_bpobj,
            OLD_MAXBLOCKSIZE,
            ot::BPOBJ,
            ot::BPOBJ_HDR,
            &[0u8; FREE_BPOBJ_BONUS_LEN],
            txg,
            &exec,
        )?;

        // The `sync_bplist` bpobj (required by the C import — see the
        // `sync_bpobj` allocation above): identical shape to `free_bpobj`
        // (type 5, 48-byte bonus, the record lives in the bonus, so no data
        // block).
        mos.create_object(
            sync_bpobj,
            SYNC_BPOBJ_BLOCKSIZE,
            ot::BPOBJ,
            ot::BPOBJ_HDR,
            &[0u8; FREE_BPOBJ_BONUS_LEN],
            txg,
            &exec,
        )?;

        // The deadlists' seed bpobjs (C `dsl_deadlist_add_key`'s value —
        // `bpobj_alloc_empty` → `bpobj_alloc` fallback): identical shape to
        // `free_bpobj` (type 5, the 48-byte `bpobj_phys_t` bonus, no data
        // block — an empty bpobj's record lives entirely in the bonus). The
        // origin snap's deadlist gets none (C leaves it an empty ZAP).
        for dlbp in [root_dl_bpobj, head_dl_bpobj] {
            mos.create_object(
                dlbp,
                OLD_MAXBLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &exec,
            )?;
        }

        // The three datasets' deadlists. C `dsl_deadlist_alloc` is
        // `zap_create(os, DMU_OT_DEADLIST, DMU_OT_DEADLIST_HDR,
        // sizeof(dsl_deadlist_phys_t), tx)`: a **ZAP** — a dnode with the
        // 320-byte `dsl_deadlist_phys_t` bonus AND a block-0 micro-ZAP header.
        // C's `dsl_deadlist_load_tree` (dsl_deadlist.c:183) iterates the
        // deadlist via `zap_cursor_retrieve` and `VERIFY3U(error, ==, ENOENT)`;
        // a bonus-only dnode (no block 0) makes that read EIO (5) instead of
        // ENOENT (2), so the empty micro header must be written exactly like
        // every other ZAP in this pool (child map, props, snap map, pool dir).
        for dlist in [root_deadlist, head_deadlist, head_pre_deadlist] {
            mos.create_object(
                dlist,
                MIN_BLKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &exec,
            )?;
            mos.write(
                dlist,
                0,
                zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                txg,
                &arc,
                &exec,
            )?;
        }

        // The snap-name map ZAPs (type 14): the root's is empty, the `$ORIGIN`
        // head's holds `"$ORIGIN" -> origin_snap` (wired below).
        mos.create_object(
            root_snapmap,
            MIN_BLKSIZE,
            ot::DSL_DS_SNAP_MAP,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            root_snapmap,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;
        mos.create_object(
            head_snapmap,
            MIN_BLKSIZE,
            ot::DSL_DS_SNAP_MAP,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            head_snapmap,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;

        // The D5 clone-bookkeeping ZAPs (C `dsl_dataset_create_sync_dd`,
        // dsl_dataset.c:1253-1280): the origin snap's `ds_next_clones_obj`
        // (`DMU_OT_NEXT_CLONES`, type 37) and the origin dir's `dd_clones`
        // (`DMU_OT_DSL_CLONES`, type 52). Each is a micro-ZAP seeded with
        // exactly the clone's dsobj (the root ds) — C `zap_add_int(dsobj)` =
        // `{"<hex dsobj>" -> dsobj}` — wired below once the objects exist.
        mos.create_object(
            next_clones,
            MIN_BLKSIZE,
            ot::NEXT_CLONES,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            next_clones,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;
        mos.create_object(
            clones,
            MIN_BLKSIZE,
            ot::DSL_CLONES,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            clones,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;

        // The three datasets (C `dsl_dataset_create_sync_dd`: type 16, 320-byte
        // bonus). Both heads (the root ds and the `$ORIGIN` head) are `HEAD`s
        // with `prev_snap = origin_snap` and `num_children = 0` — in this fork a
        // dataset is a *snapshot* iff `ds_num_children != 0`, and a HEAD is never
        // a snapshot. Only the origin snap itself carries `num_children = 2`
        // (the two datasets cloned from it). `ds_flags` is `DS_FLAG_UNIQUE_ACCURATE`
        // (bit 2) — NOT `DS_FLAG_INCONSISTENT` (bit 0) (which would be swept on
        // import).
        //
        // The `$ORIGIN` head + snap carry a **HOLE `ds_bp`** (empty datasets —
        // C's own pools carry them zero too: a C `zfs create` copies the HOLE
        // into the new dataset and allocates a fresh data objset of its own,
        // C `dmu_objset.c:1074`). The sync's K4 hole-filling sweep exempts
        // them (`origin_datasets`, O1) — wiring them made a C `zfs create`
        // COW the origin's chain and oops in `dbuf_write`.
        //
        // The root ds is **zapified** (D5): its dnode type is
        // `DMU_OTN_ZAP_METADATA` (196, C `dsl_dataset_activate_feature` →
        // `dmu_object_zapify`, dmu_object.c:459) — NOT the plain `DSL_DATASET`
        // (16) its two `$ORIGIN` siblings carry — and it carries a per-dataset
        // feature micro-ZAP block 0 (the `userobj_accounting` / `project_quota`
        // seed entries, wired below). A type-196 dnode with no block 0 reads
        // EIO in C, so the empty micro header must be written exactly like
        // every other ZAP here. The bonus type stays `DSL_DATASET` (16) — C
        // reads the `dsl_dataset_phys_t` out of the bonus in either case.
        // Each dataset's `ds_guid` / `ds_fsid_guid` are independent random
        // draws (C `dsl_dataset.c:1202-1204`: `ds_guid` = 8 random bytes,
        // `ds_fsid_guid` = `unique_create()`, the two never equal) — drawn
        // once here so the on-disk bonus and the in-memory record below
        // carry the same pair.
        let root_guid = draw_guid(&entropy);
        let root_fsid = draw_fsid(&entropy, root_guid);
        let head_guid = draw_guid(&entropy);
        let head_fsid = draw_fsid(&entropy, head_guid);
        let snap_guid = draw_guid(&entropy);
        let snap_fsid = draw_fsid(&entropy, snap_guid);
        // The dataset records (C `dmu_object_alloc`'s `blocksize`) carry the
        // C micro-ZAP creation-time block size: `SPA_MINBLOCKSIZE` (512), not
        // the MOS 4 KiB default. A fresh micro header (block 0) is one 512-byte
        // block; a bonus-only record (the $ORIGIN head/snap) just stores the
        // 512 dnode data-block size — matching C's `dn_datablkszsec == 1`
        // (parity plan §1.16 finding #4; `zap_micro.c:876` allocates the ZAP
        // object at `1 << leaf_blockshift` = 512 for the DSL feature ZAP).
        mos.create_object(
            root_ds,
            MIN_BLKSIZE,
            ot::ZAP_METADATA,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                root_dir,
                origin_snap,
                txg.to_u64(),
                0,
                0, // ds_next_clones_obj — the root ds has no clones (D5)
                root_snapmap,
                0,
                txg.to_u64(),
                now, // ds_creation_time — per-run wall-clock (C gethrestime_sec, dsl_dataset.c:1208)
                root_deadlist,
                root_fsid,
                root_guid,
                DS_FLAG_UNIQUE_ACCURATE,
                BlkPtrRaw::ZERO, // ds_bp — the root ds is HOLE until sync
            ),
            txg,
            &exec,
        )?;
        mos.write(
            root_ds,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
            txg,
            &arc,
            &exec,
        )?;
        mos.create_object(
            origin_head,
            MIN_BLKSIZE,
            ot::DSL_DATASET,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                origin_dir,
                origin_snap,
                txg.to_u64(),
                0,
                0, // ds_next_clones_obj — the $ORIGIN head has no clones (D5)
                head_snapmap,
                0,
                txg.to_u64(),
                now, // ds_creation_time — per-run wall-clock (C gethrestime_sec, dsl_dataset.c:1208)
                head_deadlist,
                head_fsid,
                head_guid,
                DS_FLAG_UNIQUE_ACCURATE,
                BlkPtrRaw::ZERO, // ds_bp — the $ORIGIN head stays HOLE (O1 exemption)
            ),
            txg,
            &exec,
        )?;
        mos.create_object(
            origin_snap,
            MIN_BLKSIZE,
            ot::DSL_DATASET,
            ot::DSL_DATASET,
            &dsl_dataset_bonus(
                origin_dir,
                0,
                0,
                origin_head,
                next_clones, // ds_next_clones_obj — the origin snap's NEXT_CLONES ZAP (D5)
                0,
                2,
                txg.to_u64(),
                now, // ds_creation_time — per-run wall-clock (C gethrestime_sec, dsl_dataset.c:1208)
                head_pre_deadlist,
                snap_fsid,
                snap_guid,
                DS_FLAG_UNIQUE_ACCURATE,
                BlkPtrRaw::ZERO, // ds_bp — the $ORIGIN snap stays HOLE (O1 exemption)
            ),
            txg,
            &exec,
        )?;

        // The pool config object (C `spa_sync_nvlist` / `load_nvlist`: type 3,
        // 8-byte bonus = the packed size, 16 KiB data blocks). Block 0 is the
        // XDR-packed nvlist, zero-padded to a full `SPA_CONFIG_BLOCKSIZE` block.
        let nvsize = config.len() as u64;
        mos.create_object(
            config_obj,
            SPA_CONFIG_BLOCKSIZE,
            ot::PACKED_NVLIST,
            ot::PACKED_NVLIST_SIZE,
            &nvsize.to_le_bytes(),
            txg,
            &exec,
        )?;
        let mut config_block = vec![0u8; SPA_CONFIG_BLOCKSIZE as usize];
        config_block[..config.len()].copy_from_slice(config);
        mos.write(config_obj, 0, config_block, txg, &arc, &exec)?;

        // The feature ZAPs (C `spa_feature_create_zap_objects`:
        // `zap_create_link(..., DMU_OTN_ZAP_METADATA, ...)` — dnode type
        // **196**, not the generic object directory): `features_for_read`,
        // `features_for_write`, `feature_descriptions`, and
        // `feature_enabled_txg`. C stamps every module-supported feature
        // into them at pool create (`feature_enable_sync` / `feature_sync`);
        // an empty table makes C's import flag the pool with
        // `ZPOOL_STATUS_FEAT_DISABLED` ("Some supported and requested
        // features are not enabled on the pool"), and C's `spa_ld_check_
        // features` requires the `features_for_read` / `_write` /
        // `feature_descriptions` entries on import — so all three are
        // non-optional, and `feature_enabled_txg` becomes non-optional too
        // the moment the `enabled_txg` refcount is non-zero (spa.c).
        for fobj in [feat_read, feat_write, feat_desc, feat_enabled_txg] {
            mos.create_object(
                fobj,
                MIN_BLKSIZE,
                ot::ZAP_METADATA,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(
                fobj,
                0,
                zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                txg,
                &arc,
                &exec,
            )?;
        }

        // The D1/D2 objects (C `spa_history_create_obj` / `vdev_create_link_`
        // `zap` / `metaslab_update_ondisk_flush_data`). Their dnodes — the type
        // histogram — are what the L1 parity diff pins; the pool-dir and ZAP
        // wiring below gives a C `zpool import` the entries it reads back.
        // The six vdev ZAPs (type 196, empty micro): the `vdev_zap_map`, the
        // `log_spacemap_zap`, and the root / top / one-per-leaf ZAPs (C
        // `vdev_construct_zaps`: `zap_create(..., DMU_OTN_ZAP_METADATA, ...)`).
        for fobj in [vdev_zap_map, log_spacemap_zap, root_zap, top_zap]
            .into_iter()
            .chain(leaf_zaps.iter().copied())
        {
            mos.create_object(
                fobj,
                MIN_BLKSIZE,
                ot::ZAP_METADATA,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            mos.write(
                fobj,
                0,
                zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                txg,
                &arc,
                &exec,
            )?;
        }
        // The special top's durable structure (C `zpool create … special <dev>`
        // → `vdev_construct_zaps` + `vdev_zap_allocation_data` on the special
        // top): the special top is a **second, real allocating top** (its node
        // in the config carries its own `metaslab_array` + `metaslab_shift`
        // + `vdev_zap_top` + `vdev_zap_leaf` — stamped by `node_config` from
        // `vdev_zaps.special`), so it needs its own per-vdev ZAPs (type 196),
        // a durable **all-free** `metaslab_array` (type 2, the C lazy-open
        // contract: entry 0 = no space map yet), and the
        // `org.zfsonlinux:allocation_bias = "special"` entry in its **top ZAP**
        // (C `vdev_load` reads it at import, vdev.c:3888 — the classification
        // the special top is identified by). These land in the MOS (the data
        // top's objset) at the ids `vdev_zaps.special` allocated (after the
        // data top's block, the C create order). The special top's space maps
        // are **not** materialized here (C allocates them lazily on first use
        // of the special top, `vdev_metaslab_init` → `metaslab_init` →
        // `space_map_alloc` — the same lazy contract as the data top's); the
        // all-zero `metaslab_array` is the C `0` = all-free sentinel. The
        // special top's group is **not** installed in the engine's `c_space`
        // rotor (a live group would leak the engine's own MOS allocations onto
        // the special top, desyncing the data top's space maps — C keeps them
        // separate via `spa_preferred_class`, the Phase 2 routing refinement):
        // C imports and builds the special top's group from the
        // `metaslab_array`, and the engine's own MOS stays on the data top.
        if let Some(sp) = &vdev_zaps.special {
            // The special top's per-vdev ZAPs (type 196, empty micro): top,
            // leaf, root (C `vdev_construct_zaps`: `vdev_create_link_zap` for
            // each — `vdev_alloc_bias != NONE` → the bias is written into the
            // top ZAP below).
            for fobj in [sp.top_zap, sp.leaf_zaps[0], sp.root_zap] {
                mos.create_object(
                    fobj,
                    MIN_BLKSIZE,
                    ot::ZAP_METADATA,
                    ot::NONE,
                    &[],
                    txg,
                    &exec,
                )?;
                mos.write(
                    fobj,
                    0,
                    zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                    txg,
                    &arc,
                    &exec,
                )?;
            }
            // The special top's `metaslab_array` (type 2, all-free): a C
            // import opens the special top's metaslabs over this array
            // (vdev.c:1015 `vdev_load` reads the array object id from the
            // config + `vdev_metaslab_init` allocates `newc` metaslabs, reading
            // the array body for the existing space-map object ids — all 0
            // here = all-free, the C lazy-open contract).
            mos.create_object(
                sp.ms_array,
                MIN_BLKSIZE,
                ot::OBJECT_ARRAY,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            let sp_ms_count = sp.sm_rest.len() + 1; // the special top's metaslab count
            let mut sp_array_body = array_to_bytes(&alloc::vec![0u64; sp_ms_count]);
            let sp_blksz = MIN_BLKSIZE as usize;
            if sp_array_body.len() % sp_blksz != 0 {
                sp_array_body.resize(
                    ((sp_array_body.len() + sp_blksz - 1) / sp_blksz) * sp_blksz,
                    0,
                );
            }
            mos.write(sp.ms_array, 0, sp_array_body, txg, &arc, &exec)?;
        }
        // The log (SLOG) top's durable structure (C `zpool create … log
        // <dev>` — the same `vdev_construct_zaps` + `vdev_zap_allocation_`
        // `data` the special top gets): the log top is a **real allocating
        // top** (its node is `type: disk|file`, `is_log: 1`,
        // `alloc_bias: log`), so it needs its own per-vdev ZAPs (type 196),
        // its own all-free `metaslab_array` (type 2), and the
        // `org.zfsonlinux:allocation_bias = "log"` entry in its **top ZAP**
        // (the C import gate — `vdev_load` reads it from the top ZAP and
        // `vdev_derive_alloc_bias` sets `vdev_alloc_bias = LOG`, from which
        // `vdev_islog` is derived). The log top's group is **not**
        // installed in the engine's `c_space` rotor (the same reason the
        // special top's isn't); C manages the log top's space maps and the
        // engine's MOS + ZIL stay on the data top. A fresh C pool's log vdev
        // is all-free, so this is C-importable.
        if let Some(lg) = &vdev_zaps.log {
            for fobj in [lg.top_zap, lg.leaf_zaps[0], lg.root_zap] {
                mos.create_object(
                    fobj,
                    MIN_BLKSIZE,
                    ot::ZAP_METADATA,
                    ot::NONE,
                    &[],
                    txg,
                    &exec,
                )?;
                mos.write(
                    fobj,
                    0,
                    zap_block0(MIN_BLKSIZE, draw_zap_salt(&entropy)),
                    txg,
                    &arc,
                    &exec,
                )?;
            }
            mos.create_object(
                lg.ms_array,
                MIN_BLKSIZE,
                ot::OBJECT_ARRAY,
                ot::NONE,
                &[],
                txg,
                &exec,
            )?;
            let lg_ms_count = lg.sm_rest.len() + 1; // the log top's metaslab count
            let mut lg_array_body = array_to_bytes(&alloc::vec![0u64; lg_ms_count]);
            let lg_blksz = MIN_BLKSIZE as usize;
            if lg_array_body.len() % lg_blksz != 0 {
                lg_array_body.resize(
                    ((lg_array_body.len() + lg_blksz - 1) / lg_blksz) * lg_blksz,
                    0,
                );
            }
            mos.write(lg.ms_array, 0, lg_array_body, txg, &arc, &exec)?;
        }
        // The `ms_unflushed` object (C `metaslab_update_ondisk_flush_data`:
        // type 195, `SPA_OLD_MAXBLOCKSIZE` block, `DMU_OT_NONE` bonus). A fresh
        // pool has no unflushed txgs, so block 0 is all-zero (C writes the
        // `ms_id * 8` entry — here id 0 — as a zero u64).
        mos.create_object(
            ms_unflushed,
            OLD_MAXBLOCKSIZE,
            ot::UINT64_METADATA,
            ot::NONE,
            &[],
            txg,
            &exec,
        )?;
        mos.write(
            ms_unflushed,
            0,
            vec![0u8; OLD_MAXBLOCKSIZE as usize],
            txg,
            &arc,
            &exec,
        )?;
        // The `history` object (C `spa_history_create_obj`: type 29,
        // `SPA_OLD_MAXBLOCKSIZE` block, `DMU_OT_SPA_HISTORY_OFFSETS` bonus =
        // the 40-byte `spa_history_phys_t`). The single create record sits at
        // block 0 (`LE64(reclen)` + the native-packed nvlist, C
        // `spa_history_log_sync`); the bonus names the record's span
        // (`sh_pool_create_len = sh_bof = sh_eof = 8 + reclen`,
        // `sh_phys_max_off` = the 128 KiB floor, `sh_records_lost = 0`).
        {
            let hostname = system_hostname();
            let mut hist = Nvlist::new();
            hist.set_string(
                "history internal str",
                &format!(
                    "pool version 5000; software version zfs-2.4.4; uts {}",
                    hostname
                ),
            );
            hist.set_string("internal_name", "create");
            hist.set_u64("history txg", txg.to_u64());
            hist.set_u64("history time", now);
            hist.set_string("history hostname", &hostname);
            let record = hist.pack();
            let reclen = record.len() as u64;
            let create_len = 8 + reclen;
            let mut bonus = Vec::with_capacity(40);
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_pool_create_len
            bonus.extend_from_slice(&OLD_MAXBLOCKSIZE.to_le_bytes()); // sh_phys_max_off
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_bof
            bonus.extend_from_slice(&create_len.to_le_bytes()); // sh_eof
            bonus.extend_from_slice(&0u64.to_le_bytes()); // sh_records_lost
            mos.create_object(
                history,
                OLD_MAXBLOCKSIZE,
                ot::SPA_HISTORY,
                ot::SPA_HISTORY_OFFSETS,
                &bonus,
                txg,
                &exec,
            )?;
            let mut block0 = vec![0u8; OLD_MAXBLOCKSIZE as usize];
            block0[..8].copy_from_slice(&reclen.to_le_bytes());
            block0[8..8 + record.len()].copy_from_slice(&record);
            mos.write(history, 0, block0, txg, &arc, &exec)?;
        }

        let mut sb = mos.close();

        // Wire the three non-empty ZAPs (C `zap_update`).
        let io = ZapIo::new(txg, &arc, &exec);
        // The root dir's child map: $MOS / $ORIGIN / $FREE -> their dirs.
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, root_childmap, &io)?;
        zap.update(b"$MOS", mos_dir, &io)?;
        zap.update(b"$ORIGIN", origin_dir, &io)?;
        zap.update(b"$FREE", free_dir, &io)?;
        sb = zap.close();
        // The $ORIGIN head's snap map: "$ORIGIN" -> the origin snap.
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, head_snapmap, &io)?;
        zap.update(b"$ORIGIN", origin_snap, &io)?;
        sb = zap.close();
        // The pool dir: root_dataset -> root dir, config, features, free_bpobj.
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, pool_dir, &io)?;
        zap.update(b"root_dataset", root_dir, &io)?;
        zap.update(b"config", config_obj, &io)?;
        zap.update(b"features_for_read", feat_read, &io)?;
        zap.update(b"features_for_write", feat_write, &io)?;
        zap.update(b"feature_descriptions", feat_desc, &io)?;
        zap.update(b"feature_enabled_txg", feat_enabled_txg, &io)?;
        // The pool's creation version and compression method (C `zpool
        // create` writes both into the pool dir — `spa.c` L7281–7297: `5000`
        // = `SPA_VERSION_FEATURES`, `1` = `ZFS_NO_COMPRESS`).
        zap.update(b"creation_version", 5000, &io)?;
        zap.update(b"deflate", 1, &io)?;
        zap.update(b"free_bpobj", free_bpobj, &io)?;
        // The `sync_bplist` entry (C `spa_ld_get_props` reads it as the pool's
        // deferred-frees bpobj — required on import, spa.c:5342).
        zap.update(b"sync_bplist", sync_bpobj, &io)?;
        // The D1 pool-dir object pointers (C `spa_history_create_obj` / the
        // log-spacemap wiring: `zap_add` u64 entries). The `vdev_zap_map` entry
        // is the import gate the `has_per_vdev_zaps` config sentinel couples to
        // (sentinel + missing map = C `VERIFY` panic), so it must land here the
        // same create that stamps the sentinel in the MOS config.
        zap.update(b"history", history, &io)?;
        zap.update(b"com.delphix:vdev_zap_map", vdev_zap_map, &io)?;
        zap.update(b"com.delphix:log_spacemap_zap", log_spacemap_zap, &io)?;
        sb = zap.close();

        // The D1 multi-byte pool-dir entries. A micro ZAP holds u64 values
        // only, so the first of these upgrades the table to fat, re-driving the
        // u64 entries above (C `mzap_upgrade`); the rest then land in the fat
        // table. The checksum salt (C `zap_add(..., DMU_POOL_CHECKSUM_SALT, 1,
        // 32, ...)` — 32 bytes) and the three crrd `txg_log_time` tables (each
        // an `rrd_t` = 515 u64, C `spa_sync_time_logger`).
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, pool_dir, &io)?;
        zap.update_raw(
            b"org.illumos:checksum_salt",
            &draw_bytes(&entropy, 32)?,
            1,
            32,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:minutes",
            &txg_log_time_table(now, txg.to_u64(), false),
            8,
            515,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:days",
            &txg_log_time_table(now, txg.to_u64(), false),
            8,
            515,
            &io,
        )?;
        zap.update_raw(
            b"com.klarasystems:txg_log_time:months",
            &txg_log_time_table(now, txg.to_u64(), true),
            8,
            515,
            &io,
        )?;
        sb = zap.close();

        // The `vdev_zap_map` contents (C `vdev_create_link_zap` → `zap_add_`
        // `int`: `{zapobj: zapobj}` for the root / top / one-per-leaf ZAPs) —
        // the set a C `zpool import` walks to reopen the per-vdev ZAPs.
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, vdev_zap_map, &io)?;
        for z in [root_zap, top_zap]
            .into_iter()
            .chain(leaf_zaps.iter().copied())
        {
            zap.update(&zap_map_key(z), z, &io)?;
        }
        // The special top's ZAPs join the map (C `vdev_create_link_zap` on the
        // special top's leaf + top, vdev.c:3627-3632 — the C import walks the
        // map to reopen every per-vdev ZAP).
        if let Some(sp) = &vdev_zaps.special {
            for z in [sp.top_zap, sp.leaf_zaps[0]] {
                zap.update(&zap_map_key(z), z, &io)?;
            }
        }
        // The log (SLOG) top's ZAPs join the map (C `vdev_create_link_zap`
        // on the log top's leaf + top).
        if let Some(lg) = &vdev_zaps.log {
            for z in [lg.top_zap, lg.leaf_zaps[0]] {
                zap.update(&zap_map_key(z), z, &io)?;
            }
        }
        sb = zap.close();
        // The top vdev's ZAP carries the `ms_unflushed` object pointer (C
        // `metaslab_update_ondisk_flush_data`: `zap_add(vd->vdev_top_zap,
        // VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS, ..., &object)`).
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, top_zap, &io)?;
        zap.update(b"com.delphix:ms_unflushed_phys_txgs", ms_unflushed, &io)?;
        sb = zap.close();
        // The special top's top ZAP carries the allocation-bias entry — the
        // **decisive C import gate** (C `vdev_load`, vdev.c:3888:
        // `zap_lookup(mos, vd->vdev_top_zap, VDEV_TOP_ZAP_ALLOCATION_BIAS, ...)`
        // → `vdev_derive_alloc_bias` — without it the special top imports as
        // an unclassified allocating top and `spa_preferred_class` never
        // routes metadata to it). C `vdev_zap_allocation_data` (vdev.c:3572)
        // stores the string NUL-terminated (`zap_add(..., 1, strlen + 1,
        // "special")`).
        if let Some(sp) = &vdev_zaps.special {
            let mut zap = Zap::open(*sb, MOS_OBJSET_ID, sp.top_zap, &io)?;
            // C `vdev_zap_allocation_data` (vdev.c:3587) stores the bias as a
            // **byte string** (`zap_add(..., intlen=1, numints=strlen+1,
            // string)`) — the NUL is part of the stored value. The previous
            // `intlen=8, numints=1` only worked by coincidence (8*1 == 8 ==
            // "special\0".len()); for `"log\0"` (4 bytes) it is
            // `8*1 != 4` → `InvalidArgument` (the C-parity bug the log top
            // exposed).
            let bias = b"special\0";
            zap.update_raw(b"org.zfsonlinux:allocation_bias", bias, 1, bias.len() as u64, &io)?;
            sb = zap.close();
        }
        // The log (SLOG) top's top ZAP carries the allocation-bias entry —
        // the **decisive C import gate** for the log top (C `vdev_load`
        // reads `org.zfsonlinux:allocation_bias` from the top ZAP and
        // `vdev_derive_alloc_bias` sets `vdev_alloc_bias = VDEV_BIAS_LOG`,
        // from which `vdev_islog` is derived — without it the log top
        // imports as an unclassified allocating top and the ZIL is never
        // routed to it). C stores the string NUL-terminated (byte-string
        // encoding, `intlen=1, numints=strlen+1`).
        if let Some(lg) = &vdev_zaps.log {
            let mut zap = Zap::open(*sb, MOS_OBJSET_ID, lg.top_zap, &io)?;
            let bias = b"log\0";
            zap.update_raw(b"org.zfsonlinux:allocation_bias", bias, 1, bias.len() as u64, &io)?;
            sb = zap.close();
        }

        // The D5 clone-bookkeeping ZAPs' contents (C `dsl_dataset_create_
        // sync_dd` → `zap_add_int(dsobj)`, dsl_dataset.c:1256-1285 —
        // `{"<hex dsobj>" -> dsobj}`): each holds exactly the clone's dsobj
        // (the root ds). A C `zpool import` walks the origin snap's
        // `ds_next_clones_obj` (type 37) and the origin dir's `dd_clones`
        // (type 52) to find the clone, so both must name it.
        for zobj in [next_clones, clones] {
            let mut zap = Zap::open(*sb, MOS_OBJSET_ID, zobj, &io)?;
            zap.update(&zap_map_key(root_ds), root_ds, &io)?;
            sb = zap.close();
        }
        // The root ds's per-dataset feature ZAP (C `dsl_dataset_activate_
        // feature` → `zap_add(mos, dsobj, fi_guid, 8, 1, &zero)`,
        // dsl_dataset.c:1124-1152): the two per-dataset features active on a
        // fresh unencrypted pool — `userobj_accounting` and `project_quota`
        // (`zfeature_common.c:617-662`, `ZFEATURE_FLAG_PER_DATASET`) — seeded
        // with value `0` (the oracle image's root-ds ZAP entries).
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, root_ds, &io)?;
        zap.update(b"org.zfsonlinux:userobj_accounting", 0, &io)?;
        zap.update(b"org.zfsonlinux:project_quota", 0, &io)?;
        sb = zap.close();

        // The feature ZAP contents (C `feature_enable_sync` + `feature_sync`):
        // every module-supported feature appears in its `for_read` /
        // `for_write` ZAP with the fresh-pool refcount — a u64, C
        // `zap_update(zh, fi_guid, sizeof (uint64_t), 1, &refcount)` — in
        // `feature_descriptions` with its C NUL-terminated description (a
        // byte string, `zap_update(zh, fi_guid, 1, strlen(desc) + 1, desc)`
        // — `intlen = 1`, which `update_bytes` cannot express and
        // `update_raw` stores exactly), and in `feature_enabled_txg` with
        // the enabling txg for every feature enabled *after* `enabled_txg`
        // itself was (the five registered before it do not).
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, feat_read, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| !f.for_write) {
            zap.update(f.guid.as_bytes(), f.refcount, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, feat_write, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| f.for_write) {
            zap.update(f.guid.as_bytes(), f.refcount, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, feat_enabled_txg, &io)?;
        for f in POOL_FEATURES.iter().filter(|f| f.enabled_txg) {
            zap.update(f.guid.as_bytes(), POOL_FEATURE_ENABLED_TXG, &io)?;
        }
        sb = zap.close();
        let mut zap = Zap::open(*sb, MOS_OBJSET_ID, feat_desc, &io)?;
        for f in POOL_FEATURES {
            let mut value = f.desc.as_bytes().to_vec();
            value.push(0); // C stores the NUL (numints = strlen + 1)
            zap.update_raw(f.guid.as_bytes(), &value, 1, value.len() as u64, &io)?;
        }
        sb = zap.close();
        // Seed the root's and the `$ORIGIN` head's deadlist ZAPs with C's
        // `dsl_deadlist_add_key` entry — `mintxg 0 -> empty bpobj` (C
        // `zap_add_int_key`: the key is the txg as ASCII hex, NUL-padded to
        // 8 bytes; the value is the seed bpobj's object id). The seed key
        // is `0`, NOT the creation txg: C's `dsl_deadlist_insert`
        // (dsl_deadlist.c:496-508) needs the entry *strictly before* the
        // blkptr's birth txg — on an exact `avl_find` match it takes
        // `AVL_PREV`, so a lone entry AT the birth still panics ("blkptr at
        // ... has invalid BLK_BIRTH") and wedges C's `txg_sync` on the
        // first block kill. C seeds `0` at the origin snapshot
        // (`dsl_dataset.c:1837`: `add_key(ds_prev_snap_txg = 0)`); since C
        // txgs start at 1, entry `0` is strictly below every insertable
        // blkptr's birth (>= 1). The origin snap's deadlist (obj 22) stays
        // an **empty** ZAP — the snapshot inherits the head's pre-snapshot
        // (empty) deadlist and C allocates no bpobj for it.
        let seed_key = deadlist_key(0);
        for (dlist, dlbp) in [
            (root_deadlist, root_dl_bpobj),
            (head_deadlist, head_dl_bpobj),
        ] {
            let mut zap = Zap::open(*sb, MOS_OBJSET_ID, dlist, &io)?;
            zap.update(&seed_key, dlbp, &io)?;
            sb = zap.close();
        }

        // The in-memory dataset map (C `dp_map`): the root dataset plus the
        // `$ORIGIN` head and origin snap, each with `.ds` / `.dd` matching the
        // on-disk bonus written above (the import path is served by C, but the
        // mirror stays coherent).
        let mut datasets = BTreeMap::new();
        let mut root = DslDataset::new(root_ds, name.to_string(), now, txg, root_guid);
        // C on-disk txg fields (`dsl_dataset.c:1209,1218`): a dataset born
        // at `TXG_INITIAL` (4) is stored with `ds_creation_txg = 1`, and the
        // clone's `ds_prev_snap_txg` copies the origin's on-disk creation txg
        // (which is 1 for an origin created at the initial txg).
        let ondisk = crate::dsl::dataset::ondisk_txg(txg.to_u64());
        root.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: root_dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: ondisk,
            ds_snapnames_zapobj: root_snapmap,
            ds_creation_txg: ondisk,
            ds_deadlist_obj: root_deadlist,
            ds_fsid_guid: root_fsid,
            ds_guid: root_guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        });
        root.dd = Box::new(DslDirPhys {
            dd_creation_time: now, // C dsl_dir.c:974 gethrestime_sec()
            dd_head_dataset_obj: root_ds,
            dd_parent_obj: 0,
            dd_child_dir_zapobj: root_childmap,
            dd_props_zapobj: root_props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: origin_snap, // the root ds is a clone of the origin snap (D5)
            ..DslDirPhys::zeroed()
        });
        datasets.insert(root_ds, root);
        let mut head = DslDataset::new(origin_head, "$ORIGIN".to_string(), now, txg, head_guid);
        head.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: origin_dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: ondisk, // C dsl_dataset.c:1218: origin's on-disk creation txg
            ds_snapnames_zapobj: head_snapmap,
            ds_creation_txg: ondisk, // C dsl_dataset.c:1209
            ds_deadlist_obj: head_deadlist,
            ds_fsid_guid: head_fsid,
            ds_guid: head_guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        });
        // The shared `$ORIGIN` dir's bonus (D5): `write_dataset` re-writes
        // the dir from `dd` (a zeroed `dd` would wipe the on-disk record —
        // the head's `dd_head_dataset_obj` among them — and the D5
        // create/destroy bookkeeping reads the dir's `dd_clones` ZAP from
        // here), so the in-memory record must mirror the on-disk bonus.
        let origin_dir_phys = DslDirPhys {
            dd_creation_time: now, // C dsl_dir.c:974 gethrestime_sec()
            dd_head_dataset_obj: origin_head,
            dd_parent_obj: root_dir,
            dd_child_dir_zapobj: origin_childmap,
            dd_props_zapobj: origin_props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_clones: clones,
            ..DslDirPhys::zeroed()
        };
        head.dd = Box::new(origin_dir_phys);
        datasets.insert(origin_head, head);
        let mut snap = DslDataset::new(
            origin_snap,
            "$ORIGIN@$ORIGIN".to_string(),
            now,
            txg,
            snap_guid,
        );
        snap.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: origin_dir,
            ds_next_snap_obj: origin_head,
            ds_next_clones_obj: next_clones, // the origin snap's NEXT_CLONES ZAP (D5)
            ds_num_children: 2,
            ds_creation_txg: ondisk, // C dsl_dataset.c:1775 (crtxg, initial txg → 1)
            ds_deadlist_obj: head_pre_deadlist,
            ds_fsid_guid: snap_fsid,
            ds_guid: snap_guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        });
        snap.dd = Box::new(origin_dir_phys); // the shared `$ORIGIN` dir (see above)
        datasets.insert(origin_snap, snap);

        // The pool's `$ORIGIN` origin datasets (the head + the origin snap)
        // — the sync's hole-filling sweep exempts them (see the field's
        // doc; O1).
        let mut origin_datasets = BTreeSet::new();
        origin_datasets.insert(origin_head);
        origin_datasets.insert(origin_snap);

        Ok(Self {
            sb: sb,
            name: name.to_string(),
            root_dsobj: root_ds,
            origin_datasets,
            datasets,
            layout: DslLayout::New,
            arc,
            exec,
            sync_jobs: Vec::new(),
            early_jobs: Vec::new(),
            dirty_space: 0,
            last_sync_txg: Txg::INITIAL,
            entropy,
            creation_clock: now,
            data_root_offs: BTreeMap::new(),
            mos_array_offs: Vec::new(),
            mos_ind_off: None,
            mos_root_off: None,
            mos_dirty: false,
            last_mos_root: None,
            dir_used_seed: Some((root_dir, mos_dir)),
            data_charge: BTreeMap::new(),
            // The single top (`id` 0) — the one-group case of the per-top
            // space state (see [`TopSpaceMaps`]). The `metaslab_array` object
            // and every metaslab's space-map object are **pre-wired** to the
            // layout's canonical ids: `sync_space_maps` materializes the
            // dnodes at exactly those ids (creating each once, gated on
            // `contains_object`), so the C-visible object numbering is the
            // layout's (a slot whose metaslab is still all-free stays a
            // `0` array entry until its dnode exists — the C lazy-open
            // contract).
            top_space_maps: alloc::vec![TopSpaceMaps {
                vdev_id: 0,
                space_map_objs: core::iter::once(vdev_zaps.sm_first)
                    .chain(vdev_zaps.sm_rest.iter().copied())
                    .map(Some)
                    .collect(),
                metaslab_array_obj: Some(vdev_zaps.ms_array),
                space_map_state: alloc::vec![None; ms_count],
                metaslab_array_body: None,
            }],
            log_sm_objs: Vec::new(),
            data_offs: BTreeMap::new(),
            data_dirty: BTreeSet::new(),
            empty_bpobj: None,
            features_write_obj: None,
            errlog_scrub: None,
            errlog_last: None,
            mutate_gate: MutateGate::default(),
            persisted: BTreeMap::new(),
        })
    }

    /// Install the pool top's RAID-Z geometry for psize→asize reservation
    /// (see [`crate::dmu::space::DmuSuperblock::set_raidz_scale`]): call on
    /// an opened / imported pool **before** the first DMU allocation it makes
    /// (C `vdev_psize_to_asize` — the metaslab reservation scale), so the
    /// space maps account for parity overhead. `None` = identity.
    pub fn set_raidz_scale(&mut self, scale: Option<crate::vdev::raidz::RaidzScale>) {
        self.sb.set_raidz_scale(scale);
    }

    /// Assemble and write the C-compatible MOS root block (the C
    /// `dmu_objset_write_ready` + `spa_sync`'s `ub_rootbp`): a valid
    /// [`ObjsetPhys`] (`objset_phys_t`, 4096 B) whose `os_meta_dnode` is a
    /// valid [`DnodePhys`] (a `DMU_OT_DNODE` dnode) referencing the MOS
    /// dnode-array block (the dnode records of the MOS objects), and return
    /// the root [`BlkPtr`] (for `ub_rootbp`).
    ///
    /// The C oracle (a fresh `zpool create` pool, `zdb -ddd`) fixes the shape:
    /// the meta-dnode is type 10 (`DMU_OT_DNODE`), interior block shift 17
    /// (128 KiB), data block size 16 KiB (`dn_datablkszsec == 32`), and its
    /// top blkptr(s) reference the dnode-array (the per-object `dnode_phys_t`
    /// records, indexed by object id; object 0 itself lives in the
    /// `objset_phys_t`). The root (and its dnode-array / interior blocks) are
    /// written **LZ4-compressed** (C `os_compress = ON` → LZ4,
    /// `dmu_objset.c:648`, the MOS-branch-only assignment) and stored at the
    /// C-exact stored size (Fletcher4 over the stored bytes) — so the raw
    /// bytes at the root are a decodable LZ4 block that expands to an
    /// `objset_phys_t` (C reads it back through the ARC decompress path).
    /// Dataset data blocks stay `ZIO_COMPRESS_OFF` (C leaves a dataset at the
    /// pool default, which is `off`).
    ///
    /// Crash-consistent order (child before parent): the dnode-array block(s)
    /// are written before the `objset_phys_t` they are referenced by. The
    /// caller writes the uberblock (with the returned root blkptr) **last** —
    /// an old uberblock never references a missing root (PLAN §7.4).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the root;
    /// - the mapped ZIO error on a read / write failure.
    #[inline(never)]
    pub fn assemble_mos_root(&mut self, txg: Txg) -> OxideResult<BlkPtr> {
        // Seed the dir used-space bonuses with the pool's allocated space
        // (C `dp_mos_used_delta`) **before** the records are packed — the
        // seed rewrites the raw dnode records in place, and this pack carries
        // them into the C-visible array. Runs only for a B→A pool (the known
        // dir obj ids); the last pack of the create sequence sees the final
        // `used_space()`, so the durable bonus equals the pool's used space.
        if self.dir_used_seed.is_some() {
            self.seed_dir_used_space(txg)?;
        }
        let objects: Vec<(u64, u64)> = {
            let rec = self.sb.objset(MOS_OBJSET_ID).expect("MOS objset present");
            rec.objects.iter().map(|(k, v)| (*k, *v)).collect()
        };
        let max_objid = objects.iter().map(|(k, _)| *k).max().unwrap_or(0);

        // The RAW records (standalone staging / COW fresh-homes) packed this
        // pass, so we can free their working-copy allocations and converge the
        // registry to the array slots. In C the MOS dnode *lives* in the
        // array (no standalone staging), so a working copy is redundant once
        // packed: `dnode_sync_free` zeroes the in-array slot and the array is
        // the durable truth. Freeing the working copy here (not at
        // `free_object`) is what makes a create→write→free→destroy cycle
        // return the allocator to its pre-create baseline (K9 G3.2) — a
        // COW fresh-home (A→B) or a standalone (B→A) left in the registry
        // after its record is packed would otherwise leak one unit each.
        let mut raw_free: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        let mut raw_converge: Vec<(u64, usize, u64)> = Vec::new(); // (objid, block_idx, slot)

        // The dnode-array data-block size (the C meta-dnode's `dn_datablkszsec`
        // == 32 → 16 KiB; 32 dnode slots per block).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB
        let slots_per_block = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
                                                                       // Object 0 is in the `objset_phys_t`; the array still reserves its slot,
                                                                       // so objects 0..=max_objid need `ceil((max_objid+1)/32)` blocks.
        let n_blocks = (max_objid + 1).div_ceil(slots_per_block).max(1);

        // 1) The level-0 dnode-array block(s), child-before-parent. Each
        //    block packs the dnode records whose object id falls in its
        //    slot range. Offsets are reused across re-assemblies (K4):
        //    a re-pack at sync rewrites the same blocks, so a stale
        //    label's `ub_rootbp` stays valid and the cursor does not
        //    advance.
        let mut level0: Vec<BlkPtr> = Vec::with_capacity(n_blocks as usize);
        for i in 0..n_blocks {
            let mut block = vec![0u8; DNODE_ARRAY_BLK as usize];
            for (objid, offset) in &objects {
                let slot = *objid as usize;
                if (slot / slots_per_block as usize) as u64 == i {
                    let rec =
                        self.read_record_for_pack(MOS_OBJSET_ID, *objid, *offset, i as u64, txg)?;
                    let within = (slot % slots_per_block as usize) * DNODE_MIN_SIZE;
                    block[within..within + DNODE_MIN_SIZE].copy_from_slice(&rec);
                    // A RAW record (not yet a C-view) was just copied into the
                    // array: the array slot now owns the bytes, so remember the
                    // working copy for freeing + the slot for convergence below.
                    // C-view records (already in an array) are re-packed in
                    // place and must not be freed (the array block is their
                    // owner). COW'd working copies (`cow_homes` — the
                    // data-objset record-sync branch) are kept too: their
                    // fresh raw home is the registry's authoritative location
                    // and [`Objset::free_object`] returns it on object free —
                    // converging them would move the registry onto the shared
                    // array slot (a free would then miss its 512-byte charge
                    // or double-free the slot).
                    if !self.sb.c_views.contains_key(&(MOS_OBJSET_ID, *objid))
                        && !self.sb.cow_homes.contains(&(MOS_OBJSET_ID, *objid))
                    {
                        raw_free.insert(*offset);
                        raw_converge.push((
                            *objid,
                            i as usize,
                            (slot % slots_per_block as usize) as u64,
                        ));
                    }
                }
            }
            // C compresses the block **before** allocating its reservation
            // (`zio_write_compress`), so the reservation — and the DVA `asize` —
            // is the *stored* size (the alloc-unit-rounded compressed size),
            // not the logical block size; a block that does not reach the 12.5%
            // savings is stored uncompressed at its full size. Reserve (or
            // reuse) a block at exactly that stored size.
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            let prev = self.mos_array_offs.get(i as usize).copied();
            let res = match prev {
                // The reservation already holds the stored block: rewrite in
                // place (K4 — a stale label's `ub_rootbp` stays valid and the
                // cursor does not advance).
                Some(m) if m.asize >= stored => m,
                // The data re-sized the stored block: give the old reservation
                // back (only OX-owned ones are freeable — a C-owned reservation
                // lives in C's space map, freeing it would double-allocate) and
                // reserve a fresh one at the new stored size.
                Some(m) => {
                    if m.ours {
                        self.sb.free_block_replicas(&m.offs, m.asize)?;
                    }
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
                None => {
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
            };
            if (i as usize) < self.mos_array_offs.len() {
                self.mos_array_offs[i as usize] = res;
            } else {
                self.mos_array_offs.push(res);
            }
            // The leaf's `fill` is the number of live dnodes packed into it
            // (C `dbuf_write_ready` counts each `dn_type != OT_NONE` slot).
            // Object 0 (the meta-dnode) is never packed — it lives in the
            // `objset_phys_t` — and is not in the registry's `objects` map, so
            // the packed count is the live MOS-object count. `zdb` asserts the
            // root `fill` equals the walked object count (see below).
            let leaf_fill = objects
                .iter()
                .filter(|(objid, _)| (*objid as usize) / slots_per_block as usize == i as usize)
                .count() as u64;
            let mut lbp = self.write_mos_block(
                DNODE_ARRAY_BLK,
                res.offs,
                ot::DNODE,
                0,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, i),
                &block,
                txg,
            )?;
            lbp.fill = leaf_fill;
            level0.push(lbp);
        }
        // The array shrank (a dataset's max id was destroyed): give the
        // surplus blocks back to the allocator (each at the stored size it was
        // reserved at — only OX-owned ones are freeable; a C-owned reservation
        // stays in C's space map).
        let excess = self.mos_array_offs.len().saturating_sub(n_blocks as usize);
        if excess > 0 {
            for m in self.mos_array_offs.split_off(n_blocks as usize) {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize)?;
                }
            }
        }

        // A dnode-array block may have been re-allocated to a fresh offset
        // this pass (LZ4 shrank/grew the stored block past the prior
        // reservation — the `Some(m) =>` re-alloc branch above). Objects that
        // were *already* C-views (packed in a prior sync) keep their registry
        // slot and index, but their `c_views` entry still names the block's
        // **old — now freed —** blkptr. Refresh every C-view slot packed in a
        // block to the block's current blkptr so a later in-place C-view write
        // (a re-patched slot, the 16 KiB array block rewritten through the
        // ARC) lands on the live block, not a stale offset that the allocator
        // has since re-handed out (a free then clobbers a re-purposed
        // allocation — `Corrupt` on the next `Objset::open`). `cow_homes`
        // records are untouched: `cow_c_view` drops their `c_views` entry, so
        // this only refreshes live C-views, never a COW'd raw home.
        for (i, bp) in level0.iter().enumerate() {
            self.sb.refresh_c_view_block(MOS_OBJSET_ID, i as u64, *bp);
        }

        // Converge the RAW records to the array slots (the registry now names
        // the durable slot, and `c_views` names it for the ARC), then free the
        // working copies. Convergence first: a later write to the record takes
        // the COW branch (fresh home) instead of a raw write into a freed
        // offset. Freeing after convergence cannot double-free — the array
        // block (the slot's owner) is a distinct allocation.
        for (objid, block_idx, slot) in raw_converge {
            let bp = level0[block_idx];
            let base = bp.blk_dva[0].offset;
            self.sb
                .objset_mut(MOS_OBJSET_ID)
                .expect("MOS objset present")
                .objects
                .insert(objid, base + slot * DNODE_MIN_SIZE as u64);
            self.sb.c_views.insert((MOS_OBJSET_ID, objid), (bp, slot));
        }
        // Zero each raw working copy BEFORE returning it to the allocator
        // (C `dnode_sync_free`'s `memset(dn_phys, 0)`): a stale non-zero
        // `dn_type` left in a re-hand-out slot skips C's `dnode_sync`
        // first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
        // equal-level `dnode_increase_indirection` oops (NOTES §8.4).
        // A never-live Zbookmark keeps the zero-write out of any real
        // object's ARC buffer.
        let zero_zb = Zbookmark::from_parts(MOS_OBJSET_ID, u64::MAX, 0, 0);
        for off in raw_free {
            // A working copy at offset 0 is object 1's pre-convergence raw
            // record (the C-space group allocates from asize 0 up, so the
            // first dnode record lands there). It is a real allocation that
            // must be returned to the allocator, but the zero write is
            // skipped: a C-model pool must not write C-managed front space,
            // and the stale record bytes are inert (the registry converged
            // to the array slot, and any re-hand-out of the unit is written
            // before use).
            if off != 0 {
                self.write_plain_block(
                    DNODE_BYTES,
                    [(0, off + 1), (0, 0), (0, 0)],
                    ot::DNODE,
                    0,
                    zero_zb,
                    &[0u8; DNODE_BYTES as usize],
                    txg,
                )?;
            }
            self.sb.free_block(0, off, DNODE_BYTES)?;
        }

        // 2) The meta-dnode (object 0): type 10, interior shift 17, 16 KiB data.
        let mut meta = DnodePhys::zeroed();
        meta.dn_type = ot::DNODE;
        meta.dn_indblkshift = 17; // 128 KiB interior blocks (C `DN_MAX_INDBLKSHIFT`)
        meta.set_dblksz(DNODE_ARRAY_BLK); // 16 KiB data blocks
        meta.dn_maxblkid = n_blocks - 1;

        if n_blocks as usize <= DN_MAX_NBLKPTR {
            // One level: the dnode tail carries the level-0 blkptrs directly
            // (≤ `DN_MAX_NBLKPTR` == 3, matching C's `dn_blkptr[3]`).
            meta.dn_nlevels = 1;
            meta.dn_nblkptr = n_blocks as u8;
            for (i, bp) in level0.iter().enumerate() {
                meta.set_blkptr(i, *bp);
            }
            // Demoted past two levels: the interior block is surplus (give it
            // back at its stored size — only OX-owned ones are freeable).
            if let Some(m) = self.mos_ind_off.take() {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize)?;
                }
            }
        } else {
            // Two levels: one interior block holds the level-0 blkptrs (the C
            // `dn_nlevels == 2` case once the array outgrows the tail).
            const IND_BLK: u64 = 1 << 17; // 128 KiB
            let mut ind = vec![0u8; IND_BLK as usize];
            for (i, bp) in level0.iter().enumerate() {
                let raw = blkptr_raw_to_bytes(&bp.to_raw());
                let off = i * mem::size_of::<BlkPtrRaw>();
                ind[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
            }
            // C compresses the interior before reserving it too
            // (`zio_write_compress`): reserve/reuse at the stored size.
            let stored = lz4_stored_size(&ind).unwrap_or(ind.len()) as u64;
            let prev = self.mos_ind_off.take();
            let res = match prev {
                Some(m) if m.asize >= stored => m,
                Some(m) => {
                    if m.ours {
                        self.sb.free_block_replicas(&m.offs, m.asize)?;
                    }
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
                None => {
                    let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                    MosBlock {
                        offs,
                        asize: stored,
                        ours: true,
                    }
                }
            };
            self.mos_ind_off = Some(res);
            let mut ind_bp = self.write_mos_block(
                IND_BLK,
                res.offs,
                ot::DNODE,
                1,
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, 0),
                &ind,
                txg,
            )?;
            // The interior's `fill` is the sum of its children's fills (C
            // `dbuf_write_ready`): the level-0 live-dnode total it points at.
            ind_bp.fill = level0.iter().map(|b| b.fill).sum::<u64>();
            meta.dn_nlevels = 2;
            // C declares all three tail slots once the array outgrows the tail
            // (`dn_blkptr[3]`) even though only the first interior block holds
            // data at 128 KiB granularity — `img2_0.img` meta-dnode is
            // `nblk=3` with `interior[1]`/`[2]` holes.
            meta.dn_nblkptr = 3;
            meta.set_blkptr(0, ind_bp);
        }

        // The meta-dnode's `dn_used` is the physical space its data occupies:
        // every allocated block (the level-0 array blocks plus the level-1
        // interior block, when present) at its stored `asize`, times the
        // replica count — C `dn_used`, decode-verified against `img2_0.img`
        // (obj 1 → 3×(512+4096+4096)=0x6600; meta → 3×(4096+1024)=0x3c00).
        let meta_data: u64 = level0.iter().map(|bp| bp.blk_dva[0].asize).sum::<u64>()
            + self.mos_ind_off.as_ref().map(|m| m.asize).unwrap_or(0);
        meta.dn_used = meta_data * self.sb.mos_copies() as u64;

        // 3) The `objset_phys_t` (the root): the meta-dnode first, the rest
        //    zero. The reservation is reused across re-assemblies (K4, see the
        //    dnode-array reuse above) so the `ub_rootbp` a stale label carries
        //    stays valid. Composed into a heap buffer — a 4 KiB value local
        //    (or `to_bytes` temporary) overflows the kernel stack budget.
        let mut os_bytes = vec![0u8; OBJSET_PHYS_SIZE_V3];
        ObjsetPhys::set_meta_dnode_at(&mut os_bytes, &meta);
        ObjsetPhys::set_os_type_at(&mut os_bytes, 1); // DMU_OST_META — the MOS is a meta objset (not a dataset)
                                                      // C compresses the root before reserving it too (`zio_write_compress`):
                                                      // reserve/reuse at the stored size.
        let stored = lz4_stored_size(&os_bytes).unwrap_or(os_bytes.len()) as u64;
        let prev = self.mos_root_off.take();
        let res = match prev {
            Some(m) if m.asize >= stored => m,
            Some(m) => {
                if m.ours {
                    self.sb.free_block_replicas(&m.offs, m.asize)?;
                }
                let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                MosBlock {
                    offs,
                    asize: stored,
                    ours: true,
                }
            }
            None => {
                let offs = self.sb.alloc_block_replicas(stored, self.sb.mos_copies())?;
                MosBlock {
                    offs,
                    asize: stored,
                    ours: true,
                }
            }
        };
        self.mos_root_off = Some(res);
        // The root's `fill` is the sum of the meta-dnode's immediate
        // children's fills (C `dmu_objset_write_ready`): the level-0
        // leaf-fill total for a level-1 meta dnode, or the (equal) interior
        // total above for a level-2 one — i.e. the pool's live MOS object
        // count. `zdb` asserts this equals the walked object count.
        let root_fill: u64 = level0.iter().map(|b| b.fill).sum();
        let mut root_bp = self.write_mos_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            res.offs,
            ot::OBJSET,
            0,
            Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
            &os_bytes,
            txg,
        )?;
        root_bp.fill = root_fill;

        // The sync path's `ub_rootbp` refresh reads this (K4).
        self.last_mos_root = Some(root_bp);
        self.mos_dirty = false;
        Ok(root_bp)
    }

    /// Seed the root dir's and $MOS dir's used-space bonuses to the pool's
    /// allocated space — the C `dp_mos_used_delta` a healthy pool carries
    /// after `dsl_pool_sync`. A fresh pool writes `dd_used_bytes` = 0, and C's
    /// `dsl_dir_diduse_space_impl` (dsl_dir.c:1556) applies *signed* deltas to
    /// it with `ASSERT(used >= 0 || ddp->dd_used_bytes >= -used)` — stripped in
    /// release, so the first negative delta underflows the 0-seed into
    /// `0xFFFF…F` (`used=16.0E` / `available=0B`). Seeding to the real used
    /// space removes the underflow and makes `available = size - used` sane.
    /// Each dir's `dd_used_breakdown` is a single class carrying the whole
    /// `used` (so it sums to `dd_used_bytes`, C's `ZFS_DEBUG` assert): the
    /// root dir's class is `DD_USED_CHILD` (the $MOS child) and the $MOS dir's
    /// is `DD_USED_HEAD` (its own footprint) — the healthy-C-pool pattern
    /// (`zdb -dddd`: root dir `used` = head REFER + $MOS child; $MOS dir
    /// `used` = its footprint).
    pub(super) fn seed_dir_used_space(&mut self, txg: Txg) -> OxideResult<()> {
        let (root_dir, mos_dir) = self.dir_used_seed.expect("dir seed is set");
        let total = self.used_space();
        if total == 0 {
            return Ok(());
        }
        // Finding #3 (C `dp_mos_used_delta` + `dsl_dataset_block_born`): the
        // pool's space splits into the **data** (the datasets' data objsets —
        // the head datasets' `DD_USED_HEAD` class) and the **MOS** (the `$MOS`
        // child). The data share is the honest OX charge accumulated as the ZPL
        // blocks were written ([`Self::data_charge_total`]); the MOS share is
        // the remainder (the C `$MOS` dir *is* the MOS). A triplicated MOS
        // block reserves `copies` × its stored size, so `mos_used = copies ×
        // mos_comp` — the same `used = copies × comp` a C single-vdev pool
        // carries (`92160 = 3 × 30720`). (The C target's `comp` is
        // LZ4-derived and differs from OX's honest `psize`; that residual is
        // Finding #1.)
        let (data_used, data_comp, data_uncomp) = self.data_charge_total();
        let copies = self.sb.mos_copies().max(1) as u64;
        let mos_used = total.saturating_sub(data_used);
        let mos_comp = mos_used / copies;
        let mos_uncomp = mos_comp; // MOS blocks are all metadata (C `dsl_pool_mos_diduse_space` asserts `comp == uncomp`)

        // The root dir: the data (HEAD) + the MOS (CHILD). C `zdb -dddd`: root
        // dir `used` = head REFER + $MOS child.
        let mut root_bd = [0u64; DD_USED_NUM];
        root_bd[DD_USED_HEAD] = data_used;
        root_bd[DD_USED_CHILD] = mos_used;
        let root_used = data_used.saturating_add(mos_used);
        let root_comp = data_comp.saturating_add(mos_comp);
        let root_uncomp = data_uncomp.saturating_add(mos_uncomp);
        self.seed_dir_bonus(root_dir, root_used, root_comp, root_uncomp, root_bd, txg)?;

        // The `$MOS` dir: its own footprint, all under `DD_USED_HEAD` (no head
        // dataset — C charges MOS space straight to the $MOS dir's HEAD class).
        let mut mos_bd = [0u64; DD_USED_NUM];
        mos_bd[DD_USED_HEAD] = mos_used;
        self.seed_dir_bonus(mos_dir, mos_used, mos_comp, mos_uncomp, mos_bd, txg)?;

        // The root dataset's own charge (C `dsl_dataset_block_born`): its
        // referenced / compressed / uncompressed = the data, and a fresh
        // dataset's unique == its referenced (all its blocks are unique to the
        // head — no snapshots yet).
        self.seed_ds_bonus(
            self.root_dsobj,
            data_used,
            data_comp,
            data_uncomp,
            data_used,
            txg,
        )?;

        // Keep the in-memory mirror coherent (C `dp_map`) so `prop_used()` and
        // the final-pack re-read agree with the durable bonus.
        if let Some(ds) = self.datasets.get_mut(&self.root_dsobj) {
            ds.dd.dd_used_bytes = root_used;
            ds.dd.dd_compressed_bytes = root_comp;
            ds.dd.dd_uncompressed_bytes = root_uncomp;
            ds.dd.dd_flags |= DD_FLAG_USED_BREAKDOWN;
            ds.dd.dd_used_breakdown = root_bd;
            ds.ds.ds_referenced_bytes = data_used;
            ds.ds.ds_compressed_bytes = data_comp;
            ds.ds.ds_uncompressed_bytes = data_uncomp;
            ds.ds.ds_unique_bytes = data_used;
        }
        Ok(())
    }

    /// Read one MOS record's dnode (verifying its bonus holds exactly
    /// `bonus_size` bytes) for an in-place bonus rewrite. A corrupt
    /// `dn_bonuslen` (a bit-flip, a torn dnode write) is rejected — the
    /// `&dn.bonus()[..bonus_size]` slice or the `copy_from_slice` in the caller
    /// would otherwise panic (an out-of-bounds read or a length-mismatched
    /// write): a kernel oops on a storage path.
    pub(super) fn read_mos_dnode(
        &self,
        obj: u64,
        bonus_size: usize,
        txg: Txg,
    ) -> OxideResult<DnodePhys> {
        let offset = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .get(&obj)
            .copied()
            .ok_or(Error::Corrupt)?;
        // The record's array-block index (32 dnodes per 16 KiB block) for the
        // C-view ARC keying (`(MOS, 0, 0, block-index)`).
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        let record =
            self.read_record_for_pack(MOS_OBJSET_ID, obj, offset, obj / SLOTS_PER_BLOCK, txg)?;
        let dn = DnodePhys::from_bytes(&record);
        if dn.dn_bonuslen as usize != bonus_size {
            return Err(Error::Corrupt);
        }
        Ok(dn)
    }

    /// Write one MOS record's dnode back in place (no new space is allocated
    /// and the value is not invalidated), so the next [`Self::assemble_mos_root`]
    /// pack carries it into the C-visible dnode array. A **C-view** record (a
    /// slot in the packed array block) is rewritten through the ARC (the
    /// [`Self::wire_dataset_bp`] pattern): a raw write there would bypass the
    /// ARC cache, and the pack's `read_record_for_pack` would then re-pack the
    /// stale cached block, clobbering the rewritten bonus. The in-place write
    /// is legal while the block's stored (LZ4) size fits the reservation's
    /// charged units (C compresses before allocating — a grown write within the
    /// reserved units is what C re-writes in place); a write past the units
    /// COWs to a fresh raw home (the pack carries it with its size-safe
    /// reserve/reuse).
    pub(super) fn write_mos_dnode(
        &mut self,
        obj: u64,
        dn: &DnodePhys,
        txg: Txg,
    ) -> OxideResult<()> {
        let offset = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .get(&obj)
            .copied()
            .ok_or(Error::Corrupt)?;
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        if let Some((bp_arr, slot)) = self.sb.c_views.get(&(MOS_OBJSET_ID, obj)).copied() {
            let zb = Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, obj / SLOTS_PER_BLOCK);
            let mut block = self
                .arc
                .read(zb, &bp_arr, txg, &self.exec)
                .map_err(zio_err)?;
            let off = (slot as usize) * DNODE_MIN_SIZE;
            block.splice(off..off + DNODE_MIN_SIZE, dn.to_bytes().iter().copied());
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            // DRAID: the physical write of a `stored`-byte block spans
            // `psize_to_asize(stored)` bytes (whole rows), larger than `stored`.
            // Bound the **physical** footprint against the reserved rows, not
            // just the stored size — otherwise an in-place rewrite spills into
            // the next row and clobbers a live allocation there.
            if self.sb.psize_to_asize(stored) > bp_arr.blk_dva[0].asize {
                self.sb
                    .cow_c_view(MOS_OBJSET_ID, obj, &dn.to_bytes(), txg, &self.exec)?;
            } else {
                let final_bp = self
                    .arc
                    .write(zb, &bp_arr, &block, txg, &self.exec)
                    .map_err(zio_err)?;
                self.sb
                    .refresh_c_view_block(MOS_OBJSET_ID, obj / SLOTS_PER_BLOCK, *final_bp);
            }
        } else {
            self.write_dnode_record(offset, &dn.to_bytes(), txg)?;
        }
        Ok(())
    }

    /// Set one dir record's used-space bonus fields (the C `dp_mos_used_delta`
    /// seed): `used` / `comp` / `uncomp` and the `dd_used_breakdown` (summing
    /// to `used`, C's `ZFS_DEBUG` assert), preserving the record's other
    /// fields (the head / parent / child-map / props wiring from
    /// [`Self::create_with_config`]).
    pub(super) fn seed_dir_bonus(
        &mut self,
        dir_obj: u64,
        used: u64,
        comp: u64,
        uncomp: u64,
        breakdown: [u64; DD_USED_NUM],
        txg: Txg,
    ) -> OxideResult<()> {
        let mut dn = self.read_mos_dnode(dir_obj, DSL_DIR_PHYS_SIZE, txg)?;
        let bonuslen = dn.dn_bonuslen as usize;
        let mut dd = DslDirPhys::from_bytes(&dn.bonus()[..bonuslen]);
        dd.dd_used_bytes = used;
        dd.dd_compressed_bytes = comp;
        dd.dd_uncompressed_bytes = uncomp;
        dd.dd_flags |= DD_FLAG_USED_BREAKDOWN;
        dd.dd_used_breakdown = breakdown;
        dn.bonus_mut()[..bonuslen].copy_from_slice(&dd.to_bytes());
        self.write_mos_dnode(dir_obj, &dn, txg)
    }

    /// Set one dataset record's charge bonus fields (the C
    /// `dsl_dataset_block_born` seed): `ds_referenced` / `ds_compressed` /
    /// `ds_uncompressed` / `ds_unique`, preserving the record's other fields
    /// (the dir / snap-chain / guids wiring from [`Self::create_with_config`]).
    pub(super) fn seed_ds_bonus(
        &mut self,
        ds_obj: u64,
        referenced: u64,
        comp: u64,
        uncomp: u64,
        unique: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let mut dn = self.read_mos_dnode(ds_obj, DSL_DATASET_PHYS_SIZE, txg)?;
        let bonuslen = dn.dn_bonuslen as usize;
        let mut ds = DslDatasetPhys::from_bytes(&dn.bonus()[..bonuslen]);
        ds.ds_referenced_bytes = referenced;
        ds.ds_compressed_bytes = comp;
        ds.ds_uncompressed_bytes = uncomp;
        ds.ds_unique_bytes = unique;
        dn.bonus_mut()[..bonuslen].copy_from_slice(&ds.to_bytes());
        self.write_mos_dnode(ds_obj, &dn, txg)
    }

    /// Allocate + write the root dataset's data objset — the **golden ZPL
    /// tree** (C `dmu_objset_create_impl_dnstats` fresh-dataset shape, taken
    /// byte-for-byte from a C-created pool and re-pointed at this pool's
    /// fresh allocations, [`crate::dsl::zpl_fixture`]) — returning its root [`BlkPtr`].
    /// A fresh pool has a second, per-dataset objset (not just the MOS):
    /// an `objset_phys_t` with `os_type == 2` (DMU_OST_ZFS) and the 6-level
    /// meta-dnode tree holding the ZPL skeleton objects (obj 1 master node,
    /// objs 32..36 SA / unlinked / root-znode). Without the full tree a C
    /// `zfs list` / `zfs mount` reads the empty-meta objset and fails (the
    /// Defect #3 gate: the B→A `zfs mount` / I-O matrix).
    ///
    /// The blocks are written **plain** (`comp == 0`) — the C-legal form of
    /// a `compression=off` pool — with C's `fill` / `type` / `level` fields
    /// carried verbatim; the ARC path recomputes the fletcher4 digests over
    /// the (re-pointed) bytes. Crash-consistent order: the four bodies,
    /// then the two leaves, then the level blocks bottom-up (L1→L5), and
    /// the objset root **last** (referencing them all) at the recorded
    /// offset (K4), so a later re-assembly rewrites the root in place.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the ZPL tree;
    /// - the mapped ZIO error on a write failure.
    pub fn assemble_data_objset_root(&mut self, txg: Txg) -> OxideResult<BlkPtr> {
        let bp = self.write_data_objset_root_at(self.root_dsobj, None, txg)?;
        self.data_root_offs
            .insert(self.root_dsobj, bp.blk_dva[0].offset);
        Ok(bp)
    }

    /// Assemble `dsobj`'s data objset (the [`crate::dsl::zpl_fixture`] golden ZPL tree)
    /// at `offset`, returning the root [`BlkPtr`] (an `ot::OBJSET` level-0
    /// block, `fill == 6` — C's value for this tree).
    pub(super) fn write_data_objset_root_at(
        &mut self,
        dsobj: u64,
        offset: Option<u64>,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        use crate::dsl::zpl_fixture as z;

        // The four body blocks (no bps inside — written as-is).
        let b1 = self.zpl_block(dsobj, 1, z::OBJ1, ot::MASTER_NODE, 0, z::BODY_FILL, txg)?;
        let b35 = self.zpl_block(
            dsobj,
            2,
            z::OBJ35,
            ot::SA_ATTR_REGISTRATION,
            0,
            z::BODY_FILL,
            txg,
        )?;
        let b36a = self.zpl_block(
            dsobj,
            3,
            z::OBJ36_0,
            ot::SA_ATTR_LAYOUTS,
            0,
            z::BODY_FILL,
            txg,
        )?;
        let b36b = self.zpl_block(
            dsobj,
            4,
            z::OBJ36_1,
            ot::SA_ATTR_LAYOUTS,
            0,
            z::BODY_FILL,
            txg,
        )?;

        // The two leaves (re-point their dnode slot bps; the embedded
        // payloads of objs 32/33/34 travel verbatim in the leaf bytes).
        let mut l0a = z::L0A.to_vec();
        zpl_patch_bp(&mut l0a, z::L0A_OBJ1_SLOT0, &b1);
        let bl0a = self.zpl_block(dsobj, 5, &l0a, ot::DNODE, 0, z::L0A_FILL, txg)?;

        let mut l0b = z::L0B.to_vec();
        zpl_patch_bp(&mut l0b, z::L0B_OBJ35_SLOT0, &b35);
        zpl_patch_bp(&mut l0b, z::L0B_OBJ36_SLOT0, &b36a);
        zpl_patch_bp(&mut l0b, z::L0B_OBJ36_SLOT1, &b36b);
        let bl0b = self.zpl_block(dsobj, 6, &l0b, ot::DNODE, 0, z::L0B_FILL, txg)?;

        // The level blocks bottom-up (re-point slot 0 / slots 0-1).
        let mut l1 = z::L1.to_vec();
        zpl_patch_bp(&mut l1, 0, &bl0a);
        zpl_patch_bp(&mut l1, BP_SIZE, &bl0b);
        let bl1 = self.zpl_block(dsobj, 7, &l1, ot::DNODE, 1, z::LEVEL_FILL, txg)?;

        let mut l2 = z::L2.to_vec();
        zpl_patch_bp(&mut l2, 0, &bl1);
        let bl2 = self.zpl_block(dsobj, 8, &l2, ot::DNODE, 2, z::LEVEL_FILL, txg)?;

        let mut l3 = z::L3.to_vec();
        zpl_patch_bp(&mut l3, 0, &bl2);
        let bl3 = self.zpl_block(dsobj, 9, &l3, ot::DNODE, 3, z::LEVEL_FILL, txg)?;

        let mut l4 = z::L4.to_vec();
        zpl_patch_bp(&mut l4, 0, &bl3);
        let bl4 = self.zpl_block(dsobj, 10, &l4, ot::DNODE, 4, z::LEVEL_FILL, txg)?;

        let mut l5 = z::L5.to_vec();
        zpl_patch_bp(&mut l5, 0, &bl4);
        let bl5 = self.zpl_block(dsobj, 11, &l5, ot::DNODE, 5, z::LEVEL_FILL, txg)?;

        // The objset root last (in place on re-assembly): re-point the
        // meta-dnode's slot 0 at L5. C compresses **before** allocating, so a
        // fresh root is reserved at its LZ4-stored size (the free path reads
        // back the persisted stored `asize`); an in-place re-assembly reuses
        // the recorded offset (Finding #1).
        let mut root = z::ROOT.to_vec();
        zpl_patch_bp(&mut root, z::ROOT_META_SLOT0, &bl5);
        let root_off = match offset {
            Some(o) => o,
            None => {
                let stored =
                    crate::compress::lz4_stored_size(&root).unwrap_or(OBJSET_PHYS_SIZE_V3) as u64;
                let (_, o) = self.sb.alloc_block(stored)?;
                o
            }
        };
        // The objset root is a metadata block (C `dmu_write_policy` / `ismd`)
        // ⇒ **LZ4** even on a `compression=off` pool (Finding #1) — the same
        // writer as the tree's level / leaf / body blocks.
        let zb = Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0);
        let mut bp = self.write_arc_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            [(0, root_off + 1), (0, 0), (0, 0)],
            ot::OBJSET,
            0,
            zb,
            &root,
            ZioCompress::Lz4,
            txg,
        )?;
        bp.fill = z::ROOT_FILL;
        // Finding #3: the objset root is part of the dataset's data (charge it
        // like the tree blocks it references).
        self.charge_data_block(dsobj, &bp);
        Ok(bp)
    }

    /// Allocate + write one block of the golden ZPL tree, returning the block
    /// pointer that references it (C's `fill` carried verbatim; the ARC path
    /// fills the digest). C `dmu_write_policy` (`ismd`: the tree's blocks are
    /// all metadata types) ⇒ **LZ4** even on a `compression=off` pool
    /// (Finding #1) — the same writer the MOS blocks use, resolved to the
    /// C-exact `lz4_stored_size` (genuinely incompressible blocks fall back to
    /// OFF, exactly as C does).
    pub(super) fn zpl_block(
        &mut self,
        dsobj: u64,
        slot: u64,
        data: &[u8],
        type_: u8,
        level: u8,
        fill: u64,
        txg: Txg,
    ) -> OxideResult<Box<BlkPtr>> {
        // C compresses **before** allocating (`zio_write_compress`): the
        // reservation is the LZ4-stored size (or the logical size when the
        // block is incompressible → OFF), **not** the logical size — the free
        // path reads back the persisted stored `asize`, so over-reserving the
        // compression savings would leak them on free (Finding #1).
        let stored = crate::compress::lz4_stored_size(data).unwrap_or(data.len()) as u64;
        let (_, off) = self.sb.alloc_block(stored)?;
        // The data objset's id is the dataset's dnode id in the MOS (C
        // `dp_map` key) — the ARC key space of its blocks (unique per
        // (dataset, slot)).
        let zb = Zbookmark::from_parts(dsobj, slot, 0, 0);
        // Boxed (M3 kernel-stack budget): the caller keeps every one of the
        // tree's block pointers live at once — by value that is 216 B each of
        // its frame on the create / open path.
        let mut bp = Box::new(self.write_arc_block(
            data.len() as u64,
            [(0, off + 1), (0, 0), (0, 0)],
            type_,
            level,
            zb,
            data,
            ZioCompress::Lz4,
            txg,
        )?);
        bp.fill = fill;
        // Finding #3: charge this data block (C `dsl_dataset_block_born`).
        self.charge_data_block(dsobj, &bp);
        Ok(bp)
    }

    /// Allocate (or reuse the recorded offset of) `dsobj`'s data-objset
    /// root and point `ds.ds_bp` at it (K4): a C-visible child dataset
    /// must carry a real `ds_bp` — a C `zfs list` aborts on the zero one a
    /// freshly created [`Self::create_dataset_new`] leaves behind. The
    /// commit order is the crash-consistent one: the objset root block,
    /// then the dataset dnode record referencing it, then (at sync) the MOS
    /// dnode array that packs that record.
    ///
    /// The pool's `$ORIGIN` origin datasets are **refused** (O1): C's own
    /// pools carry them with a HOLE `ds_bp` (empty datasets), and wiring
    /// them makes a C `zfs create` COW the origin's chain and oops in
    /// `dbuf_write` (`module/zfs/dbuf.c:5411`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `dsobj` is one of the pool's `$ORIGIN`
    ///   origin datasets (its `ds_bp` must stay a HOLE);
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the root;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_dataset_data_root(&mut self, dsobj: u64, txg: Txg) -> OxideResult<BlkPtr> {
        if self.origin_datasets.contains(&dsobj) {
            return Err(Error::InvalidArgument);
        }
        let recorded = self.data_root_offs.get(&dsobj).copied();
        let bp = self.write_data_objset_root_at(dsobj, recorded, txg)?;
        self.data_root_offs.insert(dsobj, bp.blk_dva[0].offset);
        self.wire_dataset_bp(dsobj, txg, bp)?;
        Ok(bp)
    }

    /// Point the root dataset's (obj 15) `ds_bp` at the data-objset root `bp`
    /// (C `dsl_dataset_create_sync_dd`'s `ds->ds_bp`) — the root's case of
    /// [`Self::wire_dataset_bp`]. Call **before** [`Self::assemble_mos_root`]
    /// so the patched bonus is the one packed into the MOS dnode array C
    /// reads.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the root dataset's dnode record is missing;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_root_dataset_bp(&mut self, txg: Txg, bp: BlkPtr) -> OxideResult<()> {
        self.wire_dataset_bp(self.root_dsobj, txg, bp)
    }

    /// Point `dsobj`'s `ds_bp` at the data-objset root `bp` (C
    /// `dsl_dataset_create_sync_dd`'s `ds->ds_bp`) by rewriting the
    /// dataset's dnode-record bonus on the vdev — so a C `zpool import` +
    /// `dmu_objset_hold(…)`` finds the per-dataset objset instead of a zero
    /// one. Call **before** [`Self::assemble_mos_root`] so the patched
    /// record is the one packed into the MOS dnode array C reads.
    ///
    /// A **C-view** record (an A→B imported pool — the record is a slot in
    /// the packed, possibly LZ4-compressed MOS dnode array) is rewritten
    /// **in place** through the ARC (G3.2): the array block is read
    /// (decompress + verify), the 512-byte slot is patched, and the whole
    /// block is written back under the same blkptr — while the block's
    /// stored (LZ4) size still fits the reservation's charged units (C
    /// compresses before allocating, so a C-owned reservation is sized for
    /// the then-stored size; the reservation occupies whole allocation
    /// units, so a grown write within those units is legal — C re-writes in
    /// place exactly there). No allocation happens in that common case, so a
    /// sync pass cannot oscillate (a COW-to-fresh would allocate after the
    /// space-map pass, changing the map's encoding every pass), and the slot
    /// is already where the next [`Self::assemble_mos_root`] packs from.
    /// `c_views` keeps the same slot with the **final** blkptr (fresh
    /// checksum), so a later cache-miss read verifies. A raw record is
    /// written in place at its registry offset. Either way the pool
    /// superblock state changed, hence `mos_dirty`.
    ///
    /// Only when the stored size outgrows **the reserved units themselves**
    /// would the write spill into adjacent live space (clobbering a
    /// separately allocated record); in that case the rewrite COWs the
    /// record to a fresh raw home (one allocation, kept by the re-pack's
    /// converge+free — `cow_homes`), and the re-pack carries it into the
    /// array with its size-safe reserve/reuse growth path.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the dataset's dnode record is missing;
    /// - the mapped ZIO error on a read / write failure.
    pub fn wire_dataset_bp(&mut self, dsobj: u64, txg: Txg, bp: BlkPtr) -> OxideResult<()> {
        let ds_offset = self
            .sb
            .objset(MOS_OBJSET_ID)
            .expect("MOS objset present")
            .objects
            .get(&dsobj)
            .copied()
            .ok_or(Error::Corrupt)?;
        // The record's array-block index (32 dnodes per 16 KiB block) for
        // the C-view ARC keying (`(MOS, 0, 0, block-index)`).
        const SLOTS_PER_BLOCK: u64 = (1 << 14) / DNODE_MIN_SIZE as u64;
        let record = self.read_record_for_pack(
            MOS_OBJSET_ID,
            dsobj,
            ds_offset,
            dsobj / SLOTS_PER_BLOCK,
            txg,
        )?;
        let mut dn = DnodePhys::from_bytes(&record);
        let mut ds = DslDatasetPhys::from_bytes(dn.bonus());
        ds.ds_bp = bp.to_raw();
        dn.bonus_mut().copy_from_slice(&ds.to_bytes());
        if let Some((bp_arr, slot)) = self.sb.c_views.get(&(MOS_OBJSET_ID, dsobj)).copied() {
            // In-place slot rewrite through the ARC (see above): read the
            // array block, patch the 512-byte slot, write the whole block
            // back under the same blkptr — the cache entry is refreshed in
            // place, so the rewrite stays coherent with `c_views` (the
            // final blkptr carries the fresh checksum). The in-place write
            // is legal while the block's stored (LZ4) size fits the
            // reservation's charged units (C compresses before allocating —
            // a grown write within the reserved units is what C re-writes in
            // place); only a write past the units itself would spill into
            // adjacent live space, and then the record COWs to a fresh raw
            // home (the pack carries it with its size-safe reserve/reuse).
            let zb = Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, dsobj / SLOTS_PER_BLOCK);
            let mut block = self
                .arc
                .read(zb, &bp_arr, txg, &self.exec)
                .map_err(zio_err)?;
            let off = (slot as usize) * DNODE_MIN_SIZE;
            block.splice(off..off + DNODE_MIN_SIZE, dn.to_bytes().iter().copied());
            let stored = lz4_stored_size(&block).unwrap_or(block.len()) as u64;
            // DRAID: bound the **physical** row footprint of the write
            // (`psize_to_asize(stored)`) against the reserved rows — not just
            // the stored size — or the in-place rewrite spills into the next
            // row and clobbers a live allocation there.
            if self.sb.psize_to_asize(stored) > bp_arr.blk_dva[0].asize {
                self.sb
                    .cow_c_view(MOS_OBJSET_ID, dsobj, &dn.to_bytes(), txg, &self.exec)?;
            } else {
                let final_bp = self
                    .arc
                    .write(zb, &bp_arr, &block, txg, &self.exec)
                    .map_err(zio_err)?;
                self.sb
                    .refresh_c_view_block(MOS_OBJSET_ID, dsobj / SLOTS_PER_BLOCK, *final_bp);
            }
        } else {
            self.write_dnode_record(ds_offset, &dn.to_bytes(), txg)?;
        }
        // The packed C-MOS is stale (the record changed after the last
        // pack) — it must be re-packed before it is referenced.
        self.mos_dirty = true;
        // Keep the in-memory mirror coherent (C `dp_map`).
        if let Some(ds_rec) = self.datasets.get_mut(&dsobj) {
            ds_rec.ds.ds_bp = bp.to_raw();
        }
        Ok(())
    }

    /// Re-pack `dsobj`'s data objset into the C-visible dnode array (the
    /// per-dataset mirror of [`Self::assemble_mos_root`], K9 G3.1): the
    /// level-0 array blocks are re-packed (C-view records read through the
    /// ARC, rewritten records from their raw homes — [`Self::read_record_
    /// for_pack`]), the interior chain is re-pointed **bottom-up** (level 1
    /// first, then each level carrying its single child's fresh blkptr — a
    /// rewrite below invalidates the parent's old one), and the
    /// `objset_phys_t` is rewritten with the refreshed meta-dnode (its other
    /// fields — `os_type`, `os_flags`, the ZIL header — preserved from C).
    ///
    /// Offsets recorded at [`Self::open_dataset_objset`] are reused in place
    /// where C reserved full blocks (the g9 guard); a smaller (compressed)
    /// reservation is allocated fresh, and every level above a fresh block
    /// is rewritten to carry the new blkptrs. A fresh **root** also re-wires
    /// the MOS record's `ds_bp` ([`Self::wire_dataset_bp`]) and marks the
    /// MOS dirty (the packed MOS array must carry the new `ds_bp`).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the dataset's objset record / recorded
    ///   offsets / current root are missing or unreadable;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for a fresh block;
    /// - [`Error::NotSupported`] — the array outgrew the single-chain
    ///   interior's capacity;
    /// - the mapped ZIO error on a read / write failure.
    pub fn assemble_data_root(&mut self, dsobj: u64, txg: Txg) -> OxideResult<BlkPtr> {
        let used = self
            .sb
            .objset(dsobj)
            .expect("the dataset's objset record")
            .used;
        let objects: Vec<(u64, u64)> = {
            let rec = self.sb.objset(dsobj).expect("the dataset's objset record");
            rec.objects.iter().map(|(k, v)| (*k, *v)).collect()
        };
        let max_objid = objects.iter().map(|(k, _)| *k).max().unwrap_or(0);

        // The dnode-array data-block size (the C meta-dnode's
        // `dn_datablkszsec == 32` → 16 KiB; 32 dnode slots per block).
        const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB
        let slots_per_block = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
                                                                       // Object 0 is in the `objset_phys_t`; the array still reserves its
                                                                       // slot, so objects 0..=max_objid need `ceil((max_objid+1)/32)`
                                                                       // blocks.
        let n_blocks = (max_objid + 1).div_ceil(slots_per_block).max(1);

        let mut offs = self.data_offs.get(&dsobj).ok_or(Error::Corrupt)?.clone();
        let ind_size = 1u64 << offs.indblkshift;
        if offs.nlevels == 1 {
            if n_blocks as usize > DN_MAX_NBLKPTR {
                return Err(Error::NotSupported);
            }
        } else if (n_blocks as u64) * mem::size_of::<BlkPtrRaw>() as u64 > ind_size {
            return Err(Error::NotSupported);
        }

        // The RAW records (standalone staging / COW fresh-homes) packed this
        // pass, so we can free their working-copy allocations and converge
        // the registry to the array slots — the data-objset mirror of
        // [`Self::assemble_mos_root`]'s converge+free (K9 G3.2). COW'd
        // working copies (`cow_homes`) are **kept**: their fresh raw home is
        // the registry's authoritative location and
        // [`Objset::free_object`] returns it on object free — converging
        // them would move the registry onto the shared array slot, whose
        // bytes the array block owns (a free would then miss its 512-byte
        // charge or double-free the slot).
        let mut raw_free: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        let mut raw_converge: Vec<(u64, usize, u64)> = Vec::new(); // (objid, block_idx, slot)

        // 1) The level-0 dnode-array block(s), child-before-parent. Each
        //    block packs the dnode records whose object id falls in its
        //    slot range; offsets are reused in place where recorded (K4).
        let mut level0: Vec<BlkPtr> = Vec::with_capacity(n_blocks as usize);
        for i in 0..n_blocks {
            let (_, off) = match offs.level0.get(i as usize).copied().flatten() {
                Some(o) => (0, o),
                None => self.sb.alloc_block(DNODE_ARRAY_BLK)?,
            };
            if (i as usize) < offs.level0.len() {
                offs.level0[i as usize] = Some(off);
            } else {
                offs.level0.push(Some(off));
            }
            let mut block = vec![0u8; DNODE_ARRAY_BLK as usize];
            for (objid, offset) in &objects {
                let slot = *objid as usize;
                if (slot / slots_per_block as usize) as u64 == i {
                    let rec = self.read_record_for_pack(dsobj, *objid, *offset, i as u64, txg)?;
                    let within = (slot % slots_per_block as usize) * DNODE_MIN_SIZE;
                    block[within..within + DNODE_MIN_SIZE].copy_from_slice(&rec);
                    // A RAW record (not yet a C-view) was just copied into
                    // the array: the array slot now owns the bytes, so
                    // remember the working copy for freeing + the slot for
                    // convergence below. C-view records (already in an
                    // array) are re-packed in place and must not be freed
                    // (the array block is their owner); COW'd working
                    // copies are kept (see above).
                    if !self.sb.c_views.contains_key(&(dsobj, *objid))
                        && !self.sb.cow_homes.contains(&(dsobj, *objid))
                    {
                        raw_free.insert(*offset);
                        raw_converge.push((
                            *objid,
                            i as usize,
                            (slot % slots_per_block as usize) as u64,
                        ));
                    }
                }
            }
            // The leaf's `fill` is the number of live dnodes packed into it
            // (C `dmu_objset_write_ready` sums the leaf fills into the root
            // `fill`, and `zdb` asserts that root fill equals the walked
            // object count). Object 0 is never packed — it lives in the
            // `objset_phys_t` — so the packed count is the live count.
            let leaf_fill = objects
                .iter()
                .filter(|(objid, _)| (*objid as usize) / slots_per_block as usize == i as usize)
                .count() as u64;
            let mut lbp = self.write_plain_block(
                DNODE_ARRAY_BLK,
                [(0, off + 1), (0, 0), (0, 0)],
                ot::DNODE,
                0,
                Zbookmark::from_parts(dsobj, 0, 0, i),
                &block,
                txg,
            )?;
            lbp.fill = leaf_fill;
            level0.push(lbp);
        }
        // The array shrank (objects destroyed past the old `dn_maxblkid`):
        // give the surplus blocks back to the allocator.
        let excess = offs.level0.len().saturating_sub(n_blocks as usize);
        if excess > 0 {
            for off in offs.level0.split_off(n_blocks as usize) {
                if let Some(o) = off {
                    self.sb.free_block(0, o, DNODE_ARRAY_BLK)?;
                    // The reservation was also recorded at import — drop it
                    // from the charged list, or the destroy's free would
                    // return it twice.
                    offs.charged.retain(|(co, _)| *co != o);
                }
            }
        }

        // A dnode-array block may have been re-allocated to a fresh offset
        // this pass (the g9 guard — C's reservation is too small for a
        // 16 KiB in-place rewrite — or a level-0 hole at import). Objects
        // that were *already* C-views (packed in a prior sync) keep their
        // registry slot and index, but their `c_views` entry still names the
        // block's **old** blkptr. Refresh every C-view slot packed in a
        // block to the block's current blkptr so reads land on the live
        // block: the ARC keys buffers by bookmark, so a stale sibling c_view
        // re-caching the old block's bytes under the shared bookmark would
        // return zero slots (and `Corrupt`) for objects converged onto the
        // fresh one. `cow_homes` records are untouched: `cow_c_view` drops
        // their `c_views` entry, so this only refreshes live C-views, never
        // a COW'd raw home. (The [`Self::assemble_mos_root`] twin does the
        // same after its level-0 loop.)
        for (i, bp) in level0.iter().enumerate() {
            self.sb.refresh_c_view_block(dsobj, i as u64, *bp);
        }

        // Converge the RAW records to the array slots (the registry now
        // names the durable slot, and `c_views` names it for the ARC),
        // then free the working copies. Convergence first: a later write
        // to the record takes the in-place / COW branch instead of a raw
        // write into a freed offset. Freeing after convergence cannot
        // double-free — the array block (the slot's owner) is a distinct
        // allocation.
        for (objid, block_idx, slot) in raw_converge {
            let bp = level0[block_idx];
            let base = bp.blk_dva[0].offset;
            self.sb
                .objset_mut(dsobj)
                .expect("the dataset's objset record")
                .objects
                .insert(objid, base + slot * DNODE_MIN_SIZE as u64);
            self.sb.c_views.insert((dsobj, objid), (bp, slot));
        }
        // Zero each raw working copy BEFORE returning it to the allocator
        // (C `dnode_sync_free`'s `memset(dn_phys, 0)`): a stale non-zero
        // `dn_type` left in a re-hand-out slot skips C's `dnode_sync`
        // first-alloc reset (`dn_type == DMU_OT_NONE`) and trips the
        // equal-level `dnode_increase_indirection` oops (NOTES §8.4).
        let zero_zb = Zbookmark::from_parts(dsobj, u64::MAX, 0, 0);
        for off in raw_free {
            // A working copy at offset 0 is the objset's first dnode record
            // (the C-space group allocates from asize 0 up). Return it to
            // the allocator, but skip the zero write (C-managed front space;
            // the stale bytes are inert — see the MOS `assemble_mos_root`
            // twin).
            if off != 0 {
                self.write_plain_block(
                    DNODE_BYTES,
                    [(0, off + 1), (0, 0), (0, 0)],
                    ot::DNODE,
                    0,
                    zero_zb,
                    &[0u8; DNODE_BYTES as usize],
                    txg,
                )?;
            }
            self.sb.free_block(0, off, DNODE_BYTES)?;
        }

        // 2) The meta-dnode chain, bottom-up: level 1 re-points at the
        //    (new) level-0 blkptrs; each level above carries the single
        //    child blkptr (the chain shape). Each rewrite reuses the
        //    recorded offset in place, else allocates fresh. A
        //    `dn_nlevels == 1` dnode has no interior — its tail carries the
        //    level-0 blkptrs directly (handled in step 3).
        let top_bp = if offs.nlevels > 1 {
            let mut top = level0.clone();
            // Each interior block's `fill` is the sum of its children's fills
            // (C `dmu_objset_write_ready`); the single chain carries the
            // level-0 live-dnode total up to the top block.
            let mut top_bp = self.write_data_interior(
                dsobj,
                &mut offs,
                1,
                &top,
                top.iter().map(|b| b.fill).sum::<u64>(),
                ind_size,
                txg,
            )?;
            for lvl in 2..offs.nlevels {
                top = alloc::vec![top_bp];
                top_bp = self.write_data_interior(
                    dsobj,
                    &mut offs,
                    lvl as u64,
                    &top,
                    top_bp.fill,
                    ind_size,
                    txg,
                )?;
            }
            top_bp
        } else {
            BlkPtr::ZERO
        };

        // 3) The `objset_phys_t` (the root): re-read the current one
        //    (preserving its non-meta-dnode fields), refresh the
        //    meta-dnode's bps / accounting, and rewrite it at the recorded
        //    offset (fresh if C's reservation was too small — the g9 guard).
        //
        // The re-read must verify under the checksum the block was last
        // written with — the one the dataset's current `ds_bp` carries
        // (C `arc_read` verifies the block pointer's digest). A zero blkptr
        // verifies the computed digest against the zero digest and fails
        // `BadChecksum` on **every** ARC miss: the root was then only
        // "readable" while the same-process `open_dataset_objset` cache
        // entry survived, and a large write (enough ARC pressure to evict
        // the 4 KiB root buffer) turned the commit into a spurious
        // `Corrupt`. Reading under `ds_bp` also serves the fresh-offset
        // case (C's reservation too small to rewrite in place): the old —
        // possibly LZ4-compressed — block still holds the non-meta fields
        // to preserve, while a fresh allocation holds unallocated space.
        let (root_off, root_fresh) = match offs.root {
            Some(o) => (o, false),
            None => {
                let (_, o) = self.sb.alloc_block(OBJSET_PHYS_SIZE_V3 as u64)?;
                (o, true)
            }
        };
        let cur_bp = BlkPtr::from_raw(self.datasets.get(&dsobj).ok_or(Error::Corrupt)?.ds.ds_bp);
        if cur_bp.is_hole() {
            return Err(Error::Corrupt);
        }
        let root_bytes = self
            .arc
            .read(
                Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
                &cur_bp,
                txg,
                &self.exec,
            )
            .map_err(zio_err)?;
        if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
            return Err(Error::Corrupt);
        }
        let mut os_phys_bytes = root_bytes;
        let mut meta = ObjsetPhys::meta_dnode_at(&os_phys_bytes);
        meta.dn_maxblkid = n_blocks - 1;
        meta.dn_used = used;
        if offs.nlevels == 1 {
            meta.dn_nblkptr = n_blocks as u8;
            for (i, bp) in level0.iter().enumerate() {
                meta.set_blkptr(i, *bp);
            }
        } else {
            meta.set_blkptr(0, top_bp);
        }
        ObjsetPhys::set_meta_dnode_at(&mut os_phys_bytes, &meta);
        // The root's `fill` is the sum of its immediate children's fills (C
        // `dmu_objset_write_ready`): the level-0 leaf-fill total for a
        // level-1 meta dnode, or the (equal) top interior block's total
        // above — i.e. the dataset's live object count. `zdb` asserts this
        // equals the walked object count, and `dsl_dataset_space` reads it
        // back as the "used objects" count.
        let root_fill: u64 = if offs.nlevels == 1 {
            level0.iter().map(|b| b.fill).sum()
        } else {
            top_bp.fill
        };
        let mut root_bp = self.write_plain_block(
            OBJSET_PHYS_SIZE_V3 as u64,
            [(0, root_off + 1), (0, 0), (0, 0)],
            ot::OBJSET,
            0,
            Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
            &os_phys_bytes,
            txg,
        )?;
        root_bp.fill = root_fill;

        // 4) The recorded state (the in-place intent). The root was
        //    **re-written** (in place or fresh) with a fresh checksum, so the
        //    MOS record's `ds_bp` must carry the new blkptr — the packed C
        //    array still carries the old one, which would fail the re-import's
        //    checksum verify (the A→B→A→B roundtrip's checksum gate).
        //    A fresh root additionally records its new offset.
        offs.root = Some(root_off);
        self.data_offs.insert(dsobj, offs);
        // The sharing siblings' old root identity — captured before the
        // head's re-wire below replaces the head's own `ds_bp`.
        let old_root_dva = self
            .datasets
            .get(&dsobj)
            .ok_or(Error::Corrupt)?
            .ds
            .ds_bp
            .blk_dva[0];
        self.wire_dataset_bp(dsobj, txg, root_bp)?;
        // 4b) Sibling datasets sharing this data objset — the head's
        //     snapshots (C copies the origin's `ds_bp` at creation,
        //     dsl_dataset.c:1226 — and keeps the old chain alive for them
        //     by COW, never re-wiring them). This re-pack re-wrote the
        //     chain's blocks **in place** (the K4 in-place intent), so a
        //     sharing `ds_bp` now names an overwritten block: opening the
        //     snapshot's objset verifies its root against the stale
        //     checksum and fails `Corrupt` (X02-A). Re-point every sharing
        //     dataset (a non-HOLE `ds_bp` on the same identity DVA) to the
        //     new root — oxide's superset-base semantics: the snapshot's
        //     send walks the current chain, carrying the snapshot's BEGIN
        //     identity — and drop its in-memory records, which still name
        //     the old (now-overwritten) blocks (the next open rebuilds
        //     them from the new root).
        let sharing: alloc::vec::Vec<u64> = self
            .datasets
            .iter()
            .filter(|(id, rec)| {
                **id != dsobj
                    && !rec.ds.ds_bp.blk_dva[0].is_empty()
                    && rec.ds.ds_bp.blk_dva[0] == old_root_dva
            })
            .map(|(id, _)| *id)
            .collect();
        for other in sharing {
            self.wire_dataset_bp(other, txg, root_bp)?;
            self.sb.objsets.remove(&other);
            self.sb.c_views.retain(|(os_id, _), _| *os_id != other);
            self.sb.cow_homes.retain(|(os_id, _)| *os_id != other);
            self.data_offs.remove(&other);
        }
        self.mos_dirty = true;
        if root_fresh {
            self.data_root_offs.insert(dsobj, root_off);
        }
        self.data_dirty.remove(&dsobj);
        Ok(root_bp)
    }

    /// Re-write one interior (level `lvl` ≥ 1) block of `dsobj`'s
    /// data-objset chain — `child_bps` at the head, the rest holes — at the
    /// recorded offset (in place) or a fresh allocation: the
    /// child-before-parent step of [`Self::assemble_data_root`]. The
    /// bookmark keying `(dsobj, 0, lvl, 0)` matches [`c_data_objset`]'s
    /// reader.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a level past the recorded chain;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small;
    /// - the mapped ZIO error on a write failure.
    pub(super) fn write_data_interior(
        &mut self,
        dsobj: u64,
        offs: &mut DataObjsetOffs,
        lvl: u64,
        child_bps: &[BlkPtr],
        fill: u64,
        ind_size: u64,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        if (lvl as usize) > offs.interior.len() {
            return Err(Error::Corrupt);
        }
        let (_, off) = match offs.interior[(lvl as usize) - 1] {
            Some(o) => (0, o),
            None => self.sb.alloc_block(ind_size)?,
        };
        offs.interior[(lvl as usize) - 1] = Some(off);
        let mut block = vec![0u8; ind_size as usize];
        let bp_raw_len = mem::size_of::<BlkPtrRaw>();
        for (i, bp) in child_bps.iter().enumerate() {
            let raw = blkptr_raw_to_bytes(&bp.to_raw());
            let off8 = i * bp_raw_len;
            block[off8..off8 + bp_raw_len].copy_from_slice(&raw);
        }
        let mut bp = self.write_plain_block(
            ind_size,
            [(0, off + 1), (0, 0), (0, 0)],
            ot::DNODE,
            lvl as u8,
            Zbookmark::from_parts(dsobj, 0, lvl, 0),
            &block,
            txg,
        )?;
        bp.fill = fill;
        Ok(bp)
    }

    /// Read one dnode record for the MOS / per-dataset array pack. A
    /// **C-view** record (an A→B imported C pool — the record is a slot in a
    /// packed, possibly LZ4-compressed dnode-array block, named by
    /// [`DmuSuperblock::c_views`]) must be read through the ARC (decompress +
    /// checksum-verify) and sliced out: a raw 512-byte read there would
    /// capture the block's *compressed payload*, not the record. A **raw**
    /// record (B→A / legacy — a standalone 512-byte allocation, or a C-view
    /// record just rewritten to one by [`crate::dmu::Objset::write`]) is
    /// read verbatim. The bookmark matches the reader/writer keying
    /// (`(os_id, 0, 0, block-index)`, with `os_id` = MOS or the dataset).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a truncated array block;
    /// - the mapped ZIO error on a read failure.
    pub(super) fn read_record_for_pack(
        &self,
        os_id: u64,
        objid: u64,
        offset: u64,
        block_index: u64,
        txg: Txg,
    ) -> OxideResult<[u8; DNODE_MIN_SIZE]> {
        if let Some((bp, slot)) = self.sb.c_views.get(&(os_id, objid)) {
            let block = self
                .arc
                .read(
                    Zbookmark::from_parts(os_id, 0, 0, block_index),
                    bp,
                    txg,
                    &self.exec,
                )
                .map_err(zio_err)?;
            let off = (*slot as usize) * DNODE_MIN_SIZE;
            let rec = block.get(off..off + DNODE_MIN_SIZE).ok_or(Error::Corrupt)?;
            let mut out = [0u8; DNODE_MIN_SIZE];
            out.copy_from_slice(rec);
            return Ok(out);
        }
        self.read_dnode_record(offset, txg)
    }
}

/// The 15.18 5th-seam hand-off args (`create_with_config_dispatch`,
/// `no_std` only). All fields are `Send`: `String` / `Vec<u8>` / `u64` /
/// `Option<RaidzScale>` (a `Copy` struct of `u64`s) / `VdevZapLayout`
/// (a `Clone` struct of `u64`s + `Vec<u64>`) / `ArcCache` (a
/// `Box<Arc<Mutex<_>>>`) / `DslExecutor` (an `Arc<dyn ZioExecutor + Send +
/// Sync>`) / `Arc<dyn EntropySource>` (the source is `Send + Sync`) /
/// `Txg` (a `u64`).
#[cfg(feature = "no_std")]
struct DeepCreateWithConfigArgs {
    name: String,
    config: Vec<u8>,
    vdev_size: u64,
    ashift: u64,
    raidz: Option<crate::vdev::raidz::RaidzScale>,
    vdev_zaps: VdevZapLayout,
    now: u64,
    arc: ArcCache,
    exec: DslExecutor,
    entropy: Arc<dyn EntropySource>,
    txg: Txg,
}
