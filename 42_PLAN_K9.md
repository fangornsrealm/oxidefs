# K9 — C-pool-state + metaslab/space-map import & write (zero on-disk disparity)

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7-K9).
> **Prerequisite: K8a green** (`PLAN_K8.md` §2 — the on-disk MOS: `objset_phys_t` +
> ZAPs + `ub_rootbp`). K9 re-lays the **space model** on top of that C-shaped MOS and
> makes the **import** path read C's real pool state.
> **Target reference:** the C ZFS on this host is **OpenZFS 2.4.4** (working
> name "Klaras") at `/ssd/src/rust/zfs/` (sibling — read via `terminal`, not
> `read_file`/`grep`). Verified 2026-10-17: the tree is byte-identical to
> official 2.4.4 **except** three diagnostic-only patches — `vdev.c`
> (`zfs_dbgmsg` on `vdev_alloc` failures), `metaslab.c` (loud load
> reconciliation), `range_tree.c` (helpers) — **none on the DMU/dnode/dbuf
> path**. "Klaras" is a distribution name, **not** a modified-fork bug source;
> do not attribute DMU/dnode/dbuf behaviour to a fork. The "Klaras-specific"
> items below (shift-24 floor, non-zero birth) are **empirical observations** to
> re-verify against stock 2.4.4 — the `vdev.c` diff adds no shift floor.
> **Directions:** **A→B** = C creates → OxideFS imports/uses; **B→A** = OxideFS
> creates → C imports/uses.
> **Hard requirement (user, 2026-09-20):** *"We cannot allow a disparity of the
> on-disk-format between OpenZFS and OxideFS."* Both A→B and B→A must work with **zero
> on-disk divergence** (no double-allocation, no id collision).
>
> **Status line (audit 2026-09-23): K9 items 1–5 are IMPLEMENTED and most interop
> gates pass. G1 (B→A destroy-after-C-destroy) is ✅ DONE (§3.8); G2 (mount/I/O
> evidence) is harness-fixed, in-session re-validation pending (§3.9); G3 (A→B
> write) has its **embedded-block branch implemented** (§3.7 — the live
> `ofs create a2b/data2` `I/O error` root cause, 711 green), with the full dnode
> array-block write-back (G3.1) and object-free/destroy in C form (G3.2)
> committed; **G4 (id-hole-reuse parity) is done** (§3.10 — the `next_free_id`
> lowest-free scan seeds the import + the runtime allocator, proven by
> `import_seeds_next_id_from_holes`). Only G2's in-session re-validation and
> the deferred G5 notes remain.** `cargo test -p oxidefs-zfs --lib` green.
> k4 matrix: see §4.
>
> **Status (2026-10-15): G3 (A→B write) is now ✅ DONE end-to-end** — the
> embedded-block branch, G3.1 dnode-array write-back, G3.2 free/destroy in C
> form, and **G3.3 data-plane wiring** (I1–I3 C znode read/write translation +
> `oxidefs_server::engine::zpl_mount_in_pool` / `ofs fs` routing —
> `98_PLAN_K9_G3_3_data_plane.md`) are all landed, and **B→A C-read interop is
> green** on a live oxide-origin pool (`zpool import` → `ls`/`stat`/`open` /
> `md5sum` byte-exact, `zdb -vv` clean; `52a34b3`/`c1ad163`/`260fe5f`). Only
> the **supervised live run of the k4 A→B gate** (`k4_matrix.sh`, recipe
> implemented; hazardous) and the deferred G5 notes remain.**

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
Klaras tree; re-verified in the 2026-09-23 audit) shows that framing is wrong in a way
that changes the work:

- **C has no `dmu_superblock_t`.** The single pool-superblock blob (magic
  `0x323134554D44584F`) **does not exist in C**. Pool state is **distributed**
  (ZFS 2.x-style): `vdev_label_t.lb_uberblock.ub_rootbp` → the MOS `objset_phys_t`
  (root of the MOS `objset_t`) → the MOS dnode array → the **pool-directory ZAP at
  MOS object 1** (`DMU_POOL_DIRECTORY_OBJECT = 1`, `include/sys/dmu.h:382`) keyed by
  `root_dataset` (`:388`), `free_bpobj` (`:406`), `com.delphix:obsolete_bpobj`
  (`:412`) → the special dirs (MOS/origin/free/leak) → datasets.
- **The space allocator is a metaslab array backed by per-metaslab space-map objects
  in the MOS.** Geometry: `ms_count = asize >> ms_shift`; defaults shift=29,
  count=200, min=16, count cap 2^17 (`vdev.c:90-99`, `vdev_metaslab_size`
  `vdev.c:2975-3035` — both re-verified 2026-09-23). Persisted in the **vdev label
  config nvlist**: `metaslab_array` / `metaslab_shift` (`fs/zfs.h:862-863`).
  `metaslab_array` is a **MOS object** whose entry `m` is the space-map object id for
  metaslab `m`. **Space maps are created lazily** — a fresh pool may have *zero*
  space maps; an importer must treat the vdev as all-free.
- **"Next object" is *derived*, not stored.** C's `dmu_object_alloc_impl`
  (`module/zfs/dmu_object.c:48+`, re-read 2026-09-23) is a per-CPU chunk allocator
  over `os->os_obj_next_chunk` that scans the dnode array for **sparse blocks** —
  it **reuses holes** left by destroyed objects. The counters OxideFS keeps in
  `DmuSuperblock` (`next_objset_id`) have **no on-disk counterpart in C** and must be
  **recomputed by scanning** the MOS dnode array at import.

**Consequence:** K9 is not a struct port. It is (a) an **import path** that reads C's
distributed pool state, and (b) a **space-model replacement** — metaslab + space-map —
shared by create, alloc/free, and sync. Most of that is now **done** (§3 status);
what remains is the A→B *write* path, id-hole parity, and two live defects (§3.7+).

> **Why the formats differed at all (the original question):** OxideFS was built
> with its own self-contained pool model — a single `DmuSuperblock` blob at pool
> offset 0 holding pool state + a bump allocator (`DmuSpace`) — instead of ZFS's
> distributed model. K0–K8a fixed the *shape* (label geometry, MOS root, codecs,
> `ObjsetPhys`); K9 items 1–5 fixed the *space model and state paths*. The residual
> disparities are the ones in §3.7–§3.9, not the shape.

---

## 1. The two original gaps — resolution status (2026-09-23)

**Gap 1 — A→B import (originally: broken at `read_superblock`).**
✅ **Resolved (read path).** `DslPool::open_impl` now falls back from the legacy
superblock read to the C state path when the OxideFS blob is absent (a C pool never
has one): `Spa::import_opts` (`spa/mod.rs:714+`) passes the label's `ub_rootbp` +
`vdev_size` + `ashift` + `metaslab_array`; `DslPool::open_from_c_root` →
`c_root_superblock` (`dsl/pool.rs:2762`) follows `ub_rootbp` through the ARC (LZ4
decompress + Fletcher4 verify), parses `objset_phys_t` (type 1 = meta), walks the
dnode array (32 dnodes / 16 KiB block, `dn_extra_slots` honored), builds the object
registry + `c_views` (slot-in-array-block), and decodes each metaslab's space map to
seed the metaslab group. K4-matrix A→B gate passes (§4).
⚠️ **But A→B is read-only** (§3.7, G3).

**Gap 2 — B→A double-allocation hazard (originally: latent).**
✅ **Resolved.** OxideFS C-model pools allocate through the metaslab group
(`DmuSuperblock::alloc_block`/`free_block` route to `c_space` when set), persist the
space maps + `metaslab_array` object on sync (`sync_space_maps`, fixed-point loop),
stamp `metaslab_array`/`metaslab_shift`/`ashift`/`asize` into the label config
(`vdev/label.rs::node_config`), and the `DmuSuperblock` blob is **inert** on
C-model pools (`persist` no-ops when `c_space` is set — C allocates from asize 0 up,
so a blob at offset 0 would clobber live C space). Live C-side evidence:
`zdb_ctest.txt` — C imported an OxideFS pool and reports **3 metaslabs**
(`metaslab shift 24`) with **space-map objects 67/69/70** and the `ms_unflushed_phys`
deferred surface.
✅ **B→A teardown after a C destroy is now correct** (§3.8, G1 done 2026-09-23).

**Live-oracle data point** (`mos_deep.py` on a real C pool, `/tmp/cpool/p.img`): best
uberblock `slot=10 txg=10 ver=5000`; `ub_rootbp`: **level=0, type=11
(`DMU_OT_OBJSET`), checksum=7 (Fletcher4), compress=15 (LZ4)**,
`dva0: vdev=0 off=0x23800 asize=0x200`. The A→B import now satisfies all three
consequences of that data point.

---

## 2. The target on-disk model (verified against the Klaras tree)

Everything OxideFS must match, with C anchors. *(All C paths under
`/ssd/src/rust/zfs/`.)*

| Concern | C layout | Anchor | OxideFS |
|---|---|---|---|
| Pool state | uberblock `ub_rootbp` → MOS `objset_phys_t` → dnode array → **pool-dir ZAP (MOS obj 1)** `root_dataset`/`free_bpobj`/`com.delphix:obsolete_bpobj` → special dirs → datasets | `dmu.h:382-412`; `dsl_pool.c` | ✅ read (`c_root_superblock`); ⚠️ write only for OxideFS-origin MOS |
| Objset root | `objset_phys_t`: `os_meta_dnode` first, then `os_zil_header`, `os_type`, MACs, dnode phys ×3 | `dmu_objset.h:80-95` | ✅ `dmu/phys.rs::ObjsetPhys` |
| Space-map header | `space_map_phys_t { smp_object(u64,b/c), smp_length(u64), smp_alloc(i64), smp_pad[5], smp_histogram[32] }`; `SPACE_MAP_SIZE_V0 = 3·u64` | `space_map.h:58-84` (re-verified) | ✅ `dmu/spacemap.rs::SpaceMapPhys` (320 B + 24 B V0) |
| Space-map entry | `maptype_t { SM_ALLOC=0, SM_FREE=1 }`; `sme_{type, vdev(u32), offset(u64, 2^sm_shift units), run(u64, ≤2^36) }` | `space_map.h:143-160` | ✅ `dmu/spacemap.rs` (1-word / 2-word / debug, delta-log decode) |
| Entry bit-pack | 1-word `\|0\| offset(47b) \| type(1b) \| run(15b) \|`; 2-word word0 `\|11\| pad(2b) \| run(36b) \| vdev(24b) \|`, word1 `\|type(1b) \| offset(63b) \|`; debug `\|10\| act(2b) \| syncpass(10b) \| txg(50b) \|`; 2-word never straddles a block | `space_map.h:110-140` (re-verified) | ✅ encode/decode identity + edge tests |
| Metaslab geometry | `ms_count = asize >> ms_shift`; defaults shift=29, count=200, min=16, cap 2^17, shift ∈ [16,34] | `vdev.c:90-99, 2975-3035` (re-verified) | ✅ `vdev/mod.rs::metaslab_shift_for` — **plus a Klaras deployed-binary floor of shift 24 (16 MiB metaslabs)** not present in the stock source in-tree (observed via live `zdb`: "metaslab shift 24" on a 48 MiB pool; unit-tested vs the live module in `metaslab_shift_matches_live_module`) |
| Metaslab persistence | label config `metaslab_array`/`metaslab_shift`; `metaslab_array` = MOS object, entry `m` = space-map obj id; **lazy (fresh pool → zero maps)** | `fs/zfs.h:862-863`; `vdev.c` | ✅ `vdev/label.rs::node_config` + `sync_space_maps` |
| Id allocation | **derived**: sparse-block scan of the dnode array (`dmu_object_alloc_impl` — reuses holes) | `module/zfs/dmu_object.c:48+` (re-verified) | ⚠️ import seeds `max_objid + 1` (`c_root_superblock`); runtime counter — **no hole reuse** (G4) |
| Label geometry | `VDEV_BOOT_SIZE = 7<<19`; data start = 2·256 KiB + 3.5 MiB = **4 MiB** | `vdev_impl.h:549-559` | ✅ `vdev/label.rs` |
| Pool state enum | `POOL_STATE_ACTIVE=0, POOL_STATE_EXPORTED=1, POOL_STATE_DESTROYED=2` — C **refuses to import** state≠{ACTIVE,EXPORTED} (except `-Df` verbatim) | `include/sys/fs/zfs.h:1070-1077` (verified 2026-09-23) | ✅ ACTIVE gated (EBUSY, `-F` override) + DESTROYED unconditionally refused (`PoolNotFound`, even with force) + DESTROYED hidden from the scan (G1, 2026-09-23) |
| Codec (MOS root) | **LZ4 (compress=15) + Fletcher4 (checksum=7)** | `zio.h:95-146` | ✅ implemented; **Klaras addition: every non-embedded blkptr must carry a non-zero birth** (`BP_GET_PHYSICAL_BIRTH` asserted in `arc.c`) — patched 2026-09-23 in `dmu/dnode.rs` + `dsl/pool.rs` (**uncommitted — commit it**) |

---

## 3. Work items — status (audit 2026-09-23) + remaining work

Items 1–5 are **implemented and committed** (git: `bedc9ea` "Implmented K9 Item 1
and Item 2", `2f3cfba` K4 A→B import fix, plus `spa`/`dsl`/`vdev` wiring). **G1 is
done (2026-09-23, uncommitted — §3.8).** The remaining work is **G2–G5** below,
in priority order (G2 first: it invalidates the current I/O evidence).

### 3.1 Item 1/A — Space-map codec — ✅ DONE
`dmu/spacemap.rs` (~1.4 kloc): `SpaceMapPhys` (320 B) + `SPACE_MAP_SIZE_V0` (24 B)
read/write, 1-word / 2-word / debug entry packing, length-driven delta-log decode
(a zero word is a valid `SM_ALLOC @ 0, run 1` entry — C `space_map.c`), histogram
maintenance, `decode_phys` truncating to `smp_length`. Tests: encode/decode identity,
2-word entries, zero-word, physical truncation, `alloc_region` (C `metaslab_claim`).

### 3.2 Item 2/B — Metaslab layer — ✅ DONE
`metaslab/mod.rs` (+ `range_tree.rs`): `Metaslab`/`MetaslabGroup` as shared
mutex-guarded handles over per-metaslab `SpaceMap`s; lazy space-map contract
(all-free metaslab ⇒ no object, array entry 0); `decode_from_array` /
`encode_maps`; group `alloc`/`free` counters. MVP policy: lowest metaslab with
space (C's weighted policy not consulted — acceptable per §2 offset note).

### 3.3 Item 3/C — Import path A→B — ✅ DONE (read path)
`Spa::import_opts` → `DslPool::open_from_c_root` → `c_root_superblock`:
`ub_rootbp` → ARC read (LZ4+Fletcher4) → `objset_phys_t` (meta) → dnode-array walk
(levels 1–2, `dn_maxblkid`-bounded, `dn_extra_slots` slot skip) → object registry +
`c_views` → space-map decode → group seed. K4 A→B gate green (read-only; see G3).

### 3.4 Item 4/E — Create/sync parity B→A — ✅ DONE
`create_with_config` installs the metaslab group (`Objset::set_c_space`), allocates
the C MOS object id layout (pool dir 1 … config 23 …), `Spa::create` syncs the space
maps **before** the labels and re-stamps both configs with the real
`metaslab_array` id; `sync_space_maps` (fixed-point, C `space_map_sync` semantics);
MOS config-object rewrite after first sync; label config carries
`metaslab_array`/`metaslab_shift`/`ashift`/`asize` on the top vdev. `DmuSuperblock`
blob inert on C-model pools.

### 3.5 Item 5/F — Allocator region — ✅ DONE
C-model pools allocate in the C **asize** space (`data_start = 0`, `asize =
vdev_size`, `metaslab_shift_for(vdev_size)`); legacy `DmuSpace` path retained only
for pre-K9 OxideFS pools.

### 3.6 Klaras-specific hardening — ✅ DONE (**uncommitted**)
Non-zero blkptr birth (`blk_birth_word[1] = txg`) in `dmu/dnode.rs::sync_block` and
`dsl/pool.rs` raw-write helper — Klaras `arc.c` asserts
`BP_GET_PHYSICAL_BIRTH != 0` on read. **Commit these two hunks; the B→A read path
on this host depends on them.**

### 3.7 G3 (P1, feature) — A→B is read-only; the A→B *write* path is missing
**Evidence:** k4 matrix A→B gate is deliberately read-only ("OxideFS can read a
C-origin MOS but not write it"); teardown uses C destroy + `opool unregister`.
`Objset::write` ends in `write_raw(dn.dnode_offset, 512 B dnode record)` — for an
imported C pool that offset is a **slot inside a packed 16 KiB dnode-array block**
(32 dnodes/block), typically LZ4-compressed: a raw slot write corrupts the block,
and `create_object`/`destroy`/dataset ops on a C pool are unsupported.
**Work:** dnode write-back = read array block (ARC) → update the slot →
re-serialize the 32-dnode block → write through the ARC with LZ4+Fletcher4 (same
bookmark keying as `load_dnode`); `create_object`/free needs a dnode-slot free-list
view + meta-dnode `dn_maxblkid` maintenance in C form; `dsl` dataset create/destroy
against the pool-dir ZAP. **Verify:** extend the k4 A→B gate — after `opool import`,
`ofs create a2b/data2` + write + `opool sync` → C `zpool import` ONLINE → `zfs list`
shows `a2b/data2` → `dd`/`cmp` both directions; no clobber on a third oxide
re-import.

**Milestone (2026-09-23): the embedded-block write branch — the specific
`ofs create a2b/data2` `I/O error` root cause, fixed.** On a C pool the
child-map / small blocks are **embedded** blkptrs (`SPA_FEATURE_EMBEDDED_DATA`):
their `blk_dva` words carry the inline compressed payload, *not* an address. The
old A→B write took `prev.blk_dva[0].offset` for *any* non-hole bp — reading the
payload bytes as a vdev offset and writing a bogus device block → the `I/O error`.
Fix (C-faithful, `module/zfs/blkptr.c:49` `encode_embedded_bp_compressed` mirror):
- `BlkPtrRaw::bpe_set_sizes` (BPE size bits 0–24 / 25–31, `−1` bias, other
  `blk_prop` bits preserved), `bpe_set_payload` (pack ≤112 B into the 14 payload
  words, LE, skipping word 6 `blk_prop` + word 10 `blk_birth_word[1]`),
  `store_payload_word` (inverse of `bpe_payload`'s word order). Verified the
  encoded prop is byte-identical to Klaras's live obj-34 (`0x800d008fba0001ff`).
- `Dnode::sync_block` embedded branch: on `prev.is_embedded()`, `lz4_compress` →
  if `≤ BPE_PAYLOAD_SIZE` build a fresh embedded blkptr (no device I/O, no
  allocation — the dnode tail re-written by `dnode_sync` + `sync_dnode_record`
  carries it); else **freshly allocate** a regular block (the slot's DVA words are
  payload, never an address) via the new `write_regular` helper (shared by the
  regular path). This also fixes the fallback's `Error::Io` (old code read the
  payload as an offset even on fallback).
- **Root cause #2 (latent, found by the tests): the safe view is a lossy carrier
  for embedded blkptrs.** `Dva` decodes `dva_word[0]` to `asize` (bits 0–23) +
  `vdev` (bits 32–55) only — bits **24–31 and 56–63 are silently dropped** on
  `to_raw` (word0), *and* `dva_word[1]` bits **55–62 are lost by the
  `offset << 9` shift overflowing a `u64`** when the word is payload, not a real
  offset (word1). Added `BlkPtr::dva_reserved: [u64; 3]` (byte 0 = word0
  bits 24–31, byte 1 = word0 bits 56–63, byte 2 = word1 bits 55–62), wired into
  `from_raw` (`dva_reserved_bits`) / `to_raw` (`apply_reserved`); zero for every
  regular block, payload for embedded. `from_raw`/`to_raw` are now byte-exact for
  embedded blkptrs without touching the `Dva` type (26 `Dva {` literals across 7
  files stay untouched).
- **Tests:** `embedded_setters_roundtrip_through_the_getters`,
  `bpe_set_sizes_preserves_the_other_prop_bits`,
  `safe_view_roundtrips_an_embedded_payload_byte_exactly` (regression guard — a
  512-byte constant compresses to a 17-B payload whose word1 is
  `0x5a5a5a5a5a60e7ff`, exercising the word1 overflow),
  `sync_block_rewrites_an_embedded_block_in_place` (no device I/O / allocation,
  payload decompresses to the original),
  `sync_block_falls_back_to_a_regular_block_when_the_payload_is_too_large`.
  `cargo test -p oxidefs-zfs --lib`: **711 green** (was 707/1-fail → 711/0).
- **Live recipe (user):** `cargo build` → `ofs create a2b/data2` (expect rc=0)
  → `ofs list` → `sudo zpool export a2b` → re-import → `zfs list` shows `data1`
  AND `data2`; confirm `zdb -dddd a2b` still shows `EMBEDDED` for the child-map
  blkptr (proof of byte-faithful re-encode). `a2b` is currently ONLINE with only
  `data1` (the failing state this fixes).

**Status (2026-10-11): the *create* (MOS) half works; the *data* half is the
open gap.** Verified against the tree (not assumed):
- **MOS write (A→B) WORKS** — `a_to_b_write_path_creates_and_syncs_a_dataset`
  (`dsl/pool.rs`) proves import → `create_dataset("data2")` → `sync` → a C
  re-import sees `tank/data2` with a wired `ds_bp`. Mechanism: `Objset::
  sync_dnode_record` rewrites a *modified MOS* dnode to a fresh raw offset;
  `DslPool::assemble_mos_root` repacks **all** MOS dnodes (C-view read through
  the ARC + raw read directly) into the C dnode array; `restore_mos_offsets`
  reuses C's offsets; the space allocator is seeded from C's `metaslab_array`.
  So `ofs create a2b/data2` lands C-visible (the milestone's live recipe).
- **Data-plane write (A→B) is the gap.** The ZPL data plane (`ofs fs write` →
  `oxidefs_server::engine::zpl_mount`) operates on a **standalone ZPL vdev**
  (`<root>/fs/<name>.vdev`, `zpl_vdev_path`), *not* on a dataset within the
  pool vdev. On an imported C pool there is no standalone ZPL vdev — the
  dataset's data lives in the **C pool vdev** (C's packed dnode arrays). There
  is no code path that mounts a dataset's ZPL over the pool vdev, and no
  repack of a *user dataset's* dnode array (only the MOS is repacked, by
  `assemble_mos_root`). A file oxide writes to `a2b/data2` today is invisible
  to C (it goes to a standalone vdev C never reads, or not at all).
- **Object free / dataset destroy (A→B) is the gap.** `DslPool::
  free_dataset*` use the MVP copy model (unconditional `mos.free_object`);
  C-form needs a dnode-slot free-list (zero the slot, keep the array block,
  `dn_maxblkid` shrink) in C's array.

**Implementation plan (2026-10-11, ordered; each increment is independently
verifiable and lands green).**

1. **G3.1 — dnode-array write-back for a *user* dataset (work item 1, the core
gap).** Today only the MOS dnode array is repacked (`assemble_mos_root`). Add
   the per-dataset analogue so a data block + dnode written to a dataset on an
   imported C pool is repacked into C's dnode array and survives a C
   re-import:
   - `DslPool::assemble_data_root(dsobj, txg) -> OxideResult<BlkPtr>` — mirror
     `assemble_mos_root` for the dataset's data objset: read the dataset's
     dnode array block(s) (ARC, C's existing dnodes e.g. ZPL obj 1/35/36), pack
     them + the newly written dnode (raw), bump the meta-dnode `dn_maxblkid`,
     and return the refreshed `os_meta_dnode` root blkptr (refresh `ds.ds_bp`).
     Track the dataset's array offsets in a `data_array_offs: BTreeMap<u64,
     Vec<Option<u64>>>` (per-dsobj, like `mos_array_offs`) so a re-pack is
     in-place (a stale `ds_bp` stays valid across a crash).
   - Wire it into `DslPool::sync`: when a dataset's dnode changed since the
     last pack (a new `dataset_dirty` flag set by `Objset::write`/`create_object`
     on a C-view dataset), re-pack that dataset's array (alongside the MOS
     re-pack), reconciling the space maps in the same map→pack→… loop.
   - **Verify (unit, `MockExecutor`, std build):** `a_to_b_write_path_writes_a_
     data_block_to_a_dataset` — import a C pool → `create_dataset` → open the
     dataset's data objset and `Objset::write(obj, 0, data)` → `sync` → C
     re-import → assert the file's dnode + data block are C-visible (decompress
     + checksum verify) and C's pre-existing dnodes (obj 1/35/36) survive
     byte-exact.
   - **Guard:** the C-existing dnodes must survive the repack byte-exact (read
     through the ARC, checksum verify); the `Dva`/`BlkPtr`/`sync_block`/
     embedded-branch tests stay green.
2. **G3.2 — object free + dataset destroy in C form (work items 2/3).**
   - `Objset::free_object` / `free_range` on a C-view dataset: zero the slot in
     the dataset's dnode array (not a raw offset free), keep the array block,
     shrink the meta-dnode `dn_maxblkid` when the high slot empties; reconcile
     the space maps (free the dnode's data blocks).
   - `DslPool::free_dataset*` on an imported pool: free the seven objects by
     slot (C form) instead of the copy-model unconditional free, and re-pack the
     parent's child map + the affected dataset array at sync.
   - **Verify:** `a_to_b_write_path_frees_and_destroys_a_dataset` — import →
     create → write → `free_object`/`destroy` → `sync` → C re-import: the object
     is gone (slot zero), `dn_maxblkid` correct, space maps reconciled (no
     double-free / no leak), the other datasets intact.
3. **G3.3 — data-plane wiring (the CLI-level gate).** Mount a dataset's ZPL
   over the **pool vdev** (C's layout) instead of a standalone vdev, for an
   imported pool: `zpl_mount_in_pool(root, dataset)` that opens the dataset's
   data objset on the pool vdev (G3.1's `assemble_data_root` read side) and
   drives `Zfs` over it. Then `ofs fs write/read a2b/data2 …` writes C-visible
   data. This is what the gate's "write" step needs.
4. **Gate (the "Verify" recipe).** Extend `tests/parity/k4_matrix.sh` A→B: after
   `opool import`, `ofs create a2b/data2` + `ofs fs write a2b/data2 <path> -d
   <data>` + `opool sync` → C `zpool import` ONLINE → `zfs list` shows
   `a2b/data2` → `dd`/`cmp` both directions (C reads oxide's file; oxide reads
   C's) → no clobber on a third oxide re-import. All C commands `timeout`-
   bounded, throwaway `k4a2b` pool, bounded teardown; never touch host pools.

**Sequencing + guardrails.** Land G3.1 (green) → G3.2 (green) → G3.3 (green)
→ gate (green). Do not regress the C-pinned surface: `space_available()` /
`zpool list` FREE/ALLOC; quota/reservation (P2.46/47/48); `dsl` used/refer/
usedsnap; byte-exact blkptr/`dva_reserved` roundtrips. Live-C probes are
reboot-expected on a wedge (D-state zpool ignores SIGKILL) — always bound them.
K8a (B→A: OpenZFS reads an OxideFS pool) is **done** (P0.6) and independent of
G3 — do not re-scope it.

**Status (2026-10-15): G3.1 + G3.2 + G3.3 are all landed; the A→B *data* half
is closed and B→A C-read interop is green.** The ordered plan above is complete:
**G3.1** dnode-array write-back (`assemble_data_root`, `f4ce061`); **G3.2**
object-free + dataset-destroy in C form (`74d2343`); **G3.3** data-plane wiring —
the C-layout znode read/write translation (I1–I3, `98_PLAN_K9_G3_3_data_plane.md`)
+ the `oxidefs_server::engine::zpl_mount_in_pool` / `ofs fs` front-end routing
(Test B: oxide writes are C-visible after reimport, `419666c`). The C-layout
write path is now proven **C-visible end-to-end** on a live B→A (oxide-origin)
pool — `zpool import` → `ls`/`stat`/`open`/`md5sum` byte-exact, `zdb -vv` clean
— after the `zn_gen`/`dn_type` (`52a34b3`), `assemble_data_root` fill
(`c1ad163`), and large-write 'Corrupt' (`260fe5f`) fixes. What remains is the
**supervised live run of the k4 A→B gate** (`tests/parity/k4_matrix.sh`, recipe
implemented; hazardous — reboot-expected on a wedge).

### 3.8 G1 (P0, bug) — B→A destroy-after-C-destroy — ✅ DONE (2026-09-23)
**Repro (verified 2026-09-23, `/tmp/diag_d2`):** oxide `create` → C `import` →
C `zpool destroy -f` → oxide `opool destroy` ⇒
`cannot destroy 'd2': not found` (rc=1). oxide-only destroy works (rc=0).
**Root cause chain (verified):** C's `zpool destroy` **keeps the labels but stamps
`state: 2` (POOL_STATE_DESTROYED)** and frees the MOS objects (pool dir, space
maps, `metaslab_array`); C itself then **refuses to import** the pool (`zpool
import -d` → "no pools available" — confirmed). Klaras's destroy is
`spa_destroy` → `spa_export_common(POOL_STATE_DESTROYED)` (spa.c:7888) — it has
**no** `vdev_label_clear` at all; the C import gate is `vdev_validate`'s
`state != POOL_STATE_ACTIVE` → EBADF (vdev.c:2648) plus the userland filter
(`zpool import` skips DESTROYED unless `-D`, zpool_main.c:3978). OxideFS's
`Spa::import_opts` (`spa/mod.rs:607`) only refused `POOL_STATE_ACTIVE`, so a
DESTROYED pool imported, and `Spa::destroy` → `dsl.sync` → `sync_space_maps`
read the **freed** `metaslab_array`/space-map objects → `Error::NotFound` → the
misleading "not found". This was 3 of the 9 matrix FAILs (one per B→A case).
**Fix (implemented, C-parity):**
1. `vdev/label.rs`: new `POOL_STATE_DESTROYED: u64 = 2` (C `fs/zfs.h:1072`).
2. `Spa::import_opts`: refuse `state == POOL_STATE_DESTROYED` → `Error::PoolNotFound`,
   **unconditional** (applies even with `force` — C's only path is `zpool import
   -Df` verbatim, unsupported; `Spa::import`'s fast path inherits the gate).
3. `Spa::tryimport`: DESTROYED candidates are skipped — C's scan never lists
   them ("no pools available to import").
4. `spa_engine::spa_destroy_pool`: when the first leaf's best label says
   DESTROYED, short-circuit — clear the labels on every leaf
   (`vdev_label_clear`), drop the registry entry, return Ok. **No open, no
   MOS sync** (the MOS objects are C-freed; reading them is the original bug).
5. `opool` CLI: list-mode `import` with zero candidates now prints C's exact
   "no pools available to import" (named mode already matched:
   "cannot import 'x': no such pool available").
**Tests added:** `spa::tests::destroyed_labels_are_never_importable` (import
refused with/without force; scan empty) and
`oxidefs_server::spa_engine::tests::destroy_after_c_destroy_is_idempotent`
(open refused, scan empty, destroy idempotent, labels wiped, re-create works).
**Verified live (2026-09-23, `/tmp/g1repro`):** oxide `create g1` → C
`zpool import -d … g1` (ONLINE) → C `zpool destroy -f g1` → **oxide `opool
destroy g1` rc=0** (was rc=1); registry `"pools": {}`; all four labels zeroed
(`zdb -lL` fails to unpack — wiped); C still refuses the image ("no pools
available to import"); `opool import -d … g2` → "cannot import 'g2': no such
pool available" (C's exact message). k4 matrix: the 3 `opool destroy` FAILs
cleared (56/9 → **59/6**; the 6 remaining are G2's environmental
mount/unmount). `cargo test --workspace` green (705 in `oxidefs-zfs`).

### 3.9 G2 (P0, test-validity) — the matrix's mount/I/O gates are false positives — ✅ DONE (harness; in-session I/O re-validation pending)
**Evidence (verified 2026-09-23):** `zfs mount <ds>` fails on every case with
"cannot mount …: No such file or directory"; **this host has no `zfsd` binary and
no zfs systemd units at all** (checked 2026-09-23: `zfsd.service` not found,
`find / -name 'zfsd*'` empty) and **`/proc/fs/zfs` is absent** — ZFS mounting is
unavailable in this environment, not repairable here. Crucially, C `zfs mount`
returns **rc=0 even when the mount fails** (observed: "cannot mount 'g1'…" +
rc=0), and the mountpoint stub dir still exists — so the matrix's "write 4 MiB /
read / cmp" checks passed while the dd landed on the **ext4 stub**, not ZFS.
Those PASSes proved nothing about ZFS interop.
**Fix (implemented 2026-09-23, `tests/parity/k4_matrix.sh`):**
1. **Capability preflight** (`zfs_mount_capability`, before the cases): require
   `/proc/fs/zfs` + a scratch `zpool create zzcap` → `zfs create` → `zfs mount`
   with the mountpoint verified as a **real `zfs` filesystem** (`stat -f -c %T` —
   the rc=0-on-failure trap) → a **clean `zfs unmount`**; any failure ⇒
   `ZFS_MOUNT_OK=0`, scratch cleaned up, banner printed.
2. **INVALID reporting** (`inval()`, separate counter): when the capability is
   absent, the mount-dependent gates (B→A `zfs mount`/`zfs unmount`/4 MiB
   write-read-cmp; A→B probe write+cmp, `zfs unmount`, no-clobber mount+cmp)
   report **INVAL — not PASS (false positive) and not FAIL (not a product
   regression)**. All non-mount gates (create/import/status/list/destroy) still
   gate normally.
3. **Footer** prints the invalid count + an explicit NOTE that the I/O
   round-trips were **not** verified in that run.
(`import_export.sh` audited: no mount-dependent gates — its `dd` use is only
image zero-filling; no change needed.)
**Result this session:** k4 matrix **42 passed / 0 failed / 13 invalid** (rc=0),
13 INVALs are exactly the mount/I-O gates; banner + NOTE make the deferred
validation visible.
**Re-validated 2026-09-26 (ZFS mounting now available):** the 2026-09-23
"no zfsd / no `/proc/fs/zfs`" condition no longer holds — the preflight PASSES
(this session a scratch `zfs mount` verifies as fstype `zfs`). Re-ran the matrix:
- **A→B I/O now PASSES** — the A→B mount/write/`cmp`/unmount gates that were
  INVAL under G2 are green (C mounts + round-trips its own pool; OxideFS imports
  it clean).
- **B→A C-mount FAILS (3 FAIL) + I/O INVAL (3)** — but now for a **product**
  reason, not environment: C reads the OxideFS-created pool as
  **`USED = 16.0E, AVAILABLE = 0B`** (a 64 MiB pool seen as ~2⁶⁴ used / 0 free),
  so `zfs mount` can't allocate metadata ("out of space") and leaves the
  mountpoint as an ext2/ext3 stub. The gate asserts a genuine `zfs` mount
  (`stat -f -c %T`) and reports the I/O as INVAL rather than a false ext4-`cmp`
  pass.
- **Net: 47 pass / 3 fail / 3 INVAL (skipped)** (rc=1; the 3 FAILs are the B→A
  `zfs mount`).

**B→A import defects — diagnosed 2026-09-26/27** (`crates/oxidefs-zfs/src/dsl/pool.rs`):

- **Defect #2 — used-space 0-seed (the `16.0E` misread) — ✅ FIXED 2026-09-27.** C's
  `dsl_dir_diduse_space_impl` (dsl_dir.c:1556) applies *signed* space deltas to
  the dir's `dd_used_bytes` under `ASSERT(used >= 0 || ddp->dd_used_bytes >=
  -used)` — stripped in release. A healthy C pool seeds `dd_used_bytes` to the
  *real* used space (deferred `dp_mos_used_delta` at `dsl_pool_sync`); the
  OxideFS-created pool seeded it to **0**, so C's first negative delta
  underflows into `0xFFFF…F` — hence `USED = 16.0E, AVAILABLE = 0B` (imports
  fine, state ONLINE, `zpool status` clean, but no `zfs mount`/allocate).
  Healthy-C reference (`cctrl`, `zdb -dddd`): root dir `used=554K` (breakdown
  HEAD=24K fs REFER + CHILD=530K $MOS); $MOS dir `used=530K` (breakdown
  HEAD=530K). **Fix:** B→A create now seeds the root-dir + $MOS-dir bonuses
  (`dd_used_bytes`/`dd_compressed_bytes`/`dd_uncompressed_bytes` = the pool's
  `used_space()`, one `dd_used_breakdown` class carrying it — root dir
  `DD_USED_CHILD`, $MOS dir `DD_USED_HEAD`, the healthy-C pattern) at the
  **final** `assemble_mos_root` pack. The seed rewrites the raw dnode records
  in place (a B→A pool's records are raw 512 B — no new allocation, so the
  value is not invalidated), and only for B→A pools (`dir_used_seed: Some`
  in `create_with_config`, `None` on the A→B import path, where the obj ids
  differ and C already seeded). Pinned by the
  `oracle_root_and_mos_dir_records_match_in_memory` oracle (in-memory **and**
  on-disk byte match) — `cargo test -p oxidefs-zfs` green (773).
- **Defect #1 — deadlist EIO — ✅ FIXED 2026-09-27.** The deadlist dnodes (DMU_OT 50, hdr 51) were
  bonus-only; C `dsl_deadlist_alloc` is `zap_create` (a dnode with the
  320-byte `dsl_deadlist_phys_t` bonus **and** a block-0 micro-ZAP header),
  and `dsl_deadlist_load_tree` reads the cursor — a missing block 0 is EIO
  (5) instead of ENOENT (2). **Fix:** create/write the empty micro header
  (block 0) exactly like every other ZAP in the pool.
- **Alongside (same file, same work stream):** the data-objset meta-dnode now
  carries `dn_nblkptr = DN_MAX_NBLKPTR` (C `dnode_allocate` fresh-dataset
  shape; `0` tripped the `zdb` `VERIFY3U(dn_nblkptr >= 1)` SIGABRT) and the
  root dataset's `ds_bp` is wired to the data objset's root (C
  `dmu_objset_hold` opens it — the earlier SIGABRT).
- **Defect #3 — ZPL bootstrap (the `zfs mount` ENOENT) — ✅ FIXED + LIVE-
  VALIDATED 2026-09-27.** The data-objset ZPL object set (master-node ZAP,
  SA master node, unlinked set, SA attr registration / layouts, the root
  znode with its 168 B SA bonus) is written by the golden-ZPL bootstrap
  (`dsl/zpl_fixture.rs` + `assemble_data_objset_root` / `write_data_objset_root_at`),
  mirroring C `zfs_create_fs`. **Live evidence (2026-09-27, post-reboot
  probe):** C `zpool import` of an `opool create` pool → ONLINE; `zfs list`
  `USED = 2.25M`; **`zfs mount` auto-mounted the dataset — `stat -f -c %T` =
  `zfs`, mount line `type zfs (rw,relatime,…)`** — the ZPL object set is
  accepted by the C kernel module. (This block's earlier "⛔ OPEN, fix
  pending" note is stale; the ground-truth recipe it describes is what the
  fixture implements.)
- **Defect #4 — deadlist seed entry (the `txg_sync` wedge / "invalid
  BLK_BIRTH" panic) — ✅ FIXED + LIVE-VALIDATED 2026-09-27 (probe green on a
  reboot-cleared kernel; matrix 62/0/0).** With #1–#3 fixed, the live probe got
  import ✅, `zfs list` ✅, `zfs mount` ✅, but the 4 MiB `dd` write wedged
  C: `PANIC: blkptr at … has invalid BLK_BIRTH 1` at
  `dsl_deadlist_insert` (`zfs_panic_recover`, recovered-panic path),
  `txg_sync` + `dd` stuck D-state. **Wedge mechanism (confirmed in the
  SPL sources — it is a *recover-panic thread halt*, not a deadlock and not a
  kernel crash):** in this build `zfs_recover=0`, so `vcmn_err(CE_PANIC)`
  (`spl/spl-err.c`) does `panic()` + `_dumpstack()` and then
  `current_state(TASK_UNINTERRUPTIBLE); while (1) schedule()` — SPL halts the
  *calling* thread in D-state forever. The caller is the `txg_sync` thread
  (its stack ends in `vcmn_err.cold`), so the txg never completes and every
  `txg_wait_synced` waiter (the `dd` write, the `zpool destroy`) blocks in
  `cv_wait` → permanent D-state; only a reboot clears it. (evidence:
  `k4evidence/dmesg_repro2.txt`
  line 916, `k4probe.img.repro2` the exact panicked pool image). **Root
  cause (traced in the C sources, `dsl_deadlist.c` ~L496-508, not the
  earlier "empty tree" inference):** C's insert needs the entry
  *strictly before* the blkptr's birth txg — on an exact `avl_find` match
  it takes `AVL_PREV`, so a **lone entry AT the birth still panics**. The
  repro chain: dd write → first sync extends the dnode array → new objset
  root block → `dmu_objset_write_done` (dmu_objset.c:1541) kills the *old*
  root block (birth 1) → `dsl_dataset_block_kill` (`1 <= ds_prev_snap_txg`
  = 1) → `dsl_deadlist_insert` → our seeded tree `{1 → bpobj}` →
  `AVL_PREV` of the sole entry = NULL → PANIC. **C's real invariant:** a
  head's deadlist must hold an entry with `dle_mintxg < ds_prev_snap_txg`;
  at pool create C seeds `0` (the origin snapshot's `ds_prev_snap_txg = 0`,
  via `dsl_deadlist_add_key`, `dsl_dataset.c:1837`), leaves the **snapshot's
  deadlist empty** (no bpobj allocated), and stamps every clone's
  `ds_prev_snap_txg = origin->ds_creation_txg` (`dsl_dataset.c:1217`).
  **Fix (this change, `dsl/pool.rs`):** seed the root's (obj 17) and `$ORIGIN`
  head's (obj 21) deadlists with key `"0"` → bpobj 28/29; the origin
  snap's deadlist (obj 22) stays an **empty ZAP** and its seed bpobj
  (obj 30) is no longer allocated (object graph is now 1..=29); `create_dataset_new`
  seeds children with key `"0"` and stamps `ds_prev_snap_txg` = the origin
  snap's `ds_creation_txg` (1), not the create txg — both on-disk bonus and
  in-memory mirror. `create_with_config_seeds_the_deadlists` pins the new
  layout (`{0→bpobj}` on 17/21, **no entry** on 22); `cargo test -p
  oxidefs-zfs` green (774). **Live validation (2026-09-27, reboot-cleared
  kernel):** `tests/parity/k4probe_defect4.sh` — k4p3 (root): import ONLINE,
  real `zfs` fstype, 4 MiB dd/cmp round-trip, then **`zfs snapshot k4p3@snap1`
  + `zfs destroy k4p3@snap1` both rc=0** (exercises
  `dsl_deadlist_add_key`/`clone`/`move_bpobj`/`merge`); k4p4 (data +
  data/nested): same gates on the child + `zfs snapshot k4p4/data@snap1` +
  destroy rc=0; **0 failed checks**. The pre-handoff "snapshot/destroy will
  crash" concern was re-traced and is **not a risk** in this layout:
  `dsl_deadlist_move_bpobj` only drops entries with `dle_mintxg >=
  ds_prev_snap_txg`, so the seed key 0 survives into the merge target and
  `insert_bpobj` always finds a predecessor below the merged birth. `zdb`
  remains unusable as an oracle in this fork (no pool lookup for imported
  pools, no image-file open) — the live probe supersedes it. **Re-validated
  on the current tree (2026-11-10):** freshly built `target/debug/{ofs,opool}`
  → `k4probe_defect4.sh` green (k4p3 root + k4p4 child/nested, 0 failed
  checks, incl. the previously-fatal 4 MiB dd and snapshot/destroy on live C
  2.4.4) and the full `k4_matrix.sh` **66 pass / 0 fail / 0 invalid** (a
  superset of the 62/0/0 baseline — the A→B G3.3 data-plane checks landed
  since); dmesg clean, no D-state tasks, no residual pools.

**Known open:** (the live-C **write** path of an OxideFS pool was **blocked
by Defect #4** — **CLOSED 2026-09-27:** Defect #4 is live-validated by
`tests/parity/k4probe_defect4.sh` (above) and the matrix re-run is **62 pass
/ 0 fail / 0 INVAL** — the 47/3/3 baseline's 3 `zfs mount` FAILs + 3 I/O
INVALs, both pre-ZPL-landing artifacts, have flipped to PASS; the harness now
also accepts C's import auto-mount instead of false-failing on `zfs mount`
's rc=1 "already mounted"). Also still 0 by design (MVP-acceptable): the
dataset bonus `ds_referenced_bytes` / `ds_compressed_bytes` /
`ds_uncompressed_bytes` (the root fs has no data objects; `cctrl` shows USED
≫ REFER with the delta in $MOS). Gates 2–3 (§4) close on this validation +
matrix re-run.

### 3.10 G4 (P1, parity) — id allocation must reuse holes (C `dmu_object_alloc`)
**Current:** `c_root_superblock` seeds `next_objset_id = max_objid + 1`; runtime
`Objset::next_object` is a monotonic counter. C's `dmu_object_alloc_impl` scans the
dnode array for **sparse** blocks and **reuses holes** (destroyed objects). After
importing a C pool with holes, OxideFS hands out different ids than C would
(divergence of the *id set*, not just the cursor — C re-uses, OxideFS skips).
**Work:** import seed = highest **used** id + 1 **only if** there are no holes
below; otherwise hand out the lowest hole first (scan of the `objects` registry,
which already enumerates used ids from the dnode array). Same for dataset/objset
ids from the pool-dir ZAP.
**Verify:** C pool with holes (create 3 objects, destroy 1 middle one, export) →
oxide `open_from_c_root` → next object id == the hole; cross-check with C's
`zdb`-derived id map; unit test `import_seeds_next_id_from_holes`.
**Status (2026-10-13): ✅ DONE (code + unit tests; the live-C `zdb` cross-check
is folded into G2's in-session I/O re-validation).** The lowest-free scan
`dmu_object_alloc` semantics are the shared primitive `dmu/space.rs::next_free_id`
(5 tests: empty / contiguous-extend / lowest-hole / gap-below-first / lowest-of-
several). `c_root_superblock` seeds `next_objset_id = next_free_id(&used_ids)`
over the dnode-array `objects` registry (`dsl/pool.rs:5936`), and the runtime
`Objset::next_object` reuses holes the same way (`dmu/objset.rs:706`) — so an
imported pool with a hole at 2 re-seeds to 2, not `max + 1` (4). Proven by
`import_seeds_next_id_from_holes` + `next_object_reuses_holes_left_by_freed_
objects` (both green in the workspace suite).

### 3.11 G5 (P2, optional/deferred)
- **Deferred / log space-map state:** ✅ **Conformance note + decode-acceptance
  test done (do not implement).** C's pools carry `ms_unflushed_phys` + log
  space maps (seen in `zdb_ctest.txt`); OxideFS neither writes nor consumes
  them. **Conformance note (why ignoring is safe):** C persists these **only**
  when `SPA_FEATURE_LOG_SPACEMAP` is active — (a) a log-space-map ZAP in the
  MOS (`DMU_POOL_LOG_SPACEMAP_ZAP`, `<txg, log-space-map object>`), and (b) a
  per-vdev `ms_unflushed_phys` **object** (a `DMU_OTN_UINT64_METADATA` array of
  `msp_unflushed_txg`), addressed from the vdev top ZAP
  (`VDEV_TOP_ZAP_MS_UNFLUSHED_PHYS_TXGS`; `metaslab.c:
  metaslab_update_ondisk_flush_data`). C flushes these into the main space maps
  on sync and **destroys** them on export (`spa_unload_log_sm_flush_all`,
  `spa.c`), so the **main space maps are the durable truth**. OxideFS's A→B
  import reads only the MOS dnode array (object registry) + the main space maps
  + the pool dir `root_dataset`; it accepts the unflushed object by id but
  **never decodes its body**. **Pinned** by
  `c_import_accepts_a_log_spacemap_unflushed_object` (`dsl/pool.rs`): a C MOS
  carrying the unflushed object (live body) imports cleanly, lands in the
  registry, and the next-id seed stays lowest-free (G4).
- **Weighted metaslab allocation:** keep MVP lowest-with-space; the allocation
  *offset* may differ from C's choice — allowed by the hard requirement (no
  double-allocation), document it.
- **Housekeeping:** commit §3.6 hunks; delete/keep-a-changelog note for the
  `DmuSuperblock.space` legacy path (still needed for pre-K9 pools).

---

## 4. Checking (green gate) — current state per gate

**Gate — K9 is done when ALL of the following hold:**
1. **A→B import** of a C-created pool: `opool import` → `status` **ONLINE**;
   `ofs list` parity; file `dd`/`cmp`; nested datasets. — ✅ **PASSES NOW** (k4
   matrix A→B section: import/status/list/C re-import/cmp all green). — **BUT**
   read-only: extend with G3's write gate before calling it done.
2. **B→A write-back:** `opool create` + write + sync → C `zpool import` ONLINE;
   C `zpool status` reflects the write; a C write then OxideFS re-import shows no
   collision. — ✅ **PASSES NOW (2026-09-27):** matrix B→A (k4root/k4child/
   k4nest) — C import ONLINE, `zpool status` green, real `zfs` fstype, 4 MiB
   dd/cmp round-trip green on every shape; A→B half — C create + write, oxide
   import ONLINE + list, C re-import + mount + cmp (no clobber) all green.
   `zdb_ctest.txt` (earlier session) shows C *did* allocate through the oxide
   space maps (space-map objs 67/69/70, `smp_alloc` populated) — now backed by
   live I/O: the 2026-09-27 probe wrote 4 MiB through C onto the oxide pool
   and snapshot/destroy'd cleanly (Defect #4, §3.9 — **FIXED + LIVE-VALIDATED**).
   History: the 47/3/3 baseline's 3 `zfs mount` FAILs + 3 I/O INVALs pre-date
   the ZPL bootstrap landing (§3.9 Defect #3, since FIXED + live-validated);
   the 2026-09-27 live probe then wedged the kernel on Defect #4 on the first
   C write (the `run_bounded`-bounded harness cannot save it — the wedge is
   inside the kernel module); both defects are now fixed and the matrix
   re-run is 62/0/0.
3. **No double-allocation:** across a full A→B→A round-trip, OxideFS's
   metaslab/space-map allocation == C's (free within `ashift`). — ✅ **EVIDENCE
   NOW LIVE (2026-09-27):** the round-trip I/O that was blocked by G2's invalid
   evidence now runs — B→A 4 MiB C write onto the oxide pool (C allocating
   through oxide's space maps) + A→B oxide import of a C pool + C re-import,
   all green (62/0/0 matrix); no double-allocation observed (the hard
   requirement, per §3.11 — allocation *offset* may differ from C's choice,
   which is allowed).
4. **Id parity:** next object/dataset id after import == C's. — ❌ **NOT MET**
   (G4; `max+1` seed, no hole reuse).
5. **`cargo test --workspace` green.** — ✅ **PASSES NOW** (774 in `oxidefs-zfs`,
   0 failures; 2026-09-27 run, incl. the G1 + deadlist-seed parity tests).
6. **`tests/parity/k4_matrix.sh` green both backends.** — ✅ **62 pass / 0
   fail / 0 INVAL (2026-09-27, post Defect #4 fix):** all three B→A shapes
   (k4root/k4child/k4nest) import ONLINE, list green, real `zfs` fstype,
   4 MiB dd/cmp green; A→B import/status/list/write+cmp/no-clobber/teardown
   green. History: the 47/3/3 baseline (47 pass / 3 fail / 3 INVAL) pre-dated
   the ZPL bootstrap landing — its 3 FAILs were the B→A `zfs mount` (missing
   ZPL object set, §3.9 **Defect #3**, since FIXED + live-validated) and its
   3 INVALs the honestly-skipped B→A I/O; the subsequent 2026-09-27 probe
   wedged the kernel on **Defect #4** (deadlist seed, since FIXED +
   LIVE-VALIDATED). The harness now also accepts C's import auto-mount — a
   bare `zfs mount` on an already-mounted dataset returns rc=1 "already
   mounted" (a false failure) — so the mount gate is deterministic either way.

**Non-goals / deferred (explicit):** Edonr/Blake3 & Zstd codecs (unless a C pool
requires them — the MOS root here is LZ4/Fletcher4); log-spacemap /
`metaslab_unflushed_phys_t` write-path (G5); vdev expand/attach (K7); weighted
metaslab activation (G5). **Do not** "fix" the two pre-existing parity nits (ofs
REFER `0` vs `0B`; missing `zpool upgrade` banner).

**Resolved before finalizing (2026-09-23):** the prior "confirm fresh-pool
`metaslab_shift`/`metaslab_array` presence" question — answered: fresh C pools have
**zero space maps** (lazy), and the deployed Klaras binary uses the **shift-24
floor** (not in the stock in-tree source) — OxideFS's `metaslab_shift_for` matches
the deployed behavior (unit-tested vs the live module).

---

## 5. Risks carried into K9 (mitigations to verify are in place)

| Risk | Impact | Mitigation (verify present) |
|------|--------|------------------------------|
| **Retiring `DmuSuperblock.space`** re-lays the allocator | old OxideFS pools unreadable | Legacy-blob path retained (`persist` active only when `c_space` absent); gate each work item with the §4 oracles. |
| **Space-map bit packing is byte-critical** | silent double-allocation / corruption | §3.1 golden-decode + encode/decode identity tests (done); the real proof is G2's *valid* I/O re-run — do not trust the current session's I/O PASSes. |
| **Offset/id divergence** (not byte-identical cursors) | looks like a disparity | Gate on **no double-allocation** + **id parity** (G4), not cursor equality; document that allocation *offset* may differ but the *allocation set* must not overlap. |
| **Two C engines on one box** | interop flakiness | `swap_backend()` serialized, pool-ownership check, loop-device wipe on cleanup; interop tests last, root-only (`PLAN_integration_test_harness.md`). |
| **Environment drift hides regressions** (G2's false positives) | a "green" matrix that never touched ZFS | §3.9 preflight gate: ZFS-mount capability check; INVALID (not PASS) when unavailable. |
| **C reference ≠ deployed C** (Klaras fork; stock source vs deployed binary) | a plan written to source misses deployed behavior | Every C anchor in §2 verified against the tree **and** the live module where they differ (shift-24 floor, non-zero birth assert); prefer *observed* behavior for interop. |

**See also:** `PLAN_K8.md` §2 (K8a — the on-disk MOS K9 builds on),
`PLAN_integration_test_harness.md` (k4 matrix + I01/I02 execution),
`PLAN_binary_compatibility.md` (CI re-run of all binary-compat checks),
`PLAN_K2.md` (gate-3 DISCOVERED/IMPORTED), `tests/parity/k4_matrix.sh`,
`mos_deep.py`, `nvlist_xdr.py`, `label_compare.py` (the A→B / B→A oracles),
`zdb_ctest.txt` (C-side space-map evidence), `PLAN_K0.md`…`PLAN_K7.md` (the phases
K9 builds on).
