# K9 — C-pool-state + metaslab/space-map import & write (zero on-disk disparity)

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7-K9).
> **Prerequisite: K8a green** (`PLAN_K8.md` §2 — the on-disk MOS: `objset_phys_t` +
> ZAPs + `ub_rootbp`). K9 re-lays the **space model** on top of that C-shaped MOS and
> makes the **import** path read C's real pool state.
> **Target reference:** the C ZFS on this host is the **Klaras fork** at
> `/ssd/src/rust/zfs/` (sibling — read via `terminal`, not `read_file`/`grep`).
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
> `ofs create a2b/data2` `I/O error` root cause, 711 green), the full dnode
> array-block write-back + id-hole-reuse parity (G4) remain.** `cargo test
> -p oxidefs-zfs --lib` green (711). k4 matrix: 56 pass / 9 fail — see §4.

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
`oxidefs_fuse::spa_engine::tests::destroy_after_c_destroy_is_idempotent`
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
**Remaining (blocked by environment):** with ZFS mounting available, re-run the
matrix — the I/O round-trips must then run as real gates (the capable branch is
the pre-G2 logic, unchanged) and be cited as B→A I/O evidence; gate 2/3 in §4
close on that run.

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

### 3.11 G5 (P2, optional/deferred)
- **Deferred / log space-map state:** C's pools carry `ms_unflushed_phys` + log
  space maps (seen in `zdb_ctest.txt`); OxideFS neither writes nor consumes them.
  Low risk (C flushes on export) — add a conformance note + a decode-acceptance
  test, do not implement.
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
   collision. — ⚠️ **PARTIAL:** C import + `zpool status` + list green; the C-side
   write/read evidence is **invalid in the current session** (G2 — dd hit ext4);
   `zdb_ctest.txt` (earlier session) shows C *did* allocate through the oxide
   space maps (space-map objs 67/69/70, `smp_alloc` populated) — re-validate under
   G2.
3. **No double-allocation:** across a full A→B→A round-trip, OxideFS's
   metaslab/space-map allocation == C's (free within `ashift`). — ⚠️ **UNVERIFIED**
   end-to-end (blocked by G2's invalid I/O evidence; G3 required for the A→B half).
4. **Id parity:** next object/dataset id after import == C's. — ❌ **NOT MET**
   (G4; `max+1` seed, no hole reuse).
5. **`cargo test --workspace` green.** — ✅ **PASSES NOW** (705 in `oxidefs-zfs`,
   0 failures; 2026-09-23 run, incl. the two G1 tests).
6. **`tests/parity/k4_matrix.sh` green both backends.** — ✅ **42 pass / 0 fail /
   13 INVAL (environment)** (2026-09-23, post-G1+G2, rc=0): all product gates
   green (B→A create/import/status/list/destroy incl. the G1 destroy-after-C-
   destroy; A→B import/status/list/no-clobber/teardown). The 13 INVALs are the
   mount/I-O gates — **the 4 MiB I/O round-trips remain unverified until ZFS
   mounting is available** (G2 preflight reports this honestly; re-run then and
   cite as B→A I/O evidence for gates 2–3).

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
