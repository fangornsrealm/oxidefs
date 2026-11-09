# Binary Parity Plan — OxideFS `zpool create` vs OpenZFS 2.4.4 (klarasystems fork)

Status: **implementation in progress.** Component 0 (LZ4 + `blk_type`) landed
2026-11-05 (§1.6, 1303/0, commit `61d454c2`); Component 3 Item 2 (front-unit
sentinel) done 2026-11-04; **Component 4 (salt/GUID RNG parity) landed
2026-11-08** (§1.15 — the five name-derived/FNV identifiers are now real
random draws, workspace green, gate-3 label oracle PASS); **Component 5
(harness mask table) landed 2026-11-08** (§1.1 enforced in the harness —
`lc_mask.py` 512 B slot-model mask table, `lc_bin.py diff` `[M]`/`[R]` word
classification, `STATUS MASKED-IDENTICAL` wired into
`lifecycle_stepwise.sh`; `create_pool` remains `DATA-DIFF` — the OX↔C
placement gap is not maskable, blocked on §1.8). **§1.16 row #1 (the
step-01 ZPL-tree *assembly-path* LZ4 + the free-path charge balance / `charged`
list) landed 2026-11-09 (Finding #1)** — the data-objset tree is now
byte-identical LZ4 on both legs (7/7 blocks), the C-import gate
`a_to_b_write_path_frees_and_destroys_a_dataset` PASSES, and the full
`oxidefs-zfs` suite is green (1317/0); the *normal write path*
(`commit.rs write_compression`) remains MOS-gated `Off` (a separate finding).
The `create_pool` divergence is classified in §1.7
(2026-11-05): the DSL core is **in parity by count (28 = 28)** and the whole
remaining delta is ZAP/space-map objects + dnode geometry. The **1→32 numbering
mechanism is now resolved** and the **canonical target is `img2_0.img`** — see
§1.8 (2026-11-06: mechanism table, canonical object table, frozen target state,
SM-churn model, and the OX rework spec that removes the `skip_ranges` hack).
Remaining components pending. Every citation was verified against source on
2026-11-03; the §1.8 mechanism was re-verified against the C tree on 2026-11-06.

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
>
> **SUPERSEDED (2026-11-06):** the inventory below is from `leg_0.img` (a single
> run). The **canonical byte-parity target** is now `img2_0.img`, and the 1→32
> numbering mechanism is fully resolved — see **§1.8** (mechanism, canonical
> object table, frozen target, SM-churn model, OX rework spec). The DSL-core
> identities and the space-map root causes below remain valid.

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

### 1.8 — 2026-11-06: the 1→32 allocation mechanism RESOLVED + canonical parity target `img2_0.img`

> **Supersedes §1.7's reference image.** §1.7's inventory was decoded from
> `leg_0.img` (a different run: 48 live objects `{1, 32–63, 128–140, 256–257}`).
> The **DSL core is identical in both runs** (obj 1 + 32–63); the only difference
> is the non-deterministic space-map / log-SM tail (per-CPU slot migration,
> §1.8-B). The **canonical byte-parity target** is now
> `tests/parity/lifecycle/results/churn_trace/img2_0.img` (run 2, 46 live
> objects), decode-verified here with `lc_mos.py` / `lc_zap.py` / `lc_sm.py`.
> §1.7's root causes (log-spacemap model, ZAP materialization, meta-dnode
> shape, indshift) all still stand; this section adds the **deterministic
> allocation-order mechanism** and the canonical object table.
>
> **Why this matters:** the standing directive is **Option A — "do not lie"**:
> replay C's exact alloc/free sequence, not a memorized id set. §1.8-A shows the
> whole numbering is *derivable* from three small rules, so the `skip_ranges`
> hack in `dmu/objset.rs` + `dmu/space.rs` is **unnecessary and must be removed**
> once the rework lands (§1.8-F).

**A. The 1→32 mechanism — resolved, source-cited, reproducible.**

On a fresh MOS the meta-dnode is `dn_nlevels == 0`, `dn_nblkptr == 0`,
`dn_indblkshift == 17`: claiming obj 1 only dirties an in-memory dbuf, so no
dnode-array block exists to scan. `dnode_next_offset` short-circuits on
`dn_nlevels == 0` (returns ESRCH), and the obj-0 candidate is rejected by the
explicit guard, so the first allocation falls through to the `P2ROUNDUP(·+1,32)`
fallback = 32:

| step | C path | result | citation |
|---|---|---|---|
| 1 | `object = *os_obj_next_percpu` | 0 (fresh CPU slot) | `dmu_object.c:107,72` |
| 2 | `P2PHASE(0,128)==0` → chunk fetch; `object = os_obj_next_chunk` | 0 | `dmu_object.c:117,124` |
| 3 | `P2PHASE(0,L1)==0` → `dnode_next_offset(meta,HOLE,&off,minlvl=2,blkfill=8,0)` | **ESRCH (3)**, `off` unchanged (`dn_nlevels==0` guard) | `dnode.c` (guard), `dmu_object.c:166` |
| 4 | `os_obj_next_chunk = 0+128`; `cpuobj=0` | next chunk = **128** | `dmu_object.c:187–190` |
| 5 | `object = atomic_add_64_nv(cpuobj,1) − 1` | 0 | `dmu_object.c:199` |
| 6 | `dnode_hold_impl(os, 0, DNODE_MUST_BE_FREE, …)` | **EINVAL (22)** (obj-0 reserved) | `dnode.c:1487`, `dmu_object.c:207` |
| 7 | `dmu_object_next(os,&object=0,hole,0)`: `start_obj=1`, `offset=512`, `dnode_next_offset(…,minlvl=0,…)` → ESRCH; `*objectp = 512>>9 = 1` | next_err=3, objectp=**1** | `dmu_object.c:471,515–520` |
| 8 | `object = P2ROUNDUP(object+1, DNODES_PER_BLOCK) = P2ROUNDUP(2,32)` | **32** | `dmu_object.c:250` |
| 9 | `dnode_hold_impl(os, 32, …)` → obj 32 free → `dnode_allocate` | **alloc = 32** (materializes L0 dnode-array block 1; block 0 at sync) | `dmu_object.c:207–231` |

**OX can reproduce 32 deterministically from these rules alone** (reserve obj 0;
while no dnode-array block exists, the first usable id is the 32-boundary round-up
of 0/1). Identical for MOS (os=0) and the ZPL objset (os=54: C obj=1 → first A=32).
The `dn_nlevels == 0 → ESRCH` guard is the explicit `if (dn->dn_phys->dn_nlevels == 0)
return ESRCH` at the top of `dnode_next_offset` (`dnode.c`, verified in the C tree);
the a0/a1/a2/n0/l0 instrumentation behind the default-0 `zfs_object_trace` module
param confirmed the same sequence on a live `zpool create` (151-event trace, two
independent runs agree).

**B. The chunk model — empirically confirmed.**

- `dnodes_per_chunk = 128`: `dmu_object_alloc_chunk_shift = 7`
  (`dmu_object.c:45,69`), clamped to `[DNODES_PER_BLOCK=32, L1_dnode_count]`
  (`dmu_object.c:89–92`); `L1_dnode_count = DNODES_PER_BLOCK << (dn_indblkshift −
  SPA_BLKPTRSHIFT)` (`dmu_object.c:63–64`) is an upper bound that does not bind at
  chunk=128.
- `os_obj_next_chunk` advances `0 → 128 → 256 → 384` — each chunk fetch
  (`dmu_object.c:187–189`) moves the global cursor by 128; the trace shows A 128 /
  A 256 / A 384 all as chunk-fetches (`a0 cpuobj=0`).
- **Per-CPU slot migration is the sole non-determinism.** Each CPU has its own
  `os_obj_next_percpu` slot (`dmu_object.c:72–73`); allocating from an exhausted
  slot triggers a chunk fetch. After obj 63 (the create-thread's slot), the next
  alloc ran on a *different* CPU's empty slot → chunk fetch → obj 128. The
  post-first-sync SM tails therefore differ run-to-run (run 1: A 64/65/66, F
  134/64/65; run 2: A 256/257/384/258, F 134/256/257/384) — *do not "fix" it to
  look regular*; the canonical target is run 2.
- **Deterministic core (both runs, verbatim):** C 1 → A 32–63 → ZPL (C 1, A 32–36)
  → A 60–63 → A 128–141, with the ZPL userused objects C −1/−2/−3
  (`0xfffffffffffff..`) claimed between A 131 and A 132.

**C. Canonical object table — decode-verified from `img2_0.img` (`lc_mos.py`).**

Type and geometry columns are decode-certain; the identity column marks the
confident anchors (from §1.3/§1.7 + `lc_zap.py`) and groups the rest as the
DSL core (dir/props/childmap triples, datasets, deadlists, bpobjs, clones) per
the §1.3 create order.

| obj | type (decode) | geometry (decode) | identity |
|---|---|---|---|
| 1 | OBJ_DIR(1) | nblk=3; 3×16K LZ4 data; used=0x6600 | pool dir — **fat ZAP, 17 entries** |
| 32 | DSL_DIR(12) | nblk=1; bonus=256 | `root_dataset` dir (§1.7) |
| 33 | DSL_PROPS(15) | nblk=3 (hole bps) | dir props |
| 34 | CHILD_MAP(13) | nblk=3 (hole bps) | dir childmap |
| 35 | DSL_DIR(12) | nblk=1; bonus=256 | DSL dir (§1.3: `$MOS`) |
| 36 | DSL_PROPS(15) | nblk=3 | dir props |
| 37 | CHILD_MAP(13) | nblk=3 | dir childmap |
| 38 | DSL_DIR(12) | nblk=1; bonus=256 | DSL dir (§1.3: `$FREE`) |
| 39 | DSL_PROPS(15) | nblk=3 | dir props |
| 40 | CHILD_MAP(13) | nblk=3 | dir childmap |
| 41 | BPOBJ(5) | nblk=3; bt=6; bonus=48 | `$FREE` free_bpobj |
| 42 | DSL_DIR(12) | nblk=1; bonus=256 | DSL dir (§1.3: `$ORIGIN` head) |
| 43 | DSL_PROPS(15) | nblk=3 | dir props |
| 44 | CHILD_MAP(13) | nblk=3 | dir childmap |
| 45 | DSL_DATASET(16) | nblk=1; bonus=320 | dataset (§1.3: `$ORIGIN` snap) |
| 46 | SNAP_MAP(14) | nblk=3 | dataset snapmap |
| 47 | DEADLIST(50) | nblk=1; bonus=320 | dataset deadlist |
| 48 | DSL_DATASET(16) | nblk=1; bonus=320 | **root dataset** (clone of `$ORIGIN` snap) |
| 49 | DEADLIST(50) | nblk=1; bonus=320 | root deadlist |
| 50 | BPOBJ(5) | nblk=3; bt=6; bonus=48 | deadlist seed bpobj |
| 51 | OTN_ZAP_M(196) | nblk=3; lsize=2048 | feature ZAP |
| 52 | OTN_ZAP_M(196) | nblk=3; lsize=1536 | feature ZAP |
| 53 | OTN_ZAP_M(196) | nblk=3; lsize=16K (2 blk) | feature ZAP |
| 54 | OTN_ZAP_M(196) | nblk=1; bt=16; bonus=320 | **zapified root dataset** (§1.7) |
| 55 | SNAP_MAP(14) | nblk=3 | root snapmap |
| 56 | DEADLIST(50) | nblk=1; bonus=320 | root deadlist (clone) |
| 57 | BPOBJ(5) | nblk=3; bt=6; bonus=48 | clone seed bpobj |
| 58 | NEXT_CLONES(37) | nblk=3 | `$ORIGIN`-snap `ds_next_clones` |
| 59 | DSL_CLONES(52) | nblk=3 | `$ORIGIN` dir `dd_clones` |
| 60 | SPA_HISTORY(29) | nblk=3; lsize=128K | pool history |
| 61 | PACKED_NVLIST(3) | nblk=3; lsize=16K | config nvlist |
| 62 | BPOBJ(5) | nblk=3; **comp=2 (OFF)** | `sync_bplist` |
| 63 | OTN_ZAP_M(196) | nblk=3; lsize=3072 | **`feature_enabled_txg`** (47 entries, all txg=4) |
| 128 | OTN_ZAP_M(196) | nblk=3 (hole) | **AVZ** `com.delphix:vdev_zap_map` |
| 129 | OTN_ZAP_M(196) | nblk=3 (hole) | vdev top ZAP (empty) |
| 130 | OTN_ZAP_M(196) | nblk=3 (hole) | vdev leaf ZAP (empty) |
| 131 | OTN_ZAP_M(196) | nblk=3 (hole) | vdev root ZAP (empty) |
| 132 | OBJ_ARR(2) | nblk=3 (hole) | **metaslab array** |
| 133 | OTN_ZAP_M(196) | nblk=3 (hole) | `com.delphix:log_spacemap_zap` (empty) |
| 135 | SPACE_MAP(8) | nblk=1; **indshift=14**; lsize=128K | per-metaslab flush SM |
| 136 | OTN_UINT64_M(195) | nblk=3; lsize=128K | `ms_unflushed` (flush-data) |
| 137 | SPACE_MAP(8) | nblk=1; indshift=14; lsize=128K | per-metaslab flush SM |
| 138 | SPACE_MAP(8) | nblk=1; indshift=14; lsize=128K | per-metaslab flush SM |
| 139 | SPACE_MAP(8) | nblk=1; indshift=14; lsize=128K | per-metaslab flush SM |
| 140 | SPACE_MAP(8) | nblk=1; indshift=14; lsize=128K | per-metaslab flush SM |
| 258 | SPACE_MAP(8) | nblk=1; indshift=14; lsize=128K; **psize=1536** | **live syncing log SM** |

Freed this run: `134, 256, 257, 384` (all SPACE_MAP — transient per-sync-tick
syncing log SMs, freed when a later txg's SM superseded them). Never allocated this
run: `64–127` (the create-thread per-CPU slot only reached 63; the tail objects came
from other CPUs' chunk fetches).

**D. Frozen target state (`img2_0.img`).**

- **Uberblock:** `offset=0x24800 version=5000 txg=18 ts=1793900711`, 3 ditto
  replicas; `com.klarasystems` timestamps present. (txg auto-advanced 6→18 during
  the brief live window — the freeze is whatever the decode shows; pick this one
  image as the target and never let it advance again.)
- **46 live objects:** `{1, 32–63, 128–133, 135–140, 258}`. Freed: `{134, 256, 257,
  384}`. Never allocated: `64–127`.
- **Root block (`ub_rootbp`):** lsize=4096, psize=512, comp=15 (LZ4),
  type=11 (OBJSET), 3 ditto DVAs (phys `0x2405e00` / `0x3405e00` / `0x4410200`).
- **Meta-dnode:** type=10 (DNODE), nlvl=2, nblk=3, indshift=17, datablkszsec=32,
  maxblkid=12, used=0x3c00. L0 dnode-array blocks `{0, 1, 4, 8}` cover objs
  0–31, 32–63, 128–159, 256–287.
- **Dnode geometry split (parity targets):** DSL/feature/clone/history/nvlist
  dnodes `indshift=17`; **SPACE_MAP dnodes `indshift=14`** (135/137–140/258) with
  `nblk=1`, `bt=7`, bonus=320. OX currently writes `indshift=12` everywhere
  (§1.7 item (e)) — so both the 12→17 (DSL) and 17→14 (SM) deltas must close.

**E. Space-map churn model (Klaras/Delphix log-spacemap).**

- The SM objects are the **non-deterministic tail** (per-CPU slot migration,
  §1.8-B). Canonical target: 5 per-metaslab **flush SMs** (135, 137–140) + 1
  **ms_unflushed** flush-data (136, OTN_UINT64_M) + 1 **live syncing log SM** (258),
  with 4 **freed** syncing log SMs (134, 256, 257, 384) from earlier sync ticks.
  `lc_sm.py` reports the type-8 set as `{135, 137, 138, 139, 140, 258}`.
- SM dnode geometry: `indshift=14`, `nblk=1`, `lsize=128K`, `bt=7`, bonus=320;
  per-metaslab `smp_object` self-reference + `smp_length`/`smp_alloc` (e.g. obj 135:
  `smp_length=104`, `smp_alloc=35840`, 16384 units = 8 MiB metaslab, DBG header
  `syncpass=1 txg=18`).
- The **pool-dir ZAP (obj 1)** also carries the Klaras RRD
  `com.klarasystems:txg_log_time:{minutes,days,months}` as **special value entries**
  (not separate ZAP objects): days set txg=18, months txg=4, minutes empty.
- **Per-txg log-SM lifecycle — PINNED** (`spa_log_spacemap.c` + `metaslab.c`,
  verified in the C tree 2026-11-06):
  - **Size:** every log SM is `zfs_log_sm_blksz = 1<<17 = 128 K`
    (`spa_log_spacemap.c:181`) — matches the decode (`lsize=128 K` for every
    SPACE_MAP object).
  - **Allocate (one per txg that carries log data):**
    `spa_generate_syncing_log_sm` (`spa_log_spacemap.c:952`) →
    `space_map_alloc(mos, zfs_log_sm_blksz, tx)` (`:982`) = a new SPACE_MAP object
    (the 256/257/384/258), then `zap_add_int_key(log_sm_zap, txg, sm_obj)` (`:983`).
    The **log_sm_zap (obj 133) is created lazily on the first such txg** via
    `zap_create(..., DMU_OTN_ZAP_METADATA, ...)` + `zap_add(pool_dir,
    DMU_POOL_LOG_SPACEMAP_ZAP, …)` (`:970–974`) and the `log_spacemap` feature is
    bumped (`:975`) — hence it appears in `feature_enabled_txg` (obj 63).
  - **Free (cleanup):** `spa_cleanup_old_sm_logs` (`spa_log_spacemap.c:912`) — for
    each log SM with `sls_txg < oldest_flushed_txg`: `space_map_free_obj(mos,
    sls_sm_obj, tx)` (`:934`) + `zap_remove_int(log_sm_zap, sls_txg, tx)` (`:935`).
    This is exactly what leaves **obj 133 empty at freeze** (every txg entry removed
    as its SM flushed) and the **freed** SMs (134/256/257/384) while the newest (258)
    survives.
  - **Call sites / ordering:** `spa_flush_metaslabs` (`spa.c:10712`) drives the
    flush; `metaslab_unflushed_bump` (`metaslab.c:4044`) calls
    `spa_cleanup_old_sm_logs` (`metaslab.c:4076`) after each metaslab bump;
    `spa_generate_syncing_log_sm` is called from `metaslab.c:4307`. The
    per-metaslab **persistent** SMs (135/137–140, `msp->ms_sm`) are allocated
    lazily per metaslab (§1.7, `metaslab.c:2907`) and are **distinct** from the
    per-txg syncing log SMs (134/256/257/258/384).
  - **ms_unflushed (obj 136, OTN_UINT64_M):** the Klaras "unflushed" structure
    backing the metaslab flush accounting (`ms_unflushed_allocs`/`ms_unflushed_frees`,
    `metaslab.c:4051–4052,4061`).
  - **Net for OX:** the tail (258 live + 4 frees + obj 133 empty) is *derivable* from
    these rules — generate per log-carrying txg, cleanup all but the newest on flush —
    not a memorized id set. Only *which* txg carries log data (hence the exact SM ids
    and the 256/257/384 vs 64/65/66 spread) is the per-CPU/scheduling non-determinism
    that stays Tier-B (§1.8-F.4).

**F. Implication for OX — rework spec (replaces the `skip_ranges` hack).**

The `skip_ranges` mechanism (`dmu/objset.rs` `set_skip_ranges`/`skip_ranges`,
`dmu/space.rs` `next_free_id_skipping`) currently *fabricates* C's gapped set by
hardcoding the churn ranges {2–31, 64–127, 141–255}. That is the "lie" Option A
rejects. Replace it with the **derivable rules** from §1.8-A/B:

1. **Reserve obj 0** (meta-dnode); never allocate it.
2. **First allocation → 32** — while no dnode-array block exists, the first free id
   is the `P2ROUNDUP(first_candidate + 1, 32)` boundary (the `dn_nlevels==0 → ESRCH`
   + obj-0-EINVAL + P2ROUNDUP rules, §1.8-A). Thereafter allocations are **contiguous
   within the 128-slot chunk** (33, 34, … up to the 128 boundary); the next chunk
   resumes at **128, 256, 384, …** (`os_obj_next_chunk` advance).
3. **Replay the deterministic core order** (both C runs agree, §1.8-B):
   `C 1 → A 32–63 → ZPL (C 1, A 32–36) → A 60–63 → A 128 (AVZ) → A 129–131 (vdev
   zaps) → ZPL userused C −1/−2/−3 (between A 131 and A 132) → A 132 (ms array) →
   A 133 (log_sm_zap) → A 135, 136, 137–140 (flush SMs + flush-data) → [tail]`.
4. **The SM tail is Tier-B** (§1.2): reproduce the canonical target's specific set
   (258 live; 134/256/257/384 freed) by replaying the per-txg log-SM lifecycle once
   it is pinned (§1.8-E), or mask it. Do **not** "regularize" it to 64/65/66.
5. **Remove** `skip_ranges` + `next_free_id_skipping` + `set_skip_ranges` once the
   allocation-order-driven `next_object` reproduces `{1, 32–63, 128–133, 135–140,
   258}` on its own. Update the module docs (currently describe the hack as
   "churn") to cite the §1.8-A mechanism instead.

**Next-increment plan (this session's follow-ups, in leverage order).**

1. **(landed)** Mechanism + canonical table + target + SM model (§1.8-A..E).
2. **(landed)** Per-txg log-SM lifecycle pinned in §1.8-E (`spa_log_spacemap.c` /
   `metaslab.c`), with source citations for allocate/free/cleanup — the tail is now
   *derived*, not memorized.
3. **Rework OX `create.rs`** for faithful replay of the §1.8-F order; then
   **remove/gate the `skip_ranges` hack** (§1.8-F.5).
4. **Close the geometry deltas** against `img2_0.img`: indshift 12→17 (DSL) and
   →14 (SM), ZAP materialization (empty `used=0` bps), meta-dnode nlvl=2/nblk=3.

> **STILL PENDING — the full reproduce-the-tail pass (not done by the
> mask-the-tail first increment).** The #3 first increment only lands the
> *deterministic core* (obj 1 + 32–63 + 128–133 + 135–140) on OX's
> allocation-order-driven `next_object` and **masks** the non-deterministic SM
> tail as Tier-B. The **full step** — still open — is to *reproduce* that tail
> faithfully rather than mask it:
> 1. **Per-txg log-SM lifecycle in OX** (§1.8-E): generate one 128 K syncing log
>    SM per log-carrying txg (`spa_generate_syncing_log_sm` → `space_map_alloc` +
>    `zap_add_int_key`), lazy-create the `log_sm_zap` (obj 133) on the first such
>    txg, and free all-but-newest on flush (`spa_cleanup_old_sm_logs` →
>    `space_map_free_obj` + `zap_remove_int`) — so the canonical set
>    `{135, 136, 137–140, 258}` live + `{134, 256, 257, 384}` freed emerges from
>    the lifecycle, not a memorized id set.
> 2. **SM geometry deltas** (item 4 above): SPACE_MAP dnodes `indshift` 12→14
>    (DSL 12→17), empty-ZAP materialization, meta-dnode `nlvl=2`/`nblk=3`.
>
> Only once both land does the Tier-B mask on the tail come off and the full
> `{1, 32–63, 128–133, 135–140, 258}` live set (with the four freed SMs) is
> byte-reproduced against `img2_0.img`.

**Verification (unchanged, §1.7):** `cargo check -p oxidefs-zfs --all-targets`
clean → `cargo test -p oxidefs-zfs` (baseline 1309/0) → `bash
tests/parity/lifecycle/lifecycle_stepwise.sh --vdev=single --mode=compare` → decode
both legs with `lc_mos.py`/`lc_zap.py`/`lc_sm.py`/`lc_metatree.py` and close each
delta against `img2_0.img`.

### 1.9 — 2026-11-06: meta-dnode `dn_used` formula + `nblk` LANDED (first geometry increment)

**Confirmed from ground truth** (decoded `img2_0.img` with `lc_mos.py` + a
meta-dnode block-walk, `lc_meta_used.py`). The meta-dnode's `dn_used` is the
*physical* space its data occupies: every allocated block (the level-0 dnode-array
blocks **plus** the level-1 interior block) at its stored `asize`, times the
replica count (`mos_copies`):

    dn_used = mos_copies × Σ(stored asize of every allocated data block)

Decode-verified against `img2_0.img`:

| object | blocks (stored asize) | `dn_used` |
|---|---|---|
| obj 1 (pool dir) | `{512, 4096, 4096}` sum 0x2200 | 3×0x2200 = **0x6600** ✓ |
| obj 51 (feature ZAP) | `{1024}` sum 0x400 | 3×0x400 = **0xc00** ✓ |
| meta-dnode | L0 `{512,2048,1024,512}` sum 0x1000 + interior[0] 0x400 | 3×0x1400 = **0x3c00** ✓ |

The meta-dnode's interior[1]/interior[2] are **holes** (C declares all three
tail slots, `dn_blkptr[3]`, populating only `interior[0]`) — hence the canonical
`nblk=3`, and only the live blocks count toward `dn_used`.

**Landed** in `assemble_mos_root` (`dsl/pool/create.rs`):
- `meta.dn_used` = `mos_copies × (Σ level-0 asizes + interior asize)` — was the
  MOS objset's `used` space, a different quantity entirely.
- 2-level meta-dnode `dn_nblkptr` = **3** (was 1) — matches the canonical `nblk=3`.

Baseline green: `cargo test -p oxidefs-zfs` = 1303 passed / 0 failed (+21
integration, 0 failed).

**Not yet landed (the full reproduce-the-tail pass, §1.8-F).** The `dn_used`
formula and `nblk` are correct for *any* L0 layout, but the remaining deltas are
still open:
- L0 layout is the dense 9-block shape (canonical: **gapped `{0,1,4,8}`** — falls
  out of the object-id rework + chunk model, not a separate fix).
- `dn_maxblkid` = `n_blocks-1` (canonical **12**; blkid-assignment rule still to
  pin from C `dnode_set_blkptr` / the meta-dnode's alloc sequence).
- `dn_indblkshift` default still **12** (DSL needs **17**, SPACE_MAP needs **14**)
  — load-bearing (in-memory `IND_BLOCKPTRS`=32 vs on-disk `dn_indblkshift`),
  needs its own focused increment with the `commit.rs`/`dbuf.rs` test updates (§1.7).
- DSL-core ids still in the non-canonical order (childmap/props swapped for every
  dir; dataset/deadlist/bpobj order wrong) and the vdev objects (AVZ/top/leaf/root/
  ms-array/log_sm_zap) are still allocated in create at **61–66+** (canonical
  **128–133**, allocated in the sync/tick phase) — coupled to the `next_object`
  chunk model (32 → 128 → 256 → 384) and the sync-phase allocation.
- Over-seeded ZAP writes (childmaps/snapmaps/clones/root-ds/AVZ/top-vdev) still
  present — canonical leaves them `used=0` hole-bp empty; they must be removed.
- The per-txg log-SM lifecycle (§1.8-E) is still absent — the `{258}` live +
  `{134,256,257,384}` freed tail is the biggest open item.

See the "STILL PENDING" note above for the remaining two-part pass.

### 1.10 — 2026-11-07: space-map DRAIN contract + C `dn_used` rule LANDED

**Root-cause correction for §1.7/§1.8 (the SM count).** The prior
"one-SM-per-metaslab unconditionally" reading is a **misread**. Verified in
the fork: `metaslab_sync` (`metaslab.c:4245`) **early-returns for untouched
metaslabs** — a space-map object is allocated **only for a metaslab that was
touched** (alloc/free activity) at least once, and **once allocated, C never
frees it**. An empty (touched-then-drained) metaslab is always condensed to
the all-free shape: `metaslab_should_condense` (`metaslab.c:3836`, "We always
condense metaslabs that are empty" — `numsegs(ms_allocatable)==0`) →
`space_map_truncate` (`space_map.c:860`: `dmu_free_range(obj, 0, -1)` body→
holes + histogram cleared) and the flush re-adds the whole range as one free
segment. So the canonical empty SMs (259–263 on the C leg; the `used=0x0`
bonus=320 `nblk=1` hole-bp dnodes in `img2_0.img`) are **touched-then-drained**
objects, not never-allocated ones.

**Consequence for the OX SM count:** OX packs its create/churn allocations at
`virt < 64 KiB`, so **only ms0 dirties** and OX's SM count **stays 1** until
the Component-3 placement parity lands (C scatters across metaslabs via
per-CPU slot migration — that is what gives C 5 touched metaslabs). The
count delta is a **placement delta, not a materialization-loop bug**.

**C `dn_used` rule (source-verified + decode-verified).** `dn_used` =
Σ(asize per block, per copy) — the **bonus is never charged**; an empty
bonus-holding dnode reads `dn_used == 0`. The fork maintains `dn_used`
purely incrementally: `dnode_diduse_space` (`dnode.c:2504`), deltas from
`bp_get_dsize_sync` (`spa_misc.c`) = Σ `DVA_GET_ASIZE` over the DVAs; the
fork's `dnode.c` has **no** `dnode_space`/`dnode_phys_size`. Decode anchors:

| dnode | OX before (this session) | canonical (`img2_0.img`) |
|---|---|---|
| SM 135 (1 body block) | `0x540` = 1024 + **320 bonus** | `0xc00` = 3×1024 |
| empty DSL_DIR (bonus 256) | `bonuslen` written | `0x0` (obj 32/35/38) |
| empty SMs (bonus 320) | `bonuslen` written | `0x0` (259–263) |

**Quantified residual deltas (recorded, not fixed here):**
1. Non-empty `dn_used` formula: OX = psize×**1** (+bonuslen before this
   fix); C = asize×**copies**, no bonus. The bonus half is fixed below; the
   **×copies half** (SM 135: 1024 vs 0xc00) is the ditto/geometry delta.
2. Empty **no-bonus** dnode `dn_nblkptr`: OX **0** vs C **3** (canonical obj
   33 `DSL_PROPS` empty: `nblk=3 used=0x0`) — part of the empty-ZAP
   materialization increment.
3. **Fixed this session:** `dn_nlevels` for a live blockless dnode — OX
   wrote **0**; C keeps **1** (the fork's `dnode_sync` sets it on first
   alloc, `dnode_sync.c:733`, and only the `dnode_sync_free` memset zeroes
   it; **every** empty dnode in `img2_0.img` decodes `nlvl=1`).

**Landed (all compile clean; `cargo test -p oxidefs-zfs` 1306 passed / 0
failed, lib):**

1. `dsl/pool/sync.rs` `sync_space_maps` — the materialized-slot arm is a
   **drain path, never a clear**: body freed (`free_range`), the all-free
   320-byte `space_map_phys_t` header committed via `set_bonus` (the commit
   point, mirroring the log-SM neutralization), `space_map_state` memoed
   (skip-if-unchanged). **Type guard:** if the slot id was re-handed to a
   non-`SPACE_MAP` object the slot is cleared (old safe fallback) — observed
   live: the dedup-import test's pre-wired slot 138 was a **`DSL_DIR`
   (bonus 256)**, and the unguarded drain failed in `set_bonus`
   (`InvalidArgument`: 320 B header vs `dn_bonuslen` 256). Untouched
   (`slot == None`) stays lazy, per C.
2. `dmu/objset.rs` `free_range` — builds the dirty set (freed level-0 blkids
   + `ancestor_chain`) and runs `dnode_sync` before serializing the record
   (C `dnode_free_range` → `dnode_sync`); without it the record kept the
   stale `dn_used`/`dn_nblkptr`.
3. `dmu/dnode/commit.rs` `dnode_sync` — the **bonus is never in `dn_used`**,
   in **both** branches: the empty branch now writes `used=0`,
   `nlevels=1`, `nblk=1` (bonus) / 0 (no bonus, the §2 delta); the non-empty
   branch writes `used = space(true) − bonuslen`. Key subtlety:
   `Dnode::free_range` leaves freed slots as **holes in the map** (not
   removed), so a drained dnode syncs through the *non-empty* branch — the
   bonus exclusion there is what makes a drained space map read `used=0x0`
   (`space(true)` alone wrote `bonuslen`=320). `space()` itself is
   untouched (shared with `try_claim`/`refresh_used` objset accounting).
4. `metaslab/mod.rs` — new `MetaslabGroup::encode_map(m, blocksize)`
   accessor (all-free header + empty body for a drained metaslab), cited
   against `metaslab.c:4245`/`:3836` + `space_map.c:860`.
5. Tests: `drain_of_a_bonus_dnode_syncs_to_c_empty_shape`
   (`dmu/dnode/tests/commit.rs` — drain of a 320-bonus dnode → `nblk=1`
   hole bp, `used=0`, `nlevels=1`, bonus preserved),
   `free_range_refreshes_the_dnode_record` (`dmu/objset.rs` — durable
   across close→reopen), and
   `dnode_sync_fresh_alloc_writes_the_record_only` updated (`nlevels` 0→1
   per C).

**Open question (flagged, non-blocking).** How the C leg's empty SMs end
with **no body at all** — the condense-rewrite would seem to leave a 16 B
body (`used>0`), but the decodes show `nblk=1` HOLE + `used=0x0`. Most
consistent reading: alloc + unflushed-add at create txg with the allocs
routed to log SMs, then truncate-on-drain with no net `space_map_write`
entries in this workload. Re-verify empirically on the harness re-run; the
OX-side target shape is settled by the decode either way.

**Empirical verification — DONE (2026-11-07, C-zfs env on-box).**
`lifecycle_stepwise.sh --vdev=single --mode=compare`: all 20 steps rc=0 in
both cells; first data-region divergence remains `create_pool` (the known
Component-3 placement/geometry delta). Decodes (`lc_sm.py`/`lc_dn.py` on the
fresh OX leg): SM 135 now `used=0x400` (1024 = psize×1, bonus excluded —
the pre-fix build read `0x540`), `nlvl=1`, `nblk=1` real bp — the residual
delta vs canonical `used=0xc00` is exactly the ×copies bucket. C-import
gate on the retained step-01 OX image: `zpool import -d <ox dir>
sw_single_ox` → `zdb -e -p sw_single_ox` (no errors) → `zpool export` —
all clean. (The step-01 OX pool imports and passes C's extended check — the
drain fix introduced no C-invisible corruption.) Note: the drain branch is
NOT exercised by this lifecycle (ms0 never fully drains — it holds the
persistent MOS + pool metadata), so the drained shape rests on the unit
tests above; a churn workload touching-and-freing a *second* metaslab would
exercise it end-to-end. **Pitfall hit this run:** the harness drives
`target/debug/{ofs,opool}` — the first run of the day used a stale pre-fix
binary (decodes still showed `used=0x540`); `cargo build -p ofs -p opool`
and re-run before trusting any decode.)

**Pitfall — the import gate MUST run on a copy.** `zpool import` +
`zpool export` **rewrites the OX data region in place**: on the first (in
place) gate the step-01 OX image went txg 1→17, 41→47 objects; C
materialized 5 SM objects (ids 3–7) for its own metaslabs and re-synced SM
135 (used `0x400`→`0x80000`, 3×160 KiB body). Before/after 4 KiB diff of
the copy: label-region blocks + five data-region fixup groups at logical
16/32/48/64/80 MiB (= the first blocks of metaslabs 1–5 under C's 16 MiB
metaslabs) — i.e. C's export-sync ran `metaslab_sync` and, per its own
layout, allocated SMs for every metaslab OX left lazy-but-touched. The OX
pool is **importable and C-fixable**, not C-normalized; treat a
label-only rewrite as the acceptance, and run any import on a `cp` of the
leg (harness ximport mode already does this). Artifacts contaminated by an
in-place import must be regenerated by re-running the harness (done).

**Component-3 geometry anchors settled (2026-11-07, `zdb -vvv` on the
C leg + source):** 128 MiB single vdev → `metaslab_shift: 24` (16 MiB
metaslabs), `ashift: 9` — **OX's current `metaslab_shift_for` (Klaras
floor 24) already matches the live C kernel** (the floor is NOT a
divergence; the live `highbit64`/clamp yields 24 here). The real
structural deltas at create_pool: (a) C splits the 8-metaslab vdev into
**7 normal + 1 embedded-log class** (`vdev_metaslab_init` moves the
emptiest metaslab to `spa_embedded_log_class`, vdev.c ~L1690;
`zdb`: `metaslabs 7`, `ms_unflushed_phys object 260`) — OX keeps all 8
in the normal `metaslab_array` and has no embedded-log SM;
(b) C materializes an SM per *touched* metaslab (C leg: 9 data-ish SM
objects at create vs OX's 1) — placement-driven, the Component-3
allocator-cursor item; (c) SM body/units deltas (OX SM 135: `indshift=12`,
`smp_length=200` against a 128 K body; C SMs `indshift=14`,
`smp_length` = true body bytes (360/592)) — the SM codec item.

### 1.11 — 2026-11-07: OFFSET RECONCILIATION RESOLVED + definitive final allocation list

**The §1.10/handoff "wall" (blkptr offsets vs SM contents not reconciling) is
CLOSED.** The hypothesis that the harness label/offset assumptions were wrong
is **disproven by the fork source** — the decoder geometry is *correct*, not a
bug:

| assumption | value | fork proof |
|---|---|---|
| DVA offset decode | `(w1 & 0x7fff…)<<9` | `DVA_GET_OFFSET` = `BF64_GET_SB(w1,0,63,SPA_MINBLOCKSHIFT,0)` = `(w1&mask)<<9` (`spa.h:404`, `bitops.h:67`); `SPA_MINBLOCKSHIFT=9` |
| `LABEL_START` | `0x400000` (4 MiB) | `VDEV_LABEL_START_SIZE = 2*sizeof(vdev_label_t)+VDEV_BOOT_SIZE = 2·0x40000 + (7<<19) = 0x400000` (`vdev_impl.h:560`) |
| uber ring base | `0x20000` | `offsetof(vdev_label, vl_uberblock) = 8K(pad)+8K(be)+112K(phys) = 0x20000` (`vdev_impl.h:535-540`) |
| 4 label magics | `0x21000,0x61000,0x7fa1000,0x7fe1000` | the 4 labels of a 128 MiB vdev (`VDEV_LABELS=4`): `0`, `0x40000`, `psize−0x80000=0x7F80000`, `psize−0x40000=0x7FC0000`, each uber at ring slot 4 (`0x1000` in) |

So `lc_mos.py`'s `decode_dva`/`LABEL_START`/`find_uberblock(ring_base=0x20000)`
are all correct for this file vdev. **Do not "fix" them.** (The only harness
bug found was in the SM decoder — see below.)

**Harness bug fixed (this session):** `lc_sm.py` decoded the *whole* physical
block as entries instead of stopping at `smp_length`, so log-SM blocks (small
`smp_length`, large zero-padded block) yielded thousands of spurious
`ALLOC off=0x0 run=1` zero-entries (e.g. obj 132 showed `entries=16355`). Now
`decode_entries(data, smp_length)` bounds at the map length (mirrors C's
`space_map_load_length`, `space_map.h:212`); obj 132 cleanly decodes to 45
entries, net `alloc_units−free_units = 18u = 9216 B = smp_alloc` ✓.

**SM object taxonomy (C leg, step-01, 10 type-8 objects):** the *normal*
per-metaslab SMs (259, 261–266) hold the base state (empty ones are
*touched-then-drained* per §1.10); the *log* SMs hold the per-txg delta log —
**132 (txg5), 258 (txg4), 384 (txg6)** — and are the **authoritative** record
of *which vdev offset* each alloc/free hit (global vdev offsets in the 2-word
entries). `ms_unflushed_phys` = obj 260. The final allocation state = normal
base + log deltas (txg4→5→6); the surviving set is the live blkptrs.

**DEFINITIVE FINAL ALLOCATION LIST (parity target for step-01 create).**
Extracted by the new `lc_alloc_list.py` (union of every live vdev-0 region in
the MOS tree, grouped by 16 MiB metaslab): **69 distinct regions, 3631 KiB**,
spanning **ms0, ms1, ms3, ms4, ms6** (ms2 and ms5 are fully freed by txg6 —
they appear only in the txg4 log SM, obj 258). Structure that OX must
reproduce:

- **ms0 ≡ ms1** — identical within-ms offsets & sizes (10 regions, 357 KiB
each) → the **PRIMARY (ms0) / SECONDARY (ms1)** copy pair.
- **ms3 ≈ ms4** — near-mirror (within-ms offsets differ by a constant 0x200;
13 regions, 853 KiB each) → a copy pair.
- **ms6** — 23 regions, 1210 KiB; hosts the **CLAIM** copies (e.g. the root
block's copy2).
- **root block (triplicated)** copies land at **ms0+0x5600 / ms1+0x5600 /
ms6+0xca00** — i.e. *not* ms0/ms1/ms2; the claim copy is deliberately in a
distinct metaslab (the `metaslab_is_unique` per-copy spread).

**Root-cause correction to Component-3 item 3.** The "7+1 metaslab scatter"
is **not** a weight tie-break artifact; it is the **PRIMARY/SECONDARY/CLAIM
per-copy demotion** (`find_valid_metaslab` + `metaslab_is_unique`,
`metaslab.c` ~L4912/5020) *plus* the within-metaslab `metaslab_df_alloc`
cursor (`ms_lbas[]` per alignment bucket, packs from `ms_start`, advances
monotonically). OX's `alloc_block_replicas` does **3 independent first-fits**
(all copies → ms0); that is the core placement divergence to replace.

### 1.12 — 2026-11-07: Component 3 closed out — allocator port + the claimed-ID persistence fix

**The C `metaslab_group_alloc` parity port (Component 3) is complete** (the
`dmu/space.rs` + `metaslab/mod.rs` allocator engine, Session 3). What it
implements, against the C references:

- the **allocator-index dimension** (the group rotor over the per-metaslab
  maps, C `metaslab_group_alloc` / `mg_alloc`);
- **`find_valid` / uniqueness / activation / `ms_new` semantics** with
  **`try_hard=false`** (C `find_valid_metaslab` ~L4912 +
  `metaslab_activate` / `metaslab_new`); Session-3 **corrected
  claim-reuses-active finding**, verified against `metaslab.c` L4912/L3591:
  a claim that finds no *new* metaslab **reuses the active primary** —
  **do not** assert `None`/ENOSPC for a claim on a ≤2-metaslab group;
- the **4 prior bug fixes** landed in Session 3 (allocator engine; details
  in the Session-3 record);
- one **recorded divergence, not masked**: the **CLAIM-passivate
  weight-recompute** does not reach byte parity.

**The claimed-ID persistence fix (Session 4, LANDED + verified).** Root cause
of the failing `dsl::pool::tests::import::gate_refuses_a_deduped_dataset`
(panic `InvalidArgument` in `sync_space_maps` → `set_bonus(138)` on a
`DSL_DIR` dnode): the MOS objset's `claimed` object-id set — the pre-wired
canonical space-map ids (136–140, claimed via `next_object` at
`create_with_config`, **claimed but not materialized**) — lived **only in
memory** (`Objset::claimed`); `Objset::open` reset it on every reopen, so
`create_dataset_new`'s fresh `next_object` re-handed 136–140 to the dataset's
dir/dsobj/childmap/props, clobbering the space-map slots (64 MiB pool ⇒
4 metaslabs ⇒ 3 colliding `sm_rest` ids; the 1-metaslab 8 MiB pools masked
the bug — their single pre-wired id the fresh path overwrote cleanly).

**Fix (all under `crates/oxidefs-zfs/src`):**

1. `dmu/space.rs` — `ObjsetRecord` (the durable half in `sb.objsets`) gains
   `pub claimed: BTreeSet<u64>`; `ObjsetRecord::new` starts it empty; the
   legacy superblob round-trip carries it as a **second trailing
   self-terminating section** after `c_views` (a blob without it — or the
   zeroed 256 KiB device tail — deserializes with no claims, so old-format
   blobs stay readable; `serialize_roundtrip_preserves_state` extended + the
   legacy-truncation arithmetic corrected to cut both sections).
2. `dmu/objset.rs` — `Objset::open` **seeds** `claimed` from the record;
   `next_object` / `next_zoid` mirror every hand-out into
   `record.claimed`; `free_object` / `free_object_gated` mirror every
   removal (the record stays the only claim state that outlives an instance).
3. `dsl/pool/sync.rs` — **defense in depth**: the `sync_space_maps`
   **fresh** path now carries the guard the drain path already had — a
   pre-wired slot whose id is now a materialized **non-space-map** object is
   stale: clear the slot and hand out a fresh id instead of failing
   `set_bonus` on the foreign dnode (degrades gracefully, never corrupts).

**Validation:** `gate_refuses_a_deduped_dataset` green; full
`cargo test -p oxidefs-zfs --lib` → **1314 passed, 0 failed** (the 1313
prior + this one). The other multi-metaslab (64 MiB) tests were always green
only because they materialize the space maps **before** the dataset create —
`gate_refuses_a_deduped_dataset` is the first create-then-sync order and the
canary for claim persistence. (The `XXX-*` diagnostics markers added while
root-causing are removed again.)

### 1.13 — 2026-11-07: the `vd=None` wiring bug LANDED — OX now spreads ditto across metaslabs

**Symptom (decode, `lc_alloc_list.py`, step-01 `create_pool` legs, both
128 MiB / 8 metaslabs of 16 MiB):** before the fix OX **triplicated
correctly** (3 DVAs per blkptr, `mos_copies=3` active) but **every copy of
every block landed in one metaslab (ms1)** — 42 objects ⇒ 126 regions =
42×3, all in `0x1000000..0x1032000`. C spreads the same triplicated MOS
blocks across **distinct** metaslabs (this run: ms0/ms1/ms2/ms3/ms5).

**Root cause (the `vd=None` wiring bug).** `create_with_config`
(`dsl/pool/create.rs`) built the group with `MetaslabGroup::from_geometry`
(**`vd = None`**), and the A→B reopens in `dsl/pool/croot.rs`
(`decode_from_array` / the `from_geometry` fallback) did the same. In
`metaslab/mod.rs` `alloc_dva_locked`, the C per-copy demotion
(`metaslab.c:5020-5030`) and the uniqueness check
(`metaslab_is_unique`, `:4704`) both test `Some(vd) == my_vd` /
`Some(vd) != my_vd` against `my_vd = self.vd = None`. Those `Option`
comparisons **never fire**, so:

- every copy stays **PRIMARY** (the demotion never advances to SECONDARY →
  CLAIM), and
- the uniqueness check is always vacuously true (a copy is "on a different
top").

With every copy PRIMARY, the group's **sticky primary** (bound on the first
alloc) absorbs **all** replicas into the same metaslab — exactly the
"all in ms1" decode. The unit tests passed because they build the group
with `from_geometry(Some(0), …)` — the production paths were the only
`None` callers.

**Fix (all under `crates/oxidefs-zfs/src`):** pass the top's vdev id so the
group's `vd` matches the id the group is later registered under
(`set_c_space` wraps a single top as vdev **0**; `set_c_space_multi`
registers each top under `top.vdev_id`), so `prior_dvas` (which carry that
same id from `SpaSpace::alloc_dva`) compares equal and the demotion +
uniqueness engage:

- `dsl/pool/create.rs` — `from_geometry(Some(0), …)` (single-top pool is
  root child 0);
- `dsl/pool/croot.rs` — `decode_from_array(Some(top.vdev_id), …)` and the
  `from_geometry(Some(top.vdev_id), …)` fallback.

**Validation:** full `cargo test -p oxidefs-zfs --lib` stays **1314 passed,
0 failed** (the spread unit tests already use `Some(0)`, so they were green
before and after; the production paths now behave like them). Re-decoding
the step-01 legs after the fix:

| leg | uber | live objs | regions | spread |
|---|---|---|---|---|
| **ox (fixed)** | txg=1 | 44 | 132 = 44×3 | **ms1(44)/ms2(44)/ms3(44)** — one copy of each object in each of 3 distinct metaslabs |
| **zf (C)** | txg=5 | 48 | 60 | ms0(5)/ms1(5)/ms2(15)/ms3(15)/ms5(20) |

OX now exhibits the **C-parity distinct-metaslab triplication spread**
(one copy per metaslab, head-packed), instead of collapsing into a single
metaslab. C's *exact* metaslab set is per-run non-deterministic (see the
§1.11 golden vs. this run) — the parity target is the **pattern** (distinct
metaslabs per copy), which OX now matches.

**ms0-skip fine point — RESOLVED (Session 8, 2026-11-07).**
OX's PRIMARY copy used to start at **ms1**, not ms0 (it consistently
skipped ms0), whereas C anchors PRIMARY on a still-fresh ms0. Root
cause: OX's create flow interleaves **single-copy 512-byte dnode-record
staging** allocations (`alloc_block`) *before* the triplicated blocks,
and the simple region-order first-fit path
(`MetaslabGroup::alloc`) **never bound the sticky P/S slots** — the
first staging alloc dropped ms0's weight below the still-fresh
metaslabs', so the triplicated PRIMARY bound **ms1**.
**Fix (landed):** `MetaslabGroup::alloc`
(`crates/oxidefs-zfs/src/metaslab/mod.rs`) now delegates to
`alloc_dva(asize, &[], 0)` — a single-copy block is a **PRIMARY**
(`numpriors == 0`, `metaslab_group_alloc`, `metaslab.c:5012`) and takes
the same sticky P/S path as triplicated blocks: the first allocation
picks the best fresh metaslab (weight comparator — fresh beats
partially-used — so a fresh pool anchors ms0, as in C) and **binds**
the allocator's primary slot to it; later single-copy allocations reuse
the bound metaslab until passivation. The simple per-metaslab
region-order first-fit is gone. C-faithful: C's single-copy blocks
(dataset data, `copies=1`) go through the same sticky machinery and bind
sticky — OX's simple `alloc` was the one unfaithful piece.
**Test impact:** `encode_decode_roundtrip_preserves_allocation` now
asserts the C-faithful divergence between a live pool (sticky primary
still bound → keeps packing ms0 at its next free unit) and a
re-imported pool (allocator binding is in-memory state, reset on import
→ `find_valid_metaslab` prefers the fresh metaslab over the partially-
used ms0) — the old equality assertion assumed the simple path. All
other group-level tests unchanged and green (first-alloc anchors
`DATA_START`/ms0 either way).
**Decode (fresh step-01 `create_pool` legs, post-fix):**

| leg | uber | live objs | regions | spread |
|---|---|---|---|---|
| **ox (fixed)** | txg=1 | 43 | 129 = 43×3 | **ms0(43)/ms1(43)/ms2(43)** — root P/S/C = ms0+0xc1400 / ms1+0xc000 / ms2+0xc000 |
| **zf (C)** | txg=5 | 49 | 60 | ms0(4)/ms1(4)/ms3(16)/ms4(16)/ms6(20) — root = ms3+0x9a00 / ms4+0x9a00 / ms6+0x8200 (per-run non-deterministic; the §1.11 golden C run anchors the root at ms0+0x5600 / ms1+0x5600 / ms6+0xca00) |

OX's PRIMARY now anchors the fresh ms0 — the §1.11 C parity target —
while C's exact anchor varies per run (per-thread allocator selection
across its multi-txg create). The earlier "reorder allocations in
`create_with_config`" lever was never viable (dnode records must exist
before any dnode-array block can pack them — `assemble_mos_root`) and
is superseded by this fix. **Validation:** `cargo test -p oxidefs-zfs
--lib` shows **0 new failures** vs. the pre-change baseline (the 11
failing tests are the in-flight indshift-17 flip thread, unrelated —
identical failure set before and after); `cargo build -p ofs -p opool`
clean; full `lifecycle_stepwise.sh --vdev=single --mode=compare`: all
20 steps rc=0 on both cells, first data divergence remains
`create_pool` (C's per-run placement/txg non-determinism — the
tolerated pattern class).
**Dataset copy-count audit — CLOSED (2026-11-07, commit 959fdbe8).**
The carry-forward audit found `sync_block`/`sync_spill` were passing the
pool-global `mos_copies` (3) into **dataset** data-block writes, where C
uses the dnode's objset copies (dataset `copies = 1`, `dmu_write_policy`
→ `zp_copies = os->os_copies` for all block kinds). Fixed with an
objset-scoped `Dnode::write_copies()`. Verified end-to-end on a fresh
C-model OX leg (128 MiB, `opool create` + `ofs create` + `ofs fs
write`): both 4 KiB dataset data blocks decode with **`nv_dva=1`**
(DVA1/DVA2 empty), while every MOS block stays `nv_dva=3` — the C
shape. (Decode note: dataset dnodes live in the golden ZPL fixture
blocks, not the MOS dnode array; locate the data block by payload
content, then decode the blkptr that references it — the DVA word
packing is `asize>>9 | vdev<<32` / `offset>>9`, per `lc_mos.decode_dva`.)

### 1.14 — 2026-11-07: the indshift flip (17/14) + per-dnode keying LANDED — §5 pitfall closed

**What landed.** The Tier-A `indshift` delta (§1.7 item (e), §1.8 item 4,
§1.10(c)) is closed in two halves:

1. **The flip** — `Dnode::allocate` now sets `dn_indblkshift =
   DN_MAX_INDBLKSHIFT` (17, C `zfs_default_ibs`, `dnode.c:83`) on every
   fresh dnode; a new `Dnode::set_indblkshift` (clamps 12–17, legal while
   `top_level()==0`) + `Objset::set_indblkshift` give the fresh
   space-map path (`dsl/pool/sync.rs`) C's `space_map_ibs` = 14
   (`space_map.c:61`). `SPACE_MAP_IBS` lives in `dsl/pool/layout.rs` next
   to `SPACE_MAP_BLOCKSIZE`.
2. **Per-dnode keying** — the flip is only safe once the in-memory bptree
   is keyed by *each dnode's own* `indblkptrs` (1024 at 17, 32 at a
   C-origin 12), not the global 32: `dnode/blockmap.rs` (`ancestor_of` /
   `required_top` / the `alloc_block_locked` span) threads
   `indptrs = Dnode::indblkptrs(&phys)`; `dbuf.rs::parent()` divides by
   `self.dnode.indptrs()`; the level-≥1 hole size in `dbuf.rs::read()` is
   `Dnode::indblksize(&phys)`; new instance accessor `Dnode::indptrs()`;
   the dead fixed-32 `Dnode::top_of` is deleted. Serialization
   (`dnode_sync`) and load (`load_blocks`) were already shift-aware and
   are unchanged. This also removes the dummy all-hole interior blocks
   (a ≤3072-block OX object now serializes to C's exact single-128-KiB-
   interior shape), and fixes quota-table objects (blkid = uid ≥ 32)
   round-tripping, which fixed-32 keying silently serialized as holes.

**Test updates (the §5 pitfall set, now closed).** `dnode/tests/commit.rs`
two-level test: 33 blocks → **one** 128 KiB interior, `dn_used =
33·DBLKSZ + (1<<17)`, 34 writes, single top block with 1024 slots (real
iff blkid ≤ 32); both three-level tests pin `dn.set_indblkshift(12)`
(the legal C-origin minimum) so 100 blocks still span three levels;
`dbuf.rs` hole-size assert → `1<<17`, parent-link tests renumbered to
1024-keying (blkid 1064 → slot 1) with the 3-level case pinned at shift
12; `tests/blockmap.rs` renumbered (two-level extent `3×1024 = 3072`;
promote at blkid 3072); `tx.rs` commit-order test pins shift 12 to keep
its 2-interior case.

**Validation.** `cargo test -p oxidefs-zfs` **1314 lib / 0 failed**
(back to baseline; the 11 flip-thread failures of the pre-keying state
are gone); `cargo build -p ofs -p opool` clean, no warnings;
`lifecycle_stepwise.sh --vdev=single --mode=compare`: all 20 steps rc=0
both cells, first data divergence remains `create_pool` (C per-run
placement/txg non-determinism — the tolerated pattern class). Step-01
decode (fresh pair): OX meta-dnode **indshift=17**, every OX object
dnode **indshift=17**, OX SM dnodes (135/137/138) **indshift=14** —
matching the C leg's 9 SM dnodes (all **indshift=14**, `bt=7`,
bonus=320); OX spread still **ms0(43)/ms1(43)/ms2(43)** with root P/S/C
= ms0+0xc1400 / ms1+0xc000 / ms2+0xc000 (the §1.13 sticky-PRIMARY fix
holds post-keying); the object-count delta (43 vs 49) is entirely
SPACE_MAP dnodes (3 vs 9 — the known SM-lifecycle class, §1.7/§1.8). The
`ofs --test spa_get` failure was verified byte-identical pre/post this
change (env/golden class, not this work).

> Supersedes the §5 pitfall "Do not flip the object-dnode `indshift`
> default 12→17 without updating the 4 K-interior test assertions" —
> the flip **and** its test updates are now landed, together with the
> per-dnode keying that makes the flip safe.

### 1.15 — 2026-11-08: Component 4 LANDED — salt/GUID sources are real random draws (commit `309368ac`)

**The change.** All five §1.1 mask-class identifiers that were
name-derived / FNV / fixed-constant are now **per-run random draws** from a
new `EntropySource` trait (`crates/oxidefs-kernel/src/random.rs`), matching
C's `random_get_pseudo_bytes` → `/dev/urandom` (`spa.c:7316` et al.) and the
§1 goal's "same *class* of source" rule (no deterministic stand-ins):

| Value | Was | Now |
|---|---|---|
| `pool_guid`/`top_guid`/per-vdev guid | FNV-1a over name (`spa/mod.rs::guid_from_seed`) | random draw per create (`records.rs::next_guid()` → `draw_guid(&entropy)`) |
| `checksum_salt` 32 B | FNV-1a over name (`layout.rs::checksum_salt`) | 32-byte random draw |
| ZAP `mz_salt` | fixed `NAME_ZAP_SALT` / `ZFS_ZAP_SALT = 1` | per-ZAP random draw (`Zap::create*` takes `salt: u64`; `salt == 0` → `InvalidArgument`) |
| `ds_guid` | counter / hardcoded 1,2,3 (`create.rs`) | 8-byte random per dataset |
| `ds_fsid_guid` | derived from guid | independent random draw |

**Backends.** `StdEntropy` (userspace production; `getrandom::fill` over
`/dev/urandom`) and `SplitMixEntropy` (deterministic `AtomicU64`-seeded
placeholder for no_std/in-kernel + test fixtures — a fixed seed gives
reproducible pools in tests). The kernel no-panics invariant holds: draw
helpers loop-while-zero (C's guids are non-zero) with an `unwrap_or(1)`
fallback. `Arc<dyn EntropySource>` is built via `entropy_arc(source)` (kernel
`Arc` lacks `CoerceUnsized` on stable).

**CLI byte-parity fallout (the expected class).** `guid` is now ~19-digit
random, so the `zfs get` tables that byte-pinned it broke, *and* the value
column's width shifts with the digit count. Worse class: `used`/`available`
are now per-run volatile **because the random entropy flows into dnode bonus
/ ZAP block-0 content, and those blocks are LZ4-compressed before
allocation** (`compress/lz4.rs::lz4_stored_size` is content-dependent,
512 B alloc units) — observed `used` ∈ {853504, 855040} (Δ1536 = 3×512 B)
while `objsetid` stayed stable at 140. **C has the same behavior** (random
salt/guid + compress-before-alloc of the same blocks), so this is the §1.1
mask class, not a gap. Test handling: `commands/ofs/tests/get_full.rs`
(14/14) and `spa_get.rs` (3/3) now **extract** the volatile values from the
real `ofs get` output, bound-check them (sanity band only — the stale pre-C4
pins fall inside the band), and **re-render** the table at the actual
values (widths computed from content, last column unpadded — the
`get.rs::render_table` rules), byte-pinning every other byte. `objsetid` pin
updated 138 → 140 (stale since the metaslab-parity commits; verified stable
at 140 at both HEAD and post-C4).

**Component-4 regression found + fixed (this session):**
`opool phase_c_cli::remove_drops_the_added_top` (passing at HEAD, failing
post-C4): `Spa::vdev_remove` dropped the top from the vdev table but **never
from the pool's space allocator** — `croot.rs` installs one `SpaSpace` group
per top at import, so the removed top's group stayed allocatable, and the
commit sync's space-map dnode allocation (`SpaSpace` rotor) could land on the
removed top. The deeper latent bug: the **dnode home** is modeled
pool-wide as bare RAW offsets (registry = bare offset; `write_raw` /
`free_block(0, …)` all assume top 0), yet `allocate_dnode_full` and
cow_c_view` used the generic multi-top rotor. Fix: `SpaSpace::remove_group`
+ `DmuSuperblock::alloc_block_top0` (dnode home from top 0 **by
construction**) + `DslPool::remove_space_group`; `vdev_remove` now drops
the group before the commit sync (C `vdev_free` frees the vdev's
metaslabs — neither allocatable nor counted; `sync_space_maps` then skips
the top with no group). `phase_c_cli` 9/9, full workspace green.

**Validation.** `cargo test --workspace` all suites **0 failed** (oxidefs-zfs
1314 lib, oxidefs-server 147, ofs 122 incl. `get_full` 14/14 + `spa_get`
3/3, opool 125 incl. `phase_c_cli` 9/9). `tests/parity/gate3.sh` (the
label-compare oracle, `label_compare.py` `CONFIG_MASKS_TOP`): C pool vs OX
pool, same name+size → **all 4 labels structurally equal** modulo the guid
masks (`pool_guid`, `top_guid`, `guid`, `txg`, `ub_guid_sum`,
`ub_timestamp`); both legs now persist a real MOS payload (non-hole
`ub_rootbp`, real obj 0 dnode — the K2-era "HOLE" note is stale).
`lifecycle_stepwise.sh --vdev=single --mode=compare` (re-run post-C4,
2026-11-08): all 20 steps rc=0 on both cells; the first data-region
divergence remains `create_pool` (step 1; 20 label + 84 data blocks —
the known §1.7/§1.8 ZAP/space-map + dnode-geometry delta), i.e. C4
introduced no new divergence.

### 1.16 — 2026-11-08: step-01 `create_pool` difference list + OX-source attribution

Verified against the real `leg_0.img` of **both** legs (`results/stepwise/single/steps/01_create_pool/{ox,zf}/leg_0.img`, 128 MiB each) with the throwaway `zz_decode.py`. Both legs' MOS decode cleanly and **agree on objects 1, 32–63** (identical IDs + types). Every row below is a genuine OX↔C divergence, each mapped to the OX source that *produces the OX value* and the C reference it should match.

| # | Field | OX | C | Root cause in OX source | C target |
|---|-------|----|----|-------------------------|----------|
| **1** | **Metadata-block compression** (ZPL objset root `obj54 ds_bp`, + every dataset dnode-array / interior block) | **LZ4** (c=15) ✅ *assembly path* (was `Off`); still `Off` (c=2) on the *normal write path* (separate finding) | `LZ4` (c=15, `asize=512`) | **(a) assembly path ✅ FIXED 2026-11-09 (Finding #1):** `write_data_objset_root_at` → `zpl_block`/root now write **every** ZPL-tree block through `records.rs write_arc_block(…, ZioCompress::Lz4)` and **reserve at the LZ4-stored size** (`lz4_stored_size`; incompressible → `Off`, exactly as C) — matches C's decoded oracle byte-for-byte (7 blocks: root 4096→512, 5×128 K→1 K, 2×16 K→512/1 K, all c=15). **(b) normal write path (SEPARATE finding, still open):** `dmu/dnode/commit.rs:209 write_compression()` is still MOS-gated (`Lz4` only when `objset == DMU_MOS_OBJSET_ID && mos_copies()>1`); it is *not* on step-01's golden-fixture path, so step-01 parity does not depend on it. | `dmu.c:2359,2384-2385` — `ismd` (level>0 / metadata type / spill) ⇒ `compress = zio_compress_select(spa, ZIO_COMPRESS_ON, ZIO_COMPRESS_ON)` ⇒ **LZ4 on any objset**, independent of the pool's `deflate=1` (which is the RAID-Z deflate flag, `spa.c:7288`, *not* compression). |
| **2** | `ds_creation_time` (ctime) of every dataset created at pool-create (objs 45/48/54…) | `0` → **wall-clock** ✅ | wall-clock (e.g. `1794132877`) | `dsl/pool/create.rs:676,707,730` — `dsl_dataset_bonus(..., 0 /* ds_creation_time — the O1 pool-create path stamps none */, ...)`; in-mem `create.rs:1065,1088,1117` also pass `0`. | `dsl_dataset.c:1208` — `dsphys->ds_creation_time = gethrestime_sec();` |
| **3** | `ds_referenced/compressed/uncompressed/unique` (root ds) + root dir & `$MOS` dir `dd_used/compressed/uncompressed` + `dd_used_breakdown` + dir `dd_creation_time` ✅ **mechanism FIXED 2026-11-09** (residual byte deltas → **#1**) | OX: ds `727552/727552/727552` uniq `727552`; root dir `855040/770048/770048` breakdown `[727552, 0, 127488, 0, 0]`; `$MOS` `127488/42496/42496` breakdown `[127488, 0, 0, 0, 0]` | C: ds `24576/12288/12288` uniq `24576`; root dir `122880/45056/45056` breakdown `[24576, 0, 98304, 0, 0]`; `$MOS` `98304/32768/32768` breakdown `[98304, 0, 0, 0, 0]` | **Before:** `layout.rs` `dsl_dataset_bonus()` built `DslDatasetPhys{..zeroed()}` (the four charge fields never set); the root/`$MOS` dirs were seeded `used=comp=uncomp=used_space()` with a single-class breakdown (root dir all-`DD_USED_CHILD`, $MOS all-`DD_USED_HEAD`) and a zero dir ctime. **Now:** `pool.rs` carries a `data_charge: BTreeMap<dsobj, (used, comp, uncomp)>` ledger, fed by `charge_data_block()` at every ZPL-tree block write (`create.rs` `zpl_block` + the data-objset root write); `seed_dir_used_space()` splits the pool's `used_space()` into the **data** share (the ledger — root dir `DD_USED_HEAD`) and the **MOS** share (the remainder — root dir `DD_USED_CHILD` / $MOS dir `DD_USED_HEAD`), with `mos_comp = mos_used / mos_copies` (a triplicated MOS block reserves `copies` × stored size; MOS is metadata so `comp == uncomp`) and `seed_ds_bonus()` stamping the root ds's ref/comp/uncomp/uniq (uniq == ref — a fresh dataset's blocks are all unique to the head); `dsl_dir_bonus()` now takes `creation_time` (the four pool-create dir call sites pass the pool's `now`; `create_ds.rs`/`clones.rs` pass `self.creation_clock`). **Residual (NOT faked, attributed to #1 + replica count):** C's data tree is LZ4 at **2 data replicas** (ref `24576 = 2 × 12288`/replica, `comp = ref/copies`) while OX stores the same 12-block ZPL tree **plain at 1 replica** (ref = Σ lsize = `727552`); the MOS-share delta (OX `127488` vs C `98304`) is the honest MOS content/LZ4 delta. `comp = used/copies` is exact for single/leaf vdevs (`asize == psize`) and over-counts on raidz (parity in asize) — flagged for the raidz harness. | `dsl_dataset.c:139` (`dsl_dataset_block_born`), `:1208` (`ds_creation_time`), `:1412` (`dsl_dataset_recalc_head_uniq`); `dsl_dir.c:1556` (`dsl_dir_diduse_space_impl`). Test pin: `oracle_root_and_mos_dir_records_match_in_memory` re-pinned to the honest split (expected values derived from `data_charge_total()` + `mos_copies()` — no magic numbers); full suite green (1317 lib + 21 integration / 0 failed). |
| **4** | **MOS dnode data-block size (`dn_datablkszsec`) — dataset records, every micro ZAP, the BPOBJ group, feature ZAPs** ✅ **FIXED 2026-11-08** | **C oracle:** 512 (dataset records + all small micro ZAPs); 128 KiB (free/seed BPOBJs); 16 KiB (sync_bplist); **1536 / 2048 / 3072** (grown feature ZAPs feat_write/feat_read/enabled_txg); 16 KiB FAT (feat_desc, pool dir) | OX was `4096` everywhere (dataset records, all micro ZAPs, BPOBJs) and jumped micro→fat 16 K with **no +512 growth path** | Dataset records + ZAPs: `dsl/pool/layout.rs` `MOS_BLOCKSIZE = 4096` passed to `mos.create_object(...)` / `zap_block0(...)` for every MOS ZAP; BPOBJs created at the same default; `zap/core.rs` `micro_add_or_upgrade` went straight to `micro_upgrade` (16 K FAT) on overflow. **Now:** `create.rs` creates the 512-group at `MIN_BLKSIZE` (512), `free_bpobj`/`root_dl_bpobj`/`head_dl_bpobj` at `OLD_MAXBLOCKSIZE` (128 K), `sync_bpobj` at `SYNC_BPOBJ_BLOCKSIZE` (`1<<14`, C `spa.c:7302`); `micro_add_or_upgrade` grows by `+SPA_MINBLOCKSIZE` (512) on overflow while `size+512 ≤ ZAP_MICRO_MAX_SIZE` (128 K) and only then upgrades to FAT 16 K. | C rule (all source-verified this fork): **every** `zap_create`-style ZAP + dataset record **starts at 512** (`zap_create_impl(..., leaf_blockshift=0)` → `dmu_object_alloc(os, ot, 1<<0, ...)`, `zap_micro.c:876` → `dnode_allocate` `blocksize==0` → `zfs_default_bs` / else `P2ROUNDUP(blocksize, SPA_MINBLOCKSIZE)` = 512, `dnode.c:733-745`; dataset records `dsl_dataset.c:1192`); **growth** on a full micro add: `newsz = db_size + SPA_MINBLOCKSIZE`; `newsz > zap_get_micro_max_size` (`SPA_OLD_MAXBLOCKSIZE` = 128 K, `zap_micro.c:61,675-700`) → `mzap_upgrade` → **FAT 16 K** (`fzap_default_block_shift = 14`, `zap.c:91`), else `dmu_object_set_blocksize(+512)`; **slots = `size/64 − 1`** (`MZAP_ENT_LEN = 64`, `zap_impl.h:48`) — so C's 25/22/42-entry feature tables land at **2048/1536/3072** exactly; **BPOBJs** = 128 K (`bpobj_alloc(os, SPA_OLD_MAXBLOCKSIZE, ...)` `bpobj.c:79`; seed BPOBJs `dsl_deadlist.c:540`; `free_bpobj` `dsl_pool.c:457`) except deferred `sync_bplist` = 16 K (`spa.c:7302`, `1 << 14`). Test pins: `parity_o1_d1_*`/`d2_*`/`d5_root_ds_zapified` (512) + new `zap` growth tests (`micro_grows_by_min_blocksize_on_overflow`: 512→1024→1536→2048, durable across reopen; `micro_name_too_long_upgrades_to_fat`: 16 K). Full suite green (1317/0). |
| **5** | Object IDs + count of space-maps / vdev-zaps / metaslabs | **43** dnodes; SMs at **135,137,138** (allocated last); **3** space maps | **48** dnodes; SMs at **3,4 + 98–104** (early+late); **8** space maps | `dsl/pool/create.rs` `create_with_config` allocates the SM / vdev-zap / metaslab objects **after** the DSL core (32–63), in a single txg — so their IDs land high (128–138). | Allocator-driven, interleaved across txgs (`dsl_dataset.c:1194` `dmu_object_alloc`; metaslab/SM spread; see `99.06_D6_D7`). |
| **6** | **FAT-internal / dnode-geometry deltas** (open) | feat_desc FAT: OX `nblk=2` vs C `nblk=3`; ZAP dnodes: C `nblk=3` vs OX `nblk=1`; C pool-dir entry `com.delphix:vdev_zap_map = 128` points at an **absent object** in C's own dnode table | OX: see left | **Do NOT "fix" OX to match the C dangling-pointer anomaly** (obj 128 absent from C's dnode table — a C-side artifact, investigate C separately). The `nblk`/leaf/freeblk deltas are the §1.7/§1.8 dnode-geometry class (decoder heuristics, `zz_decode.py`, are a throwaway probe — re-verify with direct hexdump before pinning). | C `fzap_upgrade` leaf distribution (`zap.c:110`); dnode `dn_maxblkid` bookkeeping. |

**Already at parity (no action):** `checksum_salt` (32 B), pool/top/vdev GUIDs, per-dataset `ds_guid`/`ds_fsid_guid`, ZAP `mz_salt` — all per-run random draws (`create.rs:933` `draw_bytes(&entropy, 32)`, `layout.rs:150-163`, `oxidefs-kernel/src/random.rs` `StdEntropy`→`/dev/urandom`), matching C `random_get_pseudo_bytes`. Component 4.

**Reading of the rows.**
- **#1 is ✅ FIXED (2026-11-09, Finding #1)** — the *assembly path* (`write_data_objset_root_at` → `zpl_block`/root) now stores **every** ZPL-dataset metadata block as **LZ4** and reserves at the LZ4-stored size, matching C byte-for-byte. Verified both legs (data-objset tree walk): obj `54 ds_bp` `lsize=4096 psize=512 c=15`, `os_meta_dnode` `nlvl=6 nblk=3 indshift=17 maxblkid=1`, 5×128 K interiors `psize=1 K` + 2×16 K arrays `psize=512/1 K` — **7/7 blocks LZ4, identical on both legs**. The *normal write path* (`commit.rs write_compression`) is intentionally left MOS-gated `Off` — a **separate finding**, not on step-01's path.
- **#2 is the clearest §1-goal violation — ✅ FIXED.** `create.rs:676/707/730` (and the in-mem `DslDataset::new` at `create.rs:1065/1088/1117`) now stamp the pool's `now` wall-clock instead of `0`, matching C `gethrestime_sec()`. Verified: `cargo test -p oxidefs-zfs dsl::pool` green (123), incl. the `parity_o4_d2_*` pins (children/snap already used `NOW`; no test pinned the *origin* datasets' ctime to 0).
- **#3** is ✅ **mechanism FIXED (2026-11-09)** — the accounting *structure* now matches C on both legs: `used = data + MOS` split, root dir breakdown `[HEAD = data, CHILD = MOS]`, $MOS dir `[HEAD = MOS]`, `comp = used / copies` for the triplicated MOS, root ds ref/comp/uncomp/uniq = the data share (uniq == ref, fresh dataset), and dir ctime = the pool's `now` (OX `1794197577` vs C `1794197578` — a 1-second clock skew between the two runs, within tolerance). The *magnitude* residual is now **only the data-replica-count delta** (C: 2 replicas; OX: 1 replica) — row #1 (LZ4) is closed (2026-11-09), so `comp`/`uncomp` are now **identical** on both legs (`12288`), with `ref`/`uniq` = C/2 (the legitimate single-replica delta, OX data blocks are single-replica vs C's 2).
- **#4 is ✅ FIXED (2026-11-08)** — larger than "change to 512": four distinct C block-size groups (512 micro / 128 K BPOBJ / 16 K sync-bpobj / grown feature ZAPs + 16 K FAT), all now matching the oracle (table in the row above). The two stale `MOS_BLOCKSIZE` test pins (`parity_o1_d1_*` vdev ZAPs, `parity_o1_d2_*` root/top/leaf ZAPs) now assert `MIN_BLKSIZE`; `parity_o1_d5_root_ds_zapified` gained the 512 pin; the C-import gate `a_to_b_write_path_frees_and_destroys_a_dataset` stayed green (unlike #1).
- **#5** is the large structural delta (object IDs / count / SM count) — allocation-dependent (§1.7, `99.06`).

**#1 — the write-path attempt (reverted 2026-11-08) was the *wrong* writer; the *assembly-path* fix LANDED 2026-11-09 (Finding #1).** First attempt mirrored C `dmu_write_policy`'s `ismd` in `write_compression()` (compress when `level>0 || is_metadata(dn_type) || spill`, gated on `mos_copies()>1`). Three findings forced the revert:
 1. **Wrong writer for step-01.** The step-01 ZPL tree (the actual `obj54 ds_bp` + dnode-array blocks) is the *golden fixture* assembled by `write_data_objset_root_at` → `zpl_block`/`write_plain_block`, which hard-code `ZioCompress::Off`. Changing `write_compression()` (the normal write path) does **not** touch those blocks — so the attempt did not close the finding.
 2. **Broke the C-import gate.** `write_compression()` *is* on the normal write path that `dsl::pool::tests::destroy::a_to_b_write_path_frees_and_destroys_a_dataset` exercises (its `os.write(36,0,…)` baseline re-write). That pool is a C-model pool (`mos_copies=3`, `create_with_config`) whose data blocks the `zpl_fixture` writer stores **plain** (a `compression=off` model); compressing the baseline re-write changed the freed-bytes accounting the test pins → **FAILED**. Reverted; full suite green (1315/0).
 3. **Root signal is wrong.** `mos_copies>1` conflates *ditto MOS* with *compression ON*. C's `ismd` forces `ZIO_COMPRESS_ON`→LZ4 for metadata **independent of the pool's compression property** (gated only on the `org.illumos:lz4_compress` feature), so a pool can be `mos_copies=3` *and* `compression=off` (the `zpl_fixture` model) — OX has no separate "compression ON" knob to key off.
 **The correct fix LANDED (2026-11-09, Finding #1):** compress in the *ZPL-tree assembly* — the path that actually writes step-01's `obj54 ds_bp` + dnode-array/interior blocks — via a new shared `records.rs write_arc_block(…, ZioCompress)` (parameterized by the requested compression), reserving at the **LZ4-stored size** (so the free path reads back the persisted stored `asize` — no leak). Two supporting changes closed the free-path leak the compressed reservations would otherwise leave behind: (i) the C-import A→B `DataObjsetOffs` gained a **`charged` list** — every structural block reservation recorded at `(offset, persisted asize)` *independent of the `None` reuse guards*; `destroy.rs free_data_objset_blocks` returns the superseded/orphaned compressed reservations at their own `asize`, **behind its last-reference gate**, deduped by offset (a block the re-pack rewrote in place was already freed there) — this closed the 7×4096 (28672-byte) gate-test leak; (ii) `assemble_data_root`'s excess-free (array shrink) drops freed offsets from `charged` so the destroy cannot double-free them. **Verified:** gate `a_to_b_write_path_frees_and_destroys_a_dataset` PASSES (re-baselined Part-1 kept); full `oxidefs-zfs` suite **1317/0**; `create_pool` data-objset tree **byte-identical LZ4 on both legs** (7/7 blocks, above). The *normal write path* (`commit.rs write_compression`) is intentionally **untouched** — it remains MOS-gated `Off`, a **separate finding** (a pool can be `mos_copies=3` *and* `compression=off`, which the `zpl_fixture` model exercises).

**Corrections to prior notes (this session).**
- The "ZPL meta-dnode `nlevels=6`" is **not** a difference — both legs decode it identically (`type=10 nlev=6 nblk=3 dblksz=16384 maxblkid=1 used=0x3400`). C pre-allocates the meta-dnode to its *max* level for a *dataset* (`dmu_objset.c:1108-1131`: `levels` grows until it holds `DN_MAX_OBJECT`, then `dn_nlevels = levels`); MOS (`ds==NULL`) keeps it small. `dn_nlevels` is a **cap, not the live depth**; the `!! not handled` line in `zz_decode.py` is only a decoder gap.
- The §1.6/D3 statement "C only compresses MOS blocks; dataset paths pass Off" is **incorrect** — `dmu_write_policy` (`dmu.c:2384`) compresses *all* metadata blocks to LZ4 regardless of objset. That is the true reason OX's MOS-gated `write_compression` diverges on the dataset's metadata blocks (row #1).

**Confidence.** #1, #2, #3, #5 decoded consistently on both legs **and** confirmed in OX source. #4: both sides source-confirmed — the OX side (`create.rs`/`zap/core.rs` edits above) and the C rule table verified against `zfs-2.4.4/module/zfs/{zap_micro.c,zap.c,dnode.c,dsl_dataset.c,bpobj.c,dsl_pool.c,dsl_deadlist.c,spa.c}` and the decoded C oracle (512/128 K/16 K/1536/2048/3072), reproduced exactly by the +512 growth rule (slots = size/64 − 1). #6: decoder-derived (`zz_decode.py` heuristics) — treat as leads, not pins, until hexdump-verified.

## 2. Components

### Component 3 — Geometry & placement (do first)

C refs: `metaslab.c:1771/1804/2907`; measured anchors above.

1. **Metaslab count / class split:** `metaslab_shift` is **already
   parity** (24 for 128 MiB, live C kernel + OX floor agree). The count
delta is the **embedded-log class**: C's `vdev_metaslab_init` moves the
emptiest metaslab out of the normal class into `spa_embedded_log_class`
(vdev.c ~L1690) — `zdb` on the C leg: normal `metaslabs 7` +
`ms_unflushed_phys` SM; OX keeps all 8 in `metaslab_array`. OX must:
split 8 → 7 normal + 1 embedded-log, write the embedded-log SM (C-leg
ids: 258 SPA log / 260 unflushed / 266 normal ms0 / 132, 259, 261–266,
384 the touched set) and size the normal `metaslab_array` to 7.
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
3. **Allocator parity — TWO mechanisms** (§1.11 settled the target).
   Replicate **both** C mechanisms, not just a cursor:
   - **(a) per-metaslab selection = PRIMARY/SECONDARY/CLAIM demotion.**
     `alloc_block_replicas` currently does `copies` independent first-fits (all
     → ms0). Replace with C's `find_valid_metaslab` semantics (`metaslab.c`
     ~L4912/5020): copy0 = PRIMARY → top of `mg_metaslab_tree` (highest weight,
     then lowest `ms_start`); copy1 = SECONDARY → next metaslab with
     `metaslab_is_unique` (not already holding a placed copy); copy2 = CLAIM →
     a third distinct metaslab. On a fresh pool all weights are equal
     (`metaslab_segment_weight` idx=24/count=1) so selection reduces to
     `ms_start` order + uniqueness — but the *code path* must be the weight+
     uniqueness one so it generalizes to churn. Observed C anchors (step-01):
     root copies in **ms0/ms1/ms6**; ms0≡ms1 mirror, ms3≈ms4 mirror.
   - **(b) within-metaslab picker = `metaslab_df_alloc` cursor**
     (`metaslab.c` ~L1895): per-alignment-bucket cursor `ms_lbas[]`, packs
     from `ms_start` and advances monotonically (not lowest-free-region). OX
     `SpaceMap::alloc` (`spacemap.rs:688`) is lowest-contiguous-free — that
     gives the right *first* region on a fresh metaslab but diverges as soon as
     a free hole appears earlier than the cursor.
   The parity target is the **§1.11 definitive list** (69 regions across
   ms0/1/3/4/6, root at ms0+0x5600 / ms1+0x5600 / ms6+0xca00).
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

**Status: DONE (2026-11-08).** See §1.15 — `EntropySource`
(`oxidefs-kernel/src/random.rs`) with `StdEntropy` (userspace
`/dev/urandom`) and `SplitMixEntropy` (fixtures/no_std placeholder);
all five values drawn per create; workspace green; gate-3 label oracle
PASS (guids masked, everything else byte-equal).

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

**Status: items 1 + 3 + 5 DONE (2026-11-08); item 2 (Tier-B decoded
comparison) open.** `lc_mask.py` landed as a standalone module under the
**512 B slot model**: a 4 KiB vdev block is 8 slots, each a dnode / micro
ZAP / free slot; a ZAP FAT head is the first slot of a 16 K header block
and a leaf the first slot of a 16 K leaf block, so a block inside a leaf's
span classifies `leaf` as a whole and the leaf's volatile value chains are
decoded across the leaf's blocks. `lc_bin.py diff` tags every differing
word `[M]` (inside a mask range) / `[R]` (real) and reports
`STATUS MASKED-IDENTICAL` (weight 2) between `LABEL-ONLY` and `DATA-DIFF`;
`lifecycle_stepwise.sh` wires it in — the `sed 's/^STATUS //p'` parser
requires **single-token** statuses (`MASKED-IDENTICAL` is hyphenated for
that reason, and `LABEL-ONLY (…)` is trimmed to its first token).
`lc_mask.py --selftest` green; on the real step-01 OX image the three
salts (`0x29026553`, `0x29011a37`, `0x29010c49`) now classify `[M]`.
**`create_pool` remains `DATA-DIFF` — honestly:** OX and C place their MOS
objects at entirely different offsets (at OX's ZAP offsets the C image is
all-zero or all-`0xFF`), so `MASKED-IDENTICAL` is unreachable for
`create_pool` until OX pool placement matches C (blocked on §1.8). The C
leg's ZAP encoding is **unrecognized** by the harness (no ZAP magic
anywhere in the raw C image; leaf-like name content in low-entropy blocks —
the step-01 entropy scan, no 4 K block ≥7.5 bits/byte, neither confirms nor
rules out LZ4: LZ4 of low-entropy metadata stays low-entropy) — that decode
is part of item 2 (Tier-B, `zdb` on the C leg).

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
   (done 2026-11-08 — the stale "one 512 B object per 4 K block" / allocation
   reading is replaced by the slot-model + §1 contract text)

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
- ~~Do **not** flip the object-dnode `indshift` default 12→17 without
  updating the 4 K-interior test assertions~~ — **RESOLVED (§1.14)**:
  the flip landed with per-dnode bptree keying (`dnode/blockmap.rs`,
  `dbuf.rs::parent`, `Dnode::indptrs`) plus the test updates; OX dnodes
  carry 17 (SM dnodes 14), suite 1314/0. Do **not** revert to fixed-32
  keying — it regresses every dnode with a level-0 blkid ≥ 32 (quota
  tables, >32-block objects) and reserializes them as holes.
- The earlier "space-map reservation asymmetry" root cause was a
  **misattribution**; the real fix was the `mos_copies` restore (§1.6,
  commit `61d454c2`) — do not re-introduce free-of-live-block workarounds.
- `zdb` cannot open raw image paths in this environment — decode with
  `lc_mos.py`/`lc_blocks.py`.
- The stepwise harness `rm -rf`s `results/stepwise/<vdev>/` at start; the
  retained step artifacts (first divergence +1) are what to analyze.
