# L0 — O9 properties (`zfs get` / `zfs set`) decision table — Phase 1 + Phase 2 (2026-10-25)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O8 are complete (O8 green bar PASS,
> 2026-10-23). This table pins C's authoritative **property get/set** path
> (`file:line`) against the Klaras/Delphix fork, maps OX's property surface,
> clusters the DELTAs as D1–D5, and defines the Phase 2 green bar — the
> **property round-trip**: the L5 get-parity surface (C `zfs get all` vs OX
> `ofs get all`) and the L2 set-on-OX surface (A→B: OX `ofs set` on a
> C-imported pool).
> The 99.06 accepted-class rules (ALLOCATION/VOLATILE/RENDERING — do-not-chase)
> apply to the clusters marked ⚠️.
>
> **The session's critical question, answered up front:**
> *Does OX's `zfs set` path — `write_dataset` → full pool sync → the
> `metaslab_array`/space-map body write — complete on a **C-imported** pool
> (A→B)?* **Yes — after two fixes (both in, verified 2026-10-26):**
> (1) **Fix A′** closes the D2 crash — the A→B import now reserves the
> pool's front unit (asize 0), OX's "no-replica" sentinel offset, so the
> allocator never hands it back out as a live ditto slot (the
> `debug_assert` in `arc_write_replicas`, `dmu/dnode.rs:124`);
> (2) the **props-ZAP persistence fix** closes the gap the crash fix
> exposed — the first A→B `set` exited 0 but the change did **not persist**
> (a fresh `get` still read the default): the sync phase now writes the
> props ZAP, the only place C stores property values
> (`DslPool::write_prop_zap`, `dsl/pool.rs:3790`, mirroring C
> `dsl_prop_set_sync_impl`, `module/zfs/dsl_prop.c:723`).
> **L2 green-bar evidence (2026-10-26):** `set atime=off o9pool/data` →
> rc=0, no panic; fresh-process `get atime o9pool/data` → `off / local`;
> txg 585→586. See D2 (crash) and D4 (persistence).
>
> **Scope note:** O9 is the *properties* op — reading the property registry
> (`zfs get`) and mutating it (`zfs set` / `zfs inherit`), the surface that
> surfaces the O1/O6/O7 bonus + DSL prop state to the user. The **get**
> surface (L5) is byte-parity modulo a documented C width quirk (D1). The
> **set** surface (L2) is code-complete (D4) and **green in both
> directions** — the A→B direction required the two fixes above (D2 crash →
> Fix A′; persistence gap → the props-ZAP write). O9 is **green**
> (L5 ✅ / L2 ✅).

## 0. C's authoritative path (O9)

### 0a. `zfs get` — read + render

`zfs_do_get` (`cmd/zfs/zfs_main.c:2180`), in order:

1. Column setup: `cb_columns = [NAME, PROPERTY, VALUE, SOURCE]`,
   `cb_sources = ZPROP_SRC_ALL`, `cb_type = ZFS_TYPE_DATASET`.
2. Parse `-p` (literal), `-d MAX` / `-r` (depth/recursion), `-H` (scripted,
   tab-separated), `-j` / `--json-int` (JSON), `-o FIELDS` (columns),
   `-t TYPES` / `-s SOURCES` (filters).
3. `fields = argv[0]` → `zprop_get_list(g_zfs, fields, &cb.cb_proplist,
   ZFS_TYPE_DATASET)`. For `all`, `cb.cb_proplist` stays **NULL** — it is
   expanded lazily per-dataset.
4. The `NAME` column always needs a width anchor, so a `fake_name` entry
   (`pl_prop = ZFS_PROP_NAME`) is **prepended** to the proplist
   (`zfs_main.c:2407-2412`); the print loop skips that leading placeholder
   (`get_callback`, `zfs_main.c:2060-2064`).
5. `zfs_for_each(... get_callback, &cb)` — per dataset:
   - `get_callback` (`zfs_main.c:2039`): for `all`, `zfs_expand_proplist`
     materializes the list, then **for each property**,
     `zfs_prop_get(zhp, prop, ...)`; **if that fetch fails and `pl->pl_all`
     is set, the row is silently skipped** (`zfs_main.c:2076-2079`). This is
     why `origin` (a non-clone) and `receive_resume_token` (no interrupted
     receive) are in the registry but absent from `zfs get all <fs>`: they
     are registered *visible* (`zfs_prop.c:578/611`, not via
     `zprop_register_hidden`) but have no value on this dataset, so the
     fetch-fail-skip drops them.
   - `zprop_collect_property` (`libzfs_util.c:1600`) → table mode:
     `zprop_print_one_property` (`libzfs_util.c:1520`); JSON mode:
     `zprop_nvlist_one_property`.
6. `zprop_print_one_property` renders each selected column as
   `printf("%-*s  ", cbp->cb_colwidths[col], str)` (last column unpadded;
   `-H`/scripted → `printf("%s\t", str)`) — `libzfs_util.c:1606-1612`.

**The shape to match:** a per-dataset, per-property fetch-and-render with a
fetch-fail-skip for `all`, a type filter, a source filter, and a fixed
`NAME PROPERTY VALUE SOURCE` column layout. OX's `get.rs` + engine
`get_properties_impl` follow the same shape (D3, D5).

### 0b. `zfs set` / `zfs inherit` — the mutating surface

`zfs_do_set` (`cmd/zfs/zfs_main.c:4535`) → per dataset:

1. `zfs_prop_set(zhp, propname, propval)` (`lib/libzfs/libzfs_dataset.c:1708`)
   → `zfs_prop_set_list` (`:1737`) → `zfs_prop_set_list_flags` (`:1749`),
   which validates the prop/value and opens the dataset.
2. The actual mutation is a synctask: `zcp_synctask_set_prop`
   (`module/zfs/zcp_synctask.c:505`) dispatches to
   `zcp_set_prop_check` (`module/zfs/zcp_set.c:56`) / `zcp_set_prop_sync`
   (`zcp_set.c:87`) — the check phase validates (type, value, budget), the
   sync phase applies.
3. The sync phase funnels into `dsl_prop_set_sync_impl`
   (`module/zfs/dsl_dataset.c:4507`; `refreservation` at `:4605`) — the
   per-prop default/inherit/delta semantics, the **bonus rewrite**, the dir
   used-deltas, and the MOS record, all inside the pool's txg sync.

`zfs inherit` (`zfs_main.c`, `inherit_cb`) → `zfs_prop_inherit` → the
`zcp` inherit synctask → `dsl_prop_set_impl` `ZPROP_SRC_INHERITED`
(`dsl_prop.c:721`): clear the local value, and — only when the dataset has
received properties — install the explicit-inherit marker so the received
fallback is blocked.

**The shape to match:** check/sync split per dataset, then a single pool sync
commit that rewrites the bonus + dir used-deltas + MOS. OX mirrors this with a
`sync_task` (check phase + sync phase) followed by `commit()` →
`Spa::sync` (D2, D4).

### 0c. The `zfs get` column-width rule (the D1 quirk, fully traced)

The VALUE column width is **not** simply "the longest value". It is inflated
by the **longest property name** (column name):

- **Width init + per-property max.** `zprop_print_headers`
  (`lib/libzfs/libzfs_util.c:1293`) seeds each column width from the header
  string (`NAME`/`PROPERTY`/`VALUE`/`RECEIVED`/`SOURCE` lengths), then walks
  the proplist: the **PROPERTY** column = max over all property **names**;
  the **VALUE** column = max over all properties of `pl_width`
  (`libzfs_util.c:1355-1360`, the leading `name` placeholder skipped).
- **`pl_width` per property.** Set in the expand callback
  `zprop_expand_list_cb` (`libzfs_util.c:2053`) as
  `zprop_width(prop, &pl_fixed, type)`, then grown in
  `zfs_expand_proplist` (`libzfs_dataset.c:4751-4782`) to
  `max(pl_width, strlen(value))` — so a property's width is at least its
  value length *and* at least its `zprop_width` floor.
- **`zprop_width`** (`module/zcommon/zprop_common.c:434`): starts at
  `ret = strlen(pd->pd_colname)` (the property's **column name** = its
  name, e.g. `defaultprojectobjquota`), then for `PROP_TYPE_NUMBER` floors it
  at 5, and for INDEX types takes the longest index-table name. So every
  property carries a width floor of at least its own name length.

**The rule (confirmed):** C's VALUE column width = `max over properties of
max(column_name_len, type_min, value_len)`. The VALUE column is therefore
inflated by the **longest property NAME**, not just the longest value. C's own
source comment acknowledges it (`libzfs_util.c:1348-1354`):
*"Note that the 'VALUE' column can be oversized, if the name of the property
is much longer than any values we find."*

**Measured (the O9 capture, both `ctest2`, 81 property rows):**

| | NAME@ | PROPERTY@ | VALUE@ | SOURCE@ | VALUE width |
|---|---|---|---|---|---|
| **C** (`zfs get all`) | 0 | 8 | 32 | **56** | **22** (= `defaultprojectobjquota`) |
| **OX** (`ofs get all`) | 0 | 8 | 32 | **53** | **19** (= longest value, the 19-digit `guid`) |

NAME@0, PROPERTY@8, VALUE@32 are **byte-identical**; only the VALUE width
differs (3 chars), which shifts the SOURCE column. The driver on the C side is
the longest property **name** `defaultprojectobjquota` (22); on the OX side it
is the longest **value** (the `guid` `4650068827262701405`, 19). See D1.

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| registry | `crates/oxidefs-zfs/src/dsl/prop.rs:218` `KNOWN_PROPS` | **85 entries** (test `registry_covers_the_standard_set` asserts `len()==85`), first `type`, last `defaultprojectobjquota`; each `prop(name, kind, default, readonly, inheritable, types, hidden)` (`:177`). **`hidden=true`: 2** (`origin`, `receive_resume_token`). Type bits: `volsize` = `SNAP\|VOL`, `volblocksize` = `VOL` (neither carries the `FS` bit). For a **filesystem** dataset, `all` = 85 − 2 hidden − 2 no-`FS` = **81** (matches C's 81) |
| get (all expansion) | `crates/oxidefs-server/src/engine.rs:2164-2196` `get_properties_impl` | `all` → `KNOWN_PROPS.filter(!d.hidden && (d.types & type_bit) != 0)` in registry order (`type_bit` by dataset `prop_type`), then appends chain-visible user props (target first, first occurrence wins). Per-row value/source via `prop_chain` |
| get (value resolve) | `prop.rs:1308` `get_all` | per property: stored `<name>` record → else `<name>$inherit` → `desc.default`/`Default`; else `<name>$recvd`; else default. (The engine `prop_chain` is the authoritative resolver the bar exercises) |
| get CLI | `commands/ofs/src/get_set/get.rs:54` `run`, `:305` `parse_prop_list`, `:366` `render_table`, `:415` `cell_value` | full C `zfs get` option surface (`-r`/`-d`/`-H`/`-p`/`-j`/`--json-int`/`-o`/`-t`/`-s`, C validation order); `all` reduces to the one token `all` the engine expands; table = each non-last column left-justified to `widths[i] = max(header_title, max cell_value.len())` — **value-driven only, no type/name-aware floor** (contrast C §0c) |
| set surface | `engine.rs:1318`/`:1834` `set_property`, `:1340`/`:1855` `set_reservation`, `:1373`/`:1887` `inherit_property` | `set_property` → `prop_set(dsl_mut, dsobj, prop, value, txg).and_then(commit())` (`:1845`) — the sync-task mutation **then a full pool sync**; `set_reservation`/`set_refreservation` the same shape; `inherit_property` → `prop_inherit`/`prop_inherit_received` |
| set (DSL) | `prop.rs:1620` `prop_set`, `:1669` `prop_inherit`, `:1708` `prop_inherit_received`, `:1758` `prop_set_reservation`, `:1854` `prop_set_refreservation` | a `sync_task`: check phase (`dataset exists` + `validate_set`/`validate_inherit`), sync phase (`props.set(&name, value)` + **`pool.write_prop_zap(dsobj, name, source, value, txg)`** — `dsl/pool.rs:3790`, C `dsl_prop_set_sync_impl`'s ZAP half, the persistence seam (D4) — then **`pool.write_dataset(dsobj, txg)`**) — the `write_dataset` triggers the full pool sync where the D2 crash fired (fixed by Fix A′) |
| set CLI | `commands/ofs/src/get_set/set.rs:200` `run` | `ofs set <prop>=<value> <dataset>` (property **first**, not dataset first); resolves the value, gates `quota`, calls `pool.set_property(...)`; `set_error` maps the engine error to C's `cannot set` wording + exit code |
| inherit CLI | `commands/ofs/src/get_set/inherit.rs` | `zfs inherit [-S] <prop> <ds>` byte-pinned to C |

**Empirically established (prior ops):** O1 (pool-dir / bonus field set
byte-identical to C), O5/O6/O7 (C and OX read each other's bonus + props). So
the **read** of property state is proven both ways. The unexercised surfaces
for O9 are the **`all`-render parity** (L5 — the width rule) and the
**set-on-OX** mutation+commit (L2). The L5 surface is green (modulo D1); the
L2 surface panics in the A→B direction (D2).

## 2. DELTA clusters (D1–D5)

### D1 — VALUE-column width  ⚠️ RENDERING (do-not-chase, 99.06)
C's VALUE column width = `max over properties of max(column_name_len,
type_min, value_len)` (§0c) — inflated by the longest property **NAME**
(`defaultprojectobjquota`, 22) via `zprop_width`
(`zprop_common.c:434`, `ret = strlen(pd->pd_colname)`, NUMBER floor 5, INDEX =
longest index-table name). OX's VALUE width = `max(header_title, max
cell_value.len())` (`get.rs:366-412`, `render_table`) — driven only by the
longest **VALUE** (the 19-digit `guid`). Result: **C VALUE width 22 (SOURCE@56)
vs OX VALUE width 19 (SOURCE@53)**; NAME@0 / PROPERTY@8 / VALUE@32 are
byte-identical, and **0 of 81 property rows differ semantically** (name /
value / source / order all byte-identical — verified field-by-field,
whitespace-insensitive).
**CLASSIFY as benign RENDERING — do-not-chase (99.06).** An exact match would
require replicating C's type-aware `zprop_width` (including its index-table max
names) that OX does not model, and a *partial* fix (e.g. just maxing on the
property name) would be a misleading, worse choice: it would match this pool
while still diverging on a pool whose longest *value* beats the longest *name*,
and it would contradict OX's value-driven model. Consistent with O7's
"COSMETIC" precedent and the 99.06 philosophy.

### D2 — set-on-OX A→B CRASH  ✅ FIXED (Fix A′) — was 🔴 CRASH (report; do-not-blind-fix)
**Repro (A→B, historical — pre-fix):** `ofs set atime=off o9pool/data` on a **C-imported** pool →
panic **rc=101** at `dmu/dnode.rs:124`
(`debug_assert!(!replicas.is_empty(), "at least one replica offset is required")`
in `arc_write_replicas`). **B→A works:** `ofs set atime=off o9b/data` on an
OX-origin pool → rc=0, read-back `atime = off`, source `local`.

**Crash backtrace (debug build, `RUST_BACKTRACE=1`, pre-fix capture; line numbers refreshed to the current tree):**
```
arc_write_replicas         dmu/dnode.rs:124      <- panic
Dnode::write_regular       dmu/dnode.rs:1617     (the fn is at :1601)
Dnode::sync_block          dmu/dnode.rs:1594     <- the shared tail call; the HOLE branch (:1559-1560) was taken
Objset::write              dmu/objset.rs:299
write_full_blocks          dsl/pool.rs:6775
DslPool::sync_space_maps   dsl/pool.rs:5930      <- the metaslab_array (obj 64) body write
DslPool::sync              dsl/pool.rs:6152
Spa::sync                  spa/mod.rs:1220
SpaPool::sync              spa_engine.rs:748
AnyPool::commit            engine.rs:1914
AnyPool::set_property      engine.rs:1836
ofs::get_set::set::run     commands/ofs/src/get_set/set.rs:200
```

**Root cause (verified — the prior in-place-branch narrative was wrong,
superseded per §3.6):** the crash is the **`metaslab_array` body write**
(the space-map `metaslab_array` object — **obj 64** on the O9 pool, the C
pool config `metaslab_array: 64` in
`scratch/parity/o9/forensics/zdb_obj64_v3.txt`, **not 256**) during the full
pool sync that `ofs set` triggers — **not** the bonus/dataset-write path.
`sync_block` (`dmu/dnode.rs:1502`) takes the **hole branch** (`:1559`,
`prev.is_hole()`): `sb.alloc_block_replicas(lsize, sb.mos_copies())`
(`dmu/space.rs:545`) — **both `mos_copies()` and `alloc_block_replicas` are
in this path** — and the `MetaslabGroup` allocator (lowest free unit first)
hands out **offset 0**, because the decoded C space map left the pool's
**front unit free** (a C-allocated-then-freed front unit — the O9 D2 pool).
`offs = [0, …]` → `write_regular` (`:1601`) → `arc_write_replicas` (`:111`)
drops the zero offsets (`:123`) — OX's `[u64; 3]` replica arrays use offset
0 as the **"no replica" sentinel** — so the replica list is **empty** → the
`debug_assert` (`:124`) fires.

**Release-build impact:** in release, `debug_assert` is stripped, so
`arc_write_replicas` returns `BlkPtr::ZERO` (a hole) with **no I/O and no
allocation** — the `metaslab_array` body block is silently re-written as a
**hole** (silent space-map corruption). It is a real correctness gap; the debug
panic is the safety net.

**Why A→B only:** the B→A path reserves the front unit at creation
(`create_with_config`, `dsl/pool.rs:799` — the first allocation is exactly
unit 0, `debug_assert_eq!(front, 0)`), so on an OX-origin pool the
allocator never hands out offset 0. The A→B import decodes C's space map,
which may leave unit 0 free (the O9 D2 pool) — with no reservation, the
first post-import allocation can be offset 0.

**Fix A′ (in — `c_root_superblock`, the A→B import path,
`dsl/pool.rs:7529-7546`):** after the log-spacemap replay, reserve the front
unit — the A→B half of the invariant `create_with_config` establishes:
```rust
if !group.is_allocated(0) {
    group.alloc(1 << ashift).ok_or(Error::NoSpaceLeft)?;
}
```
so offset 0 stays allocated either way (unit 0 free in the C map → the
alloc claims exactly 0; already claimed → no-op). The `is_allocated(0)`
guard (`MetaslabGroup::is_allocated`, `metaslab/mod.rs:738`) is **not
optional**: `Metaslab::alloc` hands out the **lowest free unit**, so an
*unconditional* alloc on a pool whose own space map already claims unit 0
(the B→A-synced case) grabs the **next** unit and double-charges one,
drifting the group counters against a re-import — that unconditional form
broke **9** A→B space-map round-trip tests (`a_to_b_write_path_frees_and_
destroys_a_dataset` + 8 `spa::tests::vdev_{attach,detach,add,remove,replace,
split,…}` mirror-ops); with the guard the suite is **1272 passed / 0
failed** and L2 stays green (the O9 pool's unit 0 is free, so the alloc
fires there).

**Not a kernel fault:** userspace panic (rc=101); the on-disk pool is intact
(the `set` never completed; C exported cleanly before OX's set was attempted).
The poisoned-image rule is **not** triggered (this is not a `dbuf_write`-class
kernel oops on a shared image — the A→B images are OX's own scratch
`o9pool`, and C never re-imported them after the panic).

### D3 — hidden / type-visible set  ✅ PARITY
C's `zfs get all <fs>` lists **81** properties: the registry minus the
fetch-fail-skipped rows (`origin`, `receive_resume_token` — registered
*visible* at `zfs_prop.c:578/611` but no value on a non-clone / no-receive
dataset, so `get_callback`'s `pl->pl_all → continue` drops them,
`zfs_main.c:2076-2079`) and the volume-only `volsize`/`volblocksize` (type
filter). OX's `KNOWN_PROPS` = **85 entries**; for a filesystem the `all`
expansion (`engine.rs:2164-2196`) filters `!hidden && (types & FS)`, dropping
exactly `origin` + `receive_resume_token` (`hidden=true`) and `volsize` +
`volblocksize` (no `FS` bit) → **81**, in the same registry (C `ZFS_PROP_*`)
order. **81 / 81 rows byte-identical** (name / value / source / order — D1's
only delta is the VALUE *width*, not the row set).
*Note (nuance, clone surface):* the two `origin`-class rows are excluded by
**different mechanisms** — C dynamically skips a failed fetch (so it *would*
show `origin` on a **clone**, where the fetch succeeds), OX statically hides
it (`hidden=true`, never shown). This divergence is only observable on a clone
dataset (the O13 clone/snapshot surface), not on the O9 filesystem bar.

### D4 — set / inherit coverage  ✅ L2 GREEN (2026-10-26)
The code is complete: `set_property` / `set_reservation` /
`set_refreservation` / `inherit_property` (engine) map to
`prop_set` / `prop_set_reservation` / `prop_set_refreservation` /
`prop_inherit` / `prop_inherit_received` (DSL, each a check+sync
`sync_task`), matching C's check/sync split (§0b) — with the sync phase now
carrying **both** halves C writes: the in-memory `DslProps` effect **and the
props ZAP** (`DslPool::write_prop_zap`, `dsl/pool.rs:3790`; `PropZapSource`
Local/Inherited/None, `dsl/prop.rs:1590`, mirroring C
`dsl_prop_set_sync_impl`'s `zprop_source_t`, `module/zfs/dsl_prop.c:723`),
then `write_dataset` → `commit`.

**The L2 persistence gap (found after the crash fix; now fixed):** with
Fix A′ in, the first A→B `set atime=off o9pool/data` exited **0** but the
change **did not persist** — a fresh `get` still read `on / default`. Root
cause: OX kept property values **only in memory**; the sync phase called
`write_dataset` (bonus-only — the bonus carries only the ZAP id) but
**never wrote the props ZAP** — the only place C stores property values
(head: `dd_props_zapobj`; snapshot: `ds_props_obj`). The fix adds the
per-source ZAP write (C's switch; removals ENOENT-tolerant via
`zap_remove_tolerant`, `dsl/pool.rs:108`): **LOCAL** — drop
`<name>$inherit`, write `<name>` (Int as 8-byte LE `zap.update`; Str as C's
NUL-terminated `zap.update_raw`, `intlen=1, numints=len+1`), drop
`<name>$iuv`; **INHERITED** — drop `<name>` + `<name>$iuv`, and — when the
dataset has received properties — install the explicit-inherit marker
`<name>$inherit` (throwaway 0); **NONE** — drop `<name>` +
`<name>$inherit`.

**`$iuv` / index-table divergence (documented, deferred):** C's two `$iuv`
specials (`snapdir=disabled`, `redundant_metadata=some|none`) ride the
generic branch in the MVP — the `Str` value model has **no index table** to
decode the parked value. The read path tolerates this: `c_props_zap_entry`
(`dsl/pool.rs:7771`) skips phantom `$iuv` records and `c_props_zap_value`
(`:7803`) strips C's NUL terminator (C reads strings as C strings).

**L2 green-bar evidence (2026-10-26, `scratch/parity/o9/setpersist/` — a
fresh copy of the `zdbcopy` pristine C reference):**
1. **A→B set:** `OFS_ROOT=setpersist/oxroot ./target/debug/ofs set
   atime=off o9pool/data` → **rc=0, no panic**.
2. **A→B read-back (fresh process — the L2 bar):** `ofs get atime
   o9pool/data` → **`off / local`** (pre-persistence-fix the same command
   read `on / default` — `set` exit-0 was not proof).
3. **txg advanced:** `ubdump.py` on `setpersist/{a,b}.img` → **585 → 586**.
4. **B→A (OX-origin pool, unchanged):** `ofs set atime=off o9b/data` →
   rc=0, `atime = off`, source `local`.
5. **No regressions:** `cargo test -p oxidefs-zfs --lib` → **1272 passed /
   0 failed**.

**O9 D4 is closed:** the L2 set-parity gate is met in both directions.

### D5 — JSON output (`-j` / `--json-int`)  ✅ PARITY
C's `-j` renders via `zprop_nvlist_one_property` (`libzfs_util.c`) into the
`zfs_json_schema` document (`output_version` + a `datasets` object keyed by
name). OX's `render_json` (`get.rs:427`) hand-builds the same C key order
(`serde_json`'s `Map` sorts keys; `preserve_order` is off, so the order is
built by hand). JSON is **width-independent** (no column padding), so D1 does
not apply — the property *set* and *values* are identical, hence the JSON
documents are parity (the row set is the same 81, D3).

## 3. Corrections to prior pins (this session)

1. **The D2 crash is the `metaslab_array` body write, not the bonus /
   dataset-write path** (the body-write half is confirmed; the branch
   pinning below is superseded by item 6). The prior session described it as the
   "bonus/dataset-write path". The verified backtrace shows
   `DslPool::sync_space_maps` (`dsl/pool.rs:5865`) → `write_full_blocks`
   (`:6655`) → `Objset::write` → `sync_block` → `write_regular` →
   `arc_write_replicas` — the **space-map / `metaslab_array` body** write
   (`dsl/pool.rs:5844-5875`) during the full pool sync, *not* the dataset bonus
   rewrite.
2. **`mos_copies()==0` is NOT the cause (disproved)** (the `mos_copies()==0`
   part stands; the "in-place branch / not in this path" pinning is
   superseded by item 6 — `mos_copies()` *is* in the verified path, as the
   replica count). The prior session's
   hypothesis (`mos_copies()==0` → `alloc_block_replicas` → `[0,0,0]`) is
   wrong on two counts: (a) `mos_copies` is always ≥ 1 — `new` (`dmu/space.rs:386`)
   = 1, `deserialize` (`dmu/space.rs:813`) = 1, `set_mos_copies` clamps
   `1..=3` (`dmu/space.rs:530`) — and (b) the backtrace shows the **in-place
   reuse** branch (`dmu/dnode.rs:1583-1592`), which never calls
   `alloc_block_replicas` (that is the *allocation* branch, `:1555/1560/1572`).
   The empty replica list comes from copying an all-zero-offset DVA slot, not
   from a zero replica count.
3. **The hidden count is 2, not 4.** A naive regex over `KNOWN_PROPS` failed to
   match the `prop(...)` block format and reported 0 hidden. Reading
   `prop.rs:218` directly: **`hidden=true` is exactly 2** (`origin`,
   `receive_resume_token`). The "4 not shown on a filesystem" is 2 hidden +
   2 type-excluded (`volsize` = `SNAP|VOL`, `volblocksize` = `VOL`), not 4
   hidden.
4. **The OX `all`-exclusion is static; C's is dynamic.** OX filters
   `!hidden && (types & type_bit)` at expansion (`engine.rs:2164-2196`); C
   registers `origin`/`receive_resume_token` as *visible* and drops them per
   dataset when the value fetch fails (`get_callback`, `zfs_main.c:2076-2079`).
   Both yield 81 rows on the O9 filesystem bar; they diverge only on a clone
   (D3 note).
5. **Fork line anchors used in this doc** (all from the Klaras/Delphix fork
   under `/home/alexander/zfs`, not the nested vanilla tree): `zfs_do_get`
   `zfs_main.c:2180` (`get_callback` `:2039`, the `pl_all` fetch-fail-skip
   `:2076-2079`, the `fake_name` prepend `:2407-2412`); `zfs_prop_set`
   `libzfs_dataset.c:1708` (`zfs_prop_set_list` `:1737`, `zfs_prop_set_list_flags`
   `:1749`, `zfs_expand_proplist` `:4705`, `pl_width` max `:4751-4782`);
   `zprop_width` `module/zcommon/zprop_common.c:434`;
   `zprop_iter_common` (the `pd_visible` filter) `zprop_common.c:204`;
   `zprop_print_headers` `libzfs_util.c:1293` (the "VALUE oversized" comment
   `:1348-1354`), `zprop_print_one_property` `libzfs_util.c:1520` (the
   `printf("%-*s  ")` `:1606-1612`), `zprop_collect_property` `:1600`;
   `zfs_do_set` `zfs_main.c:4535`; `zcp_synctask_set_prop`
   `zcp_synctask.c:505`; `zcp_set_prop_check` / `zcp_set_prop_sync`
   `zcp_set.c:56` / `:87`; `dsl_prop_set_sync_impl` `dsl_dataset.c:4507`
   (`refreservation` `:4605`); `zfs_prop_visible` / `zprop_register_hidden`
   `zfs_prop.c` (`origin` `:578`, `receive_resume_token` `:611`). **Note:** the
   `zcp_*` synctask files are in `module/zfs/`, not `lib/libzfs/`.
6. **S7 (2026-10-26): the in-place-branch narrative (items 1–2) is itself
   wrong — superseded.** The backtrace frame `Dnode::sync_block
   dmu/dnode.rs:1594` is the **shared tail** `write_regular` call, common to
   every branch — it does not identify the branch. The verified path is the
   **hole branch** (`dmu/dnode.rs:1559`, `prev.is_hole()`):
   `alloc_block_replicas` (`dmu/space.rs:545`, with `mos_copies()` as the
   replica count — **in the path**, contra item 2) hands out **offset 0**
   (the front unit is free in the decoded C space map — the O9 D2 pool) →
   `arc_write_replicas` drops the zero sentinel → empty replica list → the
   `debug_assert` (`:124`). The `metaslab_array` object is **obj 64** (C
   pool config, `scratch/parity/o9/forensics/zdb_obj64_v3.txt`), **not 256**.
   The C oracle for the ZAP write is `dsl_prop_set_sync_impl` at
   **`module/zfs/dsl_prop.c:723`** in this fork (item 5's
   `dsl_dataset.c:4507` pin is from a different tree). Fixed by **Fix A′**
   (front-unit reservation in the A→B import, `dsl/pool.rs:7529-7546`,
   `is_allocated(0)`-guarded — D2) and the **props-ZAP persistence write**
   (`DslPool::write_prop_zap`, `dsl/pool.rs:3790` — D4); L2 is green in
   both directions (fresh-process read-back `off / local`; 1272/0 unit
   suite).

## 4. Close order — Phase 2 (the property round-trip) — L5 ✅ PASSED / L2 ✅ PASSED (2026-10-26)

**Two surfaces.** The **L5 get-parity** surface (C `zfs get all` vs OX
`ofs get all` on the same dataset) is the green bar and **PASSED** (modulo the
D1 width quirk, which is accepted-class). The **L2 set-on-OX** surface
(A→B: OX `ofs set` on a C-imported pool) is the second gate and is now
**PASSED in both directions** — after the D2 crash fix (Fix A′) and the
props-ZAP persistence fix (D4).

### L5 — get-parity surface — ✅ PASSED

- **Cells:** C control pool `ctest2` at `scratch/parity/c/` (live, **never
  exported/disturbed** — read-only `zfs get`); OX read via the debug `ofs`
  binary. Captures: `scratch/parity/o9/c_get.txt` (C),
  `scratch/parity/o9/ox_get.txt` (OX) — both 82 lines (1 header + 81 rows),
  both `ctest2`.
- **Result (2026-10-25):** ✅ PASSED.
  1. **Row set:** 81 / 81 property rows present on both sides; the same 81
     names in the same registry (C `ZFS_PROP_*`) order; `origin` /
     `receive_resume_token` / `volsize` / `volblocksize` absent from both
     (D3).
  2. **Values + sources:** 0 of 81 rows differ semantically (name / value /
     source — verified field-by-field, whitespace-insensitive).
  3. **Column geometry:** NAME@0, PROPERTY@8, VALUE@32 byte-identical; only
     the VALUE **width** differs — C 22 (SOURCE@56) vs OX 19 (SOURCE@53) — the
     D1 width quirk (⚠️ RENDERING, do-not-chase).
  4. **JSON:** `-j` documents are width-independent and carry the same 81
     properties / values (D5).

**Likely-failure candidates (to watch) — NONE FIRED:** (a) a missing or
extra property row vs C — did not fire (81/81); (b) a value or source
mismatch — did not fire (0/81); (c) an ordering divergence — did not fire
(same registry order); (d) a `hidden`/`type` mis-filter — did not fire
(both drop the same 4).

### L2 — set-on-OX surface — ✅ PASSED (A→B and B→A)

- **Cells:** A→B — green-bar cell `scratch/parity/o9/setpersist/` (a fresh
  copy of the `zdbcopy` pristine C reference pool `o9pool`, OX registry
  `setpersist/oxroot`), images `setpersist/a.img` / `setpersist/b.img`; the
  original crash cell is `scratch/parity/o9/l2/` (repro artifacts
  `scratch/parity/o9/repro/set_out.txt` (panic line) + `set_bt.txt`
  (backtrace)). B→A — `scratch/parity/o9/l2b/` (OX-origin pool `o9b`).
- **Result (2026-10-25, pre-fix — historical):**
  1. **B→A (OX-origin pool):** ✅ `ofs set atime=off o9b/data` → **rc=0**;
     read-back `atime = off`, source `local`.
  2. **A→B (C-imported pool):** 🔴 `ofs set atime=off o9pool/data` → **rc=101**
     panic at `dmu/dnode.rs:124` ("at least one replica offset is required"),
     backtrace in D2. **The set does not commit; the pool on disk is intact**
     (the panic is a userspace safety net, not a kernel fault).
- **Result (2026-10-26, after Fix A′ + the props-ZAP persistence fix):**
  1. **A→B set:** `OFS_ROOT=setpersist/oxroot ./target/debug/ofs set
     atime=off o9pool/data` → **rc=0, no panic**.
  2. **A→B read-back (fresh process — the L2 bar):** `ofs get atime
     o9pool/data` → **`off / local`** (pre-persistence-fix the same command
     read `on / default` — `set` exit-0 was not proof of the fix).
  3. **txg advanced:** `ubdump.py` on `setpersist/{a,b}.img` → **585 → 586**.
  4. **B→A (unchanged):** `ofs set atime=off o9b/data` → rc=0, `atime = off`,
     source `local`.
  5. **No regressions:** `cargo test -p oxidefs-zfs --lib` → **1272 passed /
     0 failed** (the 9 A→B space-map round-trip tests green under the
     `is_allocated(0)` guard, D2).
- **Verdict:** the L2 set-parity gate is **green** in both directions. The
  D2 defect (crash) is fixed by Fix A′ (D2); the persistence gap the crash
  fix exposed (in-memory-only prop state) is fixed by the props-ZAP write
  (D4). **O9 is fully green.**

## 5. Status roll-up

| cluster | status |
|---------|--------|
| D1 VALUE-column width | ⚠️ RENDERING — C `max(colname, type_min, value)` (`zprop_common.c:434` + `libzfs_util.c:1293/1348`) inflates by longest property **name** (22) vs OX value-driven 19 (`get.rs:366`); NAME/PROPERTY/VALUE@ identical, 0/81 rows differ semantically — do-not-chase (99.06) |
| D2 set-on-OX A→B crash | ✅ FIXED (Fix A′) — the A→B import now reserves the pool's front unit (asize 0, the "no-replica" sentinel) so the allocator never hands it out (`dsl/pool.rs:7529-7546`, `is_allocated(0)`-guarded); the crash was the hole-branch `alloc_block_replicas` (`dmu/dnode.rs:1559-1560`) returning offset 0 → empty replica list → `debug_assert` (`:124`); B→A reserved it at creation (`:799`) all along |
| D3 hidden / type-visible set | ✅ PARITY — C 81 rows (fetch-fail-skip + type filter) == OX 81 (85 − 2 `hidden` − 2 no-`FS`); same names / values / sources / order; clone-only `origin`-show divergence noted (O13 surface) |
| D4 set / inherit coverage | ✅ L2 GREEN — code-complete + the props-ZAP half (`DslPool::write_prop_zap` `dsl/pool.rs:3790`, C `dsl_prop.c:723`) wired into all five sync phases (`dsl/prop.rs:1620/1669/1708/1758/1854`); A→B fresh-process read-back `off / local`, txg 585→586; B→A ✅; 1272/0 unit suite; `$iuv`/index-table decode is a documented deferred divergence |
| D5 JSON output | ✅ PARITY — `-j` width-independent, same 81 properties / values (C `zprop_nvlist_one_property` vs OX `render_json` `get.rs:427`) |

**O9: Phase 1 oracle extraction + Phase 2 green bar complete (L5 2026-10-25,
L2 2026-10-26).**
§0–§3 pin C's authoritative property get/set path and map OX's surface,
code-verified. The **L5 get-parity surface is ✅ green**: 81/81 property rows
byte-identical in name / value / source / order between C and OX, the single
delta being the VALUE-column width (D1, accepted-class RENDERING, 99.06). The
**L2 set-on-OX surface is ✅ green in both directions**: the A→B crash (D2) is
fixed by **Fix A′** (the A→B import reserves the pool's front unit — the
offset-0 "no-replica" sentinel — closing the hole-branch
`alloc_block_replicas` → offset-0 → empty-replica-list panic), and the
persistence gap the crash fix exposed (in-memory-only prop state — `set`
exit-0 while `get` read the default) is fixed by the **props-ZAP write**
(`DslPool::write_prop_zap`, D4); the green bar is a **fresh-process** read-back
of `off / local` on the A→B pool (txg 585→586). D3/D5 are ✅ PARITY; D4 is ✅
green. The prior in-place-branch / `mos_copies()==0` / "bonus-write-path"
narratives are **superseded** by the verified hole-branch +
allocation-path mechanism (§3.6). **O9 GREEN (L5 ✅ / L2 ✅).**
