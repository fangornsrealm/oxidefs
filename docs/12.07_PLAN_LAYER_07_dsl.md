# Layer 7 — DSL: the dataset layer (pool, dataset, dir, props, sync, destroy, deadlist)

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 7 of 9 (the "SPA pool layer" step of the build order — it is
> the half of the SPA file that needs DMU/ZAP/ZIL; the vdev I/O engine already
> exists from step 2). **Depends on:** SPA pool layer (Layer 2 — txg, metaslab,
> `spa_sync`, rootbp), DMU (Layer 4), ZAP (Layer 5), ZIL (Layer 6).
> **Depended on by:** ZPL (Layer 8) and ZVOL (Layer 9) — both mount a DSL
> dataset.
> **K-phase gate(s) this unblocks:** K2 **P01/P02** (pool create =
> `dsl_pool_create`), K4 **D01–D03** (dataset create/list/destroy + "EBUSY on
> hold"), K5 **S01–S03** (snapshot/clone — the block-born/deadlist/claim seams
> are built here), K6 X01–X04 (send/recv — the `block_born/kill/remapped` hooks).
>
> **Scope lens (single + mirror):** DSL is **vdev-transparent** — it allocates
> through DMU (`dmu_tx` → metaslab) and stores metadata as ZAPs/objsets in the
> pool. The single/mirror-relevant parts are: (a) **`dsl_pool_create` is the
> function that P01 (single) and P02 (mirror) execute** — the pool exists only
> once DSL's root dataset + MOS + root dir are committed; (b) **space
> accounting** — the pool's usable free space is bounded by the *smallest
> mirror leg*, so `dsl_dir_space_available` / `dsl_pool_dirty_space` must compute
> ENOSPC at the min-leg capacity (P01 "capacity within tolerance"); (c)
> **destroy** (P04) frees exactly the space the single/mirror metaslabs report
> as used.

---

## 1. Role & stack position

DSL is "the Z" above the DMU: it turns an addressable block namespace (objset)
into **datasets** with names, properties, quotas, and a committed, durable
sync engine.

```
dsl_pool_t (one per pool; owns the MOS = meta-objset)
  │
  ├─ MOS (DMU_OST_META objset, rootbp from the label)
  │     ├─ object 1 = DMU_POOL_DIRECTORY_OBJECT (ZAP): name → dsobj
  │     ├─ "$MOS" dir  ─┐
  │     ├─ "$free" dir ─┤  special dirs (dsl_pool_open_special_dir)
  │     └─ free bplist (DMU_POOL_FREE_BPOBJ → bpobj)
  │
  ├─ dsl_dir tree (dsl_dir_phys_t): root → … → head dataset
  │     └─ child dataset → dsl_dataset_t (dsl_dataset_phys_t)
  │           ├─ objset (DMU_OST_ZFS file / DMU_OST_VOL volume)
  │           ├─ ZIL (Layer 6, in the dnode bonus)
  │           ├─ props ZAP (dsl_prop)
  │           ├─ snapnames ZAP, userref link ZAP, deadlist
  │           └─ prev_snap/next_snap/next_clones (K5)
  │
  └─ sync engine: dsl_sync_task queue → dsl_pool_sync (txg) → dmu_tx commit
```

**The sync engine is the integration point.** A dataset mutation is a
`dsl_sync_task` (check-func now, sync-func later): it is queued on the pool,
runs inside the next `dmu_tx` at txg sync, and commits through
`dmu_tx_commit` → `spa_sync` → (DMU data, ZAP props, ZIL sync, metaslab,
uberblock — the Layer 2 §4.7 order). **P01/P02/D01–D03 all complete only when
this engine works.**

---

## 2. In-scope (MVP) vs. deferred

| In scope (MVP — needed for the single + mirror stack) | Deferred |
|---|---|
| `dsl_pool_init/open/close/create` (the full P01/P02 create flow) | `dsl_pool_wrlog_*` (write-log feature — stub the counters) |
| `dsl_pool_sync`/`_sync_done` + `dsl_sync_task*` (check/sync/early/nowait) | `dsl_pool_upgrade_clones`/`_dir_clones`/`create_origin` (clone machinery — K5) |
| Space accounting: `dirty_space`/`undirty_space`/`adjustedsize`/`unreserved_space`/`deferred_space`/`need_dirty_*` | `dsl_scan_*` (scrub engine — K7; `dsl_scan_init` stubbed to a no-op in `dsl_pool_create`) |
| `dsl_dataset_hold/rele/own/disown/hold_obj(_flags)/try_add_ref/long_hold` (refcount model) | `dsl_bookmark.c` **entirely** (K6 send/recv; `ds_phys` fields exist for ABI; the `bookmark_*` callback hooks are no-ops) |
| `dsl_dataset_create_sync(_dd)`, `name`/`namelen`, `zero_zil`, `evict` | `dsl_dataset_deactivate_feature` (K6); feature activation beyond reading `ds_flags` |
| `dsl_dataset_block_born/kill/remapped` (K5/K6 hooks — DMU calls them) | `dsl_destroy_snapshot_handle_remaps`, `dsl_async_clone_destroy`, `dsl_clone_destroy_assert` (clone destroy — K5) |
| `dsl_dataset_snap_lookup/snap_remove` (K5 snapshot name ops — the seams) | `dsl_deadlist_clone` (K5), `insert_bpobj`/`prefetch_bpobj`/`move_bpobj`/`insert_cb` (K6 indirect blocks) |
| `dsl_dir_hold/rele/create_sync/sync/dirty` + used/quota/reservation getters + `space_available`/`willuse`/`diduse`/`transfer`/`tempreserve` | `dsl_dir_*fs_ss_limit*` (filesystem/snapshot count limits — K8 parity) |
| `dsl_prop_init/fini/register/get/set/inherit/predict/notify/get_all_ds` | `dsl_prop_get_received`/`hasrecvd` (K6 receive) |
| `dsl_destroy_head(_check/_sync/_begin_sync)`, `dsl_dir_destroy_sync`, `dsl_destroy_snapshot(_check/_sync)`, `dsl_async_dataset_destroy`, `dsl_destroy_inconsistent` | clone-range destroy (K5) |
| `dsl_deadlist_alloc/free/open/close/insert/first/last/regenerate/space(_range)/merge/process_sub_livelist` | (see row above) |
| `dsl_userhold` full set (D03 "EBUSY on hold") + `dsl_pool_user_hold/release` + onexit cleanup | `dsl_deleg` (delegation — K8 parity) |

**MVP surface:** create a pool (single/mirror) → create/list/destroy datasets
(≥ 2 levels deep) → hold/release a dataset → ENOSPC at true pool capacity →
all committed durably via the sync engine. Snapshots/clones (K5) and
send/recv (K6) add surface on top without changing this core.

---

## 3. Port list (C → Rust)

```
module/zfs/dsl_pool.c       → oxidefs-zfs::dsl::pool
  dsl_pool_init (240) / dsl_pool_open (264) / dsl_pool_open_impl /
    dsl_pool_open_special_dir (175) / dsl_pool_close (372)
  dsl_pool_create (477)      ← THE P01/P02 function
  dsl_pool_create_obsolete_bpobj (448) / dsl_pool_destroy_obsolete_bpobj (465)
  dsl_pool_mos_diduse_space (571) / dsl_pool_sync_mos (583)
  dsl_pool_dirty_delta (597) / dsl_pool_dirty_space (991) / dsl_pool_undirty_space (1007)
  dsl_pool_adjustedsize (917) / dsl_pool_unreserved_space (950) /
    dsl_pool_deferred_space (960) / dsl_pool_need_dirty_delay (966) /
    dsl_pool_need_dirty_sync (981)
  dsl_early_sync_task_verify (652) / dsl_pool_sync (677) / dsl_pool_sync_done (862)
  dsl_pool_hold (1396) / dsl_pool_rele (1410)
  dsl_pool_config_enter (1417) / _prio (1436) / dsl_pool_config_exit (1443) /
    dsl_pool_config_held (1449) / held_writer (1455)
  dsl_pool_user_hold_create_obj (1250) / dsl_pool_user_hold (1300) /
    dsl_pool_user_release (1310) / dsl_pool_clean_tmp_userrefs (1207)
  (deferred: wrlog (615-639), upgrade_clones (1106/1144), create_origin (1170),
   taskq fns (1191/1197) → replaced by the kmodule workqueue/inline call)

module/zfs/dsl_dataset.c    → oxidefs-zfs::dsl::dataset
  dsl_dataset_hold_obj (599) / _flags (795) / dsl_dataset_hold (870) / _flags (816)
  dsl_dataset_rele (1008) / _flags (1026) / dsl_dataset_evict_sync (451) / _async (461)
  dsl_dataset_own_obj (893) / own (928) / own_obj_force (900) /
    dsl_dataset_disown (1036) / dsl_dataset_tryown (1049) /
    dsl_dataset_has_owner (1068) / dsl_dataset_try_add_ref (581)
  dsl_dataset_long_hold (944) / long_rele (951) / long_held (964)
  dsl_dataset_create_key_mapping (783) / remove_key_mapping (1014)
  dsl_dataset_name (964) / namelen (994) / get_snapname (506)
  dsl_dataset_create_sync_dd (1177) / dsl_dataset_create_sync (1315) / zero_zil (1294)
  dsl_dataset_block_born (139) / block_kill (254) / block_remapped (220)
  dsl_dataset_snap_lookup (538) / snap_remove (556)
  dsl_dataset_feature_is_active (1099) / activate_feature (1124) /
    deactivate_feature (1170) / get_uint64_array_feature (1110, read-only)
  dsl_dataset_get_blkptr (1450) / get_spa (1456)

module/zfs/dsl_dir.c        → oxidefs-zfs::dsl::dir
  dsl_dir_hold_obj (174) / dsl_dir_hold (473) / dsl_dir_rele (346) / _async (361)
  dsl_dir_create_sync (952) / dsl_dir_sync (1165) / dsl_dir_dirty (1143)
  dsl_dir_name (370) / namelen (396)
  dsl_dir_get_used (1003) / _compressed (1009) / _quota (1015) / _reservation (1021) /
    _compressratio (1027) / _logicalused (1036) / _usedsnap (1042) / _usedds (1048) /
    _usedrefreserv (1054) / _usedchild (1060)
  dsl_dir_stats (1103) / dsl_dir_is_clone (994) / dsl_dir_get_origin (1067, read-only)
  dsl_dir_space_towrite (1181) / dsl_dir_space_available (1199) /
    dsl_dir_willuse_space (1513) / dsl_dir_diduse_space (1611) /
    dsl_dir_transfer_space (1619)
  dsl_dir_tempreserve_space (1415) / dsl_dir_tempreserve_clear (1475)
  dsl_dir_lock_enter (1542)
  (deferred: fs_ss_limit family (570-952), get_filesystem_count (1079) /
   get_snapshot_count (1091), activate_fs_ss_limit (726))

module/zfs/dsl_prop.c       → oxidefs-zfs::dsl::prop
  dsl_prop_init (284) / dsl_prop_fini (291)
  dsl_prop_register (311) / dsl_prop_unregister (476) / unregister_all (510) /
    dsl_prop_hascb (531)
  dsl_prop_get_dd (87) / dsl_prop_get_ds (192) / dsl_prop_get (346) /
    dsl_prop_get_integer (372) / get_int_ds (379)
  dsl_prop_record_find (252) / dsl_prop_record_create (268)
  dsl_prop_set_iuv (689) / dsl_prop_set_int (905) / dsl_prop_set_string (918) /
    dsl_prop_inherit (931)
  dsl_props_set_check (944) / dsl_props_set_sync (1022) / dsl_props_set (1037)
  dsl_prop_predict (396)
  dsl_prop_changed_notify (605) / dsl_prop_notify_all (596) / notify_all_cb (537)
  dsl_prop_get_all_ds (1208) / dsl_prop_get_all (1300)
  dsl_prop_known_index (76) / dsl_prop_nvlist_add_uint64 (1328) / add_string (1351)
  (deferred: get_hasrecvd (1256) / set_hasrecvd (1285) / unset (1294) /
   get_received (1306) — K6)

module/zfs/dsl_synctask.c   → oxidefs-zfs::dsl::synctask
  dsl_sync_task_common (44) / dsl_sync_task (136) / dsl_early_sync_task (158) /
    dsl_sync_task_sig (171) / dsl_sync_task_nowait_common (180) /
    dsl_sync_task_nowait (200) / dsl_early_sync_task_nowait (207) /
    dsl_sync_task_sync (217) / dsl_null_checkfunc (37)

module/zfs/dsl_destroy.c    → oxidefs-zfs::dsl::destroy
  dsl_destroy_head (1154) / dsl_destroy_head_check (756) /
    dsl_destroy_head_sync (1124) / dsl_destroy_head_begin_sync (1137)
  dsl_dir_destroy_sync (773) / dsl_destroy_inconsistent (1215)
  dsl_destroy_snapshot (636) / _check (91) / _sync (570) /
    dsl_destroy_snapshots_nvl (602)
  dsl_async_dataset_destroy (905)
  (deferred: remove_clones_key (250), handle_remaps (274), clone_destroy_assert (821),
   async_clone_destroy (846) — K5)

module/zfs/dsl_deadlist.c   → oxidefs-zfs::dsl::deadlist
  dsl_deadlist_alloc (379) / free (388) / open (304) / is_open (333) / close (339)
  dsl_deadlist_insert (464) / insert_alloc_cb (506) / insert_free_cb (514)
  dsl_deadlist_first (655) / last (671) / regenerate (687)
  dsl_deadlist_space (743) / space_range (767)
  dsl_deadlist_iterate (287) / load_tree (134) / load_cache (210) /
    discard_tree (266)
  dsl_deadlist_add_key (526) / remove_key (553) / remove_entry (585) /
    clear_entry (625) / merge (870)
  dsl_livelist_iterate (1031) / dsl_process_sub_livelist (1092)
  dsl_deadlist_compare (116) / cache_compare (125)
  (deferred: clone (711) — K5; insert_bpobj (806) / prefetch_bpobj (839) /
   insert_cb (857) / move_bpobj (934) — K6)

module/zfs/dsl_userhold.c   → oxidefs-zfs::dsl::userhold
  dsl_dataset_user_hold (326) / check (83) / check_one (52) /
    sync (274) / sync_one (260)
  dsl_dataset_user_release (643) / check (445) / check_one (370) /
    sync (521) / sync_one (496) / release_tmp (652)
  dsl_dataset_get_holds (659) / dsl_dataset_user_release_onexit (211) /
    dsl_onexit_hold_cleanup (239) / dsl_dataset_hold_obj_string (363)

module/zfs/dsl_bookmark.c   → DEFERRED (K6) — see §2. The ds_phys fields and
  the dsl_dataset callback slots (bookmark_init_ds/fini_ds/snapshotted/
  block_killed/sync_done, dsl_bookmark.c:847/899/1413/1510/1550) exist as
  no-op hooks in dsl_dataset so K6 is additive.

include/sys/dsl_pool.h, dsl_dataset.h, dsl_dir.h, dsl_prop.h
  dsl_dataset_phys_t (dsl_dataset.h:140-172, 320B):
    ds_dir_obj, ds_prev_snap_obj/txg, ds_next_snap_obj, ds_snapnames_zapobj,
    ds_num_children, ds_creation_time/txg, ds_deadlist_obj,
    ds_referenced/compressed/uncompressed/unique_bytes, ds_fsid_guid, ds_guid,
    ds_flags, ds_bp, ds_next_clones_obj, ds_props_obj, ds_userrefs_obj, ds_pad[5]
  dsl_dir_phys_t (dsl_dir.h:69-92, 256B):
    dd_creation_time, dd_head_dataset_obj, dd_parent_obj, dd_origin_obj,
    dd_child_dir_zapobj, dd_used/compressed/uncompressed_bytes, dd_quota,
    dd_reserved, dd_props_zapobj, dd_deleg_zapobj, dd_flags,
    dd_used_breakdown[DD_USED_NUM], dd_clones, dd_pad[13]
  DMU_POOL_DIRECTORY_OBJECT=1 (dmu.h:382) / MOS_DIR_NAME "$MOS" (dsl_dir.h:210)
  DS_HOLD_FLAG_* / DS_FLAG_* (dsl_dataset.h)
```

Rust home: `oxidefs-zfs::dsl` — `pool.rs`, `dataset.rs`, `dir.rs`, `prop.rs`,
`synctask.rs`, `destroy.rs`, `deadlist.rs`, `userhold.rs`, `abi.rs`.

---

## 4. Design

### 4.1 `dsl_pool_create` — the P01/P02 flow (verified, dsl_pool.c:477)

```
dsl_pool_create(spa, zplprops, dcp, txg):
  dp = dsl_pool_open_impl(spa, txg)
  tx = dmu_tx_create_assigned(dp, txg)
  ── the pool becomes real, in this order, in ONE dmu_tx ──
  dp->dp_meta_objset = dmu_objset_create_impl(spa, NULL, &dp->dp_meta_rootbp,
                                              DMU_OST_META, tx)   // MOS
  zap_create_claim(MOS, DMU_POOL_DIRECTORY_OBJECT /*1*/, DMU_OT_OBJECT_DIRECTORY,
                   DMU_OT_NONE, 0, tx)                            // name→dsobj ZAP
  dsl_scan_init(dp, txg)                                          // MVP: no-op
  dp->dp_root_dir = dsl_dir_create_sync(dp, NULL, NULL, tx)       // root dir
  dsl_dir_create_sync(dp, dp->dp_root_dir, "$MOS", tx)            // MOS dir
  dsl_dir_create_sync(dp, dp->dp_root_dir, "$free", tx)           // free dir
  obj = bpobj_alloc(MOS, SPA_OLD_MAXBLOCKSIZE, tx)
  zap_add(MOS, 1, "free_bpobj" /*DMU_POOL_FREE_BPOBJ*/, 8, 1, &obj, tx)
  spa_feature_create_zap_objects(spa, tx)                          // feature ZAPs
  obj = dsl_dataset_create_sync_dd(dp->dp_root_dir, NULL, dcp, 0, tx) // root ds
  os = dmu_objset_create_impl(spa, ds, ds_bp, DMU_OST_ZFS, tx)     // root objset
  zfs_create_fs(os, tx)                                            // ZPL root (K4)
  dmu_tx_commit(tx)                                                // → spa_sync → durable
```

Notes:
- **One transaction** — the pool is either fully created or not at all; the
  commit lands through the Layer 2 order (DMU data → metaslab → uberblock with
  the new txg). P01/P02 assert exactly this.
- The **root dataset** (the pool's name in `zfs list`) is a normal dataset of
  type `DMU_OST_ZFS` — its objset's dnode 1 holds the ZPL root (Layer 8).
- `dsl_scan_init` is a **no-op stub** returning 0 (K7 fills it in); `dcp == NULL`
  (no encryption, K2 §1.3).
- The `zplprops` nvlist (checksum/compress/recordsize) is applied by
  `zfs_create_fs` (Layer 8) as the root dataset's initial props.

### 4.2 The sync engine (the integration point)

```
caller (ioctl path / ZPL / ZVOL):
  dsl_sync_task(pool, checkfunc, syncfunc, arg):
    run checkfunc(arg, NULL) now            // validate, build arg (K4: exists? EBUSY?)
    allocate a dsl_sync_task_t {pool, syncfunc, arg, txg}
    push onto dp_sync_tasks                 // (dp_sync_tasks_early for early tasks)
    txg_wait_synced / return after commit
  next txg:
    spa_sync (Layer 2) → dsl_pool_sync(dp, txg):
      tx = dmu_tx_create_assigned(dp, txg)
      for task in dp_sync_tasks (FIFO):
        task->syncfunc(task->arg, tx)
      dmu_tx_commit(tx)                     // → DMU + ZAP + ZIL all commit
      dsl_pool_sync_done(dp, txg)           // task completions, space un-dirty
```

- **Early tasks** (`dsl_early_sync_task`, `dsl_early_sync_task_verify` at
  dsl_pool.c:652) run before the main batch — used by space-reservation fixes;
  MVP keeps the queue + ordering, most early-task users are K5/K6.
- **`nowait`** variants (`dsl_sync_task_nowait`) for paths that don't block on
  the caller (destroy async); MVP: same engine, the caller passes
  `wait=false` and the completion is a flag polled by the caller thread (no
  kthread — see §4.5).
- **Space reservation:** `dsl_dir_willuse_space` checks
  `used + delta ≤ space_available` (quota/reservation/`dd_reserved`);
  `dsl_pool_dirty_space` (991) tracks in-flight bytes against
  `dsl_pool_unreserved_space` (950); the actual allocation is the metaslab's.
  ENOSPC fires at **min-leg free** for a mirror pool (P01 tolerance check).

### 4.3 Datasets & dirs — the refcount model

- `dsl_dataset_t` / `dsl_dir_t` wrap a `dmu_buf_user_t` (the phys buffer,
  hold-rele via `dsl_dataset_hold_obj`/`rele`, `dsl_dir_hold_obj`/`rele`).
  `own/disown` (928/1036) = exclusive writer (one at a time — the "owner"
  doing a mutation); `try_add_ref`/`long_hold` keep objects alive across
  `dmu_tx` boundaries.
- Name resolution: `dsl_dir_hold(dp, "tank/data/leaf")` walks the MOS name ZAP
  (object 1) segment by segment (root → … → head); returns the head dataset's
  obj (`dsl_dataset_hold_obj`). The `dd_child_dir_zapobj` ZAPs hold the
  per-dir child maps.
- **`block_born/kill/remapped`** (dsl_dataset.c:139/254/220) are the DMU
  callbacks for shared-block tracking — no-op in MVP beyond recording, but the
  **slots must exist** (K5 snapshot `try_claim`, K6 send both hang off them).

### 4.4 Destroy & deadlist (D03)

```
dsl_destroy_head("tank/data"):
  dsl_sync_task(check=dsl_destroy_head_check (756), sync=dsl_destroy_head_sync):
    sync: dsl_dataset_evict → dsl_dir_destroy_sync (773, remove name from ZAP,
          free the dataset's unique blocks via deadlist)
          → dsl_async_dataset_destroy (905) schedules the bulk free
              (livelist → dsl_process_sub_livelist (1092) → dnode free)
  -r (recursive): enumerate children first (ZPL readdir / ZAP cursor, Layer 5),
    destroy deepest-first
  "EBUSY on hold": dsl_dataset_user_hold (326) creates a userref link entry
    (ZAP_TYPE_LINK table, Layer 5) → destroy check (756) finds the userref →
    EBUSY with the OpenZFS message
  snapshot destroy: dsl_destroy_snapshot (636) — removes the snapname ZAP entry,
    frees blocks no longer referenced (deadlist first/last + merge (870))
  dsl_destroy_inconsistent (1215): the crash-recovery path for a dataset that
    died mid-destroy (DS_FLAG_INCONSISTENT) — re-run on next open
```

### 4.5 no_std / locking / ordering

- Locks (C: `dp_config_rwlock` rrw, `ds_bp_rwlock`, `dd_lock` rwlock + per-dir
  lock hierarchy): Rust = `oxidefs-safe` spinlock rws. **Ordering rule (fixed
  here, used by every consumer):** `dsl_pool lock → dsl_dataset/dsl_dir lock →
  dnode/dbuf lock → (commit releases all)`. Never take a dataset lock while
  holding a buf lock. The dir lock hierarchy (parent before child) is
  `dsl_dir_lock_enter` (1542) — port it as a plain parent-first acquisition
  with a parent-lock held check (K4's rename path is the stress test).
- **No blocking inside a lock:** the sync engine runs tasks with no pool/dataset
  lock held across `dmu_tx_commit`; `nowait` completions flip a flag that the
  caller (a kernel work item) polls — MVP has **no** dsl taskq (C's
  `dp_zrele_taskq`/`dp_unlinked_drain_taskq` become inline calls at
  `dsl_pool_close`/destroy; document as a simplification — the work is bounded
  by dataset count).
- All allocations via `oxidefs-kernel` alloc; lists via `oxidefs-core` intrusive
  lists. `no_std` clean: the DSL touches I/O only through DMU.

---

## 5. Binary-compatibility obligations

| Structure | Oracle |
|---|---|
| `dsl_dataset_phys_t` (dsl_dataset.h:140-172) | golden-offset (method #1) |
| `dsl_dir_phys_t` (dsl_dir.h:69-92) | golden-offset (method #1) |
| MOS layout: object 1 name ZAP, `$MOS`/`$free` dirs, `free_bpobj` entry | cross-backend: `zfs list -t all` identical tree on both (D01/D02) |
| props ZAP values (`used`/`available`/`origin`/`mountpoint`/…) | D02 normalized `list` diff |
| `ds_guid`/`ds_fsid_guid`/`ds_creation_time` semantics | D01/D02 interop (mask the guid per §4.6 of `PLAN_LAYERS.md`) |
| destroy space reclaim | P04 + D03: `zpool status` used returns to pre-create value on both backends |

---

## 6. Checking (green gate)

**Gate — Layer 7 is done when:**
1. **Unit tests (std) all green (mock spa/metaslab):**
   - pool create: the §4.1 sequence runs in one `dmu_tx`; mock reload →
     `dsl_pool_open` finds the name ZAP, `$MOS`/`$free` dirs, root dataset.
   - sync engine: 3 queued tasks commit in FIFO order; an `early` task precedes
     them; a task's syncfunc sees a consistent `dmu_tx` (no partial commit).
   - space: `willuse_space` honors quota + reservation + pool free; ENOSPC at
     the exact min-leg boundary (mirror mock with asymmetric leg sizes);
     `dirty/undirty` balance to zero after commit.
   - dataset: hold/rele/own/disown refcounts exact under a churn workload;
     create 3-level-deep name chain → hold by full path; destroy reclaims.
   - userhold: hold → destroy = EBUSY (exact errno); release → destroy OK.
   - deadlist: free N blocks → `regenerate`/`space` reports the right bytes;
     `merge` combines two deadlists.
2. **ABI:** `dsl_dataset_phys_t` / `dsl_dir_phys_t` golden-offset green.
3. **Behavioral parity (cross-backend, both pool shapes):**
   - **P01** (single create → `zfs status` sees the pool + root dataset)
   - **P02** (mirror create → same)
   - **P03** (status tree — DSL provides the root dataset's props)
   - **D01** create `tank/data` (+nested; duplicate error parity)
   - **D02** `list -o name,type,used,available,mountpoint,origin` normalized diff
   - **D03** destroy + `-R` + EBUSY-on-hold + space reclaimed
   - **P04** (destroy frees to zero on the single/mirror pool)
   - K5 **S01–S03** (snap/clone — exercises the §4.3/§4.4 seams) and K6
     **X01** (send — exercises `block_born/kill`) all green.

**Consuming gates:** K2 (P01–P04), K4 (D01–D04), K5 (S01–S03), K6 (X01–X04).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| sync-engine ordering bug (task after commit, or partial commit) | dataset half-created on crash | all creates/destroys are single-`dmu_tx` (§4.1/§4.4); the sync-order unit test + a "crash mid-destroy" reload test (`dsl_destroy_inconsistent` path) prove atomicity. |
| space accounting drift vs. metaslab (mirror min-leg) | ENOSPC at the wrong time / over-allocation | `dsl_pool_unreserved_space` reads the pool's reported free (min leg) from the SPA layer; the P01 "capacity within tolerance" test + an asymmetric-leg unit test pin it. |
| refcount UAF on dataset/dir during destroy | crash / corruption | `oxidefs-core::refcount` (K2 port); `long_hold`/`evict` semantics unit-tested; the D03 `-R` destroy + concurrent-open test (K4) is the integration oracle. |
| name-map (ZAP) corruption on create/destroy | pool unimportable | Layer 5 oracles (oracle-compare, cross-backend open); D01/D02 interop is the end-to-end proof. |
| deferred clone/bookmark seams missing | K5/K6 blocked | the callback slots + `ds_phys` fields are in scope (§2); K5's first task is a no-op-removal, not a restructure. |
| `no taskq` simplification stalls close/destroy under load | latency (not correctness) | bounded by dataset count; documented; the workqueue upgrade is mechanical (the C fns are already per-item). |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, build order (this is build step 7), scope lens.
- `PLAN_LAYER_02_spa.md` — `spa_sync` (calls `dsl_pool_sync`), `metaslab` (space), the rootbp this layer opens.
- `PLAN_LAYER_04_dmu.md` — `dmu_tx` (the commit vehicle), objsets, the `block_born/kill` hooks.
- `PLAN_LAYER_05_zap.md` — the name/props/snapname/userref tables.
- `PLAN_LAYER_06_zil.md` — per-dataset log lifecycle (`zil_alloc` at create, `zil_claim` at clone).
- `PLAN_LAYER_08_zpl.md` / `PLAN_LAYER_09_zvol.md` — the two surfaces that mount a dataset.
- `PLAN_K2.md` (P01–P04), `PLAN_K4.md` (D01–D04), `PLAN_K5.md` (S01–S03), `PLAN_K6.md` (X01–X04).
- `PLAN_binary_compatibility.md` — golden-offset + interop oracles.
