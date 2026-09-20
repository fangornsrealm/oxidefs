# K9 — C-pool-state + metaslab/space-map import & write (zero on-disk disparity)

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7-K9).
> **Prerequisite: K8a green** (`PLAN_K8.md` §2 — the on-disk MOS: `objset_phys_t` +
> ZAPs + `ub_rootbp`). K9 re-lays the **space model** on top of that C-shaped MOS and
> makes the **import** path read C's real pool state; K8a alone is **not** enough (§1).
> **Target reference:** the C ZFS on this host is the **Klaras fork** at
> `/ssd/src/rust/zfs/` (sibling — read via `terminal`, not `read_file`/`grep`). The
> K0–K8 plans call this interop partner "OpenZFS"; below it is **C**.
> **Directions:** **A→B** = C creates → OxideFS imports/uses; **B→A** = OxideFS
> creates → C imports/uses.
> **Hard requirement (user, 2026-09-20):** *"We cannot allow a disparity of the
> on-disk-format between OpenZFS and OxideFS."* Both A→B and B→A must work with **zero
> on-disk divergence** (no double-allocation, no id collision).

**Phase goal / scope**
- Make OxideFS's **space accounting and id allocation** a genuine C-compatible
  **metaslab + per-metaslab space-map** model (replacing the proprietary `DmuSpace`
  bump+free-list + `DmuSuperblock.space`), and make the **import** and **create/sync**
  paths read/write **C's actual pool state**: uberblock `ub_rootbp` → MOS
  `objset_phys_t` → MOS dnode array → **pool-dir ZAP (MOS obj 1)** → special dirs →
  datasets. After K9, a pool's free/allocated space and its object/dataset ids are
  **visible to and consistent with C in both directions**.

---

## 0. Discovery — there is no "C superblock" to port

The task was phrased as "port a C superblock." Investigation (verified against the
Klaras tree) shows that framing is wrong in a way that changes the work:

- **C has no `dmu_superblock_t`.** `grep -rn dmu_superblock_t` over the tree finds
  nothing; the single pool-superblock blob (magic `0x61356572`) **does not exist**.
  Pool state is **distributed** (ZFS 2.x-style): `vdev_label_t.lb_uberblock.ub_rootbp`
  → the MOS `objset_phys_t` (root of the MOS `objset_t`) → the MOS dnode array → the
  **pool-directory ZAP at MOS object 1** (`DMU_POOL_DIRECTORY_OBJECT = 1`,
  `include/sys/dmu.h:382`) keyed by `root_dataset` (`:388`), `free_bpobj` (`:406`),
  `com.delphix:obsolete_bpobj` (`:412`) → the special dirs (MOS/origin/free/leak) →
  datasets. See `dsl_pool.c:190-230` (`dp_meta_rootbp = *spa_get_rootblkptr(spa)`).
- **The space allocator is a metaslab array backed by per-metaslab space-map objects
  in the MOS** — not a single in-pool allocator. Geometry: `ms_count = asize >>
  ms_shift` (`vdev.c:2981`); defaults `zfs_vdev_default_ms_shift=29`,
  `zfs_vdev_default_ms_count=200`, `zfs_vdev_min_ms_count=16` (`vdev.c:90-99`).
  Persisted in the **vdev label config nvlist**: `metaslab_array` / `metaslab_shift`
  (`fs/zfs.h:862-863`), plus `com.klarasystems:vdev_zap_root` /
  `com.delphix:vdev_zap_top` (`fs/zfs.h:983-984`). `metaslab_array` is a **MOS
  object** whose entry `m` is the space-map object id for metaslab `m`. **Space maps
  are created lazily** — a fresh pool may have *zero* space maps; an importer must
  treat the vdev as all-free.
- **"Next object"/"next dataset" is *derived*, not stored.** Object allocation is a
  **dnode-slot free-tree scan** of the dnode array (`dmu_object.c:48+`,
  `dnode_next_offset(..., DNODE_FIND_HOLE, ...)`), not a stored counter. The counters
  OxideFS keeps in `DmuSuperblock` (`next_objset_id`, `objsets[].objects`) have **no
  on-disk counterpart in C** and must be **recomputed** by scanning the MOS dnode
  array at import.

**Consequence:** K9 is not a struct port. It is (a) an **import path** that reads C's
distributed pool state, and (b) a **space-model replacement** — metaslab + space-map —
shared by create, alloc/free, and sync, so OxideFS and C agree on what is allocated
and what the next id is. The "C-superblock" in the task is really the **uberblock +
MOS root + pool-dir ZAP**, most of which OxideFS already reads/writes (K8a); what's
missing is the space model and the A→B read path.

> **Already in place (do not re-build):** a C-shaped `ObjsetPhys` (`dmu/objset.rs`,
> first field `os_meta_dnode`, no `os_magic`/`os_version` — matches Klaras
> `dmu_objset.h:80-95`); a working `open_new_layout` dir-tree reader (`dsl/pool.rs`)
> and `assemble_mos_root` C-MOS writer; matching **label geometry** (4 MiB data start
> — `vdev/label.rs`, `VDEV_BOOT_SIZE=7<<19`); implemented **LZ4 + Fletcher4** codecs
> (the C MOS root is exactly that — §1 data point); and an **unwired, in-memory**
> `metaslab` module (`metaslab/mod.rs`, `METASLAB_REGION_SIZE=256 MiB`). The main new
> work is the **space-map persistence + metaslab rewiring + A→B import + id-by-scan**.

---

## 1. Why K8a alone is not enough (the two gaps, precisely)

**A→B is broken at superblock read, not MOS restore.** `DslPool::open`
(`dsl/pool.rs:834`) calls `read_superblock` (`:2255`) →
`DmuSuperblock::deserialize` — but C **never writes** OxideFS's `DmuSuperblock` (magic
`0x323134554D44584F`, `dmu/space.rs:40`) at pool offset 0 (`SUPERBLOCK_OFFSET=0`,
`space.rs:65`). Deserialization returns `Corrupt`. This is **earlier** than the
`restore_mos_offsets` path the prior handoff hypothesized — that hypothesis is **wrong**;
the failure is the superblock read itself.

**B→A has a latent double-allocation hazard.** OxideFS writes a C-shaped MOS
(`assemble_mos_root`, `dsl/pool.rs:997`) so C *can* import it — but its durable space
lives in `DmuSuperblock.space` (`DmuSpace` bump+free-list, `space.rs:80-90`), which
**C's metaslab cannot see**. C derives free space from the metaslab array + space maps
(absent/zero for an OxideFS pool) → C believes the whole vdev is free → any C write
**collides with OxideFS's allocations**. This violates the hard requirement.

**Live-oracle data point** (`mos_deep.py` on a real C pool, `/tmp/cpool/p.img`): best
uberblock `slot=10 txg=10 ver=5000`; `ub_rootbp`: **level=0, type=11
(`DMU_OT_OBJSET`), checksum=7 (Fletcher4), compress=15 (LZ4)**,
`dva0: vdev=0 off=0x23800 asize=0x200`. So an A→B import must (1) **follow
`ub_rootbp`** (not assume offset 0), (2) **decompress LZ4** and **verify Fletcher4**
on the MOS root, (3) tolerate the root being an `objset_phys_t` block at a
non-trivial offset.

---

## 2. The target on-disk model (verified against the Klaras tree)

Everything OxideFS must match, with C anchors. *(All C paths under
`/ssd/src/rust/zfs/`.)*

| Concern | C layout | Anchor |
|---|---|---|
| Pool state | uberblock `ub_rootbp` → MOS `objset_phys_t` → dnode array → **pool-dir ZAP (MOS obj 1)** `root_dataset`/`free_bpobj`/`com.delphix:obsolete_bpobj` → special dirs → datasets | `dmu.h:382-412`; `dsl_pool.c:190-230` |
| Objset root | `objset_phys_t`: `os_meta_dnode` first, then `os_zil_header`, `os_type`, MACs, dnode phys ×3 — **identical to OxideFS `ObjsetPhys`** | `dmu_objset.h:80-95` |
| Space-map header | `space_map_phys_t { smp_object(u64, b/c), smp_length(u64), smp_alloc(i64), smp_pad[5], smp_histogram[32] }`; `SPACE_MAP_SIZE_V0 = 3·u64` (b/c) | `space_map.h:58-84` |
| Space-map entry | `maptype_t { SM_ALLOC=0, SM_FREE=1 }`; `sme_{type, vdev(u32), offset(u64, units 2^sm_shift), run(u64, ≤2^36)}` + memory-only `sme_txg/sme_sync_pass` | `space_map.h:143-160` |
| Entry bit-pack | **1-word:** `\|0\| offset(47b) \| type(1b) \| run(15b) \|`; **2-word:** word0 `\|11\| pad(2b) \| run(36b) \| vdev(24b) \|`, word1 `\|type(1b) \| offset(63b) \|`; **debug:** `\|10\| act(2b) \| syncpass(10b) \| txg(50b) \|`; 2-word never straddles a block (pad with a debug entry) | `space_map.h:110-140` |
| Metaslab geometry | `ms_count = asize >> ms_shift`; `ms_shift` from `vdev_metaslab_size`; defaults shift=29, count=200, min=16; `sm_shift = vdev_ashift` | `vdev.c:90-99, 2981-3030`; `space_map.c:61` |
| Metaslab persistence | label config `metaslab_array`/`metaslab_shift`; `metaslab_array` = MOS object, entry `m` = space-map obj id for metaslab `m`; **space maps created lazily (fresh pool → zero maps)** | `fs/zfs.h:862-863`; `vdev.c:1691-1703` |
| Id allocation | **derived**: dnode-slot free-tree scan of the dnode array (used dnodes ⇒ used ids) | `dmu_object.c:48+` |
| Label geometry | `VDEV_BOOT_SIZE = 7<<19` (3.5 MiB); data start = 2·256 KiB + 3.5 MiB = **4 MiB** | `vdev_impl.h:549-559` |
| Codec (MOS root) | **LZ4 (compress=15) + Fletcher4 (checksum=7)** — both implemented in OxideFS | `zio.h:95-146` |

> **Correction to the prior handoff:** the `space_map_phys_t` layout above is the
> **standard** OpenZFS space-map header — it is **not** a Klaras-specific deviation,
> it matches upstream OpenZFS. The real OxideFS-vs-C disparity is that OxideFS's
> `DmuSpace` is **not a space map at all** (a bump cursor + first-fit free list) and
> OxideFS's pool has **no `metaslab_array` / per-metaslab space-map objects** today.
> That is the gap K9 closes.

---

## 3. Work items (in order)

Order matters: **A+B** build the model, **C** reads it, **D** fixes ids, **E** writes
it, **F** aligns the region. Each ships with a unit test and an oracle cross-check.

### 3.1 A — Space-map codec (new: `dmu/spacemap.rs`)
- Decode/encode `space_map_phys_t` (§2 header) and the 1-word / 2-word / debug entry
  packing with `SM_ALLOC`/`SM_FREE`; offsets & runs in units of `2^sm_shift`
  (`sm_shift = vdev_ashift`). `SPACE_MAP_SIZE_V0` (24 B) read/write for b/c; maintain
  the 32-bucket histogram on alloc/free.
- Cover: `SM_ALLOC`/`SM_FREE` tags; `sme_vdev` ≤ 2^24-1 / `SM_NO_VDEVID`; 2-word
  no-straddle + debug-entry padding; run/offset bit-field boundaries.
- **Verify:** encode→decode identity unit tests + tag/run/offset edge cases; a
  **golden decode** of a real C space-map object (extract via `mos_deep.py`) matching
  a hand computation.

### 3.2 B — Metaslab layer (extend `metaslab/`)
- Build the real `Metaslab`/`MetaslabGroup` on the 3.1 model: derive geometry from the
  label config `metaslab_shift`/`asize` (`vdev.c:2981-3030`); load the
  `metaslab_array` MOS object (entry `m` → space-map object id) and open each
  metaslab's space map via the 3.1 codec.
- `alloc`/`free` translate to space-map `ALLOC`/`FREE` entries. **Tolerate zero space
  maps** (fresh pool): treat the vdev as all-free and create the space map on first
  allocation (the `metaslab.c` lazy-open contract). Weighted allocation policy is
  optional — MVP "lowest metaslab with space" is acceptable as long as it never
  diverges from C on **what is allocated** (see the §3.6 offset note).
- **Verify:** alloc/free on an empty metaslab → a space-map object with the right
  `ALLOC` entries; re-import sees the same allocation (round-trip, §4).

### 3.3 C — Import path A→B (`spa/mod.rs::import_opts`, `dsl/pool.rs::open`)
- In `DslPool::open` (`dsl/pool.rs:834`), when `read_superblock` (`:2255`)
  fails/absent, **fall back to the C state path**: read the best uberblock's
  `ub_rootbp`, **decompress LZ4 + verify Fletcher4**, read the `objset_phys_t`
  (type 11), load the MOS dnode array, open the **pool-dir ZAP (obj 1)** for
  `root_dataset`, open the special dirs, and walk datasets (reuse
  `open_new_layout`, `dsl/pool.rs:2314`). Load metaslabs/space-maps from the vdev
  config (§3.2). Retire the *required*-superblock assumption; keep the legacy blob
  path only as an optional fallback for old OxideFS pools.
- **Verify:** import a C-created pool (`cpool`-style) → `opool status` **ONLINE**;
  `zfs list` parity; `dd`/`cmp` on a file; nested datasets (§4).

### 3.4 D — Id allocation by dnode-array scan (`dsl/pool.rs`)
- Replace `mos_next_object` (superblock-derived, `dsl/pool.rs:1442`) with a scan of
  the MOS dnode array (used dnodes ⇒ used object ids) so the next id matches C's
  `dmu_object_alloc` free-tree scan (`dmu_object.c:48+`). Same for the dataset/objset
  id: derive it from the pool-dir ZAP `root_dataset` tree, not
  `DmuSuperblock.next_objset_id`.
- **Verify:** after importing a C pool with N objects, OxideFS's next object id == C's
  (cross-check with `zdb` on the C side).

### 3.5 E — Create/sync parity B→A (`dsl/pool.rs`, `vdev/label.rs`)
- On `DslPool::create`/`sync` (`dsl/pool.rs:321` / `:2091`), write the **pool-dir ZAP
  (obj 1)**, the **space maps + `metaslab_array`**, and the **vdev config keys**
  (`metaslab_array`/`metaslab_shift`/`asize`/`com.delphix:vdev_zap_top`) into the
  label, and keep `assemble_mos_root` (`:997`) setting `ub_rootbp`. Repoint `Objset`
  alloc/free (`dmu/objset.rs`) from `DmuSuperblock.space` to the metaslab/space-map
  layer. **Remove `DmuSuperblock.space` as the durable allocator** (keep the struct
  only as an optional legacy read, or delete it).
- **Verify:** `opool create` + dataset write + sync → C `zpool import` **ONLINE** with
  `zpool status` used/available reflecting the write; a C write then OxideFS re-import
  shows **no collision** (§4).

### 3.6 F — Reconcile the allocator region (`dmu/space.rs`)
- OxideFS `DATA_START = 1 MiB` (`space.rs:67`) → effective data start **5 MiB**
  (4 MiB label-start + 1 MiB), which is *within* C's allocatable span `[4 MiB, asize)`.
  Align OxideFS's allocatable span to C's `asize` + `metaslab_shift` geometry so the
  two models cover the **same** bytes (no unallocated gap, no overlap). If the 1 MiB
  offset is load-bearing for the legacy superblock, keep it only on the legacy path.
- **Offset note:** a *different allocation offset* between the two engines is
  acceptable only if **what is allocated** never overlaps and both agree on **free**
  space; the hard requirement is **no double-allocation**, not byte-identical cursors.
- **Verify:** after a round-trip, OxideFS free == C free (within `ashift` granularity).

---

## 4. Checking (green gate)

**Gate — K9 is done when ALL of the following hold:**
1. **A→B import** of a C-created pool: `opool import` → `status` **ONLINE**; `zfs
   list` field-parity with C's `zfs list`; a written file `dd`/`cmp` matches; nested
   datasets list correctly. (Reuses `tests/parity/k4_matrix.sh`.)
2. **B→A write-back:** `opool create` + a dataset write + sync → C `zpool import`
   **ONLINE**; C `zpool status` used/available reflects the write; a C write then
   OxideFS re-import shows **no collision**.
3. **No double-allocation:** across a full A→B→A round-trip, OxideFS's
   metaslab/space-map allocation == C's (free space matches within `ashift`).
   (Cross-check `mos_deep.py` + `nvlist_xdr.py` decode of the space-map object vs C's
   `zdb`.)
4. **Id parity:** OxideFS next object/dataset id after import == C's (the
   `dmu_object.c` scan, §3.4).
5. **`cargo test --workspace` green** — new `dmu/spacemap` codec tests, `metaslab`
   alloc/free tests, `dsl/pool` import + id-scan tests.
6. **`tests/parity/k4_matrix.sh` green both backends** — no regression on the existing
   suite (647 passing as of the prior handoff).

**Non-goals / deferred (explicit):** Edonr/Blake3 & Zstd codecs (unless a C pool
requires them — the MOS root here is LZ4/Fletcher4); log-spacemap / unflushed
`metaslab_unflushed_phys_t` deferred-state semantics; vdev expand/attach (K7);
weighted metaslab activation (MVP lowest-with-space). **Do not** "fix" the two
pre-existing parity nits (ofs REFER `0` vs `0B`; missing `zpool upgrade` banner).

**Resolve before finalizing:** confirm the exact `asize` value C records and that a
fresh C pool's `metaslab_shift`/`metaslab_array` are **always** present in the label
config (vs lazily created) — decode a fresh C pool's label config nvlist
(`tests/parity/nvlist_xdr.py` on `cpool`) and read C's config-generation around
`vdev_config_load` / `vdev_write_label`.

---

## 5. Risks carried into K9 (mitigations to verify are in place)

| Risk | Impact | Mitigation (verify present) |
|------|--------|------------------------------|
| **Retiring `DmuSuperblock.space`** re-lays the allocator | old OxideFS pools unreadable; large re-architecture | Keep the legacy-blob read path until A→B + B→A + I01/I02 are green, then deprecate. Gate each work item with the §4 oracles so a half-migrated space model never ships. |
| **Space-map bit packing is byte-critical** | silent double-allocation / corruption | §3.1 golden-decode of a real C space-map object + encode/decode identity tests; `SPACE_MAP_SIZE_V0` b/c read path; assert 2-word no-straddle + debug padding. |
| **Offset/id divergence** (not byte-identical cursors) | looks like a disparity but may not be one | Gate on **no double-allocation** + **id parity** (not cursor equality); document that allocation *offset* may differ but the *allocation set* must not overlap. |
| **Two C engines on one box** | interop flakiness | `swap_backend()` serialized, pool-ownership check before swap, loop-device wipe on cleanup; interop tests run last, root-only (`PLAN_integration_test_harness.md`). |
| **C reference ≠ upstream OpenZFS** (Klaras fork) | a plan written to upstream ZFS could miss Klaras-specific keys | Every C anchor in §2 is verified against the Klaras tree; `com.klarasystems:vdev_zap_root` / `com.delphix:vdev_zap_top` are Klaras-specific and must be honored in the label. |

**See also:** `PLAN_K8.md` §2 (K8a — the on-disk MOS K9 builds on),
`PLAN_integration_test_harness.md` (k4 matrix + I01/I02 execution),
`PLAN_binary_compatibility.md` (CI re-run of all binary-compat checks),
`PLAN_K2.md` (gate-3 DISCOVERED/IMPORTED — the MOS gap K8a closes),
`tests/parity/k4_matrix.sh`, `mos_deep.py`, `nvlist_xdr.py`, `label_compare.py`
(the A→B / B→A oracles), `PLAN_K0.md`…`PLAN_K7.md` (the phases K9 builds on).
