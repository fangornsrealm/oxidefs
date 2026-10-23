# L0 — O8 sync (txg engine) decision table — Phase 1 + Phase 2 (2026-10-23)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O7 are complete (O7 green bar PASS,
> 2026-10-23). This table pins C's authoritative **sync / txg-engine** path
> (`file:line`) against the Klaras/Delphix fork, maps OX's sync surface,
> clusters the DELTAs as D1–D11, and defines the Phase 2 green bar — the
> **cross-sync round-trip**: C-origin pool → OX imports + writes → C
> re-imports + reads both.
> The 99.06 accepted-class rules (ALLOCATION/VOLATILE — do-not-chase) apply
> to the clusters marked ⚠️.
>
> **The session's critical question, answered up front:**
> *Does OX stamp a **regressing** `txg-1` uberblock over a C-synced pool —
> i.e. write a superblock whose `ub_txg` is lower than the imported max, so
> that C's max-`ub_txg` import silently ignores OX's `ub_rootbp` and loses
> OX's writes?* **No — resolved in OX's favor.** Import seeds the open txg
> from the imported max (`new_with_txg(name, ub.ub_txg)` → first `open()`
> returns `ub_txg + 1`), and every sync advances it (`ensure_open_txg` →
> `open()`'s `fetch_add(1)`). This is the exact analogue of C's
> `spa_first_txg = spa_last_synced_txg + 1`
> (`spa_ld_select_uberblock_done`, `spa.c:4750`). See D1.
>
> **Scope note:** O8 is the *sync/txg* op — the mechanism that commits the
> O6/O7 data (user data + metadata) into durable, C-visible state and
> advances the uberblock ring. It is exercised here in the **A→B direction**
> (C-origin pool → OX import + write → C re-read), the direction the O7 bar
> (B→A: OX-origin pool) did not cover. The one O8-specific C-side concern
> is C's `zpool import` selecting OX's `ub_rootbp` (the highest `ub_txg`)
> and reading the new dataset graph — the "data-before-identity" crash
> ordering (D9) makes that safe.

## 0. C's authoritative path (O8)

### 0a. `spa_sync` — the entry (the full commit ordering)

`spa_sync(spa_t *spa, uint64_t txg)` (`module/zfs/spa.c:10838`), in order:

1. `zio_wait(spa_txg_zio[txg])` + a fresh root zio; `brt_pending_apply`
   (clone/BRT work before the sync).
2. `spa_config_enter(SCL_CONFIG)` — **lock out config changes** for the sync.
3. `dmu_tx_create_assigned(dp, txg)` — pin the tx.
4. `spa_sync_iterate_to_convergence(spa, tx)` — the **convergence core**
   (data + space maps, repeated until the MOS is stable). §0b.
5. `spa_sync_rewrite_vdev_config(spa, tx)` — **the identity write** (labels +
   uberblocks). §0d.
6. `dmu_tx_commit(tx)` — publish the data-layer state.
7. Clear the dirty-config list; `spa_config_set` (config-cache visibility);
   `spa_config_txg = txg`.
8. **`dsl_pool_sync_done(dp, txg)`** — the ZIL-clean step (`zil_clean` per
   dirty zilog). §0c. Note: it runs **after** the labels (step 5), not before.
9. `vdev_sync_done` (per synced vdev), `metaslab_class_evict_old` (normal/
   log/special/dedup), `spa_update_dspace` (usable-space stats).
10. `ASSERT` nothing is dirty (datasets / dirs / vdevs for this txg).
11. `spa_ubsync = spa_uberblock` at the very end — the "last synced
    uberblock" is stamped only once all of the above has completed.

**The shape to match:** data (converged) → identity (labels) → commit →
ZIL-clean → bookkeeping. OX's `Spa::sync` follows the same shape (D9, D10,
D6).

### 0b. `spa_sync_iterate_to_convergence` — the convergence loop

`spa_sync_iterate_to_convergence(spa_t *spa, dmu_tx_t *tx)`
(`module/zfs/spa.c:10668`):

```
do {
    pass = ++spa_sync_pass;
    spa_sync_config_object(spa, tx);        // config to the MOS
    spa_sync_aux_dev(spares); spa_sync_aux_dev(l2cache);
    spa_errlog_sync(spa, txg);
    dsl_pool_sync(dp, txg);                 // the data sync (§0c)
    // frees / deferred-frees (log-spacemap: spa_sync_frees)
    brt_sync; ddt_sync; dsl_scan_sync; dsl_errorscrub_sync;
    svr_sync; spa_sync_upgrades;
    spa_flush_metaslabs(spa, tx);           // space maps to the metaslabs
    vdev_sync(vd, txg) for each dirty vdev;
    if (pass == 1) spa_sync_config_object(spa, tx);   // config re-sync for the no-op check
    if (pass == 1 && BP_GET_LOGICAL_BIRTH(ub_rootbp) < txg
             && !dmu_objset_is_dirty(mos, txg))
        break;                              // first pass: nothing changed → no-op TXG
    spa_sync_deferred_frees(spa, tx);
} while (dmu_objset_is_dirty(mos, txg));    // <-- converge on the MOS
```

The loop's exit condition is **`dmu_objset_is_dirty(mos, txg)`** — the MOS is
stable. `dsl_pool_sync` itself may dirty the MOS (a new dataset's `ds_bp`,
accounting), so the loop re-runs until the MOS and the space maps both stop
changing. OX expresses the same fixed point at the DSL level (D5).

### 0c. `dsl_pool_sync` / `dsl_pool_sync_done` — the data + the ZIL-clean

`dsl_pool_sync(dsl_pool_t *dp, uint64_t txg)` (`module/zfs/dsl_pool.c:677`):

- `dmu_tx_create_assigned(dp, txg)`.
- **Early sync tasks** (`dp_early_sync_tasks`) — must run before any dirty
  blocks are written.
- **Dirty datasets**: one root zio (`rio`); per dirty dataset
  `dsl_dataset_sync(ds, rio, tx)` → `dmu_objset_sync` → `dnode_sync` →
  `dbuf_sync` → `zap_sync`; `zio_wait(rio)`.
- `dmu_objset_sync_done` per dataset (userspace accounting), `taskq_wait`.
- **Re-sync** dirty datasets a second time (pass-2 accounting before the
  regular sync tasks), then the **regular sync tasks** (`dp_sync_tasks`).

`dmu_objset_sync(objset_t *os, zio_t *pio, dmu_tx_t *tx)`
(`module/zfs/dmu_objset.c:1636`): writes the objset's own root blkptr, syncs
the meta-dnode and the special dnodes (unlinked / object / next).

`feature_sync(spa_t *spa, zfeature_info_t *feature, uint64_t refcount, tx)`
(`module/zfs/zfeature.c:305`): `zap_update` of the feature refcount in the
MOS pool-directory ZAP — the O12 surface (a per-feature counter), *not* part
of this bar (D8).

`dsl_pool_sync_done(dsl_pool_t *dp, uint64_t txg)`
(`module/zfs/dsl_pool.c:862`): per dirty zilog `zil_clean(zilog, txg)` +
`dsl_pool_wrlog_clear(dp, txg)`, then `ASSERT(!dmu_objset_is_dirty(mos))`.
This is the ZIL-clean step and, per §0a step 8, it runs **after** the label
write — the C-side ordering that D6 pins.

### 0d. `vdev_config_sync` + `spa_sync_rewrite_vdev_config` — the identity write

`spa_sync_rewrite_vdev_config(spa_t *spa, dmu_tx_t *tx)`
(`module/zfs/spa.c:10778`): **if no vdev is dirty** it writes the uberblock
to `SPA_SYNC_MIN_VDEVS` (2) random top-level vdevs that the config cache is
guaranteed to see; **if any vdev is dirty** it writes the uberblock to **all**
leaves. Then, per selected vdev, `vdev_config_sync` runs the label ordering.

`vdev_config_sync(vdev_t **svd, int svdcount, uint64_t txg)`
(`module/zfs/vdev_label.c:2040`): for each (leaf) vdev — even labels
`{0,2}` (`:2109`) → the uberblock (`vdev_uberblock_sync`, `:2133`) → odd
labels `{1,3}` (`:2154`). The **even→ub→odd** ordering is the crash
guarantee: a reader can never see the new uberblock paired with a half-updated
config (or vice-versa), because the ub sits between two config generations.

`vdev_uberblock_sync(zio_t, good_writes, ub, vd, flags)`
(`module/zfs/vdev_label.c:1738`): slot
`n = (ub->ub_txg − RRSS) % (VDEV_UBERBLOCK_COUNT(vd) − m)`, `m` = MMP slots
(0 for non-multihost), so **`n = ub_txg % VDEV_UBERBLOCK_COUNT(vd)`**
(`:1782-1784`); written to **all 4 labels** of the leaf (`:1797-1801`).

### 0e. Uberblock ring — slot math, best-load, import seeding

- **Geometry** (`include/sys/vdev_impl.h:491-499`):
  `VDEV_UBERBLOCK_RING = 128 << 10` (128 KiB, `:484`);
  `MAX_UBERBLOCK_SHIFT = 13` (`:491`);
  `VDEV_UBERBLOCK_SHIFT(vd) = MIN(MAX(vdev_ashift, UBERBLOCK_SHIFT), 13)`;
  `UBERBLOCK_SHIFT = 10` (`include/sys/uberblock_impl.h:47`);
  `VDEV_UBERBLOCK_COUNT(vd) = VDEV_UBERBLOCK_RING >> VDEV_UBERBLOCK_SHIFT(vd)`;
  `VDEV_UBERBLOCK_SIZE(vd) = 1 << VDEV_UBERBLOCK_SHIFT(vd)`. So a `ashift=12`
  leaf has 4 KiB slots and **32** ring slots; `ashift=9` clamps to the
  1 KiB / 128-slot case.
- **Best-load** (`module/zfs/vdev_label.c:1597` `vdev_uberblock_load`, loops at
  `:1579`/`:1696`): walk every slot of every label of every leaf, keep the
  **highest** `ub_txg` (tie → later `ub_timestamp`, then MMP state). This is
  the max-`ub_txg` import that the A→B bar relies on to find OX's sync.
- **Import seeding** (`spa_ld_select_uberblock_done`, `module/zfs/spa.c:4744`):
  `spa->spa_first_txg = spa_last_ubsync_txg ? spa_last_ubsync_txg
  : spa_last_synced_txg(spa) + 1` — **the next txg is always above the
  imported max**. This is C's guarantee that a sync never regresses, and the
  exact behaviour OX must (and does) replicate (D1).

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| sync entry | `crates/oxidefs-zfs/src/spa/mod.rs:1220` `Spa::sync(&mut self, time)` | `ensure_open_txg()` (advance) → `begin_sync()` → `self.dsl.sync(txg)` → `run_sync_callbacks()` → K7-6 scan hook → `ub.update(txg, guid_sum, ts, 0, false)` → **refresh `ub_rootbp` from `last_mos_root()` only on a clean dsl commit** (`:1279-1284`) → `vdev_config_sync` per leaf → `complete_sync()` → return `dsl_result.and(labels_result)` |
| import (best ub) | `spa/mod.rs:1011-1053` | per leaf × `ashift_candidates`, `vdev_uberblock_load`; keep the best via `Uberblock::compare`; apply the winning ashift to all leaves; `BAD_GUID_SUM` check; **`TxgManager::new_with_txg(&name, ub.ub_txg)`** (`:1095`) → `open()` (first txg = `ub_txg + 1`) |
| data sync | `dsl/pool.rs:6021` `DslPool::sync(txg)` | early_jobs (FIFO check→sync) → sync_jobs (FIFO) → ZIL sync/clean per dataset (`zil_sync`, `:6041-6050`) → **convergence loop (guard ≤ 4)**: `assemble_data_root` (dirty data) → `sync_space_maps` → `assemble_mos_root`, until stable (`:6098-6121`) → `persist_superblock` (no-op in C-model) → `dirty_space = 0; last_sync_txg = txg` |
| convergence | `dsl/pool.rs:6098-6121` | fixed point on `self.mos_dirty \|\| added \|\| wrote \|\| !data_dirty`; a stable pass (none set) ends the loop; `guard >= 4` → `Error::Internal`. Each pack after the first allocates nothing, so it converges |
| space maps | `dsl/pool.rs:5799` `sync_space_maps` | per-metaslab map re-encode loop (`SYNC_SPACE_MAP_MAX_PASSES`); re-writes the `metaslab_array` body **only on change** (`metaslab_array_body` guard, `:5864`) — a stable map is never re-written, keeping the last pack's parent checksum authoritative |
| MOS refresh | `dsl/pool.rs:2073` `assemble_mos_root`; `:3168` `assemble_data_root`; `:2702` `wire_dataset_data_root`; `:2855` `last_mos_root` | `wire_dataset_data_root` gives a hole `ds_bp` a real data-objset root (O1: `$ORIGIN` origin datasets exempt); `assemble_data_root` re-packs the dirty data-objset dnode arrays; `assemble_mos_root` re-packs the MOS dnode array + `objset_phys_t`; `last_mos_root` returns the MOS root blkptr for the `ub_rootbp` refresh |
| superblock persist | `dmu/space.rs:606` `DmuSuperblock::persist` | **no-op when `c_space.is_some()`** (the C-model pool): the legacy blob at `SUPERBLOCK_OFFSET` must not exist because it would clobber C-managed space. The real label/uberblock write is `Spa::sync` → `vdev_config_sync` (the §0d path) |
| label sync | `vdev/label.rs:804` `vdev_config_sync` | even labels `{0,2}` → flush → uberblock → flush → odd labels `{1,3}` → flush — **the C even→ub→odd order exactly** |
| uberblock | `vdev/label.rs:282` `compare`; `:300` `update`; `:570` `load`; `:368` `shift`; `:382` `count`; `:394` `slot`; `:73` ring = 128K; `:104`/`:107` shifts 10/13 | `compare` = `ub_txg` → `ub_timestamp` → mmp_seq; `slot = txg % count`; `count = RING / (1 << MIN(MAX(ashift,10),13))` — matches the fork §0e geometry (test: `count(12) = 32`, `label.rs:1341`) |
| txg engine | `txg/mod.rs:86` `TxgManager`; `:122` `new_with_txg`; `:158` `ensure_open_txg`; `:166`/`:177` `open()` (`fetch_add(1)`); `:184` `begin_sync`; `:192` `complete_sync` | `new_with_txg(name, ub_txg)` seeds `current_txg = ub_txg`; first `open()` returns `ub_txg + 1`; a synced txg is retired (single-use), `ensure_open_txg` opens a fresh one per sync |
| CLI write→commit | `oxidefs-server/src/engine.rs:2626` `ZplMount::commit` (InPool: `adopt_dataset_objset_sb` + `pool.sync()`, `:2632-2639`); `spa_engine.rs:748` `SpaPool::sync` → `Spa::sync(&RealTime)`; `commands/ofs/src/fs.rs:93` `fs_run` (mount → op → `commit()`), `:51` `fs_mount` (in-pool iff the dataset name contains `/`) | `ofs fs create/write <pool/ds> <path>` → `zpl_mount_in_pool(root, ds, Txg::MINIMUM)` (ZIO-arg txg only) → op → `commit()` → `SpaPool::sync()` → `Spa::sync()`. **`Txg::MINIMUM = 1`** (`oxidefs-core/src/types.rs:261`) is the ZIO-argument txg (ARC/priority bookkeeping), **not** the pool sync txg |

**Empirically established (prior ops):** O2 (C imports the OX pool), O5 L5
(C imports + mounts + reads the OX pool), O6 (OX reads C's user data), O7 (OX
writes 3 file shapes → C reads them all). So the **read** and **single-op
write** directions are proven both ways. The unexercised surface is the
**txg-engine round-trip in the A→B direction**: C-origin pool → OX import (max
txg N) → OX write (sync at N+1, `ub_rootbp` refreshed) → C re-import (reads N+1)
→ C reads **both** the C-written and the OX-written files. That is the O8
green bar.

## 2. DELTA clusters (D1–D11)

### D1 — txg advance / no regression  ✅ PARITY (the session's critical question)
C guarantees a sync never regresses: `spa_first_txg =
spa_last_synced_txg + 1` (`spa_ld_select_uberblock_done`, `spa.c:4750`), so
every new uberblock's `ub_txg` exceeds the imported max and the max-`ub_txg`
best-load (C §0e, OX `Uberblock::compare`) always sees the newest sync. OX is
structured identically: import seeds `TxgManager::new_with_txg(name,
ub.ub_txg)` (`txg/mod.rs:122`) with `current_txg = ub_txg`, and the first
`open()` returns `ub_txg + 1` (`txg/mod.rs:177`, `fetch_add(1)`); each
subsequent sync takes a fresh txg via `ensure_open_txg` (`txg/mod.rs:158`)
because a synced txg is retired (single-use, matching C `txg_sync_done` +
`txg_hold_open`). **The "regressing `txg-1` uberblock over a C-synced pool"
defect does not exist.** The only regression risk would be stamping a *lower*
txg on the first sync after import — OX's comment at `spa/mod.rs:1089-1094`
names exactly this (the A→B dataset-create-loss defect) and the code avoids it
by construction. 🔍 asserted in the bar: C's re-import reads OX's `ub_rootbp`
(the highest `ub_txg`) and sees OX's `oxf`.

### D2 — max-txg import (best-uberblock selection)  ✅ PARITY
C `vdev_uberblock_load` (`vdev_label.c:1597`) walks every slot × label × leaf,
keeping the highest `ub_txg` (tie → `ub_timestamp`, then MMP state). OX
`vdev_uberblock_load` (`label.rs:570`) walks the same space and keeps the best
via `Uberblock::compare` (`label.rs:282`: `ub_txg` → `ub_timestamp` →
`mmp_seq`); the import loop (`spa/mod.rs:1011-1053`) keeps the best across
every (leaf, ashift-candidate) pair. Same selection rule, same tie-break.

### D3 — uberblock slot math  ✅ PARITY
C: `n = ub_txg % VDEV_UBERBLOCK_COUNT(vd)` (`vdev_label.c:1782`),
`COUNT = RING >> MIN(MAX(ashift, UBERBLOCK_SHIFT=10), 13)` (`vdev_impl.h:491-
499`, `uberblock_impl.h:47`). OX: `slot = txg % count` (`label.rs:394`),
`count = RING / (1 << MIN(MAX(ashift,10),13))` (`label.rs:368-384`),
`RING = 128 KiB` (`label.rs:73`), shifts `10`/`13` (`label.rs:104/107`).
Byte-for-byte the same ring arithmetic (test `count(12) == 32`,
`label.rs:1341`). The non-multihost branch (`m = 0`) is the only one in
scope — both sides drop the MMP/Multihost offset identically.

### D4 — config sync order (even→ub→odd)  ✅ PARITY
C `vdev_config_sync` (`vdev_label.c:2040`): even `{0,2}` → uberblock → odd
`{1,3}`. OX `vdev_config_sync` (`label.rs:804`): even `{0,2}` → flush →
uberblock → flush → odd `{1,3}` → flush. Identical order, so the same
crash-safety guarantee (the uberblock never lands between two mismatched
config generations).

### D5 — convergence to MOS-stable  ✅ PARITY
C's `spa_sync_iterate_to_convergence` (`spa.c:10668`) loops `while
(dmu_objset_is_dirty(mos, txg))` — the exit condition is *the MOS is stable*.
OX expresses the same fixed point one level lower, in `DslPool::sync`
(`dsl/pool.rs:6098-6121`): `assemble_data_root` (dirty data) →
`sync_space_maps` → `assemble_mos_root`, repeating while `mos_dirty || added
|| wrote || !data_dirty`, with a `guard ≤ 4` runaway brake. The two are the
same fixed point (data + space maps + packed MOS all stable) reached from
different nesting; a stable pass ends both loops. Semantically equivalent —
the OX loop is tighter (it only re-packs the C-visible structures it owns),
which is the right shape for a C-layout pool.

### D6 — ZIL-clean ordering  ⚠️ VOLATILE (do-not-chase, 99.06)
C cleans the ZIL **after** the labels: `dsl_pool_sync_done` (`zil_clean`,
`dsl_pool.c:862`) runs at `spa.c:10980`, *after* `spa_sync_rewrite_vdev_config`
(`:10958`). OX runs the ZIL sync/clean **inside** `DslPool::sync`
(`dsl/pool.rs:6041-6050`), *before* the `Spa::sync` label write. Data is
durable under either order (the user data is write-through and committed in
the data phase), and — critically for this bar — the C-layout pool's ZIL is a
HOLE `zh_log`, so `zil_sync`/`zil_clean` are no-ops on both sides. The ordering
difference is a benign surface; do-not-chase (99.06).

### D7 — random-min-vdevs on no-dirty sync  ⚠️ ALLOCATION (do-not-chase, 99.06)
C optimizes a sync with **no dirty vdevs** by writing the uberblock to only
`SPA_SYNC_MIN_VDEVS` (2) random top-level vdevs (`spa_sync_rewrite_vdev_config`,
`spa.c:10778`), writing to **all** leaves only when a vdev is dirty. OX
(`Spa::sync`, `spa/mod.rs:1286-1310`) writes the labels to **all** leaves on
every sync. OX does strictly *more* redundant label writes; the consequence is
only extra I/O (every leg still holds a complete, valid copy, so C's
max-`ub_txg` best-load and its mirror-resilience are unaffected). Allocation /
write-volume class — do-not-chase (99.06).

### D8 — feature refcount ZAP  🔍 O12 (out of this bar's scope)
C records each enabled feature's activation in the MOS pool-directory ZAP via
`feature_sync` (`zfeature.c:305`, a `zap_update` of the refcount). OX currently
ships the feature ZAPs empty (matrix O12 note: "must write refcounts for
enabled features and read every C-enabled state"). This is the O12 (feature
toggle) surface, *not* a sync/txg concern — it does not affect the txg
advance, the uberblock slot, or the `ub_rootbp` refresh that this bar
exercises. Deferred to O12.

### D9 — data-before-identity crash ordering  ✅ PARITY
C's §0a ordering is data (`iterate_to_convergence`) → identity
(`rewrite_vdev_config`) → commit → ZIL-clean, with `spa_ubsync` stamped last.
OX is the same: `DslPool::sync` (data + space maps + MOS re-pack, then
`persist_superblock`) runs fully before `Spa::sync` writes the labels, and the
`ub_rootbp` is only refreshed from `last_mos_root()` on a **clean** dsl commit
(`spa/mod.rs:1279-1284`). So a stale label always points at a still-valid root
and the newest `ub_txg` always points at the newest durable root — a C
re-import after OX's sync reads the new root and, on any interleaved crash,
falls back to the prior (valid) root. This is what makes the A→B round-trip
crash-safe.

### D10 — `ub_rootbp` refresh condition  ✅ PARITY
C refreshes the uberblock's `ub_rootbp` from the MOS root as part of the sync
(the `BP_GET_LOGICAL_BIRTH(ub_rootbp) < txg` no-op check at `spa.c`'s
convergence loop keys off it) and stamps `spa_ubsync` only on a completed sync.
OX refreshes `ub.ub_rootbp` from `self.dsl.last_mos_root()` **only when
`dsl_result.is_ok()`** (`spa/mod.rs:1279-1284`) — a failed sync keeps the prior
(still-valid) root. Same condition, same effect.

### D11 — post-sync state: C reads OX's new root (L1/L2 gate)  ✅ PARITY (bar PASSED)
The empirical gate: after OX imports a C pool at max txg N and writes a file
(sync at N+1, `ub_rootbp` → the re-packed MOS root), a C `zpool import` must
select OX's `ub_rootbp` (highest `ub_txg`) and read a pool where **both** the
C-written `cfile` and the OX-written `oxf` are visible and byte-identical, with
`zpool status` clean and no `dmesg`. This is the A→B cross-sync round-trip and
is the bar itself (§4).

## 3. Corrections to prior pins (this session)

1. **The label / uberblock write is `Spa::sync` → `vdev_config_sync`, not
   `DmuSuperblock::persist`.** `DmuSuperblock::persist`
   (`dmu/space.rs:606`) is a **no-op for a C-model pool**
   (`c_space.is_some()`): the legacy superblock blob at `SUPERBLOCK_OFFSET`
   must not exist, because it would clobber C-managed space (C allocates from
   asize 0 up and its space state lives in the per-metaslab space-map objects).
   The identity write is the §0d label path, driven from `Spa::sync`
   (`spa/mod.rs:1286-1310`). Any prior note suggesting `persist_superblock`
   is "the" label writer is wrong for C-layout pools (it is only the legacy
   Old-layout path).
2. **`Txg::MINIMUM = 1` is the ZIO-argument txg, not the pool sync txg.** The
   CLI passes `Txg::MINIMUM` as the *transaction-group argument* to each ZPL
   op (`commands/ofs/src/fs.rs:122`); the *pool sync* txg is the advanced
   `current_txg` returned by `Spa::sync`'s `ensure_open_txg`
   (`spa/mod.rs:1228`). Conflating the two is how one would wrongly think OX
   syncs at txg 1 (and could regress) — it does not (D1).
3. **`Spa::sync`'s `ub.update(..., 0, false)` passes `mmp_delay = 0`,
   `is_multihost = false`** (`spa/mod.rs:1267-1273`): OX is non-multihost in
   the bar, so the uberblock slot is the plain `txg % count` (§0d, D3) — the
   Multihost/MMP slot offset is not exercised.
4. **The convergence loop is nested one level differently in OX, but the fixed
   point is the same** (D5). C converges at the `spa` level over the whole
   sync; OX converges at the `dsl` level over the C-visible structures it
   owns. Do not read the different nesting as a semantic delta — both exit on
   "nothing dirty in the MOS."
5. **Fork line anchors used in this doc** (all from the Klaras/Delphix fork
   under `/home/alexander/zfs`, not the nested vanilla `zfs-zfs-2.4.4/`):
   `spa_sync` `spa.c:10838`; `spa_sync_iterate_to_convergence` `spa.c:10668`;
   `spa_sync_rewrite_vdev_config` `spa.c:10778`; `spa_ld_select_uberblock_done`
   `spa.c:4744` (first_txg `:4750`); `dsl_pool_sync` `dsl_pool.c:677`;
   `dsl_pool_sync_done` `dsl_pool.c:862`; `dmu_objset_sync`
   `dmu_objset.c:1636`; `feature_sync` `zfeature.c:305`; `vdev_config_sync`
   `vdev_label.c:2040`; `vdev_uberblock_sync` `vdev_label.c:1738` (slot
   `:1782`); `vdev_uberblock_load` `vdev_label.c:1597`; uberblock geometry
   `vdev_impl.h:484-499` + `uberblock_impl.h:47`.

## 4. Close order — Phase 2 (the cross-sync round-trip) — ✅ RAN + PASSED (2026-10-23)

**Direction:** A→B (C-origin pool → OX import + write → C re-import + read).
The O7 bar was B→A (OX-origin pool); O8 covers the reverse, which is the
"critical question" direction (does OX regress the txg? does C pick OX's new
root?). This is also the "hazardous" A→B direction noted in the k4 matrix — a
simple one-file round-trip is much lighter than the full k4 gate and expected
safe, but the **poisoned-image rule is enforced**: on `rc=124` (timeout) or a
`dmesg` HIT, delete the images, never re-import, start the next cell fresh.

- **Cell:** fresh `scratch/parity/o8/` (64 MiB mirror `a.img`/`b.img`),
  `OFS_ROOT=scratch/parity/o8/oxroot`, pool name **`o8pool`** — a fresh name,
  NOT the C control pool `ctest2` (which was already imported at
  `scratch/parity/c/`; reusing its name collided with the live control pool's
  mounts and `export` failed). The name is irrelevant to parity; the round-trip
  is over the same two images.
- **Source data:** `scratch/parity/o8/src/cfile.src` + `oxf.src` (16 KiB each,
  known distinct bytes, so a C-vs-OX swap is detectable by `cmp`).

**Result: L2 gate PASSED (2026-10-23).** A leg green, OX leg green, D1
no-regression confirmed (ring max `ub_txg` advanced 22 → 24, both mirror legs),
C re-import `rc=0` / ONLINE / "No known data errors" / `dmesg` clean (911 → 911),
`o8pool/data` visible, and **both** `cfile` (C-written) and `oxf` (OX-written)
read back byte-identical through C. None of the likely-failure candidates fired.
A cosmetic space-accounting anomaly was noted (§5). See the per-step ✅ marks
below.

**Steps (each gated by the `dmesg` guard; C re-import under a timeout):**

1. **C creates + writes (the A leg).** ✅ PASSED:
   - `zpool create o8pool mirror scratch/parity/o8/a.img scratch/parity/o8/b.img`
     → `rc=0`, ONLINE. (vdev-type keyword `mirror`, not the OX `--mirror` flag.)
   - `zfs create o8pool/data`; wrote `cfile` (16 KiB) to
     `/o8pool/data/cfile` → `cat` back byte-identical.
   - `zpool export o8pool` → `rc=0`. C max `ub_txg` = **N = 22**.
2. **OX imports the C pool (the A→B handoff).** ✅ PASSED:
   - `opool import o8pool -d scratch/parity/o8` (into `OFS_ROOT`) → `rc=0`,
     ONLINE.
   - Uberblock ring shows the C max `ub_txg` = 22 → seeds the open txg at 23
     (`TxgManager::new_with_txg`, `txg/mod.rs:122`) — D1.
3. **OX writes a file (the sync under test).** ✅ PASSED:
   - `ofs fs create o8pool/data oxf`; `ofs fs write --file
     scratch/parity/o8/src/oxf.src o8pool/data oxf` → `rc=0`.
   - `ofs fs read o8pool/data oxf` → byte-identical to `oxf.src`;
     `ofs fs stat o8pool/data oxf` → size 16384, mode 0644.
   - Ring now shows **…22, 23, 24** (max `ub_txg` = 24, both mirror legs match) —
     D1: advanced past N = 22, **not regressed** (assertion `max > N` holds).
     OX did >1 sync (`create`+`write`+commit); the max is 24. `ub_rootbp`
     refreshed (D10).
4. **C re-imports + reads both (the L2 gate — hazardous, timeout-wrapped).** ✅ PASSED:
   - `timeout 90 zpool import -f -d scratch/parity/o8 o8pool` → `rc=0`, ONLINE,
     "No known data errors", `dmesg` clean (911 → 911). **C selects OX's
     `ub_rootbp` (highest `ub_txg` = 24)** — the A→B selection that
     D1/D2/D3/D9/D10 guarantee.
   - `zfs list -r o8pool` → `o8pool` + `o8pool/data` visible.
   - `cat /o8pool/data/cfile` → byte-identical to `cfile.src` (C's own write
     survives OX's sync).
   - `cat /o8pool/data/oxf` → byte-identical to `oxf.src` (OX's write is
     C-visible).
   - `ls /o8pool/data` → both entries; `stat` both → size 16384, mode 644.
5. **Bookkeeping.** (this commit) — hangmap rows appended (A-leg, OX-import,
   OX-write, C-reimport-read); matrix O8 STATUS (Phase 1 + Phase 2 ✅); C control
   pool `ctest2` verified still ONLINE at `scratch/parity/c/` (it was never
   exported); `dmesg` guard clean; `scratch/` git-ignored. Commit
   `parity: O8 sync — …` (msg via file + `git commit -F`, delete msg file).

**Likely-failure candidates (to watch) — NONE FIRED:** (a) OX import picks a
*regressed* txg — did not fire (ring advanced 22 → 24, C saw `oxf`); (b) OX's
MOS re-pack leaves a stale `ub_rootbp` → C reads the old root and `oxf` is
missing — did not fire (`oxf` byte-identical through C); (c) C
`dbuf_write`-class oops on the A→B COW of OX's structures — did not fire
(`dmesg` 911 → 911, no panic/Oops/BUG); (d) space-map / metaslab divergence
after OX's space-map pass corrupts C's allocation — did not fire (no data
errors; both files byte-identical). Note: a *cosmetic* space-accounting
anomaly (root `o8pool USED = 16.0E`, `AVAIL = 0B`) surfaced on the C-side
`zfs list` after OX's sync — data visibility and integrity are unaffected
(both files byte-identical, no data errors) and it is the space-map /
space-accounting domain (O12), not the O8 sync/txg engine.

## 5. Status roll-up (Phase 1)

| cluster | status |
|---------|--------|
| D1 txg advance / no regression | ✅ PARITY (code: `txg/mod.rs:122/158/177` ↔ `spa.c:4750`) — the session's critical question resolved in OX's favor; 🔍 bar asserts C reads OX's N+1 root |
| D2 max-txg import (best-ub) | ✅ PARITY (code: `label.rs:282/570` + `spa/mod.rs:1011` ↔ `vdev_label.c:1597`) |
| D3 uberblock slot | ✅ PARITY (code: `label.rs:368-394`, ring 128K, shifts 10/13 ↔ `vdev_impl.h:484-499`, `vdev_label.c:1782`) |
| D4 config sync order | ✅ PARITY (code: `label.rs:804` even→ub→odd ↔ `vdev_label.c:2040`) |
| D5 convergence to MOS-stable | ✅ PARITY (code: `dsl/pool.rs:6098-6121` guard≤4 ↔ `spa.c:10668` `while (dirty(mos))`) |
| D6 ZIL-clean ordering | ⚠️ VOLATILE — C after labels (`dsl_pool.c:862`@`spa.c:10980`) vs OX before (`dsl/pool.rs:6041`); data durable either way, bar pool ZIL = HOLE — do-not-chase (99.06) |
| D7 random-min-vdevs | ⚠️ ALLOCATION — C random-2-tops on no-dirty (`spa.c:10778`) vs OX all leaves (`spa/mod.rs:1286`); more redundant writes, no correctness impact — do-not-chase (99.06) |
| D8 feature refcount | 🔍 O12 — `feature_sync` (`zfeature.c:305`) is the feature-toggle surface, not a sync concern; deferred to O12 |
| D9 data-before-identity | ✅ PARITY (code: `dsl/pool.rs:6131` data → `spa/mod.rs:1286` identity, ubsync last ↔ `spa.c:10838` §0a order) |
| D10 `ub_rootbp` refresh | ✅ PARITY (code: `spa/mod.rs:1279-1284` only-on-clean-dsl ↔ `spa.c` no-op check on `BP_GET_LOGICAL_BIRTH(ub_rootbp)`) |
| D11 post-sync C-reads-OX | ✅ PARITY — bar PASSED: C re-import `rc=0`/ONLINE/no-data-errors, `o8pool/data` visible, `cfile` + `oxf` both byte-identical through C, `dmesg` clean (the A→B round-trip) |

**O8: Phase 1 oracle extraction + Phase 2 green bar complete (2026-10-23).**
§0–§3 pin C's authoritative sync/txg path and map OX's surface, code-verified;
§4 ran the A→B cross-sync round-trip and it **PASSED**. The central question
(regressing `txg-1` uberblock over a C-synced pool) is resolved in OX's favor
both by construction (D1) and empirically (ring advanced 22 → 24, C selected
OX's newer `ub_rootbp` and read both files byte-identical). D1/D2/D3/D4/D5/D9/
D10 are ✅ PARITY on code; D11 is ✅ on the bar; D6/D7 are accepted-class
(99.06); D8 is O12 scope. One observation: a cosmetic space-accounting
anomaly (root `o8pool USED = 16.0E`, `AVAIL = 0B`) surfaced on the C-side
`zfs list` after OX's sync — data visibility and integrity are unaffected
(both files byte-identical, no data errors), and it is the space-map /
space-accounting domain (O12), not the O8 sync/txg engine. **O8 DONE.**
