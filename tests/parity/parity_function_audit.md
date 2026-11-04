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

**Still-open class (from O10 L3, `tests/parity/ops/o10_destroy.md:527-543`) — ROOT CAUSE CONFIRMED + FIXED (this session, see §5).**
The **clone/origin-structure** B→A case — OX destroy of a C dataset that is a
clone (`origin_snap` / `dd_clones` ZAPs) + sync → C `cannot import … insufficient
replicas` (`EZFS_CKSUM`), *genuine on-disk MOS checksum corruption* with both
labels still parsing. The O10 **D9** work fixed the `$ORIGIN`-attachment model
(`l3c`); the `l3x` failure was the *other* C model (the standard snapshot-record
model, clone → `data@o`): the D5/O13 clone-bookkeeping dispatch is keyed on
`origin_datasets`, which the import path populated with **only** the `$ORIGIN`
pair — so a clone whose origin is a regular C snapshot took the O13 count-only
path and skipped the C-mandatory `ds_num_children--` + both `zap_remove`s
(§5, full record with file:line on both sides). The fix (import-time
registration of every record carrying a live `ds_next_clones_obj` ZAP + the
create-side D5/O13 dispatch in `clone_dataset_new`) is in, the regression test
`clone_destroy_updates_origin_clone_bookkeeping_c_parity` covers **both** models,
and the full `oxidefs-zfs` suite (1281 tests) is green. The **L3 acceptance
re-run (`l3x_clone_destroy.sh`) is pending a VM reboot** (C module dead).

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
- **✅ W1 fixed (2026-10-31)** — the per-top `metaslab_array`/`shift`/
  `nonallocating` surface is now carried in **per-vdev state** (`Vdev.noalloc` /
  `ms_array` / `ms_shift`), populated from the label on import and emitted
  state-driven (not by `top_index`); `vdev_add` marks the added top config-only.
  Rust-side green (lib 1291, incl. the new regression). W2/W3/W4 intentionally
  unchanged (oracle-matches). See **§7** + `parity_writes_findings.md`.

**Ordered next (by expected value):**
1. ✅ **L3x acceptance — PASS (2026-10-28, 22 ok / 0 fail)** — both waves
   of the D5/O13 fix (§5) live-verified: OX clone destroy accepted by the
   C re-import, origin data md5 clean, C destroys the origin, `zpool
   destroy`, dmesg clean. (The last block was the script's own
   `zfs list -Hno` — this fork's `zfs list` has no `-n`; see §5 harness
   findings.)
2. 🔴 **Audit the MOS write path** (§3 list) line-for-line vs C
   `dsl_pool_sync`/`dmu_tx`/`metaslab_group_sync` — the prime suspect for any
   residual B→A corruption (incl. the open l3x 515/dir-512
   golden-vs-post-OX decode discrepancy, §5 "Remaining").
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

---

## 5. L3x clone-destroy — root cause confirmed, fixed, **live-PASS**

**Acceptance.** `tests/parity/l3x_clone_destroy.sh`: C creates the pool `l3x`
with `data` + `data@o` snapshot + `data/c` clone (the C golden), exports; OX
imports, **destroys the clone** (the L3 op), exports; C re-imports, lists
(origin head + snap present, clone gone), reads the origin data (md5), destroys
`data@o` + `data`, `zpool destroy`; dmesg clean.

**Failure signature (pre-fix, golden decode `scratch/parity/golden/l3x_txg{21,53}_*`).**
The OX clone destroy freed the clone + its dir correctly, but left on the
origin record: `ds_num_children` still 2 (should be 1), the `ds_next_clones_obj`
ZAP (obj 395) still holding the clone entry, and the origin dir's `dd_clones`
ZAP (same obj 395) still holding it. C re-import then trips
`dsl_dataset_remove_from_next_clones`'s `ASSERT(ds_num_children >= 2)` /
zap-count invariants and the kernel panics.

**Corrected l3x dataset map** (the pre-fix handoff had 45/48 as `data`
head/snap — wrong; 45/48 are `$ORIGIN`):

| dsobj | dir | dataset | role |
|-------|-----|---------|------|
| 45 / 48 | 42 | `$ORIGIN` snap / head | pool origin (both `ds_bp` HOLE) |
| 54 | 32 | pool root | `prev_snap = 48` |
| 386 | 512 | `data@o` | **clone origin**; `num_children = 2` (1 head + 1 clone), `next_clones = 395`, `prev_snap = 48` |
| 392 | 389 | `data/c` | **the clone**; `prev_snap = 386`, same `ds_bp` as 386 |
| 515 | 512 | `data` head | dir 512's head (post-OX decode shape) |

Note l3x uses the **standard snapshot-record model** (clone → a regular C
snapshot); the `l3c` control pool uses the **`$ORIGIN`-attachment model**
(clone → `$ORIGIN` snap, `prev_snap = 48`). Both are valid C shapes and OX
must preserve whichever the imported pool uses — do **not** normalize l3x into
l3c's shape.

**Root cause.** OX runs two clone-bookkeeping protocols behind one dispatch on
`DslPool::origin_datasets`:
- **D5** (C parity): `ds_num_children--` + `zap_remove` the clone from BOTH
  the origin snap's `ds_next_clones_obj` ZAP **and** the origin dir's
  `dd_clones` ZAP — C's unconditional clone-destroy bookkeeping
  (`dsl_destroy_head_sync_impl`, `dsl_destroy.c:1049-1099`; the dir removal is
  `VERIFY0`'d — a missing entry is a kernel PANIC).
- **O13** (OX-native): the `dd_clones` **count** only (OX snapshot records
  carry `ds_num_children == 0`, no clones ZAPs).

The dispatch (`destroy_clone_bookkeeping` `dsl/pool.rs:4652`,
`snap_clone_count` `dsl/pool.rs:4615`, the G6 `dd_clones` free in
`free_dataset_new` `dsl/pool.rs:5201`) is keyed on
`origin_datasets.contains(&origin)`. At import, `open_impl`
(`dsl/pool.rs:1778`) registered **only** the `$ORIGIN` pair {45, 48} — so
`data@o` (386) was unregistered, the L3 op took the O13 branch, and all three
C bookkeeping fields were left dangling. There is **no** count-only path in C
for a snapshot that carries a `ds_next_clones_obj` ZAP.

**Fix (applied, `crates/oxidefs-zfs/src/dsl/pool.rs`):**
1. `open_impl` (~L1902): after the `$ORIGIN` pair, register **every record
   carrying a live `ds_next_clones_obj`** as a D5 origin. The predicate is the
   ZAP id, not `ds_num_children > 1`: an OX *head* counts its snapshots in
   `ds_num_children` (`snapshot`, L5422), which a count-based filter would
   mis-register as a D5 origin (breaking `wire_dataset_data_root`, which
   errors on registered dsobjs); OX *snapshot* records do keep
   `ds_num_children == 0`. C allocates the `ds_next_clones_obj` ZAP on the
   first clone (`dsl_dataset_create_sync_dd`, `dsl_dataset.c:1257-1264`) and
   never frees it while the snapshot lives, so `!= 0` picks exactly the D5
   records.
2. `clone_dataset_new` (L6100, dispatch at L6288): the O13-only tail
   (`dd_clones += 1`) replaced with the same D5/O13 dispatch — D5 =
   `ds_num_children++` + the clone's dsobj into **both** clones ZAPs
   (mirrors `create_dataset_new` L4127's D5 half, which was already
   unconditional-D5). This closes a live corruption: the O13 branch on a C
   origin would increment the `dd_clones` **ZAP id** (395 → 396), and a C
   `zfs destroy` of that clone would trip the C `ASSERT(ds_num_children >= 2)`
   / `zap_count` invariants in
   `dsl_dataset_remove_from_next_clones` (`dsl_dataset.c:1421-1449`). C
   clone-create reference: `dsl_dataset.c:1244-1285`; snapshot-create
   reference: `dsl_dataset.c:1760-1815` (`ds_num_children = 1 + clones`,
   snapshot detection is `ds_num_children != 0`, `dsl_dataset.c:628`).
3. Regression test `clone_destroy_updates_origin_clone_bookkeeping_c_parity`
   extended with the l3x half (standard snapshot-record model: `data`/
   `data@o`/`data/c`, the origin record reshaped into C shape — D5 fields +
   two seeded clones ZAPs — then the **import/reopen** must register it as a
   D5 origin): pre-destroy `EBUSY` via the D5 ZAP count, post-destroy
   `num_children == 1` with both ZAP ids untouched and the clone entry gone,
   then a clone **create** from the registered origin takes the D5 path
   (`num_children == 2`, ZAP ids intact, entries seeded) and its destroy
   restores the state.
4. **Second wave — the never-cloned C snapshot (the lazy-ZAP gap).**
   Wave 1's dispatch registered only snapshots that *already carried a
   `ds_next_clones_obj` ZAP*. A C snapshot that has **never** been cloned
   (both bookkeeping ZAP ids still 0, `ds_num_children = 1`) was invisible
   to it: OX's clone **create** on it took the O13 branch and wrote the
   clone *count* into `dd_clones` — a **ZAP-id field** in C — leaving the
   two PANICs below one C call away. C's own create is lazy —
   `dsl_dataset_create_sync_dd` (`dsl_dataset.c:1250-1281`) `zap_create`s
   each absent ZAP on the first clone — so OX now is too:
   - **`clone_bookkeeping_is_d5`** (`dsl/pool.rs:4634`) —
     `origin_datasets.contains(x) || datasets[x].ds_num_children != 0`.
     Safe because at the three dispatch sites the candidate is **always a
     snapshot** (a clone origin): the fork stamps `ds_num_children = 1` on
     every snapshot at creation (`dsl_dataset.c:1773`) and OX-native O13
     snapshots keep `ds_num_children == 0`, so a non-zero value
     unambiguously marks the C protocol — including a never-cloned C
     snapshot. (An OX *head* also counts its snapshots in
     `ds_num_children`, but a head is never a clone origin, so it never
     reaches the predicate — the constraint is doc'd on the fn.)
   - **`ensure_clone_bookkeeping_zaps`** (`dsl/pool.rs:4656`) — lazily
     `create_object` + `zap_block0` any absent ZAP (type 37 /
     `DMU_OT_NEXT_CLONES` and type 52 / `DMU_OT_DSL_CLONES`), returns the
     two ids; the record's updated ids are persisted by the caller's
     `write_dataset` **after** seeding the clone entries (final write:
     a crash before it leaves C's pre-state + at most leaked ZAPs, never
     a record pointing at a ZAP C cannot find).
   - Wired into all four dispatch sites: `snap_clone_count`
     (`dsl/pool.rs:4739`), `destroy_clone_bookkeeping`
     (`dsl/pool.rs:4779`), and the create-side D5 blocks of
     `create_dataset_new` (`dsl/pool.rs:4323-4341`) and
     `clone_dataset_new` (`dsl/pool.rs:6407-6417`).
   - **The G6 `dd_clones` free stays set-gated** (`free_dataset_new`,
     `dsl/pool.rs:5423`): its candidate is the destroyed dataset's **own
     dir**, whose `dd_clones` is a ZAP id only for a D5 origin — an OX
     *head*'s `dd_clones` is the O13 *count* and its `ds_num_children` is
     the snapshot count, so the record-based half of the predicate must
     not reach it (freeing a count as an object id is a corruption). The
     `origin_datasets` field doc carries this rationale.
   - New test `clone_bookkeeping_lazily_creates_the_origin_zaps_c_parity`
     (`dsl/pool.rs:11309`): head + fresh never-cloned C snap (nch=1, both
     ZAP ids 0) → OX clone create lazily creates **both** ZAPs (non-zero,
     distinct), seeds the clone in each, `nch==2`, `snap_clone_count==1`;
     OX clone destroy → `nch==1`, both ZAP ids intact, both ZAPs empty,
     `snap_clone_count==0`.

**The two unguarded C panics the bookkeeping must keep out of reach**
(both wedge the C module D-state until a reboot — do **not** loop C calls
after one):
- **PANIC-A (read path)**: `get_clones_stat_impl`'s
  `VERIFY0(zap_count(...))` (`dsl_dataset.c:2341`) — a non-zero
  `ds_next_clones_obj` pointing at a missing/corrupt ZAP (hit by
  `zfs list` / `zfs get clones`).
- **PANIC-B (destroy path)**: the unguarded
  `VERIFY0(zap_remove_int(mos, dd_clones, ds_object))` in
  `dsl_destroy_head_sync_impl` (`dsl_destroy.c:1096-1098`, gated on
  `SPA_VERSION_DIR_CLONES`) — `dd_clones == 0` (e.g. an O13 count written
  into the ZAP-id field) or the clone entry missing → kernel PANIC
  (contrast: `dsl_dataset_remove_from_next_clones`, `dsl_dataset.c:1421-
  1450`, *tolerates* `ENOENT` — the upgrade path).
- The ZAPs themselves are freed only at the origin's own destroy:
  `dsl_destroy.c:555-560` (snap destroy: `ASSERT0(count == 0)` + free
  `ds_next_clones_obj`) and `dsl_destroy.c:870-871` (dir destroy:
  `zap_destroy(dd_clones)`) — so OX must leave the (now empty) ZAP ids
  intact after a clone destroy.

**Fork ABI facts** (verified against `include/sys/dsl_dataset.h` /
`include/sys/dsl_dir.h`; OX mirrors them in
`crates/oxidefs-zfs/src/dsl/abi.rs`):
- `blkptr_t` = **128 bytes** (upstream: 24) — the single biggest
  record-layout trap.
- `dsl_dataset_phys` = 320 B: 16 u64, then `ds_bp` @128 (128 B), then
  **`ds_next_clones_obj` @256** (a `DMU_OT_NEXT_CLONES` ZAP, type 37 —
  the C header's `DMU_OT_DSL_CLONES` annotation on this field is wrong;
  C's code creates it with `DMU_OT_NEXT_CLONES`, `dsl_dataset.c:1257-
  1259` — the same sloppy annotation had crept into OX's `abi.rs` doc
  comment, now corrected), `ds_props_obj` @264, `ds_userrefs_obj` @272,
  `ds_pad[5]` → 320.
- `dsl_dir_phys` = 256 B: 13 u64, `dd_used_breakdown[5]` @104,
  **`dd_clones` @144** (a `DMU_OT_DSL_CLONES` **ZAP object id**, type 52
  — **not a clone count**), `dd_pad[13]` → 256.

**Verification.**
- Unit: `cargo test -p oxidefs-zfs`: **1282 passed, 0 failed** (was 1281
  — the new lazy-ZAP test above; incl.
  `clone_destroy_updates_origin_clone_bookkeeping_c_parity`,
  `reopen_then_sync_still_exempts_origin_datasets`,
  `sync_sweep_exempts_origin_datasets`, `new_layout_clone_and_promote_roundtrip`,
  `ox_shape_*` clone-destroy tests, `snapshot_destroy_is_busy_for_holds_and_clones`).
- **Live acceptance: PASS** — `bash tests/parity/l3x_clone_destroy.sh`
  (2026-10-28, ZFS alive): **22 ok, 0 failed**. C creates the golden
  (pool + `data` + `data@o` + `data/c`) → OX import / list / **clone
  destroy** (the L3 op) / export → C re-import (**the bar** — pre-fix
  "insufficient replicas") → `zfs list -t all` (origin head + snap
  present, clone gone) → **origin data md5 clean** (the shared blocks
  survived the OX clone destroy) → C destroys `data@o` + `data` →
  `zpool destroy` → dmesg clean in both phases.

**Harness / script-side findings (this acceptance's traps, all fixed in
the script):**
- **The fork's `zfs list` has NO `-n` flag** (`cmd/zfs/zfs_main.c:322`
  usage `list [-Hp] [-j] [-r|-d max] [-o ...]`, getopt `"jHS:d:o:prs:t:"`)
  — `zfs list -Hno mountpoint` → `invalid option 'n'` → empty `MP` → the
  spurious empty-md5 signature. Use `zfs list -H -o <prop>` (`-H`
  suppresses the header and prints fields raw; string props like
  `mountpoint` / `mounted` are unaffected by the non-literal humanization
  that `-p` would control).
- **`altroot` is non-persistent in the fork** (`module/zfs/spa.c:10370-
  10375`, "set temporarily at creation or import time"): after a
  re-import *without* altroot the `$ALTROOT` tree does not exist — the
  original "altroot md5" failure was a **test bug**, not an OX bug (a C→C
  control pool reproduced it, exonerating OX). The script now reads the
  dataset's actual mountpoint (`zfs list -H -o mountpoint`) with a
  `mounted` check + `zfs mount` fallback. Do **not** make OX persist
  altroot.
- **Stale-release-binary trap**: the script runs
  `target/release/{opool,ofs}` — after ANY `pool.rs` change, run
  `cargo build --release -p opool -p ofs` before re-running (a green
  debug `cargo test` does not cover it).
- **C module wedges permanently** after a PANIC-A/B (see above) —
  D-state, unkillable until reboot; after a panic, no further C calls
  (the L3x pre-fix runs needed a VM reboot between attempts).

**Remaining.**
- ✅ L3x acceptance — **PASS 2026-10-28** (see Verification). (The
  script's dmesg guard also matches the fork's `PANIC at …` banner — the
  plain `kernel panic` pattern missed it.)
- Open (deferred): the 515/dir-512 golden-vs-post-OX decode discrepancy
  (bare ZAP at txg=21 vs proper dataset/dir records at txg=53 — decode
  artifact vs OX repack rewrite, "phantom dnodes" hypothesis) and the l3c
  anomaly (clone 259 destroy apparently didn't take the D5 path despite 48
  being registered — old-layout pool or `dd_origin` mismatch; investigate if
  time permits).
- Forensic evidence kept for post-fix regression comparison:
  `scratch/parity/golden/l3x_txg{21,53}_*.txt`, `l3c_txg{40,56}_*.txt`,
  `tests/parity/forensics/oneoff_golden_probe.py` outputs. (Forensics
  limitation: ZAP *data-block* decodes systematically fail on these images —
  "no readable data block"; the raw dnode **bonus** dumps are the reliable
  ground truth.)

---

## 6. O11 P3.1 refuse-never-corrupt gate + P3.2 space-map invariant — **verified (2026-10-29)**

**Context (99.08 §2).** On an A→B-imported pool (C created it, OX operates on
it), OX's free path may not be able to model state C carries (an unmodeled
active feature, dedup/encryption, another compression). Meta-rule 3: **refuse,
never corrupt** — refuse the mutating verbs with C's "not supported" class and
keep the read-only surface open (C imports and lists such a pool fine).

### 6.1 P3.1 — the gate (✅ implemented, tests green)

**OX.** `MutateGate { Modeled, Refused(reason) }` on `DslPool`
(`dsl/pool.rs`), evaluated once at `open_from_c_root`
(`dsl/pool/open.rs` `evaluate_mutate_gate` over the durable feature ZAPs +
every dataset's dedup/encryption/compression props); `check_mutate_gate()` is
the first statement of every mutating verb (create/destroy/snapshot/
clone/promote, volume + dataset, `dsl/pool/access.rs`); constructors
initialize `MutateGate::default()` (Modeled). Read-only surface
(`feature_stats`, zfs list) stays open.

**C parity.** C refuses unmodeled state with the "not supported" class
(`zpool_main.c` message set, `zfs_main.c` likewise) — OX maps the refusal to
`Error::NotSupported`, the same class C users see.

**Tests** (`dsl/pool/tests/import.rs`): `gate_refuses_an_unmodeled_active_
feature` (an active `com.delphix:bookmarks` — modeled GUID, refcount 1,
outside the modeled *active* set — refuses create/destroy/snapshot, while
`feature_stats` still reports it), `gate_refuses_a_deduped_dataset` (a
`dedup=on` props-ZAP record), `gate_allows_the_modeled_fresh_pool` (the gate
stays open on a clean pool and the A→B write path works).

### 6.2 P3.1 root cause — the durable root went stale after the in-place C-view splice (✅ fixed, audited)

**Symptom.** The gate's feature-half read (the feature ZAPs, MOS objs 24/25)
on the imported pool returned `Err(Corrupt)` (checksum mismatch); the
`None`-on-error fallback silently degraded the gate to `Modeled` and the gate
failed to refuse.

**Root cause (definitive).** The MOS dnode-array block is **triplicated
(3 DVAs)**. `sync_c_view_in_place` (`dmu/objset.rs`) rewrites **only the
primary replica** in place with a fresh checksum, but the durable root's
meta-dnode level-0 blkptr kept the **stale** checksum. On import,
`ArcCache::read`'s mirror-failover loop (`arc/mod.rs:768`) verifies against
the *stale* checksum: primary (fresh) fails, secondary (untouched, still
matching the stale checksum) succeeds → **stale bytes served** (the feature
record showed refcount 0). The device block itself held the correct fresh
record (probe-confirmed) — the desync was purely the durable-root checksum
pointing at the stale mirror replicas.

**Fix.** Mark the MOS dirty on a ZAP/MOS dnode-record change so `sync`
re-runs `assemble_mos_root` (`dsl/pool/create.rs:1076`) and repoints the
durable root's meta-dnode blkptr at the fresh checksum — exactly what C does
(C re-packs the MOS at every sync). **Audit: every production `DslPool`
ZAP-update site already sets `mos_dirty = true`** — `write_prop_zap`
(`records.rs:289`), `write_dataset` (`records.rs:345`), `free_dataset_new`
(`destroy.rs:735`), `create_dataset_new` (`create_ds.rs:316`),
snapshot/clone/promote (`snaps.rs:344/606`, `clones.rs:601/810`). The failing
test was the only raw-ZAP-update site missing it; it now sets
`pool.mos_dirty = true` (faithfully simulating C). `sync_c_view_in_place`
carries a "Durable-root contract" doc note so a future caller cannot
silently regress the invariant. No production behavior change.

**What is NOT the issue** (audit-verified): the splice stride
(`DNODE_MIN_SIZE = 512`, 32 dnodes/array block), the ARC write path, the ZIO
verify logic, `MockExecutor`, and the on-disk array block (it held the fresh
record) are all correct as written.

### 6.3 P3.2 — space-map invariant after OX free+sync (✅ test green)

**C on-disk form (forensics, confirmed by the OX codec
`dmu/spacemap.rs` `encode` and live C-pool decodes).** The space-map body is
a **delta log over an all-FREE base**: only **ALLOC** runs are written; free
space is implicit (the complement of the ALLOC runs). A fully-free map
encodes to an empty body (`smp_length == 0`, C's lazy contract). A **FREE
entry in the body would overflow `sm_size` and trip the `VERIFY` in C's
`space_map_load_callback`** — the kernel-wedge class 99.08 hunts.
(`space_map_load_length(SM_FREE)` pre-adds the whole `[sm_start,
sm_start+sm_size)` as free and then, per entry, **removes** ALLOC runs — so
explicit FREE entries are the corrupt state, not the valid one.)

**Invariants** (verified by `destroy_free_sync_keeps_space_maps_c_replayable`,
`dsl/pool/tests/space.rs`, on the A→B pool **before and after** the OX
free+sync, re-read through a fresh ARC — what a `zpool import` would replay):

| invariant | C basis | OX seam |
|-----------|---------|---------|
| `replay_ok` — every ALLOC run fully inside the free base | `space_map_load_length(SM_FREE)` replay (`spa.c`) | `verify_c_replay_map` (`dsl/pool/croot.rs`) |
| `smp_alloc_consistent` — `smp_alloc == sum(ALLOC runs) << ashift` | the `SM_ALLOC` length counter | same |
| `alloc_sorted_disjoint` — ALLOC runs sorted + non-overlapping (no double-charge) | `smp_nalloc` vs the range tree on load | same |
| no FREE entries in the body | the `space_map_load_callback` `VERIFY` (kernel wedge) | `free_runs` empty |

**Decode seam.** `fetch_space_maps` + `verify_c_replay_map`
(`dsl/pool/croot.rs`) — the same loads C's `space_map_open` performs, so the
test verifies exactly what a `zpool import` would replay.

**Correction to the P3.1 handoff.** The handoff's `full_coverage` invariant
(ALLOC ∪ explicit-FREE tiles `[0, map_units)`) is **wrong against C
semantics** — a valid C map (ALLOC-only delta log) fails it by construction,
as did both the pre- and post-destroy states of the live test pool (the pre
state is the very state C accepts). It was replaced in the infra with
`alloc_sorted_disjoint` + the FREE-entries-absent check (§6.3 table).

### 6.4 Verification (2026-10-29)

- `cargo test -p oxidefs-zfs --lib`: **1286/1286** (1285 baseline + the P3.2
  test).
- All three P3.1 gate tests green; `gate_probe_feature_scan` probe test and
  all WDBG/ARCDBG/CKSUMDBG instrumentation removed.
- `cargo check -p oxidefs-zfs`: clean, no warnings.

---

## 7. Writer surface (label-config / metaslab / feature emission) — audit 2026-10-31

The "C panics on import / pool destroyed" wedge is a **writer-surface** bug:
what OX writes to the label / MOS config on re-emission vs what C assumes it
will find on import. **Root cause is confirmed this session — full findings
(the code on both sides, the why-it-breaks, and the fix direction) are in
[`parity_writes_findings.md`](parity_writes_findings.md), W1–W4.** The box was
wedged during the audit; **every verdict below is source-derived (read-only)**,
no ZFS command was run.

| Step (what hits disk) | OX (oxidefs-zfs) | C (zfs-2.4.4) | Verdict |
|---|---|---|---|
| per-top `metaslab_array`/`shift`/`nonallocating` | NOW state-driven: `Vdev.noalloc/ms_array/ms_shift` + `node_config` + `build_node` populate + `vdev_add` set | read per-top state `vdev.c:1015-1022`; emit own state `vdev_label.c:504-522`; `ms_shift==0`⇒no metaslabs `vdev.c:1632`; add stamps real values + own ZAPs `spa.c:9190-9212` | ✅ **W1 FIXED** (state-driven, both directions) |
| per-vdev ZAP stamp (`vdev_zap_top`/`_leaf`) | `node_config` `label.rs:1050-1062`; `VdevZapLayout` `label.rs:852-862` | added top MUST own its ZAPs (`ASSERT leaf_zap!=0`) `spa.c:9190-9212`; `vdev_label.c:581-606` | 🔴 **W1b** (couples W1) |
| metaslab geometry (shift floor) | `metaslab_shift_for` `vdev/mod.rs:858-886` (`KLARAS_MIN_SHIFT=24`) | `vdev_metaslab_set_size` `vdev.c:2996-3038` (floor 16, **no** 24-floor); tunables `vdev.c:90-99` | ⚠️ **W2** — matches deployed oracle, not stock C |
| `features_for_read` enabled set | `label_features` `label.rs:1282-1288` (emitted `label.rs:1206,1255`) | default-enabled `zfeature` superset `module/zfs/zfeature.c` | ⚠️ **W3** — reduced Klaras set; self-consistent for import |
| create-time vdev/pool guid value | `guid_from_seed` `spa/mod.rs:211-225` | random `spa_generate_guid` when config guid==0 `vdev.c:700-735`; label's guid verbatim on import `vdev.c:2463` | ⚠️ **W4** — oracle masks guid; non-wedge |
| config head (`version/name/state/txg/pool_guid/errata/min_alloc/max_alloc/hostname`) | `config_head` `label.rs:1114-1127` | `spa_config_generate` head `spa_config.c` | ❓ |
| `hostname` value | `system_hostname` `label.rs:1267-1276` | `utsname()->nodename` | ❓ |
| vdev-label vs MOS config split (`top_guid`/`guid`/`vdev_children` placement) | `vdev_config_generate` `label.rs:1162-1209`; `vdev_mos_config_generate` `label.rs:1233-1258` | `spa_config_generate` `vd!=rvd` / `vd==rvd` `spa_config.c:409-413` | ❓ (import contract in `label.rs:1129-1157`) |
| `min_alloc` leaf-derivation | `min_alloc`/`pool_alloc` `label.rs:1086-1107` | `vdev_get_min_alloc` `vdev_label.c:513` | ❓ |
| export re-emission of full config | `spa/export.rs:70-94` | `spa_export` state stamp `spa.c` | ⚠️ (feeds **W1** + **V1**) |
| **z2ox multi-top EXPORT** (`dsl.sync` `Metaslab::free` of an unallocated region) | `spa/export.rs:44-47` (step 1 `dsl.sync`); `Metaslab::free` now fallible, propagates `NoSpaceLeft` to `Spa::export` | per-top `metaslab_free` over each top's own space map `metaslab.c` | 🔴 **E1** (multi-top `opool export` fails cleanly `no space left`, `rc=1` — **panic guarded**, was `rc=101` panic; single-top `rc=0`; **K7-4 single-address-space**, same root as **R1**; **NOT a W1 regression**; still blocks z2ox export→C re-import) |
| space-map bonus V1 (committed length 320 vs V0 24) | `dsl/pool/sync.rs` | `metaslab.c` / `spacemap.c` | ✅ (V1 fixed, prior session) |

**Model gap (the W1 root) — RESOLVED.** OX `Vdev` (`vdev/mod.rs`) now carries
`noalloc` / `ms_array` / `ms_shift` (the C `vdev_noalloc` / `vdev_ms_array` /
`vdev_ms_shift` fields), populated from the label on import (`build_node`) and
emitted state-driven (`node_config` branches on `vd.noalloc`, not
`top_index`); `vdev_add` marks an added top `noalloc`. So imported per-top real
state is preserved and re-emitted faithfully.

**Repro class (live re-run 2026-10-31).** ox2z **PASSES** (OX is the writer; the
added top is state-marked `noalloc` and re-emitted as C's non-allocating shape).
**z2ox W1 writer: PROVEN** — the OX import preserved each top's real state
(top A `ms_array=256`, top B `ms_array=65`, both `ms_shift=24`/`noalloc=false`),
so `node_config` (branches on `vd.noalloc`) would re-emit **both** tops as real
(the W1 wedge — a real top flattened to config-only — is gone). **BUT the z2ox
multi-top live proof is BLOCKED by E1** (see §9): `opool export` now **fails
cleanly** in `dsl.sync` (`no space left on device`, `rc=1` — the former
`metaslab free: NoSpaceLeft` panic is guarded by a fallible free path;
multi-top specific, **K7-4 single-address-space**, same root as **R1**) *before*
the label re-emit, so the "OX re-emits → C re-imports" step cannot be exercised
until K7-4 (per-vdev DVA routing + per-top metaslabs) lands. Residual W1b
(per-vdev ZAP stamp) remains a separate ZAP path.

**Not yet line-checked (next).** `guid_from_seed` (`spa/mod.rs:211`) vs C
path-derived guid (§2 G1 residual); `assemble_mos_root` dnode-array packing
(`dsl/pool/create.rs:1074`) vs `dsl_pool_sync`; the export state stamp + force
gate (**V1**); the per-vdev-ZAP *import* gate coupling (sentinel +
`vdev_zap_map`, D2). A **fix plan follows later (user-driven)**.

---

## 8. R1 — z2ox multi-top READ-BACK = `Error::Corrupt` (read-path, 2026-10-31)

**🔴 Root cause confirmed (source-derived) + EMPIRICALLY VERIFIED (A/B live run, 2026-10-31).** Full findings in
[`parity_writes_findings.md`](parity_writes_findings.md), §R1.

**Symptom (live).** C builds a 2-top pool (two 2-leg mirrors), writes 8 MiB,
`zpool sync`, `zpool export`. OX `opool import` succeeds (both tops `ONLINE`);
`ofs fs read <ds> payload.bin` → `rc=1`, empty file, `cannot read 'payload.bin':
data corrupt or checksum mismatch` (`oxidefs_core::Error::Corrupt`, EIO).

**Isolation experiment (RUN + CONFIRMED).** Single-top control `w1s1` (mirror,
8 MiB): C write md5 `8c54362b58807cc13d75182952a35c85` → OX import → `ofs fs
read` → read-back md5 **identical** (`✅`). Multi-top `w1proof` (2×2-leg): OX
import OK, read-back **`Error::Corrupt` / empty**. The single-top-clean /
multi-top-fail split is exactly R1's prediction — root cause confirmed by
experiment, not just source.

**Root cause.** OX's read path turns a DVA into a device I/O with **only
`dva.offset` and never `dva.vdev`** — there is no `vdev_lookup(spa, dva_vdev)`
equivalent anywhere in the OX read path:

| Step | OX (oxidefs-zfs) | C (zfs-2.4.4) | Verdict |
|---|---|---|---|
| DVA→device I/O | `arc/mod.rs:768-772` `ArcCache::read` uses `dva.offset` only; `io/api.rs:44-49` `zio_read` + one fixed `BlockIo` backend | `module/zfs/spa.c` `spa_read` → `vdev_lookup(spa, dva_vdev)` picks the leg | ⚠️ **R1** (OX has no per-vdev routing) |
| vdev id decode | `io/blkptr.rs:79-81` `DvaRaw::vdev()` (word0 bits 32-55) exists but is **never called** on read | read via `dva_vdev` | ⚠️ **R1** |
| address space | one contiguous `[0, data_region_size)`; DVA `vdev` always 0 (`spa/vdev.rs:15-27`) | per-top metaslabs; DVA `vdev` = global pre-order id | ⚠️ **R1** (K7-4 scope) |

**Why it fails on a C multi-top pool.** C stores blocks on specific legs, each
DVA carrying a global pre-order vdev id + an offset relative to that leg. OX
rebuilds the vdev table on import but reads **every** DVA from the **first top**
at the DVA's offset. Top A blocks read back clean; **top B blocks read from top A
at top-B-relative offsets → wrong bytes → checksum fail.**

**Classification.** 🔴 root cause of the z2ox multi-top read-back failure.
**Distinct from W1**: W1 is a *writer*-surface / label-re-emission concern
(per-top `metaslab_array`/`shift`/`nonallocating`); R1 is a *reader*/
address-space concern (DVA → leg). Fixing W1 cannot make OX read blocks on top B,
because OX has no concept of "which leg this DVA points at."

**Impact / scope.**
- Multi-top z2ox read-back is **architecturally impossible** until OX implements
  per-vdev DVA routing (K7-4: `vdev_lookup` + per-top metaslabs + a
  multi-address-space write path). Not fixable by any writer-surface change.
- **Single-top z2ox read-back should still work** (all blocks address the one
  top) — the W1/data bar should be proven there; the multi-top cell is gated on
  K7-4.
- The always-on bidirectional harness must (a) use a **single-top** pool for the
  z2ox read-back cell, or (b) mark the multi-top read-back cell **KNOWN-UNMET
  (K7-4)** — not a regression.

**Isolation experiment (C-side safe, no C re-import).** 1-top pool, write `A`;
`zpool add` a 2nd top, write `B`; sync+export; OX import; read `A` and `B`.
Under R1: `A` (top 1) clean, `B` (top 2) `Error::Corrupt`. If both behave the
same, R1 is wrong and the cause is elsewhere.

---

## 9. E1 — z2ox multi-top **EXPORT** fails (`metaslab free: NoSpaceLeft`; sync-path, 2026-10-31) — **panic now guarded**

**🔴 Live repro (2026-10-31), multi-top specific (A/B confirmed), same K7-4 root as R1 — NOT a W1 regression. Fixed this session: the `.expect` panic is replaced by fallible-free error propagation — the export now fails with a clean `NoSpaceLeft` error (`rc=1`) instead of a panic (`rc=101`); the multi-top export remains blocked on K7-4.**
Full findings in [`parity_writes_findings.md`](parity_writes_findings.md), §E1.

**Symptom (live, original).** OX `opool export w1proof` on the C-built 2-top pool panicked
(**userland** — the box stays clean: D-state 0, zfs refcount 0, no kernel panic):
```
thread 'main' panicked at crates/oxidefs-zfs/src/metaslab/mod.rs:300:14:
metaslab free: region must be allocated: NoSpaceLeft
export rc=101
```

**Fixed (2026-10-31, live re-run).** The free path is now fallible end-to-end
(`Metaslab::free`/`MetaslabGroup::free`/`DmuSuperblock::free_block`/
`free_block_replicas` + callers across `dmu`/`dsl`/`zil`/`zfsfs`), so the
`NoSpaceLeft`/`Corrupt` from a `SpaceMap::free` of an unallocated run propagates
to `Spa::export` as a clean error:
```
OFS_ROOT=/tmp/w1proof/oxroot ./target/debug/opool export w1proof
→ cannot export 'w1proof': no space left on device   (rc=1, no backtrace)
```
Single-top control `w1s1` still exports green (`rc=0`). Error-
propagation was chosen over a silent no-op: a no-op free would hide double-frees
and corrupt accounting (C detects double-frees under `ZFS_DEBUG_ZIO_FREE`);
OX is now stricter than C's infallible `zfs_range_tree_subtract`. The
`OFS_DEBUG_P07AB` free instrumentation was removed; C's own `w1proof` import was
exported (box clean). **The multi-top export still fails**: the failing free is a
top-B block (e.g. `0x2009000`, unallocated in OX's top-A map; `zdb`: C used
top A 5.47M / top B 2.70M) that OX's one group cannot see — K7-4.

**Isolation (live A/B).** Same command on the single-top `w1s1` control:
**`rc=0` (success)**, D-state 0 → the failure is **multi-top specific**
(single-top export unaffected by the guard).

**Root cause (K7-4 single-address-space; same root as R1).** OX models a pool as
**one global `MetaslabGroup`** (DVA `vdev` always 0, `spa/vdev.rs:15-27`). C's
multi-top pool has **two distinct space maps** (`metaslab_array` object **256**
on top A, object **65** on top B — confirmed on the C-orig labels and the
OX-imported `Vdev` table). OX's one global metaslab group cannot represent both;
during `dsl.sync` it `Metaslab::free`s a region (`metaslab/mod.rs:288-300`) its
own space map reports as **not allocated** → `.expect("metaslab free: region must
be allocated")` panics. This is the **sync/free** face of the same K7-4
limitation that makes multi-top **read-back** fail (R1) — a **different code
path**.

**Relationship to W1 (proven independently).** The W1 label-config writer is
**correct and proven for this pool**: the OX import preserved each top's real
state (`Vdev` table: top A `noalloc=false, ms_array=256, ms_shift=24`; top B
`noalloc=false, ms_array=65, ms_shift=24`), so `node_config` (branches on
`vd.noalloc`, `label.rs:1004-1018`) would re-emit **both** tops as real.
`mos_config_emits_each_top_s_own_metaslab_surface` pins this. E1 blocks the
**full** export at the *sync* layer, but the W1 writer surface itself is
faithful.

| Step | OX (oxidefs-zfs) | C (zfs-2.4.4) | Verdict |
|---|---|---|---|
| export step 1 (`dsl.sync` → `Metaslab::free`) | `spa/export.rs:44-47`; `Metaslab::free` now fallible, propagates `NoSpaceLeft` to `Spa::export` | per-top `metaslab_free` over each top's own space map `metaslab.c` | 🔴 **E1** (multi-top export fails cleanly `NoSpaceLeft`, `rc=1`; **panic guarded**) |
| address space | one global `MetaslabGroup`; DVA `vdev` always 0 (`spa/vdev.rs:15-27`) | per-top metaslabs; distinct space maps | 🔴 **K7-4 scope** (same root as R1) |

**Impact / scope.** Still blocks the z2ox multi-top **export → C re-import** live
proof — but as a **clean error**, not a panic. Multi-top z2ox is gated on K7-4
(per-vdev DVA routing + per-top metaslabs) for **both** read-back (R1) and
export (E1). **Not a W1 regression.** Design note:
[`k7_4_design.md`](k7_4_design.md).

**Phase 1 (K7-4, 2026-10-31).** `SpaSpace` + DVA-vdev threading landed
(`k7_4_design.md` phase 1, verified): frees now route by the DVA's `vdev`
(`DmuSuperblock::free_block(vdev, offset, size)` → `SpaSpace::free`), so a
top-B DVA (vdev=1) names a top the phase-1 one-group model does not model, and
the w1proof export now degrades as:
```
OFS_ROOT=/tmp/w1proof/oxroot ./target/debug/opool export w1proof
→ cannot export 'w1proof': data corrupt or checksum mismatch   (rc=1, no backtrace)
```
`Corrupt` (not the phase-0 `NoSpaceLeft`) is the documented mapping for a DVA
naming an unmodeled top (`SpaSpace::free` doc; C `metaslab_free_dva` asserts
`vdev_lookup_top != NULL`) — stricter and safer than the phase-0 offset-only
route, which would have silently freed the wrong region had a top-B offset fall
inside an allocated range of top A's map. Single-top unchanged and re-verified:
`w1s1` import rc=0 / export rc=0; ox2z C re-import **ONLINE, 0 errors**, the
C-written payload reads back byte-identical (`w1s1/data/payload.bin` md5
`8c54362b58807cc13d75182952a35c85`). Multi-top export remains blocked on
phase 3 (multi-top import) + phase 4 (cross-top alloc/free + per-group
space-map sync).

---

## 10. Space-map / log-spacemap / feature parity — **"feature gap" REFUTED** (audit 2026-11-02)

This session audited the space-map write/read paths, the log-spacemap import
replay, and the pool feature table to resolve the "C panics on
`zpool import` (metaslab range-tree overlap in `spa_ld_log_sm_cb`)" symptom.
The prior session's top-priority hypothesis — **"the pool's feature table is
missing `log_spacemap` / `spacemap_v2` / `spacemap_histogram`"** — is
**REFUTED** at the level that matters (the MOS feature ZAPs). Every verdict
below is source-derived (C `zfs-2.4.4` + Rust `oxidefs-zfs`), no ZFS command
run.

### 10.1 The "feature gap" was a misread — the MOS feature table is complete

The hypothesis conflated two distinct on-disk structures both named
`features_for_read`:

1. **The vdev label's `features_for_read` nvlist** (a *compatibility*
   list of feature GUIDs → bool). C's import reads it and checks each entry
   is `zfeature_is_supported` (`spa.c:4857-4890`) — an import fails only on an
   **unsupported** entry, never on a *missing* one. OX's `label_features`
   (`vdev/label.rs:1286`) emits a 3-entry subset (`com.delphix:hole_birth`,
   `com.delphix:embedded_data`, `com.klarasystems:vdev_zaps_v2`), verified
   byte-for-byte against the deployed C oracle. A subset is **safe** (⚠️ **W3**,
   §7) — it cannot cause an import failure.
2. **The MOS pool-directory `features_for_read` / `_for_write` ZAPs** (the
   *authoritative* feature state: GUID → refcount). `spa_feature_is_active` =
   refcount > 0 (`module/zfs/zfeature.c:503-517`). **OX already writes all 47
   features here with the three spacemap features ACTIVE**
   (`dsl/feature.rs` `POOL_FEATURES`, emitted at `dsl/pool/create.rs:870-884`):

   | feature | `fi_guid` (C `zfeature_common.c`) | `for_write` | refcount | active |
   |---|---|---|---|---|
   | `SPA_FEATURE_LOG_SPACEMAP` | `com.delphix:log_spacemap` | yes | 1 | **yes** |
   | `SPA_FEATURE_SPACEMAP_V2` | `com.delphix:spacemap_v2` *(not `org.zfsonlinux:`)* | yes | 1 | **yes** |
   | `SPA_FEATURE_SPACEMAP_HISTOGRAM` | `com.delphix:spacemap_histogram` | yes | 6 | **yes** |

   So a C import sees `spa_feature_is_active(spa, SPA_FEATURE_LOG_SPACEMAP)`
   = **true**. **No feature is missing from the pool.** The prior session's
   note that the name was `org.zfsonlinux:spacemap_v2` is also wrong — this
   fork registers it as `com.delphix:spacemap_v2`.

### 10.2 The import-panic path is **not** feature-gated

The panic site `spa_ld_log_sm_cb` (`spa_log_spacemap.c:1078`) is reached via
`spa_ld_log_spacemaps` (`spa.c:5589`), which is called **unconditionally** on
import (after `vdev_load`). Neither `spa_ld_log_sm_metadata` (`:1004`) nor
`spa_ld_log_sm_data` (`:1131`) checks `spa_feature_is_active(LOG_SPACEMAP)`;
they gate only on the **MOS `com.delphix:log_spacemap_zap` property**
(`DMU_POOL_LOG_SPACEMAP_ZAP`):
- `spa_ld_log_sm_metadata`: `zap_lookup(DMU_POOL_LOG_SPACEMAP_ZAP)` →
  `ENOENT` = "no log-spacemap ZAP" → **return 0** (skip replay entirely).
  Otherwise it walks the ZAP (hex txg → obj) and enforces the **ENOENT
  invariant**: every metaslab with `ms_unflushed_txg != 0` must have a log at
  exactly that txg, else the import fails `ENOENT` (`:1052-1067`).
- `spa_ld_log_sm_data`: replays each log into `ms_unflushed_allocs/frees` via
  `space_map_iterate(..., space_map_length(sls->sls_sm), ...)` — **only
  `smp_length` bytes are read** (a neutralized log = 0 bytes = 0 callbacks),
  then sets
  `ms_allocated_space = space_map_allocated(base) + unflushed_allocs −
  unflushed_frees` (`:1253-1256`).

So the panic is a **log-content** defect (a duplicate same-direction entry),
not a feature defect, and not a base-map codec defect.

### 10.3 SM1/SM2 decode is **self-describing** (no feature gate on read)

`space_map_iterate` (`space_map.c:87-196`) classifies each 8-byte word by its
2-bit prefix (`sm_entry_is_single_word` / `sm_entry_is_double_word`,
`space_map.c:72-82`) — a 1-word (SM1) vs 2-word (SM2) entry is decided
**per-word from the bits, not from any pool feature**. `SPACEMAP_V2` gates only
the **write** choice (`space_map.c:728`) and the block size, never the read.
Therefore a C import decodes OX's emitted entries correctly regardless of the
feature table. **Codec (bit layout, phys header, 128 KiB block, `smp_length`/
`smp_alloc` in bytes): OX ≡ C** (re-confirmed §6.2/§6.3).

### 10.4 Bonus size: C's struct is unconditionally 320 bytes; OX emits 320

`space_map_phys_t` is `3 + 5 + 32` u64 = **320 bytes** in this fork
(`include/sys/space_map.h:58`); `space_map_open_impl` holds the bonus at
`sizeof(space_map_phys_t)` unconditionally (`space_map.c:458,487`). The
`SPACEMAP_HISTOGRAM` feature gates only the *allocation* bonus length
(`space_map.c:920-924`: 320 vs `SPACE_MAP_SIZE_V0`=24). OX emits the full
320-byte header (`dsl/pool/sync.rs:306-315`, §6.3), so C's bonus hold succeeds
and `metaslab_set_fragmentation` sees a complete record (no spurious
force-condense). **✅ parity.**

### 10.5 B→A (OX creates + writes) emits **no** log-spacemaps → C import is clean

`log_sm_objs` (the set of log objects to neutralize) is populated **only** in
the A→B import path (`dsl/pool/croot.rs:815`); it is empty on the fresh
B→A path (`dsl/pool/create.rs:74,1028`). Consequently a fresh OX pool carries:
- base maps with every allocation as `SM_ALLOC` (OX encodes ALLOC-only; FREE is
  implicit — C reads a map as "ALLOC = allocated over an all-FREE base", so
  this is C-read-compatible, §6.3);
- the `com.delphix:log_spacemap_zap` ZAP **present but empty** (no txg→obj);
- the `ms_unflushed_phys_txgs` array **all zero** (`create.rs:676-696`).

On C import: `spa_ld_unflushed_txgs` reads an all-zero array → no metaslab has
`ms_unflushed_txg != 0` → `spa_metaslabs_by_flushed` is empty →
`spa_ld_log_sm_metadata`'s invariant loop is a no-op → `spa_ld_log_sm_data`
has an empty `spa_sm_logs_by_txg` → **zero replay, zero XOR, no panic.**
**✅ B→A is clean.**

### 10.6 A→B→A round trip is clean (neutralization verified)

OX imports a C pool (A→B): reads the base maps + log bodies, **enforces C's
ENOENT invariant** (`croot.rs:766-774`), replays logs in **ascending txg with
last-write-wins** (`metaslab/mod.rs:655` `replay_log_spacemaps` — strictly
safer than C's XOR-panic), then on sync **neutralizes** the C logs
(`dsl/pool/sync.rs:405-453`): zeroes each body, sets `smp_length = 0` in the
bonus, but **leaves the `log_spacemap_zap` ZAP entries and the `ms_unflushed`
array intact** so C's import invariants still hold. On the later C import
(B→A): the invariants are satisfied (logs exist at the unflushed txgs), but
`space_map_length` = 0 → 0 replay callbacks → `ms_allocated_space =
space_map_allocated(base)` = the folded base. **✅ A→B→A is clean.**

### 10.7 The XOR double-apply panic class (documented)

`spa_ld_log_sm_cb` applies a log entry with
`zfs_range_tree_remove_xor_add_segment`: an `SM_ALLOC` moves the region
`frees → allocs`; an `SM_FREE` moves it `allocs → frees`. Re-applying the
**same region in the same direction** (two `SM_ALLOC`s with no `SM_FREE`
between) fires C's `zfs_range_tree_add` "adding segment overlapping with
existing one" panic. This is a **log-replay** defect (duplicate same-direction
entry), not a base-map codec defect. The forensic pool's `topA ms1` overlap
(obj 267) is this class from a **pre-neutralization** build — a stale artifact,
not current behavior (current B→A emits no logs; current A→B→A neutralizes
them).

### 10.8 Cosmetic create-side deviations (doc corrected this session)

- **`ms_count` floor-1** (`metaslab/mod.rs:878`): OX floors the metaslab count
  at 1; this fork's C `vdev_metaslab_init` (`vdev.c:1622`) does **not**
  (`newc = vdev_asize >> vdev_ms_shift`, no guard). Create-side only — C
  import honors the stored `metaslab_array` length + `metaslab_shift`, so it
  cannot break import. **Doc comment corrected** (it previously claimed C has
  the guard).
- **`metaslab_shift_for` 24-floor** (`vdev/mod.rs:896`): OX floors the shift at
  24; this fork's C `vdev_metaslab_set_size` (`vdev.c:2971-3038`) has **no**
  such floor (only `SPA_MAXBLOCKSHIFT`=16 / `zfs_vdev_max_ms_shift`=34). For
  `asize` in [16 MiB, 128 MiB) OX and C pick different shifts (e.g. 128 MiB
  vdev: C shift 23, OX shift 24). Create-side only (⚠️ **W2**, §7) — C import
  honors the stored shift. **Doc comment corrected** to state it is an OX
  create-side floor, not a C one.

### 10.9 Verdicts

| Aspect | OX (oxidefs-zfs) | C (zfs-2.4.4) | Verdict |
|---|---|---|---|
| MOS feature table (47 features) | `POOL_FEATURES` `dsl/feature.rs`, `create.rs:870-884` | `zfeature_common.c` / `feature_enable_sync` `zfeature.c:340` | ✅ **complete; 3 spacemap features active** (gap refuted) |
| vdev-label `features_for_read` | 3-entry subset `label.rs:1286` | support-check `spa.c:4857-4890` | ✅ safe subset (⚠️ W3, cosmetic) |
| import-panic gating | — | MOS `com.delphix:log_spacemap_zap` prop only, **not** feature | ✅ OX property present (empty ZAP) → clean skip |
| SM1/SM2 decode | prefix bits | `space_map.c:72-82` per-word prefix, no feature gate | ✅ self-describing |
| `space_map_phys_t` bonus | 320 B `sync.rs:306-315` | 320 B uncond. `space_map.h:58` | ✅ parity |
| B→A log emission | none (`log_sm_objs` empty) | replay `spa_log_spacemap.c:1078` | ✅ zero replay → no panic |
| A→B→A neutralization | `sync.rs:405-453` + `croot.rs:766-774` | invariants `spa_log_spacemap.c:1052-1067,1253` | ✅ clean |
| XOR double-apply panic | last-write-wins (safer) | `remove_xor_add_segment` | ✅ documented class; stale artifact |
| `ms_count` floor-1 | `metaslab/mod.rs:878` | **no** guard `vdev.c:1622` | ⚠️ create-side only; doc fixed |
| shift-24 floor | `vdev/mod.rs:896` | **no** floor `vdev.c:2971-3038` | ⚠️ create-side only (W2); doc fixed |

**Conclusion.** The pool is feature-complete; the import-panic path is
feature-independent; the codec/geometry/load semantics are parity; and both the
fresh B→A and the A→B→A round-trip emit a log-spacemap state that C imports
without replay (and therefore without the XOR double-apply panic). The prior
"feature gap" top-priority hypothesis is **refuted**; the forensic `topA ms1`
overlap is a pre-neutralization artifact. The only remaining items are the two
cosmetic create-side deviations (doc-corrected) and the pre-existing
K7-4 multi-top gaps (R1/E1, §8/§9), which are orthogonal to the import panic.
