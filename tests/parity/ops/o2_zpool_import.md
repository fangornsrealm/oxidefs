# L0 — O2 `zpool import` decision table

> Phase 1 (oracle extraction). Oracle = in-project `zfs-2.4.4/` (the production
> 2.4.4 build, git-ignored — read it with terminal `grep`/`sed`, not file tools).
> Every C decision below is cited to `file:line` in that tree. Status: ✅ pinned
> by an L4 test / L3 driver · ⚠️ documented deviation (pinned) · ❌ open (Rust
> must change) · n-a.
>
> **Direction:** O2 L3 = **OX imports a C-created pool** (`ctest2`, the L0/L1
> control) and renders `status` / `get -p all`. The reverse (C imports OX) is
> the O1 L2 gate (see `o1_zpool_create.md` §5). Driver:
> `tests/parity/o2_cross_import.sh` (15/15 PASS, 2026-10-21).
>
> Source of the live delta list: this session's two rendering deltas
> (FEAT_DISABLED block + bare-`mirror`/`mirror-1` naming), both closed and
> re-verified byte-for-byte against `zpool status ctest2`.

## 0. C's authoritative import sequence (O2)

C `zpool import` (list mode = the tryimport candidates; named = the import)
flows through the load path. OX's engine path is `Spa::import_opts`
(`crates/oxidefs-zfs/src/spa/mod.rs:850`) behind `SpaPool::import`
(`crates/oxidefs-server/src/spa_engine.rs:506`), driven by `opool import` /
`opool tryimport` (`commands/opool/src/import.rs:13` / `:128`).

| # | C action | C site | OX site |
|---|----------|--------|---------|
| 1 | enumerate candidate labels in `-d` dir | `lib/libzfs/libzfs_import.c:154` (`vdev_label` scan) | `list_pool_devices` `import.rs:158` |
| 2 | select by name / unique candidate | `libzfs_import.c:244-300` | `SpaPool::import` `spa_engine.rs:523-541` |
| 3 | guid match (`zc_guid` vs label `pool_guid`) | `libzfs_import.c:306-310` | `import_opts` guid check `spa/mod.rs:883-887` |
| 4 | **active** check (`ZFS_IOC_POOL_STATS`, host-scoped) | `lib/libzpool/util.c:~360` (`pool_active`), `libzfs_import.c:280` (`zpool_in_use`) | label-state gate `spa/mod.rs:892-894` (⚠️ D2) |
| 5 | namespace EEXIST (pool name free) | `spa.c` `spa_import` EEXIST | `spa_engine.rs:551` |
| 6 | load best config + vdev tree (root or top) | `vdev.c` `vdev_alloc`, `vdev_config_parse` | `import_opts` root/top unwrap `spa/mod.rs:924-957` |
| 7 | **version gate** (reject unsupported) | `spa.c:4837` (`SPA_VERSION_IS_SUPPORTED`) | ⚠️ none (D5) |
| 8 | **feature gate** (reject unsupported) | `spa.c:4895`, `spa.c:5254` | ⚠️ none (D4) |
| 9 | guid-sum invariant (`BAD_GUID_SUM`) | `spa.c` `spa_load` `spa.c:3655` | `import_opts` `spa/mod.rs:959-966`, `:1063` |
| 10 | best uberblock across leaves (ashift) | `vdev_uberblock_load` | `import_opts` `spa/mod.rs:1015-1047` |
| 11 | register (name → leaf paths) | `spa_pools` (n/a, kernel) | `spa_engine.rs:623-628` |

C's `status`/import-list vdev naming is **purely renderer-side**:
`zpool_vdev_name` (`lib/libzfs/libzfs_pool.c:4531`) appends `-{id}` under
`VDEV_NAME_TYPE_ID` (the block at `:4621-4628`), where `id = ZPOOL_CONFIG_ID`.
The `id` is stamped at parse time as the vdev's **sibling position** —
`vdev_alloc` (`module/zfs/vdev.c:821`) `VERIFY`s `label_id == id`.

## 1. DELTA clusters (D1–D10)

### D1 — best-uberblock selection (ashift candidates)  ✅
C loads each UB slot with the pool's real `ashift` and keeps the best valid
uberblock. OX: `import_opts` probes `ashift_candidates(c_ashift_hint)` across
**every** leaf and keeps the max by `Uberblock::compare`
(`spa/mod.rs:1015-1047`), then applies the winning ashift to all leaves
(`:1052-1059`). Pinned by the L3 driver (imports the C control's 64M mirror
cleanly). No delta.

### D2 — active / `-F` (state) gating  ✅ (documented deviation, pinned)
C decides "active" via `pool_active` → `ZFS_IOC_POOL_STATS`
(`libzpool/util.c:~360`), a **host-scoped** check (is the pool open *on this
host*?), consulted through `zpool_in_use` (`libzfs_import.c:280`). OX gates on
the **label's own `state` field**: `!force && state == POOL_STATE_ACTIVE` →
`TemporarilyUnavailable` (`spa/mod.rs:892-894`); a `POOL_STATE_DESTROYED`
pool never imports (`:902-904`). **Deviation:** OX has no `ZFS_IOC_POOL_STATS`
host query — it trusts the label state. For the cross-import cell this is
correct (the C control's labels are ACTIVE → refused; `-F` forces), and it is
pinned by `import_refuses_active_pool_without_force` (`spa_engine.rs:1435`).
Also refuses a destroyed pool where C's non-`-D` path does too.

### D3 — guid match + guid-sum invariant  ✅
C cross-checks the userland guid against the label and enforces
`BAD_GUID_SUM`. OX: `expect_guid != pool_guid` → `InvalidArgument`
(`spa/mod.rs:883-887`); rebuilt bottom-up `guid_sum` must equal
`ub.ub_guid_sum` else reject (`:959-966`, `:1063`). Pinned by the L3 driver
(guid `15162924666093811171` matches; import succeeds). No delta.

### D4 — import feature gate  ⚠️ LENIENT (deviation, pinned)
C **rejects** a pool whose features the module can't support:
`spa.c:4895` (`some features are unsupported`, `VDEV_AUX_UNSUP_FEAT`, ENOTSUP)
and `spa.c:5254` (`pool uses unsupported features`). OX `import_opts` performs
**no** feature gate — it imports whatever the labels describe. **Deviation:**
OX is lenient on the import feature gate. Pinned (accepted): a C 2.4.4 pool
uses only features OX's 47-entry table covers, so the leniency is inert for
the L2/L3 cells; a future feature-incompatible pool would import on OX where
C refuses — tracked, not blocked.

### D5 — version gate  ⚠️ LENIENT (deviation, pinned)
C **rejects** an unsupported pool version: `spa.c:4837`
(`version %llu is not supported`, `VDEV_AUX_VERSION_NEWER`, ENOTSUP). OX
`import_opts` performs **no** version gate. **Deviation:** OX is lenient on
the version gate. Pinned (accepted): same inertness as D4 for the 2.4.4
control; a newer-version pool would import on OX where C refuses — tracked.

### D6 — L2/L3 cross-direction cell  ✅
- **L3 (OX imports C):** ✅ green — `o2_cross_import.sh` 15/15 (tryimport →
  refuse → `-F` import → `status`/`get` parity).
- **L2 (C imports OX):** see `o1_zpool_create.md` §5 (import gate ✅ on the D5
  pool; `zfs create` blocked by the OX-state `txg_sync`/`dbuf_write` crash
  class, INCIDENT 2 — not an import delta).
Both directions are rendering-consistent now that D9/D10 are closed.

### D7 — P07AB import traces  ✅
The import path emits `crate::p07ab!` diagnostics (guid-sum, `build_node`,
name/pool_guid/txg — `spa/mod.rs:864-953`, `:1063-1075`, `:3024-3040`). These
are **silent by default** and re-enabled only under `OFS_DEBUG_P07AB`
(`crates/oxidefs-zfs/src/lib.rs:64`, `:67`). C's `zpool` is silent on
success; OX matches (no stderr noise in the L3 driver). No delta.

### D8 — rename import  ✅
C `zpool import [newname]` renames the target namespace. OX: `rename` param
selects the final name, distinct from the label name (`spa/mod.rs:907-910`),
namespace EEXIST on the **final** name (`spa_engine.rs:551`). Pinned by the
import path + `import_refuses_active_pool_without_force` harness. No delta.

### D9 — status FEAT_DISABLED block (feature_stats)  ✅ **Delta A, closed**
**Bug:** OX's `zpool status` always printed the
`status: Some supported and requested features are not enabled on the pool.`
block (`pool.rs:706`). Root cause: the renderer's `has_disabled_feature`
(`pool.rs:494`) returns `None => true` when the config has no `feature_stats`,
and **no engine path ever set `feature_stats`** — so the branch fired always.
**C authority:** `zpool status` reads `ZPOOL_CONFIG_FEATURE_STATS`
(`"feature_stats"`, `include/sys/fs/zfs.h:862`), populated by
`spa_add_feature_stats` → `spa_feature_stats_from_disk` (`spa.c:6719`), which
drains **both** feature ZAPs (`spa_feat_for_read_obj`, `spa_feat_for_write_obj`)
into an nvlist of `feature GUID → refcount (u64)` (`nvlist_add_uint64(name,
first_integer)`). The libzfs gate (`zpool_status_reason`,
`libzfs_status.c:463`) only suppresses the block when the pool is
feature-capable (`version >= SPA_VERSION_FEATURES` = 5000) **and**
`feature_stats` carries ≥ the build's feature count (47).
**Fix (engine):** `DslPool::feature_stats(txg)` (`dsl/pool.rs:~1924`) opens the
MOS pool dir (obj 1 = `DMU_POOL_DIRECTORY_OBJECT`, `include/sys/dmu.h:382`),
reads `features_for_read`/`features_for_write`, and drains both ZAP cursors
into the nvlist. Emitted in `Spa::status()` (`spa/mod.rs:2613`); a read failure
**omits the key** (C-equivalent: a pre-features/broken pool shows the block),
keeping `status()` infallible.
**Pinned:** `feature_stats_is_the_union_of_both_feature_zaps`
(`dsl/pool.rs:8624`); `o2_full_feature_stats_hides_feat_disabled_block`
(`pool.rs:920`), `o2_absent_feature_stats_shows_feat_disabled_block`
(`pool.rs:929`), `o2_partial_feature_stats_shows_feat_disabled_block`
(`pool.rs:938`). Live: `opool status ctest2` no longer shows the block.

### D10 — vdev naming (`mirror-<id>`, TYPE_ID)  ✅ **Delta B, closed**
**Bug (status):** OX printed a bare `mirror` for the path-less top vdev —
`vdev_name` (`pool.rs:333`) fell through to the bare type, dropping the
`-{id}` suffix. **Bug (import list):** OX printed `mirror-1` —
`walk_import_rows` (`export.rs:240`) did `id + 1` (a refuted "label table
omits the root" theory). **C authority:** `zpool_vdev_name`
(`libzfs_pool.c:4531`) names a path-less vdev `<type>` (raidz adds `nparity`)
and, under `VDEV_NAME_TYPE_ID`, appends `-{ZPOOL_CONFIG_ID}`
(`libzfs_pool.c:4621-4628`). `id` is the vdev's **sibling position** in the
parent's children array; `vdev_alloc` (`vdev.c:821`) `VERIFY`s
`label_id == parse-index`. `VDEV_NAME_TYPE_ID` is OR'd in by **both** the
status and import-list child-name paths.
**Fix (renderers):** `vdev_name` appends `-{id}` when the `id` key is present
(`pool.rs:366-368`); `walk_import_rows` uses `id` **verbatim** (`export.rs:247`).
**Label `id` values were already C-correct and were NOT changed** — the suffix
is purely renderer-side.
**Pinned:** `vdev_name_type_id_suffix` (`pool.rs:851`);
`walk_import_rows_uses_the_label_id_verbatim` (`export.rs:326`),
`walk_import_rows_two_tops_are_id_0_and_1` (`export.rs:337`). Live: both
`opool status` and `opool tryimport -d` print `mirror-0`.

## 2. Renderer / CLI exact sites

| concern | C site | OX site |
|---------|--------|---------|
| `feature_stats` build | `spa.c:6719`, `spa.c:6773` | `dsl/pool.rs:~1924`; emit `spa/mod.rs:2613` |
| FEAT_DISABLED gate | `libzfs_status.c:463` | `pool.rs:494` (`None => true`), `:706` (block) |
| feature-count threshold (47) | build feature table | `pool.rs:484` (`ZPOOL_FEATURE_STATS_REQUIRED`) |
| version threshold (5000) | `SPA_VERSION_FEATURES` | `pool.rs:474` |
| vdev name `-{id}` | `libzfs_pool.c:4531`, `:4621` | `pool.rs:333`, `:366` |
| import-list rows | `zpool_main.c` `print_import_config` | `export.rs:184` (`render_import_block`), `:240` (`walk_import_rows`) |
| import `-d` required (engine) | `zpool import -d` | `import.rs:56`, `:137` |
| best-ub + ashift | `vdev_uberblock_load` | `spa/mod.rs:1015-1059` |
| guid / guid-sum | `spa.c:3655` | `spa/mod.rs:883`, `:1063` |
| active / `-F` | `util.c:~360`, `libzfs_import.c:280` | `spa/mod.rs:892` |
| P07AB trace gate | (n/a) | `lib.rs:64` (`OFS_DEBUG_P07AB`) |

## 3. Label `id` semantics (do-not-change)

The label's per-vdev `id` is the **sibling position** in the parent's children
array. C enforces this at load: `vdev_alloc` (`vdev.c:821`) `VERIFY`s
`label_id == parse-loop-index`; a mismatch is `EINVAL`. **Do not renumber the
label ids to fix display** — the display suffix is renderer-side only
(`zpool_vdev_name` `VDEV_NAME_TYPE_ID`). OX's `node_config` sibling-position
ids are already C-correct.

## 4. Close order (all closed this session)

1. **D9** (Delta A): engine `feature_stats` + `Spa::status` emission + 4 pins.
2. **D10** (Delta B): `vdev_name` `-{id}` suffix + `walk_import_rows` verbatim
   id + 3 pins; fix the stale `export.rs` comment (cite `zpool_vdev_name`
   `VDEV_NAME_TYPE_ID` + `vdev.c:821`).
3. **Rebuild + live re-probe:** `cargo build --release -p opool`;
   `OFS_ROOT=… opool status ctest2` (no FEAT block, `mirror-0`);
   `opool tryimport -d …` (`mirror-0`).
4. **L3 driver:** `tests/parity/o2_cross_import.sh` (15/15 PASS, exit 0).
5. Docs + plan matrix (this file + `99_PLAN_parity_ops_matrix.md`).

## 5. Status roll-up (updated 2026-10-21)

| cluster | status |
|---------|--------|
| D1 best-ub selection | ✅ (L3 driver) |
| D2 active / `-F` gating | ✅ pinned (deviation: label-state, not `ZFS_IOC_POOL_STATS` host query) |
| D3 guid match + guid-sum | ✅ (L3 driver) |
| D4 import feature gate | ⚠️ LENIENT (deviation, pinned; inert for 2.4.4) |
| D5 version gate | ⚠️ LENIENT (deviation, pinned; inert for 2.4.4) |
| D6 L2/L3 cross-direction | ✅ (L3 15/15; L2 import ✅, see o1 §5) |
| D7 P07AB traces | ✅ silent by default |
| D8 rename import | ✅ |
| D9 FEAT_DISABLED block (Delta A) | ✅ CLOSED — `feature_stats` emitted, block suppressed on healthy pool |
| D10 vdev naming TYPE_ID (Delta B) | ✅ CLOSED — `mirror-<id>` in status + import list |

**O2: import cell complete.** L3 driver green (15/15). Test counts:
`oxidefs-zfs --lib` **1252** passed; `oxidefs-user` **35** passed;
`opool --bin opool` **36** passed. Live `opool status ctest2` is
byte-identical to `zpool status ctest2` (0-byte diff). Residuals are two
**accepted, pinned leniencies** (D4/D5) that are inert for the 2.4.4 control
but would diverge on a feature-/version-incompatible pool — tracked, not
blocked.
