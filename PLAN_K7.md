# K7 — Scrub / resilver + vdev add / attach

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§7-K7).
> **Prerequisite: K6 green** (full dataset lifecycle + send/recv).
> **Interop caveat:** the interop half where **OpenZFS reads an OxideFS-created
> pool** (scrub/add/attach on a pool OxideFS created) is gated on **K8a**
> (MOS persistence, `PLAN_K8.md` §2).

**Phase goal / scope**
- Pool maintenance and growth: `scrub` (start/status/wait) with mirror repair,
  resilver, and `vdev add` / `vdev attach` (single → mirror). This exercises the
  scan engine and vdev topology changes.

---

## 1. Implementation (work items)

### 1.1 Port list (send/recv + scrub tail — the scan/resilver slice)
```
dsl_scan.c (scrub/resilver)
vdev_rebuild.c (attach/replace)      → oxidefs-zfs::scan    (K7)
```

### 1.2 Pool scrub (start, status, wait, resilver) (§5.6)
```
C path:
  zpool_do_scrub → ZFS_IOC_POOL_SCRUB (0x5a57) → zfs_ioc_pool_scrub (zfs_ioctl.c:2103)
                  [legacy: ZFS_IOC_POOL_SCAN (0x5a07) → zfs_ioc_pool_scan (2061)]
    → dsl_scan.c: dsl_scan_start/dsl_scrub_setup, per-txg scan callbacks
    → status via ZFS_IOC_POOL_STATS (scan fields) ; zpool_do_wait → ZFS_IOC_WAIT (0x5a53)
    → repair: vdev_mirror.c checksum compare + rewrite, zio_checksum.c
Rust targets:
  oxidefs-zfs::scan::{start,setup,iterate,finish}
  oxidefs-zfs::vdev::mirror::repair
  oxidefs-kmodule::ioc::{pool_scrub, wait}
```

### 1.3 Vdev add (single / mirror) (§5.7)
```
C path:
  zpool_do_add → ZFS_IOC_VDEV_ADD (0x5a0b) → zfs_ioc_vdev_add (zfs_ioctl.c)
    → dsl_synctask.c task → vdev.c vdev_add (attach to root vdev)
       + metaslab grow + txg sync
Rust targets:
  oxidefs-zfs::vdev::add
  oxidefs-zfs::dsl::synctask::vdev_add
```

### 1.4 Vdev attach (single → mirror) (§5.8)
```
C path:
  zpool_do_attach → ZFS_IOC_VDEV_ATTACH (0x5a0e) → zfs_ioc_vdev_attach
    → vdev_rebuild.c vdev_attach → resilver (dsl_scan RESILVER)
       → vdev_replace/detach on completion
Rust targets:
  oxidefs-zfs::vdev::rebuild::{attach,resilver,replace,detach}
  oxidefs-zfs::scan::resilver
```

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:2103` — `zfs_ioc_pool_scrub`; `:2061` `zfs_ioc_pool_scan` (legacy)
- `module/zfs/dsl_scan.c` — `dsl_scan_start` / `dsl_scrub_setup`
- `module/zfs/vdev_rebuild.c` — `vdev_attach`
- `module/zfs/vdev_mirror.c` — checksum compare + rewrite (repair)
- `module/zfs/vdev.c` — `vdev_add`

> Note: `ZFS_IOC_POOL_SCRUB` (0x5a57) was among the wrong pre-K0 constants
> (pre-K0 Rust value was 0x5a1d). Use the regenerated K0 value.

---

## 2. Checking (green gate)

**Gate — K7 is done when ALL of the following hold:**
1. **P07 / P08 / P09** (test IDs in `PLAN_integration_test_harness.md`) green
   **both backends + corruption-repair test + interop**:
   - **P07** pool scrub: start; status shows scanning; `-w` waits; corrupt leg → repair; count.
   - **P08** vdev add: add mirror to existing pool; `status -v` topology; interop X.
   - **P09** vdev attach: single→mirror attach; resilver completes; data md5 intact; interop X.
2. **Corruption-repair test:** corrupt one mirror leg with `dd`, scrub → data
   correct, status shows scan complete with repair count.
3. **Acceptance detail (from the operation plans):**
   - scrub: `opool scrub -w` waits (parity with `zpool scrub -w`); interop: OpenZFS
     scrub on an OxideFS pool and vice versa.
   - add: `opool add tank mirror /dev/loopA /dev/loopB` on a pool created by the
     *other* backend; `status -v` shows identical topology.
   - attach: single-disk pool → `opool attach tank /dev/loop1 /dev/loop2` → status
     shows mirror with resilver complete; data intact (md5); interop.

**Success criteria this phase satisfies:**
- **CLI parity** for `scrub, add, attach`.
- **On-disk parity** — vdev topology and scrub state interchangeable across backends.

**See also:** `PLAN_integration_test_harness.md` (P07–P09),
`PLAN_K6.md` (builds on dataset/send-recv), `PLAN_K8.md` §2 (K8a — gates the
OpenZFS-reads-OxideFS interop half; §3 hardening is the final polish).
