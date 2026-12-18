# tests/parity/lifecycle — full-lifecycle parity suite

The **full-lifecycle** parity suite for OxideFS ↔ live OpenZFS 2.4.4 (the
Klaras/Delphix fork). Where the D/P/S/X harness (`../*.sh`) exercises
*individual* ops, this suite runs **every supported operation, in order, on
both backends**, over all five vdev types, then asserts that the two backends
end in the **same state** — and that they can **read each other's pools**.

## What it runs

For each vdev type `single / mirror / raidz1 / raidz2 / raidz3`, TWO cells:

- `lc_<vdev>_ox` — built by **OxideFS** (`opool` + `ofs`, userspace, no kernel)
- `lc_<vdev>_zfs` — built by **live OpenZFS** (`zpool` + `zfs`, C kernel)

Both run the **same op registry** (`lifecycle_ops.sh`, single source of truth),
then the suite asserts:

| row | what it asserts |
|-----|-----------------|
| `lifecycle` (per cell) | every op in the registry succeeds (or is a documented GAP) on that backend |
| `state-parity-<vdev>` | the two cells' **final state is identical** — dataset tree, file inventory (size + md5), surviving snapshots, topology |
| `interop-z2ox-<vdev>` | the **zfs-built pool is imported by OxideFS**, OxideFS reads the full state back, exports, and C re-imports + reads it (the L3x green bar) — single-top **GREEN**; multi-top (single after `add_mixed_size_vdevs`; mirror/raidz after `add_same_layout_vdev`): the OX-side round-trip is **GREEN** (K7-4, 7443f9a5), but the **C re-import after the OX round-trip is a 🔴 WEDGE hazard** (metaslab segment-overlap panic, live 2026-11-11; gap `z2ox-multi-top-c-reimport-wedge`) |
| `interop-ox2z-<vdev>` | the **oxide-built pool is imported by C** — **ON by default**: bounded, dmesg-guarded, image-poisoning on wedge (the K8a closure bar, live GREEN 2026-11-11) |

Status vocabulary (recorded to `results/summary.tsv`):
`PASS` / `FAIL` / `SKIP` / `EXPECTED-FAIL` / `WEDGE` / `GAP`
(a `GAP` row = a documented OxideFS gap; the cell completed and the row
flips to PASS when the gap is fixed).

## Driver legs (M3 — `--driver=fuse|kernel|auto`)

The oxide cell's control plane can run on two drivers
(`lifecycle_run.sh --driver=…`, or `LC_DRIVER`):

- **fuse** (default behavior) — the in-process engine over `/dev/fuse`:
  the full surface, `OFS_ROOT` set, no kernel module.
- **kernel** — the in-kernel `oxidefs.ko` module over `/dev/oxidefs`:
  `lc_opool`/`lc_ofs` pass `--driver=kernel --dev /dev/oxidefs` (no
  `OFS_ROOT`). A CLI exit **99** (the kernel `ENOTSUP`/`ENOSYS`/`ENOTTY`
  class, the 25-of-58 scope gap) ends the op as a **documented SKIP** — and
  because a SKIPed op's state is a precondition for the later ops, the
  remaining ops SKIP too (not FAIL). The cross-backend interop phases
  (z2ox/ox2z) SKIP on the kernel leg (data-plane bars).
- **auto** — prefer FUSE; fall back to the module only if it is ALREADY
  loaded (auto never loads it).

Kernel-leg lifecycle (root required): the harness **insmods only a module
this run loaded** (a pre-loaded module is left in place), asserts the
module **refcount is 0 at exit** (a live `/dev/oxidefs` fd wedges the rmmod
— hard FAIL), then rmmods. The EXIT trap is the safety net for early exits.

### The `--repeat N` stress bar (the box-kill fluke test)

`--repeat=N` (or `LC_REPEAT=N`) runs the whole matrix N times. On the
kernel leg every iteration is a **fresh insmod → ops → rmmod cycle** — the
module init and the rmmod/unload window are re-exercised every time. The
`kernel/oxidefs-kmodule/.oxk_evidence/PENDING_EVIDENCE` flag is **armed at
the start of each kernel-leg iteration and disarmed by a clean one**, so a
box death mid-iteration is auto-captured on the next boot by
`oxidefs-evidence.service` (dead-boot journal + the continuous
`journalctl -kf` live log) even if the test shell dies with the reset. A
FAILing iteration stops the run (a red state is not evidence) and leaves
the flag armed. Acceptance criterion (user, 2026-12-01): **N clean cycles
without a box reset → the historical box-kill stands as a fluke**.

```sh
make parity-lifecycle LC_DRIVER=kernel LC_VDEV=single LC_REPEAT=100
# lean stress (the box-risky leg only; skips the zfs cell + parity rows):
bash tests/parity/lifecycle/lifecycle_run.sh \
    --driver=kernel --vdev=single --cell=lc_single_ox --repeat=100
```

### The op registry (per vdev type)

`lifecycle_ops.sh:lc_ops_for <vdev>` is the single source of truth. The shared
data-plane sequence (every vdev type):

```
create_pool → create_dataset → mount → create_dirs → create_files
→ rename_file → rename_dir → remove_file → remove_dir
→ change_permissions → change_timestamps
→ snapshot_s1 → clone → snapshot_s2 → destroy_clone → destroy_snapshot_s2
→ umount → export_pool
```

then the **vdev-specific tail**:

- `single`: `attach_second_leg` (the pool becomes a mirror) →
  `scrub_after_attach` → `add_mixed_size_vdevs` (two bare single tops of
  DIFFERENT sizes over the mirror) → `fingerprint`
- `mirror` / `raidz*`: `corrupt_leg` → `import_pool` → `scrub_rebuild`
  → `add_same_layout_vdev` → `fingerprint`

The union is **35 ops**. `lifecycle_run.sh` mechanically diffs this union
against the Rust `OP_STEPS` (between the `OP_STEPS-BEGIN` / `OP_STEPS-END`
markers in `commands/ofs/tests/lifecycle_parity.rs`) — the two registries
cannot silently drift.

### The leg-size matrix (2026-11-26 — realistic fleet, sparse)

Legs are `truncate`d sparse files (real blocks only where data/metadata
lands; teardown is an instant `rm -rf`):

| cell | base legs | attach leg | add legs |
|------|-----------|------------|----------|
| `single` | 1 × 64G | 1 × 64G | **2T + 8T** (`add_mixed_size_vdevs`) |
| `mirror` | **2T + 8T** (C needs `-f`) | — | **2T + 8T** (C needs `-f`) |
| `raidz1` | 8T × 3 | — | 8T × 3 |
| `raidz2` | 8T × 4 | — | 8T × 4 |
| `raidz3` | 8T × 5 | — | 8T × 5 |
| `spare` | **2T + 8T** (mirror) + 8T spare | — | 8T × 3 |
| `special` | **2T + 8T** (mirror) + 8T special | — | 8T × 3 |
| `log` | **2T + 8T** (mirror) + 8T log (SLOG) | — | 8T × 3 |
| `cache` | **2T + 8T** (mirror) + 8T cache (L2ARC) | — | 8T × 3 |

The `spare` / `special` / `log` / `cache` cells are **optional additions** to
a normal (mirror) vdev type — the add-on device is `leg_2`, NOT a data leg.
Each runs the mirror's full redundant data-plane flow on the 2 data legs;
the add-on device is registered alongside (`opool create --spare` /
`--special` / `--log` at create, `opool add cache` at add) and asserted
present in the matching `zpool status` section (`spares` / `special` /
`logs` / `cache`). See the special-vdev C-interop note below for the C-side
status.

Documented deviations (both engine/machine-forced, recorded in
`17_PLAN_K7.md` §2.10):

- **8 TiB instead of the plan's 30 TB**: this host's ext4 per-file ceiling
  is 8 TiB (`truncate -s 16T/30T` → "File too large").
- **Single base/attach = 64G, not TB-scale**: oxide's MVP RESILVER copies
  the ENTIRE data region (measured ~155 MB/s in the debug build — 64G ≈
  7 min), while C's RESILVER is allocation-based (a 2 GB attach copies only
  the allocated blocks, ~192–254K blocks). 64G is the largest full-region
  copy that fits in this host's scratch space.
- **The 64 GiB `single` cell is also the only cell past the import
  threshold** of 64 metaslabs (64 GiB ÷ 512 MiB `ms_shift=29` metaslabs
  = 127). A 2026-11-26 run of this cell exposed a deterministic
  double-allocation (the C-import seam read the `metaslab_array` object
  with a **single-block** `Objset::read`, silently dropping entries 64+ →
  metaslabs 64+ re-imported as all-free → the next sync re-handed out
  their allocated bytes — `create d5/inner/x` failed with "data corrupt
  or checksum mismatch"). Fixed in `dsl/pool/croot.rs` (both body reads
  now loop blocks until the known length); **regression test:**
  `commands/ofs/tests/high_metaslab_import.rs`. Details:
  `17_PLAN_K7.md` §2.10. The 128 MiB legs below the threshold have only
  one metaslab — they can never catch this class of bug.

The `lc_locate_scrub_block` locator walks **data extents only**
(SEEK_DATA/SEEK_HOLE — the first data block sits at ~16 GiB on a TB leg,
past any fixed window); the `lifecycle_features.sh` / `lifecycle_stepwise.sh`
suites stay at 128 MiB legs (block-based; the TB scale is carried by the
full-lifecycle suite above).

### The special-vdev cells (spare / special / log / cache) — C-interop status

The four special-vdev cells are **optional additions** to a normal (mirror)
vdev type, not data legs. On the oxide side all four are GREEN end-to-end
(`opool create --spare`/`--special`/`--log` + `opool add cache`; the matching
`spares`/`special`/`logs`/`cache` section in `zpool status`; the oxide
export→import round-trip).

**C side (live, 2026-12-18, post-reboot):** C **imports** an oxide-built
`cache` pool without panicking, `zpool status` renders the `cache` section,
and `zdb -CC` passes — **but the cache device is shown `FAULTED …
corrupted data`**, and the follow-up `zpool destroy` re-wedged the kernel
(the **same C-internal panic** as the pre-reboot combined special+log test:
`zfs_panic_recover ← zfs_range_tree_add_impl ← zfs_range_tree_vacate ←
metaslab_sync_done ← spa_sync`, a range-tree double-add during the sync
path — D-state `zpool` + `txg_sync`, unrecoverable without a reboot).

Root-cause of the `FAULTED` cache device (C-parity gap, **not** the panic
itself): C models a cache device as a **real, opened, labeled vdev**
(`spa_validate_aux_devs`, spa.c:7005-7016: `vdev_open(vd)` +
`vdev_label_init(vd, crtxg, VDEV_LABEL_L2CACHE)`, then `spa_load_l2cache`
→ `vdev_validate_aux` (vdev.c:4128-4141)). The oxide engine's aux devices
(spare **and** cache) originally wrote **no ZFS label** on the add-on
device (`register_spare` / `register_l2cache` only pushed into the `Spa`
list + a MOS `PACKED_NVLIST` object; the `register_spare` doc *claimed* a
label write but the body had none) — so C's `vdev_validate_aux` read a
zero label and set `CANT_OPEN` / `VDEV_AUX_CORRUPT_DATA` (a `FAULTED`
cache in `zpool status`, and a corrupted next sync).

**Fixed (15.42):** oxide now writes C's `vdev_aux_label_generate` label
(`version`, `state` (key = `ZPOOL_CONFIG_POOL_STATE` = **`"state"`**,
zfs.h:733 — the first attempt used `"pool_state"`, which C does not
read), `guid`, `ashift`, `path` — NO `pool_guid`, NO config tree;
`pool_state = SPARE(3)` / `L2CACHE(4)`) on the aux device's four labels
at register, matching the C byte layout (verified: the oxide cache label
is **byte-identical** to C's own working cache-pool label — ONLINE —
except the per-pool guid + path + checksum trailer). The **special** and
**log** tops, by contrast, ARE real tops in oxide (created via
`create_special` / `create_log` with a metaslab group + label), so their
C-import path is the normal top-import path.

> **Status (2026-12-18, after the `state`-key fix):** oxide special/log/
> cache = **GREEN** (engine + CLI + status + round-trip, incl. the new
> aux-device ZFS label). C ox2z cache = **label verified byte-identical
> to C's own working cache label** (C's `zpool status` shows that C-built
> label's device ONLINE; the oxide label now carries the same keys/values
> C's `vdev_validate_aux` reads). The full C ox2z cache bar (import +
> status ONLINE + `zdb -CC`) is **pending a clean C kernel** — the
> earlier FAULTED import (pre-fix) left a D-state `txg_sync` holding the
> ZFS global lock, so `zpool destroy` cannot run until a reboot. C
> special/log ox2z = **pending** (same gate).

### The data-plane fixture (identical on both backends)

```
pool/data
  d1/
    file_a.txt        lc_pattern lc-a     (8192 lines; chmod 640 / utime target)
    d2/
      mid.txt         lc_pattern lc-mid   (4096 lines)
      d3 → d3x/       (rename_dir)
        keep.txt      lc_pattern lc-keep  (16384 lines)
    (tmp.txt)         create + write + remove_file
  d4/
    file_b.txt → file_b2.txt   (rename_file)
  (d5/ d5/inner/x)    create + remove_dir
  zz_scrub.bin        4 MiB urandom (the scrub target; EXCLUDED from the
                      cross-cell compare — per-cell random payload, asserted
                      per-cell against its own reference)
```

The deterministic payloads come from `lc_pattern <seed> <n>` in
`lifecycle_lib.sh`; the Rust mirror `lc_pattern` in
`commands/ofs/tests/lifecycle_parity.rs` is **byte-identical** (the same
`lc <seed> <i:08d>\n` lines), so both suites assert against the same
expected bytes.

## The fingerprint (the normalized cross-backend state snapshot)

`lc-fingerprint v1` (`lifecycle_lib.sh:lc_write_fingerprint`):

```
CELL  cell=<id> vdev=<type> builder=<backend> pool=<name>
TREE  <name>|<type>|<origin>          (sorted; datasets + surviving snaps)
FILES <relpath>|<size>|<mode>|<md5>   (sorted, under pool/data)
TOPOLOGY tops=<n> types=<vdev> legs=<n> (base=<n>)
SCRUB <event lines>                    (scrub_rebuild appends)
```

Cross-backend normalization in `lc_compare_fp`:

- **TREE**: each fp's own pool name is mapped to `__POOL__` (the two cells
  have different pool names — `lc_<vdev>_ox` vs `lc_<vdev>_zfs`).
- **FILES**: the **mode column is projected out** (`rel|size|md5`) when
  `LC_FILES_NOV=1` — **content** (size + md5) is the bar. Both cells now
  `chmod 640` `d1/file_a.txt` (the prior OxideFS chmod/utime gap closed —
  `ofs fs chmod`/`utime` over the engine `setattr` surface), so the modes
  agree at `640`; oxide renders modes as 4-digit octal (`0640`) vs zfs
  `stat %a` (`640`) — that rendering difference is why the column stays
  projected. The mode stays in the fingerprint for per-backend evidence.
- **SCRUB**: the redundant cells' repair/integrity event lines.

## Run it

```
make parity-lifecycle                 # all 5 vdev types, both backends
make parity-lifecycle LC_VDEV=mirror  # one vdev type (single|mirror|raidz1|raidz2|raidz3)
```

directly:

```
bash tests/parity/lifecycle/lifecycle_run.sh [--vdev=NAME|all] [--cell=NAME]
```

The **Rust mirror** (OxideFS side, pure userspace — the debugging harness):

```
cargo test -p ofs --test lifecycle_parity
```

Results land in `tests/parity/lifecycle/results/` (`summary.tsv`, `FAILURES`,
persisted fingerprints `fp_lc_<vdev>_{ox,zfs}.txt`, and `work/` cell scratch).

## Stepwise binary parity (per-op raw-image diff)

The fingerprint above proves **state** parity at the end. `lifecycle_stepwise.sh`
goes one level lower: it runs the op registry **one step at a time**, exports
both pools after each step, and compares the **raw vdev images** block-by-block —
so it answers "at which operation do the two pools first stop being
byte-identical?".

```
bash tests/parity/lifecycle/lifecycle_stepwise.sh --vdev=single --mode=compare
```

Per-step artifacts land in `results/stepwise/<vdev>/steps/NN_<op>/`:

- `ox/leg_*.img` / `zf/leg_*.img` — the real raw images (one per leg)
- `man_*.img` — **text manifests, not images** (a trap; never diff these as bytes)
- `step_results.tsv` — per-step verdict (first data-region divergence is the stop signal)

Block-level analysis tools (same directory):

| tool | what it does |
|------|--------------|
| `lc_multiset.py` | md5 **content-bag** multiset of two images — separates *placement* differences from *content* differences |
| `lc_blocks.py` | enumerates nonzero, non-label 4 KiB blocks grouped by content, with offsets + magic classification (ZAP_LEAF/ZAP_ROOT/SA/DNODE/OTHER) |
| `lc_mask.py` | the **§1.1 mask table** — decodes a 4 KiB block **slot-by-slot** (512 B dnode/micro-ZAP/free slots; 16 K ZAP fat/leaf objects bleeding across slots and blocks) and emits the byte ranges whose words are expected to vary between two independent pools; `lc_bin.py diff` classifies every differing data word `[M]` (inside a mask range) vs `[R]` (a real divergence) |

### Finding: first data-region divergence = `create_pool` (step 1)

All 20 steps complete rc=0 on both backends, but **step 1 already differs in the
data region**, and no later step is comparable on raw bytes:

- **Zero shared block content** between the two `leg_0.img` images
  (161 nonzero non-label blocks for oxide vs 52 for C; the multiset
  intersection is empty) — the images share no 4 KiB block at all, so this
  is a placement AND content divergence, not placement alone.
- **Object numbering diverges**: C numbers MOS objects by its own allocation
  sequence (space maps 2–4, dsl dirs 32–42, feature zaps 51–53, config 128,
  sync_bplist 129, vdev_zap_map 256, log_spacemap_zap 261, ms space maps
  263–268); oxide numbers them **sequentially 1…42 in a fixed DSL-first order**
  (root_dir=2, free_bpobj=11, config=23, log_spacemap_zap=33, ms_unflushed=40).
  Object ids appear in dnode bonuses, ZAP values, and dnode arrays, so
  **every cross-referencing block differs** → zero shared content.
- **Object geometry differs**: both legs pack MOS objects in 512 B slots
  (a 4 KiB block = 8 slots: dnode / micro-ZAP / free; oxide places its ZAP
  heads and micros at **non-4K** slot offsets — byte-verified in step 01),
  but the container objects use different block sizes: oxide's dnode arrays
  and ZAP fat/leaf objects are 16 KiB (dnode array = 32 slots; one FAT =
  16 K header + 16 K leaf, `num_leafs=1`), while C's root is a 4 KiB `OBJSET`
  block with the meta-dnode embedded and its pool dir a FAT with 2 leaf
  blocks (measured — BINARY_PARITY_PLAN.md §1.3). Reported allocation:
  `zpool get allocated` **140 K** vs `opool get allocated` **2.39 M** (~17×).
- Secondary (original 2026-11-03 run): txg 1 vs 6 at snapshot time, and
  klarasystems-fork pool-dir entries (`com.klarasystems:txg_log_time:*`).

**§1.1 mask class + `MASKED-IDENTICAL` (Components 4 + 5, 2026-11-08).** The
contract (BINARY_PARITY_PLAN.md §1) allows differences **only** where C itself
draws from RNG or wall clock — pool/dataset **salts**, `ds_guid` /
`ds_fsid_guid`, creation times, ZAP salts, txg/time-stamped pool-dir entries,
and the dnode block checksums over them — and requires oxide to use the same
*class* of source. Since Component 4 (commit `309368ac`) the five salt/GUID
identifiers are per-run random draws on the oxide side, and since Component 5
the harness enforces the contract: `lc_bin.py diff` decodes **every
differing data block slot-by-slot** (the 512 B slot model — dnode / micro-ZAP
/ free slots, with 16 K ZAP fat/leaf objects spanning the block) and tags
each differing word `[M]` (fully inside a mask range — expected to vary) or
`[R]` (a real divergence), and reports

- `STATUS IDENTICAL` — no differing blocks
- `STATUS LABEL-ONLY` — differences only in the label/UB region
- `STATUS MASKED-IDENTICAL` — data-region differences **only** in `[M]` words
  (a pass verdict, weight 2, not a divergence)
- `STATUS DATA-DIFF` — any `[R]` word

The harness stop condition is unchanged: the first step with a genuine `[R]`
word is `FIRST_DATA_DIFF`.

**`create_pool` stays `DATA-DIFF` — and honestly so.** The object-numbering
and geometry deltas above are **not** in the mask class, and the mask table
cannot — and should not — hide them: OX and C place their MOS objects at
entirely different offsets (at OX's ZAP offsets the C image is all-zero or
all-`0xFF`), so `MASKED-IDENTICAL` is unreachable for `create_pool` until OX
pool placement matches C (blocked on §1.8). The canonical target state for
closing it is documented in BINARY_PARITY_PLAN.md §1.7–§1.11 (the
`img2_0.img` canonical object table + definitive allocation list).

Empirical ground truth behind the mask table (step-01 images, byte-verified
2026-11-08):

- **OX ZAP inventory**: 2 empty micro ZAPs (salts `0x29026553` @ `0x40ca00`,
  `0x29011a37` @ `0x40fc00` — at 512 B slot offsets, **not** 4 KiB-aligned),
  1 FAT head (salt `0x29010c49`, `zt_shift=10`, `num_leafs=1`,
  `num_entries=1` @ `0x410200`; the 16 K header block spans
  `0x410200..0x414200`), and 1 16 K leaf (`bs=14`, 1 entry @ `0x414200`,
  spanning `0x414200..0x418200`). This is why the old 4 K-block-only probing
  missed every OX salt — the reworked mask table now classifies each 4 KiB
  block slot-by-slot, and the three OX salts classify `[M]`.
- **C leg**: no ZAP magic (`ZBT_LEAF`/`ZBT_HEADER`/`ZBT_MICRO`, `ZAP_MAGIC`)
  anywhere in the raw image, while ZAP-leaf-like name fragments appear in
  low-entropy blocks — the C ZAP encoding is **unrecognized** by the
  harness. Decoding it is Tier-B (`zdb` on the C leg), a follow-up, not part
  of the mask-table fix. (The step-01 entropy scan — no 4 K block
  ≥7.5 bits/byte in either image, max ≈6.2 — neither confirms nor rules out
  LZ4 on C's leaf blocks: LZ4 of low-entropy metadata stays low-entropy, so
  that question stays open until Tier-B.)

Run `lc_bin.py diff --no-mask` to see the raw unmasked word split.

Oracle used (the safe direction only): import the **C-built** image with C
(`zpool import -d <dir> -F <name>`) and decode MOS with `zdb -dddd` (saved
as `results/stepwise/single/zdb_c_create.txt`). The oxide→C direction is the
documented kernel-wedge hazard below — not needed to answer the question.
Both imported pools were exported (`zpool export` / `opool export`) after the
decode.

## Current interop status (live evidence, 2026-10-30)

### zfs → OxideFS: OX-side single + multi-top ✅ GREEN; multi-top C re-import 🔴 WEDGE hazard (2026-11-11)

**Single-top pools (the L3x bar):** C creates a pool on a **plain file
vdev**; OxideFS imports, reads, and C re-imports the same content. Live
probe (file vdev — **not** loop-device):

- `opool import` → **rc 0**
- `ofs list --pool P --snaps` → the dataset **and** the surviving snapshot
- `ofs fs read` → the **exact** file bytes back
- `ofs fs stat` → `size/mode: 0644 (regular file)/uid/gid`
- `opool export` → rc 0
- C `zpool import -d DIR` (re-import) → reads the **same** bytes

This is the **L3x bar**, and it is what the suite's `interop-z2ox` row
asserts per vdev type (full inventory incl. `zz_scrub.bin`, since OxideFS
reads the exact on-disk bytes C wrote).

**Multi-top pools (after C `zpool add` — the suite's
`add_same_layout_vdev` op): GAP `oxide-import-multi-top-vdevs`.**
`opool import` fails:

    cannot import 'lc_mirror_zfs': data corrupt or checksum mismatch

This is **not on-disk corruption** — it is a missing Rust import behavior
(live probe + arithmetic, 2026-10-30; 4-leg pool = 2 mirror tops):

- **On-disk evidence**: the uberblock's `ub_guid_sum` covers **all**
  top-level vdevs. `ub_guid_sum = 0x56a7b237011836ca`, and
  `pool_guid + (topA + leg0 + leg1) + (topB + legA + legB)`
  (`0x473526… + 0x9b87fc0c084dc904 + 0x7362ff0218dec3a4`) reproduces it
  **exactly**; the single-top sum (what the Rust import builds) is
  `0xe344b334e8397326` — **exactly** the failing import's `P07AB_GS`
  trace value.
- **Why**: a C label holds only the leaf's **own** top's config
  (`spa_config_generate`, `spa_config.c`: `vd = vd->vdev_top`;
  `top_guid` = the leaf's top guid, `guid` = the leaf's own guid) — by
  design, a multi-top pool's labels never contain the full pool tree.
  C's **userland** closes the gap: `zutil_import.c:get_configs` reads
  every leg's label, dedupes by top guid, and synthesizes a root nvlist
  wrapping all tops before the kernel import.
- **The Rust gap — RESOLVED in the working tree (2026-10-31, Rust-verified,
  live re-verify pending):** `import_opts`
  (`crates/oxidefs-zfs/src/spa/import.rs`) now reads the best config from
  **every** leg, groups them by `top_guid`, and synthesizes the pool's root
  over all the tops (C `zutil_import.c:get_configs`), so the `ub_guid_sum`
  (all tops) is reachable and the `BAD_GUID_SUM` gate passes. The **write**
  side (`vdev_config_generate`, `crates/oxidefs-zfs/src/vdev/label.rs`) now
  stamps a **per-top** label on each leg (C `spa_config_generate`, `vd !=
  rvd`) so C's own `get_configs` can reconstruct an oxide multi-top pool — the
  old root-wrapped multi-top shape made C collapse the legs into one top and
  abort in `vdev_alloc`. Rust-side green (oxidefs-zfs 1290 / server 147 /
  core 238 / user 35, `no_std` clean); the contract is pinned by
  `import_multitop_assembles_the_per_top_labels` +
  `vdev_add_single_and_mirror_updates_config_identity`.
- **The C side is green on the same images** (live, 2026-10-30): `zpool
  import` → `zpool status` shows `mirror-0` + `mirror-1` ONLINE, `zfs
  list` shows `data` + `data@snap1`, and the read-back matches the cell
  fingerprint byte-for-byte (`d1/file_a.txt` md5
  `2f05d0f6a3a37fe9659fc8e9efd7be1a`, `zz_scrub.bin` md5
  `96f3b1b48e70495b5d213c34ae3cbe54`).

**Status (2026-11-11, K7-4):** the `oxide-import-multi-top-vdevs` gap is
**RESOLVED** — `opool import` of the C-built multi-top pool (raidz3 + a
second raidz3 top) imports, reads the full state back byte-exact, and
exports green (live, the `lc_raidz3_zfs` cell; the multi-top merge +
per-top executor routing of 7443f9a5). The **new hazard** is C's
*re-import after that OX import→export round-trip*: `zpool import`
**panics** in `metaslab_activate` ("adding segment (offset=1d000
size=1800) overlapping with existing one (offset=1d000 size=3fe3000)")
and wedges the zfs module until reboot (dmesg 2026-11-11, the
`lc_raidz3_zfs` cell — the image set is kept C-poisoned as forensics).
The round-trip is the only actor between C's export and C's re-import,
so the OX export's free-space state is the prime suspect (a C-only
add/export/re-import control run is the pending discriminating
experiment). The suite detects the multi-top cell (≥2 distinct top
guids in the leg labels), records gap **`z2ox-multi-top-c-reimport-
wedge`** instead of attempting the unsafe C import (an in-run attempt
wedges the module and kills every later C cell), skips the C teardown
for that cell, and the `interop-z2ox` row is **GAP** — it flips to PASS
when the round-trip leaves C-acceptable state. (A *single-top* import
or re-import failure remains a hard FAIL.)

Side finding (live, 2026-10-30): C's `zpool export` **writes** the labels
(state → EXPORTED, label/ub txg advanced, new uberblock slots) — a
C-exported pool's images are not bit-stable across a C import/export
cycle (all four leg images' md5 moved at the export, while the data plane
still read back byte-exact and the `ub_guid_sum` was unchanged).
per vdev type (full inventory incl. `zz_scrub.bin`, since OxideFS reads the
exact on-disk bytes C wrote).

### `fs stat d1` interop defect — ✅ RESOLVED (2026-10-30): test-harness bugs, engine exonerated

The first `--vdev=single` run failed with
`fs stat d1: unrecognized entry type` (d1 rendered `0755 (other)`).
**Not an engine defect** — the C-layout SA read is correct (verified
live: zoid 2, layout 2, correct TOC, mode/size/uid/gid all decode
right; C and the engine share identical SA attr numbering). Three
harness bugs in `lifecycle_lib.sh` / `lifecycle_run.sh`, fixed:

1. **End-anchored case pattern** — `lc_fp_walk_files_oxide` matched
   `*"(directory)"` at the *end* of `fs stat` output, but the `uid:` /
   `gid:` lines follow the `mode: NNNN (kind)` line, so it never matched.
   Fixed: match the kind **anywhere** (`*"(directory)"*`).
2. **md5 of a `$(...)` capture** — `OUT="$(ofs fs read …)"` strips the
   trailing newline (shell `$(…)` semantics), so the fingerprint md5 was
   `md5(file − final byte)` for every `lc_pattern` payload (all end in
   `\n`). Fixed: `lc_ofs_read_md5` streams `ofs fs read` to a temp file
   and hashes that — byte-exact (verified: direct-pipe md5 == C-side
   md5). The `scrub_rebuild` / `add_same_layout_vdev` oxide branches of
   `lifecycle_ops.sh` use the same helper.
3. **`zfs mount` after `zpool import`** — C's import **auto-mounts** the
   datasets, so an explicit `zfs mount` failed "already mounted".
   Fixed: umount-if-mounted, then mount explicitly (the mount path stays
   exercised).

Result: `lc_single_zfs` PASSES `lifecycle` + `interop-z2ox` (TREE / FILES
/ TOPOLOGY identical across backends; `d1/file_a.txt` + `zz_scrub.bin`
byte-exact). The attr-numbering-translation, layout-0-fallback, and
"earlier read corrupts" theories were all **disproved** — do not chase
them (see `96_PLAN_P0_8_sa.md` §4).

### OxideFS ops gap: `oxide-clone-destroy-broke-live-read` — ✅ RESOLVED (2026-10-30): root-caused, fixed, verified

After `destroy_clone` on an **oxide-built** pool, reading the **live**
dataset's `d1/file_a.txt` failed on the OxideFS side ("no such file or
directory"), the head's root dir rendered empty, and a C `zpool import` of
the same images failed `zfs mount` ("Invalid exchange") — a clone/destroy
data-integrity defect that corrupted the **origin/head** dataset's on-disk
state (it fired on all 5 ox vdev cells in the `--dangerous-ox2z` run,
confounding the ox2z rows).

**Root cause (live instrumentation + env-gated bisection on HEAD):** the
head, its snapshot, and its clone **share ONE data objset** (byte-identical
`ds_bp` — C's model: one dnode array, one set of objects, one root per head
+ snaps + clones). `free_data_objset_blocks(dsobj)` (dsl/pool/destroy.rs)
treated that objset as the destroyed dataset's own and freed the **shared**
dnode records — zeroing the C-view slots the surviving head/snapshot still
referenced — plus the shared structural blocks. The birth gate was
exonerated (it kept all shared data blocks); bisect showed skipping the
whole data-objset free fixes the repro while skipping only the structural
free does not — the record/dnode free is the corrupting step.

**Fix:** a **last-reference gate** in `free_data_objset_blocks` (after the
`root_bp.is_hole()` early-return): free the data objset only when the
destroyed dataset is the **last live** dataset sharing that `ds_bp` (C
objset-refcount drop semantics). A clone or snapshot, or the head while
clones/snapshots remain, shares the objset with a survivor and skips the
free; the actual last reference (whichever dataset it is, in whatever
destroy order) still frees everything — no leak, no double-free. The
`free_dataset_new` step-7 registry cleanup is keyed by `dsobj`, so it drops
only the destroyed dataset's entries and leaves the survivor's
`sb.objsets` / `c_views` / `data_offs` entries intact.

**Verified (2026-10-30, this fix):** variant bisect A (snap → clone →
destroy clone), B (snap → snap → destroy snap), C (the suite sequence) all
green on **both** backends (oxide read md5-exact + C import/mount/read-back
md5-exact); `--vdev=single` fully GREEN incl. `state-parity`; `--vdev=all`
green on every cell except the independent documented gaps
(`oxide-raidz-scrub-no-repair` on the raidz ox cells,
`oxide-import-multi-top-vdevs` on the redundant zfs interop rows);
`cargo test -p oxidefs-zfs --lib` 1287/1287. The `lc_gap_set` guard in
`lifecycle_ops.sh` (`destroy_clone`'s live-read check) remains as a
regression tripwire.

### OxideFS → OpenZFS: ✅ GREEN — ON by default (K8a closure, live 2026-11-11)

> **STATUS CHANGE (live, 2026-11-11):** the direction is **ON by
default** in the suite — the `--dangerous-ox2z` / `LC_OX2Z=1` opt-in is
removed. The K8a closure bar passes: `zpool import` of the oxide-built
**RAID-Z3** pool completed ONLINE, the dataset is visible
(`zfs list -r`), the closure read-back of `d1/file_a.txt` is
byte-exact, and `zpool destroy` is clean (dmesg clean, no D-state) —
the `lc_raidz3_ox` cell, 2026-11-11. This joins the multi-top
(raidz1 + mirror add) ox2z verification from K7-4 item 2 (7443f9a5).
The run stays bounded + dmesg-guarded + image-poisoning-on-wedge: the
WEDGE / EXPECTED-FAIL rows below stand as the historical evidence, and
the guards stay because the failure mode (reboot-only) is unchanged.

> **MULTI-TOP ENXIO root cause — ✅ RESOLVED (2026-10-31, Rust + live
> verified):** a `zpool import` of an oxide **multi-top** pool failed
> `BAD_GUID_SUM` → `ENXIO` and rendered only `mirror-0` ("Additional devices
> are known to be part of this pool, though their exact configuration cannot
> be determined"). The cause is **not** the labels, the userland merge, or
> the C kernel — it is oxide's **MOS config object** (the `DMU_POOL_CONFIG`
> object, C's *trusted* config source: `spa_ld_trusted_config` re-parses it
> and `spa_ld_validate_vdevs` fails `vdev_guid_sum != ub_guid_sum`). The
> create path stamped it with top A only, and the `vdev_add` path **never
> rewrote it**, so after `opool add` the MOS config still described 1 top
> while the labels + `ub_guid_sum` correctly described 2. **Fix** (working
> tree, 2026-10-31): `Spa::vdev_add` (`crates/oxidefs-zfs/src/spa/vdev.rs`)
> now regenerates the MOS config over the **full** vdev table via
> `vdev_mos_config_generate` + `DslPool::rewrite_mos_config` before the
> identity sync (mirroring C `spa_sync_nvlist` on every sync), so the trusted
> tree carries both tops. `node_config` (`.../vdev/label.rs`) now bounds the
> per-vdev `vdev_zap_leaf` key to the create-time `VdevZapLayout` and stamps
> `vdev_zap_top` only for the first top (an added top owns no ZAP objects — C
> tolerates the omission), keeping the `has_per_vdev_zaps` sentinel +
> `vdev_zap_map` present. **Live before → after (2026-10-31):** before =
> `state: UNAVAIL`, only `mirror-0`; after = `state: ONLINE`, `mirror-0` +
> `mirror-1` (leg_0/1 + leg_2/3), importable — the same shape as the
> C-built `mtop` reference. `cargo test -p oxidefs-zfs --lib` 1290 green.
> The config-level (import-list) bar is **GREEN**. The full import was a
> **🔴 PANIC (2026-10-31)** — the bounded `zpool import ox2z -d …` full run
> wedged the kernel: `zpool` sat D-state in `txg_wait_synced`, and the
> `txg_sync` kernel thread hit **`spl_panic` inside `metaslab_sync`** (a
> C-kernel invariant firing on oxide's multi-top metaslab state) — unkillable,
> reboot-only, and it also caught an unrelated `zfs list` behind the stuck
> txg. So the ox2z full bar is worse than the earlier wedge: a `metaslab_sync`
> panic.
>
> **FULL-IMPORT PANIC root cause — ✅ ROOT-CAUSED + FIXED (2026-10-31,
> Rust-verified; live C re-verify pending).** Two defects combined to fire
> C's `metaslab_sync` VERIFY (`metaslab.c:4518`,
> `VERIFY3U(object == space_map_object(ms_sm))`):
> - **V1 — short space-map bonus.** oxide enables
>   `com.delphix:spacemap_histogram` (`dsl/feature.rs`, `for_write: true`)
>   but committed the **24-byte V0** bonus (`dsl/pool/sync.rs`,
>   `phys.to_bytes_v0()`). C's `metaslab_set_fragmentation` (`metaslab.c:
>   3172`) sees `db_size(24) != sizeof(space_map_phys_t)(320)` with the
>   feature on → `ms_condense_wanted = B_TRUE` + `vdev_dirty(VDD_METASLAB)`
>   → the metaslabs land on the dirty list and `metaslab_condense` re-opens
>   them with a fresh 320-byte object.
> - **V2 — the shared metaslab array (the actual panic).** oxide stamps the
>   **same** `metaslab_array` object on **every** top (`vdev/label.rs`
>   `node_config`; `dsl/pool/create.rs` builds one global `MetaslabGroup`).
>   C's `vdev_alloc` (`vdev.c:1014-1024`) reads `metaslab_array` **per top**,
>   so both tops open metaslabs over the **same** array object at the same
>   `ms_id`. `metaslab_condense`'s write-back of `vdev_ms_array[ms_id]`
>   (`metaslab.c:3995`) clobbers the other top's pointer, and that top's
>   `metaslab_sync` reads back the wrong object → the L4518 VERIFY →
>   `spl_panic`.
> **Fix** (working tree, 2026-10-31):
> 1. `node_config` (`vdev/label.rs`) now stamps the real metaslab surface
>    (`metaslab_array` + `metaslab_shift`) **only on the first top**
>    (`top_index == 0`); an added top (K7-4 `vdev_add`) is emitted as C's own
>    non-allocating shape (`vdev_label.c:506-522`): `metaslab_array: 0`,
>    `metaslab_shift: 0` (the value that makes C's `vdev_metaslab_init`
>    early-return, `vdev.c:1632`), `nonallocating: 1` — `ashift`/`asize`/
>    `min_alloc`/`is_log` are kept on every top. C now force-condenses only
>    the single data top's maps (a supported single-top path) instead of the
>    cross-top collision.
> 2. `dsl/pool/sync.rs` now commits the full **320-byte** bonus
>    (`phys.to_bytes()`), the C `space_map_phys_t` form the enabled
>    `spacemap_histogram` feature requires — the histogram is already
>    populated by `SpaceMap::encode`, and C's zero-histogram division is
>    guarded, so a complete 320-byte header is the self-consistent state.
> 3. `spa/import.rs` now reads the geometry / metaslab hints from the **data
>    top** (the one carrying a non-zero `metaslab_array`) instead of `top0`
>    (min top-guid, which after a `vdev_add` may be an added top with a
>    zeroed surface) — so oxide's own multi-top re-import still recovers the
>    dataset.
> `cargo test -p oxidefs-zfs --lib` **1290 green** (incl. the
> `vdev_add` re-import regression + the full-`phys` bonus assertion,
> renamed `space_map_dnodes_carry_the_histogram_header`); `opool` +
> `oxidefs-server` green. The ox2z **full-import live re-verify is still
> pending** (a bounded `zpool import` + D-state/dmesg guard) — the panic
> trigger was the C-side condense over the shared array, which the fix
> eliminates by making the added tops non-allocating; direction stays OFF by
> default until the live re-run clears it.

> **STATE CHANGE (live, 2026-10-30, `--dangerous-ox2z` full run, all 5 vdev
> types):** the WEDGE did **not** reproduce — every `zpool import` of an
> oxide-built pool completed (rc 0, no timeout, dmesg clean, no D-state
> procs after the run), and C **saw the dataset** each time (`zfs list -r`
> OK — no K8a XFAIL). The failure moved to the **content read-back**: `md5`
> of `d1/file_a.txt` came back **empty** on all 5 ox cells. **Confound:**
> every one of those ox cells had already tripped
> `oxide-clone-destroy-broke-live-read` at `destroy_clone` (oxide's own
> live read was broken pre-interop, and `export_pool` was skipped), so the
> empty read-back is consistent with the clone-destroy on-disk corruption
> rather than an ox2z interop defect. **The ox2z rows cannot be scored
> until the clone-destroy gap is fixed** (or a no-clone-destroy variant is
> run). **Confound RESOLVED (2026-10-30):** the clone-destroy gap is fixed
> (see the RESOLVED section above) — all 5 ox cells now pass their op
> passes and `export_pool` with the live state intact, so the ox2z rows
> are scorable; a clean `--dangerous-ox2z` full run is still pending.
> The WEDGE/K8a records below stand as the historical evidence; the
> direction remains OFF by default until a clean ox2z PASS exists.
> (**Superseded by the STATUS CHANGE 2026-11-11 above.**)

Historical evidence (the records the guards above protect against):

- **WEDGE** (live, 2026-10-30): `zpool import` of an oxide-built pool
  **hung** the kernel — D-state `zpool` processes (e.g. PIDs 40641 / 40782)
  in `dmu_objset_find` for ~12+ min, unkillable (`timeout` cannot signal
  D-state); a reboot cleared it.
- **K8a** (an earlier probe variant, same era): the import returned ONLINE but
  `zfs list` → "dataset does not exist" — the dataset is invisible to C.

The direction is **ON by default** in the suite, guards intact:
`timeout`-bounding + the dmesg guard + image poisoning, with
**WEDGE** / **EXPECTED-FAIL** rows recorded if the module hangs or C
cannot see the dataset (both flip to **PASS** — and have, per the
status change above). Manual (out-of-suite) C imports of oxide pools
remain hazardous — a WEDGE is reboot-only — so keep those to
scratch/disposable images. And **never C-import a multi-top pool that
OX round-tripped** (the z2ox `z2ox-multi-top-c-reimport-wedge` hazard —
the metaslab panic above).

## Safety rules (carried from the crash-safe protocol)

1. **C calls are `timeout`-bounded** (`lc_run_c`, the `matrix.sh` protocol): a
   hang must not wedge the harness. rc 124 = TIMEOUT (kernel-wedge candidate).
2. **dmesg guard** after every C call: any `kernel panic|PANIC at|Oops:|BUG:
   |NULL pointer|general protection|dbuf_write|dnode_sync` in the window fails
   the cell.
3. **Image poisoning**: a WEDGE/FAIL cell's image set is never re-imported —
   the cell dir is the unit of disposal.
4. **NEVER `opool destroy`** on formatted SPA datasets (the metaslab-reclaim
   panic class). Teardown = `rm -rf $OFS_ROOT` (the cell dir). The zfs cell is
   torn down with `zpool destroy` (import first if exported — C rejects destroy
   of an exported pool).
5. **`zpool import -d DIR` is non-recursive** — the vdev images sit **directly**
   in the cell dir (`leg_N.img`), not in a sub-directory.
6. **Do not touch the `l2gbar` control pool** (pre-existing; must stay ONLINE).
7. **Do not rebuild** the `target/debug/{ofs,opool}` binaries unless required
   (they exist; ~85 MB each).
8. **Manual (out-of-suite) C imports of oxide pools are hazardous** — an ox2z
   WEDGE is reboot-only. The suite's ox2z bar is bounded + guarded and runs
   by default; manual C imports belong on scratch/disposable images. And
   **never C-import a multi-top pool that OX round-tripped** (the z2ox
   `z2ox-multi-top-c-reimport-wedge` hazard).

## How to add a new op (the 3-place rule)

`lifecycle_ops.sh` is the single source of truth. To add a supported
operation:

1. **Registry** — add its name to the applicable sequence(s) in
   `lifecycle_ops.sh:lc_ops_for` (the shared sequence, or a vdev-specific tail).
2. **Implementation** — implement `lc_op_<name>` in `lifecycle_ops.sh`,
   branching on `$BACKEND` (`zfs` / `oxide`) and asserting rc + the observable
   effect; record a `gap "…"` row for a documented oxide gap (the op is
   exercised + asserted on the zfs side, where it is green).
3. **Rust mirror** — add the name between the `OP_STEPS-BEGIN` / `OP_STEPS-END`
   markers in `commands/ofs/tests/lifecycle_parity.rs` (and drive it there).

`lifecycle_run.sh` diffs the shell union against the Rust `OP_STEPS` and
**fails** on drift — so the two cannot silently diverge.

## Files

| file | what it is |
|------|-----------|
| `lifecycle_lib.sh` | shared helpers: status vocabulary, `lc_run`/`lc_run_c` (timeout + dmesg guard), `lc_opool`/`lc_ofs`, the fingerprint (`lc_write_fingerprint` + `lc_compare_fp`), the scrub-block locator |
| `lifecycle_ops.sh` | **the op registry** — `lc_ops_for` (the sequences) + one `lc_op_<name>` per op (zfs/oxide branches) |
| `lifecycle_run.sh` | the driver: registry consistency check, `run_cell` (the leg-size matrix above via `lc_mkleg`, per-cell pool, op pass, interop phase, teardown with forensic retention on FAIL / C-poisoned cells), the interop phases, the matrix, `results/summary.tsv` |
| `lifecycle_stepwise.sh` | the **stepwise binary-parity** driver: one op at a time, raw-image compare per step, first data-region divergence is the stop signal |
| `lc_multiset.py` | md5 content-bag comparison of two images (placement vs content difference) |
| `lc_blocks.py` | nonzero/non-label 4 KiB block enumeration grouped by content, with offsets + magic classification |
| `lc_bin.py` | per-4 KiB-block manifests + the stepwise diff engine: `diff` classifies differing blocks LABEL/DATA, tags differing words `[M]`/`[R]` against the mask table, and prints `STATUS IDENTICAL|LABEL-ONLY|MASKED-IDENTICAL|DATA-DIFF` |
| `lc_mask.py` | the §1.1 mask table (512 B slot model); standalone probe `lc_mask.py IMAGE --block N` + `--selftest` |
| `results/` | `summary.tsv`, `FAILURES`, persisted fingerprints, `work/` cell scratch, `stepwise/` per-step images + `step_results.tsv` |
| `commands/ofs/tests/lifecycle_parity.rs` | the Rust mirror (userspace debugging harness) + the cross-checked `OP_STEPS` |
