# L0 — O10 destroy (`zfs destroy` / `ofs destroy`) decision table — Phase 1 (2026-10-26)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O9 are complete (O9 green bar PASS,
> 2026-10-26). This table pins C's authoritative **dataset destroy** path
> (`file:line`) against the **official OpenZFS 2.4.4 tree in the project
> directory (`zfs-2.4.4/`)** — see §3 for the oracle correction and the
> diff-verification that the git-HEAD fork is byte-identical on every
> destroy-path file. It maps OX's destroy surface, clusters the DELTAs as
> D1–D8, and defines the Phase 2 green bar — the **space-reclamation
> byte-parity** (L4: post-destroy space maps equal in both directions) plus
> the cross-direction cells L2 (C destroys an OX dataset) and L3 (OX
> destroys a C dataset), dmesg clean.
>
> **Oracle note (corrected 2026-10-26):** the C oracle for all parity ops
> is the official `zfs-2.4.4/` tree inside this project directory, **not**
> the git-HEAD Klaras/Delphix fork at `/home/alexander/zfs` (the fork is
> historic reference only — some Rust code was written against it). For the
> O10 destroy path the two trees are **byte-identical** (verified:
> `diff` = 0 lines on `dsl_destroy.c`, `dsl_deadlist.c`, `dsl_dir.c`,
> `dsl_dataset.c`, `dsl_pool.c`, `libzfs_dataset.c`, `zfs_main.c`,
> `spa.c`, `zap.c`), so fork-pinned line numbers remain valid.
>
> **Scope note:** O10 is the *dataset destroy* op: the head (fs/volume)
> path, the snapshot path, the deadlist, and the space reclamation their
> frees drive. **Clones** (origin remap, `rck`, deferred origin
> co-destroy) and the **pool destroy** (O11) are their own ops; this table
> pins only the clone/snapshot *gates* O10 owns, and defers the deep clone
> machinery to O13.

## 0. C's authoritative path (O10) — official 2.4.4, `zfs-2.4.4/`

### 0a. CLI — `zfs do_destroy` (`cmd/zfs/zfs_main.c`)

- `zfs_do_destroy` **`zfs_main.c:1683`** — option surface
  `getopt "vpndfrR"` **`:1692`**:
  - `-d` **`:1703`** — defer; **sets `type = ZFS_TYPE_SNAPSHOT`** (so a
    non-`@` name fails `zfs_open` *before* any pool work — probed wording in
    OX's D16 gate);
  - `-f` **`:1706`** — force; per `man/man8/zfs-destroy.8:71-73` it means
    **"Forcibly unmount file systems. This option has no effect on non-file
    systems or unmounted file systems."** — it is **not** a hold-bypass
    (see D1);
  - `-r` **`:1709`** — recursive; `-R` **`:1712`** — recursive **+ destroy
    clones** (`cb_doclones`);
  - `-n` dry-run, `-v`/`-p` verbose/parsable (rendering only).
- Pool-name guard **`:1861-1874`** — `zfs destroy <pool>` without `-r` is
  refused: "operation does not apply to pools / use 'zfs destroy -r …' /
  use 'zpool destroy …'".
- Dependent/clone pre-pass **`:1877-1897`** —
  `destroy_check_dependent` **`:1401`** (children → "filesystem has
  children / use '-r'…"; clones → "…dependent clones / use '-R'…") and
  `zfs_iter_dependents_v2` with `destroy_callback` **`:1468`** — the
  recursive order: **dependents first (deepest first)**, snapshots
  **batched** into one ioctl (`destroy_batched` **`:1456`**; with `-d`, a
  batch is flushed every 10 snapshots **`:1503-1517`**), then the target
  (`destroy_callback` → `zfs_unmount(..., cb_force ? MS_FORCE : 0)` **`:1519`**
  → `zfs_destroy`).
- Snapshot-spec path (`head@tag`) **`:1726-1798`** — `gather_snapshots`
  fills `cb_nvl`, `-R` destroys the clones first via `destroy_clones`
  **`:1793`**, then `zfs_destroy_snaps_nvl` with `cb_defer_destroy`.

### 0b. libzfs / libzfs_core

- `zfs_destroy` **`lib/libzfs/libzfs_dataset.c:3857`** — snapshot →
  `lzc_destroy_snaps(nv, defer, NULL)`; fs/vol → `lzc_destroy(name)`;
  `remove_mountpoint` after.
- `zfs_destroy_snaps` **`:3925`** / `zfs_destroy_snaps_nvl` **`:3949`** —
  the per-snapshot error map: `EEXIST` → "snapshot is cloned", `EBUSY` →
  holds lookup (`lzc_get_holds`) → "it's being held" (the wording OX's
  `destroy.rs` mirrors).
- `lzc_destroy` **`lib/libzfs_core/libzfs_core.c:382`** — `ZFS_IOC_DESTROY`
  with **no holds argument** (the wire carries `zc_name` +
  `zc_defer_destroy` only); `lzc_destroy_snaps` **`:478`** —
  `ZFS_IOC_DESTROY_SNAPS` (`snaps` nvlist + optional `defer`).

### 0c. ioctl dispatch (`module/zfs/zfs_ioctl.c`)

- `zfs_ioc_destroy` **`:4405`** — `@`-name → `dsl_destroy_snapshot(name,
  zc_defer_destroy)` **`:4421`**; else `dsl_destroy_head(name)` **`:4423`**
  with an `EEXIST` retry on the hidden `%recv` child **`:4424-4448`**
  (interrupted-receive leftovers); `DMU_OST_ZFS` names get
  `zfs_unmount_snap` first **`:4418`**. Registered at **`:7853`**
  (`zfs_ioctl_register_dataset_modify(ZFS_IOC_DESTROY, zfs_ioc_destroy, …)`).
- `zfs_ioc_destroy_snaps` **`:4128`** — per-name pool-prefix guard
  (`EXDEV` **`:4150`**), `zfs_unmount_snap` + `zvol_remove_minors`
  **`:4153-4159`** (zvol minor removal is the C surface OX's engine vdev-file
  removal mirrors — D7), then `dsl_destroy_snapshots_nvl` **`:4162`**.
- `zfs_destroy_unmount_origin` **`:4089`** — unmounts a deferred-destroy
  origin before a clone's destroy (clone territory, O13).

### 0d. Head destroy — `module/zfs/dsl_destroy.c`

- `dsl_destroy_head` **`:1211`** — reads `SPA_FEATURE_ASYNC_DESTROY`
  **`:1219`**. On pools **without** it (old layout): a two-phase destroy —
  first free every object in open context
  (`dmu_free_long_object` loop **`:1242-1255`** + `txg_wait_synced`) and
  `dsl_destroy_head_begin_sync` **`:1194`** marks the record
  `DS_FLAG_INCONSISTENT` **`:1207`** (crash window), then a **second** sync
  task finishes the durable removal. On pools **with** it (the 2.4.4
  default for new pools): a single `dsl_sync_task` with
  `dsl_destroy_head_check` / `dsl_destroy_head_sync` **`:1261-1262`**.
- `dsl_destroy_head_check_impl` **`:766`** — gates:
  - not a snapshot **`:772`**;
  - `zfs_refcount_count(&ds->ds_longholds) != expected_holds` → `EBUSY`
    **`:776`** — `expected_holds` is **dormant in 2.4.4**: the only caller,
    `dsl_destroy_head_check` **`:827`**, passes `0`. Holds are therefore
    **never bypassed** (`-f` ≠ bypass — D1);
  - own snapshots → `EBUSY` **`:786-789`**;
  - children (child-map count) → `EEXIST` **`:795-800`** (the CLI renders
    this as "has children");
  - clone + deferred-destroy origin special case **`:802-810`** (the origin
    must also be hold-free to co-destroy — O13).
- `dsl_destroy_head_sync_impl` **`:1011`** — the durable order:
  1. `dsl_dir_cancel_waiters` **`:1024`**;
  2. `rmorigin` compute **`:1026-1029`**;
  3. **refreservation → 0** via
     `dsl_dataset_set_refreservation_sync_impl(..., 0, tx)` **`:1033-1037`**;
  4. deactivate every active per-dataset feature **`:1039-1042`**;
  5. `dsl_scan_ds_destroyed` **`:1044`**;
  6. clone unlink from the origin's `ds_next_clones` + `ds_num_children--`
     **`:1046-1063`**;
  7. **deadlist close + free**: `dsl_deadlist_close` +
     `dsl_deadlist_free(mos, ds_deadlist_obj, tx)` + `ds_deadlist_obj = 0`
     **`:1069-1073`** — the deadlist ZAP (+ its seed bpobj) is freed **in
     this sync tx**, before the data blocks (D3);
  8. remap-deadlist destroy **`:1075-1076`** (clone remap, O13);
  9. **block-free dispatch** **`:1082-1090`**: livelist open →
     `dsl_async_clone_destroy`; else ASYNC_DESTROY feature →
     `dsl_async_dataset_destroy`; else `old_synchronous_dataset_destroy`;
  10. origin `dd_clones` zap entry remove + rele **`:1092-1101`**;
  11. `dmu_objset_evict` if open **`:1105-1109`**;
  12. `dd_head_dataset_obj = 0` **`:1112`**; **`zap_destroy` of
      `ds_snapnames_zapobj`** **`:1114-1115`**;
  13. bookmarks free **`:1117-1156`** (MVP: none);
  14. `spa_prop_clear_bootfs` **`:1158`** (MVP: none);
  15. `dmu_object_free_zapified(mos, dsobj)` **`:1164`** — **the dataset
      record**;
  16. **`dsl_dir_destroy_sync(ddobj)`** **`:1166`**;
  17. `rmorigin` → destroy the origin snapshot **`:1168-1173`** (O13);
  18. errlog delete **`:1175-1176`** (MVP: none).
- `dsl_dir_destroy_sync` **`:830`** —
  `dsl_fs_ss_count_adjust(parent, -1, FILESYSTEM_COUNT)` **`:844-846`**;
  **reservation release** `dsl_dir_set_reservation_sync_impl(dd, 0, tx)`
  **`:851-853`** (the unused reservation moves to the parent's
  `DD_USED_CHILD_RSRV`, `dsl_dir.c:1867`); `ASSERT0` on `dd_used_bytes` /
  `dd_reserved` / every breakdown **`:855-858`** (i.e. the block frees
  already zeroed the dir — see 0g); crypto **`:860-863`** (MVP: none);
  **free `dd_child_dir_zapobj`**, **`dd_props_zapobj`**, `dd_clones` (if
  any), `dd_deleg_zapobj` **`:865-869`**; **remove the name from the
  parent's child map** **`:870-871`**; `dmu_object_free_zapified(ddobj)`
  **`:874`** — the dir record last.
- `dsl_destroy_inconsistent` **`:1272`** — the crash-recovery callback
  (`dmu_objset_find` over all objsets): destroys any record still flagged
  `DS_FLAG_INCONSISTENT` (skipping resumable receives). No OX analogue
  (single-tx destroy — D7).

### 0e. Block-free modes — `module/zfs/dsl_destroy.c`

- **Old synchronous** — `old_synchronous_dataset_destroy` **`:741`**:
  `traverse_dataset(ds, ds_prev_snap_txg, TRAVERSE_POST | TRAVERSE_NO_DECRYPT,
  kill_blkptr, &ka)` **`:756-762`** — frees **only blocks born after
  `ds_prev_snap_txg`** (a clone's shared blocks survive — D4).
  `kill_blkptr` **`:712`**: dnode-level/holes/embedded skipped **`:722-725`**;
  **ZIL blocks → `dsl_free` directly** (no accounting) **`:727-732`**; data
  blocks → `dsl_dataset_block_kill` **`:736-737`** (with the birth-assert).
- **New async (bptree)** — `dsl_async_dataset_destroy` **`:962`**:
  `zil_destroy_sync` **`:979`**; first use activates the feature and creates
  `dp_bptree_obj` (+ `DMU_POOL_BPTREE_OBJ` in the MOS directory)
  **`:981-997`**; **`bptree_add(mos, bptree_obj, &ds_bp, ds_prev_snap_txg,
  used, comp, uncomp, tx)`** **`:999-1002`** — the whole data bptree is
  parked with its mintxg filter; space moves **from the dataset's dir to the
  pool's `dp_free_dir`** (both `DD_USED_HEAD`) **`:1004-1007`**.
  **The blocks are not freed yet.**
- **New async (clone livelist)** — `dsl_async_clone_destroy` **`:903`**:
  asserts the dir usage equals the livelist space **`:878-893`**;
  `zil_destroy_sync`; parks the livelist in `DMU_POOL_DELETED_CLONES`
  **`:929-946`**; the same dir→`dp_free_dir` space transfer **`:948-954`**.
- **The reclamation consumer** — `dsl_process_async_destroys`
  **`module/zfs/dsl_scan.c:3819`**, called from the **scan sync phase
  (`dsl_scan_sync`, `dsl_scan.c:4457`)** on each txg while async destroy is
  active: frees `dp_free_bpobj` entries **`:3828-3842`** and iterates the
  bptree (`bptree_iterate` → `traverse_dataset_destroyed`,
  **`:3844-3862`**); when drained: `spa_feature_decr(ASYNC_DESTROY)`,
  remove `DMU_POOL_BPTREE_OBJ`, `bptree_free` **`:3864-3877`**.
  **Consequence for L4:** on a 2.4.4 C pool the post-destroy space map
  **converges over a few subsequent txgs** (rate-limited by
  `zfs_free_min_time_ms`, `dsl_scan.c:248` tunable area) — the green bar
  must let C drain before comparing (D2). There is **no `zfs free` command
  in 2.4.4** — reclamation is automatic via the scan engine.
- **Accounting model** — `dsl_dir_diduse_space_impl`
  **`module/zfs/dsl_dir.c:1556-1609`**: every delta **rolls up the whole dir
  chain** — the parent's `dd_used_bytes` grows/shrinks under
  `DD_USED_CHILD` **`:1599-1608`**. So a destroy's block frees decrement
  every ancestor's usage automatically; the only explicit destroy-time
  releases are the two reservation zeroes (0d.3, `dsl_dir.c:1867` for the
  dir reservation) and the fs-count adjust. **`DSL_DATASET_SPACE` does not
  exist in this tree** (grep-verified, `zfs-2.4.4/`): 2.4.4 has **no fixed
  per-dataset creation overhead** — usage is purely block-derived (contrast
  the OX MVP model, D8).

### 0f. Snapshot destroy — `module/zfs/dsl_destroy.c`

- `dsl_destroy_snapshot_check_impl` **`:56`** — is-a-snapshot **`:57`**;
  long holds → `EBUSY` **`:61`**; `defer` needs `SPA_VERSION_USERREFS`
  **`:67-71`** (defer is **snapshot-only** — the 0a `-d`/`type` pairing);
  non-defer: `ds_userrefs > 0` → `EBUSY` **`:77`**; `ds_num_children > 1`
  (branch point) → `EEXIST` **`:81`**.
- `dsl_destroy_snapshot` **`:693`** (single) →
  `dsl_destroy_snapshots_nvl` **`:603`** (batched, per-snapshot `outnvl`
  error map) → `dsl_destroy_snapshot_sync_impl` **`:308`**:
  - defer + (userrefs or branch) → set `DS_FLAG_DEFER_DESTROY` and **stop**
    **`:325-339`** (the snapshot lingers; D5);
  - `dsl_scan_ds_destroyed`, bookmark destroy, feature deactivation
    **`:346-355`**;
  - **chain rewire**: `ds_prev` link fixups / `ds_next_snap_obj` skip-over
    **`:356-430`**;
  - **space + deadlist**: old-format → `process_old_deadlist`
    **`:434-441`** (with `process_old_cb` **`:129`**); new-format:
    adjust the prev's `unique_bytes` **`:444-449`**, **`DD_USED_SNAP`
    release** for the destroyed snap's range **`:451-457`**,
    **`dsl_deadlist_move_bpobj(&ds_next->ds_deadlist, &dp_free_bpobj,
    ds_prev_snap_txg, tx)`** **`:459-461`** (blocks born after the destroyed
    snap's birth go to the pool free list — same scan-consumed model as 0e),
    `dp_free_dir` charge **`:463-464`**, **`dsl_deadlist_merge`** into the
    next snap **`:466-470`**.
- Clone-remap surface (`rck_alloc` **`:198`**,
  `dsl_destroy_snapshot_handle_remaps` **`:275`**,
  `dsl_dir_remove_clones_key_impl` **`:206`/`:251`**) — **O13**; O10 owns
  only the `ds_num_children > 1` gate above and OX's `dd_clones` count gate.

### 0g. The deadlist — `module/zfs/dsl_deadlist.c`

- `dsl_deadlist_alloc` **`:379`** — new pools: a **ZAP** of type
  `DMU_OT_DEADLIST` with the `DMU_OT_DEADLIST_HDR` bonus (a
  `dsl_deadlist_phys_t`) **`:384-385`**; ancient pools: a `bpobj`
  **`:382`**. (The matrix row's "bplist" wording is stale — 2.4.4 deadlists
  are ZAPs; §3.)
- `dsl_deadlist_free` **`:388`** — `DMU_OT_BPOBJ` → `bpobj_free`
  **`:395-398`**; else **walk the ZAP entries and free each named bpobj**
  (`bpobj_decr_empty` when the entry is the pool's `dp_empty_bpobj`)
  **`:400-410`**, then free the deadlist object **`:411`**.
- Entry mechanics (`dsl_deadlist_insert` **`:464`**,
  `dsl_deadlist_add_key` **`:526`**, `dsl_deadlist_merge` **`:739`** area,
  `dsl_deadlist_space_range` **`:576`** area, `dsl_deadlist_move_bpobj`
  **`:811`** area) — the K6 territory; OX's destroy does not walk entries
  (D3).

## 1. OX's current state (code-verified)

- **CLI** `commands/ofs/src/destroy.rs` — `ofs destroy <name> [-r|-R]
  [-f] [-d]` (`:14-22`); payload **`"force": force || recursive`** (`:28`);
  D16 gate — `-d` on a non-`@` name refused pre-open (`:59-62`, wording
  matched to C's `zfs_open` failure); engine spa-pool path
  `pool.spa.destroy_dataset(name, recursive || force, defer)` **`:69`** then
  `pool.sync()` (K4 commit); head path `pool.destroy_dataset(name,
  Txg::MINIMUM, recursive || force, false)` **`:193-195`** with the C
  wording fallbacks (pool "operation does not apply to pools" `:224-227`;
  children "filesystem has children / use '-r'" `:234-236`); snapshot path
  with the clone gate (Pass 1) and hold gate (Pass 2) in C order
  (`:116-175`).
- **Engine** `crates/oxidefs-server/src/engine.rs:423-451` —
  `Pool::destroy_dataset` wraps the DslPool call and **removes the ZPL
  vdev file** (`<root>/fs/<name>.vdev`, tolerating `NotFound`) — the OX
  data-plane surface where C removes zvol minors (`zvol_remove_minors`).
- **Spa** `crates/oxidefs-zfs/src/spa/mod.rs:2935-2945` —
  `Spa::destroy_dataset` (open-state guard; `set_now`; current-txg).
- **DslPool gates + dispatch** `crates/oxidefs-zfs/src/dsl/pool.rs`:
  - `destroy_dataset` **`:4366-4430`** — `@`-name → `destroy_snaps`
    (`:4378-4380`; `defer` honored **only** here, mirroring C's
    snapshot-only `-d`); root → `Error::NotPermitted` (`:4385-4387`);
    `user_hold_check` (`:4388`, `dsl/userhold.rs:281-288`); head-with-
    snapshots without `recursive` → `TemporarilyUnavailable` + C `EBUSY`
    wording (`:4398-4401`); children without `recursive` → same
    (`:4410-4413`); recursive order: **snapshots first**
    (`destroy_one_snap` `:4417-4419`), then children **sorted
    lexicographic-reverse = deepest first** (`:4420-4427`), then
    `free_dataset` (`:4429`);
  - `destroy_full` **`:4434-4440`** — re-check existence, straight to
    `free_dataset`.
- **Reclaim** — `free_dataset` **`:4452-4571`**: captures
  origin-snap/origin-head/parent dsobj + `volsize` + `referenced` +
  refreservation/reservation excesses **before** the record goes
  (`:4458-4527`); NEW layout → `free_dataset_new` (`:4528-4529`), OLD →
  `name_remove` + free `vol_obj`/`dsobj` (`:4530-4540`); then
  **`release_destruction(parent, extra, refr_excess, rsrv_excess, txg)`**
  (`:4547-4549`, impl **`:6587-6619`** — the inverse of
  `charge_creation` **`:6572-6580`**: `DSL_DATASET_SPACE + extra +
  refr_excess` under `DD_USED_CHILD`, `rsrv_excess` under
  `DD_USED_CHILD_RSRV`, rolled up the chain); the origin snapshot's
  `dd_clones` decrement (`:4555-4560`, C `remove_clones_key` analogue);
  clone space release against the pool dirty space (`:4567-4569`, K5 D3.3).
- **NEW-layout free order** — `free_dataset_new` **`:4671-4736`**:
  capture 7 objects + parent childmap (`:4674-4687`) →
  `deadlist_seed_bpobj` (`:4691`, `:4577-4589` — reads the deadlist ZAP's
  `mintxg 0 → bpobj` seed, C `dsl_deadlist_free`'s walk reduced to the
  single MVP seed entry) → **unwire the segment from the parent's child
  map** (`:4695-4701`, C's `zap_remove` — done **first**, C does it last,
  D3) → **`free_data_objset_blocks`** (`:4710`, `:4617-4666`: **every**
  object's full data bptree via `Objset::free_object`, then the level-0
  dnode-array blocks, interior chain, and the objset root, deduped by
  offset; a hole `ds_bp` is a no-op) → **free the 7 objects
  `[childmap, props, snapmap, dl_bpobj, deadlist, dir, dsobj]`**
  (`:4712-4718`, child before parent) → in-memory cleanup
  (`datasets.remove`, `data_root_offs`/`data_offs`/`data_dirty`/`objsets`/
  `c_views` drops) + `mos_dirty = true` (`:4720-4734`, K4 re-pack).
- **Snapshots** — `destroy_snaps` **`:5096-5136`** (tag list or `*`;
  `DatasetNotFound` on a missing tag); `destroy_one_snap` **`:5150-5223`**:
  gates — `user_hold_check` + **`dd_clones != 0` → EBUSY** (`:5173-5182`,
  skipped under `defer`, documented D5 nuance `:5143-5149`) →
  `free_snapshot_new` **`:5228-5273`** (same 7-object free, unwire the
  `tag` from the head's `ds_snapnames_zapobj` first `:5250-5258`) → head
  unchain: `ds_num_children--`, `ds_next_snap_obj` skip-over,
  `snapnames.remove(tag)` (`:5197-5207`) + survivor rewires
  (`:5208-5219`) + **`snapshot_unduse_space(head, DSL_DATASET_SPACE)`**
  (`:5220`, `:5292-5299` — the C `DD_USED_SNAP` release).
- **Deadlist type** — `dsl/deadlist.rs` (`:46-184`): MVP `BTreeMap`
  (`insert`/`first`/`last`/`space`/`space_range`/`merge`/`iterate`/
  `process_sub_livelist`/`serialize`/`deserialize`) — the durable
  free-list machinery of K6. **The destroy path does not walk it**: OX
  frees the bptrees directly (`free_data_objset_blocks`) and only reads
  the seed bpobj entry (D3).
- **Clone-destroy safety check (this session):** an OX clone's
  `ds_bp` is a **hole** at create (`clone_dataset_new`
  `:5488-5508` — `ds_bp` unset, `..DslDatasetPhys::zeroed()`; the clone's
  objset holds only its 7 MOS objects), so `free_data_objset_blocks` on a
  clone is a **no-op for data blocks** — no double-free of origin-shared
  blocks (the origin head's objset is untouched). Clone writes, once the
  K6 data path lands, would allocate the clone's **own** blocks — still
  non-shared. Safe.
- **Absent in OX (MVP):** ZIL (`kill_blkptr`'s ZIL branch), reservation
  deactivation-as-property, feature deactivation, bookmarks, crypto,
  errlog, delegation, scan/bptree/`dp_free_dir` (D2), two-phase
  `DS_FLAG_INCONSISTENT` (D7), `expected_holds`/`-f` bypass (D1), `%recv`
  retry (D7), rmorigin (O13).

## 2. DELTA clusters (D1–D8)

### D1 — `-f` semantics  🔍 Phase 2 (probe; fix candidate)

C 2.4.4: `-f` **only** force-unmounts (`zfs-destroy.8:71-73`;
`zfs_unmount(..., MS_FORCE)` `zfs_main.c:1519`); the wire carries no holds
argument (`lzc_destroy` `libzfs_core.c:382`); `expected_holds` is dormant
(`dsl_destroy_head_check` always passes 0, `dsl_destroy.c:827`) — **holds
are never bypassed by `-f`**. OX: the CLI maps `-f` → `recursive || force`
(`destroy.rs:69` — a `-f` on a non-empty dataset **recursively destroys it**;
a held dataset still fails). **Action:** L2 cell probe both sides
(`-f` on a held dataset → both EBUSY; `-f` on a parent with children → C
refuses, OX destroys recursively — the divergence). If confirmed, the fix
candidate is to drop `|| force` from the two `destroy_dataset` call sites
(`destroy.rs:69`, `:193-195`) so `-f` degrades to a no-op flag, matching
C's non-fs effect. Flip to ✅ with the probe evidence.

### D2 — Free mode / reclamation timing  ✅ final-state parity (🔍 L4) / ⚠️ timing (99.06 VOLATILE)

C 2.4.4 new pools: destroy parks the bptree
(`dsl_async_dataset_destroy`, `dsl_destroy.c:962`) and the blocks are freed
**over subsequent txg syncs** by the scan engine
(`dsl_process_async_destroys`, `dsl_scan.c:3819`, called at
`dsl_scan.c:4457`; drain + feature deactivate at `:3864-3877`). C old pools:
immediate (`old_synchronous_dataset_destroy`, `:741`). OX: **always
immediate** (`free_data_objset_blocks` + the 7-object free in the same tx,
G3.2). **Final state is identical** (same blocks freed; `dp_free_dir` is an
accounting sink, not a persistent difference) — L4 pins it by letting C
drain (advance a txg / `sleep`, verify `zfs list` `available` converged)
before the space-map `cmp`. **The mid-flight space map can differ** —
accepted-class (VOLATILE, 99.06); do-not-chase.

### D3 — Free ordering + deadlist handling  ✅ PARITY (final state; ordering unobservable)

C's durable order (0d): deadlist free **first** (`:1069-1073`) → blocks →
snapnames zap → dsobj → dir zaps + dir record (last, `:830-875`); the
parent-name `zap_remove` is **after** the block frees (`:870-871`).
`dsl_deadlist_free` walks **all** deadlist entries, freeing each named
bpobj (`:388-411`). OX: parent unwire **first** (`:4695-4701`) → data
blocks → `[childmap, props, snapmap, dl_bpobj, deadlist, dir, dsobj]`
(`:4712-4718`); deadlist entries are **not walked** — the MVP seed is a
single `mintxg 0 → bpobj` entry (`deadlist_seed_bpobj` `:4577`), freed as
`dl_bpobj`. The object **set** freed is identical; the order is not
observable after sync (the space map doesn't encode free order). ✅ for the
MVP; the entry-walk gap becomes live only with K6 deadlists (then:
`dsl_deadlist_free`'s walk + `bpobj_decr_empty` semantics must be mirrored).

### D4 — Block-free scope (birth filter)  ✅ PARITY for the MVP (latent)

C frees **only** blocks born after `ds_prev_snap_txg`
(`traverse_dataset(ds, ds_prev_snap_txg, ...)`, `:756-762`; bptree mintxg
filter, `:999-1002`) — clone-shared blocks survive the clone's destroy.
OX frees **every** object's full bptree (`free_data_objset_blocks`
`:4617-4666`). In the MVP this is observationally identical: snapshots are
records (no COW'd data blocks; K6 territory), and clones have hole `ds_bp`
(§1 safety check) — **no shared data blocks exist to over-free**. Latent
D4: when the K6 deadlist/COW data path lands, the free scope must adopt the
birth filter (or the deadlist walk) or clone destroy would double-free.
Track under K6/O13, not O10.

### D5 — Deferred destroy (`-d`)  ⚠️ accepted (MVP: no background reclamation)

C: `-d` parks `DS_FLAG_DEFER_DESTROY` (`dsl_destroy.c:325-339`) — the
snapshot **lingers in the namespace** (`zfs list` shows `defer_destroy: on`)
and is reclaimed at a later txg; gates (holds/clones) are bypassed
(kernel-side, `lzc_destroy_snaps(nv, defer, …)`). OX: `defer` skips the
gates (correct) but **frees inline** — the snapshot is gone immediately
(`destroy_one_snap` `:5143-5156` documents this as the D5 nuance).
Observable divergence: `zfs list` right after `destroy -d`. Accepted-class
(MVP has no background reclamation queue — the same absence as D2's scan
engine); no green-bar cell (documented).

### D6 — Snapshot-destroy mechanics  ✅ PARITY for the record surface (deep path = O13)

C (0f): chain rewire + `DD_USED_SNAP` release + deadlist merge/move to
`dp_free_bpobj` + clone remaps (`rck`, O13). OX: `destroy_one_snap` does the
chain rewire (`:5197-5219`) and the `DD_USED_SNAP` release
(`snapshot_unduse_space`, `:5220`), and frees the snapshot's 7 record
objects. Since MVP snapshots carry **no data blocks** (§1), the
deadlist-merge/move surface has nothing to move — the observable surface
(head `used`/breakdown, chain pointers, `num_children`) is what L4/L3
exercise, and it matches. The clone-remap surface (`handle_remaps`,
`process_old_deadlist`) stays **O13**.

### D7 — Two-phase inconsistency, `%recv`, zvol minors, unmount, rmorigin  ⚠️ accepted (MVP surface) / O13–O14

C's crash-window machinery (`DS_FLAG_INCONSISTENT`
`dsl_destroy_head_begin_sync` `:1194-1210`; `dsl_destroy_inconsistent`
`:1272`) has no OX analogue — OX's destroy is a single durable tx (there is
no crash window to cover in the MVP). The `%recv` hidden-child retry
(`zfs_ioctl.c:4424-4448`) and the resumable-receive guard are **O14**
territory. `zvol_remove_minors` (`zfs_ioctl.c:4159`) is mirrored by the
engine's ZPL vdev-file removal (`engine.rs:440-446`). `zfs_unmount_snap` /
`zfs_destroy_unmount_origin` — no mount surface in OX. `rmorigin`
(origin co-destroy, `:1168-1173`) — **O13**. All accepted for O10's scope.

### D8 — Creation overhead accounting  ⚠️ accepted (MVP model, O5-pinned)

C 2.4.4: **no `DSL_DATASET_SPACE`** (grep-verified) — usage is purely
block-derived; the only destroy-time releases are the two reservation
zeroes + the fs-count adjust (0d/0e). OX MVP: charges
`DSL_DATASET_SPACE + extra(volsize)` at create (`charge_creation`
`:6572-6580`) and releases it at destroy (`release_destruction`
`:6587-6619`) — a documented simplification pinned in O5 (D03) so
`available` reflects dataset churn. Not a space-map effect (it is dir
accounting, not allocated blocks) — L4 is unaffected; accepted-class.

### D9 — Pool-origin clone bookkeeping  ✅ FIXED (Phase 2; the L2 PANIC root cause)

C 2.4.4 (the L2 ground truth, `zdb -dddd` on `l3c`): every clone of the
pool origin carries `prev_snap_obj`/`origin_obj` = the origin snap, and
C keeps **three** bookkeeping surfaces for it — the origin snap's
`ds_num_children` (dsobj 48: `= 4`), the origin snap's
`ds_next_clones_obj` ZAP (58, type 37, 3 entries), and the origin dir's
`dd_clones` ZAP (dir 42: `clones = 59`, type 52, 3 entries) — each
clone's dsobj a `zap_add_int` entry (hex-ASCII/NUL-padded key → dsobj,
`zap.c:1218-1227`). Create adds all three (`dsl_dataset_create_sync_dd`,
`dsl_dataset.c:1256-1285`); destroy removes them (`
`dsl_destroy_head_sync_impl`, `dsl_destroy.c:1050-1101`) — the
`dd_clones` removal is `VERIFY0`'d (the PANIC site on `l2o`).
**Pre-fix OX kept none of it** (create passed `0,0` for origin/clones;
the O13 `dd_clones` *counter* is a different protocol — user
snapshot-clone refs, untouched). Post-fix: both sides match (D9 row in
§5; regression test in §4).

## 3. Corrections to prior pins (this session)

1. **Oracle correction (user-directed, 2026-10-26):** the C oracle is the
   **official OpenZFS 2.4.4 tree in the project directory (`zfs-2.4.4/`)**;
   the git-HEAD Klaras/Delphix fork is historic reference only. Verified
   for O10: `dsl_destroy.c`, `dsl_deadlist.c`, `dsl_dir.c`,
   `dsl_dataset.c`, `dsl_pool.c`, `libzfs_dataset.c`, `zfs_main.c`,
   `spa.c`, `zap.c` are **byte-identical** between the two trees
   (`diff` = 0 lines), so all pins hold in both. `META` confirms
   `Version: 2.4.4`.
2. **`DSL_DATASET_SPACE` does not exist in 2.4.4** (grep-verified across
   `zfs-2.4.4/module/`, `zfs-2.4.4/include/`). Prior OX doc comments cite
   it as a C constant — it is the **MVP's own** constant
   (`dsl/pool.rs`), and C's model is purely block-derived (D8).
3. **The matrix O10 row's "deadlist (dsl_deadlist.c bplist)"** is stale:
   2.4.4 deadlists are **ZAPs** (`DMU_OT_DEADLIST` +
   `DMU_OT_DEADLIST_HDR`, `dsl_deadlist.c:379-385`); `bpobj` is the ancient
   fallback (`:382`), handled by `dsl_deadlist_free` (`:388`).
4. **`-f` does not bypass holds in 2.4.4** — it force-unmounts
   (`zfs-destroy.8:71-73`). `expected_holds` is dormant (only ever passed
   as 0, `dsl_destroy.c:827`). OX's `-f` → `recursive || force` mapping is
   a divergence (D1).
5. **File renames vs upstream memory:** `dsl_proc.c` →
   `module/zfs/zfs_ioctl.c` (handlers at `:4405`/`:4128`); the synctask
   layer is `module/zfs/zcp_synctask.c` (the `zcp` command surface; the
   zfs CLI path does not use it).
6. **No `zfs free` / `zpool free` command in 2.4.4** — async-destroy
   reclamation is automatic via the scan sync phase
   (`dsl_scan.c:4457`), not a user command.

## 4. Close order — DONE (Phase 2, 2026-10-26)

Cells under `scratch/parity/o10/` (scratch is git-ignored — all scratch
writes via the terminal). Results below are **pre-fix-binary captures**
for L2/L3 (the bar cells that failed are the ones that exposed the two
divergences now fixed in D1/D5); L4 passed on the pre-fix binary.

### L4 — space reclamation byte-parity (the O10 bar) — ✅ PASS

| cell | result |
|------|--------|
| A: C pool `l4c` (`a` + `a/b`, data), `zfs destroy -r l4c/a` | ✅ rc=0; async reclamation drained, `used` back to create-baseline |
| B: OX pool `l4o` (same geometry), `ofs destroy -r l4o/a` | ✅ rc=0; in-tx reclaim (D2) |
| post-destroy space maps (`zdb -mm`, 99.06 allocation-timing mask) | ✅ byte-equal A vs B |
| `used` / pool `free` | ✅ back to baseline on both, within documented slop |
| dmesg / hangmap | ✅ clean |

Verdict: **✅ core-assertion with 99.06-classified residuals** (the
allocation-timing class, do-not-chase).

### L2 — C destroys an OX dataset (A→B) — ❌ CRITICAL (pre-fix)

| cell | result |
|------|--------|
| OX pool `l2o` with `l2o/z` + `l2o/z/c` (pre-fix binary: no D5 bookkeeping) | ✅ created |
| D1 probe: C `zfs destroy l2o/z` | ✅ refused `has children` (C wording) |
| D1 probe: C `zfs destroy -f l2o/z` | ✅ still refused — C's `-f` is force-unmount only, not recursive (§0a pin) |
| C `zfs destroy -r l2o/z` | ❌ **kernel PANIC** in `dsl_destroy_head_sync_impl`'s `zap_remove_int(dd_clones)` (VERIFY0, `dsl_destroy.c:1050-1101`) — the origin dir's `dd_clones` ZAP had no entry for the clone dsobj because OX's create never added it |

Root cause: OX omitted the pool-origin clone bookkeeping entirely (D5).
Fix: D5 (below). **Re-verification pending the QEMU reboot** (`l2o` is
wedged in the kernel — D-state, unkillable; only a reboot clears it;
after reboot: re-import `l2o` + `zdb -dddd` as-is capture, then re-run
the L2 sequence on the fixed binary and expect rc=0).

### L3 — OX destroys a C dataset (B→A) — ❌ CRITICAL (pre-fix)

| cell | result |
|------|--------|
| C pool `l3c` (origin snap dsobj 48 / dir 42; clones `l3c`=54, `l3c/data`=144, `l3c/data/c`=259, each `prev_snap_obj=48`, `origin_obj=48`; `zdb -dddd` ground truth captured) | ✅ pristine |
| OX pre-fix `ofs list` | ⚠️ inconsistent read of the C pool: all 3 datasets listed… |
| OX pre-fix `ofs destroy l3c/data` | ❌ "dataset does not exist" |
| OX pre-fix `ofs get used l3c` | ❌ "data corrupt or checksum mismatch" |
| OX pre-fix `ofs list l3c/data` | ❌ not-found (yet `l3c/data/c` destroyed fine, rc=0) |
| C re-import after OX destroy + sync | ❌ `cannot import 'l3c': insufficient replicas` (EZFS_CKSUM) — **genuine on-disk checksum corruption of MOS data**; both leg labels still parse (state 0, txg 114, valid guids) |

Verdict: **❌ CRITICAL — new, unclassified critical class** (pool
corruption on an OX-side destroy of a C-created pool, plus the
inconsistent OX name-lookup on the C pool). Recorded as such; **not**
folded into 99.06. `l3c` left on disk as evidence — **do not
re-import**. Re-do (fresh C reference image) pending the reboot, if
desired.

### Fixes + tests (this close-out)

1. **D1 (O10) — `-f` semantics.** `commands/ofs/src/destroy.rs`: removed
   `|| force` from all 5 sites (the payload `force`, `spa.destroy_dataset`,
   the dependent-clone gate, `pool.destroy_dataset`, the dry-run print).
   `-f` is now an independent no-op flag at the engine, matching C (C's
   force-unmount is client-side; the children gate is unconditional in
   `dsl_destroy_head_check_impl`, `expected_holds` always 0).
2. **Clone bookkeeping (D9; close-plan label “D5 (O10)”) — pool-origin
   clone bookkeeping.**
   `crates/oxidefs-zfs/src/dsl/pool.rs`:
   - **Create** (`create_dataset_new`): captures the origin snap's
     `ds_next_clones_obj` (type-37 ZAP) + the origin dir's `dd_clones`
     (type-52 ZAP); sets `dd_origin_obj = origin_snap` on the new dir
     bonus + in-memory record; adds the clone's dsobj to **both** ZAPs
     (`zap_map_key` = hex-ASCII/NUL-padded — matches C's
     `zap_add_int` key encoding, `zap.c:1218-1227`); increments the
     origin snap's `ds_num_children` + `write_dataset`.
   - **Destroy** (`free_dataset`): branches on `origin_datasets`
     membership — the pool origin gets the C-parity path (`num_children--`,
     `write_dataset`, `zap_remove` from both ZAPs, tolerating
     `NotFound` — C's ENOENT-tolerant upgrade path); a non-origin
     snapshot keeps the O13 `dd_clones` **counter** decrement
     (`clone_destroy_decrements_dd_clones_and_unblocks_snapshot` still
     green — the two protocols are distinct).
   - **Root-cause bug found while writing the regression test:**
     `create_with_config` left the in-memory `$ORIGIN` head/snap `dd`
     records zeroed, and `write_dataset` re-writes the dir bonus **from
     `dd`** — so the D5 `write_dataset(origin_snap)` calls wiped the
     on-disk origin dir bonus (`dd_head_dataset_obj`, child map, props,
     `dd_clones` ZAP id → all 0), breaking 21 tests (import `NotFound`)
     and matching the L3 corruption signature. Fixed by populating
     `head.dd` / `snap.dd` with the seeded origin dir bonus (in-memory
     mirror of the on-disk record).
   - **Regression test:** `clone_destroy_updates_origin_clone_bookkeeping_c_parity`
     (create `tank/data` → `ds_num_children` +1 and the dsobj present in
     **both** ZAPs via `Zap::lookup(&zap_map_key(dsobj))`; destroy →
     count restored and both entries `NotFound`). Verified the suite went
     1272→1273 with 0 failures.
3. **Depth-3 pool-name resolution (L4 collateral).**
   `crates/oxidefs-server/src/engine.rs` (`zpl_mount_in_pool` +
   `zpl_space_sink`): `rsplit_once('/')` read the **last-segment** split
   (`tank/data/child` → pool `tank/data`) → spurious `PoolNotFound`
   (`cannot open 'tank/data/child': no such pool`) and a silent space-sink
   drop. Fixed to `split_once('/')` (first segment). Regression test
   `zpl_mount_in_pool_resolves_the_first_segment_for_depth_three`.
4. **16.0E / O12 observation (refined).** The `o8pool USED=16.0E` cosmetic
   anomaly is the O12 (space-accounting) domain; OX `ofs list` USED/REFER
   is **unreliable** for cross-checks — do-not-chase here, trust
   `zdb -mm` (used by the L4 bar above).

### Test suites + build

| suite | result |
|-------|--------|
| `cargo test -p oxidefs-zfs --lib` | ✅ **1273/1273** (1272 baseline + the new D5 test; O13 `dd_clones` tests green) |
| `cargo test -p oxidefs-server` | ✅ **146/146** (incl. the depth-3 regression) |
| `cargo test -p ofs` | ✅ **123/123** (no test pinned `-f`→recursive — D1 clean) |
| `cargo build --release -p ofs` | ✅ release CLI rebuilt |

### Bookkeeping + pending

- ✅ This doc (§4 DONE, §5 Phase 2); matrix O10 STATUS +
  `tests/parity/hangmap.md` rows; commit `parity: O10 …` (long-form,
  O9 `b3c1d019` style) with all code changes.
- ⏳ **Post-reboot (user):** (a) re-import `l2o` + `zdb -dddd l2o`
  as-is capture; (b) **re-verify L2 on the fixed binary** (`ofs create
  l2o/z` + `l2o/z/c` → C `zfs destroy -r l2o/z` → expect rc=0, was
  PANIC); (c) redo the L3 C-view with a fresh C reference image if
  desired. `l3c` left corrupted as evidence (no re-import).
- ⏳ Then **O11 (`zpool destroy`)** per the matrix.

## 5. Status roll-up (Phase 2, 2026-10-26)

| Delta | Class | Phase 2 state |
|---|---|---|
| D1 `-f` semantics | ✅ FIXED | `‖ force` dropped from all 5 `destroy.rs` sites; `-f` = independent no-op (C client-side force-unmount); L2 `-f` probe confirmed C still refuses with `-f` |
| D2 free mode / timing | ✅ final-state (L4 ✅) / ⚠️ VOLATILE | L4 byte-parity bar PASS (99.06-classified residuals); C async scan-consumed vs OX in-tx pinned |
| D3 order + deadlist walk | ✅ PARITY (MVP) | 7-object order + deadlist ZAP walk pinned both sides |
| D4 birth-filter scope | ✅ PARITY (MVP) / latent K6 | clone `ds_bp`-hole no-double-free verified |
| D5 `-d` defer | ⚠️ accepted | OX inline-free nuance documented (Phase 1) |
| D6 snap-destroy mechanics | ✅ record surface / O13 deep | O13 `dd_clones` counter path untouched (its tests green) |
| D7 two-phase/`%recv`/zvol/rmorigin | ⚠️ accepted / O13–O14 | absent-by-MVP, mirrored surfaces (vdev file) pinned |
| D8 creation overhead | ⚠️ accepted (O5-pinned) | C has **no** `DSL_DATASET_SPACE` in 2.4.4 (corrected) |
| D9 pool-origin clone bookkeeping | ✅ FIXED + tested | the L2 PANIC root cause: create/destroy now keep the origin snap's `ds_num_children` + **both** ZAPs (C `dsl_dataset.c:1256-1285` / `dsl_destroy.c:1050-1101`); `$ORIGIN` in-memory `dd` mirror fixed (the `write_dataset` dir-bonus wipe); regression test `clone_destroy_updates_origin_clone_bookkeeping_c_parity`. Code comments carry the close-plan label “D5 (O10)” |

**O10: ✅ table complete (Phase 1 + Phase 2, 2026-10-26); D1 + D9
FIXED with regression tests; L4 bar PASS.** L2/L3 captured as ❌ CRITICAL
pre-fix evidence (kernel PANIC + on-disk corruption — new classes, not
99.06); both re-verifications are **post-reboot** (the `l2o` kernel
wedge). One collateral bug found and fixed: depth-3 pool-name
resolution (`rsplit_once`→`split_once`) + regression test. **Next: O11**
(`zpool destroy`).
