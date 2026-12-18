# Integration test harness (`tests/parity/`)

> Part 8 of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §8).
> This is the **shared verification harness** every K-phase gate references.
> **Status (2026-09-18): D01–D04 implemented and green on both backends**
> (live OpenZFS + engine, `make parity`), **K2 gate-2 structural label parity**
> green on the C-oracle/K2-SPA-engine A/B pair (`make parity-label`,
> `tests/parity/gate2.sh` → `label_compare.py`), **K2 pool-lifecycle CLI parity
> (P01 create / P03 status / P04 destroy)** green on the same A/B pair
> (`make parity-pool`, `tests/parity/pool_lifecycle.sh`), and **K2 gate-3
> interop** (`make parity-interop`, `tests/parity/gate3.sh`) green at the
> DISCOVERED bar: a safe, kernel-free byte-for-byte label compare proves the C
> oracle reads the K2 pool's labels, with the only structural gap pinned to
> `ub_rootbp` (K2 does not persist a ZFS MOS).  The C ONLINE import is an
> opt-in, reboot-expected K8 probe (`G3_IMPORT=1`).
>
> **Note (I4, 2026-11-19 — spine #3):** I01/I02 are **no longer K8-blocked** —
> the old "kernel-module swap" prerequisite was stale/misattributed (the I0 G8
> resolution: the A→B bar is pure-userspace). Under `--interop`, **I01 (A→B)
> now runs** the live-green A→B data-plane gate (`k4_matrix.sh` A→B-only,
> 18/18, 2026-11-16) and records **PASS** — C creates a pool, oxide imports
> + writes into the C dataset, C re-imports and byte-verifies both directions.
> **I02 (B→A)** is the HAZARD direction (a C-import of an oxide pool is
> reboot-only on a wedge): the autonomous pass records it as the **G8
> documented residual** (SKIP), and the `i02_ba_interop.sh` leg (the new
> C-write → oxide-read-back half) runs only under a supervised `I02_LIVE=1`
> single attempt.
>
> **Note (K8a, 2026-10):** the `ub_rootbp`/MOS gap above is now closed — K8a
> (P0.6) persists a ZFS-format MOS (NON-HOLE `ub_rootbp`), so C `zpool import`
> of an OxideFS pool reaches ONLINE (the B→A interop half is green). The A→B
> half (OxideFS writes a C-origin pool) is the separate **K9 G3**
> (`42_PLAN_K9.md` §3.7): the *create* (MOS) half works, and the *data* half
> is **green** (K9 G3.3 data-plane wiring — I1–I3 C znode read/write
> translation + `zpl_mount_in_pool` / `ofs fs` routing — 98, landed; and the
> spine #3 I3 VFS surface, `5c65809a`). The A→B data plane is exercised live
> by the I01 leg above.

---

## 1. Design

One set of shell-driven tests, parameterized by backend. Each test:
1. creates loop devices (`losetup -f --show`),
2. runs the backend's CLI,
3. asserts **(a)** exit codes, **(b)** normalized CLI output, **(c)** on-disk
   effects (md5 of files, label state),
4. cleans up (destroy pool on *both* backends; wipe loop).

**Backend selection:**
```
BACKEND=zfs    → ZPOOL=zpool ZFS=zfs  DEV=/dev/zfs
BACKEND=oxide  → ZPOOL=opool ZFS=ofs  DEV=/dev/oxidefs
```

**Interop tests** use `swap_backend()` which `rmmod`s the inactive module and
`insmod`s the active one (root; guarded behind `--interop`; **never swaps while a
pool is active on the other backend**).

---

## 2. Test list

One test per MVP operation; run for OxideFS, for OpenZFS, and — marked **X** —
cross-backend.

| ID  | Operation                       | Steps (abridged)                                                        | Consuming phase |
|-----|---------------------------------|-------------------------------------------------------------------------|-----------------|
| P01 | pool create (single)            | create on loop0; `status` shows ONLINE, capacity within tolerance        | K2 |
| P02 | pool create (mirror)            | create `mirror loop0 loop1`; `status -v` shows 2 children, ONLINE        | K2 |
| P03 | pool status                     | `status`, `status -v`, `list`; normalized output matches golden          | K0, K2 |
| P04 | pool destroy                    | destroy (refuse non-empty without -f; accept -f); labels cleared         | K2 |
| P05 | pool export                     | export; device no longer owned; re-export idempotent error parity       | K3 |
| P06 | pool import                     | import (tryimport first); rename import; `-F` on exported                | K3 |
| P07 | pool scrub                      | start; status shows scanning; `-w` waits; corrupt leg → repair; count    | K7 |
| P08 | vdev add                        | add mirror to existing pool; `status -v` topology; interop X             | K7 |
| P09 | vdev attach                     | single→mirror attach; resilver completes; data md5 intact; interop X     | K7 |
| D01 | dataset create                  | create `tank/data`; nested create; duplicate → same error as zfs         | K4 |
| D02 | dataset list                    | `list -o name,type,used,available,mountpoint,origin` normalized diff     | K0, K4 |
| D03 | dataset destroy                 | destroy; recursive `-R`; EBUSY on hold; space reclaimed                   | K4 |
| D04 | mount / unmount + I/O           | `mount`; write 4 KiB + sparse + rename + rm + mkdir; `umount`; md5 match | K4 |
| S01 | snapshot                        | create; appears in list; hold blocks destroy; same error text            | K5 |
| S02 | clone                           | clone; modify clone; origin unchanged; `promote`; interop X (snap cross) | K5 |
| S03 | snapshot destroy                | destroy by name, wildcard; order independence                             | K5 |
| X01 | send full → receive             | send; recv; `list`+md5 identical; cross-backend both directions          | K6 |
| X02 | send incremental → receive      | s1→s2 chain on target; cross-backend both directions (cross is K8a-gated; same-backend: zfs via replicate+rollback, oxide via same-head delta round-trip — K6-13) | K6 |
| X03 | send raw / replicate → receive  | flags `--raw`, `--replicate`; cross-backend both directions              | K6 |
| X04 | receive -F / resume             | recv onto diverged target with -F; resume token on interrupted send      | K6 |
| I01 | full interop A→B                | OpenZFS: create pool, mirror, datasets, snap, clone, file md5 → export → | K8 |
|     |                                 | OxideFS: import, status, list, mount, I/O, scrub, destroy dataset,      |    |
|     |                                 | export → OpenZFS: import, md5 verify, destroy                           |    |
| I02 | full interop B→A                | same as I01 reversed                                                     | K8 |

*(The "Consuming phase" column is an addition in the split; it maps each test to
the K-file whose green gate requires it.)*

---

## 3. Execution

```
make parity [BACKEND=zfs|oxide] [--interop]
make parity-label [G2SIZE=64M] [G2POOL=g2parity]
make parity-pool [PLSIZE=64M] [PLPOOL=pooltest]
make parity-interop [G3SIZE=64M] [G3POOL=g3interop]
```
- Results in `tests/parity/results/`.
- Exit non-zero on first red.
- **`--interop`** (the `X` tests and I01/I02) is **root-only** and runs **last**;
  `swap_backend()` is serialized with a pool-ownership check before each swap, and
  loop devices are wiped on cleanup.
- **`make parity-label`** (K2 gate-2, `gate2.sh`) is a separate driver: it creates
  the *same-named* single-vdev pool on live OpenZFS (C oracle) and on the K2 SPA
  engine over two identically-sized file vdevs, then runs `label_compare.py` to
  assert the four label sets are field-for-field equal after masking the per-pool
  / volatile fields (GUIDs, `path`, txg counters, `metaslab_array`, uberblock
  `ub_rootbp`). Root is required for the C backend; both pools + both images are
  torn down on `EXIT`.
- **`make parity-pool`** (K2 pool-lifecycle, `pool_lifecycle.sh`) is a separate
  driver over the *same-named* single file-vdev pool on live OpenZFS (C oracle)
  and the K2 SPA engine: it asserts P01 (create is silent rc=0, `status` shows
  ONLINE), P03 (`status` / `status -v` / `list` produce identical **normalized**
  output — the nicenum columns SIZE/ALLOC/FREE plus the FRAG column and the vdev
  path are masked, because the engine computes ALLOC/FRAG differently from C),
  and P04 (destroy is silent rc=0, then `status` → "no such pool" rc=1). Root is
  required for the C backend; both pools + both images are torn down on `EXIT`.
- **`make parity-interop`** (K2 gate-3 interop, `gate3.sh`) is a separate
  driver proving the engine's on-disk format is C-*readable*.  The green bar is
  a **pure-userspace byte-for-byte compare** (no kernel module involved, so it
  cannot wedge): the K2 SPA engine creates a pool in a file vdev, the C oracle
  creates a reference pool of the **same name + size** (the compare requires
  identical names — `config.name` is a plain string and is not masked), and
  `label_compare.py` asserts the label sets are structurally equal modulo the
  per-pool masks, with `--compare-rootbp` surfacing the single expected
  structural diff (`uberblock.ub_rootbp`: C = real replicated blkptr, K2 =
  HOLE) and `mos_dump.py` confirming C's MOS meta block is present (NON-HOLE)
  while K2's is a HOLE (K2's MOS is a synthetic Rust structure, not a ZFS DMU
  objset).  The outcome is classified: **IMPORTED** (C brings the K2 pool
  ONLINE — full one-directional binary compat; the tracked **K8-scope** gap —
  `PLAN_K8.md` item 6), **DISCOVERED** (labels C-readable, the only diff is
  `ub_rootbp`/MOS — **the passing bar**, closed 2026-09-18 by the per-region
  `vp_zbt` eck fix + the byte-compare bar), or **NOT_FOUND** (C cannot read the
  labels — a real regression; FAILs).  The bar is DISCOVERED-or-better (PASS).
  The C ONLINE import (list *and* by-name) is **opt-in** (`G3_IMPORT=1`) and
  **reboot-expected**: it reaches the kernel and wedges the `zfs` module on a
  K2 pool (the earlier "list mode is a safe userland scan" assumption was
  **disproved** — it is not).  Root is required for the C backend; both pools
  + both images are torn down on `EXIT` (C commands bounded by `timeout` so a
  wedged module can't hang the script).

**Notes**
- **Implemented (2026-09-17):** D01–D04 — `run.sh` (driver: zfs → live
  OpenZFS over a root-owned loop vdev + altroot; oxide → engine under
  `OFS_ROOT`), `d01_create.sh`, `d02_list.sh`, `d03_destroy.sh`,
  `d04_mount_io.sh`, `lib.sh` (shared helpers + assertions). Both backends
  PASS; I01/I02 self-skip under `--interop` (K8 prerequisites).
- **Implemented (2026-09-18):** K2 gate-2 — `gate2.sh` + `label_compare.py`
  (+ `nvlist_xdr.py`, the XDR nvlist decoder). `label_compare.py` reads the
  four 256 KiB label sets of each vdev (config nvlist at `+16K`, the
  128 KiB uberblock ring at `+128K`; back-label offsets depend on the vdev's
  own psize, so each file gets its own offset table) and asserts equality
  modulo the mask set. Verified: A/B pair passes (rc=0); a mismatched pair
  (e.g. a 48 M vs a 2 G pool) fails with the real field diffs (rc=1).
- **Implemented (2026-09-18):** K2 pool-lifecycle (P01/P03/P04) —
  `pool_lifecycle.sh`, a self-contained A/B driver (gate2.sh pattern) that
  creates the same-named pool on the C oracle and the K2 SPA engine over
  identical file vdevs and asserts the three pool operations. P03 normalization
  masks the nicenum columns (SIZE/ALLOC/FREE), the FRAG column (the engine
  reports `-`, C reports a percentage), and the vdev path; every other column
  (NAME/CKPOINT/EXPANDSZ/CAP/DEDUP/HEALTH/ALTROOT) must still match. Verified
  green: P01 create, P03 status/status -v/list, P04 destroy all pass, with clean
  teardown and no effect on the live reference pools.
- **Implemented (2026-09-18):** K2 gate-3 interop — `gate3.sh` (gate2.sh
  pattern) + `mos_dump.py`, proving the engine's on-disk format is C-readable.
  The per-region `vp_zbt` eck fix (2026-09-18) closed the prior "invalid label"
  / "insufficient replicas" refusal; the finalized green bar (option A,
  2026-09-18) is a **safe, kernel-free byte-for-byte compare**: both pools are
  created with the **same name + size** (K2 `opool create` + C `zpool create`),
  `label_compare.py` default MUST PASS (labels structurally equal modulo the
  per-pool masks — C reads K2's labels), `--compare-rootbp` MUST show exactly
  one diff class (`uberblock.ub_rootbp`: C real replicated blkptr vs K2 HOLE),
  and `mos_dump.py` shows C's MOS meta block present (NON-HOLE) vs K2's absent
  (HOLE — K2's MOS is a synthetic Rust structure, not a ZFS DMU objset).
  Verified end-to-end green (EXIT=0, clean teardown, `zfs` module refcount 0).
  **NOT_FOUND** (C cannot read the labels) is a real regression and FAILs.
  The C ONLINE import is **opt-in** (`G3_IMPORT=1`) and **reboot-expected**:
  *both* list and by-name `zpool import` on a K2 pool panic the kernel at MOS
  load (`zio_buf_alloc(0)`, `module/zfs/zio.c:424`) and wedge the `zfs` module
  until a reboot — the earlier "list mode is a safe userland scan" assumption
  was **disproved**.  The gate bounds the C-side commands with `timeout` so a
  wedged module can't hang it; the K8 gap (persist a ZFS-format MOS) is tracked
  in `PLAN_K8.md` item 6.
- Normalization for output diffs: mask `uuid`, `path`, `serial` (and any
  txg-dependent counters) before comparing, so the same logical pool matches across
  backends.
- Interop flakiness mitigation: never swap while a pool is active on the other
  backend; run interop tests last, root-only.
- **Byte-level layer** (`70_PLAN_userspace_kernel_unit_tests.md`): the in-kernel
  `ioctl(2)` C-ABI + nvlist wire contract is pinned *beneath* this CLI harness by
  the root-free harness in `tests/userspace-kernel/`. `make userspace-test`
  runs L0 (unit suites) + L1 (the 44-row `dispatch_control` matrix,
  `crates/oxidefs-fuse/tests/userspace.rs`) + G3 (`record.sh` emits the
  CRC'd `fixtures/*.req`/`*.resp` envelopes); `make userspace-replay` runs the
  opt-in L2 leg (`replay.sh`, `REPLAY_KERNEL=1`, timeout-bounded oracle probe,
  PASS/DIFF/SKIP → `summary.tsv`, module refcount 0 at exit). The mask set above
  is shared verbatim with `mask_compare.py` / `userspace.rs::mask`, so L1/L2 and
  this harness agree on "equal".
- **P07 scrub (K7-10; the oxide corruption→repair leg closed 2026-10-16):**
  `p07_scrub.sh` is green on **both** backends. The zfs leg uses the
  persisted `scan:` block + the corrupt leg's CKSUM counter; the oxide leg
  corrupts ONE confirmed file-data block on leg A, `opool scrub -w` (rc 0)
  repairs it, and the gate verifies that block is byte-identical to leg B's
  good copy in the **durable backing file** (the scan state is in-memory,
  K7-D6 — a separate `opool status` never shows the `scan:` block). The oxide
  leg locates the block by its bytes (the first 4 KiB of the random ref,
  hex-encoded, one O(n) `grep -boF` pass over the WHOLE leg) — the engine
  places 4 KiB blocks at **512B-aligned (not 4K-aligned)** offsets
  interleaved with free space, and the first block lands ~4.74 MiB (below
  the original [6,10] MiB window's lower bound — the 2026-11-11 red), so a
  4K-grid scan or a region byte-compare cannot pin it down (a corrupted
  unallocated byte is not scrubbed). `run.sh`:
  `run_d oxide P07` (was `run_x` + self-SKIP as the "documented engine gap").

**Referenced by:** `PLAN_K0.md` (P03/D02), `PLAN_K2.md` (P01/P03/P04),
`PLAN_K3.md` (P05/P06), `PLAN_K4.md` (D01–D04), `PLAN_K5.md` (S01–S03),
`PLAN_K6.md` (X01–X04), `PLAN_K7.md` (P07–P09), `PLAN_K8.md` (I01/I02),
`70_PLAN_userspace_kernel_unit_tests.md` (byte-level L0/L1/L2 beneath this CLI layer).
