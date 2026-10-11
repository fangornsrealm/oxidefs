# K2 — Pool core: create / status / destroy

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §4/§5/§7-K2).
> **Prerequisites: K0 (wire/ABI) + K1 (loadable module with `/dev/oxidefs`).**

**Phase goal / scope**
- Port the *minimum* ZFS engine needed to create, read status of, and destroy a
  pool — i.e. the transitive closure down to `dsl_pool_create`. This is a real
  ZFS engine, not a stub: labels, vdev, metaslab, dnode, bptree, zap, sa, arc,
  zio, txg, dmu. `status` reuses K0's read path now backed by a real pool.

---

## 1. Implementation (work items)

### 1.1 Port list (ordered by the functions the MVP pool ops actually need)

**core support (`module/`):**
```
nvpair (nvpair.c, nvlist.c)          → oxidefs-nvpair        (done in K0)
avl (avl.c), refcount.c, range_tree  → oxidefs-zfs::util     (K2)
abd.c, zio.c, zio_checksum.c         → oxidefs-zfs::io       (K2)
zfs_chksum.c (fletcher4 + sha256)    → oxidefs-zfs::chksum   (K2)
zio_compress.c + lz4.c (default)     → oxidefs-zfs::compress (K2)
arc.c (MVP: simple page-cache variant)→ oxidefs-zfs::arc     (K2)
sa.c/sa_impl.c                       → oxidefs-zfs::sa       (K2)
bptree.c, btree.c, bplist.c          → oxidefs-zfs::bptree   (K2)
dnode.c, dnode_sync.c, dbuf.c,
dmu.c, dmu_tx.c, dmu_zfetch.c,
dmu_objset.c                         → oxidefs-zfs::dmu      (K2)
zap.c, zap_impl.c, zap_leaf.c, zap_micro.c → oxidefs-zfs::zap (K2)
```

**pool / vdev:**
```
spa.c/spa_impl.h (spa_create:7072, spa_get_stats, spa_destroy,
spa_label_state_txg…)                → oxidefs-zfs::spa      (K2)
vdev.c, vdev_disk.c, vdev_mirror.c,
vdev_root.c, vdev_label.c            → oxidefs-zfs::vdev     (K2)
metaslab.c (+impl)                   → oxidefs-zfs::metaslab (K2)
txg.c                                → oxidefs-zfs::txg      (K2)
dsl_pool.c (dsl_pool_create)         → oxidefs-zfs::dsl      (K2)
```

### 1.2 Operations

**Pool create (§5.1)**
```
C path:
  zpool_do_create (cmd/zpool/zpool_main.c:1989)
    → zpool_create (lib/libzfs/libzfs_pool.c:1596)
       (zpool_vdev_parse builds config nvlist; zpool_open)
    → ioctl ZFS_IOC_POOL_CREATE (0x5a00)
    → zfs_ioc_pool_create (module/zfs/zfs_ioctl.c:1755)
    → spa_create (module/zfs/spa.c:7072)
       → vdev create: vdev_disk.c / vdev_mirror.c, vdev_label.c (v2 labels)
       → metaslab.c, dsl_pool.c (dsl_pool_create), dmu_objset.c
       → dmu_tx.c commit, zio.c write pipeline, zfs_chksum.c (fletcher4),
         zio_compress.c (lz4 default), zfs_log history (dsl_pool.c)
Rust targets:
  oxidefs-user::pool::create   # arg parsing → config nvlist (mirror vdevs,
                               #   ashift, features, altroot)
  oxidefs-kmodule::ioc::pool_create  # = zfs_ioc_pool_create (nvlist in/out)
  oxidefs-zfs::spa::{create,add,activate,prop_validate}
  oxidefs-zfs::vdev::{disk,mirror,root,label}
  oxidefs-zfs::{metaslab,dnode,bptree,zap,sa,arc,zio,txg,dmu,dsl::pool::create}
```

**Pool status / list (§5.2)** — reuses the K0 read client, now over a real pool:
```
C path:
  zpool_do_status → zpool_open (libzfs_pool.c:1437)
    → ZFS_IOC_POOL_STATS (0x5a05) → zfs_ioc_pool_stats (zfs_ioctl.c:1933)
       → spa_get_stats → config nvlist (ZPOOL_CONFIG_*, vdev ZPOOL_VDEV_*)
    → ZFS_IOC_POOL_CONFIGS (0x5a04) → zfs_ioc_pool_configs → spa_all_configs
Rust targets:
  oxidefs-zfs::spa::get_stats  (identical nvlist keys/values)
  oxidefs-user::status         # formatting must replicate zpool_util.c print logic
```

**Pool destroy (§5.3)**
```
C path:
  zpool_do_destroy → zpool_destroy (libzfs_pool.c:1782)
    → ZFS_IOC_POOL_DESTROY (0x5a01) → zfs_ioc_pool_destroy (zfs_ioctl.c:1847)
    → spa_destroy → dsl_destroy.c (dsl_pool_destroy_impl),
       vdev_label.c (vdev_clear_label), dsl_deadlist.c
Rust targets:
  oxidefs-zfs::spa::destroy
  oxidefs-zfs::dsl::destroy::pool_destroy
  oxidefs-zfs::vdev::label::clear
  Recursive semantics (-R check) in oxidefs-user (refuse if datasets remain
  unless -f — identical to libzfs).
```

### 1.3 Explicitly out of scope (return `ENOSYS`/`ENOTSUP`, same error text as OpenZFS)
Encryption (`dsl_crypt.c`), dedup (`ddt_*`), quotas/project (inherit `refquota`
fields only), bootfs, NFS/SMB, fuacl/sacl, channel programs, redaction, events,
history-log *display* (store history minimally for `zpool status` consistency;
`zpool history` is stretch).

---

## 2. Checking (green gate)

**Gate — K2 is done when ALL of the following hold:**
1. **P01 / P03 / P04** (test IDs in `PLAN_integration_test_harness.md`) green for OxideFS:
   - **P01** pool create (single): create on loop0; `status` shows ONLINE, capacity within tolerance.
   - **P03** pool status: `status`, `status -v`, `list`; normalized output matches golden.
   - **P04** pool destroy: refuse non-empty without `-f`; accept `-f`; labels cleared.
2. **Structural label comparison** vs. an OpenZFS-created pool (§9 item 3 — detail in
   `PLAN_binary_compatibility.md`) is green: a Python script parses both label sets
   (v2, 4 labels × 256 KiB) and asserts field-for-field equality after masking the
   per-pool identifiers (pool/top/vdev GUIDs), the vdev path, and txg-dependent
   counters.
3. **Interop (gate-3, `make parity-interop`, `gate3.sh`):** the green bar is a
   **safe, kernel-free byte-for-byte compare** — the K2 SPA engine and the C
   oracle each create a pool of the **same name + size** (the compare requires
   identical names: `config.name` is a plain string and is not masked), and
   `label_compare.py` asserts the label sets are structurally equal modulo the
   per-pool masks (the prior "invalid label" refusal was closed 2026-09-18 by
   the per-region `vp_zbt` eck fix) — **DISCOVERED**, i.e. the label regions are
   byte-compatible and C-readable.  `--compare-rootbp` + `mos_dump.py` pin the
   *only* structural diff to `ub_rootbp`: C persists a real MOS meta block, K2's
   is a HOLE (no on-disk MOS; K2 keeps it in memory).  The compare touches no
   kernel module, so it cannot wedge.  The C ONLINE import (`zpool import
   <pool>` → `zpool status` ONLINE) is the full one-directional binary-compat
   target — **opt-in, reboot-expected** (`G3_IMPORT=1`): as of 2026-09-18 *both*
   list and by-name imports panic the kernel at MOS load on a K2 pool
   (`zio_buf_alloc(0)` → `spl_panic`, D-state, `zfs` module wedged until reboot)
   — the earlier "list mode is a safe userland scan" assumption was
   **disproved**.  Closing the gap (persist a ZFS-format MOS) is the open
   **K8-scope** item, tracked in `PLAN_K8.md`.

   > **Resolved (K8a, 2026-10):** the gap above is closed — K8a (P0.6) persists
   > a ZFS-format MOS (NON-HOLE `ub_rootbp`), so C `zpool import` of an
   > OxideFS pool reaches ONLINE (B→A interop green). The A→B half (OxideFS
   > writes a C-origin pool) is the separate **K9 G3** (`42_PLAN_K9.md` §3.7).
4. **Acceptance detail (from the operation plans):**
   - create: `opool create tank /dev/loopX` succeeds; dataset `tank` (ZPL) present.
   - status: normalized `status -v` diff (uuid/path/serial masked) is empty between
     backends for the same pool.
   - destroy: after destroy, labels cleared (OpenZFS `zpool import` cannot find it);
     `opool destroy -f` on empty pool behaves identically.

**Success criteria this phase satisfies:**
- **On-disk parity** — a pool created by one implementation can be imported, read,
  and (after K3) re-exported by the other, with data verified by checksum.
- **CLI parity** for `create, status, destroy`.

**See also:** `PLAN_integration_test_harness.md` (P01/P03/P04),
`PLAN_binary_compatibility.md` (label structural compare),
`PLAN_K3.md` (import/export/tryimport).
