# OxideFS ↔ OpenZFS 2.4.4 — Function-level parity audit

**Purpose.** OxideFS must be a 100% drop-in replacement for the C ZFS in
`zfs-2.4.4/`. In the "replace ZFS" parity runs the pool is *destroyed* (C can
no longer import what OX wrote, or C panics). This document is the running,
ground-up, **function-by-function** comparison ledger for the pool
**create / import / operate / export** surface, tracking which functions are
verified 100% identical, which diverge (and how), and which are still to audit.

**Method.** For each operation we trace the C path (userland entry → kernel
sync/load) and the OX path (CLI → `oxidefs_server` → `oxidefs-zfs`), then
compare the *invariants each enforces or assumes*: what is read, in what order,
what is validated (and the exact error), what is assumed about the on-disk
layout, and — critically — what is **written**. A function is `✅` only when the
C and Rust invariant sets match; anything not line-checked is `❓`.

**Legend.** `✅` parity verified (invariant-set matches, both sides read).
`⚠️` divergent (concrete difference identified). `❓` not yet compared line-for-line.
`🔴` root-cause candidate for the "pool destroyed" symptom.

---

## 1. Verified divergences (this session, reproduction-confirmed)

### 🔴 V1 — `import -F` / force semantics are inverted relative to C  (VERIFIED EMPIRICALLY)

**Symptom.** A pool C exported normally refuses OX import unless `-F` is passed;
C imports the same pool with **no** `-F`.

```
# C: import a normally-EXPORTED pool, NO force  -> SUCCESS
$ zpool import -d <dir> st1          -> rc=0
# OX: import a normally-EXPORTED pool, NO force -> REFUSED
$ opool import st1 -d <dir>          -> "cannot import 'st1': pool is active, use -F"  (rc=1)
$ opool import -F st1 -d <dir>       -> rc=0
```

**C behavior (2.4.4).** `zpool import` does **not** require `-F` for a pool that
was cleanly exported. `-F`/`--force` is documented as *"Force import, even if it
appears that the pool is active"* (`cmd/zpool/zpool_main.c:4309`) and is driven
by the **O_EXCL "is the vdev held by another host"** probe
(`vdev_active()`, `cmd/zpool/zpool_main.c:1753` — *"cant open O_EXCL - disk is
active"*). So force is about a *conflicting/active* device, not an *exported*
pool.

**OX behavior.** The gate is keyed on the **on-disk `state == EXPORTED`** flag,
and the "active" message is reused for it:
- `crates/oxidefs-zfs/src/spa/mod.rs:895` — `if !force && state == POOL_STATE_EXPORTED { return Err(TemporarilyUnavailable) }`
- `commands/opool/src/import.rs:86-88` — `Error::TemporarilyUnavailable` → `"…pool is active, use -F"`.

So OX **over-requires force**: it demands `-F` for a normal exported pool (which
C accepts without force), and it mislabels that case "active". The two flags are
orthogonal in C (exported-state vs. active-device) but conflated in OX.

**Impact.** Breaks `zpool import <pool>` (no `-F`) parity for every normally
exported pool; the O2 `o2_cross_import.sh` step 2 ("non-forced import must be
refused: pool is active, use -F") asserts the *inverted* semantics — i.e. the
test and OX agree with each other but **both diverge from C** for the exported
case. Note the *ACTIVE*-state pool (the O2 control) is imported non-forced
successfully by **both** C and OX (verified `rc=0`), so the O2 refusal assertion
only "works" against the exported-state interpretation.

**Fix direction.** Separate the two gates to match C: (a) the
`state == EXPORTED` condition should **not** require force (a clean export is
importable); (b) force should map to the *active/other-host* and *destroyed*
cases (C `ZFS_IMPORT_FORCE` / `-D`), not to `EXPORTED`. Re-examine
`vdev_validate`'s `state != POOL_STATE_ACTIVE` gate
(`module/zfs/vdev.c:2648-2654`) and `zpool_main.c:1753` `vdev_active` to source
the correct C semantics before rewriting `spa/mod.rs:895` + `import.rs:86-88`.

---

## 2. Import path — function map (C ↔ OX) & verdicts

Scope = the `zpool import` / `opool import` (open-an-existing-pool) surface,
which is the operation exercised by `tests/parity/o2_cross_import.sh`.

| # | Step | C (zfs-2.4.4) | OX (oxidefs) | Verdict |
|---|------|---------------|--------------|---------|
| 1 | CLI entry | `zpool_import` `cmd/zpool/zpool_main.c` | `cmd_import` `commands/opool/src/import.rs:13` | ❓ |
| 2 | "is it active?" (O_EXCL) | `vdev_active` `cmd/zpool/zpool_main.c:1753` | — (uses on-disk `state` instead) | ⚠️ see **V1** |
| 3 | ioctl | `zc_pool_import` `module/ic/zfs_ioctl.c` | `SpaPool::import` `crates/oxidefs-server/src/spa_engine.rs:558` | ❓ |
| 4 | libzfs import | `zpool_import` `module/zfs/zpool.c` | `Spa::import_opts` `crates/oxidefs-zfs/src/spa/mod.rs:847` | ⚠️ **V1** (force gate) |
| 5 | tryimport probe | `spa_tryimport` `module/zfs/spa.c` | `Spa::tryimport` `spa/mod.rs:781` | ⚠️ (destroyed-skip ✅; see §3) |
| 6 | spa import body | `spa_import` `module/zfs/spa.c` | (in `import_opts`) | ❓ |
| 7 | vdev validate / state | `vdev_validate` `module/zfs/vdev.c:2458` (gate `:2648-2654`) | state checks `spa/mod.rs:895-907` | ⚠️ see **V1** |
| 8 | ub select (best) | `spa_ld_select_uberblock[_done]` `module/zfs/spa.c:4744` | ub loop `spa/mod.rs:1024-1069` | ❓ |
| 9 | guid-sum check | `module/zfs/spa.c:5134-5141` (`ENXIO` `BAD_GUID_SUM`) | `spa/mod.rs:1071-1090` (`Error::Corrupt`) | ✅ (see §3 G1) |
| 10 | spa load | `spa_load` `module/zfs/spa.c:3655` | `DslPool::open` / `open_from_c_root` `dsl/pool.rs:1668/1701` | ⚠️ (A→B rebuild, see §4) |
| 11 | dsl pool open | `dsl_pool_open` `module/zfs/dsl_pool.c` | `DslPool::open_from_c_root` `dsl/pool.rs:1701` | 🔴 (B→A write path) |
| 12 | space-map @ open | `metaslab_group_open` / `spa_ld_load_mos` | `restore_mos_offsets` `dsl/pool.rs:2952` | 🔴 (B→A write path) |

**Verified ✅ parity points (history ledger).**

- **G1 — guid-sum identity on import.** Both sides derive each vdev's `guid`
  from the **label config** (C reads the nvlist; OX `build_node`
  `spa/mod.rs:3053` reads `node.get_u64("guid")` / `top_guid`), then compute
  `guid_sum = own guid + Σ(children.guid_sum)` **bottom-up** (C `vdev.c:611,
  732-733`; OX `spa/mod.rs:962-969`), and reject on mismatch with the
  uberblock's `ub_guid_sum` (C `spa.c:5136` → `ENXIO`; OX `spa/mod.rs:1072` →
  `Error::Corrupt`). Invariant-set matches. *(Residual ❓: the leaf **guid
  value** algorithm when OX is the *writer* (create) — `guid_from_seed`
  `spa/mod.rs:208` — is not yet byte-pinned against C's path-derived guid.)*
- **G2 — tryimport skips destroyed pools.** OX `tryimport`
  (`spa/mod.rs:796-798`) skips `POOL_STATE_DESTROYED` candidates, matching C's
  "no pools available to import" for a `zpool destroy`ed pool (C only lists
  them under `-D`). Dedup-by-`pool_guid` present in both.

**Open ❓ on the import path** (to audit before trusting A→B import):
- #8 uberblock *selection* order and the ashift-candidate probing
  (`spa/mod.rs:1026-1055`) vs C `vdev_uberblock_probe`/`spa_ld_select_uberblock`.
- #10-12 the A→B (`open_from_c_root`) rebuild and space-map load — the
  B→A **write** path where the "pool destroyed" corruption lives (§4).

---

## 3. "Pool destroyed" — the B→A write path (import → operate → sync)

The O2 test itself (import + `status` + `get`) is **read-only** and passes on
the OX side (verified: tryimport/import/status all render correctly vs the C
control). The **destruction** happens when OX **mutates** a C-created pool and
then **syncs** (re-writes the MOS / space maps).

**Reproduced this session (simple case — PASSES post-D9 fix):**

```
C:   zpool create rb (mirror) ; zfs create rb/data ; data ; zpool export rb
OX:  opool import -F rb ; ofs destroy rb/data   (triggers spa.sync)
C:   zpool import -d <dir> rb  -> rc=0  (pool intact, rb/data gone, no errors)
```
→ OX's destroy+sync of a **non-clone** C dataset produces a pool C re-imports
cleanly. (Residual cosmetic: C `zfs list` shows `USED 16.0E` — the known O12
space-accounting class, do-not-chase; data + structure intact.)

**Still-open class (from O10 L3, `tests/parity/ops/o10_destroy.md:527-543`):**
the **clone/origin-structure** B→A case — OX destroy of a C dataset that is a
clone (`origin_snap` / `dd_clones` ZAPs) + sync → C `cannot import … insufficient
replicas` (`EZFS_CKSUM`), *genuine on-disk MOS checksum corruption* with both
labels still parsing. Root cause was the pool-origin clone bookkeeping (O10 **D9**,
`dsl/pool.rs` `create_dataset_new`/`free_dataset`; C ref `dsl_dataset.c:1256-1285`,
`dsl_destroy.c:1050-1101`). The O10 commit fixed D1 + D9 and added the regression
test `clone_destroy_updates_origin_clone_bookkeeping_c_parity`, but the **L3
re-verification is marked "optional / pending"** — i.e. **not yet re-proven green
on the current binary**. This is the highest-value next reproduction.

**Write-path functions to audit (highest suspicion for 🔴):**
- `dsl/pool.rs:3629 write_mos_block` — how OX re-assembles the C-visible MOS
  (blkptr / dnode-array packing) on sync.
- `dsl/pool.rs:2952 restore_mos_offsets` — A→B recovery of the C rootbp offsets.
- `dsl/pool.rs:6243 sync` — the commit ordering vs C `spa_sync`
  (`dsl_pool_sync` → `vdev_config_sync`, data-first/identity-last).
- `dsl/pool.rs:4511 free_dataset` + `:4762 free_dataset_new` — the destroy free
  path (clone vs non-clone branches).

---

## 4. Status & next actions

**Confirmed this session:**
- A→B **read** (import/status) of a C pool works (O2 test green on OX side).
- B→A **write** of a non-clone destroy works (C re-imports cleanly).
- **V1 force-semantics divergence** (headline; reproducible; both OX *and* the
  O2 test assert the inverted semantics).

**Ordered next (by expected value):**
1. 🔴 **Re-run the O10 L3 clone B→A repro** on the current binary to confirm
   whether D9 fully closed the "pool destroyed" corruption (clone pool →
   OX destroy of the clone + sync → C re-import + `zdb -dddd`).
2. 🔴 **Audit the MOS write path** (§3 list) line-for-line vs C
   `dsl_pool_sync`/`dmu_tx`/`metaslab_group_sync` — the prime suspect for any
   residual B→A corruption.
3. ⚠️ **Fix V1** (force semantics) after pinning the exact C gate behavior
   (`vdev.c:2648-2654`, `zpool_main.c:1753`, `zpool_main.c:4309`) and aligning
   `o2_cross_import.sh` step 2 with C (the test currently asserts the inverted
   semantics).
4. ❓ **Create** path (`zpool create`/`opool create`) — the OX *writer* guid
   algorithm (`guid_from_seed`) vs C path-derived guid, and the initial
   MOS/space-map layout.
5. ❓ **Export** path (`zpool export`) — OX `spa_export_pool`
   (`spa_engine.rs:1196`) state stamp vs C `spa_export` (`POOL_STATE_EXPORTED`),
   feeding back into V1.

**Ledger update cadence:** every time a function pair is line-compared, add a
row to §2 (or the matching operation section) with a `✅/⚠️/❓/🔴` verdict and
file:line on both sides. Keep the "Verified ✅ parity points" list append-only.
