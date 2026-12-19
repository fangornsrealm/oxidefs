# 25.04 — Pool Plane: metaslab classes (V-D6), special-top routing, SLOG storage, L2ARC path

> **Goal:** complete the pool-plane allocation + caching substrate so
> OpenZFS 2.4.x's allocation-class model is functional — per-top (per-vdev)
> metaslabs (the **V-D6** gap that blocks both special-top routing and the
> raidz per-top note), live special-top allocation routing
> (`special_small_blocks` + `DMU_OT_SPECIAL`), **SLOG storage** (LWBs on the
> log vdev, `LWB_FLAG_SLOG`), and the **L2ARC caching path** (ARC→L2ARC
> write-on-evict + L2ARC read-hit). The vdev *types* are already implemented
> (log 15.38, l2cache 15.39, special 15.31–15.37); this doc lands the
> *data path*.
>
> **Retires (95_ register):** **P3.1** (ZIL-on-SLOG storage — the log vdev is
> ✅, the LWB-on-log half is deferred at `zil/commit.rs:57` + `LWB_FLAG_SLOG`
> at `zil/abi.rs:156`), **P3.2** (the ARC→L2ARC caching path — the l2cache
> vdev is ✅, no read/write acceleration yet), **P3.3** (special-top live
> allocation routing — `spa/create.rs:139-147`: "the special top's group is
> not installed in the engine's live allocator"), and the **V-D6 per-top
> metaslab** gap (the P1.49 raidz note + the P3.3 special note, one root
> cause). P3.13's *special-vdev* half is covered here (the `dmu_redact` half
> is 25_05's).
>
> **Prereq:** metaslab + space-map persistence (P0.5 ✅), ARC (L3 ✅),
> ZIL (L6 ✅), the special/log/l2cache vdev types (15.x ✅).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **The vdev types are ✅, the data path is not.** The special top, log vdev,
  and l2cache vdev are all implemented and `status -v` renders the
  `special:`/`logs:`/`cache:` sections (`95_` P2.32 ✅, the `pool.rs`
  sections at :796-849). But:
  - **Special-top routing:** `spa/create.rs:139-147` — "the special top's
    group is **not** installed in the engine's live allocator … routing the
    engine does not yet implement". The `preferred_class()` predicate exists
    (`spa/mod.rs:585`, tests `metadata_types_go_to_special` /
    `plain_data_default_is_normal`) but it is a **predicate-only pin** —
    allocation does not actually route to the special top.
  - **SLOG storage:** `zil/commit.rs:57` — "block is taken from the pool's
    allocatable space (**SLOG deferred**)". `LWB_FLAG_SLOG` is deferred
    (`zil/abi.rs:156`). The log vdev exists (`Spa::create_log`
    `spa/create.rs:186`) but LWBs are not allocated from it.
  - **L2ARC:** the `l2cache` vdev is implemented (15.39, `spa/l2cache.rs`)
    but there is **no ARC→L2ARC caching path** (no read/write acceleration,
    `95_` P3.2).
  - **V-D6 per-top metaslabs:** the allocator uses a **single-pool
    `MetaslabGroup`** (the P1.49 raidz note: "V-D6 per-top metaslabs still
    deferred (single-pool `MetaslabGroup`)"). This single group is the root
    cause blocking special-top routing (a live special-top group would leak
    the engine's MOS allocations onto the special top, `create.rs:139-147`)
    and the raidz per-top accounting.
- **The space-map codec supports per-vdev maps** (P0.5 ✅, the K9 space-map
  import path reads per-vdev maps) — so the substrate for per-top metaslabs
  exists; the engine just uses one group.
- **The metaslab class C surface** (`metaslab_class_t`, `spa_preferred_class`)
  is the model to port — see §2.

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| metaslab classes | `include/sys/metaslab.h` — `metaslab_class_t`, `metaslab_class_create` (:105), `metaslab_class_balance` (:109), `metaslab_alloc(spa_t *, metaslab_class_t *, …)` (:83), the `MS_CLASS_*` enum (the normal / log / special / l2cache classes) |
| class routing | `include/sys/spa.h:1106` — `spa_preferred_class(spa_t *spa, const zio_t *zio)` (the per-ZIO class selection; the `vdev_alloc_bias_t` the engine already models, `create.rs:443`) |
| special top | `module/zfs/spa.c` — `spa_add_special` / `spa_add_special_log` (the special top creation, the `special_small_blocks` + `DMU_OT_SPECIAL` routing), `module/zfs/metaslab.c` — the `MS_SPECIAL` class |
| SLOG / log vdev | `module/zfs/zil.c` — `zil_lwb_allocate` / `zil_lwb_flush` (the LWB on the log vdev, the `LWB_FLAG_SLOG` bit), `module/zfs/vdev_log.c` (the log vdev's `vdev_log_initialize`/`flush`) — *note: `vdev_log.c` is not in this Klaras fork's `module/zfs/` listing; the log vdev's ops are in `vdev.c` + `vdev_file.c` with the `is_log` config property, `95_` P3.1 / `20_PLAN_vdev_types.md` §4.3.4* |
| L2ARC | `module/zfs/l2arc.c` (the `l2arc_write_buffers` on eviction, `l2arc_read` on lookup, the `l2hdr` format, `l2arc_evict`) — *note: `l2arc.c` is not in this Klaras fork's `module/zfs/` listing either; the L2ARC surface is the `l2cache` vdev + `spa.c`'s `spa_load_l2cache`/`spa_add_l2cache`, which the engine already models (`spa/l2cache.rs`)* |
| DDT / redact | cross-ref 25_05 (`dmu_redact` + the special-vdev `DMU_OT_SPECIAL` half is here) |

> **Note on the Klaras fork:** `vdev_log.c` and `l2arc.c` are **not present**
> in `zfs-2.4.4/module/zfs/` (confirmed by listing). This fork models the log
> + l2cache vdevs as **disk-typed vdevs with the `is_log` / `isl2cache`
> config properties** (the `20_PLAN_vdev_types.md` §4.3.4 finding: "C loads
> SLOG/L2ARC vdevs as disk-typed vdevs with the `is_log` / `isl2cache`
> config properties (`vdev.c:875-880`)"). The **allocation-class** model
> (`metaslab_class_t` + `spa_preferred_class`) **is** present in
> `include/sys/metaslab.h` + `include/sys/spa.h` — that is the port target.

---

## 3. Scope

**In scope (the data path for the three already-implemented vdev types):**

1. **V-D6 per-top metaslabs** — replace the single-pool `MetaslabGroup` with
   per-vdev-top metaslab arrays (the `metaslab_class_t` model). This is the
   root-cause fix that unblocks both special-top routing (P3.3) and the
   raidz per-top accounting (the P1.49 V-D6 note).
2. **Special-top allocation routing** — install the special top's group in the
   allocator, route small-block + `DMU_OT_SPECIAL` allocations to it (the
   `spa_preferred_class` / `vdev_alloc_bias_t` model, the
   `special_small_blocks` dataset property actually routing), `DMU_OT_SPECIAL`
   objects to the special class.
3. **SLOG storage** — LWB allocation from the log vdev (the `zil_lwb_allocate`
   / `zil_lwb_flush` model), the `LWB_FLAG_SLOG` bit set, the log space-map
   class (the `MS_LOG` class), `zpool status` log: section already renders —
   the *write path* is the gap.
4. **L2ARC caching path** — the ARC eviction → L2ARC write path (the
   `l2arc_write_buffers` model), the ARC lookup hitting L2ARC (the
   `l2arc_read` model), the `l2hdr` format.
5. **Tests** (see §5).

**Out of scope:**

- The vdev *types* themselves (✅, 15.x — do not re-plan).
- **DDT / dedup persistence** (25_05's job — the `DMU_OT_SPECIAL` + DDT
  interaction is cross-referenced).
- **L2ARC on the *special* top** (C's `spa_add_special` can take a
  `special + l2cache` combo; the routing is here, the combo is a C detail —
  document it, the single-class routing is the MVP parity).
- **The log-space-map *state*** (P2.9, K9 G5 — "do not implement, the main
  space maps are the durable truth" — the conformance note + decode-acceptance
  test is already done per `13.02` G5; keep it as-is).

---

## 4. Steps (in order)

### Step 1 — V-D6 per-top metaslabs (the root-cause fix)

- **What:** the allocator uses a single `MetaslabGroup` for the whole pool.
  C uses `metaslab_class_t` (one class per allocation-class: normal / log /
  special / l2cache), each a `MetaslabGroup` over its vdev subset. Port the
  class model: a `MetaslabClass { name, group, vdevs }` + the
  `spa_preferred_class(zio)` selection (the `vdev_alloc_bias_t` the engine
  already models, `create.rs:443`). The normal class keeps the data top; the
  log/special/l2cache classes get their vdevs.
- **Where:** `crates/oxidefs-zfs/src/spa/` (the `MetaslabGroup` →
  `MetaslabClass` model), `crates/oxidefs-zfs/src/spa/metaslab.rs` (the
  per-class group), `crates/oxidefs-zfs/src/spa/mod.rs` (the
  `preferred_class()` predicate — already exists, `:585` — now it selects the
  *class*, not just a bool), `crates/oxidefs-zfs/src/spa/create.rs` (install
  the per-class groups).
- **Invariant:** the **normal class** must keep the exact single-top
  byte-parity it has today (the 1482-test green net, `create.rs:139-147`
  note) — the new classes are *additive* (log/special/l2cache), the normal
  path is unchanged.
- **Tests:** a per-top-metaslab pin (a special top's allocation does not leak
  onto the data top's space map — the `create.rs:139-147` failure mode is the
  regression to prevent); the existing `metadata_types_go_to_special` /
  `plain_data_default_is_normal` tests stay green (now *real*, not
  predicate-only); the draid/raidz lifecycle cells (P2.29/P1.49 ✅) stay green
  (the per-top accounting is the V-D6 fix they were missing).

### Step 2 — special-top allocation routing

- **What:** with the per-class groups (Step 1), route:
  - small-block allocations (≤ `special_small_blocks`, the dataset property)
    → the special class;
  - `DMU_OT_SPECIAL` objects → the special class;
  - the rest → the normal class.
  This is the `spa_preferred_class` (spa.h:1106) + `vdev_alloc_bias_t`
  (create.rs:443) model. The `special_small_blocks` dataset property
  (already in `commands/ofs`) now actually *routes*.
- **Where:** `crates/oxidefs-zfs/src/spa/mod.rs` (the `preferred_class(zio)`
  selection — the `:585` predicate becomes the real router),
  `crates/oxidefs-zfs/src/dmu/` (the `DMU_OT_SPECIAL` allocation),
  `crates/oxidefs-zfs/src/spa/metaslab.rs` (the special-class group).
- **Tests:** a special-top routing test (a small-block write on a
  `special_small_blocks`-set dataset lands on the special leg — verify by
  which file/vdev receives the bytes, the `metadata_types_go_to_special`
  test upgraded from predicate-only to a *real* byte-location check); the
  `plain_data_default_is_normal` test (large data still on the data top).

### Step 3 — SLOG storage (LWB on the log vdev)

- **What:** LWB allocation from the log vdev (the `zil_lwb_allocate` model).
  The `LWB_FLAG_SLOG` bit is set on a LWB allocated from the log class
  (the `zil/abi.rs:156` deferred bit — now live). The LWB is written to the
  log vdev (not the data top's allocatable space, the
  `zil/commit.rs:57` deferred note — now live). On `fsync`/`O_SYNC`, the
  LWB flush is durable (the `flush` = durable contract, 25_06 E2's model).
- **Where:** `crates/oxidefs-zfs/src/zil/commit.rs` (the LWB allocation —
  the `:57` deferred note), `crates/oxidefs-zfs/src/zil/abi.rs` (the
  `LWB_FLAG_SLOG` bit, `:156`), `crates/oxidefs-zfs/src/spa/` (the log-class
  group from Step 1), `crates/oxidefs-zfs/src/zil/claim.rs` (the
  `zil_lwb_flush` model).
- **Tests:** a log-durable-commit test (a LWB is written to the log device —
  verify by which file/vdev receives the bytes; `fsync` latency pin); a
  crash test (kill -9 after `fsync` → re-import → the LWB is on the log vdev,
  the data is durable).

### Step 4 — L2ARC caching path

- **What:** the ARC eviction → L2ARC write path (the `l2arc_write_buffers`
  model) + the ARC lookup hitting L2ARC (the `l2arc_read` model). The
  `l2hdr` format (the L2ARC header, the `l2hdr_t` in C `l2arc.h`). The
  `l2cache` vdev (already ✅, `spa/l2cache.rs`) is the target; the ARC
  (`arc/mod.rs`) is the source.
- **Where:** `crates/oxidefs-zfs/src/arc/` (the `l2arc_write_buffers` +
  `l2arc_read` model — a new `l2arc.rs` module), `crates/oxidefs-zfs/src/spa/l2cache.rs`
  (the target vdev), `crates/oxidefs-zfs/src/arc/mod.rs` (the eviction →
  L2ARC handoff).
- **Tests:** an L2ARC populate + read-hit test (the `cache:` vdev receives
  real data — an ARC eviction writes to the L2ARC; a subsequent read that
  misses the ARC hits the L2ARC; verify the L2ARC received the bytes);
  the existing `cache:` lifecycle cell stays green.

### Step 5 — no-regression gate

- **What:** the 1482-test `oxidefs-zfs` lib net, the draid/raidz lifecycle
  cells (P2.29/P1.49 ✅), the `special`/`log`/`cache` lifecycle cells (15.x
  ✅), and the `metadata_types_go_to_special` / `plain_data_default_is_normal`
  tests all stay green. The normal-class byte-parity is the hard invariant —
  Steps 1–4 are *additive* (new classes), the normal path is unchanged.
- **Where:** the full `cargo test --workspace` + the `tests/parity/` harness
  (the P/S/X/I rows).

---

## 5. Green gate

- **L4:** the per-top-metaslab pin, the special-top routing test (real
  byte-location), the log-durable-commit test, the L2ARC populate + read-hit
  test — all green.
- **L1:** a special-top pool (small-block write on the special leg) + a SLOG
  pool (LWB on the log device) + a L2ARC pool (L2ARC read-hit) — each is
  importable + functional by stock C 2.4.4 (the `zpool status -v` shows the
  special/log/cache sections with real allocation, the data is
  `md5`-identical).
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (C imports + reads/writes the OX special/SLOG/L2ARC pool) — the safe
  primary bar, `timeout`-bounded. The **zfs→oxide** direction (OX imports a
  C special/SLOG/L2ARC pool) — the HAZARD leg, `--dangerous-ox2z` gated.
- **Regression net:** the 1482-test lib net + the draid/raidz/special/log/
  cache lifecycle cells stay green (Step 5).
- **Register closure:** `95_` P3.1 / P3.2 / P3.3 → `✅ done` (the storage /
  caching / routing halves), the V-D6 note (P1.49) → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the per-top-metaslab change is *core* (every allocation test in the suite is in scope) | Step 1 is additive (new classes); the **normal class** keeps the exact single-top byte-parity (the 1482-test net is the regression net — run it before + after Step 1). |
| a live special-top group leaks the engine's MOS allocations onto the special top (the `create.rs:139-147` failure mode) | Step 1's per-class groups separate the MOS (normal class) from the special class; the `metadata_types_go_to_special` test is upgraded to a *real* byte-location check (Step 2) — the leak is the regression to prevent. |
| the SLOG LWB-on-log changes the ZIL crash-recovery path (the replay must read the LWB from the log vdev, not the data top) | the `LWB_FLAG_SLOG` bit (Step 3) is the discriminator; the crash test in Step 3 pins the replay-from-log-vdev; the existing ZIL crash-recovery tests (P0.9 ✅) are the regression net. |
| the L2ARC read-hit path is a *new* ARC lookup branch (a perf regression on a miss) | the L2ARC is a *cache* (a miss falls through to the data path, no extra cost); the populate + read-hit test (Step 4) pins the hit, the existing ARC tests (P0.11 ✅) pin the miss. |
| the special-top + DDT interaction (the `DMU_OT_SPECIAL` + dedup, 25_05) | the special-class routing is here (Step 2); the DDT persistence is 25_05's — cross-referenced, not duplicated. |

---

## 7. Cross-references

- `12.02_PLAN_LAYER_02_spa.md` — §13.1 #6–#9 (the SLOG / L2ARC / special /
  checkpoint roadmap), §4.3.4 (the log/l2cache as disk-typed + config
  property).
- `20_PLAN_vdev_types.md` — the special/log/l2cache vdev types (✅, 15.x),
  the V-D6 note.
- `12.06_PLAN_LAYER_06_zil.md` — the ZIL LWB substrate (P0.9 ✅), the
  SLOG-deferred note.
- `95_MISSING_FEATURES_PRIORITY.md` — P3.1 / P3.2 / P3.3 / P3.13 (the rows
  retired here), P1.49 (the V-D6 note), P2.32 (the status/config surface ✅).
- `14.16_PLAN_parity_ops_matrix.md` — Wedge discipline, the live-C bars.
- **25_05** (DDT/dedup) — the `DMU_OT_SPECIAL` + DDT interaction (this doc
  routes the special class; 25_05 persists the DDT onto it).
- **25_06** (kmod E2) — the `flush` = durable contract (the SLOG LWB flush
  is the substrate 25_06 E2's ZPL data plane builds on).
- **25_11** (CLI/engine) — the `zpool set special_small_blocks` + the
  `zfetch`/`prefetch` surface (this doc's routing is the substrate).
