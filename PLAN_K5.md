# K5 — Snapshots / clones

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§7-K5).
> **Prerequisite: K4 green** (dataset lifecycle working, including mount/I/O).
> **Interop caveat:** the cross-backend tests where **OpenZFS reads an
> OxideFS-created pool** (e.g. cloning a snapshot taken by OxideFS) are gated on
> **K8a** (MOS persistence, `PLAN_K8.md` §2).

**Phase goal / scope**
- Immutable point-in-time state and copy-on-write clones on top of a dataset:
  create/destroy snapshots, user holds, clone, and promote.

---

## 1. Implementation (work items)

### 1.1 Snapshot (create / destroy) (§5.13)
```
C path:
  zfs_do_snapshot → ZFS_IOC_SNAPSHOT (0x5a23) → zfs_ioc_snapshot (zfs_ioctl.c:4194)
    → dsl_dataset.c dsl_dataset_snapshot (dsl sync task; dnode birth txg; dnode_sync.c)
  zfs_do_destroy_snap → ZFS_IOC_DESTROY_SNAPS (0x5a3b)
    → zfs_ioc_destroy_snaps (zfs_ioctl.c:4429) → dsl_destroy.c dsl_dataset_destroy_snaps
  holds: dsl_userhold.c (ZFS_IOC_HOLD 0x5a30 — needed for parity error cases)
Rust targets:
  oxidefs-zfs::dsl::dataset::{snapshot, destroy_snaps}
  oxidefs-zfs::dsl::userhold::*
```

### 1.2 Clone (§5.14)
```
C path:
  zfs_do_clone → ZFS_IOC_CLONE (0x5a42) → zfs_ioc_clone (zfs_ioctl.c:4138)
    → dsl_dataset.c dsl_dataset_clone (origin prop; dnode clone flags;
       dnode_sync clone path; dsl_dataset_promote for promote)
Rust targets:
  oxidefs-zfs::dsl::dataset::{clone, promote}
```

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:4194` — `zfs_ioc_snapshot`
- `module/zfs/zfs_ioctl.c:4429` — `zfs_ioc_destroy_snaps`
- `module/zfs/zfs_ioctl.c:4138` — `zfs_ioc_clone`
- `module/zfs/dsl_dataset.c` — `dsl_dataset_snapshot` / `dsl_dataset_clone` / `dsl_dataset_promote`
- `module/zfs/dsl_userhold.c` — holds

> Note: the correct `ZFS_IOC_SNAPSHOT` / `ZFS_IOC_CLONE` / `ZFS_IOC_DESTROY_SNAPS`
> values come from K0's regenerated table (they are among the values that were wrong
> before K0). Do not hard-code pre-K0 constants here.

---

## 2. Checking (green gate)

**Gate — K5 is done when ALL of the following hold:**
1. **S01–S03** (test IDs in `PLAN_integration_test_harness.md`) green **both backends
   + cross**:
   - **S01** snapshot: create; appears in list; hold blocks destroy; same error text.
   - **S02** clone: clone; modify clone; origin unchanged; `promote`; **interop X (snap cross)**.
   - **S03** snapshot destroy: destroy by name, wildcard; order independence.
2. **Cross-backend requirement:** clone a snapshot **taken by the other backend**
   — the **OpenZFS-reads-OxideFS** half is **gated on K8a** (`PLAN_K8.md` §2;
   `gate3.sh G3_IMPORT=1` must be green).
3. **Acceptance detail (from the operation plans):**
   - snapshot appears in `list -t snapshot`; hold blocks destroy with identical
     errno/message; destroy by name + wildcard identical.
   - `ofs clone tank/data@snap tank/clone` → modifications to clone do not affect
     origin; `origin` property set; `promote` works.

**Success criteria this phase satisfies:**
- **CLI parity** for `snapshot, clone, destroy` (snapshot family).
- **On-disk parity** — snapshot/clone state is interchangeable across backends.

**See also:** `PLAN_integration_test_harness.md` (S01–S03),
`PLAN_K4.md` (datasets it builds on), `PLAN_K8.md` §2 (K8a — gates the
OpenZFS-reads-OxideFS interop half), `PLAN_K6.md` (send/recv next).
