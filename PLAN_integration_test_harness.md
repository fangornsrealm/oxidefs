# Integration test harness (`tests/parity/`)

> Part 8 of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §8).
> This is the **shared verification harness** every K-phase gate references.
> **Status (2026-09-18): D01–D04 implemented and green on both backends**
> (live OpenZFS + engine, `make parity`), and **K2 gate-2 structural label
> parity** green on the C-oracle/K2-SPA-engine A/B pair (`make parity-label`,
> `tests/parity/gate2.sh` → `label_compare.py`). I01/I02 remain K8-blocked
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
- Normalization for output diffs: mask `uuid`, `path`, `serial` (and any
  txg-dependent counters) before comparing, so the same logical pool matches across
  backends.
- Interop flakiness mitigation: never swap while a pool is active on the other
  backend; run interop tests last, root-only.

**Referenced by:** `PLAN_K0.md` (P03/D02), `PLAN_K2.md` (P01/P03/P04),
`PLAN_K3.md` (P05/P06), `PLAN_K4.md` (D01–D04), `PLAN_K5.md` (S01–S03),
`PLAN_K6.md` (X01–X04), `PLAN_K7.md` (P07–P09), `PLAN_K8.md` (I01/I02).
