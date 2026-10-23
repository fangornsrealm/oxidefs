# L0 — O3 `zpool status` / `zpool get` / `zfs list` decision table

> Phase 1 (oracle extraction). Oracle = in-project `zfs-2.4.4/` (the
> production 2.4.4 build, git-ignored — read it with terminal `grep`/`sed`,
> not file tools). Every C decision below is cited to `file:line` in that tree.
> Status: ✅ pinned by an L4 test / L3 driver · ⚠️ documented deviation (pinned)
> · ❌ open (Rust must change) · n-a.
>
> **Direction:** O3 = **read-only parity** on the C-imported SPA pool
> `ctest2`: `opool status ctest2`, `opool get -p all ctest2`, and
> `ofs list ctest2`, each byte-identical to the matching C op. The `status` /
> `get` cells were already green from the O2 import cell (D9/D10 closed there);
> this session root-caused and closed the **two real `zfs list` deltas**:
> **AVAIL** (C `23.9M` / OX `47.9M`) and **MOUNTPOINT** (C `/ctest2` /
> OX `legacy`).
>
> Source of the live delta list: this session's `ofs list ctest2` probe —
> the two deltas above, both closed and re-verified byte-for-byte against
> `zfs list ctest2` (`ctest2 123K 23.9M 24K /ctest2`, 0-byte diff).

## 0. C's authoritative read path (O3)

C renders all three ops from the same space-accounting core. `zpool status`
and `zpool get -p all` are pool-scoped (`dsl_pool_space` / `zpool_prop_*`);
`zfs list` is dataset-scoped (`dsl_dataset_space` + the property table).

| # | C action | C site | OX site |
|---|----------|--------|---------|
| 1 | `zpool status` used/free/avail | `dsl_pool_space` (`dsl_pool.c`), `spa_get_dspace` | `Spa::status` (`spa/mod.rs`), `DslPool::free_space`/`used_space` |
| 2 | `zpool get -p all` prop table | `zpool_get` → `zpool_prop_*` (`libzfs_pool.c`) | `opool get` (`commands/opool/src/get.rs`) |
| 3 | `zfs list USED/REF` | `dsl_dataset_space` (`dsl_dataset.c`), `dd_used_bytes` | `dataset_rows` (`spa_engine.rs:1157`) |
| 4 | **`zfs list AVAIL`** | `dsl_get_available` (`dsl_dataset.c:2656`) | `dataset_available` (`dsl/pool.rs:6174`) |
| 5 | **`zfs list MOUNTPOINT`** | `dsl_get_mountpoint` (`dsl_dataset.c:2729`) | `display_mountpoint` (`engine.rs:1692`) |

### AVAIL formula chain (C, `ctest2`-probed)

`zfs list AVAIL` → `dsl_get_available` (`dsl_dataset.c:2656`) →
`dsl_dir_space_available(…, TRUE)` (`dsl_dir.c:1199`) → for the pool root,
`= dsl_pool_adjustedsize(pool, NORMAL) − used`, where
`dsl_pool_adjustedsize` (`dsl_pool.c:917`) =
`spa_get_dspace − checkpoint − deferred_frees − slop`. `slop` comes from
`spa_get_slop_space` (`spa_misc.c:1968`):

```
space = spa_rdspace;
slop  = MIN(space>>5, 128GB);
slop -= MIN(embedded_log, slop>>1);
slop  = MAX(slop, MIN(space>>1, 128MB));
```

For the small `ctest2` pool (size `50331648`, free `50205696`) the slop
collapses to `25165824` (half the pool), so **`avail = free − slop`** =
`50205696 − 25165824 = 25039872` (`23.9M`) — exactly `zfs get available`.
The write-gate figure (`dsl_pool_space_available`: `free − dirty −
reservations`) is a *different* surface and is **not** `zfs list AVAIL`.

### MOUNTPOINT default (C)

C registers the mountpoint default as `"/"` (`zfs_prop.c:583`,
`zprop_register_string(MOUNTPOINT, …, "/", …)`), and `dsl_get_mountpoint`
(`dsl_dataset.c:2729`) expands the stored `"/"` to `altroot + path`. So the
pool root reports `<altroot>/<pool>` — `/ctest2` for the C control
(`zfs get mountpoint ctest2` = `/ctest2`, *source: default*). An explicit
`legacy` / `none` is a **stored record**, never the default.

## 1. DELTA clusters (D1–D5)

### D1 — `zpool status`  ✅
Byte-identical to `zpool status ctest2` (re-probed this session, 0-byte
diff). The two O2 rendering deltas that touched `status` output are already
closed: **D9/O2** FEAT_DISABLED block (engine emits `feature_stats` —
`DslPool::feature_stats` + `Spa::status`) and **D10/O2** vdev naming
`mirror-<id>`. No new delta in O3. Inherited from
`o2_zpool_import.md` §D9/§D10.

### D2 — `zpool get -p all`  ✅
Byte-identical to `zpool get -p all ctest2` (re-probed, 0-byte diff). Pool
props render from the same `feature_stats` / space core as D1; no dataset
AVAIL/MOUNTPOINT surface is involved (that is `zfs`, not `zpool`). No delta.

### D3 — `zfs list AVAIL`  ✅ **Delta A, closed**
**Bug:** OX's SPA `zfs list` row printed `47.9M` (raw free) instead of C's
`23.9M`. Root cause: `dataset_rows` (`spa_engine.rs:1157`) sourced
`available` from the **write-gate** `space_available()` (`free − dirty −
reservations`), which on the fresh control pool equals raw free — a different
figure than C's `dsl_get_available` display. The separate-vdev renderer
(`engine.rs:1654`) already did it correctly.
**C authority:** `dsl_get_available` (`dsl_dataset.c:2656`) →
`dsl_dir_space_available(…, TRUE)` (`dsl_dir.c:1199`) → pool-root
`dsl_pool_adjustedsize − used` (`dsl_pool.c:917`), i.e. `free − slop` with
`slop` from `spa_get_slop_space` (`spa_misc.c:1968`). `ctest2`:
`50205696 − 25165824 = 25039872` = `23.9M`.
**OX already had the machinery:** `DslPool::slop_space` (`dsl/pool.rs:6071`),
`pool_available_base` (`:6088`), `dir_available_of` (`:6142`), and
`dataset_available(dsobj)` (`:6174`) — the Rust `dsl_get_available`.
**Fix:** `Spa::dataset_available(dsobj)` passthrough (`spa/mod.rs:2888`);
`dataset_rows` now emits `pool.spa.dataset_available(ds.dsobj)`
(`spa_engine.rs:~1171`), dropping the `space_available()` gate.
**Do not** "fix" AVAIL to `zpool get free` — match C's slop-adjusted
`dsl_get_available`.
**Pinned:** `list_rows_avail_is_slop_adjusted_and_root_mountpoint_is_pool_path`
(`spa_engine.rs:1679`) asserts `row.available == dataset_available(root_dsobj)`
and `row.available < free_space()`.

### D4 — `zfs list MOUNTPOINT`  ✅ **Delta B, closed**
**Bug:** OX's SPA root printed `legacy` instead of C's `/ctest2`. Root cause:
the property default was hardcoded `legacy` (`dsl/prop.rs:277`), and
`display_mountpoint` (`engine.rs:1692`) passed the default through verbatim.
OX's own `DslPool::create` sets the root's stored mountpoint to `"/"`
(`dsl/pool.rs:606`), which is why the separate-vdev pin
`list_rows_match_zfs_layout` passed while the **C-import** path (which never
sets it) fell back to the `legacy` default.
**C authority:** default is `"/"` (`zfs_prop.c:583`); `dsl_get_mountpoint`
(`dsl_dataset.c:2729`) expands stored `"/"` to `altroot + path` → `/<pool>`.
`legacy` is a valid *explicit* stored value, not the default.
**Fix:** `mountpoint` default `legacy` → `"/"` (`dsl/prop.rs:277`, C-cite
comment); `display_mountpoint` then expands `"/"` to the pool path. Updated
the prop test `get_returns_stored_then_default` (`dsl/prop.rs:1466`) to expect
`"/"`. `legacy` remains a valid explicit value (documented in
`get_usage.txt` / `inherit_usage.txt`).
**Pinned:** same L4 pin as D3 asserts `row.mountpoint == "/spapool"`; the prop
test asserts the default is now `"/"`.

### D5 — `zfs get` (dataset) open gap  ⚠️ **follow-up, out of O3 scope**
`ofs get <pool>/<ds>` cannot open the SPA pool `ctest2` ("dataset does not
exist"). This is a **separate pre-existing gap** in the dataset-get open path,
**not** part of the `zfs list` surface O3 covers (the `list` rows are sourced
directly from the durable `datasets()` table and are byte-identical). Noted,
not fixed here; tracked as a follow-up op.

## 2. Renderer / CLI exact sites

| concern | C site | OX site |
|---------|--------|---------|
| `zpool status` used/free/avail | `dsl_pool_space` (`dsl_pool.c`), `spa_get_dspace` | `Spa::status` (`spa/mod.rs`), `DslPool::free_space`/`used_space` |
| `zpool get -p all` | `zpool_get` → `zpool_prop_*` | `commands/opool/src/get.rs` |
| `zfs list AVAIL` | `dsl_get_available` (`dsl_dataset.c:2656`), `dsl_dir.c:1199`, `dsl_pool.c:917`, `spa_misc.c:1968` | `DslPool::dataset_available` (`dsl/pool.rs:6174`); emit `spa_engine.rs:~1171`; passthrough `spa/mod.rs:2888` |
| write-gate (≠ AVAIL) | `dsl_pool_space_available` | `DslPool::space_available` (`dsl/pool.rs:6030`) |
| `zfs list MOUNTPOINT` | `zfs_prop.c:583`, `dsl_get_mountpoint` (`dsl_dataset.c:2729`) | default `dsl/prop.rs:277`; render `display_mountpoint` (`engine.rs:1692`) |
| separate-vdev `dataset_rows` | (same AVAIL core) | `engine.rs:1654` (already correct — the model) |

## 3. Close order (all closed this session)

1. **D3 (Delta A, AVAIL):** `Spa::dataset_available` passthrough
   (`spa/mod.rs:2888`); `dataset_rows` emits `dataset_available(ds.dsobj)`
   (`spa_engine.rs:~1171`) in place of the `space_available()` gate.
2. **D4 (Delta B, MOUNTPOINT):** prop default `legacy` → `"/"`
   (`dsl/prop.rs:277`, C-cite comment); prop test updated to expect `"/"`
   (`dsl/prop.rs:1466`).
3. **L4 pin:** `list_rows_avail_is_slop_adjusted_and_root_mountpoint_is_pool_path`
   (`spa_engine.rs:1679`) — `available == dataset_available(root)` and `<
   free`, `mountpoint == "/<pool>"`.
4. **Rebuild + live re-probe:** `cargo build --release -p ofs -p opool`;
   `ofs list ctest2` byte-identical to `zfs list ctest2`; `opool status` /
   `opool get -p all` re-confirmed byte-identical (no regression).
5. Docs + plan matrix (this file + `99_PLAN_parity_ops_matrix.md` O3 + STATUS).

## 4. Status roll-up (updated 2026-10-21)

| cluster | status |
|---------|--------|
| D1 `zpool status` | ✅ byte-identical (D9/D10 closed in O2) |
| D2 `zpool get -p all` | ✅ byte-identical |
| D3 `zfs list AVAIL` (Delta A) | ✅ CLOSED — `free − slop` = `dsl_get_available` |
| D4 `zfs list MOUNTPOINT` (Delta B) | ✅ CLOSED — `"/"` default → `dsl_get_mountpoint` → `/<pool>` |
| D5 `zfs get` (dataset) open gap | ⚠️ follow-up op (outside `zfs list` scope) |

**O3: `zfs list` cell complete.** `ofs list ctest2` byte-identical to
`zfs list ctest2` (`ctest2 123K 23.9M 24K /ctest2`, 0-byte diff);
`opool status` and `opool get -p all` re-confirmed byte-identical. Test
counts: `oxidefs-zfs --lib` **1252** passed; `oxidefs-server` **137** passed
(136 + new pin); `oxidefs-user` **35** passed; `opool --bins` **36** passed.
One residual: **D5** — the `zfs get` dataset open-gap on the SPA pool
(tracked as a follow-up op, not an O3 `zfs list` delta).
