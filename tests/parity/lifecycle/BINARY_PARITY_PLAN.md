# Binary Parity Plan — OxideFS `zpool create` vs OpenZFS 2.4.4 (klarasystems fork)

Status: **implementation in progress.** Component 3 Item 2 (front-unit sentinel
+ offset+1 replica bookkeeping) is done and test-green (1303/0) as of
2026-11-04; the rest of the components below are pending. Every citation was
verified against source on 2026-11-03.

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

Per the agreed sequence: **3 (geometry/placement) → 2 (micro-ZAP sizing) →
1 (object numbering) → 4 (salt/GUID sources) → 5 (harness mask) → 6 (tests)**.
Geometry first because every later component's DVAs/sizes depend on the
allocator; sizing before numbering because C's id sequence depends on block
sizes (dnode-array growth cadence).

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
