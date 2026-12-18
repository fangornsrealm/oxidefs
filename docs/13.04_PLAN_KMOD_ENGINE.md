# 44 — Generalize oxidefs-kmod (6.18 / 6.19 / 7.x) + port the oxidefs-fuse engine into it

> **Status: ⬜ DRAFT.** One part of the split MVP-parity plan.
> **Prerequisite: K1 green** (`20_PLAN_K1.md`) — the loadable `/dev/oxidefs`
> skeleton with the 43-slot `zfs_ioc_vec`-style dispatch, secpolicy, and errno
> semantics (every MVP handler currently returns `ENOSYS`).
>
> **Two goals, two parts:**
>
> - **Part A** — make `oxidefs-kmodule` *compile and load* on Linux **6.18,
>   6.19, and the 7.x series** (not just the single 6.18.50-1-lts tree it
>   targets today), without forking the module per version.
> - **Part B** — port the **engine that is working in `oxidefs-server`** into
>   `oxidefs-kmodule`, so the `/dev/oxidefs` control plane and data plane
>   drive the *real* ZFS engine (`oxidefs-zfs`) instead of returning `ENOSYS`.
>
> The C reference for both the ioctl surface and the data path is the OpenZFS
> module under `module/` (this checkout: `module/zfs/`, `module/os/linux/zfs/`).

---

## 0. Current state (what exists today)

Verified against the tree.

| Component | File(s) | State |
|---|---|---|
| In-kernel Rust module (K1 skeleton) | `oxidefs/kernel/oxidefs-kmodule/oxidefs_main.rs` | Loadable misc device `/dev/oxidefs`; 137-slot sparse `IOC_TABLE` (43 registered MVP codes); errno precedence (range → `ENOTTY`, unregistered → `ENOTTY`, `zc_name` → `EFAULT`/`EINVAL`, secpolicy → `EPERM`); **every handler → `ENOSYS`** |
| C shim (params + secpolicy) | `oxidefs/kernel/oxidefs-kmodule/params.c` | `module_param_named` for `log_level` / `enforce_secpolicy`; `extern "C"` `capable()` for the `CAP_SYS_ADMIN` check |
| Kbuild / Makefiles | `oxidefs/kernel/oxidefs-kmodule/{Kbuild,Makefile}`, `oxidefs/kernel/Makefile` | `obj-m += oxidefs.o` + `oxidefs-y := oxidefs_main.o params.o`; `prep` patches a *cached* `-2-lts` tree to `6.18.50-1-lts`; `RUSTC=/usr/bin/rustc` (distro, for E0514) |
| OS abstraction (no_std) | `oxidefs/crates/oxidefs-kernel/src/{blockio,cdev,fdio,sync,mem,log,time,features,backend}.rs` | Traits defined + `std` test backends; **no kernel backends yet** |
| Real ZFS engine (no_std, Send+Sync) | `oxidefs/crates/oxidefs-zfs/src/{io,spa,vdev,metaslab,dmu,zap,sa,arc,txg,dsl,zil,zfsfs,zvol}.rs` | Layers 1–9 complete + `no_std` feature + unit tests |
| FUSE front-end (the "working engine" surface) | `oxidefs/crates/oxidefs-server/src/{context,control,engine,spa_engine}.rs` + `oxidefs/crates/oxidefs-fuse/src/data.rs` | Control plane (`dispatch_control`), data plane (`DataReply`), pool/registry bridge (`engine.rs`/`spa_engine.rs`) — all **`std`** (JSON wire, `std::fs` registries, `std::sync`) |
| Data model (control-plane shadow) | `oxidefs/crates/oxidefs-core`, `oxidefs/crates/oxidefs-safe` | `Pool`/`Vdev`/`Dataset` + `SafePool`/`SafeVdev`/`SafeDataset`; `serde_json` payloads |
| Wire / nvlist codec (K0) | `oxidefs/crates/oxidefs-ioctl`, `oxidefs/crates/oxidefs-nvpair` | `IocCmd`, `ZFS_IOC_*`, `zfs_cmd_t` (13744 B), nvlist encode/decode — **already `no_std`-able** |

**Key observation that shapes the whole plan.** The userspace front-end has *two*
distinct layers:

1. **The real engine** = `oxidefs-zfs` (`Spa` / `DslPool` / `Zfs` / `Volume`
   over ZIO/DMU/ZAP/ARC/ZIL/DSL). It is already `no_std`-clean, `Send + Sync`,
   and talks to the OS only through the `oxidefs-kernel` traits
   (`BlockIo`, `sync::{Arc, Mutex}`, `time::TimeSource`, `log`, `mem`).
   → **Reuse, do not rewrite.**
2. **The front-end glue** = `oxidefs-server::{context,control,engine,spa_engine}`
   (plus the `oxidefs-fuse` `data` shim).
   It maps ioctls / FUSE ops onto the engine (and onto the `oxidefs-safe`
   shadow model) but does so with `std` (`std::fs` registry JSON files,
   `serde_json`, `std::sync::Mutex`, `std::collections::HashMap`, `std::env`).
   → **Re-implement this thin adapter in in-kernel Rust.** The adapter is the
   port; the engine is the asset it drives.

A third layer, the `oxidefs-safe` `SafePool`/`SafeDataset` in-memory model, is a
FUSE-only *shadow* of the real engine's on-disk state. It is **not** ported —
the engine's persisted state is the source of truth (see §2.0).

---

## 1. Part A — kernel-version generalization (6.18 / 6.19 / 7.x)

### 1.1 Version-coupling audit

Every place the module touches the world is either (a) version-stable,
(b) version-sensitive Rust `kernel`-crate API, or (c) version-sensitive C
symbol / build-system detail. The table is the contract: **the module body
(`oxidefs_main.rs`) must contain only (a); all (b) is pushed into a
single `compat` module; all (c) into the C shim + Makefiles.**

| # | Concern | Used today | Sensitivity | Disposition |
|---|---|---|---|---|
| A1 | Misc-device registration + vtable | `kernel::miscdevice::{MiscDevice, MiscDeviceOptions, MiscDeviceRegistration}`; `MiscDevice::open -> Result<Pin<KBox<Self>>>`, `::ioctl` | **High** — the `miscdevice` API and the `MiscDevice` vtable signatures have changed across 6.18→6.19→7.x (option struct → `(name, flags)`; `open`/`ioctl` arg/return types shifted) | Isolate behind `compat::misc::register()` / `compat::misc::ops`; `oxidefs_main.rs` calls only the stable wrapper |
| A2 | User-space access | `kernel::uaccess::UserSlice`; `UserSlice::new(UserPtr::from_addr(arg), N).reader().read()?` | **High** — `UserSlice::new` infallible→`Result`, reader/`read::<T>()` signatures changed; `UserPtr::from_addr` present only in some trees | Isolate behind `compat::uaccess::read_bytes(dst, user, len)`, `::write_bytes(user, src, len)`; returns `Result<(), Error>` |
| A3 | C-string literals | `kernel::c_str!("oxidefs")` | **Medium** — `c_str!` was replaced by `kernel::CStr` constants in later trees | `compat::cstr::NAME: &'static CStr` (built via the version-appropriate constructor) |
| A4 | Kernel error / errno | `kernel::error::code::{EINVAL, ENOTTY, EPERM}`; `Error::from_errno(-38)` (ENOSYS) | **Low–Medium** — `error::code` is largely stable; ENOSYS has no const in 6.18 (absent from `declare_err!`) | Keep `error::code` direct; keep `Error::from_errno(-38)` in one `compat::err::enosys()` helper |
| A5 | Pinned heap box | `KBox::try_pin_init(try_pin_init!{…}, GFP_KERNEL)` | **Medium** — `try_pin_init!` + `KBox::try_pin_init` is the 6.18 form; later trees moved to `PinInit`/`KBox::try_new` | `compat::alloc::pin_box(init, gfp)` wrapper |
| A6 | GFP flags | `GFP_KERNEL` via `prelude` | **Low** | Re-export from `compat::alloc` |
| A7 | `#[pin_data]` / `PinInit` / `InPlaceModule` / `try_pin_init!` | module struct + init | **Low** — stable through 7.x | Keep in module body |
| A8 | `ARef<Device>` | `kernel::sync::aref::ARef` | **Low** — stable | Keep in module body |
| A9 | `module_param*` | C (`params.c`) | **Low** — stable C API | Keep in C shim |
| A10 | `capable()` secpolicy | C (`params.c`, `extern "C"`) | **Low–Medium** — `capable()` symbol is stable but the header/declaration moved; `CAP_SYS_ADMIN` value (21) stable | Keep in C shim; guard the include path per version |
| A11 | `.rs` build rule | `Kbuild`: `obj-m += oxidefs.o` + `oxidefs-y := oxidefs_main.o params.o` (relies on the tree's `$(obj)/%.o: $(obj)/%.rs` rule in `scripts/Makefile.build`) | **Low** — the Rust pattern rule has existed since ~6.1 and is present in 6.18/6.19/7.x | Keep; but see A12 for the external-crate linkage path |
| A12 | **External `no_std` crate linkage** (Part B) | none yet | **High** — linking `oxidefs-zfs` + `sha2`/`aes-gcm`/`lz4_flex`/`hmac`/`hkdf`/`log`/`spin` into the module requires the kernel's out-of-tree Rust build (`rust/` dir + `Cargo.toml` + vendored deps) | Introduce the `rust/` build directory (see §2.1) |
| A13 | Toolchain match (E0514) | `RUSTC=/usr/bin/rustc` (distro) | **High** — rustc's E0514 metadata check compares the *full* version string (incl. packager suffix) against the pre-built `rmeta`; the rustc **must** be the one that built the kernel tree's `rmeta` | Detect + enforce in the Makefile (§1.3) |
| A14 | vermagic (`kernel.release`) | `prep` rewrites `kernel.release` + `utsrelease.h` to `6.18.50-1-lts` (hardcoded) | **Medium** — must equal the *running* kernel's release | Generalize `prep` to read `uname -r` (§1.2) |

### 1.2 Build-system generalization (`oxidefs/kernel/Makefile` + `oxidefs-kmodule/Makefile`)

The current `Makefile` hardcodes `SRC_TREE=/lib/modules/6.18.50-2-lts/build`,
`CACHE=build-6.18.50-1-lts`, and `RELEASE=6.18.50-1-lts`. Generalize to:

1. **Auto-detect the running kernel** (`RUN_REL := $(shell uname -r)`) and the
   build tree (`KDIR ?= /lib/modules/$(RUN_REL)/build`). The patched-tree
   `prep` step still runs (some trees ship a mismatched `kernel.release`), but
   it now rewrites `kernel.release` / `utsrelease.h` to `$(RUN_REL)` instead of
   a literal, and caches under `build-$(RUN_REL)`.
2. **Version detection.** Parse `KERNEL_VERSION(a,b,c)` from
   `$(KDIR)/include/linux/version.h` and export `KVER_MAJOR` / `KVER_MINOR` as
   make variables. Feed them to both compilers:
   - C shim: `KBUILD_CFLAGS += -DKMOD_KVER_MAJOR=$(KVER_MAJOR) -DKMOD_KVER_MINOR=$(KVER_MINOR)`
   - Rust: append `--cfg kmod_kver_major="$(KVER_MAJOR)" --cfg kmod_kver_minor="$(KVER_MINOR)"` to the module's `RUSTFLAGS` (the kernel's Rust rule honors `RUSTFLAGS` / `KBUILD_RUSTFLAGS`).
   This is what lets `compat.rs` use `#[cfg(kmod_kver_major = "7")]`-style gates.
3. **Rust-API surface selection.** With `KVER_MAJOR`/`KVER_MINOR` available, the
   Kbuild can also select between `compat_618.rs` / `compat_619.rs` /
   `compat_7x.rs` source files if a wholesale API difference ever makes a
   shared file impractical (last resort; prefer `#[cfg]` in one file first).
4. **External-crate build dir.** See §2.1 — the Kbuild must include the
   `rust/` directory's `Makefile` so the engine + vendored deps are built as
   `no_std` rlibs and linked into `oxidefs.o`.
5. **Multi-tree matrix target.** Add `make matrix` that iterates
   `/lib/modules/*/build`, and for each tree runs `prep` + `make modules` into
   `build-<rel>/`, reporting per-tree success/failure. This is the standing
   CI gate for "compiles for 6.18, 6.19, 7.x."

### 1.3 Toolchain / E0514 / vermagic

The dominant "won't compile on a new kernel" failure is **not** a Rust API
change — it's E0514: rustc refuses to use a `rmeta` (the kernel's pre-built
`no_std` stdlib, `rust/libs/std/*.rmeta`) that was produced by a *different*
rustc version string. The rule:

> **The rustc that compiles the module (and every vendored external crate)
> must be the same version *and* packager suffix as the rustc that built the
> kernel tree's `rmeta`.**

Concretely:

- On the target host, use the **distro's system rustc** (the one that built
  the packaged kernel), not a `rustup` toolchain. Detect it: read the rustc
  version embedded in `$(KDIR)/rust/libs/std/core.rmeta` (or build a trivial
  `no_std` probe against the tree and observe which `/usr/bin/rustc` succeeds).
- Enforce in the Makefile: `RUSTC ?= $(shell $(call detect_kernel_rustc,$(KDIR)))`,
  and **fail fast** with a clear message if the resolved `rustc --version`
  does not string-match the `rmeta`'s producer.
- `cargo` (when building the `rust/` dir, §2.1) must inherit the same rustc:
  set `RUSTC=$(RUSTC)` (cargo honors the `RUSTC` env var) or `rustup override`
  the dir. Vendored external crates are compiled by the *same* rustc, so they
  stay E0514-consistent with the kernel `rmeta`.
- vermagic: covered by §1.2 item 2 (rewrite `kernel.release` / `utsrelease.h`
  to `uname -r`).

### 1.4 The `compat` layer (the actual isolation mechanism)

**In Rust** — a single module, `oxidefs-kmodule/compat.rs` (or a `compat/`
dir with `mod.rs`), that is the *only* place the volatile `kernel`-crate APIs
are named. Sketch (illustrative; exact bodies are per-version `#[cfg]`):

```rust
// oxidefs-kmodule/compat.rs  (illustrative)
use kernel::{prelude::*, error::Error};

/// A1 — misc device. `oxidefs_main.rs` never names `MiscDevice*` directly.
pub mod misc {
    pub trait DeviceOps {
        fn open(&self) -> Result<()>;
        fn ioctl(&self, cmd: u32, arg: usize) -> Result<isize>;
    }
    pub fn register(name: &'static str, ops: impl DeviceOps + 'static) -> Result<()>;
}

/// A2 — user<->kernel copies. `oxidefs_main.rs` calls these only.
pub mod uaccess {
    pub fn read_bytes(dst: &mut [u8], user: usize) -> Result<(), Error>;
    pub fn write_bytes(user: usize, src: &[u8]) -> Result<(), Error>;
}

/// A3 — C-string literal, version-independent.
pub mod cstr {
    pub fn module_name() -> &'static str; // resolves to the right CStr internally
}

/// A4 — errno helpers (ENOSYS has no stable const).
pub mod err { pub fn enosys() -> Error; }

/// A5/A6 — pinned heap allocation.
pub mod alloc { pub const fn gfp_kernel() -> u32; }
```

Under each function, the version branches, e.g. for `uaccess::read_bytes`:

```rust
pub fn read_bytes(dst: &mut [u8], user: usize) -> Result<(), Error> {
    #[cfg(kmod_kver_major = "7")]
    { /* 7.x UserSlice::new(...) -> Result; .reader().read() */ }
    #[cfg(all(kmod_kver_major = "6", kmod_kver_minor = "18"))]
    { /* 6.18 UserSlice::new(UserPtr::from_addr(..), n).reader().read()? */ }
    #[cfg(kmod_kver_minor = "19")]
    { /* 6.19 form */ }
}
```

`oxidefs_main.rs` keeps the K1 structure (module, `IOC_TABLE`, `dispatch`) but
its `open`/`ioctl`/`copy`/`c_str` calls all route through `compat::*`. The
`dispatch` logic and errno precedence (range → `ENOTTY` → `EFAULT` → `EINVAL`
→ `EPERM` → handler) are **version-independent** and stay as-is.

**In C** — grow `params.c` into `compat.c` (same file, new section) so every
version-sensitive C call is in one place: `module_param_named` (stable),
`capable()` (include path guarded by `KMOD_KVER_*`), and — when Part B needs it
— the block-device / VFS open+I/O entry points (a small `extern "C"` surface the
Rust `BlockIo` backend calls). The Rust `extern "C"` block in
`oxidefs_main.rs` already binds `oxidefs_log_level` / `oxidefs_enforce_secpolicy`
/ `capable`; it gains a few more bindings as the backends land.

### 1.5 Testing matrix (6.18 / 6.19 / 7.x)

| Tree | Build | Load probe | Notes |
|---|---|---|---|
| 6.18 (current, 6.18.50-1-lts / 6.18.43-gentoo) | `make matrix` row 1 | `insmod` + `ls /dev/oxidefs` + K1 gate (43×`ENOSYS`) | baseline, already green |
| 6.19 | `make matrix` row 2 | same K1 gate | exercises the `miscdevice` / `UserSlice` / `c_str` 6.19 branches |
| 7.x (first available) | `make matrix` row 3 | same K1 gate | exercises the 7.x branches; highest churn risk |

Per tree the assertions are identical to the K1 gate (re-run
`tests/kernel/gate_k1.sh` against that tree's built `.ko`): module loads,
`/dev/oxidefs` present, and **all 44 `IocCmd` variants** return the expected
errno (`ENOSYS` in K1, real results once Part B lands). The matrix is the
definition of "compiles at least for 6.18, 6.19, and 7.x."

### 1.6 Gate A (Part A complete)

1. `make matrix` is **green on all three** trees (6.18, 6.19, 7.x): each tree
   builds `oxidefs.ko` and the K1 gate (load + 44-variant errno probe) passes.
2. `oxidefs_main.rs` contains **no** direct reference to any (b)-class API —
   a grep gate: `! grep -nE 'MiscDevice|UserSlice|c_str!|UserPtr' oxidefs_main.rs`.
3. E0514 is enforced: building with a deliberately mismatched rustc **fails fast**
   with the diagnostic, not a cryptic `rmeta` error.

### 1.7 Risks (Part A)

| Risk | Impact | Mitigation |
|---|---|---|
| `miscdevice` vtable reshaped again in a future 7.x patch | build breaks on one tree | `compat::misc` isolates it; a per-tree `#[cfg]` branch is a 1-file change; worst case a `compat_7x.rs` selected by the Kbuild |
| `UserSlice` reader/`read::<T>()` signature churn | `EFAULT`/copy path breaks | all user copies behind `compat::uaccess`; test with the K0 python `fcntl.ioctl` probe set (range/unregistered/`EFAULT` cases) |
| E0514 toolchain mismatch on a new distro/kernel | "won't compile" that is really a toolchain issue | §1.3 detection + fail-fast; document "kernel + rustc must be same-distro" prominently |
| `capable()` include path / symbol drift | secpolicy check fails to link | C shim owns it; guard includes by `KMOD_KVER_*`; verify symbol in each tree's `System.map`/`Module.symvers` in the matrix |
| 7.x is very new / in-kernel Rust API moving fast | branch gap | the matrix is the early-warning net; the `compat` layer keeps churn to one file per API family |

---

## 2. Part B — port the oxidefs-fuse engine into oxidefs-kmodule

### 2.0 Reuse vs. port (the decision that bounds the work)

| Layer | Crate / files | Action | Why |
|---|---|---|---|
| Real ZFS engine (L1–9) | `oxidefs-zfs` (`io`, `spa`, `vdev`, `metaslab`, `dmu`, `zap`, `sa`, `arc`, `txg`, `dsl`, `zil`, `zfsfs`, `zvol`) | **Reuse as-is** (link under `no_std`) | Already `no_std`-clean, `Send + Sync`, OS-abstracted behind `oxidefs-kernel`. This *is* the engine that "works in oxidefs-server" for real device I/O (`engine.rs`/`spa_engine.rs` drive it) |
| Wire + nvlist | `oxidefs-ioctl` (`IocCmd`, `ZFS_IOC_*`), `oxidefs-nvpair` (nvlist codec) | **Reuse as-is** (link under `no_std`) | K0 already produced the `zfs_cmd_t` (13744 B) + nvlist encode/decode; the kmod needs exactly this for in/out |
| Front-end adapter | `oxidefs-server::{context,control,engine,spa_engine}` (+ `oxidefs-fuse::data`) | **Re-implement in in-kernel Rust** | This is the ioctl/FUSE→engine mapping; it is `std`-bound and must be rebuilt against kernel primitives |
| Control-plane shadow model | `oxidefs-core` (types), `oxidefs-safe` (`SafePool`/`SafeVdev`/`SafeDataset`) | **Do not port** | A lossy in-memory shadow of engine state; the engine's persisted state is authoritative. Porting it would fork the truth. Where FUSE `control.rs` mutates a `SafePool`, the kmod calls the equivalent **engine** op |
| POSIX VFS (zpl_inode / zfs_vnops / zpl_file / …) | C: `module/os/linux/zfs/{zpl_*,zfs_vnops*,zfs_dir}.c` | **Out of scope (MVP)** | A full in-kernel VFS is a separate, far larger effort; the kmod MVP serves the data path over the char device (byte-offset `read`/`write`) via `oxidefs-zfs::zfsfs::Zfs`, not a mounted superblock |

**The port, in one sentence:** *link the real engine, and write a thin in-kernel
Rust adapter that maps the `zfs_cmd_t`/nvlist ioctls (control plane) and the
byte-offset file ops (data plane) onto `oxidefs-zfs`'s `Spa`/`DslPool`/`Zfs`/
`Volume`, with kernel `BlockIo`/`sync`/`time`/`log` backends.*

### 2.1 Linkage: getting `oxidefs-zfs` (and its `no_std` deps) into the module  ⚠️ biggest risk

`oxidefs-zfs` has external `no_std`-compatible dependencies (per its
`Cargo.toml`): `oxidefs-core`, `oxidefs-kernel`, `oxidefs-safe`,
`oxidefs-nvpair`, `oxidefs-zstd` (a pure-Rust `no_std`+`alloc` port), `log`,
`sha2`, `lz4_flex`, `aes`, `aes-gcm`, `hmac`, `hkdf`. To link these into the
kernel module we use the **kernel's out-of-tree Rust build mechanism** (the same
one the kernel uses for its own Rust drivers and for out-of-tree modules like
`xchg`):

1. Add `oxidefs-kmodule/rust/` containing:
   - `Cargo.toml` — a `no_std` crate whose `lib` is the module entry
     (`oxidefs_main.rs` becomes `src/lib.rs` or a `#[no_mangle] pub extern "C"`
     re-export), with **path dependencies** to the workspace engine crates
     (`oxidefs-zfs`, `oxidefs-core`, `oxidefs-nvpair`, `oxidefs-kernel`, …) and
     **vendored** (no network) `sha2`/`aes`/`aes-gcm`/`hmac`/`hkdf`/`lz4_flex`/
     `log`/`spin`. All of these are `no_std`-clean with the right feature flags
     (`std` off).
   - `Makefile` — the `rust/` build recipe the kernel's `scripts/Makefile.build`
     includes; it runs `cargo build` (honoring `RUSTC` from §1.3) in a target
     dir and emits the rlib/object the Kbuild links.
   - `src/` — the module's Rust sources (moved from the flat `.rs` layout).
2. The Kbuild links the produced engine rlibs into `oxidefs.o` alongside
   `params.o`/`compat.o`.
3. **E0514 discipline** (§1.3) applies to the *entire* dependency closure, not
   just the module: the vendored crates are compiled by the same distro rustc.

**Fallbacks** (if the `rust/`+cargo path proves too fragile on a given tree):

- **(b) Vendor-and-flatten.** Copy the engine source into the module dir and
  compile it flat; replace the crypto/compression external crates with the
  kernel's crypto API (via C shim) or pure-Rust ports (`oxidefs-zstd` is already
  such a port; do the same for the checksum path via `sha2`→pure port). More
  work, but removes the cargo linkage dependency.
- **(c) C FFI shim.** Build the engine as a `staticlib` (it's `no_std` +
  `Send + Sync`) and call it from a thin C kmod (the K1 Fallback A in
  `20_PLAN_K1.md`). Same code, C front door.

Primary path is **(a)** — it is what Phase 4 (`00_PLAN_Workspace.md` §4.1)
already envisioned and it keeps a single source of truth for the engine.

### 2.2 OS backends (`oxidefs-kernel`) — the last missing half

The traits exist; the **kernel backends** do not. Implement each as a
`no_std` impl selected by the kernel build (these are where the C shim from
§1.4 is called):

| Trait (`oxidefs-kernel/src`) | Kernel backend (in-kernel Rust / C shim) | Notes |
|---|---|---|
| `blockio::BlockIo` | `BlockIoBlockdev` (real block device: open `/dev/loopX`,`/dev/sdX`; `read`/`write`/`flush`) **and/or** `BlockIoFile` (regular file image: VFS `vfs_read`/`vfs_write` on a `struct file`) | Mirrors C `vdev_disk.c` (`blkdev_issue_*`) and `vdev_file.c` (`vdev_file_open`→`generic_file_*_iter`). `flush` = `blkdev_issue_flush` / `vfs_fsync`. Must be `Send + Sync` (object-safe `dyn`) |
| `sync::{Arc, Mutex, Waiter}` | keep the existing `spin`-based `no_std` impl (pure Rust, works in kernel) — **or** a `kernel::lock::spin_lock` + kernel `Arc` back end | `spin` is `no_std`/kernel-safe and lowest-risk; the ZIL/txg commit path only needs `Arc`/`Mutex`/`Waiter` |
| `time::TimeSource` | `ktime_get_coarse_real_ts64` / `ktime_get_real_ts64` via C shim; plus a `Fixed` source for deterministic tests (the FUSE engine already uses `FIXED_NOW`) | Engine takes `now` as a param, so caller chooses; real ops use the kernel clock |
| `log::KernelLogger` | `kernel::pr_{err,warn,info,debug}!` (already exercised by `oxlog!` in K1) | honor the `log_level` module param |
| `mem::MemAllocator` | the kernel's global allocator (provided to in-kernel Rust; `no_std` + `alloc`) | `alloc` for name/block buffers, as the engine already assumes |
| `fdio::FdIo` | `vfs_write`/`vfs_read` to a user fd (C shim) | for `send`/`receive` streaming to a caller fd |
| `features::KernelFeatures` | probe `CONFIG_*` / `LINUX_VERSION_CODE` at build | gates optional paths (e.g. `zstd`) |

All backends stay `Send + Sync` (the invariant in `oxidefs-kernel/src/lib.rs`).

### 2.3 Wire: extend K0/K1 copy-in/out to the full `zfs_cmd_t` + nvlist

K1 reads only the `zc_name` prefix (256 B). Part B extends `dispatch` to the
C `zfsdev_ioctl` shape (`module/os/linux/zfs/zfs_ioctl_os.c:zfsdev_ioctl`):

1. `compat::uaccess::read_bytes` the **full `zfs_cmd_t`** (13744 B) → `EFAULT`
   on bad ptr. (Replaces K1's 256-B read; keeps the same errno precedence.)
2. Decode the input nvlist from `zc_nvlist_src` / `zc_nvlist_src_size` with
   `oxidefs-nvpair` (K0 codec). Guard `zc_nvlist_src_size` against the
   `zfs_max_nvlist_src_size` cap (C `zfsdev_ioctl_common` does this; return
   `EINVAL` on an insane size).
3. Run `name_check` on `zc_name` (K1 already does; reuse `oxidefs-kernel::cdev::name_check`).
4. secpolicy `CAP_SYS_ADMIN` (K1 already does, via `capable()`).
5. Call the adapter (control or data plane, §2.4/§2.5) — it reads the
   engine-specific nvlist keys and calls the engine.
6. Encode the reply nvlist into `zc_nvlist_dst` (size in `zc_nvlist_dst_size`),
   set `zc_name` (e.g. the resolved dataset), `zc_objset_id`, and the error
   code; `compat::uaccess::write_bytes` the full `zfs_cmd_t` back → `EFAULT`.

This is a strict superset of K1's behavior, so the K1 gate (44-variant errno
probe) still passes and the new handlers light up behind it.

### 2.4 Control plane (port `control.rs::dispatch_control` → in-kernel handlers)

`oxidefs-server/src/control.rs` is the map of `IocCmd` → action. The kmod
re-implements **the same set** (the 43 registered MVP codes in the K1
`IOC_TABLE`) as in-kernel Rust functions `ioc_pool_create`, `ioc_pool_destroy`,
…, each:

- decodes the engine-relevant nvlist keys (via `oxidefs-nvpair`),
- resolves the target pool/dataset in the in-kernel `OxidefsContext` (§2.6),
- calls the **engine** (not a `SafePool` shadow):
  - pool create/open/destroy → `oxidefs_zfs::spa::Spa::{create,import,destroy}`
    (the real label/vdev/metaslab/dsl_pool path — `PLAN_K2` port list),
  - dataset create/destroy/snapshot/clone/promote/hold/release →
    `oxidefs_zfs::dsl::*` (+ `zfsfs` for ZPL datasets),
  - stats/configs/props → `Spa`/`DslPool` getters,
  - send/receive → `oxidefs-zfs` send/receive (see §2.9 E4; MVP may return the
    OpenZFS error text for not-yet-supported, matching `control.rs`),
- encodes the reply nvlist (§2.3).

The C anchor for the handler semantics is the `zfs_ioc_*` set in
`module/zfs/zfs_ioctl.c` (e.g. `zfs_ioc_pool_create`, `zfs_ioc_create`,
`zfs_ioc_snapshot`, `zfs_ioc_clone`, `zfs_ioc_pool_stats`); the registration /
secpolicy / `namecheck` per code is the `zfs_ioctl_register*` table
(`module/zfs/zfs_ioctl.c:7891`+ and the `zfs_ioctl_init` block). The K1
`IOC_TABLE` already fixed the 43-code MVP set; the kmod grows each slot from a
name to a handler pointer (the K1 doc's "In K2+ the entry grows into a handler
function pointer").

**Explicitly returns the OpenZFS error text for not-yet-supported** (same as
`control.rs`): `ObjsetZplProps`, `ObjToStats`, `SendProgress`, `SendSpace`,
`PoolScan`, `PoolFreeze`, `PoolUpgrade`, `PoolGetHistory`, `VdevDetach`,
`VdevSetPath`, `VdevSetFru`, `SpaceSnaps` — these keep `ENOTTY`/`ENOSYS`/
`ENOTSUP` exactly as today until a phase lands them.

### 2.5 Data plane (port `data.rs` + `engine.rs`/`spa_engine.rs` → `Zfs`/`Volume`)

The FUSE `data.rs` is a *stub* (maps FUSE files→datasets, "does not store file
bodies"); the **real** data path is `oxidefs-zfs::zfsfs::Zfs` (used by
`engine.rs` tests like `zpl_ops_survive_crash_and_replay`) and
`oxidefs-zfs::Volume`. The kmod wires the data-plane ops **directly to the real
engine** (a *better* port than the FUSE stub):

| Data op | FUSE (`oxidefs-fuse`) | kmod target (real engine) |
|---|---|---|
| `getattr`/`statfs` | `data.rs` stub → `SafeDataset` | `Zfs::getattr(zoid)` / `Zfs::statfs()` → encode to the stat/`statfs` wire |
| `open`/`create`/`release` | `data.rs` open-file table | `OxidefsContext` open-file table (fh → dataset + offset); `create` = `Zfs::create` |
| `read`/`write` | `data.rs` (stub, no bodies) | `Zfs::read(zoid, off, len)` / `Zfs::write(...)` (ZIL-committed) |
| `mkdir`/`rmdir`/`unlink`/`rename` | `data.rs` | `Zfs::{mkdir,rmdir,unlink,rename}` |
| volume r/w | `engine.rs` `volume_read`/`volume_write` | `Volume::read`/`Volume::write` |
| pool/dataset lifecycle | `engine.rs` `Pool::{create,open,destroy,create_dataset,…}` + `spa_engine.rs` `Spa` | the §2.4 control-plane handlers (same engine) |

The **registry** discipline from `engine.rs`/`spa_engine.rs` (pool name → vdev
file under `$OFS_ROOT`, a `pools.json` map, a `<root>/fs/<name>.vdev` per ZPL
dataset) is replaced, in-kernel, by the OpenZFS model: pool identity lives on
the **vdev labels** (re-import via `Spa::import`, exactly like `zpool import`),
and the in-kernel `OxidefsContext` keeps the live pool→dataset handle table.
No `std::fs` registry file is needed in-kernel; persistence is the engine's
on-disk state. (This is a deliberate, documented divergence from the FUSE
`$OFS_ROOT`/JSON layout — the FUSE layout exists so a *userspace* process can
find files; in-kernel the VFS is available instead, and the labels are the
source of truth.)

### 2.6 Concurrency & locking model

`oxidefs-server/src/context.rs` documents the lock hierarchy: `pools` →
`open_files`. The in-kernel `OxidefsContext` mirrors it, but with the
**engine's own locking** as the inner authority:

- `OxidefsContext` (module-static, held by the misc device) holds:
  - `pools: Mutex<HashMap<String, Arc<PoolHandle>>>` — use a `no_std` map (the
    kernel's `btreemap`, or a small internal `BTreeMap`/linked list), `Arc` from
    `oxidefs-kernel::sync`, `Mutex` from `oxidefs-kernel::sync` (spin-based).
  - `open_files: Mutex<HashMap<u64, OpenFile>>`.
  - counters: `inflight` / `total_errors` atomics (as in `context.rs`).
- `PoolHandle` wraps the engine `Spa`/`DslPool` under a **per-pool `Mutex`**;
  dataset ops take the per-dataset lock (the engine mutation methods are
  `&mut self`, so a single owner lock serializes them — this mirrors the C
  `zfsvfs`/`dsl_pool` lock and the ZIL's per-dataset commit).
- **Lock order (do not invert):** `OxidefsContext::pools` → `PoolHandle` →
  dataset. Document it; the FUSE code already does, and the kernel path must
  or it deadlocks under parallel ioctls.
- Engine `Send` (documented in `zfsfs/fs.rs`: "the engine is `Send` (the
  front-end shares it via `Arc + Mutex`)") is exactly this: share via `Arc`,
  mutate under `Mutex`.

### 2.7 Txg / time determinism

The engine takes `txg: Txg` and `now: u64` as parameters (see
`oxidefs-server/src/engine.rs` `FIXED_NOW`, `Txg::MINIMUM`). In-kernel:
- real ops → `txg` = the pool's committed-txg sequence (increment per commit),
  `now` = `TimeSource` kernel clock (§2.2);
- tests → `FIXED_NOW` + `Txg::MINIMUM` for reproducibility (identical to the
  FUSE unit tests).
No engine change: the caller supplies both, exactly as today.

### 2.8 Error mapping

`oxidefs-fuse/src/lib.rs` already defines `fuse_errno` / `errno_from_result`
(the `oxidefs_core::Error` → negative-errno table). Reuse that **mapping table**
verbatim in the kmod adapter so kernel errno semantics match the FUSE path
(which is what the K0 client + golden tests already assert). Add the
`BlockIoError` → engine-error mapping (`oxidefs-kernel::blockio` already
documents it: `Misaligned`/`OutOfRange` are bugs, `ReadOnly` a constraint,
`Io`/`Fatal` a vdev I/O failure).

### 2.9 Phases (work items + gates)

**E0 — backends + linkage (enabler).**
| # | Job | Done when |
|---|---|---|
| E0.1 | `rust/` build dir (`Cargo.toml` + `Makefile` + vendored `no_std` deps); engine + deps compile into the module | `make modules` links `oxidefs-zfs` + `sha2`/`aes-gcm`/`lz4_flex`/… with no E0514 |
| E0.2 | `oxidefs-kernel` kernel backends: `BlockIo` (blockdev + file), `sync` (spin), `time`, `log`, `mem`, `fdio` | each trait has a `no_std` impl; a host `no_std` test + a blockdev round-trip (write 4 KiB to a loop, read back, `md5` equal) |
| E0.3 | `compat` layer from §1.4 in place; `oxidefs_main.rs` fully routed through it | Gate A still green on 6.18/6.19/7.x |

> **Status (2026-10):** E0.1 partially done — the `oxidefs-core` closure
> (`alloc` + `serde_core` + `serde` + `libc` shim + host `serde_derive`) builds
> to kernel rlibs and links into `oxidefs.ko` on 6.18.50-1-lts **and**
> 7.2.4-arch1-2 (`make all` green; E0.1 probe runs at module init). Remaining
> E0.1 scope: the full `oxidefs-zfs` closure (`sha2`/`aes-gcm`/`lz4_flex`/…).
> Full record + build-system findings: §5. E0.2/E0.3 pending.

**E1 — control plane over the real engine.**
| # | Job | Done when |
|---|---|---|
| E1.1 | `OxidefsContext` (pools + open-files + counters) + `no_std` map | unit tests (registry add/get/remove, unique fh, counters) pass under `no_std` |
| E1.2 | full `zfs_cmd_t` + nvlist in/out (§2.3) | a python `fcntl.ioctl` probe round-trips a `POOL_STATS` reply nvlist |
| E1.3 | `ioc_pool_create/open/destroy` + `ioc_pool_stats/configs` over `Spa` | **P01/P03/P04** (the `PLAN_K2` pool gates) green *through `/dev/oxidefs`* |
| E1.4 | dataset `create/destroy/snapshot/clone/promote/hold/release` over `dsl` | dataset lifecycle golden tests green via the kmod |

**E2 — ZPL data plane.**
| # | Job | Done when |
|---|---|---|
| E2.1 | `open/create/read/write/mkdir/rmdir/unlink/rename/getattr/statfs` → `Zfs` | a file written via the kmod is read back byte-identical and survives `rmmod`+reload (ZIL replay) |
| E2.2 | ZIL commit/replay wired to the kernel `BlockIo` (`flush` = durable) | `zpl_ops_survive_crash_and_replay` equivalent green in-kernel |

**E3 — volumes (ZVOL).**
| # | Job | Done when |
|---|---|---|
| E3.1 | `create_volume` + `volume_read`/`volume_write` → `Volume` | `volume_write_read_roundtrip_survives_reopen` equivalent green in-kernel |

**E4 — send/receive + scrub (stretch).**
| # | Job | Done when |
|---|---|---|
| E4.1 | `send`/`receive` streaming to/from a user fd (`fdio`) | a `send` stream is `recv`-able by the other engine and data verified by checksum |
| E4.2 | `pool_scrub` over the real vdev DAG | corrupt one leg → scrub → data recovered (mirrors `PLAN_K2` §4C) |

**E5 — hardening.**
| # | Job | Done when |
|---|---|---|
| E5.1 | full errno table parity with `fuse_errno` (assert the mapping) | 0 unexpected errnos across the 44 codes |
| E5.2 | lock-order + concurrency stress (parallel ioctls) | no deadlock/panic under the stress harness |
| E5.3 | `make matrix` green on 6.18/6.19/7.x with the **real engine** loaded | all K1 + K2 gates pass per tree |

### 2.10 Out of scope (MVP) — call it out

- **In-kernel POSIX VFS** (`zpl_inode.c`, `zfs_vnops.c`, `zpl_file.c`, …): a
  mounted superblock. The kmod MVP serves the data path over the char device
  (byte offsets) via `Zfs`; a mounted filesystem is a separate, much larger
  effort (or stays on the FUSE path via `ofs mount`).
- Encryption (`dsl_crypt`), dedup (`ddt_*`), quotas/project, channel programs,
  redaction, events, `zpool history` display — return the OpenZFS error text
  (as `control.rs` does today).

### 2.11 Risks (Part B)

| Risk | Impact | Mitigation |
|---|---|---|
| Linking the engine + external `no_std` crates (E0.1) is fragile on some trees | Part B blocked on linkage | primary = `rust/`+cargo (§2.1); fallback (b) vendor-and-flatten or (c) C FFI; all three keep the *same* engine source |
| `BlockIo` blockdev/file backend hits a kernel-version I/O API change | data path breaks on one tree | backend is in `oxidefs-kernel` (one impl to change); C shim owns the version-sensitive syscalls; matrix catches it |
| Lock-order bug under parallel ioctls | deadlock / D-state | fixed, documented hierarchy (§2.6); stress harness in E5.2; the engine's `&mut self` mutation already serializes per-dataset |
| ZIL durability in-kernel (flush before ack) | crash loses last op | `BlockIo::flush` = `blkdev_issue_flush`/`vfs_fsync`; assert in E2.2; mirror C `zil_commit` ordering |
| `SafePool` shadow vs engine truth drift | inconsistent state | §2.0: do not port the shadow; engine is the source of truth; where FUSE mutated a `SafePool`, kmod calls the engine op |
| `no_std` map/collections not in an old tree | build break | use the `spin`-based + a small internal `BTreeMap`; or the kernel `btreemap` when present (gate by `features`) |

---

## 3. Verification matrix (end-to-end, per tree)

Run on each of 6.18 / 6.19 / 7.x:

```
make matrix                                    # build the module on every tree
sudo insmod kernel/oxidefs-kmodule/oxidefs.ko  # (per selected tree)
ls /dev/oxidefs
# K1 gate (reused): 44 IocCmd variants -> expected errno
bash tests/kernel/gate_k1.sh
# K2 gates (Part B E1): pool create/status/destroy through /dev/oxidefs
#   P01 / P03 / P04  (PLAN_K2)
# E2: file write/read round-trip + survive reload (ZIL replay)
# E3: volume write/read round-trip + survive reload
# binary-compat: label_compare.py vs an OpenZFS-created pool (PLAN_binary_compatibility)
sudo rmmod oxidefs
```

The bar for "done": **the same `opool`/`ofs` CLI output (and the same on-disk
labels) whether the request is served by the FUSE path or by the in-kernel
module, on all three kernel series** — i.e. wire parity + binary parity in both
directions, which is the project's standing success criterion.

---

## 4. References (verified in-tree)

**Module + build (Part A targets):**
- `oxidefs/kernel/oxidefs-kmodule/oxidefs_main.rs` — K1 module (the thing generalized)
- `oxidefs/kernel/oxidefs-kmodule/params.c` — C shim (grows into `compat.c`)
- `oxidefs/kernel/oxidefs-kmodule/{Kbuild,Makefile}`, `oxidefs/kernel/Makefile`
- `oxidefs/crates/oxidefs-kernel/src/{lib,blockio,cdev,fdio,sync,mem,log,time,features,backend}.rs`

**Engine + front-end (Part B targets):**
- `oxidefs/crates/oxidefs-zfs/src/{io,spa,vdev,metaslab,dmu,zap,sa,arc,txg,dsl,zil,zfsfs,zvol}` — real engine (reused)
- `oxidefs/crates/oxidefs-server/src/{context,control,engine,spa_engine,lib}.rs` (+ `oxidefs/crates/oxidefs-fuse/src/{data,protocol,lib}.rs`) — front-end to port
- `oxidefs/crates/oxidefs-ioctl`, `oxidefs/crates/oxidefs-nvpair` — wire + nvlist (reused)
- `oxidefs/crates/oxidefs-core`, `oxidefs/crates/oxidefs-safe` — data model (control-plane shadow; not ported)

**C reference (behavior to mirror):**
- `module/zfs/zfs_ioctl.c` — `zfs_ioc_vec[]` (:7891), `zfs_ioctl_register*` /
  `zfs_ioctl_init` (the `ZFS_IOC_*`→handler table), `zfsdev_ioctl_common`
  (:8590, errno precedence + `namecheck` + secpolicy + nvlist cap), `zfs_ioc_*`
  handlers
- `module/os/linux/zfs/zfs_ioctl_os.c` — `zfsdev_open` / `zfsdev_ioctl`
  (`ddi_copyin` → `zfsdev_ioctl_common` → `ddi_copyout`), `zfs_max_nvlist_src_size_os`
- `module/zfs/vdev_file.c` — `vdev_file_open` (file-backed vdev I/O model)
- `module/os/linux/zfs/vdev_disk.c` — block-device vdev I/O model
- `include/sys/fs/zfs.h` — canonical `ZFS_IOC_*` enum + `zfs_cmd_t` (K0)

**Plans:**
- `20_PLAN_K1.md` (prerequisite; errno semantics, build gotchas, fallbacks)
- `PLAN_K2.md` (engine port list: L1–9, P01/P03/P04 gates, label parity)
- `00_PLAN_Workspace.md` §4 (the kernel-module phase; `rust/`+`cargo-kbuild`/`xchg`
  linkage approach; `make -C kernel` exit gate)
- `PLAN_binary_compatibility.md` (label/ABI compare method)

**Environment facts (this host):**
- Running kernel `6.18.43-gentoo-dist-bin`; build tree
  `/lib/modules/6.18.43-gentoo-dist-bin/build`; system rustc `1.95.0`
  (`/usr/bin/rustc`) vs rustup `1.96.1` — E0514 requires the **distro** rustc

---

## 5. Session record — E0.1 (engine linkage), 2026-10

**Goal:** compile the real OxideFS `no_std` engine crate (`oxidefs-core` + its
dependency closure) as kernel rlibs against two kernel trees (**6.18.50-1-lts**
and **7.2.4-arch1-2**), wire `oxidefs_core` into the module, and link it at
module-init time on both.

**Outcome:** `make all` GREEN on both trees (`oxidefs.ko` built; the 6.18
`.oxidefs_main.o.cmd` shows `--cfg kmod_kver_major="6"`,
`--cfg kmod_kver_minor="18"`, `--extern oxidefs_core=…` on the actual rustc
line). `oxidefs_main.rs` module init runs the E0.1 probe
(`oxidefs_core::Error::NotFound.to_errno()` logged at load). Workspace: 32 test
binaries, 0 failures.

### 5.1 Kept sources (tracked) + build layout

- `kernel/oxidefs-kmodule/rust/build-libs.sh` — idempotent orchestrator, per-tree
  output into `rust/oxlibs-<tree>/` (git-ignored): host `serde_derive` (offline
  cargo, `RUSTC` pinned) → `liballoc` (rust-src) → vendored patched
  `serde_core` → `serde` wrapper (two `private.rs` variants) → `libc` shim →
  `oxidefs-core` (`feature = "no_std"`) → smoke-test crate that loads the full
  rlib chain (errno round-trip, `DatasetStats` Debug/Display, `zfs_nicenum`).
- `kernel/oxidefs-kmodule/rust/shims/libc/lib.rs` — 32 `errno` constants.
- `kernel/oxidefs-kmodule/rust/vendor/{serde,serde_core}/` — vendored, `serde_core`
  patched (§5.3).
- Module wiring: `kmodule/Makefile` `oxlibs` target + `all: oxlibs` passing
  `RUSTFLAGS_MODULE='$(RUSTFLAGS) $(OX_ENGINE_RUSTFLAGS)'` (`--extern
  oxidefs_core/alloc/serde/libc` + the two `-L` paths); `kernel/Makefile`
  `KMOD_RUSTFLAGS` with string-valued cfgs (§5.4).
- **Dropped in cleanup** (re-derive from the `build-libs.sh` pattern when needed):
  the `kmalloc`/`kfree` `#[global_allocator]` probe (`_alloc_probe.rs`) — Part B
  proper still needs a real allocator (§5.6).

### 5.2 Engine-crate facts + source patches

Kernel `core` is built with `no_fp_fmt_parse`: **no `f32`/`f64`
`Display`/`Debug`** (integers fine; `f64::to_bits` **is** core-available). Consequences:

| Patch | What | Why |
|---|---|---|
| `vendor/serde_core/src/ser/fmt.rs` | `serialize_f32`/`serialize_f64` in the `Display`-based serializer now return `Err(fmt::Error)` | the generic `Display::fmt` path is unavailable for floats; the same error the other un-renderable methods (bytes/none/some/unit) already report |
| `vendor/serde_core/src/de/mod.rs` | `Display for WithDecimalPoint` (float error message) renders the IEEE-754 bits hex via `to_bits()` (`{:#018x}`) | `f64` `Display` absent; `u64` `Display` is available, so the offending value stays identifiable |
| `crates/oxidefs-core/src/dataset.rs` | `DatasetStats`: `#[cfg_attr(not(feature = "no_std"), derive(Debug))]` + manual `no_std` `Debug` (`compression_ratio_bits`); both `Display` impls cfg-split (std: `{:.2}` ratio; no_std: `ratio_bits={:#x}`) | float `Debug`/`Display` absent in kernel `core` |
| `crates/oxidefs-core/src/format.rs` | `nicenum()` cfg-split: std float block + `no_std` block; integer tail extracted into testable `nicenum_int_tail()` (round-half-even matching `core`'s float formatting; finite decimal expansion — power-of-two divisor — zero-padded fractions; precision selection `digits(int_part) + 1 + prec ≤ 4`); regression test `no_std_int_tail_matches_float_rendering` (ties `x.5`, carry 9.999K→10.0K, zero-padding 7.00M, sweep below 2^53) | `zfs_nicenum` renders f64 via `Display`; kernel `core` can't — the integer path is provably equivalent to the float path |

Two real bugs found while pinning the integer path: **tie-break parity must
check the kept digit (`base*scale + frac`), not `frac` alone** (case 1023.5K→1024K),
and the **zero-pad flag** in the format spec (`{0:01$}`, not `{0:1$}`). (Later
during the sweep: the sweep vector `base + base/2*s/10` both overflows `u64`
in debug builds for large `e`,`s` — fixed with `u128` intermediates — and can
land on an even multiple of the unit — those vectors are skipped, the case
already being pinned by the `even_multiples` test.)

### 5.3 `libc` shim decision

`oxidefs-core::error::from_errno`/`to_errno` do `use libc::*;` **ungated by
`no_std`** → 32 errno constants required. The real `libc` crate **cannot** build
for this target: rustc 1.98 rejects manual `--cfg unix`/`target_os`/`target_env`/`target_family`,
and a modified `target.json` breaks `core` linkage. Solution: a **shim crate
compiled with `--crate-name libc`** (`rust/shims/libc/lib.rs`), 32 constants as
plain `i32` (Linux values, must stay in sync with `<asm/errno.h>`).
Initially-missing `EINVAL`/`EISDIR` were the real cause of the "mystery" E0425
errors + spurious "unused variable" match arms.

### 5.4 Build-system findings (do not re-derive)

| Finding | Rule |
|---|---|
| The `RUSTFLAGS` env var is **cargo-only — rustc never reads it** | The kernel user-override for module Rust flags is **`RUSTFLAGS_MODULE`** (kernel: `modkern_rustflags = $(KBUILD_RUSTFLAGS_MODULE) $(RUSTFLAGS_MODULE)`). The earlier `RUSTFLAGS` env plumbing in the kmodule Makefile was a **no-op** (undiscovered because `compat.rs` never used those cfgs). |
| rustc requires `--cfg name=value` values to be **strings** | bare `--cfg kmod_kver_major=6` → "argument value must be a string"; values must arrive as `--cfg kmod_kver_major="6"` (literal quotes inside one word). |
| Each shell layer consumes one quote level | the make value stores `"$(KVER_MAJOR)"`; recipes pass it through in **single quotes** (preserving backslashes), so the *kernel's own recipe shell* converts `\"` → `"` → rustc sees `--cfg kmod_kver_major="6"` ✓. |
| Cargo picks `rustc` from **PATH** unless `RUSTC` is pinned | PATH rustc 1.96.1 + distro 1.98.1 → E0514-incompatible proc-macro dylibs. Pin `RUSTC=/usr/bin/rustc` for every cargo invocation (done in `build-libs.sh`). The distro rustc is the one that built the tree's `rmeta` — E0514 compares the full version string. |
| `RUSTFLAGS` (module cfgs) leaking into `build-libs.sh`'s env | breaks cargo's rustc probe; the script `unset`s `RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS` — keep that. |

### 5.5 Pitfalls (do not retry)

- Building `serde_derive` with PATH cargo/rustc → E0514 (pin `RUSTC=/usr/bin/rustc`).
- Passing module Rust flags via the `RUSTFLAGS` env → ignored by rustc; use `RUSTFLAGS_MODULE`.
- Bare-number `--cfg` values → rejected; escaped-quoted strings surviving to the kernel's recipe shell (`\"` in the make value + single quotes in each recipe).
- Forgetting `--crate-name` (E0519), the serde-wrapper `serde_core_private` alias line (unresolved), or the `-L "$OUT"` / `-L .../host/target/release/deps` paths (E0463) — all handled in `build-libs.sh`; don't remove.
- Assuming kernel `core` has float `Display`/`Debug` — it does not.

### 5.6 Next (E0.1 remainder → Part B proper)

1. `#[global_allocator]` backed by `kmalloc`/`kfree` (the probe was dropped in
   cleanup; re-derive from the `build-libs.sh` smoke pattern).
2. `oxidefs-zfs` + remaining engine crates through the same `build-libs.sh`
   pattern; external deps `sha2`/`aes-gcm`/`lz4_flex`/… need the same
   vendor/`no_std`/shim treatment.
3. E0.2 (`oxidefs-kernel` backends) + E0.3 (`compat` routing) per §2.9.
  that matches the tree's `rmeta` (§1.3).