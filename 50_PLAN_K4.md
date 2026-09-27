# K4 — Datasets: create / list / destroy / mount / unmount

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §4/§5/§7-K4).
> **Prerequisite: K3 green** (pool core + import/export working on both backends).
> **Interop caveat:** the interop direction where **OpenZFS reads an
> OxideFS-created pool** (e.g. `zfs mount` on an OxideFS pool) is gated on
> **K8a** (MOS persistence, `PLAN_K8.md` §2) — K8a must be green for that half of
> the interop tests to pass.

**Phase goal / scope**
- Dataset (ZPL) lifecycle on top of an existing pool: create, list, destroy
  (incl. recursive), and real filesystem mount/unmount with working file I/O.
- This is the first phase that needs the DSL + ZPL + VFS layers.

---

## 1. Implementation (work items)

### 1.1 Port list (datasets)
```
dsl_pool.c, dsl_dataset.c, dsl_dir.c,
dsl_prop.c, dsl_synctask.c,
dsl_destroy.c, dsl_deadlist.c,
dsl_userhold.c, dsl_bookmark.c     → oxidefs-zfs::dsl      (K4)
zfs_sa.c (objset), zfs_znode.c,
zfs_vnops.c, zil.c, zfs_fuid.c     → oxidefs-zfs::zfsfs    (K4)
```

### 1.2 Operations

**Dataset create (§5.9)**
```
C path:
  zfs_do_create (cmd/zfs/zfs_main.c) → zfs_create (libzfs_dataset.c)
    → ZFS_IOC_CREATE (0x5a17) → zfs_ioc_create (module/zfs/zfs_ioctl.c:3998)
    → dsl_dataset.c dsl_dataset_create + dmu_objset.c dmu_objset_create
       + zfs_sa.c objset + dmu_tx; props via dsl_prop.c
Rust targets:
  oxidefs-zfs::dsl::dataset::create
  oxidefs-zfs::dmu::objset::create
  oxidefs-zfs::dsl::prop::set
  (zvol out of MVP: -V returns ENOSUP with the same error message.)
```

**Dataset list (§5.10)** — builds on the K0 read client:
```
C path:
  zfs_do_list → zfs_open (libzfs_dataset.c) + props
    → ZFS_IOC_OBJSET_STATS (0x5a12) → zfs_ioc_objset_stats (zfs_ioctl.c:2585)
       → dmu_objset.c dmu_objset_stats fills zc_objset_stats
    → ZFS_IOC_DATASET_LIST_NEXT (0x5a14) for enumeration
    → props: dsl_prop.c (dsl_prop_get + inheritance chain)
Rust targets:
  oxidefs-core::cabi::DmuObjsetStats  (exact dmu_objset_stats_t, include/sys/fs/zfs.h)
  oxidefs-zfs::dmu::objset::stats
  oxidefs-zfs::dsl::prop::{get,inherit}
  oxidefs-user::list  # formatting matching zfs_util.c print logic
```

**Dataset destroy (incl. recursive) (§5.11)**
```
C path:
  zfs_do_destroy → zfs_destroy (libzfs_dataset.c)
    → ZFS_IOC_DESTROY (0x5a18) → zfs_ioc_destroy (module/zfs/zfs_ioctl.c:4713)
    → dsl_dataset.c dsl_dataset_destroy + dsl_deadlist.c + dnode free
    → recursive: zfs_destroy_recursive (enumerate children first)
Rust targets:
  oxidefs-zfs::dsl::destroy::{dataset,recursive}
  oxidefs-zfs::dsl::deadlist::*
  dnode free + space accounting
```

**Dataset mount / unmount (§5.12)**
```
C path (userspace):
  zfs_do_mount → zfs_mount (lib/libzfs/libzfs_mount.c)
    → zfs_open + set mountpoint prop (ZFS_IOC_SET_PROP 0x5a16) + mount(2) "zfs"
C path (kernel side):
  zfs_vnops.c (root/lookup/read/write/create/rename/getattr/setattr),
  zfs_znode.c, zfs_sa.c, dmu.c read path, zil.c (zfs_zil_*), zfs_fuid.c
Rust targets:
  oxidefs-kmodule::vfs::*   # inode ops mirroring zfs_vnops.c
  oxidefs-zfs::zfsfs::{znode,vnops,zil,fuid}
  oxidefs-user::mount       # mount(2) against the module's fs type "zfs" for full
                            #   parity; if module not loaded, fall back to oxidefs-fuse
                            #   FUSE mount — CLI behavior identical, documented deviation
```

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:3998` — `zfs_ioc_create`
- `module/zfs/zfs_ioctl.c:2585` — `zfs_ioc_objset_stats`
- `module/zfs/zfs_ioctl.c:4713` — `zfs_ioc_destroy`
- `module/zfs/zfs_vnops.c`, `module/zfs/zfs_znode.c`, `module/zfs/zfs_sa.c`,
  `module/zfs/zil.c`, `module/zfs/zfs_fuid.c`

---

## 2. Checking (green gate)

**Gate — K4 is done when ALL of the following hold:**
1. **D01–D04** (test IDs in `PLAN_integration_test_harness.md`) green on OxideFS:
   - **D01** dataset create: create `tank/data`; nested create; duplicate → same error as zfs.
   - **D02** dataset list: `list -o name,type,used,available,mountpoint,origin` normalized diff.
   - **D03** dataset destroy: destroy; recursive `-R`; EBUSY on hold; space reclaimed.
   - **D04** mount/unmount + I/O: `mount`; write 4 KiB + sparse + rename + rm + mkdir; `umount`; md5 match.
2. **Interop (cross-backend mount)** — *split by direction (K8a gates the
   OpenZFS-reads-OxideFS half):*
   - `ofs mount` + file I/O on an **OpenZFS** pool works (OxideFS reads it — K3/K4).
   - `zfs mount` + file I/O on an **OxideFS** pool works (OpenZFS reads it —
     **gated on K8a**, `PLAN_K8.md` §2; `gate3.sh G3_IMPORT=1` must be green).
     **Status (2026-09-27): ✅ GREEN.** `k4_matrix.sh` **62 pass / 0 fail /
     0 INVAL** — both halves: A→B (C→OxideFS) import/status/list/write+cmp/
     no-clobber green; B→A (OpenZFS reads an OxideFS pool) import ONLINE,
     real `zfs` fstype, 4 MiB dd/cmp green on all three shapes. Defect #4
     (the deadlist seed entry — the `invalid BLK_BIRTH 1` wedge of the
     2026-09-27 baseline) is **FIXED + LIVE-VALIDATED** (deadlists seeded
     with mintxg `0`, the C invariant; `42_PLAN_K9.md` §3.9), and the
     dedicated probe `tests/parity/k4probe_defect4.sh` additionally exercised
     `zfs snapshot` + `zfs destroy` (add_key/clone/move_bpobj/merge) cleanly
     on root + child trees. History: the 47/3/3 baseline's 3 `zfs mount`
     FAILs + 3 I/O INVALs pre-dated the ZPL bootstrap landing (Defect #3 —
     the missing ZPL object set — since FIXED + live-validated); the harness
     now accepts C's import auto-mount instead of false-failing on `zfs
     mount`'s rc=1 "already mounted".
     **Fixed 2026-09-27 (earlier blocker):** the 0-seeded `dd_used_bytes`
     dir bonus that underflowed C's signed space delta
     (`dsl_dir_diduse_space_impl` — the `16.0E` used / `0` avail misread); B→A
     create now seeds it + the breakdown to the pool's real used space
     (matching a healthy C pool) — `42_PLAN_K9.md` §3.9 / §4 gate 6.
3. **Acceptance detail (from the operation plans):**
   - create: `ofs create tank/data` works on a pool created by the other backend;
     `zfs list` shows identical row.
   - list: `ofs list -o name,type,used,available,mountpoint,origin` ≡ `zfs list …`
     (normalized) for the same pool.
   - destroy: destroy removes dataset (and snapshots, unless held) identically; `-R`
     recurses; **EBUSY on held snapshot / open clone with identical message**.
   - mount: `echo/cp/mkdir/rm/ls` behave identically (open/write/close semantics,
     sparse files, EIO paths); `umount` clean (no stale state after module reload).

**Success criteria this phase satisfies:**
- **CLI parity** for dataset `create, list, destroy, mount, unmount`.
- **On-disk parity** — datasets are readable/writable across backends.

**Risk (this phase):** ZIL omission changes crash-consistency semantics →
port `zil.c` minimally in K4 (it is small); otherwise document that crash
semantics differ.

**See also:** `PLAN_integration_test_harness.md` (D01–D04),
`PLAN_K3.md` (pools it builds on), `PLAN_K8.md` §2 (K8a — gates the
OpenZFS-reads-OxideFS interop half), `PLAN_K5.md` (snapshots/clones next).
