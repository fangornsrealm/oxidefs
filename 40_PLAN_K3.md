# K3 — Import / export / tryimport

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§7-K3).
> **Prerequisite: K2 green** (pool create/status/destroy, labels v2, engine up to `dsl_pool_create`).
> **The OpenZFS-imports-OxideFS direction additionally requires K8a** (MOS
> persistence — `PLAN_K8.md` §2): an OxideFS-created pool writes `ub_rootbp` =
> HOLE, so OpenZFS's `zpool import` of it panics at MOS load until K8a lands.

**Phase goal / scope**
- Make pools movable: `spa_load` from labels, `spa_export` state transitions,
  `-F` (force) handling, and `tryimport` (probe-only). This is what turns
  "create on A" into "import on B" — the core of cross-implementation on-disk parity.
- **Both import directions are in scope, but they need different things:**
  - **OxideFS-imports-OpenZFS** (OpenZFS created it): needs this phase's `spa_load`
    to *read* a real ZFS MOS (`ub_rootbp` → `objset_phys_t` → the pool's ZAPs)
    — K8a step 4.
  - **OpenZFS-imports-OxideFS** (OxideFS created it): needs **K8a** (K8 persists a
    ZFS MOS + sets `ub_rootbp`). **Blocked until K8a is green** — see the discovery
    note in §2 and `PLAN_K8.md` §0.

---

## 1. Implementation (work items)

### 1.1 Pool import (incl. tryimport) (§5.4)
```
C path:
  zpool_do_import → libzfs_import.c
    → ZFS_IOC_POOL_TRYIMPORT (0x5a06) → zfs_ioc_pool_tryimport → spa_tryimport
    → ZFS_IOC_POOL_IMPORT (0x5a02) → zfs_ioc_pool_import (module/zfs/zfs_ioctl.c:1857)
       → spa_import → spa_load (vdev tree from labels, metaslab/dsl load)
Rust targets:
  oxidefs-zfs::spa::{tryimport, import, load}
  GUID check in handler (zc_guid must match config, as in C:1879)
```

### 1.2 Pool export (§5.5)
```
C path:
  zpool_do_export → zpool_export_common (lib/libzfs/libzfs_pool.c:2004)
    → ZFS_IOC_POOL_EXPORT (0x5a03) → zfs_ioc_pool_export (module/zfs/zfs_ioctl.c:1894)
    → spa_export (txg flush, label state → exported, namespace free)
Rust targets:
  oxidefs-zfs::spa::export   (force/hardforce from zc_cookie/guid)
```

- `-F` semantics identical to OpenZFS (force/hardforce path).
- tryimport is read-only: probes labels, returns candidate pools, mutates nothing.

**Reference anchors (verified):**
- `lib/libzfs/libzfs_pool.c:2004` — `zpool_export_common`
- `lib/libzfs/libzfs_pool.c:2200` — `zpool_import`
- `module/zfs/zfs_ioctl.c:1857` — `zfs_ioc_pool_import`
- `module/zfs/zfs_ioctl.c:1894` — `zfs_ioc_pool_export`
- `module/zfs/spa.c` — `spa_tryimport` / `spa_import` / `spa_export` / `spa_load`

---

## 2. Checking (green gate)

> **Discovery (2026-09-18) — the "reverse" import needs K8a first.** The gate below
> is split by direction:
> - **OxideFS-imports-OpenZFS** can go green from this phase (K3 `spa_load` reading
>   the on-disk MOS; K8a step 4).
> - **OpenZFS-imports-OxideFS** (the reverse) is **gated on K8a** (`PLAN_K8.md` §2):
>   an OxideFS-created pool carries a HOLE `ub_rootbp` and a custom (non-ZFS) MOS
>   blob, so `zpool import` panics at MOS load (`zio_buf_alloc(0)` → `spl_panic`,
>   `zfs` wedged until reboot) until K8a persists a ZFS MOS. Mark the reverse
>   import **BLOCKED (K8a)** in the harness until `gate3.sh G3_IMPORT=1` is green.

**Gate — K3 is done when ALL of the following hold:**
1. **P05 / P06** (test IDs in `PLAN_integration_test_harness.md`) green **both
   directions** (OpenZFS→OxideFS and reverse) — **the reverse (OpenZFS-imports-OxideFS)
   is satisfied by K8a (`PLAN_K8.md` §2), not by K3's own code; treat it as green
   only once `gate3.sh G3_IMPORT=1` reaches the IMPORTED class:**
   - **P05** pool export: export; device no longer owned; re-export idempotent error parity.
   - **P06** pool import: import (tryimport first); rename import; `-F` on exported.
2. **Acceptance detail (from the operation plans):**
   - **import:** export in backend A → import in backend B (both directions) →
     `status` and dataset I/O work; `-F` semantics identical.
   - **export:** export→import round-trip in both backends; **no data loss (md5)**.
3. Cross-backend ownership: the `swap_backend()` harness helper is safe to use
   (see `PLAN_integration_test_harness.md`) — never swap while a pool is active on
   the other backend.

**Success criteria this phase satisfies:**
- **On-disk parity** — a pool created by one implementation can be imported, read,
  and re-exported by the other, with data verified by checksum. *Direction caveat:*
  the **OxideFS-imports-OpenZFS** direction is this phase; the
  **OpenZFS-imports-OxideFS** direction is satisfied by **K8a** (`PLAN_K8.md` §2),
  which must land before this criterion is fully met.
- **CLI parity** for `import, export`.

**Dependencies (what must be green first):**

| K3 feature | Depends on |
|---|---|
| `spa_export`, `tryimport` (probe-only) | K2 (engine up to `dsl_pool_create`; v2 labels) |
| OxideFS-imports-OpenZFS (`spa_load` reads an on-disk MOS) | K2 **+ K8a step 4** (the ZFS MOS read path) |
| **OpenZFS-imports-OxideFS** (the reverse) | **K8a** (`PLAN_K8.md` §2) — persists a ZFS MOS + sets `ub_rootbp` |

**See also:** `PLAN_integration_test_harness.md` (P05/P06), `PLAN_K2.md`
(pool core it builds on), `PLAN_K8.md` §2 (K8a — MOS persistence, the
prerequisite for the reverse import), `PLAN_K4.md` (datasets next).
