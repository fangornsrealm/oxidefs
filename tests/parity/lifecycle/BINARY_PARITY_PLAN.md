# Binary Parity Plan — OxideFS `zpool create` vs OpenZFS 2.4.4 (klarasystems fork)

Status: **implementation in progress.** Component 0 (LZ4 + `blk_type`) landed
2026-11-05 (§1.6, 1303/0, commit `61d454c2`); Component 3 Item 2 (front-unit
sentinel) done 2026-11-04. The `create_pool` divergence is classified in §1.7
(2026-11-05): the DSL core is **in parity by count (28 = 28)** and the whole
remaining delta is ZAP/space-map objects + dnode geometry. Remaining components
pending. Every citation was verified against source on 2026-11-03.

## 1. Goal and the allowed-difference contract

**Goal.** A pool created by oxide must be **byte-for-byte identical** to a pool
created by C (`zfs-2.4.4`, klarasystems fork) with the same vdev geometry, pool
name, and shared payload — **except** at byte positions where C itself draws
from a random or wall-clock source. The test harness must **know exactly which
bytes** differ (an explicit mask table), and everything outside the mask must
be identical.

Wherever C's value comes from an RNG, a pointer, or the wall clock, **oxide
must use the same *class* of source** (per-run non-deterministic) — no
deterministic stand-ins. Two runs of C already differ on those bytes; a
deterministic oxide value is *more* different, not less (it is the one value
both C runs would reject).

### 1.1 Mask class (allowed to differ), with C source per field

| Field | C source (non-deterministic) | C citation |
|---|---|---|
| `pool_guid` / `top_guid` / `vdev_guid` (labels, config) | RNG at pool create; guid handed to `vdev_label_init` | `vdev.c:732` (`vd->vdev_guid = guid`); label write `vdev_label.c:1033` |
| `org.illumos:checksum_salt` (32 B pool-dir value) | `random_get_pseudo_bytes(zcs_bytes, 32)` | `spa.c:7316` |
| `mz_salt` in **every** ZAP block-0 header | pointer-derived: `((uintptr_t)db ^ (uintptr_t)tx ^ (dn->dn_object << 1)) \| 1` | `zap_micro.c:846-847` (`mzap_create_impl` L838-862) |
| `ds_guid` (each dataset, 8 B) | `random_get_pseudo_bytes(&dsphys->ds_guid, 8)` | `dsl_dataset.c:1199-1200` |
| `ds_fsid_guid` (each dataset) | `unique_create()` (56-bit) | `dsl_dataset.c:1197-1198` |
| `ds_creation_time` (each dataset, 8 B @ bonus offset 48) | `gethrestime_sec()` | `dsl_dataset.c:1201` |
| All wall-clock timestamps: uberblock `spa_timestamp`, history `when`, vdev `vdev_create_timestamp`, label timestamps | `gethrtime` / `time()` at sync | (sync path) |
| Time/txg-derived artifacts: `feature_enabled_txg` values, `cr_txg`, space-map `unflushed txg`, log-spacemap object ids/contents (one object per sync tick), uberblock ring txgs, `com.klarasystems:txg_log_time:*` entry `rrdd_time` | wall-clock sync ticks during create | (sync path; log-sm machinery is fork-specific) |
| vdev paths / pool name | harness-supplied | — |

### 1.2 Two-tier verdict

- **Tier A (raw bytes).** After applying the mask table above, the data region
  is byte-identical. Covers: the dir-tree object graph, dataset/dir bonuses
  (minus the masked fields), all ZAP contents (minus salts), every DVA, block
  sizes, checksums (digests of non-volatile content).
- **Tier B (decoded structure).** Artifacts C itself varies run-to-run —
  log-spacemap objects, `ms_unflushed`, space-map contents, uberblock ring,
  txg stamps — are compared **decoded** (C `zdb` on the C leg; oxide's reader
  on the oxide leg): same object multiset by type, same name→object wiring,
  same entries modulo normalized txg/time fields. A raw-byte mask is not
  sufficient for this tier because the *number and ids* of the objects vary
  with sync-tick timing.

**Not maskable (real parity targets):** DVA offsets (C block picking is
deterministic — `metaslab_block_picker` `metaslab.c:1771`,
`metaslab_df_alloc` `metaslab.c:1804`, cursor-based, no RNG); object numbering
of the deterministic object set; micro-ZAP block sizes; triplication offsets.

### 1.3 Verified ground truth (both sides, 2026-11-03)

C create sequence (`dsl_pool.c:480-565`, verified in order):
1. `dmu_objset_create_impl(META)` — object 0
2. `zap_create_claim(1)` — pool dir
3. `dsl_scan_init`
4. `dsl_dir_create_sync(root)` — root dir + childmap + props
5. `dsl_dir_create_sync($MOS)`
6. `dsl_dir_create_sync($FREE)` + `bpobj_alloc` (`free_bpobj`)
7. `dsl_pool_create_origin` (`dsl_pool.c:1169-1188`): create `$ORIGIN` head
   (`origin=NULL`), snapshot it, `dp_origin_snap` = that snapshot
8. `spa_feature_create_zap_objects`
9. `dsl_dataset_create_sync_dd(root_dir, NULL, dcp, 0, tx)` — `dsl_pool.c:546`
10. `dmu_objset_create_impl(ZFS)` (+ `zfs_create_fs`) → commit

**Key correction (verified in source this session):** step 9 passes
`origin = NULL`, but `dsl_dataset_create_sync_dd` substitutes
`if (origin == NULL) origin = dp->dp_origin_snap;` — `dsl_dataset.c:1188-1189`.
**The root dataset IS a clone of the origin snapshot**
(`ds_prev_snap_obj = origin snap`), the origin snap's
`ds_num_children` is incremented, and the two clone ZAPs are created: the
origin snap's `ds_next_clones_obj` (`DMU_OT_NEXT_CLONES`, 37) and the `$ORIGIN`
dir's `dd_clones` (`DMU_OT_DSL_CLONES`, 52), **each seeded with the root's
dsobj** (`zap_add_int`, `dsl_dataset.c:1253-1279`). The root's deadlist is a
`dsl_deadlist_clone` of the head's (seed key = origin-snap creation txg).
Oxide's current D5 wiring already matches this (`create.rs:315, 975-985,
276-277`; `99.03_D5_origin_snapshot_clones.md` measured C pool: head=45,
snap=48, `NEXT_CLONES`=58, `DSL_CLONES`=59 — keep, do not "fix" per the stale
"root has no origin" reading).

C `spa_create` epilogue (`spa.c:7052-7363`, after `dsl_pool_create`):
`ddt_create` → `brt_create` → `spa_history_create_obj` → `spa_config_object`
(packed-nvlist, `SPA_CONFIG_BLOCKSIZE`) → `DMU_POOL_CREATION_VERSION` →
`DMU_POOL_DEFLATE` → `bpobj_alloc(1<<14)` + `dmu_object_set_compress(OFF)` =
`sync_bplist` (`spa.c:7304-7314`) → **random 32 B salt** (`spa.c:7316`) →
props → commit → `txg_sync_start` + `txg_wait_synced` (final sync).

C ZAP mechanics (`zap_micro.c`, verified):
- `mzap_create_impl` L838-862: block 0 held from the dnode (starts
  `SPA_MINBLOCKSIZE` = 512 B); `mz_salt` pointer-derived (L846-847).
- Growth in `zap_lockdir_impl` **L674-688**: when a `zap_add` fills the last
  chunk, `newsz = db->db_size + SPA_MINBLOCKSIZE`; if `newsz` would exceed
  `zap_get_micro_max_size` (128 K default; 1 M with the fork's
  `large_microzap`) → `mzap_upgrade` to **fat** ZAP; else
  `dmu_object_set_blocksize(+512 B)`.
- Measured C fresh pool: **pool dir is FAT** (17 entries, 2 leaf blocks,
  pointer table `zt_shift 10`, `zap_salt 0xaff81923`); `feature_enabled_txg`
  ZAP = 3072 B micro. So micro block size grows **+512 B per entry-filled**
  and the pool dir ends fat, not 4 K.

C space maps (`metaslab.c`, verified):
- `metaslab_init` (L2879-2999): **"We only open space map objects that already
  exist. All others will be opened when we finally allocate an object for it."
  (L2907)** → space-map objects are allocated **lazily**; ids depend on first
  use + first-sync flush batch (measured: ms5/ms6 sm at 3/4; ms0-4 sm +
  `ms_unflushed` in the 263-268 sync-time batch; log-sm objects one per sync
  tick).
- Block picking is **deterministic** (cursor per alignment bucket,
  `metaslab.c:1771, 1804`).
- **Re-verified ground truth** (`scratch_probe/leg_0.img`, 128 MiB vdev,
  current ub txg 539, decoded with the fork's exact `spa.h`/`bitops.h`
  bitfield semantics on 2026-11-03):
  - The **first allocation is at virtual asize 0** (a contiguous run of 71
    512 B units, virtual `0..70`, in metaslab 0) — the earlier "unit 36 /
    asize 0x4800" reading is **stale** (older build / different vdev) and the
    "dnode-array block 0" phrasing does not apply: **this fork has no dnode
    arrays** (no `dn_objid`/`dn_next`), object 0's data is a single block.
  - The **root** (`ub_rootbp`, object 0) is a **`DMU_OT_OBJSET` (type 11)**
    block — an `objset_phys_t` with the **meta-dnode (object 0) embedded**
    (`os_meta_dnode`, `dmu_objset.c:392/686/1502`), **not** a dnode-array
    block. Measured: virtual unit **68** (offset 0x8800), `asize` 1 unit
    (512 B), `lsize` 4096, `psize` 512, **LZ4** (compress 15), **EDON-R**
    (cksum 7), level 0. `blk_prop = 0x800b070f00000007`.
  - Root **triplicated** at virtual units **68 / 32836 / 163846**
    (`spa_max_replication = 3`; replicas spread across metaslabs by the
    mg-rotor — the exact per-replica metaslab choice is the one placement
    detail still to pin from `metaslab_group_alloc`).
  - **MOS footprint:** 442 allocated 512 B units across 6 metaslabs
    (contiguous-from-0 runs: ms0 71, ms1 71, ms2 93, ms3 93, ms4 96, ms5 18;
    the two highest metaslabs are empty on a fresh pool). `zpool` reports
    `SIZE=112M ALLOC=128K` (metaslabs are 16 MiB here — 7×16 MiB floored;
    confirm `metaslab_shift` from the pool config before finalizing the count).
- **`blk_prop` / DVA bit layout — RESOLVED** (fork `include/sys/spa.h` +
  `bitops.h`, `BF64_GET_SB(x,low,len,shift,bias) = ((x>>low)&(2^len-1)+bias)
  << shift`), not the upstream layout:
  - **DVA word0**: `asize` = bits 0–23, ×512 (bias 0); `vdev` = bits 32–55.
    **DVA word1**: `offset` = bits 0–62, ×512; `gang` = bit 63.
    asize/offset are **virtual**; physical = virtual + 4 MiB
    (`VDEV_LABEL_START_SIZE`, `vdev_impl.h:560`).
  - **blk_prop**: `lsize` bits 0–15 (×512, bias 1); `psize` bits 16–31 (×512,
    bias 1); `compress` bits 32–38; `embedded` bit 39; `cksum` bits 40–47;
    `type` bits 48–55; `level` bits 56–60; `crypt` bit 61.
    For the root: lsize=4096 (logical), **psize=512 (the LZ4-compressed
    size)** — the earlier "0x0F00 doesn't decode" was a shift error; psize is
    simply the post-compression size.
  - **`DMU_OT`** (`dmu.h:173`): 10 = `DMU_OT_DNODE`, **11 = `DMU_OT_OBJSET`**,
    16 = `DMU_OT_DSL_DATASET`, 37 = `DMU_OT_NEXT_CLONES`, 52 =
    `DMU_OT_DSL_CLONES`. Compress enum: 15 = **LZ4**. Cksum: 7 = **EDON-R**.

Oxide current state (verified):
- `dsl/pool/create.rs:166-172` — `MetaslabGroup::from_geometry(None, ashift,
  metaslab_shift_for(vdev_size), 0, vdev_size)`: `metaslab_shift_for` carries a
  `KLARAS_MIN_SHIFT = 24` (16 MiB) floor. **C's `vdev_metaslab_set_size` for a
  128 MiB vdev also lands on 16 MiB metaslabs** (`zpool` `SIZE=112M` = 7×16 MiB),
  so the metaslab **size/count may already match** (both 8 metaslabs) — the
  prior "C's 7 vs oxide's 8" reading is stale; confirm `metaslab_shift` from
  the pool config, and drop this item if they agree.
- `dsl/pool/create.rs:183-184` — front-unit (asize 0) permanently reserved as
  a sentinel → first allocation at unit **1** (**C: unit 0** — the front unit
  IS allocated; the sentinel is the bug).
- `dsl/pool/create.rs:201-277` — fixed sequential ids 1..42
  (`pool_dir=1 … clones=42`), with `MOS_CONFIG_OBJ=23` pinned in
  `dsl/pool/layout.rs:39-43`; C's ids are allocation-driven
  (measured: root/`$ORIGIN` objects at 15/18/19 in oxide vs 45/48 in C).
- `dsl/pool/layout.rs:207-212` — `zap_block0(blocksize)` writes a **fixed 4 K**
  block 0 for every ZAP → `dn_blksize`/`asize`/`lsize` diverge from C's
  512 B-grown blocks for every micro ZAP.
- `dsl/pool/layout.rs:251-265` — `checksum_salt(name)` = deterministic FNV-1a
  over pool name (C: RNG, `spa.c:7316`).
- `dsl/pool/layout.rs:10` — `NAME_ZAP_SALT = 0x603d95c6a909b2e5` fixed;
  `zfsfs/abi.rs:52` — `ZFS_ZAP_SALT = 1` fixed (C: pointer-derived per ZAP).
- `dsl/pool/create.rs:923-985` — `ds_guid`/`ds_fsid_guid` hardcoded 1/2/3 for
  root/head/snap; `dsl/pool/records.rs:119-123` `next_guid()` is a plain
  counter (C: independent random draws, `dsl_dataset.c:1197-1200`).
- Tests pinning the above: `dsl/pool/tests/create.rs:27` (`root_dsobj == 15`),
  `:35` (`ds_dir_obj == 2`), `:36` (`ds_prev_snap_obj == 19`), `:39-41`
  (`datasets[&18]`/`[&19]`), `:266` (`want_salt = checksum_salt("tank")`);
  `zfsfs/fs/records.rs:399-410` `micro_zap_block0` (fixed salt + blocksize).
- Harness: `tests/parity/lifecycle/lc_bin.py` (`LABEL_START=4 MiB` L38-39,
  `in_label` L74-75, `block_word_diff` L82-97, `cmd_diff` L100-149 —
  LABEL/DATA classification only, **no mask today**);
  `lifecycle_stepwise.sh` (`--vdev=… --mode=compare`, `lc_compare_step`
  L242ff).

### 1.4 — 2026-11-05: fresh `leg_0.img` inventory + the LZ4/`blk_type` root cause

Re-decoded both step-`01_create_pool` legs with `lc_mos.py` (the verified
MOS-tree decoder; its `COMP_NAMES` now maps the fork's real `enum zio_compress`
and prints `comp=N(NAME)` + the data-block `type` field). This supersedes the
`scratch_probe` (txg 539) anchors above for the *current* fresh image.

**Fork `enum zio_compress`** (`include/sys/zio_compress.h:41`; the 7-bit
`blk_prop` field at bits 32–38, `SPA_COMPRESSBITS=7`): `0=INHERIT 1=ON 2=OFF
3=LZJB 4=EMPTY 5..13=GZIP_1..9 14=ZLE 15=LZ4 16=ZSTD`. **LZ4 = 15** (the fork
reorders vs upstream, where LZ4 = 4); **OFF = 2**.

**Fresh `leg_0.img` side-by-side (128 MiB single vdev):**

| | C (`zf/`) | OX (`ox/`) |
|---|---|---|
| best uberblock | `0x21800` (ring slot 6) | `0x20400` (ring slot 1) |
| version / txg | 5000 / **txg 6** | 5000 / **txg 1** |
| `ub_rootbp` | lsize 4096, psize 512, **comp=15 (LZ4)**, type=11 (OBJSET) | same comp/type, psize 512 |
| root placement | virt **0xa400** / 0x100a400 / 0x400ba00 | virt **0x0** / 0x3200 / 0x3400 |
| meta-dnode (obj 0) | type=10 **nlvl=2 nblk=3** indshift=17 | type=10 **nlvl=1 nblk=2** indshift=17 |
| MOS live objects | **33** (obj 1 + objs 32–63) | **41** (objs 1–41) |
| pool dir (obj 1) | **fat ZAP**: 3 LZ4 leaves @ 0x403800/403a00/404e00, `type`=1 | 3 × 16K blocks, **comp=OFF, `type`=0** |

**🔴 ROOT CAUSE of the LZ4 / byte-parity gap (new; more fundamental than any
§2 component): OX does not compress its MOS data blocks and does not set
`blk_type`.**

- Every C MOS **data** block (pool-dir leaves, ZAP blocks, `SPA_HISTORY`,
  config/`PACKED_NVLIST`, dnode-arrays, objset root) is stored **`comp=15`
  (LZ4)** with `psize < lsize`, and its `blk_prop` **`type` field = the object's
  type** (pool dir = 1, ZAP = 196 / 0xC4, `PACKED_NVLIST` = 3,
  `SPA_HISTORY` = 29, dnode-array / indirect = 10). This is **by
  construction**: the meta-objset branch sets
  `os->os_compress = ZIO_COMPRESS_ON` (`dmu_objset.c:648`), which in this fork
  resolves to LZ4 (`ZIO_COMPRESS_LZ4_ON_VALUE = ZIO_COMPRESS_LZ4`), and every
  blkptr carries `b_type = dn_type`. The MOS is **unconditionally** LZ4 — it
  does not depend on the pool default.
- Every OX MOS **data** block (pool dir, childmaps, props, snapmaps, clones,
  deadlists, `PACKED_NVLIST`, `SPA_HISTORY`) is stored **`comp=2` (OFF)** with
  `psize == lsize` and **`type = 0` (DMU_OT_NONE)**. Only the *structural*
  blocks OX writes through `write_mos_block` (dnode-arrays / indirects / objset
  root) come out LZ4 + typed; the ZAP / data-block writes take the uncompressed
  path and come out OFF + untyped.

**Code locations (the "OFF + type 0" path):**
- `dsl/pool/records.rs:98 write_plain_block` — `arc_write_replicas(…, ZioCompress::Off)`;
  the MOS data blocks (pool dir / childmaps / props / …) go through this or the
  equivalent dnode-commit path.
- `dmu/dnode/commit.rs:179 write_regular` — `arc_write_replicas(…, 0 /* type */, ZioCompress::Off)`;
  the comment "the block type stays the blkptr default (0) — this path carries
  the object type in the dnode's `dn_type`, not the block's `bp_type`" is
  **disproven by the C image** (C sets `blk_type` on every data block).
- The LZ4 + typed path that IS already correct: `dsl/pool/records.rs:68 write_mos_block`
  (`ZioCompress::Lz4` + `type_`), honored by `arc_write_replicas` (dnode.rs:112,
  which sets `bp.compress = effective.as_u8()` and `bp.type_ = type_`, with the
  12.5 % `lz4_stored_size` fallback to OFF).

**Fix direction (the real "LZ4 parity" target — do this before §2 sizing / §1
numbering):** route the MOS data-block writes (pool dir, ZAP leaves + pointer
table, childmaps, props, snapmaps, clones, deadlists, `PACKED_NVLIST`,
`SPA_HISTORY`) through the LZ4 path with the correct object `type_` — i.e.
`os_compress = ON` for the whole MOS. Then every MOS data block matches C's
`comp=15` + `blk_type`, and the 12.5 % fallback keeps genuinely-unkempt blocks
at OFF exactly as C does. Dataset (non-MOS) data is a separate matter (C leaves
it at the pool default; there is none at step `01_create_pool`), so
`write_plain_block` / `write_regular` stay correct **only** for dataset data.

**Other confirmed divergences (secondary to the above):**
- meta-dnode tree depth: C `nlvl=2/nblk=3` (level-1 indirect → 3 dnode arrays)
  vs OX `nlvl=1/nblk=2` (2 direct dnode arrays) — the 33 vs 41 object counts and
  the different id layout both flow from OX allocating a different set/shape.
- root placement: C virt 0xa400 (spread triplication) vs OX virt 0x0.
- ZAP format: C pool dir is **fat** (3 LZ4 leaves); OX pool dir is 3 16K
  uncompressed blocks (not a fat ZAP).
- txg count: C txg 6 vs OX txg 1 (different uberblock ring-slot population; the
  same ring, base 0x20000, 1 KiB slots).

### 1.5 — 2026-11-05: `lc_mos.py` finalized + the LZ4/type fix is NOT a one-line flip

`lc_mos.py` is now a working, reusable MOS-tree decoder; re-run on both step-
`01_create_pool` legs confirms the §1.4 side-by-side (C: 33 objects, obj 1 +
32–63, meta-dnode `nlvl=2/nblk=3`, fat ZAP, all MOS data blocks `comp=15`
(LZ4) + typed; OX: 41 objects, objs 1–41, meta-dnode `nlvl=1/nblk=2`, 3×16K
uncompressed pool-dir blocks, `comp=2` (OFF) + `type=0`). **One stale value
corrected:** OX's interior-block geometry is **`indshift=12` (4 KiB** interior
blocks, 32 child blkptrs) in **both** the meta-dnode and obj 1, whereas C is
**`indshift=17` (128 KiB** interior, 1024 child blkptrs) — a divergence the
earlier §1.3/§1.4 text missed (line 210 above says OX `indshift=17`; the OX
image is `12`). So OX's dnode trees are also shallower/wider than C's.

**The LZ4/`blk_type` fix (§1.4 "Fix direction") was attempted and REVERTED —
the tree is green (1303 passing) but the fix is a multi-part change entangled
with the space allocator + layout assumptions, and none of it is verifiable
without the C leg / byte-parity harness (not runnable in this sandbox). What
the attempt proved (record so the next session does not re-derive it):**

1. **Compression must be gated per-pool, not by objset id.** Keying on
   `dnode.objset == DMU_MOS_OBJSET_ID` (1) misfires: the `dmu::dnode` tests
   legitimately use `OS = 1` for a *dataset* (`PLAIN_FILE_CONTENTS`) dnode and
   break. The codebase's existing "C-model pool" signal is `sb.mos_copies()
   > 1` (the ditto-blocks flag, already used in `sync_block`) — gate
   `write_regular`'s compression on that (`Lz4` vs `Off`). The **type** half
   is universal and safe: C sets `BP_SET_TYPE(bp, dn->dn_type)` on *every*
   data block, so `write_regular` should stamp `self.phys().dn_type as u8`
   (replacing the hardcoded `0`) for both MOS and dataset blocks.
2. **`sync_block`'s growth test must use the *stored* size, not `lsize`.** The
   in-place-vs-reallocate branch (`dmu/dnode/commit.rs`) compares
   `lsize > prev.psize`; for a compressed block `prev.psize < lsize`, so it
   spuriously re-allocates + frees on *every* re-write, exhausting the tight 8
   MiB test pools (`NoSpaceLeft`). Compare `new_stored > prev.psize` where
   `new_stored = lz4_stored_size(data).unwrap_or(lsize)` for a LZ4 write
   (`lz4_stored_size` is `crate::compress::lz4`, already in the dnode scope).
3. **compress-then-allocate shifts the layout and is coupled to read-back
   offset arithmetic.** Reserving the block at its *stored* size (C
   compress-then-allocate) is the only self-consistent option (reserving `lsize`
   but freeing `prev.psize`=stored **leaks** `lsize-stored` per freed block,
   breaking the destroy free/leak tests). But the stored-size reservation moves
   where blocks land and breaks `seed_dir_bonus` (`dsl/pool/create.rs:1459`,
   `bonuslen != DSL_DIR_PHYS_SIZE → Error::Corrupt` — its
   `read_record_for_pack` offset arithmetic assumed the old layout), the vdev
   `used_space` invariant (`spa/tests/vdev.rs:152`), and the two destroy free/
   leak tests. **A clean fix needs the allocator, the reservation, the free
   size, and the read-back offset math to agree on one layout model, verified
   step-by-step against the C image** — i.e. it belongs in a focused session
   with `lifecycle_stepwise.sh --vdev=single --mode=compare` available, not an
   offline flip.

**Net:** the confirmed divergences (C LZ4+typed / fat ZAP / `indshift=17` /
meta-dnode `nlvl=2` / object ids 32–63 vs OX OFF+`type=0` / micro-ZAP-ish /
`indshift=12` / `nlvl=1` / ids 1–41) stand as the target; the *mechanical*
LZ4/type piece is understood down to the three sub-fixes above but must be
landed with the parity harness in the loop.

**SUPERSEDED — see §1.6 (same day): the fix landed, and the suite is green.**

### 1.6 — 2026-11-05: Component 0 (LZ4 + `blk_type`) LANDED — supersedes the §1.5 "REVERTED" state

The §1.5 deferral is superseded: the full compress-then-allocate model is in
the tree and `cargo test -p oxidefs-zfs` is 1303/0. What landed — the three
§1.5 sub-fixes, completed, plus the two entangled corrections §1.5 could not
see:

1. **Per-pool compression gate (§1.5 #1)** — `write_compression()`
   (`dmu/dnode/commit.rs`): MOS + `sb.mos_copies() > 1` → LZ4; dataset / legacy
   single-copy pools → off (the `dmu::dnode` tests' `OS = 1` dataset dnodes
   stay uncompressed, exactly the misfire §1.5 #1 flagged). `dn_type` is
   stamped on every data block (C `BP_SET_TYPE(bp, dn->dn_type)`), including
   spill blocks.
2. **Stored-size growth test (§1.5 #2)** — `sync_block` now compares the new
   *stored* size against the old **reservation** (`reserved_bytes(prev.blk_dva[0].asize)`
   — C re-tests/frees at the DVA's *persisted* asize, not `prev.psize`), and
   the in-place branch carries the original asize forward, so a shrink-in-place
   never under-frees the reservation.
3. **Compress-then-allocate reservation (§1.5 #3)** — reserve the stored size
   (no `lsize − stored` leak per free), free old replicas at their reserved
   size; `arc_write_replicas` (`dmu/dnode.rs`) takes an explicit `asize`
   (C `DVA_SET_ASIZE` = `reserved_bytes(stored)`); the pool write paths
   (`dsl/pool/records.rs`) pass `reserved_bytes(stored)`.
4. **Entangled corrections (new, not in §1.5):**
   - `create.rs` repack: a dnode-array block that re-allocates at a fresh
     offset (LZ4 shrank/grew the stored block past the old reservation) must
     refresh every C-view slot packed in it to the block's **current** blkptr —
     a stale `c_views` entry pointed at the now-freed offset, and a later
     in-place C-view write clobbered a re-purposed allocation (`Corrupt` on the
     next `Objset::open`).
   - `croot.rs` A→B import: `DmuSuperblock::new` defaults `mos_copies` to 1,
     but the root's non-empty DVA count is the durable `mos_copies` (C
     `os_copies = spa_max_replication(spa)`) — restore it. Leaving it 1 made
     the A side re-write triplicated *compressed* MOS blocks as one
     uncompressed replica, taking `sync_block`'s growth branch (+128 KiB
     allocated, 3×4 KiB freed — the exact 118 784 B / 29-unit leak that broke
     `a_to_b_write_path_frees_and_destroys_a_dataset`). Non-ditto pools are
     unaffected (1 DVA → stays 1).
   - `spa/tests/vdev.rs`: the `zpool add` config-nvlist rewrite is C
     free-old-reservation + allocate-fresh-at-new-stored-size (in-place applies
     only within a txg), so used space legitimately **grows** — the old
     invariance assertion ("fixed block size" hypothesis) was never C behavior;
     the re-import now asserts the post-adds value (the space map is durable).

Validation: `cargo check -p oxidefs-zfs --all-targets` clean (no
errors/warnings); `cargo test -p oxidefs-zfs` 1303 (lib) + 6 + 6 + 3 + 6
passed / 0 failed, incl. the `a_to_b_write_path_frees_and_destroys_a_dataset`
and `c_origin_shared_empty_bpobj_decrements_and_frees_only_at_zero` pins. NOT
yet re-verified: the C-leg byte-parity decode (`lc_mos.py` on a fresh
`leg_0.img` pair) — the §1.4 shape targets (C LZ4+typed / fat ZAP /
`indshift=17` / `nlvl=2` / ids 32–63) stand until a harness re-run on the
fixed binary confirms which of them this fix closes.

### 1.7 — 2026-11-05: `create_pool` divergence CLASSIFIED — *REVISED*: DSL core in parity; the ENTIRE object-count delta is SPACE_MAP (8 vs 1)

> **ERRATUM (2026-11-05):** The first version of this section was built on a
> bug in `lc_mos.py`'s meta-dnode walker: for `dn_nlevels==2` it only
> followed `dn_blkptr[0]` and read its first 2 children, so the C leg (meta
> dnode nlvl=2, nblk=3) decoded only objects ≤ 63. The "33 C objects",
> the class table (ZAP_M 5 vs 10, UINT64_M 0 vs 1, OBJ_ARR 0 vs 1,
> SPACE_MAP 0 vs 1) and the "C is lazy / OX over-creates ZAPs" narrative in
> that version were all **artifacts of the bug** and are superseded below.
> The walker fix + `lc_zap.py` ZAP decoder are committed (`fd2e8164`).

Component 0 is in the tree; the stepwise harness (`--vdev=single --mode=compare`,
both legs 128 MiB, both rc=0) was re-decoded with the fixed `lc_mos.py`
(+ `lc_zap.py` for ZAP contents). The first data-region divergence is still
`create_pool` (94 blocks: 20 label + 85 data), and **all 20 steps report the
same first divergence** — consistent with a single structural root, not a
per-step bug. This is *not* a single-field bug; it reduces to the items below.

**Decoded inventories (128 MiB vdev, `leg_0.img`).**

| | C leg (`zf`) | OX leg (`ox`) |
|---|---|---|
| uberblock | `offset=0x21800` `version=5000` `txg=6` | `offset=0x20400` `version=5000` `txg=1` |
| `ub_rootbp` | lsize=4096 psize=512 comp=15(LZ4) type=11(OBJSET); 3 ditto DVAs (virt 0xd400 / 0x100d400 / 0x400d200) | comp=15 type=11; 3 ditto DVAs (virt 0x0 / 0x800 / 0xa00) |
| meta-dnode | type=10 nlvl=**2** nblk=**3** indshift=17 maxblkid=8 used=0x3c00 | type=10 nlvl=**1** nblk=**2** indshift=17 maxblkid=1 used=0x8fb0 |
| live objects | **48**: obj 1 + objs **32–63** + **128–140** + **256–257** (gaps at 2–31, 64–127, 141–255) | **41**: obj 1 + objs **2–41** (dense) |

**Type multisets — every class is in exact count parity EXCEPT SPACE_MAP.**

| class | C | OX | delta |
|---|---|---|---|
| OBJ_DIR(1) | 1 | 1 | — |
| DSL_DIR(12) | 4 | 4 | — |
| DSL_PROPS(15) | 4 | 4 | — |
| CHILD_MAP(13) | 4 | 4 | — |
| BPOBJ(5) | 4 | 4 | — |
| DSL_DATASET(16) | 2 | 2 | — |
| SNAP_MAP(14) | 2 | 2 | — |
| DEADLIST(50) | 3 | 3 | — |
| NEXT_CLONES(37) | 1 | 1 | — |
| DSL_CLONES(52) | 1 | 1 | — |
| SPA_HISTORY(29) | 1 | 1 | — |
| PACKED_NVLIST(3) | 1 | 1 | — |
| ZAP_M(196) | 10 | 10 | — |
| ZAP_UINT64_M(195) (ms_unflushed, 128 K) | 1 | 1 | — |
| OBJ_ARR(2) | 1 | 1 | — |
| **SPACE_MAP(8)** | **8** (134–140, 256–257; data in 134/139/140/256/257, empty 135/137/138) | **1** (obj 41, with data) | **+7 = the entire 48-vs-41 count gap** |

C leg details: obj 1 = OBJ_DIR (3×16 K LZ4 leaves — the fat pool dir);
feature ZAPs 51/52/53; **zapified root dataset = obj 54** (ZAP_M, bonus 320);
**AVZ/vdev_zap_map = 128** with per-vdev ZAPs **129/130/131** (all created,
**empty — no data block, `used=0`**); OBJ_ARR 132; log_sm_zap 133 (empty);
ms_unflushed 136. Note C's space-map set spans non-contiguous ids (134–140,
then 256–257) — consistent with lazy per-flush creation (see root cause).

**Pool directory (obj 1) — 17 entries, identical names on both legs.**
Identical scalar values: `creation_version=5000`, `deflate=1`,
`com.klarasystems:txg_log_time:{minutes,days,months}`, 32 B
`org.illumos:checksum_salt` (different bytes per leg — allowed). Object
values differ only by id assignment: `root_dataset` C→32 (a DSL_DIR; the
zapified root dataset itself is obj 54) vs OX→2 (root ds is obj 15);
`vdev_zap_map` C→128 vs OX→32; `log_spacemap_zap` C→133 vs OX→33. (Full
17-entry decode pending the `lc_zap.py` fat-leaf fix; 13 of 17 verified.)

**The 3 per-vdev ZAPs are NOT 3 vdevs.** `vdev_construct_zaps`
(`vdev.c:3613`, called from `spa_sync_config_object`, `spa.c:10296`,
unconditionally) creates **leaf + top + root (AVZ_V2)** ZAPs per vdev; a
single file vdev therefore contributes exactly 3, and both legs have exactly 3.

**Space-map count root cause (the headline delta).** C uses the
Klaras/Delphix **log-spacemap model** (`spa_log_spacemap.c`):
space maps are **per-txg-flush log space maps**, lazily allocated (a new
`sls_sm_obj` only when a metaslab has unflushed data to commit, 128 K,
`DMU_OTN_UINT64_METADATA` for `ms_unflushed`) → 8 maps at this txg, some
still empty. This is NOT one-per-metaslab: for 128 MiB, C's metaslab sizing
(`vdev_metaslab_set_size`: min 16 / max 200, `default_ms_shift=29`,
`max_ms_shift=34`) yields 16 metaslabs of 8 MiB. OX has no dedicated
space-map/metaslab-on-disk module — it writes a **single whole-vdev space
map** (obj 41, `word[2]=839680` ≈ whole vdev) via the generic object path;
the write site is not yet located (search by dnode type 8 / 320-byte bonus
writer in `dsl/pool/create.rs` / `metaslab/`).

**The remaining deltas (revised).**

1. **(a) SPACE_MAP count 8 vs 1** — C's lazy log-spacemap flushes vs OX's
   single eager map. *Headline; largest item.``
2. **(b) Object-id assignment** — C gapped 1, 32–63, 128–140, 256–257
   (chunk allocator boundaries 0–127 / 128–255 / 256–383, consistent with
   `dmu_object_alloc_chunk_shift=7`) vs OX dense 2–41.
3. **(c) ZAP materialization** — C leaves AVZ/vdev/log-sm ZAPs **with no
   data block** at create (empty `used=0`); OX eagerly writes 4 K micro
   leaves (OX AVZ 32 has 3 entries `22→34, 23→35, 24→36`; vdev top ZAP 35
   has `ms_unflushed_phys_txgs→37`). Target: materialize on first mutation.
4. **(d) Meta-dnode tree shape** — C nlvl=2/nblk=3 vs OX nlvl=1/nblk=2
   (driven by max object id: 257 needs the L1; 41 fits in the root block).
5. **(e) Object-dnode `indshift`** — C=17 vs OX=12; a one-byte-per-dnode
   delta.
6. **(f) ZAP leaf sizing** — C 16 K leaves; OX mostly 4 K.
7. **(g) Uberblock offset/txg + first-allocation placement** — at `0x400000`
   C stores a PACKED_NVLIST, OX stores the MOS root block.

**Source facts (both sides).**

C fork (`~/zfs`):

- `zfs_default_ibs = DN_MAX_INDBLKSHIFT = 17` (`dnode.c:83`); `dnode_allocate`
  does `if (ibs == 0) ibs = zfs_default_ibs` → **every** C object dnode
  carries `dn_indblkshift = 17`. Bounds `DN_MIN_INDBLKSHIFT=12` /
  `DN_MAX_INDBLKSHIFT=17`, `DNODES_PER_BLOCK=32` (`dnode.h:63-118`).
- Object-id allocation is a per-CPU **chunk allocator**
  (`dmu_object_alloc_impl`, `dmu_object.c`; `dmu_object_alloc_chunk_shift=7`
  → 128 slots/chunk) with a sparse-L1 hole search
  (`dnode_next_offset(DNODE_FIND_HOLE, minlvl=2, blkfill=8)`) — the likely
  mechanism behind C's 32–63 gap (still being traced when the session ended).
- Object 0 = meta-dnode (`DMU_META_DNODE_OBJECT=0`, `dmu_objset.h:206`);
  object 1 = pool dir (`DMU_POOL_DIRECTORY_OBJECT=1`, `dmu.h:382`).

OX (`oxidefs-zfs`):

- Object-dnode `indshift` default **12**: `DnodePhys::zeroed()`
  (`phys.rs:136`); `Dnode::allocate`/`reallocate` (`allocate.rs:17/53`) never
  set it — the concrete root of (e). The geometry machinery already honors
  per-dnode shifts elsewhere (`indblksize(phys)` at `allocate.rs:158`,
  `io.rs:200`, `commit.rs:462`), so the codebase supports non-12 shifts.
- Meta-dnode builder (`create.rs:1296`): sets `dn_indblkshift=17` explicitly;
  `dn_nlevels=1` when `n_blocks <= DN_MAX_NBLKPTR(3)` else `dn_nlevels=2`
  with one 128 K interior — the concrete root of (d).

**Regression risk (why (e) was NOT landed).** The dnode tests pin **4 K
interiors** for default-shift dnodes: `dnode/tests/commit.rs:45`
(`dn_used = 33*DBLKSZ + 2*IND_BLOCKSIZE`), `commit.rs:64` (iterates
`IND_BLOCKPTRS`=32), `dbuf.rs:406` (hole-size assert `IND_BLOCKSIZE`).
Flipping the default 12→17 regresses those; (e) needs its own focused
increment **with** those test updates. `zpl_fixture.rs` is fixed
`include_bytes!` goldens — unaffected by shift changes.

**Decision.** Capture the classification + the next-increment plan instead of
landing the marginal, regression-risky indshift flip and muddying the clean
green baseline (1303/0).

**Next increment (in leverage order, REVISED).**

1. **SPACE_MAP count 8 vs 1 (a)** — locate OX's single space-map write site
   (type-8 object, 320-byte bonus; search by dnode type in `dsl/pool/create.rs`
   meta-dnode builder / `metaslab/` — OX has no `space_map`/`metaslab`
   symbol), then adopt C's log-spacemap model: per-flush lazily-allocated
   128 K maps, matching C's data/empty pattern (5 with data, 3 empty at
   create). `spa_log_spacemap.c` + `metaslab_update_ondisk_flush_data`
   (`metaslab.c:6343`) are the C references.
2. **ZAP materialization timing (c)** — make OX leave AVZ/vdev/log-sm ZAPs
   with **no data block** at create (C behavior) instead of eagerly writing
   4 K empty micros; materialize on first mutation. AVZ/vdev/link-ZAP code
   paths in `vdev.c:3613` / `spa.c:10296` for the C reference behavior.
3. **Object-id assignment (b)** — replicate C's gapped sequence
   (1, 32–63, 128–140, 256–257) via the same chunk allocator
   (`dmu_object_alloc_impl`, `dmu_object_alloc_chunk_shift=7`) — allocation
   order must match so ids land in the same chunks (Component 1).
4. **Meta-dnode tree shape (d)** — matches C nlvl=2/nblk=3 automatically once
   max object id ≥ 1024-dnode-array granularity is driven by (b)
   (Component 3). Do not hand-tune; it is a consequence of the id range.
5. **Object-dnode `indshift` 12→17 (e)** — set in `Dnode::allocate` /
   `reallocate` to `DN_MAX_INDBLKSHIFT`, **with** the 4 K-interior test
   updates (`dnode/tests/commit.rs:45,64`, `dbuf.rs:406`).
6. **ZAP leaf sizing (f)** — C 16 K leaves; OX 4 K (Component 2).
7. **Uberblock offset/txg + placement (g)** — lowest leverage; revisit after
   the structural items land.

**Tooling caveats (carry forward).**

- Always re-verify inventories with the fixed `lc_mos.py` (post `fd2e8164`);
  the pre-fix "33-object C" counts anywhere else in this plan are stale.
- `lc_zap.py` **micro decode is reliable; fat-leaf decode is known-buggy**
  (pool-dir leaf 2 shows only 4 of 8 entries, one uint value garbled) — do
  not trust fat ZAP content until fixed.
- The zapified **root dataset is a separate ZAP_M object** (C=54, OX=15)
  distinct from the `root_dataset` pool-dir entry (a DSL_DIR: C=32, OX=2).

Verification after any change: `cargo check -p oxidefs-zfs --all-targets`
clean → `cargo test -p oxidefs-zfs` (1303+/0) → harness re-run → `lc_mos.py`
decode of both legs to confirm the specific delta closed.

## 2. Components

### Component 3 — Geometry & placement (do first)

C refs: `metaslab.c:1771/1804/2907`; measured anchors above.

1. **Metaslab count:** `create.rs:166-172` — derive the group from C's
   **data-region size** (7 metaslabs in the measured 8-metaslab-shift case),
   not the full vdev size.
2. **Front-unit sentinel — DONE (2026-11-04).** `create.rs`/`croot.rs` no
   longer reserve asize 0; asize 0 is the first real allocation, exactly as in
   C (solved via the offset+1 slot encoding below, not by consuming unit 0).
   The `(0,0)` "no replica" sentinel is preserved; every `[(u64,u64);3]`
   producer encodes a live DVA as `(vdev, offset+1)` and decodes `offset-1`
   (`alloc_block_replicas`/`free_block_replicas`/`arc_write_replicas` /
   `replica_offsets`, plus the raw-offset callers in `create.rs`,
   `dmu/dnode/commit.rs` GROW/INPLACE, and `tests/import.rs`).
   `create_installs_the_c_space_allocator` passes (asize 0 allocated); full
   suite green (1303/0); harness `01_create_pool` confirms both legs now
   allocate virtual unit 0 (first data block at physical `0x400000`).
   *Scope note:* this satisfies **Item 2's mechanism** only. The Component 3
   acceptance (every block's DVAs/asizes match C; `metaslab_count` /
   `metaslab_array` match on import) still requires items 1, 3, and 4.
3. **Allocator-cursor parity:** replicate C's deterministic
   `metaslab_block_picker`/`metaslab_df_alloc` cursor behavior (per-alignment
   bucket cursors, allocation rounding) so the **first** MOS allocation lands
   at C's asize. **Verified anchor (2026-11-03, 128 MiB vdev): first
   allocation at virtual unit 0; the root (`DMU_OT_OBJSET`, embedded
   meta-dnode) at virtual unit 68** — the earlier "unit 36" reading is stale
   and the "dnode-array block" phrasing does not apply to this fork (no dnode
   arrays). The per-metaslab contiguous-from-0 runs (71/71/93/93/96/18 across
   ms0..ms5) are the parity target; the mg-rotor's per-replica metaslab choice
   (root at ms0+68 / ms1+68 or ms2+68 / ms5+6 — depends on the confirmed
   metaslab size) is the one placement detail still to pin from
   `metaslab_group_alloc`.
4. **Triplication offsets:** verify oxide's ditto mapping reproduces C's
   `vdev_ditto_map` offsets for every (offset, size) reserved.

Acceptance: for a fresh single-vdev pool, every block's DVAs (all replicas)
and asizes equal C's, and `metaslab_count` / `metaslab_array` entry counts
match on import.

### Component 2 — Micro-ZAP sizing

C refs: `zap_micro.c:838-862` (create), `:674-688` (growth/upgrade); measured
pool dir = fat.

1. Replace `zap_block0(blocksize)` (`layout.rs:207-212`) with C-sized block 0:
   **512 B** (`SPA_MINBLOCKSIZE`) micro header + entry space; `dn_blksize` =
   512 B at creation.
2. `+512 B` per `zap_add` that fills a chunk (C `zap_lockdir_impl`
   L674-688): `dmu_object_set_blocksize(+512)` semantics at every ZAP write
   site (dir childmaps, props, snapnames, `next_clones`, `dd_clones`,
   `vdev_zap_map`, log-sm zap, history, config, feature tables).
3. Cap at `zap_get_micro_max_size` (128 K; 1 M if `large_microzap`) →
   `mzap_upgrade` to fat. The **pool dir must end fat** (measured: 17
   entries, 2 leaf blocks, `zt_shift 10` pointer table) — reproduce C's
   fat shape, not a 4 K single block.
4. `MzapHeader::micro` (`zap/abi.rs:203-213`) salt parameter: per-ZAP value
   from the Component-4 random source (see below).
5. Update `zfsfs/fs/records.rs:399-410` `micro_zap_block0` (fixed salt +
   blocksize) to the same sized path.

Acceptance: for every micro ZAP, `dn_blksize == lsize == asize == C's`; block
bytes identical after salt masking; pool dir fat shape (leaf count,
`zt_shift`) identical.

### Component 1 — Object numbering (allocation-order driven)

C refs: `dsl_pool.c:480-565`, `dsl_dataset.c:1176-1290`, `spa.c:7052-7363`,
`metaslab.c:2907`; measured C ids (99.03): root/`$ORIGIN` at 45/48 vs oxide's
15/18/19.

1. **Stop hardcoding** `create.rs:201-277`. Drive ids from the exact C
   allocation sequence, including the objects C allocates *between* the named
   ones:
   - DMU internals: dnode-array blocks and ind blocks allocated by
     `dmu_object_alloc`/`dmu_object_set_blocksize` (type `DMU_OT_DNODE`) —
     these are what push C's ids past 40 by the time `$ORIGIN` is created.
   - Per-dataset: `snapnames` ZAP, deadlist (+ seed bpobj,
     `dsl_deadlist_alloc`/`bpobj_alloc`), and for the root: `next_clones` +
     `dd_clones` + cloned-deadlist seed bpobj (`dsl_dataset.c:1253-1279`).
   - `spa_create` epilogue order (history, config, creation version, deflate,
     `sync_bplist` — `spa.c:7304-7314`) — **before** the final sync.
2. Keep the `$ORIGIN` bookkeeping as-is (verified correct, §1.3) — only its
   *position in the id sequence* changes.
3. Space-map objects stay **lazy** (C `metaslab.c:2907`): allocate on first
   use + first sync flush, never up front — their ids are Tier-B (sync-tick
   dependent) and must not be pinned.
4. Remove/relax `MOS_CONFIG_OBJ = 23` (`layout.rs:39-43`) and any other
   id-pinned constants once ids are allocation-driven.

Acceptance: after masking, `zdb -dddd` (C leg) vs oxide's decoded dump: same
object multiset by type; same name→object wiring; every deterministic object's
id equal.

### Component 4 — Salt/GUID sources (per-run non-deterministic)

| Value | From | To (C class) |
|---|---|---|
| `checksum_salt` 32 B | FNV-1a over name (`layout.rs:251-265`) | 32-byte random draw (C `random_get_pseudo_bytes`, `spa.c:7316`) |
| ZAP `mz_salt` | `NAME_ZAP_SALT` (`layout.rs:10`), `ZFS_ZAP_SALT` (`zfsfs/abi.rs:52`) | per-ZAP, per-run, **odd non-zero** (C pointer-derived, `zap_micro.c:846-847`) |
| `ds_guid` | counter / hardcoded 1,2,3 (`create.rs:923-985`, `records.rs:119`) | 8-byte random per dataset (C `dsl_dataset.c:1199-1200`) |
| `ds_fsid_guid` | derived from guid (`layout.rs:140-156`) | independent 56-bit random (C `unique_create()`, `dsl_dataset.c:1197-1198`) |
| `pool_guid`/`top_guid` | (verify current source) | RNG (C userland/kmod at create) |

The harness masks exactly these bytes (§1.1). Tests that pin fixed values
(`tests/create.rs:266`, salt equality) become shape assertions (length,
oddness/non-zero, `fsid != guid`).

### Component 5 — Harness mask & normalization

1. **Mask table** in `lc_bin.py` (or a new `lc_mask.py`): per-decoded-field
   byte ranges — checksum salt (32 B, pool-dir ZAP value), `mz_salt` (8 B at
   micro-header offset), `ds_guid`/`ds_fsid_guid` (bonus offsets),
   `ds_creation_time` (bonus offset 48), pool/vdev guids, uberblock
   `spa_timestamp`, history `when`, txg stamps. Extend `block_word_diff`
   (L82-97) with a `--mask` profile so a diffing word inside a masked range
   is reported as `MASKED`, and `cmd_diff` (L100-149) gains a
   `STATUS MASKED-IDENTICAL` verdict (all differing words ⊆ mask) between
   `LABEL-ONLY` and `DATA-DIFF`.
2. **Tier-B normalization path:** decode the C leg with C `zdb` and the oxide
   leg with oxide's reader; compare the decoded structure (object types,
   wiring, ZAP entries) with txg/time fields normalized. Applies to:
   log-spacemap objects, `ms_unflushed`, space-map contents, uberblock ring,
   `feature_enabled_txg`, `txg_log_time` tables.
3. Wire both into `lifecycle_stepwise.sh` `lc_compare_step` (L242ff).
4. `man_*.img` are **text manifests — never byte-diff them**.
5. Update `tests/parity/lifecycle/README.md`: replace the stale
   "allocation-class intentional" conclusion with the §1 contract.

### Component 6 — Test updates

- `dsl/pool/tests/create.rs`: L27 `root_dsobj == 15`, L35 `ds_dir_obj == 2`,
  L36 `ds_prev_snap_obj == 19`, L39-41 `datasets[&18]`/`[&19]` → renumbered
  expected ids; L266 `want_salt = checksum_salt("tank")` → shape assertion.
- `zfsfs/fs/records.rs:399-410` `micro_zap_block0` → new sizing/salt path.
- New pins: first-allocation asize = C's anchor (unit 36 for the measured
  geometry); micro-ZAP `dn_blksize` growth (512 B start, +512 B/entry);
  pool-dir fat shape; `metaslab_count` = C's.
- Keep `parity_o1_d5_*` (99.03) — the D5 wiring is correct, only ids move.

## 3. Implementation order

Per the agreed sequence: **0 (compression + `blk_type`, §1.4) → 3
(geometry/placement) → 2 (micro-ZAP sizing) → 1 (object numbering) → 4
(salt/GUID sources) → 5 (harness mask) → 6 (tests)**. Component 0 first: it is
the cheapest, highest-impact fix — C's MOS is **unconditionally LZ4**
(`dmu_objset.c:648`, `ON`→LZ4) with `blk_type` on every data block, so until
OX's data-block writes match that, *no* MOS data block can be byte-identical
regardless of geometry/sizing/numbering. Then geometry (every later component's
DVAs/sizes depend on the allocator); sizing before numbering because C's id
sequence depends on block sizes (dnode-array growth cadence).

## 4. Verification loop

1. Rebuild; `bash tests/parity/lifecycle/lifecycle_stepwise.sh --vdev=single
   --mode=compare`.
2. Diff `01_create_pool/{ox,zf}/leg_0.img` with the mask table applied →
   iterate until step-1 data region is **MASKED-IDENTICAL** (Tier A) and
   Tier-B decoded comparison passes.
3. Import parity: **safe direction first** — `opool import` of the C-created
   image (C→oxide). C-importing the oxide image + `zdb -dddd` (oxide→C) is
   the documented kernel-wedge hazard: run it only on the step-1 image, in a
   disposable environment, never on the dev box.
4. Then extend the same loop to `--vdev=mirror`, `raidz1`, `raidz2`, `raidz3`.

## 5. Pitfalls (carry forward)

- C tree is `zfs-2.4.4/module/zfs/` **inside this repo** — but excluded from
  the agent search index; use terminal `grep` / direct `read_file`.
- `zap_lockdir_impl` lives in **`zap_micro.c`** (L622ff), not a `zap_lockdir.c`.
- `man_*.img` are text manifests, not images.
- `lc_blocks.py` label constants are stale for this fork; trust `lc_bin.py`
  (data at 4 MiB, labels below/above per `vdev_impl.h`).
- Pool dir (obj 1) is a **fat** ZAP — don't conflate with micro ZAPs.
- **Do not** run oxide→C cross-import on the dev box (kernel-wedge hazard);
  C→oxide is the safe direction.
- The C tree is a **klarasystems fork** (`com.klarasystems:txg_log_time:*`,
  `large_microzap`, log-spacemap machinery, lz4 default) — don't rely on
  upstream 2.4.4 docs.
- DVA offsets are **deterministic** (cursor-based) — real parity targets, not
  mask class.
- `zpool get allocated` (C=140K) vs `opool get allocated` (oxide=2.39M): they
  read different space maps — order-of-magnitude signal only, not a byte check.
- The thread-summary claim "root fs has NO origin on a fresh pool" is a
  **misread**: `dsl_pool.c:546` passes `NULL`, but
  `dsl_dataset.c:1188-1189` substitutes `dp_origin_snap`. Root **is** a clone
  of the origin snap; the clone ZAPs are seeded with the **root's** dsobj
  (not the snap's). Oxide's current D5 wiring is correct — don't "fix" it.
- Do **not** flip the object-dnode `indshift` default 12→17 without updating
  the 4 K-interior test assertions (`dnode/tests/commit.rs:45,64`,
  `dbuf.rs:406`) — it regresses the suite (§1.7).
- The earlier "space-map reservation asymmetry" root cause was a
  **misattribution**; the real fix was the `mos_copies` restore (§1.6,
  commit `61d454c2`) — do not re-introduce free-of-live-block workarounds.
- `zdb` cannot open raw image paths in this environment — decode with
  `lc_mos.py`/`lc_blocks.py`.
- The stepwise harness `rm -rf`s `results/stepwise/<vdev>/` at start; the
  retained step artifacts (first divergence +1) are what to analyze.
