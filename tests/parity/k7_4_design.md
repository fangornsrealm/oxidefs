# K7-4 Design Note — per-top metaslab groups + DVA-vdev routing

**Status:** Phase 1 done (2026-10-31) — `SpaSpace` (per-top `MetaslabGroup` map)
+ DVA-vdev threading through the alloc/free API; a single-top pool is a
one-group space (vdev 0) exactly as before. Verified: all unit tests green
(1312), `w1s1` E2E export rc=0, ox2z C re-import ONLINE with byte-identical
C-written payload; multi-top `w1proof` export still degrades cleanly (rc=1,
`Error::Corrupt` — a DVA naming a top the one-group model does not model)
until phase 3 (multi-top import) + phase 4 (cross-top alloc/free/sync).
Preceded by the E1 panic guard
(2026-10-31: the free path is fallible; multi-top `opool export` fails cleanly
instead of panicking; single-top stays green).

**What this unlocks:** R1 (z2ox multi-top read-back `Error::Corrupt`) and E1
(z2ox multi-top export → C re-import), both currently blocked on the
single-address-space model. It also completes the other half of the K7-4 label:
making a `zpool add`'d top allocatable.

---

## 1. Target model (C, verified in source)

Per top-level vdev (mirror / RAID-Z / leaf child of the root):

| C concept | C source | Behavior |
|---|---|---|
| per-top address space | `vdev_metaslab_init` `vdev.c:1636` | `newc = vdev_asize >> ms_shift` metaslabs tiling `[0, vdev_asize)` |
| per-top metaslabs | `metaslab_init` `metaslab.c:2955` | `ms_start = id << ms_shift`, `ms_size = 1 << ms_shift` |
| per-top space maps | `metaslab_array` label property | distinct MOS objects **per top** (w1proof: top A = 256, top B = 65), both in the same MOS |
| DVA at alloc | `DVA_SET_VDEV(&dva[d], vd->vdev_id)` `metaslab.c:5530, 5719` | DVA carries the **owning top's `vdev_id`** + offset within that top |
| vdev id meaning | `vdev_lookup_top` `vdev.c:517`; invariant at `spa.c:9189` | top's `vdev_id` == its **0-based child index in the root** (`rvd->vdev_child[vdev]`); leaves inherit their top's id |
| alloc routing | `metaslab_alloc_dva_range` `metaslab.c:5437+` | a class (`mc`) spans one group per top; `mca_rotor` (`metaslab.c:447, 696`) cycles the group; per-group metaslab pick; DVA stamped with the chosen top's id |
| free routing | `metaslab_free_dva` `metaslab.c:5865` | `vdev = DVA_GET_VDEV(dva)` → `vdev_lookup_top(spa, vdev)` → `metaslab_free_impl(vd, offset, size)` |
| read/write routing | `vdev_lookup(spa, dva_vdev)` (`spa.c`) | the DVA's vdev selects the top whose I/O path services the block |

Consequences:

- The pool's allocatable space = **sum of the tops'** allocatable space (C has
  no single pool-wide address space).
- MOS blocks are **distributed across all tops** (w1proof ground truth, `zdb`:
  top A 5.47M used, top B 2.70M used).
- DVA vdev ids are stable only relative to the root's child order; C keeps
  `vdev_id == child index` (`vdev_compact_children` `vdev.c:684` renumbers
  on remove). **OX must keep the root's child order identical to C's config
  order**, or DVAs map to the wrong top.

## 2. Current OX model (single address space)

| OX fact | Location |
|---|---|
| one `MetaslabGroup` per pool, `vd: None` | `metaslab/mod.rs:137` |
| group decoded from the **first** top's `metaslab_array` only | `spa/import.rs:272-278`; `dsl/pool/croot.rs:541-598` |
| single group handle on the superblock | `DmuSuperblock::c_space` `dmu/space.rs:305` |
| alloc: `group.alloc(asize)` — first metaslab with enough space | `dmu/space.rs:435-443`; `metaslab/mod.rs:682` |
| free: `free_block(offset, size)` → `group.free` (now fallible, E1 guard) | `dmu/space.rs:461-469` |
| replicas: `alloc_block_replicas` / `free_block_replicas(&[u64; 3])` — **offsets only, no vdev** | `dmu/space.rs:556, 575` |
| read: replica loop uses `dva.offset` only, one pool-wide executor | `arc/mod.rs:768-772` |
| per-top executors already exist (`PoolExecutor` mirror / `LegExecutor` / `RaidzExecutor`), but only **one** is built (first data top) | `spa/build.rs:44-58`; `io/executor.rs`; `DslExecutor` `dsl/pool.rs:113` |
| DVA decode primitive exists, 24-bit vdev in word0 bits 32-55 (= C `GETBITS(word0, 32, 24)`), **never used** | `io/blkptr.rs:79` (`SPA_VDEVBITS = 24`) |
| vdev table: flat pre-order, index 0 = root, tops at indices 1..n; `Vdev` already carries `ms_array` / `ms_shift` / `noalloc` (W1) | `spa/mod.rs:134-135` |
| import orders tops with id 0 leading | `spa/import.rs:335-338` |
| pool address space = smallest leaf − labels (i.e. **one** top) | `data_region_size_of` `spa/build.rs:24-31`; `Spa::data_region_size` `spa/mod.rs:169` |
| OX stamps DVA `vdev = 0` on alloc (correct for single-top: one top = root child 0) | `spa/vdev.rs:15-27` (K7-4 MVP-scope doc) |

## 3. Divergences (what is missing)

| # | C | OX today | Gap |
|---|---|---|---|
| 1 | per-top `MetaslabGroup` | one group, `vd = None` | model |
| 2 | free routed by `DVA_GET_VDEV` | `free(offset)` only | free path carries no vdev |
| 3 | read routed by `dva_vdev` | `dva.offset` only | read path ignores vdev |
| 4 | class rotor across groups | single-group first-fit | no cross-top alloc policy |
| 5 | per-top `metaslab_array` decoded at import | first top's array only | import sees one space map |
| 6 | pool space = Σ tops | min leaf (one top) | address-space size |
| 7 | DVA stamped with chosen top's id | always 0 | fine for 1 top, wrong for N |
| 8 | `zpool add`'d top is allocatable | config/identity only | K7-4's own op |

## 4. Design

### 4.1 Data model

- New **`SpaSpace`** holder (in `dmu` or `spa`):
  `BTreeMap<u64 /* top vdev id = root child index */, Arc<MetaslabGroup>>`,
  each group constructed with `vd = Some(id)`, plus the class-rotor state
  (`mca_rotor` equivalent — an index into the ordered group list).
- `DmuSuperblock::c_space: Option<Arc<SpaSpace>>` (replaces the single group);
  the legacy `DmuSpace` bump allocator path is unchanged.
per-top executors: `BTreeMap<u64, Arc<dyn ZioExecutor>>` built per top
  (`dsl_executor` already takes `top_idx` — call it once **per** top instead
  of once for the pool).
- `Spa::data_region_size` becomes the **sum** of the tops' allocatable sizes
  (ARC target + `DmuSpace` bounds follow); per-top sizes stay in the vdev
  table. Audit every consumer of `data_region_size` for single-top assumptions.

### 4.2 DVA threading (the invasive part)

- Free path carries the DVA:
  `free_block(vdev, offset, size)`, `free_block_replicas(dvas: &[(u64, u64); 3], size)`.
  Call sites: `dmu/dnode/commit.rs` (`sync_block`), `dmu/objset.rs`
  (`free_object*` / `free_range`), `dsl/deadlist.rs`, `zil/claim.rs` /
  `zil/commit.rs` / `zil/replay.rs`, `dsl/pool/create.rs`, `dsl/pool/destroy.rs`.
  Most sites already hold the full `BlkPtr` — pass `bp.blk_dva` through instead
  of extracting `dva[0].offset`.
- Alloc path returns full DVAs: `alloc_block_replicas` returns
  `[(u64 /*vdev*/, u64 /*offset*/); 3]`; the write path stamps them into the
  blkptr (C `metaslab.c:5530`). For a single-top pool this is
  **byte-identical** to today (`vdev = 0`).

### 4.3 Routing rules (mirror C exactly)

- Free / read / write: `group = space.groups.get(&dva.vdev())` →
  `None` = `Error::Corrupt` (a DVA naming a top this pool does not have).
  **No cross-top fallback** — the fallback is exactly the bug being fixed.
- Alloc: rotor across groups (C `metaslab.c:5500-5530`), then the existing
  per-group metaslab pick, then the existing per-metaslab range pick.
- OX table index of the top named by DVA id `n` is `vdevs[n + 1]` (root is
  index 0) — an off-by-one trap.

### 4.4 Import (multi-top)

- For **every** top whose label carries `metaslab_array != 0` (w1proof: A=256,
  B=65): decode that array (both are MOS objects in the same MOS) into that
  top's own group, with geometry from that top's own label (`asize`,
  `ms_shift`).
- Top with `metaslab_array == 0` / `noalloc` (OX-added, W1 non-allocating
  shape): no space map; all-free group or absent, per C
  `vdev_metaslab_create` semantics.
- Top vdev id = child index in config order (C invariant `spa.c:9189`).
  OX import already sorts tops with id 0 leading (`spa/import.rs:335-338`) —
  verify the `id` values in C configs are exactly the child indices before
  relying on them.

### 4.5 Export / re-emission

- `dsl.sync` writes **per-group** space maps: each top's `metaslab_array`
  object gets that top's metaslab objects (W1 already emits per-top array
  object ids in the config; the sync side must write both arrays' maps).
- Frees route by DVA → the w1proof export's top-B frees hit top B's group,
  which has them allocated → `dsl.sync` completes (E1 resolved).
- OX-allocated blocks are stamped with the chosen top's id → C re-import
  routes them to the right top (the ox2z multi-top direction).

### 4.6 What this fixes

- **R1**: top-B DVAs read via top B's executor → checksums pass.
- **E1**: top-B frees hit top B's group → export completes → C re-import.
- **K7-4 `vdev_add`**: a new top gets a fresh all-free group and enters the
  rotor — the top becomes allocatable.

## 5. Incremental plan (single-top green at every gate)

| Phase | Work | Exit criteria |
|---|---|---|
| 0 (done 2026-10-31) | fallible free path; E1 clean error | `cargo test -p oxidefs-zfs` green; `w1s1` export rc=0; `w1proof` export rc=1 clean |
| 1 (done 2026-10-31) | `SpaSpace` map + DVA threading through alloc/free; single-top = map of 1, vdev 0 stamped as today | all unit tests; `w1s1` E2E export; ox2z single-top C import clean — ✅ all verified (1312 tests green; w1s1 import/export rc=0; C import ONLINE, payload md5 identical) |
| 2 | read-path routing: per-top executor map + `dva.vdev()` select in `ArcCache::read` | R1 A/B isolation: 1-top write A, `zpool add` top, write B, export → OX import → **both** A and B read back byte-identical |
| 3 | multi-top import: decode **all** tops' arrays | `w1proof` import sees 8.17M used total; both space maps decoded (5.47M / 2.70M); top-A reads unchanged |
| 4 | cross-top alloc rotor + free routing + per-group space-map sync | `w1proof` export rc=0 (E1 fixed); **C re-imports the OX-emitted pool**; `zfs list` + `zdb` clean; OX-written top-B blocks read by C |
| 5 | full bidirectional multi-top | always-on harness multi-top read-back + export cells un-KNOWN-UNMET; scrub parity (K7-5 interplay) |

Phase 1 touches the most call sites but changes no observable behavior on any
existing (single-top) pool — it is the safe refactor that phases 2-4 build on.

## 6. Risks / hazards (carried from the E1/W1 threads)

- **C import wedge:** do not C-import an OX-emitted multi-top pool mid-development
  (the `metaslab_sync` D-state hazard); only the final verified emission in
  phase 4.
- **DVA vdev id semantics:** root **child index** (0-based), not the OX vdev
  table index (`vdevs[n+1]`), not a guid.
- **Order stability:** OX must preserve C's root-child order on import or
  DVAs route to the wrong top.
- **Do not share one space map across tops** (the original W1/V2
  `metaslab_sync` VERIFY wedge).
- **Keep strict free semantics** (`NoSpaceLeft` on unallocated): per-top
  routing makes top-B frees *legal*; a real double-free must still error loud.
- **`data_region_size` semantics change** (min leaf → sum of tops): audit
  ARC target, `DmuSpace` bounds, and any status/property consumers.
- **noalloc tops:** OX-added tops must not get a decoded space map
  (`metaslab_array = 0`); they enter as all-free at first alloc (C
  `vdev_metaslab_create` lazy shape).

## 7. Open questions

1. **Alloc policy fidelity:** C's rotor is a heuristic (fairness/weighting),
   not an on-disk format. For parity, any deterministic per-group pick works;
   do we mirror the rotor exactly or keep OX's simpler first-fit *within* a
   group and round-robin *across* groups? (No correctness consequence; affects
   which top OX's writes land on.)
2. **MOS object id space:** unchanged — one MOS objset across all tops (only
   *block placement* is per-top). Confirm nothing in `dsl/pool/create.rs`
   assumes one address space for object allocation (it does not — object ids
   are orthogonal).
3. **W1b coupling:** per-vdev ZAP stamp for an *added* top (`vdev_zap_top` /
   `vdev_zap_leaf`, `spa.c:9190-9212`) is a separate ZAP path that phase 4's
   ox2z multi-top proof will also touch — sequence after the core routing lands.

## 8. Verification references (from the E1 thread)

- w1proof geometry: 2 tops × 2-leg mirror, 128 MiB legs; top A guid
  `5713034455527065597` (`metaslab_array=256`), top B guid
  `2361062680455927570` (`metaslab_array=65`); `ms_shift=24`, `ashift=9`.
- C usage: top A 5.47M / top B 2.70M used (`zdb -s`); 7 metaslabs per top.
- Failing free (pre-fix): `0x2009000` in metaslab 1 of top A's group — a
  top-B block OX's top-A map does not track.
- Leg images: `/tmp/w1proof/{leg_0,leg_1,leg_add_0,leg_add_1}.img`;
  single-top control `w1s1` at `/tmp/w1s1/{s0,s1}.img`.
- C source of record: `/home/alexander/zfs/module/zfs/` (read-only via
  terminal; not in the project tree).
- **Item 2 (done 2026-11-11, opool add on a RAID-Z pool):** the live add_raidz pool's post-add corruption was a pre-fix-binary artifact (a flat fan-out executor wrote mirror-leg data stamped vdev=0, unroutable under any correct model; C lists it ONLINE at label level). A fresh pool written by the fixed per-top executor (TopRouter) passes the full gate: create raidz1 -> pre-add write -> opool add mirror -> post-add write -> export -> import -> dataset list + both files md5-identical; C imports the same image, reads both files md5-identical, zpool destroy clean (dmesg quiet). Regression gate: vdev_add_on_raidz_pool_post_add_writes_survive_reimport.
