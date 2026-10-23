# L0 — O4 `zfs create` (dataset) decision table — Phase 1 (oracle) + Phase 2 (closure 2026-10-23)

> Phase 1 (oracle extraction). Oracle = in-project `zfs-2.4.4/` (the production
> 2.4.4 build with the Klaras/Delphix `$ORIGIN` extension compiled in —
> `com.klarasystems:*` / `com.delphix:*`; every non-clone dataset is a clone of
> the pool's origin snapshot). Oracle is git-ignored — read it with terminal
> `grep`/`sed`, not file tools. Every C decision below is cited to `file:line`.
> Status: ✅ parity (pinned by L4 / L3) · ❌ open (Rust must change) ·
> ⚠️ documented deviation (accepted, pinned) · 🔍 to-verify (needs a C capture
> of a fresh child fs to settle).
>
> **This is "the oops gate":** the op that previously oopsed C (`txg_sync`
> NULL-deref in `dbuf_write`, CR2=0x18, `dbuf.c:5411`) — root-caused to an OX
> on-disk defect (`$ORIGIN` head + origin-snap given a valid `ds_bp` instead of
> HOLE), fixed and closed as `o1_ds` (see
> `99.07_O1_ds_crash_handoff.md`). The L2 gate (`zfs create ctest2/dtest`)
> currently PASSES in C. Phase 1 here pins the oracle + surfaces the deltas;
> **Phase 2 (code fixes + the L2/L3/L4 green bar) — ✅ CLOSED 2026-10-23**
> (D2/D3/D7 landed in `ea0d5c7c`; L2 `o1_ds` re-PASS; L5 `zfs get all`
> 70/81 rows byte-identical to the C golden — see §3/§4).
>
> Source of the delta list: direct C-oracle extraction (this file §0–§2) vs
> OX `create_dataset` / `create_dataset_new` (`dsl/pool.rs`).

## 0. C's authoritative dataset-creation sequence (O4)

`zfs create <pool>/<ds>` → `zfs_ioc_create` (`zfs_ioctl.c:3704`) →
`dmu_objset_create(…, zfs_create_cb, …)` (`zfs_ioctl.c:3790`) →
`dmu_objset_create_sync` (`dmu_objset.c:1252`), which in sync context creates
the MOS objects (`dsl_dataset_create_sync` `dsl_dataset.c:1315`) **and the
data objset** (`dmu_objset_create_impl` `dmu_objset.c:1273`→`:1169`→`:1074`)
**and** the master node (`zfs_create_cb`→`zfs_create_fs`
`zfs_znode_os.c:1827`). **The data objset IS created at `zfs create` time
(eager, sync context)** — see D5. The `$ORIGIN` extension means a "fresh" fs
is a **clone of the pool's origin snapshot** (`origin = dp->dp_origin_snap`,
`dsl_dataset.c:1188-1189`).

| # | C action | C site | on-disk result |
|---|----------|--------|----------------|
| 1 | `dsl_dir_create_sync(dp, pdd, name, tx)` | `dsl_dir.c:952` | **dir** (DSL_DIR) + **props ZAP** (DSL_PROPS) + **child-map ZAP** (DSL_DIR_CHILD_MAP) |
| 2 | dir → parent's child map (`zap_add(dd_child_dir_zapobj, name, ddobj)`) | `dsl_dir.c:969-970` | child-map entry |
| 3 | `dd_flags \|= DD_FLAG_USED_BREAKDOWN` (ver ≥ USED_BREAKDOWN) | `dsl_dir.c:995` | dir bonus flag |
| 4 | `dsl_fs_ss_count_adjust(pds, 1, DD_FIELD_FILESYSTEM_COUNT)` | `dsl_dir.c:985` (via `dsl_fs_ss_count_adjust`) | parent fs/ss count +1 |
| 5 | `dsobj = dmu_object_alloc(mos, DMU_OT_DSL_DATASET, …)` | `dsl_dataset.c:1193` | **dataset** object |
| 6 | bonus: `ds_dir_obj`, `ds_flags`, `ds_fsid_guid=unique_create()`, `ds_guid=random`, `ds_snapnames_zapobj` (`zap_create_norm(DMU_OT_DSL_DS_SNAP_MAP)`), `ds_creation_time=gethrestime_sec()`, `ds_creation_txg` | `dsl_dataset.c:1196-1214` | dataset phys (320 B) + **snap-name ZAP** (DSL_DS_SNAP_MAP) |
| 7 | `$ORIGIN` clone path: `ds_prev_snap_obj=origin->ds_object`, `ds_prev_snap_txg=origin->ds_creation_txg`, copy referenced/compressed/uncompressed, **`ds_deadlist_obj=dsl_deadlist_clone(…)`**, inherit INCONSISTENT/CI flags, `ds_num_children++`, NEXT_CLONES + `dd_clones` bookkeeping | `dsl_dataset.c:1216-1278` | dataset linked as a clone; **deadlist = clone** (empty for a fresh origin) |
| 8 | `dsl_dataset_create_crypt_sync` (unencrypted: no-op) | `dsl_dataset.c:1280` | — |
| 9 | `ds_flags \|= DS_FLAG_UNIQUE_ACCURATE` (ver ≥ UNIQUE_ACCURATE) | `dsl_dataset.c:1283-1284` | dataset flag |
| 10 | `dd->dd_head_dataset_obj = dsobj` | `dsl_dataset.c:1288` | dir → head dataset |
| 11 | `dsl_deleg_set_create_perms(dd, tx, cr)` | `dsl_dataset.c:1344` | delegation / ACL perms on the dir |
| 12 | (clone + LIVELIST feature) `DD_FIELD_LIVELIST` ZAP | `dsl_dataset.c:1349-1360` | n/a for unencrypted fresh fs |
| 13 | (FS_SS_LIMIT feature) init `DD_FIELD_FILESYSTEM_COUNT`/`SNAPSHOT_COUNT` = 0 | `dsl_dataset.c:1363-1376` | leaf-count seeds (feature-gated) |

C's fresh-child-fs object set (derived): **1 DSL_DIR + 1 DSL_PROPS +
1 DSL_DIR_CHILD_MAP + 1 DSL_DATASET + 1 DSL_DS_SNAP_MAP + 1 DEADLIST**
(the DEADLIST is a ZAP, `dsl_deadlist_alloc` → `zap_create(DMU_OT_DEADLIST, …)`,
`dsl_deadlist.c`; empty at alloc). **The data objset IS created at this same
`zfs create` (eager, sync context, `dmu_objset.c:1273`)** — plus its master
node / SA / delete-queue / root znode (`zfs_create_fs`, D5).

## 1. OX's current state (the C-importable `create_dataset_new`)

`DslPool::create_dataset` (`dsl/pool.rs:3686`) → for `DslLayout::New`,
`create_dataset_new` (`dsl/pool.rs:3751`), which lays down **seven** objects in
one MOS txg:

| # | OX object | type | C counterpart |
|---|-----------|------|---------------|
| 1 | `dir` | 12 DSL_DIR, 256 B bonus (`DD_FLAG_USED_BREAKDOWN`) | C #1 ✅ |
| 2 | `childmap` | 13 DSL_DIR_CHILD_MAP (empty ZAP + micro block 0) | C #1 ✅ |
| 3 | `props` | 15 DSL_PROPS (empty ZAP) | C #1 ✅ (C's fresh fs props ZAP is **empty** — all defaults derived) |
| 4 | `snapmap` | 14 DSL_DS_SNAP_MAP (empty ZAP) | C #6 ✅ |
| 5 | `deadlist` | 50 DEADLIST, 320 B bonus + micro block 0 | C #7 ✅ (clone, empty) |
| 6 | `dl_bpobj` | **5 BPOBJ (48 B bonus, empty)** | **C: none at alloc** (⚠️ D4) |
| 7 | `dsobj` | 16 DSL_DATASET, 320 B bonus (`DS_FLAG_UNIQUE_ACCURATE`, `ds_prev_snap_obj=origin_snap`) | C #5/#7 ✅ |

then: wire the segment into the parent child-map (`dsl/pool.rs:3903`); seed the
deadlist ZAP with `deadlist_key(0) → dl_bpobj` (`:3911`); in-memory `dp_map`
(`:3916-3937`); `charge_creation` (`:3940`); `mos_dirty = true` (`:3943`).

> **The data objset is NOT in this 7-object set** — `create_dataset_new`
> leaves a HOLE `ds_bp`; the **K4 sweep** (`dsl/pool.rs:6070-6083`) wires a real
> data-objset root for any non-`$ORIGIN` dataset whose `ds_bp` is still a hole
> (at create/sync), and the root-fs case is wired at pool create
> (`spa/mod.rs:634-635`). See **D5** (corrected: C is eager; OX parity on
> presence) and **O5 D2** (the shape).

## 2. DELTA clusters (D1–D8)

### D1 — dir object set (dir + props ZAP + child-map ZAP + USED_BREAKDOWN)  ✅
C `dsl_dir_create_sync` (`dsl_dir.c:952`) and OX `create_dataset_new`
(`dsl/pool.rs:3751`) both create the dir (DSL_DIR), an empty props ZAP
(DSL_PROPS), an empty child-map ZAP (DSL_DIR_CHILD_MAP), and set
`DD_FLAG_USED_BREAKDOWN`. The segment is wired into the parent's child map in
both. Parity. (Inherited from O1's dir-creation pin.)

### D2 — dataset bonus: `ds_creation_time`  ✅ CLOSED (Phase 2)
C stamps `ds_creation_time = gethrestime_sec()`
(`dsl_dataset.c:1208`). **Closed:** OX's `dsl_dataset_bonus` builder
(`dsl/pool.rs:275`) takes `creation_time`, and the composition root seeds
`DslPool::creation_clock` from the kernel `TimeSource`
(`set_now(time.wallclock_ns() / NANOS_PER_SEC)`, `spa/mod.rs:2913,2928`),
so a fresh fs bonus carries `ds_creation_time ≠ 0` and `zfs get creation`
reports the current wall-clock second (L5, 2026-10-23: `creation
1792731642` on the fresh OX pool). L4 pins (byte-for-byte at C offset 48,
the 7th bonus field): `parity_o4_d2_child_creation_time_is_the_pool_clock`
+ `parity_o4_d2_d3_snapshot_carries_the_same_shape` (the snapshot path, C
`dsl_dataset.c:1774`). The exact second is VOLATILE (wall clock at create)
— matched in class, not byte-pinned against C's.

### D3 — dataset bonus: `ds_fsid_guid` vs `ds_guid` independence  ✅ CLOSED (Phase 2)
C sets `ds_fsid_guid = unique_create()` and `ds_guid = random_get_pseudo_bytes(…)`
(`dsl_dataset.c:1202-1204`) — **two independent values; the fsid fits the
56-bit `UNIQUE_BITS` space** (`include/sys/unique.h`). **Closed:** OX draws
`ds_fsid_guid` via `fsid_from_guid` (splitmix64-derived, masked to
`UNIQUE_MASK` = 56 bits, `dsl/pool.rs:226,235`) and keeps `ds_guid`
independent — the bonus carries two distinct 64-bit values (`fsid ≠ guid`),
matching C's independence; the rendered `guid` prop (`zfs get guid`) is
`ds_guid`. L4 pins: `parity_o4_d3_fsid_guid_independent_from_guid` + the
D2/D3 snapshot pin (byte-for-byte at C offsets 104/112; `fsid ≤
UNIQUE_MASK`; `fsid ≠ guid` in bonus, decoded record, and `dp_map`).

### D4 — deadlist: clone + seed BPOBJ  ⚠️ DEV (accepted, pinned)
C's `$ORIGIN` model clones the origin snap's (empty) deadlist → an **empty
DEADLIST ZAP**, no extra object. OX creates the DEADLIST ZAP **plus a seed
BPOBJ** (`dl_bpobj`, type 5) and a `mintxg 0 → dl_bpobj` deadlist entry
(`dsl/pool.rs:3803,3862-3872,3911`) — a workaround so C's
`dsl_deadlist_insert` doesn't panic on a lone key at a blkptr's birth txg
(see `create_with_config`). Net: **OX carries +1 BPOBJ and +1 deadlist entry
per dataset** vs C. The L2 gate (`zfs create ctest2/dtest`) PASSES, so C
**tolerates** the seed entry — accepted, pinned. The +1 BPOBJ / +1 deadlist
entry is **ALLOCATION-class bookkeeping** (99.06 do-not-chase: C's
4-txg/3-metaslab world allocates/frees different object counts than OX's
1-txg/1-metaslab) — **closed as accepted 2026-10-23**, not re-chased.

### D5 — data-objset timing (EAGER at `zfs create`)  ✅ PARITY (corrected 2026-10-23)
> **CORRECTION (O5 Phase 1):** the earlier "lazy on first open" framing was
> **inverted**. C creates the child-fs data objset **at `zfs create` time**, in
> sync context: `dmu_objset_create_sync` (`dmu_objset.c:1252`) →
> `dmu_objset_create_impl` (`:1273`→`:1169`→`dmu_objset_create_impl_dnstats`
> `:1074`) — `dnode_allocate(mdn, DMU_OT_DNODE, …)` (`:1096`) + `dn_nlevels`
> computed for `DN_MAX_OBJECT` (`dnode.h:100`, = 6 for a data objset) — then
> `zfs_create_cb`→`zfs_create_fs` (`zfs_znode_os.c:1827`) builds the master
> node / SA / delete-queue / root znode. (The "`dmu_objset_from_ds` →
> `dmu_objset_open_impl`" path is the *open* of an *existing* objset, not the
> create — the old text conflated the two.)
>
> **OX parity (code-verified):** `create_dataset_new` leaves a HOLE `ds_bp`, and
> the **K4 sweep** (`dsl/pool.rs:6070-6083`) wires a real data-objset root
> (`wire_dataset_data_root` `:2702`) for any non-`$ORIGIN` dataset whose
> `ds_bp` is still a hole — at create/sync. So OX **does** produce a child-fs
> data objset (the earlier "7-object set, no data objset" note is stale). The
> root-fs case is wired at pool create (`spa/mod.rs:634-635`).
>
> **Parity on presence** (C and OX both give a non-`$ORIGIN` dataset a data
> objset); the **shape** (meta-dnode `nlevels=6`, master node, root znode,
> SA-attr ZAP, delete-queue ZAP) is pinned in **O5 D2** (`o5_open_mount.md`).
> (Contrast O1: the *pool root* fs gets its data objset at pool-creation time,
> `dsl_pool.c:552` + `zfs_create_fs` — the same mechanism.)

### D6 — fs/ss-count adjust + delegation perms  ⚠️ DEV (accepted for MVP)
C increments the parent's filesystem count
(`dsl_fs_ss_count_adjust(pds, 1, DD_FIELD_FILESYSTEM_COUNT)`, `dsl_dir.c:985`)
and sets delegation/ACL perms (`dsl_deleg_set_create_perms`,
`dsl_dataset.c:1344`); under FS_SS_LIMIT it seeds
`DD_FIELD_FILESYSTEM_COUNT`/`SNAPSHOT_COUNT` = 0 (`dsl_dataset.c:1363-1376`).
OX does **none** of these. **Scope decision (2026-10-23): accepted for the
MVP.** The user-visible surface already matches — `filesystem_count` /
`snapshot_count` render identically within L5's 70/81 byte-identical row
set (both sides report the default `none` class; neither fs/ss limit is set).
The `dd_fields` bookkeeping and the delegation/ACL map are deferred to the
ops that exercise them (O9 delegation; O12 quota family) and pinned here as
a documented deviation, so a later pass re-opens it deliberately.

### D7 — L0 property-default table (the single largest surface)  ✅ CLOSED (Phase 2)
C registers a large settable dataset-prop table (`zfs_prop.c:470-720`).
**Closed:** OX `KNOWN_PROPS` (`dsl/prop.rs`) is rewritten to the
**85-entry C `ZPROP_*`-enum-order registry** — the enum order is exactly the
`zfs get all` row order; every entry's flags (`hidden`, `type_mask`),
default, and type were verified against the live C 2.4.4 oracle
(`lib/libzfs/libzfs_prop.c`). `reserved` removed (not a C 2.4.4 prop); the
`readonly` gate moved into `validate_set` (C: `readonly` is a settable
boolean, and setting it rejects subsequent non-read-only sets — enforced in
`validate_set`, not in `DslProps::set`, which `create_volume` uses to seed
`volblocksize`); `get_properties_impl`'s `all` expansion now applies the
hidden + type-mask filter (C `zfs_prop.c`'s `ZPROP_NA`/hidden/type rules —
a filesystem dataset yields **81 rows**); four derived props renamed to the
C names (`referenced`, `usedbysnapshots`, `usedbyrefreservation`,
`usedbychildren`). Klara defaults pinned: `compression on`, `checksum on`
(the fork's defaults — **not** upstream `off`/`fletcher4`).

**L5 green bar (2026-10-23, live C):** fresh OX pool + `dtest` →
`zfs get all ctest2/dtest` = **81 rows** (C: 81); **70/81 rows
byte-identical** to the C golden (`scratch/parity/o4/c_dtest_getall.txt`,
normalized whitespace); the 11 differing rows are ALLOCATION/VOLATILE only
(`creation`, `used`, `available`, `referenced`, `createtxg`, `guid`,
`usedbydataset`, `objsetid`, `written`, `logicalused`,
`logicalreferenced` — the 99.06 do-not-chase class).

### D8 — mountpoint default + empty-props  ✅ (NEW layout)
C's default is `"/"` (`zfs_prop.c:583`), derived to `<parent>/<name>` by
`dsl_get_mountpoint`; a fresh fs's props ZAP is **empty** (defaults derived,
not stored). OX NEW layout (`create_dataset_new`) leaves the props ZAP empty
and the default is now `"/"` (O3). **Parity.** Note the *legacy* layout path
(`create_dataset`, `dsl/pool.rs:3710-3725`) *stores* a computed mountpoint per
fs — that path is not exercised on the C-importable layout; keep it as-is.

## 3. Close order (Phase 2) — ✅ DONE 2026-10-23

1. ✅ **D2 + D3** (small, byte-level): `dsl_dataset_bonus` gains a
   `creation_time` parameter (wall-clock seconds via the pool's
   `TimeSource` seed); `create_dataset_new` draws `ds_fsid_guid`
   (`fsid_from_guid`, 56-bit `UNIQUE_MASK`) and `ds_guid` independently.
   Pins: `parity_o4_d2_*` / `parity_o4_d3_*` (bonus offsets 48 / 104 / 112,
   `creation_time ≠ 0`, `fsid ≠ guid`); L5 `creation 1792731642` (wall
   clock, both pools current).
2. ✅ **D7 (L0)** (largest): `KNOWN_PROPS` rewritten to the 85-entry
   C-enum-order registry with verified flags/defaults/types; `all`
   expansion hidden + type-mask filtered (81 rows for a filesystem); Klara
   `on`/`on` compression/checksum defaults. Pin: L5 `zfs get all` 81 rows,
   **70/81 byte-identical** to the C golden (11 ALLOCATION/VOLATILE, 99.06).
3. ⚠️ **D6** (scope-gated): **accepted for the MVP** — rendering already
   matches (inside the 70/81 set); `dd_fields`/delegation bookkeeping
   deferred to O9/O12.
4. ✅ **D4**: seed-BPOBJ workaround kept; the +1 BPOBJ / +1 deadlist entry
   classified ALLOCATION (99.06 do-not-chase) — closed as accepted.
5. ✅ **Green bar (2026-10-23):** L2 `o1_ox` PASS + `o1_ds` PASS (C imports
   the fresh OX pool, `zfs create ctest2/dtest` rc=0,
   `ctest2/dtest 24K 22.9M 24K`, dmesg clean — the `o1_ds` `dbuf_write`
   fix holds post-D7); L4 workspace test suite green (all
   `test result: ok`, 0 failed); L5 get-all per item 2.
6. ✅ Release rebuild + live re-probe + this file + plan matrix
   (2026-10-23).

## 4. Status roll-up (Phase 2, 2026-10-23)

| cluster | status |
|---------|--------|
| D1 dir object set | ✅ parity |
| D2 `ds_creation_time` | ✅ CLOSED (Phase 2) — wall-clock seconds (TimeSource seed) |
| D3 fsid / guid independence | ✅ CLOSED (Phase 2) — 56-bit `UNIQUE_MASK`, `fsid ≠ guid` |
| D4 deadlist clone + seed BPOBJ | ⚠️ accepted — seed entry ALLOCATION-class (99.06), not re-chased |
| D5 data-objset timing | ✅ PARITY (corrected 2026-10-23) — **eager** at `zfs create` (`dmu_objset.c:1252`); OX wires at create/sync (K4); shape → O5 D2 |
| D6 fs/ss count + delegation perms | ⚠️ DEV (accepted for MVP) — deferred to O9/O12 |
| D7 L0 property-default table | ✅ CLOSED (Phase 2) — 85-entry registry; 70/81 L5 rows byte-identical |
| D8 mountpoint default + empty props | ✅ parity (NEW layout) |

**O4 COMPLETE (Phase 2, 2026-10-23).** Oracle pinned (C sequence + the
`$ORIGIN` clone model + the **eager** data-objset [corrected O5 Phase 1] + the
L0 prop table, all `file:line`); D2/D3/D7 closed in code (`ea0d5c7c`,
workspace tests green);
green bar: L2 `o1_ox` + `o1_ds` PASS (C imports the OX pool, `zfs create`
rc=0, dmesg clean), L4 green, L5 `zfs get all` 81 rows / 70 byte-identical
(11 ALLOCATION/VOLATILE, 99.06 class); D6 accepted for the MVP.
**Next op: O5 (open/mount) — Phase 1 oracle extraction** (see
`99_PLAN_parity_ops_matrix.md` §O5; produce `tests/parity/ops/o5_*.md`).
