# 25.11 — CLI / Engine Completion: checkpoint, history/errlog, upgrade, trim/initialize/condense/prefetch, iostat, events, ZAP U*, fs/ss limits

> **Goal:** complete the CLI/engine surface so the OpenZFS 2.4.x `zpool`/
> `zfs` verb + property set is functional with C-exact behavior — the
> **checkpoint + rollback** (the 2nd uberblock + the DSL rollback), the
> **history + errlog** (the pool-dir ZAPs + the `zpool history`/
> `zpool status` errlog surface), the **`zpool upgrade` CLI→engine routing**
> (the O12 `feature_enable` is ✅ — wire the CLI), the **5 maintenance
> verbs** (`trim`/`initialize`/`condense`/`prefetch`/`ddtprune`), the
> **`iostat`** (pool + dataset), the **`events`** (the zevent queue), the
> **`status`/`list` missing flags**, the **ZAP U2/U4/U5/U8** (the
> `zap_value_search` / `ZAP_FLAG_HASH64` / `ZAP_FLAG_PRE_HASHED_KEY` /
> `zap_prefetch`), the **`zfs refcount`** surface (the `zap_value_search`
> consumer), and the **P3.16 fs/ss count limits** (the
> `dsl_dir_*fs_ss_limit*` + the `dsl_pool_wrlog` surface). The CLI *verbs*
> for most are ✅ (the `23_PLAN` Phase A–G); the **engine** verbs are the
> gap.
>
> **Retires (95_ register):** **P2.25's residual** (the CLI is ✅; the
> engine `PoolTrim`/`PoolInitialize`/`PoolCondense`/`PoolPrefetch`/
> `PoolDdtPrune` are `NotSupported` — the `DdtPrune` half is 25_05's),
> **P2.26** (`iostat` + `events` + `status`/`list` flags), **P2.27's
> residual** (the engine `PoolCheckpoint`/`PoolDiscardCheckpoint`/
> `PoolUpgrade`/`PoolGetHistory` are `NotSupported`), **P3.5** (the errlog
> / history / feature negotiation), **P3.16** (the `dsl_pool_wrlog` + the
> `dsl_dir_*fs_ss_limit*`), **P3.18** (the ZAP U2/U4/U5/U8 + the `zap_
> prefetch`). Plus the **P3.24 `zfs refcount`** (🆕 absent) + the
> **`zpool checkpoint`/`zfs rollback`** (the P3.4 checkpoint).
>
> **Prereq:** K7 (the scan/scrub engine ✅, the `iostat` stats surface),
> 25_04 (the pool plane — the `special_small_blocks`/`zfetch` surface),
> 25_05 (the DDT — the `ddtprune` half), ZAP (P0.7 ✅).
>
> **Date:** 2026-12-19.
>
> **Scope-resolution (resolves the P4.16 contradiction):** the `95_` P4.16
> note ("`vdev_trim`/`vdev_initialize` (maintenance ports) … 'If a later
> K-phase needs one, add it then — do not speculatively port'") is a
> *deliberate override* — the goal is now **full parity**, not MVP, so
> `trim`/`initialize`/`condense`/`prefetch` are **in-scope** (the C
> `vdev_trim.c`/`vdev_initialize.c`/`livelist`/`zfetch` ports). This
> resolution is recorded here + in 25_13.

---

## 1. Current status (verified)

- **The CLI verbs are ✅ (the `23_PLAN` Phase A–G)** — the `version`/`get`/
  `set`/`online`/`offline`/`clear`/`reopen`/`reguid`/`sync` (Phase B ✅),
  the `add`/`remove`/`attach`/`detach`/`replace`/`labelclear`/`split`
  (Phase C ✅), the `scrub`/`resilver`/`trim`/`initialize`/`condense`/
  `prefetch`/`ddtprune` (Phase D ✅ — "CLI verbs + wire descriptor; engine
  `PoolTrim`/`PoolInitialize`/`PoolCondense`/`PoolPrefetch`/`PoolDdtPrune`
  still `NotSupported`"), the `iostat`/`status` flags/`list` flags/
  `events`/`wait` (Phase E — `wait` ✅, the `iostat`/`events`/`status`+
  `list` flags are the gap), the `checkpoint`/`upgrade`/`history` (Phase F
  — "CLI verbs + wire descriptor; engine `PoolCheckpoint`/
  `PoolDiscardCheckpoint`/`PoolUpgrade`/`PoolGetHistory` still
  `NotSupported`"), the `create`/`import`/`export` flags (Phase G ✅).
- **The engine verbs are the gap** — the `23_PLAN` note: the engine
  `PoolTrim`/`PoolInitialize`/`PoolCondense`/`PoolPrefetch`/`PoolDdtPrune`
  + `PoolCheckpoint`/`PoolDiscardCheckpoint`/`PoolUpgrade`/`PoolGetHistory`
  are `NotSupported`. The `PoolWait` is `NotSupported` (the 95_ P2.26
  `wait` note: "CLI verb + wire descriptor; engine `PoolWait` still
  `NotSupported`").
- **The C surface exists** (`zfs-2.4.4/`):
  - **checkpoint/rollback:** `module/zfs/spa_checkpoint.c` (the `spa_
    checkpoint*`), `module/zfs/dsl_dataset.c` — `dsl_dataset_rollback_check`
    (:3141) / `dsl_dataset_rollback_sync` (:3269), the 2nd uberblock slot.
  - **history/errlog:** `module/zfs/spa_history.c` (the `zpool history`
    surface), `module/zfs/spa_errlog.c` (the `zpool status` errlog),
    `lib/libzfs/libzfs_pool.c` + `lib/libzutil/zutil_pool.c` (the
    `zpool_history`/`zpool_get_history` CLI surface), the `org.illumos:
    pool_history` pool-dir ZAP.
  - **upgrade:** the O12 write side is ✅ (`DslPool::feature_enable`,
    2026-11-15, `14.16` O12) — the CLI→engine routing is the gap (the
    `23_PLAN` Phase F note).
  - **trim/initialize/condense/prefetch:** `module/zfs/vdev_trim.c` (the
    `vdev_trim`), `module/zfs/vdev_initialize.c` (the `vdev_initialize`),
    the `livelist` (the `zfs_clone_livelist_*` test surface — the
    `condense`), the `dmu_zfetch` (the `prefetch`, 25_12's engine).
  - **iostat:** the `zpool_iostat`/`zfs_iostat` surface (the `man/man8/
    zpool-iostat.8`, the `lib/libzfs/` iostat surface — the pool/dataset
    I/O stats), the `vdev`/`dmu` stats surface.
  - **events:** the `zpool events` surface (the `man/man8/zpool-events.8`,
    the `lib/libzfs/` zevent queue, the `zpool_events` CLI), the `events -f`
    follow (the 95_ P4.8 note — the non-follow rows are in-scope, `-f` is
    a parity-refusal).
  - **ZAP U2/U4/U5/U8:** `module/zfs/zap.c` — `zap_value_search` (:1113),
    `module/zfs/zap.c` + `include/sys/zap.h` (the `ZAP_FLAG_HASH64` (:325
    in `zap.h`), `ZAP_FLAG_PRE_HASHED_KEY`, `zap_prefetch`).
  - **`zfs refcount`:** `include/sys/zfs_refcount.h` (the `zfs_refcount`
    surface — the `zap_value_search` consumer, the 95_ P3.24 🆕 row).
  - **fs/ss limits:** `module/zfs/dsl_dataset.c` — `dsl_fs_ss_limit_check`
    (:1568/:1600/:1668), the `dsl_pool_wrlog` (the `12.07` §2 note: "the
    write-log feature — stub the counters").

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| checkpoint + rollback | `module/zfs/spa_checkpoint.c` (the `spa_checkpoint*` + the 2nd uberblock slot), `module/zfs/dsl_dataset.c` — `dsl_dataset_rollback_check` (:3141) / `dsl_dataset_rollback_sync` (:3269) |
| history + errlog | `module/zfs/spa_history.c` (the `zpool history` surface), `module/zfs/spa_errlog.c` (the `zpool status` errlog), `lib/libzfs/libzfs_pool.c` + `lib/libzutil/zutil_pool.c` (the `zpool_history`/`zpool_get_history` CLI), the `org.illumos:pool_history` pool-dir ZAP (the rolling 256-entry append) |
| upgrade (CLI routing) | the O12 ✅ (`DslPool::feature_enable`, `14.16` O12) + `lib/libzfs/libzfs_pool.c` (the `zpool_upgrade` CLI surface) |
| trim/initialize | `module/zfs/vdev_trim.c` (the `vdev_trim`), `module/zfs/vdev_initialize.c` (the `vdev_initialize`) |
| condense | the `livelist` (the `zfs_clone_livelist_*` test surface — the `vdev_initialize` + the `dsl_destroy` livelist) |
| prefetch | `module/zfs/dmu_zfetch.c` (the `dmu_zfetch` — the 25_12 engine; the `zpool set zfetch` surface is here) |
| iostat | `man/man8/zpool-iostat.8` + `lib/libzfs/` (the `zpool_iostat`/`zfs_iostat` surface, the pool/dataset I/O stats), the `vdev`/`dmu` stats surface (the K7 ✅) |
| events | `man/man8/zpool-events.8` + `lib/libzfs/` (the `zpool_events` surface, the zevent queue), the `events -f` follow (the 95_ P4.8 parity-refusal) |
| ZAP U2/U4/U5/U8 | `module/zfs/zap.c` — `zap_value_search` (:1113), `include/sys/zap.h` — the `ZAP_FLAG_HASH64` (:325), `ZAP_FLAG_PRE_HASHED_KEY`, `zap_prefetch` |
| `zfs refcount` | `include/sys/zfs_refcount.h` (the `zfs_refcount` surface — the `zap_value_search` consumer) |
| fs/ss limits | `module/zfs/dsl_dataset.c` — `dsl_fs_ss_limit_check` (:1568/:1600/:1668), the `dsl_pool_wrlog` (the `12.07` §2) |

---

## 3. Scope

**In scope (the engine verbs + the CLI surface):**

1. **Checkpoint + rollback** — the 2nd uberblock slot + the DSL rollback
   (`zpool checkpoint`/`-d` discard/`-w` wait, `zfs rollback` + `zfs
   rollback -r` + the `@snap` target). The `spa_checkpoint.c` +
   `dsl_dataset_rollback_*` model. The biggest step — sequence it first.
2. **History + errlog** — the pool-dir ZAPs (the `org.illumos:pool_history`
   + the errlog ZAP), the rolling 256-entry append on every mutating
   command, the `opool history`/`zpool status` errlog display, the
   `zpool clear -e` (the errlog clear).
3. **Upgrade CLI routing** — the O12 `feature_enable` engine is ✅ — wire
   the CLI + the `zpool get feature@` rendering + the `zfs upgrade` alias.
4. **The 5 maintenance verbs** — `trim`/`initialize`/`condense`/`prefetch`/
   `ddtprune` (the `vdev_trim.c`/`vdev_initialize.c`/`livelist`/`dmu_
   zfetch` ports; the `ddtprune` half is 25_05's; the `prefetch` engine is
   25_12's — the surface is here).
5. **`iostat`** (pool + dataset) — the `zpool_iostat`/`zfs_iostat` surface
   (the `man/man8/zpool-iostat.8` column set, the `vdev`/`dmu` stats
   surface — the K7 ✅ substrate).
6. **`events`** — the zevent queue (the `zpool_events` surface, the event
   types: `pool.state`/`pool.scan`/`dataset.*`). The `events -f` follow is
   a parity-refusal (the 95_ P4.8 note) — the non-follow rows are in-scope.
7. **The `status`/`list` missing flags** — the `23_PLAN` L467/L476 partials
   (the `-l` leaf, the `-L` labels, the `-C` compact, the `list -o` column
   set — close each).
8. **The ZAP U2/U4/U5/U8** — the `zap_value_search` (C `zap.c:1113`), the
   `ZAP_FLAG_HASH64` (48-bit), the `ZAP_FLAG_PRE_HASHED_KEY`, the
   `zap_prefetch` (the no-op hooks are ✅ per `12.05` — implement the
   stream heuristics).
9. **The `zfs refcount` surface** — the `zap_value_search` consumer (the
   `include/sys/zfs_refcount.h` surface, the `zfs refcount -l/-u/-c`).
10. **The P3.16 fs/ss count limits** — the `dsl_dir_*fs_ss_limit*` (C
    `dsl_fs_ss_limit_check`) + the `dsl_pool_wrlog` surface (the
    `fileset-attribute-count-limit`/`snapshot-count-limit` property family +
    the enforcement check in dataset/snapshot create).
11. **Tests** (see §5).

**Out of scope:**

- The **engine DDT persistence** (25_05's job — the `ddtprune` half is
  25_05's; the surface is here).
- The **`prefetch` engine** (25_12's job — the `dmu_zfetch` engine; the
  `zpool set zfetch` surface is here).
- The **`events -f` follow** (the 95_ P4.8 note — a parity-refusal; the
  non-follow rows are in-scope).
- The **`iostat -c <script>`** (the 95_ P4.9 note — the script-execution
  half is a parity-refusal; the column set is in-scope).

---

## 4. Steps (in order)

### Step 1 — checkpoint + rollback (the biggest step)

- **What:** the 2nd uberblock slot + the DSL rollback. `zpool checkpoint`
  (the `spa_checkpoint.c` — the checkpoint txg, the 2nd uberblock slot) +
  `zpool checkpoint -d` (discard) + `-w` (wait). `zfs rollback` (the
  `dsl_dataset_rollback_check` :3141 / `dsl_dataset_rollback_sync` :3269) +
  `zfs rollback -r` (recursive) + the `@snap` target.
- **Where:** `crates/oxidefs-zfs/src/spa/` (the `spa_checkpoint*` — the
  2nd uberblock slot), `crates/oxidefs-zfs/src/dsl/dataset.rs` (the
  `dsl_dataset_rollback_*`), `crates/oxidefs-server/src/spa_engine.rs`
  (the `SpaPool::checkpoint`/`SpaPool::rollback` engine verbs — the
  `NotSupported` → the real verb), `commands/opool/src/checkpoint.rs`
  (the CLI verb — the `23_PLAN` Phase F ✅, the engine is the gap),
  `commands/ofs/src/` (the `ofs rollback` verb).
- **Risk:** the 2nd uberblock slot touches the O8 green bar (the txg-ring
  pins, `14.16` O8) — the regression net.
- **Tests:** a checkpoint pin (a `zpool checkpoint` → the checkpoint txg is
  set, the 2nd uberblock slot is written); a rollback pin (a `zfs rollback`
  → the dataset is rolled back to the checkpoint, the `md5` is identical);
  a checkpoint-discard pin (a `zpool checkpoint -d` → the checkpoint is
  discarded); the O8 green bar (the txg-ring pins) stays green.

### Step 2 — history + errlog

- **What:** the pool-dir ZAPs (the `org.illumos:pool_history` + the errlog
  ZAP). The rolling 256-entry append on every mutating command. The `opool
  history`/`zpool status` errlog display. The `zpool clear -e` (the errlog
  clear).
- **Where:** `crates/oxidefs-zfs/src/spa/` (the `spa_history.c`/
  `spa_errlog.c` port — the pool-dir ZAPs), `crates/oxidefs-server/src/
  spa_engine.rs` (the `SpaPool::get_history` engine verb — the
  `NotSupported` → the real verb), `commands/opool/src/history.rs` (the
  CLI verb — the `23_PLAN` Phase F ✅, the engine is the gap),
  `crates/oxidefs-user/src/pool.rs` (the `zpool status` errlog display).
- **Tests:** a history pin (a `zpool history` → the rolling 256-entry
  append is there); an errlog pin (a `zpool status` → the errlog is
  displayed); a `zpool clear -e` pin (the errlog is cleared).

### Step 3 — upgrade CLI routing

- **What:** the O12 `feature_enable` engine is ✅ — wire the CLI + the
  `zpool get feature@` rendering + the `zfs upgrade` alias.
- **Where:** `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::upgrade` engine verb — the `NotSupported` → the real verb, the
  O12 `DslPool::feature_enable` substrate), `commands/opool/src/upgrade.rs`
  (the CLI verb — the `23_PLAN` Phase F ✅), `crates/oxidefs-user/src/
  pool.rs` (the `zpool get feature@` rendering).
- **Tests:** an upgrade pin (a `zpool upgrade` → the feature is enabled,
  the `zpool get feature@` shows it); the O12 green bar (the `feature_
  enable` pin, `14.16` O12) stays green.

### Step 4 — the 5 maintenance verbs (trim/initialize/condense/prefetch/
ddtprune)

- **What:** the `vdev_trim.c`/`vdev_initialize.c`/`livelist`/`dmu_zfetch`
  ports. The `ddtprune` half is 25_05's; the `prefetch` engine is 25_12's
  — the surface is here.
- **Where:** `crates/oxidefs-zfs/src/spa/` (the `vdev_trim`/
  `vdev_initialize` port), `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::trim`/`SpaPool::initialize`/`SpaPool::condense`/`SpaPool:
  :prefetch` engine verbs — the `NotSupported` → the real verb),
  `commands/opool/src/` (the CLI verbs — the `23_PLAN` Phase D ✅, the
  engine is the gap).
- **Tests:** a trim pin (a `zpool trim` → the blocks are trimmed); an
  initialize pin (a `zpool initialize` → the blocks are initialized); a
  condense pin (a `zpool condense` → the `livelist` is condensed); a
  prefetch pin (a `zpool set zfetch on` → the `dmu_zfetch` is enabled —
  the 25_12 engine).

### Step 5 — `iostat` (pool + dataset)

- **What:** the `zpool_iostat`/`zfs_iostat` surface (the `man/man8/
  zpool-iostat.8` column set, the `vdev`/`dmu` stats surface — the K7 ✅
  substrate).
- **Where:** `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::iostat` engine verb), `commands/opool/src/` (the `opool
  iostat` CLI — the `23_PLAN` Phase E gap), `commands/ofs/src/` (the `ofs
  iostat` CLI), `crates/oxidefs-user/src/pool.rs` (the `zpool iostat`
  rendering).
- **Tests:** an `iostat` pin (a `zpool iostat` → the pool/dataset I/O
  stats are displayed, the `vdev`/`dmu` stats surface); the K7 green bar
  (the scrub/stats pins) stays green.

### Step 6 — `events` (the zevent queue)

- **What:** the zevent queue (the `zpool_events` surface, the event types:
  `pool.state`/`pool.scan`/`dataset.*`). The `events -f` follow is a
  parity-refusal (the 95_ P4.8 note) — the non-follow rows are in-scope.
- **Where:** `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::events` engine verb), `commands/opool/src/` (the `opool
  events` CLI — the `23_PLAN` Phase E gap), the zevent queue (the
  `lib/libzfs/` zevent model).
- **Tests:** an `events` pin (a `zpool events` → the event types are
  displayed); an `events -f` refusal pin (the `events -f` → the C-exact
  refusal text, the 95_ P4.8 parity-refusal).

### Step 7 — the `status`/`list` missing flags

- **What:** the `23_PLAN` L467/L476 partials (the `-l` leaf, the `-L`
  labels, the `-C` compact, the `list -o` column set — close each).
- **Where:** `commands/opool/src/status.rs`/`list.rs` (the CLI flags),
  `crates/oxidefs-user/src/pool.rs` (the rendering).
- **Tests:** a `status -l` pin (the leaf fields are displayed); a `list -o`
  pin (the column set is displayed).

### Step 8 — the ZAP U2/U4/U5/U8

- **What:** the `zap_value_search` (C `zap.c:1113`), the `ZAP_FLAG_HASH64`
  (48-bit, C `zap.h:325`), the `ZAP_FLAG_PRE_HASHED_KEY`, the
  `zap_prefetch` (the no-op hooks are ✅ per `12.05` — implement the
  stream heuristics).
- **Where:** `crates/oxidefs-zfs/src/zap/core.rs` (the `zap_value_search`/
  the `ZAP_FLAG_HASH64`/the `ZAP_FLAG_PRE_HASHED_KEY`/the `zap_prefetch`),
  the `12.05` U2/U4/U5/U8 (the deferred features).
- **Tests:** a `zap_value_search` pin (a value-search on a ZAP → the entry
  is found); a `ZAP_FLAG_HASH64` pin (a 48-bit hash table → the hash uses
  48 bits); a `zap_prefetch` pin (a prefetch on a ZAP → the stream is
  prefetched).

### Step 9 — the `zfs refcount` surface

- **What:** the `zfs refcount` surface (the `zap_value_search` consumer,
  the `include/sys/zfs_refcount.h` surface, the `zfs refcount -l/-u/-c`).
  The 95_ P3.24 🆕 row.
- **Where:** `crates/oxidefs-zfs/src/zap/core.rs` (the `zap_value_search`
  — the Step 8 substrate), `commands/ofs/src/` (the `ofs refcount` CLI),
  `crates/oxidefs-user/` (the `zfs refcount` rendering).
- **Tests:** a `zfs refcount` pin (a `zfs refcount -l` → the block refcount
  is displayed); a `zfs refcount -u` pin (the unshared blocks); a `zfs
  refcount -c` pin (the content).

### Step 10 — the P3.16 fs/ss count limits

- **What:** the `dsl_dir_*fs_ss_limit*` (C `dsl_fs_ss_limit_check`) + the
  `dsl_pool_wrlog` surface (the `fileset-attribute-count-limit`/
  `snapshot-count-limit` property family + the enforcement check in
  dataset/snapshot create).
- **Where:** `crates/oxidefs-zfs/src/dsl/dataset.rs` (the
  `dsl_fs_ss_limit_check` — the `:1568/:1600/:1668` C model),
  `crates/oxidefs-zfs/src/dsl/pool.rs` (the `dsl_pool_wrlog` — the
  `12.07` §2), `crates/oxidefs-zfs/src/dsl/prop.rs` (the
  `fileset-attribute-count-limit`/`snapshot-count-limit` property).
- **Tests:** a fs/ss-limit pin (a `snapshot-count-limit`-set dataset → a
  snapshot-create that exceeds the limit → the C-exact refusal); a
  `wrlog` pin (the `dsl_pool_wrlog` counters are populated).

### Step 11 — no-regression gate

- **What:** the 1482-test `oxidefs-zfs` lib net, the K7 green bar (the
  scrub/stats pins), the O8 green bar (the txg-ring pins), the O12 green
  bar (the `feature_enable` pin), and the `cargo test --workspace` + the
  `--features no_std` + `--features zstd` builds all stay green. The CLI/
  engine verbs are *additive* (the `NotSupported` → the real verb) — the
  existing gates are unchanged.
- **Where:** the full test suite.

---

## 5. Green gate

- **L4:** the checkpoint pin, the rollback pin, the history pin, the
  errlog pin, the upgrade pin, the trim/initialize/condense/prefetch pins,
  the `iostat` pin, the `events` pin, the `status -l`/`list -o` pins, the
  ZAP U2/U4/U5/U8 pins, the `zfs refcount` pin, the fs/ss-limit pin — all
  green.
- **L1:** the `zpool checkpoint`/`zfs rollback` + the `zpool history`/
  `zpool status` errlog + the `zpool iostat`/`zpool events` + the `zfs
  refcount` surfaces, created by OxideFS, are functional (the C `zpool`/
  `zfs` CLI output is byte-parity) — the O-matrix domain (add the
  checkpoint/history/iostat/events/refcount rows).
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (C `zpool checkpoint`/`zfs rollback` + `zpool history`/`zpool status`
  errlog + `zpool iostat` + `zfs refcount` on the OX pool) — the safe
  primary bar, `timeout`-bounded. The **zfs→oxide** direction (OX `zpool
  checkpoint`/`zfs rollback` on a C pool) — the HAZARD leg,
  `--dangerous-ox2z` gated.
- **Regression net:** the 1482-test lib net + the K7/O8/O12 green bars stay
  green (Step 11).
- **Register closure:** `95_` P2.25 / P2.26 / P2.27 (the residual), P3.4
  (the checkpoint), P3.5 (the history/errlog), P3.16 (the fs/ss limits),
  P3.18 (the ZAP U*), P3.24 (the `zfs refcount`) → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the checkpoint (the 2nd uberblock slot) is the riskiest (it touches the uberblock ring) | the O8 green bar (the txg-ring pins, `14.16` O8) is the regression net — run it before + after Step 1; the checkpoint is *additive* (a new uberblock slot), the existing ring is unchanged. |
| the history/errlog is a new pool-dir ZAP (a MOS byte delta) | the pool-dir ZAP is a *new object* (the `org.illumos:pool_history` + the errlog ZAP), not a re-layout — the O2/O4 dataset-record bars are the regression net (Step 2). |
| the `vdev_trim`/`vdev_initialize` ports are large (C `vdev_trim.c`/`vdev_initialize.c`) | the P4.16 override (the goal is now full parity) justifies the port (the `95_` P4.16 note); the `23_PLAN` Phase D CLI is ✅ (the surface is there), the engine is the gap (Step 4); the K7 green bar (the scrub/stats pins) is the regression net. |
| the `iostat`/`events` surfaces are new (a perf regression) | the `iostat`/`events` are *read-only* surfaces (the `vdev`/`dmu` stats + the zevent queue) — no write path; the K7 green bar (the scrub/stats pins) is the regression net (Step 5/6). |
| the `zfs refcount` is a `zap_value_search` consumer (a ZAP regression) | the `zap_value_search` (C `zap.c:1113`) is the oracle (Step 8); the ZAP tests (P0.7 ✅) are the regression net; the `zfs refcount` is *additive* (a new consumer). |
| the fs/ss count limits are a new budget check (a false refusal) | the `dsl_fs_ss_limit_check` (C `dsl_dataset.c:1568/:1600/:1668`) is the oracle (Step 10); the fs/ss-limit test (the snapshot-create that exceeds the limit → the C-exact refusal) pins it. |

---

## 7. Cross-references

- `23_PLAN_opool_missing_commands.md` — the Phase A–G roadmap (the CLI
  verbs ✅, the engine verbs are the gap).
- `12.05_PLAN_LAYER_05_zap.md` — U2/U4/U5/U8 (the ZAP deferred features).
- `12.07_PLAN_LAYER_07_dsl.md` — §2 (the `dsl_pool_wrlog` + the
  `dsl_dir_*fs_ss_limit*` deferred items).
- `14.16_PLAN_parity_ops_matrix.md` — O8 (the txg-ring pins), O12 (the
  `feature_enable` pin), Wedge discipline.
- `95_MISSING_FEATURES_PRIORITY.md` — P2.25 / P2.26 / P2.27 (the residual),
  P3.4 (the checkpoint), P3.5 (the history/errlog), P3.16 (the fs/ss
  limits), P3.18 (the ZAP U*), P3.24 (the `zfs refcount`), P4.8 (the
  `events -f` parity-refusal), P4.9 (the `iostat -c <script>` parity-
  refusal), P4.16 (the `vdev_trim`/`vdev_initialize` override).
- **25_04** (pool plane) — the `special_small_blocks`/`zfetch` surface
  (this doc's `zpool set zfetch` is the surface).
- **25_05** (DDT/dedup) — the `ddtprune` half (this doc's surface; 25_05's
  engine).
- **25_12** (ARC/DMU perf) — the `dmu_zfetch` engine (this doc's `zpool set
  zfetch` is the surface).
- **25_13** (out-of-scope) — the P4.8/P4.9/P4.16 parity-refusals + the
  P4.16 override.
