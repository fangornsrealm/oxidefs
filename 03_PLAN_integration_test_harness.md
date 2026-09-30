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
> opt-in, reboot-expected K8 probe (`G3_IMPORT=1`). I01/I02 remain K8-blocked
> (C-ZFS on-disk binary compat + kernel-module swap) and self-skip under
> `--interop`.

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
| X02 | send incremental → receive      | s1→s2 chain on target; cross-backend both directions                     | K6 |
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
- **Implemented (2026-09-30):** K6-12 X01–X04 — `x01_send_recv.sh`,
  `x02_incremental.sh`, `x03_raw_replicate.sh`, `x04_force_resume.sh` (+ the
  `skip()` helper in `lib.sh`, the `run_x()` exit-99→SKIP convention in
  `run.sh`, and `--cross` / `make parity cross=1`). Every assertion is on the
  *received state* (normalized `list` + file md5s + pinned CLI error texts) —
  never stream-byte equality.
  - **X01** is real on both backends (full send→receive; C: unmount before
    send, receive silent, state parity; oxide: `send -o` / `receive --target
    -i`, `fs read` md5s).
  - **X02** is real on C using the live-verified working protocol: a
    `--replicate` compound stream first (it carries the from-snapshot, so the
    target's `dst@s1` has the *matching GUID* the receiver matches the delta's
    `drr_fromguid` against), the incremental data written **before** the base
    send, then **`zfs rollback dst dst@s1`** after the base receive.  The
    rollback is load-bearing: a replicate-received head is
    *non-deterministically* "modified since" its own snapshot (`C`
    `dsl_dataset_modified_since_snap`, `dsl_dataset.c:2940` — the txg layout
    of the replicate receive decides), so without it the delta flaps
    `ETXTBSY` ("destination has been modified since most recent
    snapshot"); the rollback coalesces head onto snapshot (shared root
    block ⇒ the gate passes deterministically).  Cloning the received
    snapshot is a dead end (`ENODEV` — the snapshot is not in the clone's
    own dir).  The driver asserts
    state (a non-matching-GUID target silently no-ops with rc 0 + a junk
    `@--head--` snapshot) and pins the negative wording (`cannot receive
    incremental stream: destination '…' does not exist`).  Oxide self-SKIPs
    (incremental *receive* unimplemented, K5/K6-5/6; the `--from` *send* half
    is now implemented, K6-13 send side, and is pinned by the CLI
    `incremental_send_from_snapshot_produces_delta` + the missing-snapshot /
    cross-head `send_error_texts` pins).
  - **X03** is real on C (`--raw` into a fresh target; `--replicate @s1` into
    a fresh target with the snapshot carried — `--replicate` without `@snap`
    is invalid in C).  Oxide self-SKIPs (engine raw/replicate unimplemented,
    K6-13/K5).
  - **X04** is real on C in both subpaths: resume (partial `-s` receive
    refused with the pinned four stderr lines, the `receive_resume_token`
    property, `send -t` resume stream, plain receive, token clears) and `-F`
    (the pinned two-line refusal onto a diverged target; `-F` silent; the
    target is left unmounted).  Verified ZFS-2.4.4 protocol pins: the
    resume-send form is `zfs send -t <token>` with **no dataset argument**
    (the token identifies the source), and the token must be read with
    `zfs get -H -o value receive_resume_token <dst>` — this build prints a
    `VALUE` header line with plain `-o value`, and the header poisons the
    token ("resume token is corrupt (invalid format)").  The resume-hint
    aux text is lower-case ("A resuming stream …", C `recv_ecksum_set_aux`).
    Oxide is real for the `-f` subpath (the
    one-line `cannot receive '…': dataset already exists` refusal, then
    `-f` + md5 parity) and SKIPs the resume subpath (`ofs send -t` pinned
    not-supported, K6-13/K5).  The payload is 8 MiB: the earlier 4 MiB
    cap hid an engine defect — `ofs receive` hardcoded the target
    dataset's vdev to 8 MiB (`ZPL_DEFAULT_SIZE`, `main.rs`), so streams
    needing >~7 MiB of allocatable space ENOSPC'd at `receive` even on a
    fresh pool despite `FREE` ≈ 63M; fixed (2026-09-30) by sizing the
    target to the pool's vdev size (`pool.info().size`), the same
    convention the engine tests use (target size == pool size).
  - **Cross rows** (`--cross`, runs last, implies both backends) are
    documented SKIPs: the DMU stream is wire-compatible in both directions
    (magic / versioninfo / drr layout match C byte-for-byte), but the two
    ZPL implementations diverge at the dnode/bonus layout (C: MASTER_NODE SA
    dnode; oxide: plain layout), so neither side can interpret the other's
    ZPL (K8a class).  Live evidence (2026-09-30 probe): oxide→zfs —
    `zfs receive` rc0 (dataset created) but `mount` fails ("unable to fetch
    ZFS version for filesystem"); zfs→oxide — `ofs receive --target` rc1
    ("cannot receive '…': invalid argument").

**Referenced by:** `PLAN_K0.md` (P03/D02), `PLAN_K2.md` (P01/P03/P04),
`PLAN_K3.md` (P05/P06), `PLAN_K4.md` (D01–D04), `PLAN_K5.md` (S01–S03),
`PLAN_K6.md` (X01–X04), `PLAN_K7.md` (P07–P09), `PLAN_K8.md` (I01/I02).
