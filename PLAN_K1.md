# K1 — Kernel module skeleton

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7/K1 + §4 kernel glue).
> **Prerequisite: K0 green** (correct `ZFS_IOC_*`, `zfs_cmd_t`, nvlist codec, userspace client).

**Phase goal / scope**
- Stand up the in-kernel Rust module (`oxidefs-kmodule`): a working char device
  `/dev/oxidefs`, a `zfs_ioc_vec`-style dispatch table, correct secpolicy and errno
  semantics — with **every MVP handler returning `ENOSYS`** for now. The point is
  a correct, loadable ABI surface; the real engine lands in K2+.
- No pool/dataset data work yet.

---

## 1. Implementation (work items)

**`oxidefs-kmodule` (in-kernel Rust):**
- Requires kernel 6.x `CONFIG_RUST`. This host is a 6.18 Gentoo tree — **verify
  `CONFIG_RUST=y` first**; if off, use the fallback plan (§3 below).
- Character device `/dev/oxidefs` (major via `cdev`, minor fixed).
- `zfs_ioc_vec`-style dispatch — a mirror of the C dispatch table
  (`module/zfs/zfs_ioctl.c:7891` `zfs_ioc_vec[]`; `:8001–8284` the
  `zfs_ioc_register*` table that maps `ZFS_IOC_*` → handler).
- **secpolicy = `CAP_SYS_ADMIN`** (matches `zfs_secpolicy_*`).
- **All MVP handlers return `ENOSYS`** with correct errno semantics (this is the
  correctness probe — see gate).
- `module_param` set for MVP tunables.
- `insmod`/`rmmod` clean.
- kmsg logging via `oxidefs-kernel::log`.

**OS-abstraction extensions (`oxidefs-kernel`):** fd I/O (write to user fd for
send), block I/O, char-device helpers, in-kernel alloc — the subset needed to
expose the char device.

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:7891` — `zfs_ioc_vec[]` dispatch table
- `module/zfs/zfs_ioctl.c:8001–8284` — `ZFS_IOC_*` → handler registration table
- `module/zfs/zfs_ioctl.c` — `zfs_secpolicy_*` (CAP_SYS_ADMIN)
- `include/sys/fs/zfs.h:1613–1715` — canonical `ZFS_IOC_*` enum (44 MVP codes)

**Dependency rule:** `kmodule → zfs + core + nvpair + kernel`.

---

## 2. Checking (green gate)

**Gate — K1 is done when ALL of the following hold:**
1. `insmod oxidefs.ko` succeeds; `/dev/oxidefs` is present.
2. `opool status` against an OpenZFS pool **still works via `/dev/zfs`** (K0 path
   unaffected by loading the new module).
3. **Dispatch-table correctness:** `opool status --dev /dev/oxidefs` returns an
   `ENOSYS`-mapped error **identically for all 44 MVP codes**. Every handler must
   be reached and produce the expected errno — proving the `ZFS_IOC_*` → handler
   map is correct and no code is missing/mis-routed.

**ioctl code-table cross-check** (binary-compat method, detail in
`PLAN_binary_compatibility.md` item 5): the K1 gate exercises **every** MVP code
against the OpenZFS kernel via the OxideFS client and asserts the *expected*
handler ran (e.g. `POOL_SCRUB` starts a scrub, `CLONE` requires a snap) — proving
no constant collides with the wrong handler. This is the runtime complement to the
K0 static golden-offset test.

**Success criteria this phase contributes:**
- **Wire parity** in both directions: an OxideFS-issued ioctl now also reaches a
  real kernel module (`/dev/oxidefs`) with the right errno semantics.

---

## 3. Risk & fallback (must decide before starting K1)

| Risk | Impact | Mitigation |
|------|--------|------------|
| In-kernel Rust unavailable on host kernel (`CONFIG_RUST` off) | K1 blocked | Verify `CONFIG_RUST` on the 6.18 Gentoo tree first. **Fallback A:** build the `no_std` format core as a shared library and drive it from a **thin C kmod shim** (same code, C FFI surface). **Fallback B** (documented deviation): MVP data-path via `oxidefs-fuse` with `ofs mount` auto-selecting FUSE; ioctl surface still provided by a C shim. |

**Pre-work (do this before any K1 coding):** verify `CONFIG_RUST` in the running
kernel tree and choose the kmodule build path (in-kernel Rust vs. C shim fallback).

**See also:** `PLAN_binary_compatibility.md` (ioctl code-table test),
`PLAN_integration_test_harness.md` (harness design).
