# 25.06 — Kernel Module E2–E5: ZPL/ZVOL data plane, 12 ioc codes, send/recv-to-fd, live-kernel matrix

> **Goal:** complete the Phase-4 in-kernel module so the `/dev/oxidefs`
> surface drives the **real** engine over real `Spa` for the full 43-command
> set — the ZPL + ZVOL data plane (E2/E3), the 12 parked ioc codes
> (implement or C-exact refuse), the send/recv-to-user-fd streaming
> substrate (E4's open leg), and the **E5 final gate**: the full errno
> table parity + lock-order/concurrency stress + the `make matrix` on
> 6.18/6.19/7.x kernels. E0 (compat) + E1 (21 handlers over real `Spa`) are
> ✅; the rest is this doc.
>
> **Retires (95_ register):** **P2.13** (E2 — ZPL data plane + ZIL
> commit/replay over kernel `BlockIo`, `flush` = durable), **P2.14** (E3 —
> ZVOL block I/O, `create_volume` + `volume_read/write`), **P2.15's open
> leg** (send/recv to a user fd — the kernel-fd streaming substrate; the
> `ZFS_IOC_SEND`/`RECV` handlers exist at `dispatch.rs:1934-1935`),
> **P2.16** (E5 — full errno table parity + lock-order/concurrency stress +
> `make matrix` on 6.18/6.19/7.x), **P2.17** (the 12 parked ioc codes),
> and **P2.12's residual** (the 22 non-live handlers of the 43-command set) +
> **P1.14** (the FUSE/CLI legacy shim — the `--mount` control verbs route
> through the mock `SafeDataset` registry; retire the shim and route them
> through the real `Zfs` engine).
>
> **Prereq:** E0 (✅, compat layer + C shim, `oxidefs.ko` builds on
> 6.18.50-1-lts **and** 7.2.4-arch1-2), E1 (✅ substantially — 21 real
> handlers over the real `Spa`, `dispatch.rs:1897-1937`), 25_01 (free-after-
> promote, for the ZPL data plane's destroy path), 25_02 (raw send, for the
> send/recv-to-fd).
>
> **Date:** 2026-12-19.
>
> **Scope decision (resolves the P4.15 contradiction):** the **in-kernel
> POSIX VFS** (`zpl_inode.c` / `zfs_vnops.c` / `zpl_file.c`, the mounted
> superblock) is **out of scope** (95_ P4.15: "a separate, much larger
> effort (or stays on the FUSE path via `ofs mount`)"). The kmod data plane
> (E2/E3) therefore means the **ioctl/control surface** drives the real
> `Zfs`/`Volume` engine over the kernel `BlockIo` backend — the POSIX mount
> stays on the FUSE path via `ofs mount`. E2 = the `ZFS_IOC_*` dataset verbs
> drive the real `Zfs` over kernel `BlockIo`; the in-kernel VFS is not
> ported. This resolves the `25_06 E2` vs `P4.15` contradiction explicitly:
> **E2 in scope (ioctl surface), in-kernel VFS out of scope (25_13 row).**

---

## 1. Current status (verified)

- **E0 ✅** — compat layer + C shim live (`kernel/oxidefs-kmodule/{compat.rs,
  params.c, backend.c}`), `oxidefs.ko` builds green on 6.18.50-1-lts **and**
  7.2.4-arch1-2 (`kernel/build-run.log`, `build-7.2.4-arch1-2.log`).
- **E1 ✅ substantially** — `oxidefs-kmod-adapter/src/dispatch.rs` routes
  **21 real handlers over the real `Spa` engine** (`:1897-1937`: pool
  stats/configs/create/import/export/tryimport/scrub/destroy, dataset
  create/destroy/snapshot/tmp_snapshot/clone/destroy_snaps/list, vdev
  add/remove/attach, set/inherit prop, pool props, **send + recv**). The
  rest of the 43-command set → `-ENOTSUP` (`dispatch.rs:1947` the default
  arm; `:46-48` the "different errno so the K1 gate's 44×`ENOSYS` assertion
  still holds").
- **E4 substantially ✅** — the `ZFS_IOC_SEND`/`ZFS_IOC_RECV` handlers exist
  (`dispatch.rs:1934-1935`, the `open_stream` seam) + `ZFS_IOC_POOL_SCRUB`
  (`:1926`). The **"to a user fd"** kernel-fd streaming substrate is the open
  leg.
- **The 12 parked ioc codes** (✅ confirmed present, `oxidefs-ioctl/src/lib.rs`):
  `PoolScan` (:254), `PoolFreeze` (:255), `PoolUpgrade` (:256),
  `PoolGetHistory` (:257), `VdevDetach` (:278), `VdevSetPath` (:279),
  `VdevSetFru` (:280), `SpaceSnaps` (:293), `ObjsetZplProps` (:298),
  `ObjToStats` (:301), `SendProgress` (:306), `SendSpace` (:307). All →
  `-ENOTSUP` today.
- **Unverified on live kernels** — `tests/userspace-kernel/summary.tsv` is
  **44/44 SKIP** (the K1-era stub record). The E2–E5 work must replace this
  with real `insmod`/run/verify cells.
- **The kernel-heap / nvlist-box / OOM landmines** — `18.05` (nvlist-box
  panic), `18.06` (kernel-heap-in-ioctl), `18.07` (prepinned pool
  allocator), `18.09` (OOM/rmmod stack fixes) — the hard constraints for the
  E2/E3 data plane (a kernel-heap allocation in the ioctl path is the wedge
  to avoid).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| ZPL VFS ops (the E2 ioctl-surface model) | `module/zfs/zfs_vnops.c` — `zfs_vnops` (the `getattr`/`setattr`/`read`/`write`/`readdir`/`create`/`mkdir`/`remove`/`rename`/`link`/`symlink`/`fsync`/`ioctl` ops — the engine surface the kmod drives; the *in-kernel* VFS is out of scope, the ioctl/control surface is in) |
| ZVOL block I/O | `module/zfs/zvol.c` — `zvol_read`/`zvol_write`/`zvol_create`/`zvol_set_volsize` (the `ZFS_IOC_CLONE`/`ZFS_IOC_GET_VOLUME`/the block-read/write surface) |
| ZIL commit/replay (the `flush` = durable) | `module/zfs/zil.c` — `zil_commit`/`zil_restart` (the durability contract the E2 `fsync`/`flush` enforces) |
| send/recv to fd | `module/zfs/dmu_send.c` / `dmu_recv.c` — the `dmu_send`/`dmu_recv` over the user fd (the `ZFS_IOC_SEND`/`RECV` ioctls, the `zfs_ioctl.c` dispatch) |
| ioctl errno table | `module/zfs/zfs_ioctl.c` — the `zfs_ioc_*` dispatch + the errno paths (the `EFAULT` on a bad ptr, :1375/:1443; the `ENOTTY` on a non-ZFS fd; the `ENOSYS`/`ENOTSUP` on a not-yet-supported code) |
| the 12 parked codes | `include/sys/fs/zfs.h` — the `ZFS_IOC_*` codes (the `zpool_scan`/`zpool_freeze`/`zpool_upgrade`/`zpool_history`/`zpool_vdev_detach`/`zpool_vdev_set_path`/`zpool_vdev_set_fru`/`zfs_space_snaps`/`zfs_objset_zpl_props`/`zfs_obj_to_stats`/`zfs_send_progress`/`zfs_send_space`) |

> **The E5 errno oracle:** the C `zfs_ioctl.c` dispatch is the oracle for the
> errno table — a not-yet-supported code returns `ENOTTY`/`ENOSYS`/`ENOTSUP`
> with C's *exact* text (the 25_10 sweep is the exhaustive version; E5 is the
> in-kernel version).

---

## 3. Scope

**In scope:**

1. **E2 — ZPL data plane + ZIL commit/replay over kernel `BlockIo`** — the
   `ZFS_IOC_*` dataset verbs (the `getattr`/`setattr`/`read`/`write`/
   `readdir`/`create`/`mkdir`/`remove`/`rename`/`link`/`symlink`/`fsync`
   surface, the `zfs_vnops.c` ops) drive the real `Zfs` engine over the
   kernel `BlockIo` backend. The `flush` = durable contract (the ZIL
   `fsync` → the LWB flush, 25_04 Step 3's SLOG substrate). **The in-kernel
   POSIX VFS is out of scope** (P4.15 — the ioctl/control surface is in, the
   mounted superblock is not).
2. **E3 — ZVOL block I/O** — `create_volume` + `volume_read/write` (the
   `zvol.c` surface) over the kernel `BlockIo` backend. The userspace
   `Volume::read/write` is ✅ (P2.41); the kmod/losetup block path is the gap.
3. **The 12 parked ioc codes** — a per-code decision table: implement the
   now-existing engine verb, or C-exact refuse (see §4 Step 3).
4. **E4's open leg — send/recv to a user fd** — the kernel-fd streaming
   substrate (the `open_stream` seam, `dispatch.rs:1934-1935`, the
   `ZFS_IOC_SEND`/`RECV` → the user fd).
5. **E5 — the final gate** — the full errno table parity (every ioctl → same
   errno + text as C), the lock-order/concurrency stress (two threads,
   send+recv+scrub interleaved), the `make matrix` on 6.18/6.19/7.x (replace
   the 44/44-SKIP `userspace-kernel` summary with real cells).
6. **P1.14 — the FUSE/CLI legacy-shim wiring** — the `95_` P1.14 note: the
   full FUSE driver owns the real `Zfs` engine by value
   (`oxidefs-fuse/src/full/session.rs:193-216`, dispatch in `full/data2.rs`),
   but the **legacy shim** (`oxidefs-fuse/src/data.rs:95-99`) still resolves
   against the mock `SafeDataset` registry, and `opool … --mount` control
   verbs route through it (`commands/opool/src/common.rs:365-386`) — that
   control-plane shim is the remaining delta. Retire the shim: route the
   `--mount` control verbs through the real `Zfs` engine (the `full/` driver),
   not the mock `SafeDataset` registry.

**Out of scope:**

- The **in-kernel POSIX VFS** (P4.15 — the mounted superblock; the POSIX
  mount stays on the FUSE path via `ofs mount`).
- The **FreeBSD port** (P4.3 — the unverified `72a61f8c` first
  implementation; tracked separately, not in the 25_ series).
- The **kernel event-stream fd** (P4.8 — the `events -f` follow; 25_11's
  decision: the non-follow rows in scope, `-f` parity-refused).

---

## 4. Steps (in order)

### Step 1 — E2: the ZPL data plane over kernel `BlockIo`

- **What:** the `ZFS_IOC_*` dataset verbs (the `zfs_vnops.c` ops:
  `getattr`/`setattr`/`read`/`write`/`readdir`/`create`/`mkdir`/`remove`/
  `rename`/`link`/`symlink`/`fsync`) drive the real `Zfs` engine over the
  kernel `BlockIo` backend. The `13.04` §Part-B mapping table (the
  `getattr`/`statfs`/`readdir`/`open`/`release`/`read`/`write` →
  `Zfs::getattr`/`statfs`/`readdir`/`open`/`release`/`read`/`write`) is the
  model — the kmod handler calls the `Zfs` engine (not the `SafeDataset`
  stub, the `13.04` §373-383 note). The `flush` = durable: the `fsync`/
  `flush` ioctl → the ZIL LWB flush (the 25_04 Step 3 SLOG substrate).
- **Where:** `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the dataset
  verbs — the `ZFS_IOC_*` dataset codes, the existing 21-handler table
  `:1897-1937` extended), `crates/oxidefs-zfs/src/zfsfs/` (the `Zfs`
  engine — the `read`/`write`/`getattr`/`setattr` surface, already
  surface-agnostic over `BlockIo`), `kernel/oxidefs-kmodule/` (the `BlockIo`
  backend — the `FileBlockIo` / the kernel `pread`/`pwrite`/`fdatasync`,
  the `13.04` §Part-A).
- **Kernel-heap constraint (18.06/18.07/18.09):** the E2 data plane must not
  allocate on the kernel heap in the ioctl path (the `18.06` kernel-heap-
  in-ioctl + the `18.07` prepinned pool allocator are the constraints). The
  `Zfs` engine is `no_std` + `alloc`-based — the kmod provides the
  `#[global_allocator]` kmalloc (the `13.04` §Part-A) — the data plane
  allocates from the pool allocator, not the kernel heap.
- **Tests:** an E2 in-kernel data-plane cell (insmod → `ZFS_IOC_*`
  dataset verbs over the real `Zfs` → `read`/`write`/`fsync` → the data is
  durable); a `flush`-durability test (a `write` + `flush` + kill -9 →
  re-import → the data is durable); the `userspace-kernel` cell (replace the
  SKIP with a real run).

### Step 2 — E3: ZVOL block I/O

- **What:** `create_volume` + `volume_read/write` (the `zvol.c` surface)
  over the kernel `BlockIo` backend. The userspace `Volume::read/write` is
  ✅ (P2.41); the kmod block path is the gap. The `ZFS_IOC_*` zvol codes
  (the `zvol_create`/`zvol_read`/`zvol_write`/`zvol_set_volsize`).
- **Where:** `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the zvol
  codes), `crates/oxidefs-zfs/src/zvol/` (the `Volume` engine — the
  `read`/`write` surface, already surface-agnostic over `BlockIo`),
  `kernel/oxidefs-kmodule/` (the `BlockIo` backend).
- **Tests:** an E3 in-kernel zvol cell (insmod → `zvol_create` →
  `volume_read`/`volume_write` → the data is durable); the
  `userspace-kernel` cell.

### Step 3 — the 12 parked ioc codes (per-code decision table)

For each, **implement** the now-existing engine verb (the 21-handler table
has the substrate) or **C-exact refuse** (`ENOTTY`/`ENOSYS`/`ENOTSUP` with
C's text). The decision table:

| Code | Decision | Rationale + C source |
|------|----------|---------------------|
| `PoolScan` | **implement** | the scrub/scan status surface (the `SpaPool::scrub_status` ✅, P1.45/P1.46) — wire the existing verb |
| `PoolFreeze` | **refuse** (`ENOTSUP`) | the `zpool freeze` (the C `zpool_freeze` is a *Klaras/vendor* extension — verify C source; if it's not in stock 2.4.4, refuse with C's text) |
| `PoolUpgrade` | **implement** | the O12 write side is ✅ (`DslPool::feature_enable`, 2026-11-15, `14.16` O12) — wire the CLI→engine routing (25_11's `upgrade` surface) |
| `PoolGetHistory` | **implement** | the `spa_history.c` surface (25_11's `history` surface) — wire the existing verb |
| `VdevDetach` | **implement** | the `vdev detach` surface (P2.24 ✅, the `detach` CLI verb) — wire the existing verb |
| `VdevSetPath` | **implement** | the `vdev set path` surface (the `vdev path` property) — wire the existing verb |
| `VdevSetFru` | **implement** | the `vdev set fru` surface (the `vdev fru` property) — wire the existing verb |
| `SpaceSnaps` | **refuse** (`ENOTSUP`) | the `zfs space-snapshots` (a *libzfs* surface — the `zfs_space` ioctl; verify C source; if it's a vendor extension, refuse with C's text) |
| `ObjsetZplProps` | **implement** | the `zfs_objset_zpl_props` (the objset ZPL props — the `zfs_get/set` property surface, already ✅) — wire the existing verb |
| `ObjToStats` | **implement** | the `zfs_obj_to_stats` (the object → stats surface, the `zfs_iostat` domain, 25_11) — wire the existing verb |
| `SendProgress` | **refuse** (`ENOTSUP`) | the `ZFS_IOC_SEND_PROGRESS` (P4.18 — "stay `NotSupported` unless X04 requires progress"; X04 is ✅, the progress is a *perf* surface — refuse with C's text) |
| `SendSpace` | **refuse** (`ENOTSUP`) | the `ZFS_IOC_SEND_SPACE` (P4.18 — same as `SendProgress`) — refuse with C's text |

- **Where:** `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the 12 codes —
  the default arm `:1947` → the per-code handlers or the C-exact refusal),
  `crates/oxidefs-ioctl/src/lib.rs` (the 12 codes, :254-307 — the codes are
  already defined, the handlers are the gap), the engine verbs (the
  `SpaPool`/`DslPool`/`Volume` surface, already ✅ for the implement cases).
- **Tests:** a per-code cell (each of the 12 → the implemented verb or the
  C-exact refusal, `errno` + text pinned); the `userspace-kernel` cell.

### Step 4 — E4's open leg: send/recv to a user fd

- **What:** the kernel-fd streaming substrate. The `ZFS_IOC_SEND`/`RECV`
  handlers exist (`dispatch.rs:1934-1935`, the `open_stream` seam) — the
  open leg is the **user-fd streaming** (the `dmu_send`/`dmu_recv` over the
  user fd, the `zfs_ioctl.c` dispatch). The 25_02 raw send/recv is the
  substrate (the stream codec + the `dmu_send`/`dmu_recv` drivers are
  surface-agnostic over `BlockIo` — the kmod provides the user-fd
  `BlockIo`).
- **Where:** `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the
  `open_stream` seam — the user-fd streaming), `crates/oxidefs-zfs/src/dmu/
  sendrecv/` (the `dmu_send`/`dmu_recv` — the surface-agnostic drivers,
  25_02's substrate), `kernel/oxidefs-kmodule/` (the user-fd `BlockIo`
  backend — the `pread`/`pwrite`/`fdatasync` over the user fd).
- **Tests:** an E4 in-kernel send/recv cell (insmod → `ZFS_IOC_SEND`/`RECV`
  → the stream is over the user fd → the data is `md5`-identical); the
  `userspace-kernel` cell.

### Step 5 — P1.14: retire the FUSE/CLI legacy shim (route `--mount` control
verbs through the real `Zfs`)

- **What:** the `95_` P1.14 note: the full FUSE driver owns the real `Zfs`
  engine by value (`oxidefs-fuse/src/full/session.rs:193-216`, dispatch in
  `full/data2.rs`, tests `oxidefs-fuse/tests/full_driver.rs`), but the
  **legacy shim** (`oxidefs-fuse/src/data.rs:95-99`) still resolves against
  the mock `SafeDataset` registry, and `opool … --mount` control verbs route
  through it (`commands/opool/src/common.rs:365-386`) — that control-plane
  shim is the remaining delta. Retire the shim: route the `--mount` control
  verbs through the real `Zfs` engine (the `full/` driver), not the mock
  `SafeDataset` registry. The data path is already real (the `full/` driver
  owns the `Zfs`); the control verbs (the `--mount` open/create/destroy/
  get/set) are the gap.
- **Where:** `commands/opool/src/common.rs` (the `:365-386` control-verb
  routing — the shim → the real `Zfs`), `oxidefs-fuse/src/data.rs` (the
  `:95-99` legacy shim — the resolution against the mock `SafeDataset`
  registry → the real `Zfs`), `oxidefs-fuse/src/full/` (the `Zfs` engine
  substrate — the `full/session.rs` + `full/data2.rs`).
- **Tests:** a `--mount` control-verb pin (an `opool … --mount` control verb
  → the real `Zfs` engine, not the mock `SafeDataset` registry); the
  `full_driver.rs` tests (the `oxidefs-fuse` full-driver tests) stay green.

### Step 6 — E5: the final gate (errno table + concurrency + `make matrix`)

- **What:**
  1. **The full errno table parity** — every ioctl → same errno + text as C
     (the C `zfs_ioctl.c` dispatch is the oracle; the 25_10 sweep is the
     userspace version, E5 is the in-kernel version). A table-driven test
     enumerating the 43+ codes × {absent device, non-oxidefs device, oxidefs
     not-yet-implemented} → the C behavior (the `EFAULT` on a bad ptr, the
     `ENOTTY` on a non-ZFS fd, the `ENOSYS`/`ENOTSUP` on a not-yet-supported
     code).
  2. **The lock-order/concurrency stress** — two threads, send+recv+scrub
     interleaved (the `zfs_ioc` dispatch + the `Spa`/`DslPool` lock order).
     The `18.05` nvlist-box panic + the `18.09` OOM/rmmod stack fixes are the
     constraints.
  3. **The `make matrix` on 6.18/6.19/7.x** — replace the 44/44-SKIP
     `userspace-kernel` summary with real `insmod`/run/verify cells on
     6.18.50-1-lts + 7.2.4-arch1-2 (the `13.04` §matrix, the `kernel/
     build-run.log` + `build-7.2.4-arch1-2.log` evidence).
- **Where:** `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the errno table
  + the concurrency), `tests/userspace-kernel/` (the `summary.tsv` — replace
  the SKIP cells with real runs), `kernel/` (the `make matrix` target).
- **Wedge discipline (18.12 + 18_Integrate_..._Lifecycle_Tests):** every
  live-kernel cell is `timeout`-bounded + pre/post dmesg-check + a
  supervised-run protocol. The B→A (oxide→C) direction is the HAZARD leg —
  `--dangerous-ox2z` gated.
- **Tests:** the errno-table cell (the 43+ codes × 3 device-states), the
  concurrency-stress cell (two threads, send+recv+scrub), the `make matrix`
  cell (6.18 + 7.2, real runs).

### Step 7 — no-regression gate

- **What:** the K1 gate (the 43×`ENOSYS` baseline, the K1 skeleton — the
  `13.04` §48 note: the adapter returns `ENOTSUP` for the not-yet-supported
  set, a *different* errno so the K1 gate's 44×`ENOSYS` assertion still
  holds). The `userspace-kernel` cell (the 22-plan's userspace-kernel unit
  tests, `22_PLAN_userspace_kernel_unit_tests.md`). The `cargo test
  --workspace` + the `--features no_std` + `--features zstd` builds.
- **Where:** the full test suite + the `kernel/` build matrix.

---

## 5. Green gate

- **L4:** the E2/E3 in-kernel data-plane cells, the 12-code decision-table
  cells, the E4 send/recv-to-fd cell, the P1.14 `--mount` control-verb pin,
  the E5 errno-table + concurrency + `make matrix` cells — all green
  (replace the 44/44-SKIP `userspace-kernel` summary with real runs).
- **L1:** the in-kernel data plane (the `ZFS_IOC_*` dataset verbs over the
  real `Zfs` + the ZVOL block I/O) — the data is `md5`-identical + durable
  (the `flush` contract).
- **Live-kernel bar (Wedge discipline):** the `make matrix` on 6.18 + 7.2 —
  real `insmod`/run/verify cells, `timeout`-bounded + dmesg-checked + the
  supervised-run protocol. The B→A direction is the HAZARD leg
  (`--dangerous-ox2z` gated).
- **Register closure:** `95_` P2.13 / P2.14 / P2.15 / P2.16 / P2.17 / P2.12's
  residual / P1.14 → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| a kernel-heap allocation in the ioctl path (the `18.06` kernel-heap-in-ioctl wedge) | the `18.06`/`18.07`/`18.09` constraints — the `Zfs` engine is `no_std` + `alloc`-based, the kmod provides the `#[global_allocator]` kmalloc (the `13.04` §Part-A), the data plane allocates from the pool allocator, not the kernel heap (Step 1). |
| a live-kernel wedge (a C kernel oops is a machine wedge) | the Wedge discipline (18.12 + 18_Integrate_..._Lifecycle_Tests) — every live-kernel cell is `timeout`-bounded + pre/post dmesg-check + the supervised-run protocol (Step 6); the B→A direction is `--dangerous-ox2z` gated. |
| the E2 in-kernel data plane drifts from the userspace `Zfs` engine (two implementations of the same surface) | the E2 *reuses* the surface-agnostic `Zfs` engine (the `Zfs` is `no_std` + `BlockIo`-backed — the kmod provides the kernel `BlockIo`, the engine is unchanged) — no second implementation (Step 1). |
| the 12-code decision table is wrong (a "refuse" that C implements, or a "implement" that C refuses) | each code's C source is verified (`zfs_ioctl.c` + the `include/sys/fs/zfs.h` codes) before the decision; the C-exact refusal text is the oracle (Step 3); the 25_10 sweep (the userspace version) is the cross-check. |
| the E5 concurrency stress exposes a lock-order bug (the `18.05` nvlist-box panic) | the `18.05` nvlist-box panic fix is the constraint (the nvlist box is not allocated on the kernel heap in the ioctl path); the concurrency-stress cell (Step 6) pins the lock order. |
| the `make matrix` on 7.2 is a build break (the `miscdevice` vtable reshaped, the `13.04` §231 note) | the `compat::misc` isolates the vtable (the `13.04` §231 note: a per-tree `#[cfg]` branch, a 1-file change, worst case a `compat_7x.rs`); the `build-7.2.4-arch1-2.log` evidence is the regression net (Step 6). |

---

## 7. Cross-references

- `13.04_PLAN_KMOD_ENGINE.md` — the E0–E5 roadmap, the Part-A/Part-B
  mapping, the matrix (the source plan).
- `13.05_PLAN_KMOD_TUNABLES.md` — the tunables (25_07's job; the sysfs
  surface is the E5 `make matrix` substrate).
- `18.05` / `18.06` / `18.07` / `18.09` — the kernel-heap / nvlist-box /
  OOM / rmmod constraints (the hard constraints for the E2/E3 data plane).
- `18.12` + `18_Integrate_OxideFS_Kernel_Module_Into_Lifecycle_Tests.md` —
  the Wedge discipline + the supervised-run protocol.
- `95_MISSING_FEATURES_PRIORITY.md` — P2.12 / P2.13 / P2.14 / P2.15 / P2.16
  / P2.17 (the rows retired here), P4.15 (the in-kernel VFS out-of-scope
  decision), P4.18 (the `SendProgress`/`SendSpace` refusal).
- **25_01** (K5 COW) — the free-after-promote + the COW substrate the E2
  ZPL data plane's destroy path reuses.
- **25_02** (send/recv) — the raw send/recv substrate the E4 send/recv-to-fd
  reuses.
- **25_04** (pool plane) — the SLOG LWB flush (the `flush` = durable
  contract the E2 `fsync` enforces).
- **25_07** (tunables) — the sysfs + the `make matrix` substrate (the E5
  gate).
- **25_10** (hardening) — the userspace errno sweep (the E5 in-kernel errno
  table is the cross-check).
