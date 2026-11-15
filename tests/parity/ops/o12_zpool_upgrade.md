# L0 — O12 `zpool upgrade` / feature toggle decision table — Phase 1 + Phase 2 (2026-11-15)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O11 are complete (O11 green,
> 2026-10-29). O12 is the **pool-feature** op — `zpool upgrade` and
> `zpool set feature@<name>=enabled` (the **write** side: enablement) and
> `zpool get feature@<name>` / `zpool get all` + the `zpool status`
> `FEAT_DISABLED` block (the **read** side).
>
> **The two halves, up front:**
> * **Write (enablement)** — ✅ implemented 2026-11-15 (`DslPool::
>   feature_enable` + the Spa / SpaPool / CLI / control-plane layers),
>   **parity on code** with C `feature_enable_sync` (zfeature.c:339),
>   pinned by the five `dsl/pool/tests/upgrade.rs` L4 tests.
> * **Read (import a C pool with each feature toggled)** — ✅ **parity on
>   code**: `DslPool::feature_stats` (the C `spa_feature_stats_from_disk`
>   union) reads both feature ZAPs, the CLI renders `disabled` /
>   `enabled` / `active` per C `zpool_prop_get_feature`, and the
>   refuse-never-corrupt gate (P3.1, 99.08) refuses mutating verbs on a
>   pool whose active features are outside OX's modeled set. All three are
>   **L4-pinned**, now including the new `import_reads_every_feature_state_
>   on_a_toggled_c_pool` (the L3 gate's **read half** at L4).
>
> **What is still open:** the three **live-C gates** — L1 (refcount ZAP
> byte-parity on a real C pool), L2 (real C `zpool upgrade` on an OX
> pool), L3 (real C pool with each feature toggled, imported by OX). These
> are the Phase 2/3 green bars (the plan's "Feature matrix" geometry row);
> they require a live OpenZFS kernel and are deliberately **not** run in a
> session with reboot/wedge risk. The L4 pins above close the **logic**;
> the live bars close the **bytes**.

## 0. C's authoritative path (O12)

### 0a. `zpool upgrade` — the upgrade surface

`zpool_do_upgrade` (`cmd/zpool/zpool_main.c`) → `zpool_iter(g_zfs,
upgrade_cb, &cb)` → `upgrade_cb` (`zpool_main.c:11538`), in order:

1. `upgrade_version(zhp, cbp->cb_version)` (`zpool_main.c:11429`) — only
   when the pool's `ZPOOL_CONFIG_VERSION < cbp->cb_version`:
   `zpool_upgrade(zhp, version)` (`lib/libzfs/libzfs_pool.c:4746`) →
   ioctl `ZFS_IOC_POOL_UPGRADE` → kernel `zfs_ioc_pool_upgrade`
   (`module/zfs/zfs_ioctl.c:1885`) → `spa_upgrade(spa, cookie)`. For a
   feature-flags pool the version is already `SPA_VERSION_FEATURES`, so
   this ioctl is a no-op and only the **feature** enablement below runs.
2. `upgrade_enable_all(zhp, &count)` (`zpool_main.c:11485`): walk
   `spa_feature_table[0..SPA_FEATURES)` in **registration order**; **skip**
   `!fi_zfs_mod_supported || (fi_flags & ZFEATURE_FLAG_NO_UPGRADE)`; for
   each feature where `!nvlist_exists(enabled, fguid) &&
   requested_features[i]` (i.e. **enabled** = the GUID is already in the
   pool's `feature_stats`), call
   `zpool_set_prop(zhp, "feature@<uname>", ZFS_FEATURE_ENABLED)`, count it,
   and print — first feature:
   `"Enabled the following features on '<pool>':\n"`, then
   `"\t<uname>\n"` per feature.
3. The **no-upgrade** outcome (nothing to enable) is the `zpool upgrade -a`
   / single-pool message at `zpool_main.c:11909`: `"pool already has all
   supported and requested features enabled."`

**The shape to match:** a table-order walk, `NO_UPGRADE`-skipped, that
enables each not-yet-enabled requested feature via the same `zpool set
feature@<name>=enabled` path, with C's exact two message forms. OX's
`Spa::upgrade_features` (spa/access.rs:231) + `SpaPool::upgrade`
(spa_engine.rs:781) + the `opool upgrade` / control-plane `PoolUpgrade`
handler follow the same shape (D1).

### 0b. `zpool set feature@<name>=enabled` — the single-feature mutation

The **sync** side is C `feature_enable_sync`
(`module/zfs/zfeature.c:339`), reached from `spa_sync_props`
(`module/zfs/spa.c:10342`) at `case ZPOOL_PROP_INVAL:` (`spa.c:10422`) →
`zpool_prop_feature(elemname)` (`spa.c:10423`) → `zfeature_lookup_name`
(`spa.c:10425`) → `spa_feature_enable` (`spa.c:10427`,
`zfeature.c:468`) → `feature_enable_sync`. The five-step order, mirrored
exactly by `DslPool::feature_enable` (dsl/pool/upgrade.rs):

| step | C site (`zfeature.c`) | effect |
|------|----------------------|--------|
| 1. no-op | `:354` `zap_contains(zapobj, guid) == 0 → return` | already enabled in its target ZAP → do nothing |
| 2. deps | `:357-358` `for (fi_depends[i]) spa_feature_enable(...)` | enable each dependency first, in listed order (recurses the full path) |
| 3. desc | `:360-363` `zap_update(desc_obj, guid, 1, strlen+1, desc)` | write the **NUL-terminated** description |
| 4. count | `:365` → `feature_sync` (`:305`) `zap_update(zapobj, guid, 8, 1, &refcount)` | stamp the refcount: `1` iff `ACTIVATE_ON_ENABLE` (`:342`), else `0` |
| 5. txg | `:368` `if (spa_feature_is_enabled(ENABLED_TXG))` → create the ZAP if absent (`:373`), `spa_feature_incr(ENABLED_TXG)` (`:377`), `zap_add(enabled_txg_obj, guid, …, &enabling_txg)` (`:379-381`) | record the enabling txg + bump `enabled_txg`'s refcount |

The target ZAP is `spa_feat_for_write_obj` iff `ZFEATURE_FLAG_READONLY_COMPAT`
else `spa_feat_for_read_obj` (`zfeature.c:343-344`, and `feature_sync`
`zfeature.c:309-310`) — OX's `PoolFeature::for_write` field.

**The shape to match:** the 5-step order, the `ACTIVATE_ON_ENABLE`→1
refcount, the NUL description, the `enabled_txg` bookkeeping, and the
`NO_UPGRADE` / unknown-name refusals. OX's `DslPool::feature_enable`
follows it step-for-step (D1, pinned).

### 0c. `zpool get feature@<name>` / `zpool get all` — the read + render

The **data** is the pool's `feature_stats`, assembled on disk by
`spa_feature_stats_from_disk` (`module/zfs/spa.c:6719`): the **union** of
the `features_for_read` and `features_for_write` ZAPs — `GUID → refcount
(u64)`. (C invariant: each enabled feature appears in exactly one of the
two, so the union has no key collisions.) The in-core accessor is
`feature_get_refcount` (`zfeature.c:235`) /
`feature_get_refcount_from_disk` (`zfeature.c:252`).

The **render** is `zpool_prop_get_feature`
(`lib/libzfs/libzfs_pool.c:1145`):

| input | C result (`libzfs_pool.c:1145-1200`) |
|-------|--------------------------------------|
| `feature@<name>` (name resolves to a GUID) | refcount **absent** → `disabled`; **0** → `enabled`; **>0** → `active` |
| `feature@<name>` (name does **not** resolve) | `-` + `ENOTSUP` |
| `unsupported@<guid>` (GUID present) | refcount **0** → `inactive`; **>0** → `readonly` |
| `unsupported@<guid>` (GUID absent) | `-` + `ENOTSUP` |

`zpool get all`'s expansion is `zpool_expand_proplist`
(`libzfs_pool.c:950`): appends one `feature@<uname>` row per table feature
(`:1001`) **and** one `unsupported@<guid>` row per GUID present in
`feature_stats` but not in the table (`:1020`).

**The shape to match:** the union read, the three-state render, and the
`unsupported@` half. OX's `DslPool::feature_stats` (dsl/pool/access.rs:367)
+ `feature_row` (opool/getprops.rs:865) + the `FEATURES` table follow it
(D2, D4, pinned).

### 0d. `zpool status` — the `FEAT_DISABLED` gate

`zpool_status_reason` (`lib/libzfs/libzfs_status.c`) returns
`ZPOOL_STATUS_FEAT_DISABLED` (`include/libzfs.h:455`) at
`libzfs_status.c:497`: for each table feature that is **requested**
(`c_features[i]` per the pool's `compatibility`) but whose GUID is **absent**
from the pool's `feature_stats` (`!nvlist_exists(feat, fi->fi_guid)`).
The rendered block is:

```
status: Some supported and requested features are not enabled on the pool.
```

A healthy pool (all module-supported features enabled) has the GUID present
for every requested feature, so the block is **suppressed**. OX's
`has_disabled_feature` (oxidefs-user/pool.rs:484) + the render at
`:706` follow it (D3, pinned).

### 0e. The four on-disk feature ZAPs (MOS)

| ZAP (pool-dir key) | content | written by |
|--------------------|---------|-----------|
| `features_for_read`  | `GUID → refcount` for the non-`READONLY_COMPAT` features | `feature_sync` (zfeature.c:305) |
| `features_for_write` | `GUID → refcount` for the `READONLY_COMPAT` features | `feature_sync` |
| `feature_descriptions` | `GUID → NUL-terminated desc` | `feature_enable_sync` (zfeature.c:360) |
| `feature_enabled_txg`  | `GUID → enabling_txg` (created lazily) | `feature_enable_sync` (zfeature.c:373-381) |

The fresh-pool ground truth (the `refc` capture) is what OX's 47-entry
`POOL_FEATURES` table (oxidefs-core/feature.rs) stamps — pinned by
`pool_table_matches_the_c_2_4_4_fresh_pool` and
`feature_stats_is_the_union_of_both_feature_zaps`.

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| feature table | `crates/oxidefs-core/src/feature.rs:95` `POOL_FEATURES` | **47 entries** in C registration order, each `guid`/`desc`/`for_write`/`refcount`/`enabled_txg`/`activate_on_enable`/`depends`/`no_upgrade` (`:28-58`); `feature_uname` (`:76`), `feature_by_name` (`:85`), `POOL_FEATURE_ENABLED_TXG` (`:24`) |
| write (DSL) | `crates/oxidefs-zfs/src/dsl/pool/upgrade.rs:157` `DslPool::feature_enable` | mirrors C `feature_enable_sync`'s 5-step order exactly (no-op → deps → NUL desc → refcount `1`/`0` → `enabled_txg` bookkeeping); no sync (the Spa layer commits) |
| write (Spa) | `crates/oxidefs-zfs/src/spa/access.rs:204` `enable_feature`, `:231` `upgrade_features` | `upgrade_features` walks the table in order, skips `no_upgrade`, single commit (C `upgrade_enable_all`'s shape) |
| write (engine) | `crates/oxidefs-server/src/spa_engine.rs:781` `SpaPool::upgrade`, `:801` `SpaPool::set_feature` | the `opool upgrade` / `set feature@x=enabled` surface |
| write (CLI) | `commands/opool/src/set.rs` + `commands/opool/src/upgrade.rs` | C `zpool_upgrade` / `zpool_set` stderr messages pinned |
| write (control) | `crates/oxidefs-server/src/control.rs:95` `PoolSetProps`, `:109` `PoolUpgrade`, `:542-600` | `feature@` branch + `IocCmd::PoolUpgrade` handler |
| read (DSL) | `crates/oxidefs-zfs/src/dsl/pool/access.rs:367` `DslPool::feature_stats` | the **union** of `features_for_read` + `features_for_write` → `GUID → refcount` (C `spa_feature_stats_from_disk`, spa.c:6719) |
| read (render) | `commands/opool/src/getprops.rs:865` `feature_row` | `feature@<name>`: absent → `disabled`, 0 → `enabled`, >0 → `active`; `unsupported@<guid>`: 0 → `inactive`, >0 → `readonly` (C `zpool_prop_get_feature`, libzfs_pool.c:1145) |
| gate | `crates/oxidefs-zfs/src/dsl/pool/open.rs:694` `evaluate_mutate_gate` → `:709` `feature_gate_reason`, `:761` `props_gate_reason` | refuse-never-corrupt (P3.1, 99.08): refuse mutating verbs when a feature is **active** (refcount>0) **outside** OX's modeled set (the twelve + `empty_bpobj`); read-only verbs stay open |
| status gate | `crates/oxidefs-user/src/pool.rs:484` `has_disabled_feature`, `:706` render | the `FEAT_DISABLED` block (suppressed on a healthy 47-feature pool; C `zpool_status_reason`, libzfs_status.c:497) |
| **L4 pins (write)** | `dsl/pool/tests/upgrade.rs` | `feature_enable_is_a_noop_when_already_enabled`, `feature_enable_refuses_an_unregistered_guid`, `feature_enable_writes_the_c_on_disk_effects`, `feature_enable_stamps_the_activate_on_enable_refcount`, `feature_enable_enables_stripped_dependencies` |
| **L4 pins (read)** | `dsl/pool/tests/create.rs` `feature_stats_is_the_union_of_both_feature_zaps`; `dsl/pool/tests/upgrade.rs` `import_reads_every_feature_state_on_a_toggled_c_pool` | the union on a fresh pool (47) **and** after an A→B import with each feature in a distinct state (active / enabled / disabled) |
| **L4 pins (gate)** | `dsl/pool/tests/import.rs` `gate_refuses_an_unmodeled_active_feature`, `gate_allows_the_modeled_fresh_pool` | the refuse half (unmodeled active) + the allow half (modeled fresh pool) |
| **L4 pins (status)** | `crates/oxidefs-user/src/pool.rs` `o2_full_feature_stats_hides_feat_disabled_block`, `o2_absent_feature_stats_shows_feat_disabled_block`, `o2_partial_feature_stats_shows_feat_disabled_block` | the `FEAT_DISABLED` block suppressed / shown |
| **L4 pins (render)** | `commands/opool/src/getprops.rs` `feature_rows_and_skips` | the `disabled`/`enabled`/`active` + `inactive`/`readonly` render |

## 2. DELTA clusters (D1–D4)

All four clusters are **✅ PARITY on code** — the C path is mirrored
step-for-step and each is L4-pinned. There is **no accepted-class (99.06)
behavior delta** in O12: the write and read sides are pure
feature-registry bookkeeping with no allocation / volatile / rendering
freedom.

### D1 — the write path (`zpool upgrade` / `set feature@x=enabled`)  ✅ PARITY

`DslPool::feature_enable` mirrors C `feature_enable_sync`
(zfeature.c:339) in all five steps: the no-op check (`:354`), the
`fi_depends` recursion in listed order (`:357-358`), the NUL-terminated
description (`:360-363`), the `ACTIVATE_ON_ENABLE`→1 / else 0 refcount
(`:342`, `:365` → `feature_sync` `:305`), and the `enabled_txg`
bookkeeping (`:368-381`). `Spa::upgrade_features` (spa/access.rs:231)
reproduces C `upgrade_enable_all` (zpool_main.c:11485): table order,
`NO_UPGRADE` skip, single commit. The CLI pins C's message forms (the
"already has all supported and requested features enabled." no-op and the
"Enabled the following features on '<pool>':" + per-feature lines).
**Pinned** by the five `upgrade.rs` L4 tests (no-op, unregistered-GUID
refusal, the C on-disk effects, the `ACTIVATE_ON_ENABLE` refcount, and
stripped-dependency enablement).

### D2 — the read path (`zpool get feature@x` / `feature_stats` union)  ✅ PARITY

`DslPool::feature_stats` (access.rs:367) reads the **union** of the
`features_for_read` / `features_for_write` ZAPs exactly as C
`spa_feature_stats_from_disk` (spa.c:6719). `feature_row`
(opool/getprops.rs:865) renders the three states (absent → `disabled`, 0 →
`enabled`, >0 → `active`) and the `unsupported@` half (`inactive` /
`readonly`) exactly as C `zpool_prop_get_feature` (libzfs_pool.c:1145).
**Pinned** by `feature_stats_is_the_union_of_both_feature_zaps` (fresh
pool, 47 entries, for_read + for_write refcounts),
`import_reads_every_feature_state_on_a_toggled_c_pool` (the L3 read half:
a C-shaped pool imported with `lz4_compress` active,
`spacemap_histogram` active, `async_destroy` enabled, `encryption`
disabled — each reads back its exact refcount, the union is 46, the gate
stays open), and `feature_rows_and_skips` (the render).

### D3 — the refuse-never-corrupt gate (mutating verbs on a C pool)  ✅ PARITY

The P3.1 gate (99.08, open.rs:694) evaluates the durable feature ZAPs at
open: a known feature may be **active** (refcount>0) only while it is in
OX's modeled set (the twelve + the `empty_bpobj` protocol); a violation
refuses every mutating verb (`create` / `destroy` / `snapshot`) with
`Error::NotSupported` (C's "not supported" class) while the read-only
surface stays open. This is the **refuse-never-corrupt** invariant
(meta-rule 3): OX never rewrites the free path over state it cannot model.
**Pinned** by `gate_refuses_an_unmodeled_active_feature` (the refuse half:
`bookmarks` activated → verbs refuse, stats still readable) and
`gate_allows_the_modeled_fresh_pool` (the allow half: the modeled active
twelve → verbs proceed).

### D4 — the `FEAT_DISABLED` status gate  ✅ PARITY

`has_disabled_feature` (oxidefs-user/pool.rs:484) reproduces C
`zpool_status_reason` (libzfs_status.c:497): a feature-capable pool whose
`feature_stats` is missing a requested feature shows the
"Some supported and requested features are not enabled on the pool." block;
a healthy 47-feature pool suppresses it. **Pinned** by the three `o2_*`
tests (full / absent / partial `feature_stats`).

## 3. Corrections to prior pins (this session)

- **47 vs 48 `zfeature_register` calls** (the C table,
  `module/zcommon/zfeature_common.c` `zpool_feature_init`): C registers 48
  features total, of which the pool-level (non-`PER_DATASET`) set OX models
  is **47** — the `zpool get feature@` / `zpool upgrade` surface. The
  per-dataset (`ZFEATURE_FLAG_PER_DATASET`) half stays engine-specific in
  `oxidefs-zfs` (the oxidefs-core/feature.rs doc note). The 47-entry set is
  the verified ground truth (pinned by
  `pool_table_matches_the_c_2_4_4_fresh_pool` +
  `feature_stats_is_the_union_of_both_feature_zaps`'s `len()==47`). No OX
  table change.
- The L3 gate's **read half** was previously un-pinned at L4 (only the
  fresh-pool union and the gate's refuse/allow halves were). Closed this
  session by `import_reads_every_feature_state_on_a_toggled_c_pool`.

## 4. Close order — Phase 2 (the feature round-trip) — L4 ✅ PASS / L1–L3 ⏳ pending (live C)

### L4 — the logic bar — ✅ PASS

The O12 logic (write + read + gate + status + render) is fully L4-pinned
and green:

| surface | L4 pin | status |
|---------|--------|--------|
| write (enablement) | `upgrade.rs` × 5 | ✅ |
| read (fresh-pool union) | `create.rs::feature_stats_is_the_union_of_both_feature_zaps` | ✅ |
| read (imported, each state) | `upgrade.rs::import_reads_every_feature_state_on_a_toggled_c_pool` | ✅ (new) |
| gate (refuse + allow) | `import.rs::gate_refuses_an_unmodeled_active_feature`, `gate_allows_the_modeled_fresh_pool` | ✅ |
| status (`FEAT_DISABLED`) | `oxidefs-user/pool.rs::o2_*` × 3 | ✅ |
| render (`feature@` states) | `opool/getprops.rs::feature_rows_and_skips` | ✅ |

### L1 / L2 / L3 — the live-C bars — ⏳ pending

These are the plan's "Feature matrix" geometry row and require a live
OpenZFS kernel (the Wedge discipline in `99_PLAN` forbids running them with
reboot risk). Each is **logic-ready** (D1–D4 are ✅ parity on code), so the
live bars only verify the **bytes** against a real C pool:

- **L1** — refcount ZAP **byte-parity** on a C pool: C `zdb`/`zfs get`
  the four feature ZAPs on a golden C pool vs OX's; the earlier zdb
  `expected 0 != actual 1` line is this gate.
- **L2** — real C `zpool upgrade` (and `zpool set feature@x=enabled`) on an
  OX pool: rc=0, dmesg clean, C re-reads the refcount / description /
  `enabled_txg` ZAPs it wrote.
- **L3** — real C pool with each feature toggled → OX import: OX reads
  every `feature@` state correctly (D2) and the gate decides correctly
  (D3); C `zpool status`'s `FEAT_DISABLED` block matches (D4).

## 5. Status roll-up

- **Write (enablement)**: ✅ implemented (2026-11-15) + 5 L4 pins.
- **Read (feature_stats + `feature@` render + `FEAT_DISABLED`)**: ✅
  parity on code + L4 pins (now including the imported each-state read).
- **Gate (refuse-never-corrupt)**: ✅ parity on code + L4 pins.
- **Decision table (L0)**: ✅ this file.
- **L1 / L2 / L3 (live-C byte bars)**: ⏳ pending — logic-ready, awaiting a
  live OpenZFS kernel (Wedge discipline).

**O12 is green at L4 (logic).** The three live-C bars are the remaining
Phase 2/3 work and are deliberately deferred to a supervised C session.
