# 25.12 — ARC + DMU Performance Substrate: 2Q, dirty write-back, dmu_zfetch, ZIL async commit, ZIL bp-tree/kstats

> **Goal:** land the ARC + DMU performance substrate so OxideFS's read/write
> path is as fast as OpenZFS 2.4.x — the **ARC 2Q** (the MRFU: MRU/MFU + two
> ghost lists, `arc_adjust_tunables`), the **ARC dirty write-back** (the
> `arc_dirty` list + the `dmu_tx` dirty-buffer integration), the
> **`dmu_zfetch`** prefetch (the sequential/random/stream heuristics), the
> **ZIL async commit** (the `zil_commit_writer` thread + waiters), and the
> **ZIL `zil_bp_tree` (AVL) + `zil_kstats`** (the LWB→bp tree + the kstat
> counters). The MVP is a write-through single LRU with a synchronous ZIL
> commit — correct but not fast.
>
> **Retires (95_ register):** **P3.8** (ARC dirty write-back + `dmu_tx`
> dirty integration — "MVP is write-through"), **P3.9** (ARC 2Q — "Optional
> perf (no parity impact)"), **P3.11** (`dmu_zfetch` / advanced prefetch
> streams), **P1.17** (ZIL async commit — "a **P2** perf item, not a
> K0–K6 gate"), **P3.20** (ZIL `zil_bp_tree` (AVL) + `zil_kstats_*`
> counters). Plus the **`sa_cache`** (the `12.04` E6 optional — the
> attribute-lookup fast path).
>
> **Prereq:** ARC (L3 ✅ — the MVP write-through LRU, 25 tests), DMU
> (L4 ✅), ZIL (L6 ✅), the `no_std` core (the perf changes are
> std-layer or `no_std`-clean).
>
> **Date:** 2026-12-19.
>
> **Note:** this is a **perf** doc — no parity impact (the `95_` P3.9
> "Optional perf (no parity impact)" note). The correctness bars are the
> crash-consistency tests + the existing green gates (the perf changes must
> not regress a correctness bar). The `no_std` build must not break (the
> `--features no_std` gate is the regression net).

---

## 1. Current status (verified)

- **The MVP ARC is a write-through single LRU** (`12.03` §0.3: "the ARC is
  now the DMU dbuf read/write target (P0.11 ✅)"; the `12.03` §0.3 #5:
  "2Q … and the `zfs_arc_*` tunables are deferred"). The `ArcCache`
  (`arc/mod.rs`) with `cksum_salt` at `:313` (the P1.15 ✅ salt plumbing) is
  the current structure — a single LRU list, no ghost lists, no
  MRU/MFU.
- **No ARC dirty write-back** — `12.03` §0.3 #3: "MVP is write-through";
  the `dmu_tx` dirty-block commit is ✅ (P0.12) but there is no ARC
  dirty-list (the dirty buffer flush on eviction).
- **No `dmu_zfetch`** — the `12.04` C6: "the sequential + random heuristics
  can stay deferred per §2, but the *stream* bookkeeping and
  `dmu_prefetch_wait` are used by ZPL for `readahead` and by ZVOL"; the
  grep for `zfetch`/`prefetch` in `dmu` returns no-op hooks (the stream
  logic is absent).
- **Synchronous ZIL commit** — `12.06` §0.3 #7: "ZIL async commit
  (`zil_commit_writer` thread + waiters) … the `oxidefs-zfs` core is
  `no_std` and keeps the commit path **synchronous / single-threaded by
  design**". The `zil/commit.rs:57` (the SLOG-deferred note, 25_04's
  territory) is the substrate.
- **No ZIL bp-tree / kstats** — `12.06` §0.2: the `zil_kstats_*` are
  "stubbed"; the LWB→bp tree is a `Vec` (the P3.20 row).
- **The C oracle** (`zfs-2.4.4/module/zfs/`):
  - **ARC 2Q:** `arc.c` — `arc_mru`/`arc_mfu`/`arc_mru_ghost`/
    `arc_mfu_ghost` (the state transitions, `:3755-3759`),
    `arc_adjust_tunables`, the `zfs_arc_dirty_limit_percent` (:445).
  - **`dmu_zfetch`:** `dmu_zfetch.c` — `dmu_zfetch_stream_create` (:248) /
    `dmu_zfetch_stream_remove` (:212) / `dmu_zfetch_stream_fini` (:203),
    the `zfetch_t`/`zstream_t` state machine (the sequential/random
    heuristics).
  - **ZIL async:** `zil.c` — the `cv_init`/`cv_wait`/`cv_broadcast`
    (:1347/:1535/:1550), the `zil_commit_writer` (the `zilog.c`
    `zil_sums`/`zil_kstats`, the `wmsum_init` :368).
  - **`sa_cache`:** `sa.c` — `sa_cache` (:215), `sa_cache_constructor`
    (:218), `sa_cache_destructor` (:228).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| ARC 2Q (the MRFU) | `module/zfs/arc.c` — `arc_mru`/`arc_mfu`/`arc_mru_ghost`/`arc_mfu_ghost` (the 4-list structure + the state transitions, `:3755-3759`), `arc_access`/`arc_evict`/`arc_state_init`, `arc_adjust_tunables` (the `zfs_arc_*` enforcement), the `zfs_arc_dirty_limit_percent` (:445) |
| ARC dirty write-back | `module/zfs/arc.c` — `arc_dirty` (the dirty list), `arc_write` (the flush on eviction / on the `zfs_arc_write` threshold), `module/zfs/dmu_buf.c` — the `dmu_tx_commit` + the `dbuf` dirty → `arc_dirty` handoff |
| `dmu_zfetch` | `module/zfs/dmu_zfetch.c` — `dmu_zfetch_stream_create` (:248) / `dmu_zfetch_stream_remove` (:212) / `dmu_zfetch_stream_fini` (:203), the `zfetch_t`/`zstream_t` state machine, `dmu_prefetch`/`dmu_prefetch_wait`/`dmu_zfetch_stream_free` |
| ZIL async commit | `module/zfs/zil.c` — `zil_commit` + the `zil_commit_writer` cv loop (the `cv_init`/`cv_wait`/`cv_broadcast`, :1347/:1535/:1550), the commit-list batching |
| ZIL bp-tree + kstats | `module/zfs/zfs_log.c` (the `zil_kstats`/`zil_sums`, the `wmsum_init` :368) + `module/zfs/zil.c` (the LWB→bp tree, the AVL-backed table) |
| `sa_cache` | `module/zfs/sa.c` — `sa_cache` (:215), `sa_cache_constructor`/`sa_cache_destructor` (the attribute-lookup fast path) |

---

## 3. Scope

**In scope (the perf substrate, no parity impact):**

1. **ARC 2Q** — the MRFU: the 4-list structure (`arc_mru`/`arc_mfu`/
   `arc_mru_ghost`/`arc_mfu_ghost`) + the access/eviction transitions (C
   `arc.c`) + the ghost lists + the `zfs_arc_meta_limit`/`zfs_arc_sys_free`/
   `zfs_arc_min`/`zfs_arc_max` enforcement (the 7 MVP knobs from P2.18
   already exist as the ABI — thread them in).
2. **ARC dirty write-back** — the `arc_dirty` list + the `arc_write` on
   eviction / on the `zfs_arc_write` threshold + the `dmu_tx` dirty-buffer
   integration (C `dmu_buf.c` `dmu_tx_commit` + the `dbuf` dirty →
   `arc_dirty` handoff).
3. **`dmu_zfetch`** — the `zfetch_t`/`zstream_t` state machine (the
   sequential/random/stream heuristics, C `dmu_zfetch.c`) + the
   `dmu_prefetch`/`dmu_prefetch_wait`/`dmu_zfetch_stream_free` + the ZPL
   read path (the `zfsfs` read → `dmu_prefetch`) + the ZVOL read path + the
   `zfetch` on/off/auto pool/dataset property (the `zpool set zfetch`
   surface — cross-ref 25_11's prefetch CLI for the flag; here: the engine).
4. **ZIL async commit** — the std `ZilWriter` substrate (the writer thread
   + the commit-list batching + the waiters). The core stays `no_std`; the
   async writer is a **std-layer** concern (the FUSE/kmod host process is the
   thread owner). The `fsync`/`O_SYNC` semantics are unchanged (the sync
   path remains the fallback).
5. **ZIL bp-tree + kstats** — the AVL-backed LWB table (the `24_AVL_BUG_NOTE`
   AVL is the substrate) + the `zil_kstats` counters wired to the 25_10
   iostat surface.
6. **`sa_cache`** — the attribute-lookup fast path (C `sa.c` `sa_cache`), the
   `zfs_sa_cache_max` tunable.
7. **Tests** (see §5).

**Out of scope:**

- The **L2ARC** (25_04's job — the ARC→L2ARC caching path; this doc's 2Q is
  the *first-level* cache, the L2ARC is the second).
- The **ZIL legacy write path** (25_03's decision — document-and-refuse;
  cross-ref).
- The **per-dataset `zfetch` property** (the CLI surface is 25_11's; the
  engine is here).
- The **`zil_kstats` on the kmod** (the in-kernel kstat surface is 25_06's;
  the userspace `zil_kstats` is here).

---

## 4. Steps (in order)

### Step 1 — ARC 2Q (the MRFU)

- **What:** the 4-list structure (`arc_mru`/`arc_mfu`/`arc_mru_ghost`/
  `arc_mfu_ghost`) + the access/eviction transitions (C `arc.c`). The ghost
  lists (the `arc_mru_ghost`/`arc_mfu_ghost`). The `zfs_arc_meta_limit`/
  `zfs_arc_sys_free`/`zfs_arc_min`/`zfs_arc_max` enforcement (the 7 MVP
  knobs from P2.18 — thread them in).
- **Where:** `crates/oxidefs-zfs/src/arc/mod.rs` (the `ArcCache` — the
  single LRU → the 4-list MRFU), `crates/oxidefs-zfs/src/arc/` (the
  `arc_access`/`arc_evict`/`arc_state_init` model), the `zfs_arc_*` knobs
  (the P2.18 ✅ ABI).
- **Transition:** keep the existing LRU behind a feature flag until the 2Q
  tests are green, then flip (the `12.03` §0.3 #5 "after the MVP gates are
  green" note).
- **Tests:** an ARC 2Q cell (a `zfs_arc_max`-set ARC → the 2Q eviction is
  correct: a hot page stays, a cold page is evicted to the ghost list, a
  ghost-list page is re-accessed → promoted); the existing ARC tests (25
  tests, P0.11 ✅) stay green.

### Step 2 — ARC dirty write-back

- **What:** the `arc_dirty` list + the `arc_write` on eviction / on the
  `zfs_arc_write` threshold + the `dmu_tx` dirty-buffer integration (C
  `dmu_buf.c` `dmu_tx_commit` + the `dbuf` dirty → `arc_dirty` handoff). The
  crash-consistency invariant: a dirty buffer must be flushed before its
  txg is declared synced — the existing `Spa::sync` is the gate.
- **Where:** `crates/oxidefs-zfs/src/arc/mod.rs` (the `arc_dirty` list +
  the `arc_write`), `crates/oxidefs-zfs/src/dmu/` (the `dmu_tx_commit` +
  the `dbuf` dirty → `arc_dirty` handoff), `crates/oxidefs-zfs/src/spa/`
  (the `Spa::sync` gate — the existing sync loop).
- **Crash-consistency:** the dirty-buffer flush is gated on the
  `Spa::sync` (the txg-sync); the kill -9 mid-sync test pins it.
- **Tests:** a dirty-write-back cell (a dirty buffer → the ARC eviction
  flushes it; the data is durable); a crash test (kill -9 mid-sync → no
  corruption — the dirty buffer is flushed before the txg is synced).

### Step 3 — `dmu_zfetch` (the prefetch)

- **What:** the `zfetch_t`/`zstream_t` state machine (the sequential/random/
  stream heuristics, C `dmu_zfetch.c`). The `dmu_prefetch`/
  `dmu_prefetch_wait`/`dmu_zfetch_stream_free`. The ZPL read path (the
  `zfsfs` read → `dmu_prefetch`) + the ZVOL read path. The `zfetch`
  on/off/auto pool/dataset property (the engine; the CLI is 25_11's).
- **Where:** `crates/oxidefs-zfs/src/dmu/zfetch.rs` (new — the
  `dmu_zfetch` model), `crates/oxidefs-zfs/src/zfsfs/fs/data.rs` (the ZPL
  read path — the `dmu_prefetch`), `crates/oxidefs-zfs/src/zvol/` (the ZVOL
  read path), `crates/oxidefs-zfs/src/dsl/prop.rs` (the `zfetch` property).
- **Tests:** a `dmu_zfetch` cell (a sequential read → the prefetch is
  correct: the next block is prefetched; a random read → no prefetch); the
  ZPL read path (the `zfsfs` read → the `dmu_prefetch`); the `zfetch`
  property (on/off/auto).

### Step 4 — ZIL async commit (the std `ZilWriter`)

- **What:** the std `ZilWriter` substrate (the writer thread + the
  commit-list batching + the waiters). The core stays `no_std`; the async
  writer is a **std-layer** concern (the FUSE/kmod host process is the
  thread owner). The `fsync`/`O_SYNC` semantics are unchanged (the sync path
  remains the fallback). The durability contract: `fsync` waits on the
  writer's completion for that dataset's LWB.
- **Where:** a new std crate (`oxidefs-zil-async` or the
  `oxidefs-server` std layer) — the `ZilWriter` (the writer thread + the
  commit-list batching + the waiters), the existing `Zilog::commit`
  (synchronous, the fallback), the `cv`-equivalent (the Rust
  `Condvar`/`mpsc` channel).
- **Durability:** the `fsync` waits on the writer's completion (the
  commit-list batching is the `zil_commit` model).
- **Tests:** a ZIL-async cell (an async ZIL commit → the `fsync` waits on
  the writer → the data is durable); a crash-recovery test (kill -9 with
  in-flight async commits → the ZIL replay recovers exactly the fsync'd
  set); the existing ZIL tests (P0.9 ✅) stay green (the sync path is the
  fallback).

### Step 5 — ZIL bp-tree + kstats

- **What:** the AVL-backed LWB table (the `24_AVL_BUG_NOTE` AVL is the
  substrate) + the `zil_kstats` counters wired to the 25_10 iostat surface
  (the userspace version; the in-kernel kstat is 25_06's).
- **Where:** `crates/oxidefs-zfs/src/zil/` (the `zil_bp_tree` — the `Vec`
  → the AVL; the `zil_kstats` — the stub → the real counters), the
  `24_AVL_BUG_NOTE` AVL module (the substrate).
- **Tests:** a ZIL bp-tree cell (the LWB→bp table is an AVL — the lookup is
  correct); the `zil_kstats` cell (the counters are populated + wired to
  the iostat surface).

### Step 6 — `sa_cache` (the attribute-lookup fast path)

- **What:** the attribute-lookup fast path (C `sa.c` `sa_cache`), the
  `zfs_sa_cache_max` tunable. The `12.04` E6: "Port the `sa_cache`
  optimization if/when attribute lookups show up in a profile."
- **Where:** `crates/oxidefs-zfs/src/sa/core.rs` (the `sa_cache` — the
  attribute-lookup fast path), the `zfs_sa_cache_max` tunable (the 25_07
  surface).
- **Tests:** a `sa_cache` cell (an attribute lookup → the cache hit is
  correct; the `zfs_sa_cache_max` → the cache evicts).

### Step 7 — no-regression gate

- **What:** the 25 ARC tests (P0.11 ✅), the ZIL tests (P0.9 ✅), the DMU
  tests (L4 ✅), and the `cargo test --workspace` + the `--features no_std`
  + the `--features zstd` builds all stay green. The perf changes are
  *additive* (a new 2Q, a new dirty list, a new `zfetch`, a std `ZilWriter`,
  a new AVL) — the existing paths are unchanged (the sync ZIL path is the
  fallback).
- **Where:** the full test suite + the `no_std` build gate.

---

## 5. Green gate

- **L4:** the ARC 2Q cell, the dirty-write-back cell, the `dmu_zfetch`
  cell, the ZIL-async cell, the ZIL bp-tree cell, the `sa_cache` cell —
  all green.
- **Crash-consistency (the perf-correctness bar):** the kill -9 mid-sync
  test (the dirty write-back), the kill -9 with in-flight async commits
  test (the ZIL async) — both pass (no corruption, the fsync'd data is
  durable).
- **Regression net:** the 25 ARC tests + the ZIL tests + the DMU tests +
  the `no_std` build all stay green (Step 7). The perf changes are *no
  parity impact* (the `95_` P3.9 note) — the correctness bars are the
  crash-consistency tests + the existing green gates.
- **Register closure:** `95_` P3.8 / P3.9 / P3.11 / P1.17 / P3.20 → `✅
  done` (the perf substrate), the `sa_cache` (the `12.04` E6).

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the 2Q change is *large* (a new 4-list structure + the ghost lists) | keep the existing LRU behind a feature flag until the 2Q tests are green, then flip (Step 1); the 25 ARC tests (P0.11 ✅) are the regression net. |
| the dirty write-back changes the crash-recovery path (a dirty buffer must be flushed before the txg is synced) | the crash-consistency invariant (the dirty buffer flush is gated on the `Spa::sync`) is pinned by the kill -9 mid-sync test (Step 2); the existing ZIL + DMU tests (P0.9 ✅ / L4 ✅) are the regression net. |
| the ZIL async is a std-layer change (the core is `no_std` + sync by design) | the `ZilWriter` is a **std crate** (the `oxidefs-zil-async` or the `oxidefs-server` std layer) — the core stays `no_std` + the sync path is the fallback (Step 4); the `--features no_std` build must not break (Step 7). |
| the `dmu_zfetch` is a new prefetch path (a perf regression on a random read) | the `zfetch` heuristics (the sequential/random state machine, C `dmu_zfetch.c`) are the oracle (Step 3); the random-read test (no prefetch) pins it. |
| the ZIL async + the ZIL legacy write path (25_03's document-and-refuse) interact | the ZIL async is the *modern* path (the `zil_commit_writer`); the legacy write path is 25_03's decision (document-and-refuse, cross-ref) — the two are orthogonal (the modern path is the tested surface). |
| the `sa_cache` is a new cache (a memory regression) | the `zfs_sa_cache_max` tunable (the 25_07 surface) is the bound (Step 6); the `sa_cache` cell (the cache evicts) pins it. |

---

## 7. Cross-references

- `12.03_PLAN_LAYER_03_arc.md` — §0.3 (the remaining work: the 2Q, the
  dirty write-back, the `zfs_arc_*` tunables), §0.3 #5 (the 2Q, "after the
  MVP gates are green").
- `12.04_PLAN_LAYER_04_dmu.md` — C6 (the `dmu_zfetch`), E6 (the `sa_cache`).
- `12.06_PLAN_LAYER_06_zil.md` — §0.3 #7 (the ZIL async commit), §0.2 (the
  `zil_kstats` stubs).
- `24_AVL_BUG_NOTE.md` — the AVL substrate (the `zil_bp_tree` + the
  `sa_cache` cache).
- `95_MISSING_FEATURES_PRIORITY.md` — P3.8 / P3.9 / P3.11 / P1.17 / P3.20
  (the rows retired here), the `sa_cache` (the `12.04` E6).
- **25_04** (pool plane) — the L2ARC (the second-level cache; this doc's 2Q
  is the first-level).
- **25_07** (tunables) — the `zfs_arc_*` + `zfs_sa_cache_max` tunables
  (the sysfs surface for this doc's knobs).
- **25_10** (hardening) — the `zil_kstats` iostat surface (the userspace
  version; the in-kernel kstat is 25_06's).
- **25_11** (CLI/engine) — the `zpool set zfetch` CLI surface (this doc's
  `dmu_zfetch` engine is the substrate).
