# L0 — O1 `zpool create` decision table

> Phase 1 (oracle extraction). Oracle = in-project `zfs-2.4.4/` (the production
> 2.4.4 build; it carries the Klaras/Delphix extensions that are compiled into
> the shipped module — `com.delphix:*` / `com.klarasystems:*`). Every C decision
> below is cited to `file:line` in that tree. Status: ✅ pinned by an L4 test /
> ❌ open (Rust must change) / n-a.
>
> Source of the delta list: `scratch/parity/diffs/ox_create_10207_vs_refc.txt`
> (DELTA=22). C reference pool: `refc` (64M mirror, fresh, quiesced). OX pool:
> `ctest2` (same geometry). Both captured with the verified `decode_mos.py`.

## 0. C's authoritative object-creation sequence (O1)

`dsl_pool_create()` — `module/zfs/dsl_pool.c:477-560`:

| # | C action | C site | on-disk result |
|---|----------|--------|----------------|
| 1 | `dmu_objset_create_impl(DMU_OST_META)` | `dsl_pool.c:494` | MOS objset: objset_phys + meta dnode + ZIL |
| 2 | `zap_create_claim(DMU_POOL_DIRECTORY_OBJECT, DMU_OT_OBJECT_DIRECTORY)` | `dsl_pool.c:499` | pool dir **obj 1** (OBJ_DIR) |
| 3 | `dsl_scan_init()` | `dsl_pool.c:504` | scan structures |
| 4 | `dsl_dir_create_sync(dp,NULL,NULL)` | `dsl_pool.c:507` | **root dir** (DSL_DIR) |
| 5 | `dsl_dir_create_sync(dp,root,MOS_DIR_NAME)` | `dsl_pool.c:512` | `$MOS` dir (DSL_DIR) |
| 6 | `dsl_dir_create_sync(dp,root,FREE_DIR_NAME)` + `bpobj_alloc` + `zap_add(DMU_POOL_FREE_BPOBJ)` | `dsl_pool.c:518-526` | `$FREE` dir (DSL_DIR) + **free_bpobj** (BPOBJ) |
| 7 | `dsl_pool_create_origin()` | `dsl_pool.c:532` → `dsl_pool.c:1170-1189` | **$ORIGIN** ds (DSL_DATASET) + its snapshot (DSL_DATASET) + **DSL_CLONES** + **NEXT_CLONES** |
| 8 | `spa_feature_create_zap_objects()` | `dsl_pool.c:539` | feature ZAPs: `features_for_read`, `features_for_write`, `feature_descriptions`, `feature_enabled_txg` (ZAP-META) |
| 9 | `dsl_dataset_create_sync_dd(root,NULL,dcp,0)` | `dsl_pool.c:546` | **root dataset** (DSL_DATASET) + dir/props/snapmap |
| 10 | `dmu_objset_create_impl(DMU_OST_ZFS)` | `dsl_pool.c:552` | root objset |
| 11 | SPA pool-dir extras (below §2) | `spa.c` | `history`, `checksum_salt`, `txg_log_time:*`, `vdev_zap_map`, `log_spacemap_zap` |

C's fresh-pool object map (measured, `caps/c_fresh_refc.json`, 47 decoded):
`OBJ_DIR:1  DSL_DIR:4  DSL_PROPS:4  DSL_DIR_CHILD_MAP:4  BPOBJ:4  DSL_DATASET:2
DSL_DS_SNAP_MAP:2  DEADLIST:3  ZAP-META:11  NEXT_CLONES:1  DSL_CLONES:1
SPA_HISTORY:1  PACKED_NVL:1  OBJ_ARRAY:1  SPACE_MAP:6  UINT64-META:1`
C pool-dir (obj 1) entries: `config, creation_version, deflate, feature_*,
free_bpobj, root_dataset, sync_bplist, history, org.illumos:checksum_salt,
com.delphix:log_spacemap_zap, com.delphix:vdev_zap_map,
com.klarasystems:txg_log_time:{minutes,days,months}`.

OX measured (`caps/ox_create_10207.json`, 32 decoded):
`OBJ_DIR:1 DSL_DIR:4 DSL_PROPS:4 DSL_DIR_CHILD_MAP:4 BPOBJ:4 DSL_DATASET:3
DSL_DS_SNAP_MAP:2 DEADLIST:3 ZAP-META:4 OBJ_ARRAY:1 SPACE_MAP:1`.
OX pool-dir (obj 1) entries: **no** `history`, **no** `checksum_salt`, **no**
`log_spacemap_zap`, **no** `vdev_zap_map`, **no** `txg_log_time:*`.

## 1. DELTA clusters (the 22 lines)

### D1 — Delphix/Klaras pool-dir entries + objects  ❌ OPEN (real gap)
C creates five pool-dir entries + backing objects that OX never writes:

| key | C value (obj) | C site | status |
|-----|---------------|--------|--------|
| `history` (SPA_HISTORY) | 60 | `dsl_pool.c` via `spa_history_create` (spa.c) | ❌ OX: absent |
| `org.illumos:checksum_salt` | 239 | `spa.c:5329-5335` (`DMU_POOL_CHECKSUM_SALT`, `random_get_pseudo_bytes`) | ❌ OX: absent |
| `com.klarasystems:txg_log_time:{minutes,days,months}` | 0,0,0 | `spa.c:2189-2195` (`DMU_POOL_TXG_LOG_TIME_*`, dmu.h:417-419) | ❌ OX: absent |
| `com.delphix:vdev_zap_map` | 128 | `spa.c:10291` (`zap_create_link(DMU_OTN_ZAP_METADATA, …, DMU_POOL_VDEV_ZAP_MAP)`), dmu.h:410 | ❌ OX: absent |
| `com.delphix:log_spacemap_zap` | 134 | `spa.c` `spa_log_sm_*` / `metaslab.c:4307` (`spa_generate_syncing_log_sm`) | ❌ OX: absent |

Accounting: these account for the type-count DELTAs `SPA_HISTORY 0/1`,
`UINT64-META 0/1`, part of `ZAP-META 4/11`, and the pool-dir field-set DELTA.
Rust sites: `dsl/pool.rs` (pool-dir write) + a new `spa` pool-dir-extra path.
**Gate:** none of these require C to import OX; they are pure OX-write gaps.
But until they exist, `zpool get feature@*` / `zdb` on an OX pool will report
the pool as missing vendor state — treat as **must-close before L2/L3**.

### D2 — per-vdev ZAPs (config_nvlist)  ❌ OPEN (real gap)
C stores, in `config_nvlist`:
- `com.klarasystems:vdev_zap_root` = 129 (zfs.h:860)
- `com.delphix:vdev_zap_top` = 130 (zfs.h:861)
- `com.delphix:vdev_zap_leaf` = 131, 132 (zfs.h:862)
- `com.delphix:has_per_vdev_zaps` (zfs.h:867)

C site: `vdev_construct_zaps()` (spa.c:~10295) + `spa_config_generate()`.
OX writes none of these → the 5 `config_nvlist…vdev_zap_*` DELTA lines.
Rust site: `spa/` config-nvlist assembly + a `vdev_construct_zaps` equivalent.

### D3 — metadata LZ4 compression  ❌ OPEN (real gap)
C writes MOS blocks **LZ4-compressed**: rootbp `comp=15` (`ZIO_COMPRESS_LZ4`,
`include/sys/zio_compress.h:57`), `asize(0x200) < lsize(0x1000)`; meta-dnode
b0 `lsize=0x20000` stored as `asize=0x400`. Verified: 3 identical DVA copies of
a 512B LZ4 block that decompresses to 4KB (see capture).
OX writes `comp=2` (`ZIO_COMPRESS_OFF`, zio_compress.h:44), `asize==lsize`
(uncompressed). → `selection.rootbp.comp 2/15`.
Rust site: block write path (`dmu/`, `dmu/dnode.rs` sync) — OX must LZ4-compress
metadata blocks and set `bp_compress=15`, `psize=asize=compressed`, keep
`lsize` logical. **High risk:** this is a write-path change; validate with L4
pins (compress a known block, assert bytes) before any C probe.

### D4 — 3-DVA blkptr  ❌ OPEN (format)
`blkptr_t` is 128B with **3 fixed DVAs** (`include/sys/spa.h:361-375`,
`SPA_DVAS_PER_BP=3`). C's rootbp has all 3 DVAs populated (identical 512B
copies at 0x12800 / 0x1012800 / 0x2012800, 16MB apart). OX populates 1.
→ `selection.rootbp.nv_dva 1/3`. This is the fork's allocation model (3 copies /
gang); OX's allocator currently emits 1. **Must match** for C to read OX blocks.

### D5 — dataset structure: $ORIGIN + snapshot + clones  ❌ OPEN (real gap)
C: `dsl_pool_create_origin` creates `$ORIGIN` (obj 45, `prev_snap=48`) + its
snapshot (obj 48) + `DSL_CLONES`(59) + `NEXT_CLONES`(58) → **DSL_DATASET=2**.
OX: creates `$ORIGIN` only (obj 12), no snapshot, no clones → **DSL_DATASET=3**
(OX's extra dataset is its single `$ORIGIN`; C splits it into ds + snap and
adds the two clone bookkeeping objects). → `type count DSL_DATASET 3/2`,
`DSL_CLONES 0/1`, `NEXT_CLONES 0/1`.
Rust site: `dsl/pool.rs` origin creation + `dsl/clone.rs`.

### D6 — object count / meta-dnode level growth  ⚠️ CONSEQUENTIAL
`mos.meta_dnode.nlevels 1/2`, `nblkptr 2/3`, `maxblkid 1/8`, `used 0x38e60/0x3c00`
and `mos.object_count 33/258`. These flow from D1+D2+D5 (C has more objects and
a larger dnode-array block, forcing a 2-level meta dnode). **Do not chase these
directly** — close D1/D2/D5 first, then re-diff; these should converge.

### D7 — metaslab / space-map count  ⚠️ PARTIAL
`metaslab_array 1 SM [32] vs 3 SMs [139,138,136]`, `SPACE_MAP 1/6`. C allocates
one SM per used metaslab (+ log-SM). OX allocates 1. Partially consequential
(D6), partially a real gap (D1 log-SM). Re-diff after D1/D6.

### D8 — pool name  HARNESS (not a code gap)
`label_nvlist.name ctest2 vs refc`, `config_nvlist.name`, `config_nvlist[name]`.
The C control pool was named `refc` while the OX pool is `ctest2`. Per the
plan's determinism rule (section 3) both sides must use the **same** pool name.
**Fix:** create the C control pool as `ctest2` (matrix.sh already uses
`POOL=ctest2` for OX). Not a Rust defect.

## 2. C-side pool-dir extras — exact write sites (for D1/D2)

| entry | value | C site |
|-------|-------|--------|
| `checksum_salt` | 256-bit random | `spa.c:5329-5335` |
| `txg_log_time:minutes/days/months` | 0,0,0 | `spa.c:2189-2195` |
| `vdev_zap_map` | ZAP (DMU_OTN_ZAP_METADATA) | `spa.c:10260-10291` |
| `log_spacemap_zap` | ZAP | `metaslab.c:4307` (`spa_generate_syncing_log_sm`) |
| `history` | SPA_HISTORY | `dsl_pool.c` -> `spa_history_create` |
| `config` (nvlist) | packed nvlist | `spa.c:5419` (`spa_dir_prop`) |

## 3. Feature / refcount notes (P1)

Feature ZAPs already MATCH (for_read 25, for_write 22, descriptions 47,
enabled_txg 42). The remaining feature-surface work is the **vendor** pool-dir
entries (D1) — they are not in the standard feature tables.

## 4. Close order (recommended)

1. **D8** (harness): re-create C control pool as `ctest2` -> removes 3 name DELTAs.
2. **D1** (pool-dir extras): `history`, `checksum_salt`, `txg_log_time:*`,
   `vdev_zap_map`, `log_spacemap_zap` + L4 pins. (pure OX-write, safe)
3. **D5** (origin + snapshot + clones) + L4 pins.
4. **D2** (per-vdev ZAPs in config_nvlist) + L4 pins.
5. **D3** (LZ4 metadata compression) — write-path; L4 byte-pins first.
6. **D4** (3-DVA blkptr) — allocator; L4 byte-pins first.
7. **Re-diff** -> D6/D7 should converge; if not, they become their own clusters.
8. **L2 gate** (C imports OX) — only after 1-7 green and L4 pins pass; fresh
   image, `timeout 30`, dmesg scan, bisect Rust-side on failure.

## 5. Status roll-up (updated 2026-10-20)

| cluster | status |
|---------|--------|
| D1 pool-dir extras | ✅ CLOSED (L1+L4) — pool-dir field set byte-identical incl. `log_spacemap_zap`/`vdev_zap_map`/`txg_log_time:*` |
| D2 per-vdev zaps | ✅ CLOSED (L1+L4) |
| D3 LZ4 metadata | ✅ CLOSED (L1+L4) — `selection.rootbp.comp` MATCH 15 |
| D4 3-DVA blkptr | ✅ CLOSED (L1+L4) — `selection.rootbp.nv_dva` MATCH 3 |
| D5 origin+snapshot+clones | ✅ CLOSED (L1+L4) — `99.03` |
| D6 object/dnode-level | ⚠️ ALLOCATION-DEPENDENT — not a structural gap; **not chased** — `99.06` |
| D7 metaslab/SM count | ⚠️ ALLOCATION-DEPENDENT — 1 SM vs 6 is a function of object volume/spread/txg-count — `99.06` |
| D8 pool name | ✅ HARNESS RESOLVED (both sides `ctest2`; import `-d <dir>`) |

**O1: structurally complete (D1–D5 closed; D6/D7 allocation-dependent; D8
resolved).** L1 re-diff = 7 residual DELTAs, all D6/D7 (allocation-dependent).
L2 import gate ✅ PASS; L2 `zfs create` gate ⚠️ blocked by an
**OX-state-triggered** `txg_sync`/`dbuf_write` crash (refc isolation control,
2026-10-20: C's `zfs create` succeeds on a C-created pool → not a C-fork bug;
see `99.06` + `INCIDENT_c_txg_sync_crash_2.md`).
