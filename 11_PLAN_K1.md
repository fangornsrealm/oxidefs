# K1 — Kernel module skeleton

> **Status: ✅ GREEN (2026-09-09)** — all three gate conditions pass;
> re-run any time with `make gate-k1` (`tests/kernel/gate_k1.sh`).
>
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
  `CONFIG_RUST=y` first**; if off, use the fallback plan (§3 below). ✅ verified on.
- Character device `/dev/oxidefs` (major via `cdev`, minor fixed).
  *(Implemented as a **misc device** — 6.18 has no Rust `cdev` API; identical
  `ioctl` semantics. Documented deviation, see §4.)*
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

**Gate script (all three conditions, root-required, re-execs under sudo):**

```sh
make gate-k1          # = bash tests/kernel/gate_k1.sh
```

* Verifies the module is built and `opool` exists (building `opool` if needed).
* Gate 1: `insmod` + `/dev/oxidefs` present (restores the module to the state it
  was found in).
* Gate 2: `opool status` via `/dev/zfs` exits 0 (pool `tank` ONLINE on this host).
* Gate 3: `opool status --dev /dev/oxidefs` — asserts **44/44** rows report
  `errno 38` (`ENOSYS`).

**Verified results (2026-09-09, kernel 6.18.50-1-lts):** all three gates PASS.
Additional errno-precedence probes (python `fcntl.ioctl`): non-root registered
code → `EPERM`; non-root unregistered `0x5a1d` → `ENOTTY` (dispatch precedes
secpolicy); root unregistered → `ENOTTY`; root out-of-range `0x1234` → `ENOTTY`;
`enforce_secpolicy=0` bypass: non-root registered code → `ENOSYS`. Load/unload
kmsg clean; `cargo build --workspace` zero-warning; `cargo test --workspace`
all green (incl. new `oxidefs-kernel` `fdio`/`cdev`/`blockio` suites, 82 tests).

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

---

## 4. Implementation notes (environment + 6.18 Rust gotchas)

Build environment (this host): kernel `6.18.50-1-lts` (Arch lts), only
`/lib/modules/6.18.50-2-lts/build` present. Workspace toolchain rustc 1.96.1
(rustup) is **not** the kernel build toolchain.

- **Distro rustc required (E0514).** The build tree's pre-built `rmeta` artifacts
  were compiled with the Arch rust package; rustc's E0514 metadata check compares
  the *full* version string including the packager suffix. Build with
  `RUSTC=/usr/bin/rustc` (already the default in `kernel/oxidefs-kmodule/Makefile`).
- **Cached patched tree.** `make -C kernel prep` copies the `-2-lts` tree to
  `kernel/build-6.18.50-1-lts/` and rewrites `kernel.release` +
  `utsrelease.h` so module vermagic matches the running kernel
  (`6.18.50-1-lts SMP preempt mod_unload`). Never point `KDIR` at the system
tree.
- **Kbuild composition.** Out-of-tree, `CONFIG_*` symbols are empty and there is
  no single-object `.rs` rule, so: `obj-m += oxidefs.o` +
  `oxidefs-y := oxidefs_main.o params.o`; the build-tree pattern rule
  `$(obj)/%.o: $(obj)/%.rs` does the Rust compile (see `Kbuild`).
- **`module_param` via C shim + `module_param_named`.** The 6.18 `module!` macro
  has no param support, so `params.c` defines the params. `module_param` exposes
  the *C variable name* as the user-facing param name — `module_param_named`
  keeps the `oxidefs_*` C prefix (for the Rust `extern` binding) while exposing
  clean names (`log_level`, `enforce_secpolicy`). Getting this wrong makes the
  param silently "unknown … ignored" (bypass test fails mysteriously).
- **`ENOSYS` is not in `kernel::error::code`** in 6.18 (absent from the
  `declare_err!` list). Use `Error::from_errno(-38)` (no public const path).
- **`#[pin_data]` + `Drop` / no `exit` hook.** `#[pin_data]` structs may not
  implement `Drop` (E0119 `MustNotImplDrop`), and 6.18 `InPlaceModule` has only
  an `init` hook (no `exit`). Workaround: a plain `UnloadLog` field with its own
  `Drop` impl — dropped when the module struct drops.
- **`try_pin_init!` syntax:** the inner struct's closing brace must **not** be
  followed by a trailing comma before the outer `}` (macro matches
  `($t:ident { $($fields:tt)* })`).
- **`-D unsafe-op-in-unsafe-fn`** is on in the kernel build: every unsafe op
  inside an `unsafe fn` body needs an explicit `unsafe {}` block (E0133).
- **`capable()`** (secpolicy) comes from a C shim (`params.c`), bound via
  `extern "C"` — not exposed by the 6.18 Rust API.
- **Misc-device vs `cdev` deviation.** 6.18 has no Rust `cdev`/`char_device`
  API; the misc-device API is the idiomatic in-kernel Rust char device and is
  `ioctl`-identical. `/dev/oxidefs` lands at `10,261` mode `0600 root:root`
  (secpolicy-`EPERM` probes need `chmod 666` or root to reach the ioctl).
- **44 variants / 43 codes.** `VdevGetProp` and `VdevGetProps` both map to
  `0x5a55`, so the dispatch table registers 43 unique codes for 44 `IocCmd`
  variants; the K1 gate still probes all 44.

**`oxidefs-kernel` OS-abstraction extensions (this phase):** `fdio` (`FdIo`
trait + in-memory `MemFdIo` test backend), `cdev` (const `IocDispatchTable` /
`ioc_vecnum` / `name_check` — the kernel module's dispatch logic, std-tested
against the K1 137-slot/43-registered semantics), `blockio` (`BlockIo` trait +
`FileBlockIo` std backend). All trait implementors must be `Send + Sync`
(object-safe `dyn` use), so test backends use `std::sync::Mutex`, never
`RefCell` (`!Send + !Sync`).
