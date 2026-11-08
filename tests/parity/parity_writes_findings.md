# OxideFS ↔ OpenZFS 2.4.4 — WRITER-surface divergence findings

**Status: 2026-10-31. W1 is FIXED — the per-top metaslab surface is now
per-vdev *state* (not position), on both the import and the create+add paths
(see §W1). Rust-side green: `oxidefs-zfs` lib **1291 passed**, including the new
`mos_config_emits_each_top_s_own_metaslab_surface` regression. W2/W3/W4 are
intentionally UNCHANGED (they match the deployed Klaras oracle, not stock C —
"fixing" them to stock would *break* parity). NEW this pass: **🔴 R1 (reader)
— z2ox multi-top read-back = `Error::Corrupt`**, root cause is the K7-4
single-address-space model (OX reads every DVA from the first top using only
`dva.offset`, never `dva.vdev`); **distinct from W1, not a W1 regression,
architecturally blocked until per-vdev DVA routing lands** (see §R1). Remaining:
the live z2ox/ox2z end-to-end re-run (box is un-wedged, D-state 0), the single-top
z2ox data read-back (which OX *can* address), and the always-on bidirectional
harness (the "always run the full test" goal).**

**Scope.** The functions that decide **what bytes go to disk** (label-config
emission, the per-top metaslab / space-map surface, the enabled feature set,
the metaslab geometry), compared against what C **assumes it will find** in a
label it imports. Includes every assumption that depends on a **pool feature**
or a **runtime tunable** — the class behind the "C panics on import / pool
destroyed" wedge. A **fix plan follows later (user-driven)**; this file records
the *findings only*.

**Cite convention.** C = `zfs-2.4.4/` (cited as `module/zfs/...`, `cmd/...`).
OX = `crates/oxidefs-zfs/src/...`.

**Severity.** `🔴` root-cause candidate for the wedge. `⚠️` divergent from stock
C source, but self-consistent / matches the deployed (Klaras) oracle. `✅`
parity verified. `❓` not yet line-checked.

**Model gap (applies to W1–W3).** C tracks per-vdev state and **emits that
state**; OX has **no per-top state field** and **derives the surface at emit
time**:
- C `vdev_t` carries `vdev_ms_array`, `vdev_ms_shift`, `vdev_noalloc`;
  `vdev_alloc` reads them **per top** from the label (`module/zfs/vdev.c:1015-1022`),
  `vdev_config_generate` re-emits them (`module/zfs/vdev_label.c:504-522`), and
  `vdev_add` stamps the new top's **real** values (`module/zfs/spa.c:9190-9212`).
- OX `Vdev` (`crates/oxidefs-zfs/src/vdev/mod.rs:219-229`) has **none of these
  fields** (the only `noalloc` in the tree is the unrelated
  `zfs_mg_noalloc_threshold` tunable). `node_config` derives the surface from
  `top_index` + `asize`. Consequence: **on import, any per-top real state C
  wrote is dropped, and the next OX config re-emission reconstructs it
  positionally** (see W1).

---

## ✅ W1 — FIXED: per-top `metaslab_array` / `metaslab_shift` / `nonallocating` are now state-driven (per-vdev), not positional

**The writer rule (OX).** `node_config`, top block,
`crates/oxidefs-zfs/src/vdev/label.rs:1007-1014`:
```rust
if top_index(vdevs, idx) == 0 {
    nv.set_u64("metaslab_array", metaslab_array.unwrap_or(0));
    nv.set_u64("metaslab_shift", super::metaslab_shift_for(vd.asize()));
} else {
    nv.set_u64("metaslab_array", 0);
    nv.set_u64("metaslab_shift", 0);
    nv.set_u64("nonallocating", 1);
}
```
`top_index` (`label.rs:916-923`) is **purely positional** — "count of tops
strictly before `idx` in pre-order". The same positional gate decides the
per-vdev ZAP stamp (`label.rs:1056-1058`: `vdev_zap_top` only when
`top_index == 0`).

**The C rule.** `vdev_config_generate`, top block, `module/zfs/vdev_label.c:504-522`:
```c
if (!(flags & (VDEV_CONFIG_SPARE | VDEV_CONFIG_L2CACHE)) && vd == vd->vdev_top) {
    fnvlist_add_uint64(nv, ZPOOL_CONFIG_METASLAB_ARRAY, vd->vdev_ms_array); /* EVERY top */
    fnvlist_add_uint64(nv, ZPOOL_CONFIG_METASLAB_SHIFT, vd->vdev_ms_shift); /* EVERY top, per-top value */
    ...
    if (vd->vdev_noalloc) {
        fnvlist_add_uint64(nv, ZPOOL_CONFIG_NONALLOCATING, vd->vdev_noalloc); /* only if THIS vdev's own state */
    }
}
```
C emits each top's **own** `ms_array`/`ms_shift` (populated at
`vdev.c:1015-1018` on import, computed by `vdev_metaslab_set_size`
`vdev.c:2996-3038` at create), and `nonallocating` **only** when that top's own
`vdev_noalloc` is set — **never by position**.

**The difference, stated once.** For every top except the first, OX forces
`metaslab_array:0 / metaslab_shift:0 / nonallocating:1`; C writes whatever that
top's real state is (which, for a C-added top, is a **real** shift + array + its
own per-vdev ZAPs).

**Why OX's rule is *correct for OX-built* pools (ox2z PASSES).** OX's own
`vdev_add` (K7-4) creates a **config-only** second top — no metaslabs, no space
maps, no per-vdev ZAPs (`node_config` `label.rs:1050-1058` bounds the leaf index
and omits the added top's ZAP keys). So OX emitting top B as
`metaslab_shift:0 / nonallocating:1` is *true*: C's import reads
`nonallocating=1` → `vd->vdev_noalloc=1`, and `vdev_metaslab_init` early-returns
on `ms_shift == 0` (`module/zfs/vdev.c:1632`), so C allocates no metaslabs for
top B. Self-consistent → ox2z mirror is importable (proven).

**Why it WEDGES a C-built pool (z2ox is the failing direction).** C's
`zpool add` creates a second **real, allocating** top: `vdev_add` stamps it with
its own `vdev_ms_array`/`vdev_ms_shift` and **transfers its own per-vdev ZAPs**
(`module/zfs/spa.c:9190-9212`, note `ASSERT3U(vml[c]->vdev_leaf_zap, !=, 0)`) —
so top B has real metaslabs, real space maps, and blocks allocated under it.
When OX imports that pool it has **no field to carry top B's real `ms_shift` /
`ms_array` / ZAPs** (Model gap above) — so on **any** subsequent config
re-emission (export — `spa/export.rs:70-94` calls `vdev_config_generate` over
the full table — or a sync that rewrites the MOS config), OX's positional rule
re-stamps top B as `metaslab_shift:0 / nonallocating:1`. C then re-imports top
B as **config-only** while its space map / allocated blocks are still present
and referenced → the `metaslab_sync` / `metaslab_load` invariant
(`module/zfs/metaslab.c`, the `vdev_ms_array[ms_id]` write-back at
`metaslab.c:3995` vs the loaded-pointer VERIFY at `metaslab.c:4518`) fires →
`spl_panic`. That is the z2ox-mirror `lc_mirror_zfs` wedge.

**Fix (APPLIED 2026-10-31).** The per-top `metaslab_array` / `metaslab_shift` /
`nonallocating` surface is now **carried in per-vdev state** and **state-driven
on both directions**:
- New fields on `Vdev` (`vdev/mod.rs`, after `nparity`): `noalloc: bool` (C
  `vdev_noalloc`), `ms_array: Option<u64>` (C `vdev_ms_array`), `ms_shift:
  Option<u64>` (C `vdev_ms_shift`). All 10 constructors default them to
  `false`/`None`/`None`.
- Import path (`spa/build.rs::build_node`) populates them from the label exactly
  as C reads them (`vdev.c:1015-1022`): `noalloc = nonallocating != 0`,
  `ms_array = metaslab_array (≠0)`, `ms_shift = metaslab_shift (≠0)`.
- Emit path (`vdev/label.rs::node_config`) now branches on **`vd.noalloc`**
  (not `top_index`): a real top emits its own `ms_array`/`ms_shift` (falling
  back to the live object / `metaslab_shift_for`), a config-only top emits
  `metaslab_array:0 / metaslab_shift:0 / nonallocating:1` — the exact C
  shapes (`vdev_label.c:504-522`, `vdev.c:1632`).
- `vdev_add` (`spa/vdev.rs`) marks the added top `noalloc = true` (config-only,
  since oxide's MVP add allocates no metaslabs / space maps), preserving ox2z.

Regression: `vdev::label::tests::mos_config_emits_each_top_s_own_metaslab_surface`
pins that a real top keeps its own `ms_array`/`ms_shift` (z2ox) while a
config-only top emits the non-allocating shape (ox2z).

**Residual (W1b, NOT in this fix):** the per-vdev-ZAP stamp (`vdev_zap_top` /
`vdev_zap_leaf`) is still positional (`label.rs:1056-1058`, `top_index == 0`).
The firing `metaslab_sync` VERIFY (`metaslab.c:4514-4518`) is purely the
metaslab / space-map surface, so W1b is a *separate* (ZAP-related) failure
mode; it is the next investigation if the live z2ox re-run still fails after W1.

**Confidence: HIGH (source-grounded, both trees).** Repro class: z2ox mirror
(`lc_mirror_zfs`), the wedge from the prior session. ox2z is *not* affected
because OX is the writer there and its model is self-consistent.

---

## ⚠️ W2 — metaslab geometry bakes in a Klaras shift floor (24) that is not in stock C source

**OX.** `metaslab_shift_for`, `crates/oxidefs-zfs/src/vdev/mod.rs:858-886`:
reproduces the stock `vdev_metaslab_set_size` constants **exactly**
(`DEFAULT_SHIFT 29`, `MIN_COUNT 16`, `DEFAULT_COUNT 200`, `MAX_SHIFT 34`,
`COUNT_LIMIT 1<<17`, `MIN_BLOCKSHIFT 16`), **plus** an added
`KLARAS_MIN_SHIFT = 24` applied as `ms_shift.max(KLARAS_MIN_SHIFT)`
(`mod.rs:865, 885`).

**C (stock 2.4.4).** `vdev_metaslab_set_size`, `module/zfs/vdev.c:2996-3038`;
tunables at `vdev.c:90-99` (`zfs_vdev_default_ms_shift=29`,
`zfs_vdev_min_ms_count=16`, `zfs_vdev_default_ms_count=200`,
`zfs_vdev_ms_count_limit=1<<17`, `zfs_vdev_max_ms_shift=34`). The floor is
`SPA_MAXBLOCKSHIFT` (=16) — **no 24-floor exists in stock C.**

**Concrete difference (small pools).** For `asize = 64 MiB` (`2^26`):
- Stock C: `ms_count = 2^26 >> 29 = 0 < 16` → `ms_shift = highbit64(2^26/16) =
  22` (→ 16 metaslabs, hitting the min-count).
- OX: same base `22`, then `.max(24)` → **24** (→ only 4 metaslabs).
The two agree for `asize ≥ 2 GiB` (base shift already ≥ 24) but **differ below
~2 GiB**, changing metaslab boundaries → space-map condensation points → bytes.

**Classification: ⚠️ (runtime-geometry assumption, matches the deployed
oracle, not stock source).** Prior audit unit-tested this against the *live*
Klaras module (`metaslab_shift_matches_live_module`); it is the **deployed
binary's** geometry, not `zfs-2.4.4` stock. Not the wedge (C import reads
`metaslab_shift` from the label, so both sides see the same stored value; the
divergence only matters if OX must *recompute* geometry for a pool whose label
says something else — which is not the z2ox/ox2z path). Record it so the
"which C are we parity against" question has the tunable pinned.

---

## ⚠️ W3 — `features_for_read` is a fixed 3-boolean set; stock C enables a larger default set at create

**OX (writer).** `label_features`, `crates/oxidefs-zfs/src/vdev/label.rs:1282-1288` —
**exactly** three booleans, always:
```rust
feats.set_bool("com.delphix:hole_birth", true);
feats.set_bool("com.delphix:embedded_data", true);
feats.set_bool("com.klarasystems:vdev_zaps_v2", true);
```
Emitted in **both** config flavors: the vdev-label config
(`vdev_config_generate` `label.rs:1206`) and the MOS config object
(`vdev_mos_config_generate` `label.rs:1255`).

**C (stock 2.4.4).** `spa_label_features` / the `zfeature` table's default-enabled
set (`feature_isdefault`) — a **superset** (hole_birth, embedded_data,
bookmark_v2, zstd, empty_bpobj, and the always-on dnode/checksum features). OX's
set is the **reduced default** of the deployed Klaras build (the label doc at
`label.rs:1278-1281` records it as byte-verified against the oracle `tank`,
`freshpool`, and a fresh 64 MiB pool).

**Why it is ⚠️, not 🔴.** C's import reads `features_for_read` from the label
and enables *exactly* what is listed (a pool from an older ZFS with fewer
features is importable), so a **smaller** set is self-consistent and does not
block import. The risk is only the reverse — a C code path assuming a feature
is on that the label didn't enable — and OX's writer follows the "feature off"
path consistently, so both sides agree on the enabled set. Record it because the
user's directive names **pool features** as a first-class parity dimension and
because a stock-C-vs-deployed-C mismatch here would surface the moment the
reference binary changes.

**Residual ❓.** The enabled set also gates on-disk structure (spacemap bonus
V1, per-vdev ZAP shape D2, pool-dir extras D1). W1's fix must re-check that the
state-driven top surface does not change any feature-gated emission.

---

## ⚠️ W4 — create-time vdev/pool guid is deterministic FNV-1a, not C's random

**OX (writer, create path).** `guid_from_seed`,
`crates/oxidefs-zfs/src/spa/mod.rs:211-225` — FNV-1a over a seed string mixed
with the node index; `0`-guarded. OX's own comment (`mod.rs:209-210`):
*"OpenZFS uses `getrandom()` here; the parity oracle masks GUID values, so a
stable derivation is sufficient."*

**C (2.4.4).** `vdev_alloc_common`, `module/zfs/vdev.c:700-735`: when the
config has **no** guid (`guid == 0`) it calls `spa_generate_guid(NULL|spa)`
(`vdev.c:720,725`) — a **random** guid (root/pool guid unique system-wide; leaf
guid unique in-pool). When the config **has** a guid (the import path), C uses
the label's value verbatim (`vdev.c:2463` → `vdev_alloc_common`).

**Difference.** Create-time guid *values* differ (deterministic FNV vs random).
**Not a wedge, and not observable in the bidirectional import test** — the test
is import → operate → re-import, and on import **both** sides read the guid
from the label (C `vdev.c:2463`; OX ledger **G1**), so each direction preserves
the writer's guids and the per-pool `guid_sum` stays self-consistent; the
oracle **masks** guids in label comparison. Recorded as an **assumption** (the
oracle must keep masking guids), not a functional break. **Residual risk:** if
OX ever *recreates* (not imports) a C pool, the FNV guids/guid_sums diverge
from C's random originals — a create-parity question, not the import wedge.

**RESOLVED (2026-11-08, Component 4 — `BINARY_PARITY_PLAN.md` §1.15).** The
FNV stand-in is gone: `guid_from_seed` was replaced by per-run random draws
via the `EntropySource` trait (`oxidefs-kernel/src/random.rs`; userspace
`StdEntropy` over `/dev/urandom`, matching C `random_get_pseudo_bytes`; the
deterministic `SplitMixEntropy` remains only as the documented test-fixture /
no_std placeholder). The "residual risk" (recreate-parity divergence) is
closed: OX create now emits the same *class* of guid C does, and the oracle's
guid masking (`label_compare.py` `CONFIG_MASKS_TOP`) continues to hold —
gate-3 verified PASS post-change (all 4 labels equal modulo masks).

---

---

## 🔴 R1 — z2ox multi-top read-back = `Error::Corrupt`: the single-address-space model ignores the DVA `vdev` id (READER-side, distinct from W1)

**Status: 2026-10-31, ROOT CAUSE CONFIRMED + EMPIRICALLY VERIFIED (A/B live run).**

**Symptom (live).** C builds a **2-top** pool (`mirror-0`: leg_0/leg_1; `mirror-1`:
leg_add_0/leg_add_1), creates a dataset, writes 8 MiB, `zpool sync`, `zpool
export`. OX `opool import` succeeds (both tops `ONLINE`), but
`ofs fs read <ds> payload.bin` fails `rc=1`, empty file,
`cannot read 'payload.bin': data corrupt or checksum mismatch` (=`oxidefs_core::Error::Corrupt`,
EIO). This blocks z2ox **multi-top** bidirectional parity.

**Root cause (confirmed in the real read path, not the test double).**
OX's read path drives the device I/O with **the DVA's `offset` only, and never
consults the DVA's `vdev` id** — there is no `vdev_lookup(spa, dva_vdev)`
equivalent at all:

- `crates/oxidefs-zfs/src/arc/mod.rs:768-772` — `ArcCache::read`'s miss path
  loops the replica DVAs and does `zio_read(txg, SyncRead, dva.offset, psize)`
  then `z.execute(executor)`. The only field read off the DVA is `dva.offset`.
- `crates/oxidefs-zfs/src/io/api.rs:44-49` — `zio_read` sets a physical `offset`
  on a single `Zio`; `BlockIoExecutor::read` then does
  `self.backend.read(offset, buf)` against **one fixed `BlockIo` backend**.
  No vdev selection, no mirror fan-out, no per-leg routing at this layer.
- `crates/oxidefs-zfs/src/io/blkptr.rs:79-81` — `DvaRaw::vdev()` decodes the
  24-bit vdev id (word0 bits 32-55, `SPA_VDEVBITS`). OX's read path never calls
  it.

**Why this breaks a C multi-top pool.** C's metaslab allocator distributes blocks
across **all** tops; each block's DVA carries a global **pre-order** vdev id
(root=0, mirror-0=1, leg_0=2, leg_1=3, mirror-1=4, leg_add_0=5, leg_add_1=6)
and an offset **relative to that leg**. On import OX rebuilds a flat vdev table
but then reads *every* DVA from the **first top** (the single address space) at
the DVA's offset. Blocks C placed on **top A** read back correctly (top A is the
first top); blocks C placed on **top B** are read from top A at top-B-relative
offsets, wrong bytes, fletcher4/checksum fail, `Error::Corrupt`.

**This is a KNOWN architectural limitation, NOT a W1 regression.** It is the
documented K7-4 scope decision:

- `crates/oxidefs-zfs/src/spa/vdev.rs:15-27` — *"This **single-address-space
  architecture** (… the DVA's `vdev` field is always 0, and the space allocator
  is one global `MetaslabGroup`) cannot yet give an added top its **own**
  allocatable space — that requires the DVA vdev-id routing + per-top metaslabs
  C uses, which is out of scope here."*
- `crates/oxidefs-zfs/src/spa/vdev.rs:239-241` — *"In this single-address-space
  model an added top carries **no** allocatable space of its own (K7-4)…."*
- `crates/oxidefs-zfs/src/spa/import.rs:335-338` — import sorts tops so the data
  top (`id`=0) leads, because *"the single-address-space model routes every
  block to the root's first child."*

**Verdict.** `🔴` root cause of the z2ox multi-top read-back failure. **Distinct
from W1** (W1 is a *writer*-surface / label-re-emission concern — the per-top
`metaslab_array`/`metaslab_shift`/`nonallocating` fields; R1 is a *reader*/
address-space concern — how a DVA is turned into a leg+offset). W1 being fixed
cannot make OX read back blocks that live on top B, because OX has no concept of
"which leg this DVA points at."

**Impact / scope consequence.**

- **Multi-top z2ox read-back is architecturally impossible** until OX implements
  per-vdev DVA routing (C `vdev_lookup(spa, dva_vdev)` + per-top metaslabs + a
  multi-address-space write path — the K7-4 feature, a large lift). It is **not**
  fixable by any writer-surface change.
- **Single-top z2ox read-back should still work** (every block addresses the one
  top). The W1 writer-side proof and the z2ox **data** bar should therefore be
  validated on a **single-top** pool; the multi-top case is gated on K7-4.
- The always-on bidirectional harness must either (a) use a **single-top** pool
  for the z2ox read-back cell, or (b) mark the multi-top read-back cell as
  **KNOWN-UNMET (K7-4)** rather than a regression.

**Isolation experiment (RECOMMENDED → RUN + CONFIRMED 2026-10-31).** C
creates a 1-top pool, writes `A`, then (for the multi-top arm) `zpool add` a 2nd
top and writes `B`, sync+export. OX imports and reads. **Result (live):**

- **Single-top control** (`w1s1`, mirror s0/s1, 8 MiB payload): C write md5
  `8c54362b58807cc13d75182952a35c85` → OX `opool import` → `ofs fs read` →
  read-back md5 `8c54362b58807cc13d75182952a35c85`. **✅ byte-identical** — the
  read path is correct for a single top.
- **Multi-top** (`w1proof`, 2×2-leg, 8 MiB): OX import OK (both tops `ONLINE`),
  read-back **`Error::Corrupt` / empty**.

The single-top-clean / multi-top-fail split is exactly R1's prediction: the
read path (`dva.offset` only, `dva.vdev` ignored) addresses top 1 correctly but
cannot address top 2+. Root cause is now **confirmed by experiment, not just
source.

---

## 🔴 E1 — z2ox multi-top **EXPORT** fails in `dsl.sync` (`metaslab free: NoSpaceLeft`): K7-4 single-address-space (SYNC-side, same root as R1; **NOT** a W1 regression)

**Status: 2026-10-31, live repro (z2ox `w1proof`, 2×2-leg C pool) — panic
now guarded: the export fails with a clean `NoSpaceLeft` error (`rc=1`)
instead of a panic (`rc=101`); the multi-top export itself remains blocked
on K7-4 (per-top metaslab groups + DVA-vdev routing).**

**Symptom (live, original).** OX `opool export w1proof` on the C-built
multi-top pool panicked (userland — the box stays clean: D-state 0, zfs
refcount 0, no kernel panic):
```
thread 'main' panicked at crates/oxidefs-zfs/src/metaslab/mod.rs:300:14:
metaslab free: region must be allocated: NoSpaceLeft
export rc=101
```
`rc=101` (Rust panic); the pool is **not** exported and the labels are
**unchanged** — the panic fires in export **step 1** (`dsl.sync`,
`spa/export.rs:44-47`), *before* the step-2 label re-emit (`spa/export.rs:70-94`),
so no label bytes are touched and the C-original surface survives.

**Fixed 2026-10-31 (panic → clean error).** The free path is now fallible
end-to-end (`Metaslab::free`/`MetaslabGroup::free`/`DmuSuperblock::free_block`/
`free_block_replicas` and their callers in `dmu`, `dsl`, `zil`, `zfsfs` —
full diff in git): the `NoSpaceLeft`/`Corrupt` from a `SpaceMap::free` of an
unallocated run now propagates up to `Spa::export` as a clean error instead of
`.expect(...)`-panicking. Live re-run:
```
OFS_ROOT=/tmp/w1proof/oxroot ./target/debug/opool export w1proof
→ cannot export 'w1proof': no space left on device   (rc=1, no backtrace)
```
The single-top control `w1s1` still exports green (`rc=0`). This is
**error-propagation, not a no-op**: a silent free of an unallocated run would
hide double-frees (C detects them under `ZFS_DEBUG_ZIO_FREE`) and corrupt
accounting; OX is now *stricter* than C's infallible
`zfs_range_tree_subtract`. The `OFS_DEBUG_P07AB` free-instrumentation added
during diagnosis was removed. C's own `w1proof` import was exported
(`sudo zpool export w1proof`, box clean). **The multi-top export itself still
fails** — the block C placed on top B (e.g. `0x2009000`, unallocated in
OX's top-A map per the instrumented run; `zdb` ground truth: C used top A
5.47M / top B 2.70M) cannot be freed until K7-4 lands (option a below).

**Isolation (live A/B).** The same command on the single-top `w1s1` control:
**`rc=0` (success)**, D-state 0. So the panic is **multi-top specific** — a
single-top pool exports cleanly.

**Root cause (K7-4 single-address-space; same root as R1).** OX models a pool
as **one global `MetaslabGroup`** with the DVA `vdev` id always 0
(`spa/vdev.rs:15-27`, the R1 single-address-space doc). C's multi-top pool has
**two distinct space maps** (`metaslab_array` = object **256** on top A, object
**65** on top B — confirmed live on both the C-orig labels and the OX-imported
`Vdev` table). OX's one global metaslab group cannot represent two distinct
space maps; during the export `dsl.sync` it `Metaslab::free`s a region
(`metaslab/mod.rs:288-300`) that its own space map reports as **not allocated**
→ `.expect("metaslab free: region must be allocated")` panics. This is the
sync/free face of the same K7-4 limitation that makes multi-top **read-back**
fail (R1) — a **different code path**, not a W1 regression.

**Relationship to W1 (proven independently).** The **W1 label-config writer is
correct and proven for this pool** — OX's import preserved each top's real
state (`Vdev` table: top A `noalloc=false, ms_array=256, ms_shift=24`; top B
`noalloc=false, ms_array=65, ms_shift=24` — the live `dump_imported_surface`),
so `node_config` (which branches on `vd.noalloc`, `label.rs:1004-1018`) would
re-emit **both** tops as real allocating tops with their own `metaslab_array`.
The regression test `mos_config_emits_each_top_s_own_metaslab_surface` pins
this. E1 blocks the **full** export (and hence the "OX re-emits → C
re-imports" z2ox proof) at the *sync* layer, but the W1 writer surface itself
is faithful.

**Verdict.** `🔴` still blocks the z2ox multi-top **export → C re-import** live
proof, but the failure is now a **clean error** (`NoSpaceLeft`, `rc=1`), not a
panic — single-top export remains green. **Same K7-4 root as R1**
(single-address-space), a **different code path** (sync/free vs read-back).
**Not a W1 regression.** The remaining fix is the **K7-4 architectural work
(option a)**: per-top `MetaslabGroup` + DVA-vdev routing in import, read, and
alloc/free (C's `metaslab_free_dva` + `metaslab_class` rotor), which unblocks
**both** read-back (R1) and export (E1). **Design note:**
[`k7_4_design.md`](k7_4_design.md).

**Phase 1 (K7-4, 2026-10-31).** `SpaSpace` + DVA-vdev threading landed:
the w1proof export now degrades as `data corrupt or checksum mismatch` (`rc=1`,
no backtrace) — a top-B DVA names a top the phase-1 one-group model does not
model, and `SpaSpace::free` maps that to `Error::Corrupt` (C-faithful: C
asserts on an unmodeled vdev; stricter than the phase-0 offset-only route,
which could have silently freed the wrong region). Single-top re-verified
green (`w1s1` import/export rc=0; ox2z C re-import ONLINE with the C-written
payload md5 `8c54362b58807cc13d75182952a35c85` byte-identical). Multi-top
export still blocked on phases 3–4 (`k7_4_design.md` §5).

---

## ✅/❓ Writer-surface audit map (this pass)

| # | OX writer (what hits disk) | OX loc | C reader/assumption | C loc | Verdict |
|---|---------------------------|--------|---------------------|-------|---------|
| W1 | per-top `metaslab_array`/`shift`/`nonallocating` | NOW `Vdev.noalloc/ms_array/ms_shift` + state-driven `node_config` + `build_node` populate + `vdev_add` set | read per-top into state; emit own state; `ms_shift==0` ⇒ no metaslabs | `vdev.c:1015-1022`, `vdev.c:1632`, `vdev_label.c:504-522`, `spa.c:9190-9212` | ✅ FIXED |
| W1b | `vdev_zap_top`/`vdev_zap_leaf` per-vdev ZAP stamp | `node_config` `label.rs:1050-1062`; `VdevZapLayout` `label.rs:852-862` | added top MUST own its ZAPs (`ASSERT leaf_zap != 0`) | `spa.c:9190-9212`, `vdev_label.c:581-606` | 🔴 (couples W1) |
| W2 | metaslab geometry (shift) | `metaslab_shift_for` `mod.rs:858-886` | `vdev_metaslab_set_size` (floor 16, no 24-floor) | `vdev.c:2996-3038`, `vdev.c:90-99` | ⚠️ |
| W3 | `features_for_read` enabled set | `label_features` `label.rs:1282-1288` (emitted `label.rs:1206,1255`) | default-enabled `zfeature` set (superset) | `module/zfs/zfeature.c` (stock) | ⚠️ |
| W4 | create-time vdev/pool guid value | `guid_from_seed` `spa/mod.rs:211-225` | random `spa_generate_guid` when config guid==0; label's guid verbatim on import | `vdev.c:700-735`, `vdev.c:2463` | ⚠️ (oracle masks guid; non-wedge) |
| R1 | **READER**: DVA→leg routing on read-back | `arc/mod.rs:768-772` reads `dva.offset` only; `io/api.rs` one fixed `BlockIo`; `blkptr.rs:79-81` `vdev()` never called; `spa/vdev.rs:15-27` single-address-space | `vdev_lookup(spa, dva_vdev)` picks the leg; per-top metaslabs | `module/zfs/spa.c` `spa_read`/`vdev_lookup`; `metaslab` per-vdev | 🔴 **K7-4 limit** (multi-top z2ox read-back = `Error::Corrupt`; NOT a W1 regression) |
| E1 | **EXPORT/SYNC**: `dsl.sync` `Metaslab::free` of an unallocated region (multi-top) | `spa/export.rs:44-47` (step 1 `dsl.sync`); `Metaslab::free` now fallible (propagates `NoSpaceLeft`) | per-top `metaslab_free` over each top's own space map | `module/zfs/metaslab.c` | 🔴 **K7-4 limit, panic guarded** (multi-top z2ox `opool export` fails cleanly `NoSpaceLeft` rc=1, no panic; single-top rc=0; same root as R1; NOT a W1 regression) |
| — | config head (`version/name/state/txg/pool_guid/errata/min_alloc/max_alloc/hostname`) | `config_head` `label.rs:1114-1127` | `spa_config_generate` head | `module/zfs/spa_config.c` | ❓ (to audit) |
| — | `hostname` value | `system_hostname` `label.rs:1267-1276` | `utsname()->nodename` | `spa_config.c` | ❓ |
| — | vdev-label vs MOS config split (`top_guid`/`guid`/`vdev_children` placement) | `vdev_config_generate` `label.rs:1162-1209`; `vdev_mos_config_generate` `label.rs:1233-1258` | `spa_config_generate` (vd!=rvd / vd==rvd branches) | `spa_config.c:409-413` | ❓ (import contract documented in `label.rs:1129-1157`) |
| — | `min_alloc` leaf-derivation | `min_alloc`/`pool_alloc` `label.rs:1086-1107` | `vdev_get_min_alloc` | `vdev_label.c:513` | ❓ (to audit) |
| — | export re-emission of the full config | `spa/export.rs:70-94` | `spa_export` state stamp | `module/zfs/spa.c` | ⚠️ (feeds W1 + ledger **V1**) |
| — | space-map bonus V1 (committed length 320 vs V0 24) | `dsl/pool/sync.rs` | `dmu_spacemap_write` / bonus | `metaslab.c`, `spacemap.c` | ✅ (V1 fixed, prior session) |

**Not yet line-checked (next):** `assemble_mos_root` dnode-array packing
(`dsl/pool/create.rs:1074`) vs C `dsl_pool_sync`; the export state stamp +
force gate (ledger **V1**); the per-vdev-ZAP *import* gate coupling (sentinel
+ `vdev_zap_map` — D2). (Guid is resolved in **W4**; the config head / `hostname`
/ `min_alloc` / label-vs-MOS split are in the audit map above as ❓.)

---

## Trigger summary (post-fix)

- **ox2z** (OX creates 1 real top + adds 1 config-only top; C imports): PASSES.
  OX is the writer; the added top is now state-marked `noalloc` and re-emitted
  as C's non-allocating shape.
- **z2ox** (C creates + adds a REAL 2nd top; OX imports → OX re-emits → C
  re-imports): **W1 writer PROVEN** for this pool — OX's import preserved each
  top's real `noalloc`/`ms_array`/`ms_shift` (top A `256`/`24`, top B `65`/`24`,
  both `noalloc=false`), and `node_config` (branches on `vd.noalloc`) would
  re-emit **both** tops as real; the `mos_config_emits_each_top_s_own_metaslab_surface`
  regression test is green. **BUT the full z2ox live proof is BLOCKED by E1** —
  `opool export` fails cleanly in `dsl.sync` (`no space left on device`, `rc=1`
  — the former `metaslab free: NoSpaceLeft` panic is now guarded by a fallible
  free path; multi-top specific, K7-4 single-address-space, same root as R1)
  *before* the label re-emit, so the "OX re-emits → C re-imports" step cannot be
  exercised until K7-4 lands. See **§W1** + **§E1**.
- **z2ox multi-top EXPORT (🔴 E1, panic guarded 2026-10-31):** `opool export`
  fails with a clean `NoSpaceLeft` error during `dsl.sync` (export step 1),
  before the label re-emit — **no panic, no backtrace** (was: `rc=101` panic at
  `metaslab/mod.rs:300`; the free path is now fallible end-to-end and the
  `NoSpaceLeft`/`Corrupt` propagates to `Spa::export`). **Multi-top specific**
  (single-top `w1s1` exports fine, `rc=0`). Root cause is the **K7-4
  single-address-space** model (one global `MetaslabGroup`; C's pool has two
  distinct space maps, objects 256 + 65) — the sync/free face of the same
  limitation as R1. **Not a W1 regression.** Still blocks the z2ox export → C
  re-import proof. See **§E1**.
- **z2ox multi-top READ-BACK (🔴 R1, NEW):** OX imports a C multi-top pool
  fine (both tops `ONLINE`) but **cannot read C's data back**
  (`ofs fs read` → `Error::Corrupt` / "data corrupt or checksum mismatch").
  Root cause is **not** W1: OX's read path (`arc/mod.rs:768-772`) reads every
  DVA from the first top using **only `dva.offset`**, never `dva.vdev` — the
  documented K7-4 single-address-space model. Blocks C put on the 2nd top read
  back as garbage. Multi-top z2ox read-back is **architecturally impossible**
  until per-vdev DVA routing (K7-4) lands; it is **not** fixable by any
  writer-surface change. See **§R1**.
- **Scope consequence for the harness:** the z2ox **data** read-back cell must
  use a **single-top** pool (which OX *can* address) to prove the W1/data path,
  and the **multi-top** read-back cell must be marked **KNOWN-UNMET (K7-4)**
  rather than counted as a regression. **W1 itself — the label metaslab surface —
  is PROVEN** for the multi-top `w1proof` pool (the OX import preserved each
  top's real state, top A `256`/`24` + top B `65`/`24` both `noalloc=false`, and
  `node_config` would re-emit both tops as real; the regression test is green).
  The **multi-top export** cell (E1) and the **multi-top read-back** cell (R1)
  are both **KNOWN-UNMET (K7-4)** — they block the full z2ox end-to-end until
  per-vdev DVA routing + per-top metaslabs land.
- The always-on bidirectional harness (the "always run the full test" goal) is
  the regression guard for exactly this class — build it once the live re-run
  is green.
