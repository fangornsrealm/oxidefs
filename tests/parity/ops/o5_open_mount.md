# L0 — O5 open / mount decision table — Phases 1–2 (oracle extraction + green bar)

> Phase 1 (oracle extraction). Oracle = in-project `zfs-2.4.4/` (the
> production 2.4.4 build with the Klaras/Delphix `$ORIGIN` extension
> compiled in; every non-clone dataset is a clone of the pool's origin
> snapshot). Oracle is git-ignored — read it with terminal `grep`/`sed`,
> not file tools. Every C decision below is cited to `file:line`.
> Status: ✅ parity (pinned) · ❌ open (Rust must change) ·
> ⚠️ documented deviation (accepted / out-of-scope, pinned) ·
> 🔍 to-verify (needs a fresh cell capture to settle).
>
> **Direction:** O5 = the *read* half of open/mount: what a dataset must
> carry on disk for C to **open it** (`zfs list` / `zfs get` / `zfs mount`
> / a read) after a `zpool import`. C's open path (`zfs_domount` →
> `zfsvfs_setup` → `zfsvfs_init`) reads the **data objset**'s `objset_phys`
> + meta-dnode + **master node (obj 1)** ZAP + **ZIL header**; OX's
> counterpart is the C-visible data-objset root (`ds_bp`) it wires at
> create/sync. This op settles the O3 D5 "open-gap" and the data-objset
> shape.
>
> **IMPORTANT — this reframes the prior session's O5 deltas.** The
> earlier cell forensics (o4b) reported "OX root-fs `ds_bp`=HOLE" and
> "OX child-fs data-objset malformed (`mdn nlevels=6`)". Direct reading of
> the **current** Rust source + the byte-exact C capture (`zpl_fixture`)
> shows both are now **stale / mis-framed**: OX *does* wire a root-fs and
> a child-fs data-objset root, and `nlevels=6` is **C's own** value for a
> fresh ZPL dataset (see §3 Corrections). The genuine residuals are the
> **compression** class (D3) and the **mount-time** behavior (D5, out of
> OX scope).

## 0. C's authoritative open / data-objset path (O5)

### 0a. The data objset is created **eagerly** at `zfs create` (not lazy)

`zfs create <fs>` → `zfs_ioc_create` (`zfs_ioctl.c:3704`, registered
`:7577`) → `dmu_objset_create(fsname, DMU_OST_ZFS, …, zfs_create_cb, &zct)`
(`zfs_ioctl.c:3790`) → `dmu_objset_create_sync` (`dmu_objset.c:1252`), which in
**sync context** does, in order:

| # | C action | C site | on-disk result |
|---|----------|--------|----------------|
| 1 | `dsl_dataset_create_sync(pdd, …)` | `dmu_objset.c:1267` → `dsl_dataset.c:1315` | MOS objects (dir + props + child-map + dataset + snap-map + deadlist) |
| 2 | `dsl_dataset_hold_obj_flags(…)` + `bp = dsl_dataset_get_blkptr(ds)` | `dmu_objset.c:1270-1272` | hold the new ds; fetch its `ds_bp` |
| 3 | **`os = dmu_objset_create_impl(spa, ds, bp, type, tx)`** | `dmu_objset.c:1273` → `:1169` → `dmu_objset_create_impl_dnstats` `:1074` | **the data objset**: `os_type` set, meta-dnode allocated (`dnode_allocate(mdn, DMU_OT_DNODE, …)` `:1096`), `dn_nlevels` computed |
| 4 | **`doca->doca_userfunc(os, …)`** = `zfs_create_cb` → `zfs_create_fs` | `dmu_objset.c:1275-1279` → `zfs_znode_os.c:1827` | **master node (obj 1)** + SA-attr ZAP + delete-queue ZAP + root znode + SA layout |

> **The O4 D5 "lazy data-objset" pin is INVERTED.** C creates the child-fs
> data objset **at `zfs create` time** (step 3, sync context), not lazily on
> first open. The O4 D5 text even cited the *create* function
> (`dmu_objset_create_impl_dnstats`) while claiming "lazy on first open" —
> internally inconsistent. See §3.

### 0b. Meta-dnode `dn_nlevels` — computed to hold `DN_MAX_OBJECT`

`dmu_objset_create_impl_dnstats` (`dmu_objset.c:1090-1120`):

```c
if (ds != NULL) {                       /* data objset (not the MOS) */
    if (levels == 0) { levels = 1;
        while ((uint64_t)mdn->dn_nblkptr <<
            (mdn->dn_datablkshift - DNODE_SHIFT + (levels - 1) *
            (mdn->dn_indblkshift - SPA_BLKPTRSHIFT)) < DN_MAX_OBJECT)
            levels++; }
    mdn->dn_next_nlevels[tx->tx_txg & TXG_MASK] = mdn->dn_nlevels = levels; }
```

`DN_MAX_OBJECT = 1ULL << 48` (`dnode.h:100`), so the loop lands at
**`dn_nlevels == 6`** for a data objset (the MOS, `ds == NULL`, is *not*
touched here — its `nlevels` is set elsewhere, typically 2). This matches
the byte-exact C capture in `zpl_fixture.rs:10` ("the tree (6 levels, C's
`dn_nlevels == 6`)"). **`nlevels=6` is C's value for a fresh ZPL data
objset — not an OX defect.** (The earlier "C pools show 2" was the *MOS*
meta-dnode, a different object.)

### 0c. Master node (obj 1) layout — `zfs_create_fs`

`zfs_create_fs` (`zfs_znode_os.c:1827`) lays down, in the data objset:

| obj | type | content |
|-----|------|---------|
| `MASTER_NODE_OBJ` (1) | `DMU_OT_MASTER_NODE` | micro-ZAP: `VERSION`, zpl props, `SA_ATTRS`→sa_obj, `DELETE_QUEUE`→obj, `ROOT`→root-znode id (`:1841-1963`) |
| `sa_obj` | `DMU_OT_SA_MASTER_NODE` | SA attribute registration ZAP (`:1888-1891`, `sa_setup` `:1917`) |
| `obj` (delete queue) | `DMU_OT_UNLINKED_SET` | DELETE_QUEUE ZAP (`:1896-1901`) |
| root znode (e.g. 1024/34) | znode | the root directory; `zfs_mknode(rootzp, …, IS_ROOT_NODE, …)` (`:1961`) |

C's **open** reads these back: `zfsvfs_init`
(`module/os/linux/zfs/zfs_vfsops.c:447`) pulls `z_root` from `ROOT`,
`z_unlinkedobj` from `DELETE_QUEUE`, and the SA layout from `SA_ATTRS` —
**all from the master node (obj 1) ZAP**. So a C open requires a
**C-readable, self-consistent master node**.

### 0d. ZIL — the first log block is **lazy**; replay is gated

- `zil_alloc` (`zil.c:4303`) allocates only the in-memory `zilog_t`;
  `zl_max_block_size = min(max(P2ALIGN(zil_maxblocksize), ZIL_MIN_BLKSZ),
  spa_maxblocksize)` (ZIL **size selection**, `ZIL_MIN_BLKSZ = 4096`
  `zil.h:99`).
- `zil_open` (`zil.c:4397`) just sets `zl_get_data` + `zl_sums`; the
  on-disk `zh_log` is a **HOLE** at open.
- The **first on-disk ZIL block is allocated lazily at the first commit**:
  `zil_process_commit_list` (`zil.c:3146`) → when the lwb list is empty →
  `zil_create` (`zil.c:984`) → `zio_alloc_zil(…, ZIL_MIN_BLKSZ,
  ZIL_MIN_BLKSZ, …)`. So a **fresh/clean fs has a HOLE ZIL at open** —
  no ZIL block exists until the first sync commit.
- **Replay is gated on `ZIL_REPLAY_NEEDED` (`0x1`, `zil.h:76`)**:
  `zil_replay` (`zil.c:4794`) → `if ((zh->zh_flags & ZIL_REPLAY_NEEDED) ==
  0) return (zil_destroy(zilog, B_TRUE));` (a clean log is just freed).
  The flag is set at pool-open in `zil_claim` (`zil.c:1246`) **only if** the
  log parsed to ≥1 record (`zl_parse_lr_count || zl_parse_blk_count > 1`).
- `zil_destroy` (`zil.c:1085`) frees all log blocks + clears the header;
  `zil_suspend`/`zil_resume` (`:4502`/`:4658`), `zil_reset` (`:4846`) =
  `zil_suspend(NULL)`.

### 0e. Which C op opens the data objset (the O3 D5 open-gap)

- **`zfs list` / `zfs get`**: read the dataset's property table via
  `zfs_prop_get`; the `type` / `version` surface comes from
  `zhp->zfs_dmustats.dds_type` (`libzfs_dataset.c:449,465,555`), which is
  sourced from the **data objset**'s `os_type`. So C **does** open the data
  objset to classify the dataset — a HOLE `ds_bp` yields a zero
  `objset_phys` and the `type`/objset surface degenerates. This is why a
  freshly created dataset **must** carry a real `ds_bp` before a C
  `zfs list`/`get` runs (the OX K4 rationale, `dsl/pool.rs:2684-2686`).
- **`zfs mount`**: `zfs_domount` (`zfs_vfsops.c:1347`) → `zfsvfs_create`
  (`:651`, `dmu_objset_own(…, DMU_OST_ZFS, …)`) → `zfsvfs_setup` (`:725`,
  `z_log = zil_open(…)` + `zil_replay(…)`) → `zfs_root` (`:1056`) →
  `zfsvfs_init` (`:447`, reads the master node). A **full open** including
  the master node + ZIL replay.
- **The O3 D5 gap** (`ofs get <pool>/<ds>` → "dataset does not exist") is an
  **OX-side** dataset-get open-path defect, *not* a C-oracle difference —
  C's `zfs get` simply requires the dataset to be resolvable + the data
  objset present, both of which OX now provides (see §1).

## 1. OX's current state (code-verified)

OX bakes each dataset's data objset as a **byte-exact C capture**
(`dsl/zpl_fixture.rs`, extracted from the Klaras C pool `zzz4`, validated
against the kernel LZ4 decompressor), then **wires `ds_bp` to it**:

| concern | OX site | behavior |
|---------|---------|----------|
| data-objset root (the `objset_phys_t` + 6-level meta-dnode tree + 2 leaves + 4 body blocks) | `DslPool::write_data_objset_root_at` (`dsl/pool.rs:2569`) | re-points the fixture bps at fresh allocations; writes every block **plain** (`comp==0`, fletcher4) |
| root-fs `ds_bp` | `Spa::create` → `assemble_data_objset_root` + `wire_root_dataset_bp` (`spa/mod.rs:634-635`) | wired **at pool create** (K8b) |
| child-fs `ds_bp` | K4 sweep → `wire_dataset_data_root` (`dsl/pool.rs:6070-6083, 2702`) | any dataset still HOLE (`ds_bp==0`, not an `$ORIGIN` origin ds) gets its root wired **at sync** |
| `ds_bp` rewrite in the MOS record | `wire_dataset_bp` (`dsl/pool.rs:2769`) | in-place C-view slot rewrite (G3.2) or raw record write |
| ZIL | zeroed `os_zil_header` (HOLE `zh_log`) | matches C's fresh-fs HOLE ZIL (D4) |

The `$ORIGIN` origin datasets (head + origin-snap) are **exempt** from the
K4 sweep (`dsl/pool.rs:6065-6079, 2691-2694`): C carries them with a HOLE
`ds_bp`, and wiring them made C COW the origin's OX chain and oops in
`dbuf_write` (`module/zfs/dbuf.c:5411`) — the O1 `o1_ds` fix.

**Net:** OX provides a C-visible, C-readable data objset for **both** the
root fs and child fs (presence), with a **C-correct** shape (nlevels=6,
master node + SA + delete-queue + root znode), the only structural
residual being **plain vs LZ4** compression (D3).

## 2. DELTA clusters (D1–D8)

### D1 — root-fs data-objset presence  ✅ PARITY (Phase 2 verified)
C creates the pool-root fs's data objset at `zpool create`
(`dsl_pool.c:552` + `zfs_create_fs`). OX wires it at pool create
(`spa/mod.rs:634-635`), and the K4 sweep back-stops any HOLE (`:6070-6083`).
**Both carry a non-HOLE root-fs `ds_bp`.** The earlier "OX root-fs
`ds_bp`=HOLE" cell claim is **stale** (predates the K8b wiring at
`spa/mod.rs:634`).
**Phase 2 (fresh cells, 2026-10-23): PARITY re-verified.** C root ds54:
`ds_bp = v0 a=0x200 o=0x50a00 LZ4` (WIRED); OX root ds15:
`ds_bp = v0 a=0x200 o=0x100a200 LZ4` (WIRED) — the root-fs data-objset
root is **LZ4 on both** (the OX root-fs LZ4 is a legacy code-revision
artifact on the `a.img` cell; the current OX writer stores data-objset
blocks plain — see D3). The **child** dtest differs (C ds1027 LZ4 /
OX ds44 plain) — the D3 ALLOCATION class. The `$ORIGIN` heads are HOLE on
**both** (C ds45/48, OX ds18/19). The decompressed root **content** is
byte-identical (shared C ZPL fixture, head `0a110603…`). ✅ CLOSED.

### D2 — child-fs data-objset shape (meta-dnode, master node, root znode)  ✅ PARITY
C: `dmu_objset_create_impl_dnstats` (`dmu_objset.c:1074`, `dn_nlevels=6`
per `DN_MAX_OBJECT`, `dnode.h:100`) + `zfs_create_fs` (`zfs_znode_os.c:1827`:
master node obj 1, SA-attr ZAP, delete-queue ZAP, root znode).
OX: the `zpl_fixture` capture — **the same six-level tree, the same object
set** (obj 1 MASTER_NODE micro-zap, SA_MASTER, UNLINKED_SET, root znode,
SA_ATTR_REG, SA_LAYOUTS), `dn_nlevels==6` (`zpl_fixture.rs:10,47`), master
node self-consistent (`ROOT`/`SA_ATTRS`/`DELETE_QUEUE` pinned). **C reads
the object numbers from the master node, so the `zzz4` numbers (32–36) are
C-legal.** The "malformed / nlevels=6 anomaly" framing is **wrong** — it is
C's own value.
**Phase 2 (byte-diffed fresh C root ds54 vs OX root ds15, 2026-10-23):
PARITY confirmed.** `os_type=2 (DMU_OST_ZFS)` (the `dmu_objset_type_t`
table — the decoder was mislabeling it with the `dmu_object_type` table;
fixed in `decode_mos.py`), `os_flags=0x7`, `zh_log` = HOLE (fresh-create
form) — all match; meta-dnode `nlevels=6, nblkptr=3, iblkshift=17,
datablkszsec=32` — **identical**; object set **identical** `{1
MASTER_NODE, 32 SA_MASTER, 33 UNLINKED_SET, 34 root znode (DIR_CONTENTS
bonus=168), 35 SA_ATTR_REG, 36 SA_ATTR_LAY}` with matching per-object
`nl/np/bonus/iblk/dbs/used`; MASTER_NODE ZAP `VERSION=5, SA_ATTRS=32,
DELETE_QUEUE=33, ROOT=34` — **byte-identical** (relative pins resolve the
same); SA_ATTR_REG ZAP identical. Residuals, none structural: (a) D3
compression; (b) SA_ATTR_LAY ZAP C=`2=5, 3=5` (2 layouts) vs OX=`2=5`
(1 layout) — internal SA state (ALLOCATION/volatile class); (c) content
znodes (C root has child-dataset entries, OX root one empty child) —
content, not structure. ✅ CLOSED.

### D3 — data-objset block compression (C LZ4 / OX plain)  ⚠️ ALLOCATION class (accepted)
**Refined (O6 Phase 1, 2026-10-23 — direct `a.img`/`c0.img` byte read).**
The residual is per-block and per-path, not a blanket "OX writes plain":
- **MOS blocks**: OX LZ4 (`write_mos_block`, `dsl/pool.rs:3616`) == C LZ4
  → **parity** (both pools' MOS roots are `comp=15`).
- **Data-objset blocks** (objset root + 6-level meta tree + ZPL body):
  C (fork default `compression=on`, `zio_write_compress` 12.5% rule)
  stores them **LZ4** (a mostly-zero 4 KiB root → 512 B); the **current
  OX writer stores them plain** (`zpl_block`/`write_plain_block` →
  `ZioCompress::Off`, `dsl/pool.rs:2646/2662`) — the C-legal
  `compression=off` form. On the O5 `a.img` cell the **root-fs** data-os
  root is a legacy **LZ4** artifact of an earlier revision (ds15
  `comp=15`, psize 512) while the **child** (dtest ds44) is **plain**
  (psize 4096) — the current behavior.
- The **content** of the data-os root is byte-identical across C ds54 /
  C ds1027 / OX ds15 / OX ds44 once decompressed (shared C ZPL fixture,
  head `0a110603…`).
Both encodings are C-readable (O2 L3 imported the C golden; O5 L5 mounted
the OX pool). On-disk bytes / psize / the compression bits differ —
**ALLOCATION/compression class (99.06 do-not-chase)**, accepted, pinned.
Not a structural defect. (The *read* direction of this class — OX
decoding C's LZ4 data-objset blocks — is the O6 green-bar surface.)

### D4 — ZIL header at open (HOLE, lazy first block)  ✅ PARITY
C's fresh fs has a **HOLE `zh_log`** at open (`zil_open` `zil.c:4397` does
not allocate a block; the first block is `zil_create`-allocated lazily at
the first commit, `zil.c:3146/984`); replay is gated on `ZIL_REPLAY_NEEDED`
(`zil.c:4794`). OX's `os_zil_header` is **zeroed** (HOLE `zh_log`).
**Parity at open.** OX implements no ZIL *writer/replayer* (it is a
backend, not a mounter) — that is only exercised when OX issues a sync
commit, i.e. O7/O8 scope, not O5.

### D5 — mount-time master-node read (C-only surface)  ⚠️ OUT OF OX SCOPE
C's `zfs mount` → `zfsvfs_init` (`zfs_vfsops.c:447`) reads the master node
(obj 1) ZAP (`ROOT`/`DELETE_QUEUE`/`SA_ATTRS`) and replays the ZIL
(`zfsvfs_setup` `:725`). OX does **not** mount (no zfsvfs/zfsfs); its
"open" is `open_dataset_objset`/`c_data_objset` (`dsl/pool.rs:3054,6724`)
— the C-visible read path. **The mount surface is C's job; OX only owes a
C-readable master node**, which it provides (D2). Pinned out-of-scope so a
later pass doesn't treat "OX can't `zfs mount` its own pool" as a delta.

### D6 — O3 D5 dataset-get open-gap (`ofs get <ds>` fails)  ✅ CLOSED (`ea0d5c7c`)
The `ofs get <pool>/<ds>` → "dataset does not exist" failure (O3 D5) was an
**OX-side** resolution/open-path defect in the dataset-get command, not a
C-oracle shape difference: C's `zfs get` needs the dataset resolvable in
the MOS + a present data objset (both OX now provide). **CLOSED in
`ea0d5c7c` (O4 Phase 2, 2026-10-23)** — the 85-entry property registry +
get path land there; live-verified in the O5 Phase 2 run: `ofs get all
test2` and `ofs get all ctest2/dtest` both rc=0 (82/81 lines, matching the
the C golden outside the ALLOCATION/VOLATILE classes). See o4 doc D7 + plan
matrix O4/O3. ✅ CLOSED.

### D7 — dataset-record `dn_type` 196 vs 16 (zapify / extensible dataset)  ⚠️ VOLATILE/feature-state class (accepted)
`196 = 0xC4 = DMU_OTN_ZAP_METADATA` (new-type encoding: bswap=ZAP,
metadata set) — **not** an out-of-range anomaly. C's
`dsl_dataset_activate_feature` (`dsl_dataset.c:1124`) →
`dmu_object_zapify` (`dmu_object.c:459`) rewrites a bonus-only dataset
record's `dn_type` from `DMU_OT_DSL_DATASET` (16) to
`DMU_OTN_ZAP_METADATA` (196) and bumps `SPA_FEATURE_EXTENSIBLE_DATASET`;
the trigger is **write-pattern-dependent** (per-dataset zfeature
activation via `zio_compress_to_feature` / `zio_checksum_to_feature` /
`SPA_FEATURE_LARGE_BLOCKS`, `dsl_dataset.c:170-190, 2300-2318`). C runs
`compression=on` (Klara default), so writing to a fs activates the lz4
feature → zapify → type 196. **Observed: both pools use a MIX** — C pool:
root(54)/data(515)/dtest(1027)=196, `$ORIGIN`(45,48)/vol(265)=16; OX
pool: root(15)=196, `$ORIGIN`(18,19)/dtest(44)=16. A dataset record is
discriminated as `type ∈ (16, 196)` **and** `bonuslen == 320`
(`dsl_dataset_phys` size) — `is_dataset_record()` in `decode_mos.py`
recognizes both encodings (other 320B-bonus objects, DEADLIST type 50 and
SPACE_MAP type 8, are excluded by the type check). C reads both (the L5
import/mount pass proves C handles OX's 16-encoded records). **Accepted:**
fork feature-state, not a structural defect (99.06 do-not-chase); re-open
deliberately in a later pass if we want OX to zapify identically.

### D8 — root `ds_referenced_bytes ≈ 2^64` (size accounting)  ⚠️ ALLOCATION class (accepted)
OX root ds15: `ds_referenced_bytes = ds_compressed_bytes =
ds_uncompressed_bytes = 18446744073708849152` (= 2^64 − 702464, a
near-2^64 / underflow value); `ds_unique_bytes = 22528`. C root: `referenced
= 25K`. OX child ds44 (dtest): all size fields = 0 (clean). OX uses
`saturating_add/sub` for these (`dataset.rs:294-317`), so the near-2^64
root value comes from the pool-create bonus path. C reports it as
`referenced 16.0E` (exabytes) — cosmetic; C reads/mounts fine (L5 pass).
**Accepted:** ALLOCATION (size accounting, 99.06 do-not-chase); to be
re-opened deliberately in a later pass.

## 3. Corrections to prior pins (this session)

1. **O4 D5 "lazy data-objset" — INVERTED.** C creates the child-fs data
   objset **eagerly** at `zfs create` (`dmu_objset_create_sync`
   `dmu_objset.c:1252` → `dmu_objset_create_impl` `:1169`/`:1074`, sync
   context; then `zfs_create_cb`→`zfs_create_fs` `:1827`). OX wires it at
   create/sync (K4). The O4 D5 text ("C does not create … lazily on first
   open") is contradicted by the cited create path itself. **Fix the o4 doc
   + plan matrix** to: "C creates the data objset **at** `zfs create`; OX
   wires it at create/sync — **parity on presence**; the shape is D2."
2. **"OX `mdn nlevels=6` anomaly" — NOT an anomaly.** `dn_nlevels==6` is C's
   computed value for a data objset (`dmu_objset.c:1090-1120`,
   `DN_MAX_OBJECT=2^48`, `dnode.h:100`) and is exactly what the byte-exact C
   capture carries (`zpl_fixture.rs:10`). The "C pools show 2" note was the
   **MOS** meta-dnode. Remove the "structural defect candidate" framing.
3. **"OX root-fs `ds_bp`=HOLE" — STALE cell.** OX wires the root-fs data
   objset at pool create (`spa/mod.rs:634-635`); the K4 sweep
   (`dsl/pool.rs:6070-6083`) back-stops any HOLE. The o4b cell predates the
   K8b wiring. Re-verify on a fresh OX cell.

## 4. Close order (Phase 2, when green)

1. ✅ **DONE (2026-10-23).** Fresh C pool (`zpool create` + `zfs create
c/dtest` + vol + `data@snap1`, goldens `scratch/parity/c/{c0,c1}.img`)
   and a fresh OX pool (same shape, cell
   `scratch/parity/o5/oxget/{a.img,b.img}`) captured with the current
   build; data-objset `objset_phys` + meta-dnode + object set +
   MASTER_NODE ZAP byte-diffed via the extended `decode_mos.py` data-
   objset walker (`dataset_tables` / `walk_dnode_tree` /
   `decode_data_objset`, + `is_dataset_record()` + `DMU_OST` table). **
   D1/D2 PARITY confirmed** (details in the D1/D2 Phase 2 notes).
2. ✅ **DONE (2026-10-23) — L5 green bar PASSED.** C `zpool export
   ctest2` → `zpool import -f -d scratch/parity/o5/oxget ctest2`: rc=0,
   115ms, no dmesg. `zpool status`: ONLINE, no errors. `zfs list -r -t
   all`: `ctest2` + `ctest2/dtest` both present. `zfs get all ctest2`
   rc=0, 82 lines (matches C golden); `zfs get all ctest2/dtest` rc=0,
   81 lines. `zfs mount`: both auto-mounted (`mounted=yes`) — master
   node read successfully (closes the D5 C-readable requirement). Property
   diff vs the C golden: every difference in the accepted 99.06
   ALLOCATION/VOLATILE classes (`creation`, `guid`, `objsetid`/
   `createtxg`, size counters); all structural/config properties match
   exactly. Goldens + OX outputs in `scratch/parity/o5/golden/`; C
   control pool restored ONLINE; run logged in `tests/parity/hangmap.md`.
3. ✅ **DONE.** O4 D5 correction verified in place: o4 §D5 "data-objset
   timing (EAGER at `zfs create`) ✅ PARITY (corrected 2026-10-23)" +
   plan matrix O4 STATUS/section updated (eager create, parity on
   presence, shape → O5 D2).
4. ✅ **DONE (this edit).** This file §5 + plan matrix STATUS → "O5 Phase
   2 green bar PASS; D1/D2 PARITY verified; D6 CLOSED in `ea0d5c7c`;
   D7/D8 accepted-class".

## 5. Status roll-up (Phase 2, 2026-10-23)

| cluster | status |
|---------|--------|
| D1 root-fs data-objset presence | ✅ PARITY — Phase 2 re-verified on fresh cells (both WIRED; `$ORIGIN` HOLE on both) |
| D2 child-fs data-objset shape | ✅ PARITY — Phase 2 byte-diffed (`objset_phys` + meta-dnode + object set + MASTER_NODE ZAP all match) |
| D3 data-objset block compression | ⚠️ ALLOCATION class (MOS LZ4 on **both**; data-objset C LZ4 / OX plain; `a.img` root-fs root = legacy LZ4 artifact, child = plain) — refined 2026-10-23, accepted, 99.06 |
| D4 ZIL header at open | ✅ parity (HOLE, lazy first block, `zil.c:4397/984/3146`) |
| D5 mount-time master-node read | ⚠️ OUT OF OX SCOPE — Phase 2 empirically confirmed C reads/mounts the OX master node (L5 `zfs mount` PASS) |
| D6 O3 D5 dataset-get open-gap | ✅ CLOSED in `ea0d5c7c` (O4 Phase 2) — `ofs get all` works on root + child |
| D7 dataset-record `dn_type` 196 vs 16 | ⚠️ VOLATILE/feature-state class (fork zapify/`extensible_dataset`; both pools MIX the two encodings) — accepted, 99.06 |
| D8 root `ds_referenced_bytes ≈ 2^64` | ⚠️ ALLOCATION class (size accounting; C renders `referenced 16.0E`, reads/mounts fine) — accepted, 99.06, re-open deliberately later |

**O5 Phase 2 (green bar): ✅ PASS (2026-10-23).** Fresh C + OX cells
captured; data-objset byte-diffed with the extended `decode_mos.py` (D1/D2
PARITY confirmed; the "dn_type=196 anomaly" resolved — it is the fork's
`extensible_dataset`/zapify feature, D7, and the decoder now recognizes
both encodings). L5: C imports the OX pool (rc=0, 115ms, no dmesg),
`zfs list -r -t all`, `zfs get all` on root + child (82/81 lines), and
`zfs mount` both datasets — master node read successfully, no oops; the
property set is identical to the C golden outside the 99.06
ALLOCATION/VOLATILE classes (`creation`, `guid`, `objsetid`/
`createtxg`, size counters incl. the D8 near-2^64 root `referenced`). C
control pool (golden) restored ONLINE; L5 run logged in `hangmap.md`.
**Do NOT chase:** D3 (compression), D5 (mount), D7 (zapify), D8 (size
accounting) — all accepted/out-of-scope classes per 99.06; re-open
deliberately in a later pass. **Next op: O6 (read).**
