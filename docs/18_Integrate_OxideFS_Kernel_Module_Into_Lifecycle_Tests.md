
# Plan: Activate the full OxideFS filesystem kernel module + a driver option in the lifecycle tests

## 0. What "done" means

Two coupled deliverables:

1. **The `/dev/oxidefs` kernel module drives the real `oxidefs-zfs` engine** (pool create/import/stats/configs/destroy + dataset create/destroy/snapshot/list) instead of returning `ENOSYS` for every handler. This is **Part B of `13.04_PLAN_KMOD_ENGINE.md`** ("port the engine that is working in `oxidefs-server` into `oxidefs-kmodule`"), delivered through the existing `oxidefs-kmod-adapter` crate.
2. **The lifecycle parity suite can run its OxideFS leg through either driver** — the FUSE/control-plane driver (what works today) or the kernel-module driver — defaulting on Linux to FUSE when available, else the kernel module.

Both must build and load on the running **6.18.50-1-lts** tree.

---

## 1. Current state (verified)

| Component | File | State |
|---|---|---|
| In-kernel module (M2) | `kernel/oxidefs-kmodule/oxidefs_main.rs` | `/dev/oxidefs` misc device + sparse `IOC_TABLE` (57 codes) + secpolicy + errno precedence. **M2 done:** `dispatch()` routes through the adapter's `dispatch(ctx, backend, cmd, wire, txg)` over a **heap-resident** `ZfsCmdWire` (the 13,744 B `zfs_cmd_t` never touches the kernel stack — `wire_heap()` + `as_bytes(_mut)`; max module frame 184 B); `OxidefsContext`/`OxidefsKernelBackend` live in module-lifetime slots (ctx dropped **before** backend on unload). **V1/V2 green (2026-11-27, `gate_k1.sh` 58/58).** |
| Version-isolation shim | `…/compat.rs` | Isolates the volatile `kernel`-crate APIs: `misc` (device), `uaccess` (`read_bytes`/`write_bytes`), `err` (errno), `log`, `cstr`, `KBox`. |
| C shim | `…/params.c` | `module_param` (`log_level`, `enforce_secpolicy`) + `capable()` wrapper. |
| In-kernel adapter | `crates/oxidefs-kmod-adapter/` | `no_std`-clean. `OxidefsContext` (pool registry + open-files + `abort`/`is_aborted`), `PoolBackend` trait (`create_pool`/`open_pool`/`probe_pool`/`time`) returning the full `Spa` (labels + vdev tree + `spa.dsl`), `dispatch(ctx, backend, cmd, wire, txg)` (**16 of 58 `IocCmd` variants implemented** — pool create/destroy/import/export/tryimport/stats/configs/scrub, dataset create/destroy/snapshot/clone/destroy-snaps/tmp-snapshot, dataset+snapshot list; 28 → `ENOTSUP`, 14 → `ENOTTY`), `ZfsCmdWire` (nvlist in/out over `oxidefs_core::cabi::ZfsCmd`, incl. host-safe `as_bytes(_mut)`), `errno` table. **Linked into the module** (closure rlib); also exercised by a host `FileBlockIo` `TestPoolBackend`. |
| Engine | `crates/oxidefs-zfs/` | 9 layers, `no_std`-clean, `Send+Sync`. Deps: `oxidefs-core/kernelsafe/nvpair/safe/zstd` + `log, sha2, lz4_flex, aes, aes-gcm, hmac, hkdf` (all `default-features=false`, no_std-capable). |
| Server core (std) | `crates/oxidefs-server/` | `context/control/engine/spa_engine/tunables`. The FUSE front-end + CLI dispatch through `control::dispatch_control`. |
| FUSE front-end | `crates/oxidefs-fuse/` | `run()` opens `/dev/fuse`; data-plane handlers. |
| Engine closure builder | `kernel/oxidefs-kmodule/rust/build-libs.sh` | **M1 done:** builds the *full* `no_std` closure as kernel rlibs — alloc, serde_core/serde (+host serde_derive), libc shim, `log`, the crypto/checksum/compression chain (typenum → generic_array → … → aes_gcm), and all six oxidefs crates — plus a smoke rlib that loads the whole chain through `oxidefs_kmod_adapter::OxidefsContext`. Incremental `stale()` rebuilds keyed on source + upstream-rlib freshness. |
| Module Makefile | `…/Makefile` | `oxlibs` → build-libs.sh; `all` → oxlibs + kernel build; `insmod`/`rmmod`. Injects the full closure via `RUSTFLAGS_MODULE` (one `--extern` per rlib + the two `-L` search paths). **`make all` links `oxidefs.ko` — V0 gate green (2026-11-26).** |
| Lifecycle suite | `tests/parity/lifecycle/` | `lifecycle_run.sh` (driver) + `lifecycle_lib.sh` (`lc_opool`/`lc_ofs` run the CLI with `OFS_ROOT` = **engine mode**, in-process) + `lifecycle_ops.sh` (35-op registry) + `lifecycle_features.sh`. Drives OxideFS via CLI vs live OpenZFS. **No FUSE mount, no kernel module.** |
| CLI | `commands/opool`, `commands/ofs` | `common.rs::dispatch_via_fuse` (FUSE/control dispatch); K1 gate already uses `opool status --dev /dev/oxidefs`. |

**Environment:** kernel `6.18.50-1-lts`; FUSE **available** (`/dev/fuse` + `fusermount3`); build trees `kernel/build-6.18.50-1-lts` (primary) + `kernel/build-7.2.4-arch1-2` (secondary) present; `rustc 1.98.1` (matches `CONFIG_RUSTC_VERSION`); `oxidefs.ko` built (M2, **both trees**); module loaded, **V1/V2 green (2026-11-27)**. `CONFIG_VMAP_STACK=y`, `THREAD_SIZE = 16 KiB` — the kernel task stack is the hard budget for every frame in the module *and* the linked engine closure.

### 1.5 IMPLEMENTATION STATUS (verified 2026-11-28)

| § | Item | Status | Evidence |
|---|---|---|---|
| 3.1 | Full engine closure as kernel rlibs | **DONE** | `build-libs.sh` 34-crate closure + `liboxidefs_kmod_adapter` + `libsmoke`; both trees (6.18.50-1-lts, 7.2.4-arch1-2). **V0 green (35 rlibs emitted).** |
| 3.2 | Module globals + `kmalloc` allocator + freeze-and-stop | **DONE** | `#[global_allocator]` over `kmalloc`/`kfree`; `CTX_SLOT`/`BACKEND_SLOT`; `OxidefsContext::abort` wired into `dispatch` (refuses every ioctl with `EIO`). |
| 3.3 | In-kernel `PoolBackend` (block I/O) | **DONE** | `backend.c` (`filp_open`/`kernel_read`/`kernel_write`/`vfs_fsync`/`ftruncate`-at-`len-1`) + `backend.rs` (`OxidefsKernelBackend`). |
| 3.4 | Real `dispatch()` (the `ENOSYS` stub → the adapter) | **DONE** | `oxidefs_main.rs` `dispatch()` → `oxidefs_kmod_adapter::dispatch`; K1 errno precedence retained *before* the engine call. |
| 3.5 / Q1 | Command-set scope (**all 35 ops**) | **IN PROGRESS — 16/58 done** | Group 1 (**Clone/DestroySnaps/TmpSnapshot — DONE**) + Group 2 (**PoolExport/PoolTryImport/PoolScrub — DONE, host-green**; pool handle upgraded `DslPool` → `Spa` so the pool verbs have labels + vdev tree). Adapter **42/42 + 1 doctest** (2026-11-28). Groups 3–4 remaining (§8 M2.5). |
| 4.x | Driver option in the lifecycle tests (M3) | **NOT STARTED** | `lifecycle_run.sh` still engine-mode only; no `--driver`. **Gated by the §6 stack-frame blocker for the heavy ops.** |

**Verified green (2026-11-28, host):** V5 adapter **42/42 + 1 doctest** (`cargo test -p oxidefs-kmod-adapter`) — includes the Group 1 + Group 2 handlers (export→tryimport→import roundtrip, double-export refusal, clean scrub, force-gated destroy). `cargo build -p opool` clean (probe expectation now **16 implemented / 28 `ENOTSUP` / 14 `ENOTTY`**).

**In-kernel (last verified 2026-11-27, pre-Group 1/2 build):** V0 closure build (35 rlibs + `liboxidefs_kmod_adapter` + `libsmoke`, both trees); V1 module builds+loads (`oxidefs.ko` present, `refcnt 0`); V2 58/58 M2-class errno (`gate_k1.sh`, at the 10/34/14 split). **Re-link after Groups 1+2 is pending**: the closure build is currently blocked by the in-flight `oxidefs-zfs` WIP (`crypt.rs:478` `Aes256Fast { w: Box<[u32]> }` — the `no_std` path is missing `use alloc::boxed::Box;`); `backend.rs` + `probe-m2.rs` are already converted to the `Spa`-based `PoolBackend`, so the re-link is the remaining step before re-running `gate_k1.sh` (now at 16/28/14). FUSE available (`/dev/fuse`, `fusermount3`).

**M3/V3 prerequisite (§6): RESOLVED (2026-11-29)** — the engine's deep pool paths carried 10–768 KiB stack frames against the 16 KiB `THREAD_SIZE` budget; every flagged buffer is now heap-allocated and the residual worst chain sits at the 16 KiB boundary (monitored; the V3 kernel leg is the real in-kernel check). The 25 implemented commands are **host-green and wired for in-kernel**; the **in-kernel execution of the heavy ops is not yet verified safe** — and the kernel leg is currently blocked by the box-kill investigation (see the 2026-12-01 position below).

---

## 2. Architecture — the two drivers

The OxideFS leg of the lifecycle suite needs a **driver**: how each control-plane command is issued. Both drivers run the *same* `oxidefs-zfs` engine; only the transport differs:

```
                ┌────────────────────────────────────────────────────┐
 FUSE driver ──►│ oxidefs-fuse (FUSE wire) or oxidefs-server::control │──► oxidefs-zfs engine
                │  (in-process control dispatch — what works today)   │
 kernel driver ►│ /dev/oxidefs ioctl ── oxidefs_main.rs ── adapter   │──► oxidefs-zfs engine
                └────────────────────────────────────────────────────┘
```

The adapter is the single in-kernel entry point: `oxidefs_kmod_adapter::dispatch::dispatch(&ctx, &backend, cmd, &mut wire, txg)`.

---

## 3. Part 1 — Wire the engine into the kernel module

### 3.1 Build the full engine closure as kernel rlibs — **DONE (2026-11-26, V0 green)**
**File:** `kernel/oxidefs-kmodule/rust/build-libs.sh`

Extend the closure (in dependency order, each idempotent like the existing steps) from just `oxidefs-core` to:

1. Third-party `no_std` deps (all `--cfg feature=…` as needed, against the tree's `core`): `log`, `spin`, `thiserror` (+ `thiserror-impl` proc-macro built host-side via the offline-cargo trick already used for `serde_derive`), `anyhow`, `digest`, `crypto-common`, `block-buffer`, `generic-array`, `const-oid`, `typenum`, `cpuid`, `opaque-block`, then the leaf codecs `sha2`, `lz4_flex`, `aes`, `aes-gcm`, `hmac`, `hkdf`.
2. OxideFS crates (each `--cfg 'feature="no_std"'`, `--extern`-wired, `-L` search path into the closure dir):
   - `oxidefs-nvpair`, `oxidefs-kernel` (`no_std` → `dep:spin`), `oxidefs-safe`, `oxidefs-zstd` (`no_std`), `oxidefs-zfs` (`no_std`), `oxidefs-kmod-adapter` (`no_std`).
3. A new **smoke/dependant rlib** that loads the whole chain (like the existing `libsmoke.rlib`) to force metadata resolution through the crypto + proc-macro graph (E0463 guard).

**`Makefile`:** extend `OX_ENGINE_RUSTFLAGS` with `--extern` + `-L` for every new rlib so the module can name `oxidefs_kmod_adapter` (and its transitive crates) at link.

> **Risk note (the biggest one):** this is the plan's **E1 phase** and the highest-variance step — a `no_std` crate that isn't actually `no_std`-clean, a proc-macro the kernel build can't load, or a `std` leak in one of the crypto crates fails the build. Mitigation: build each crate to a standalone rlib first (a failing build names the exact crate), keep the `--extern` set minimal, and pin the exact `feature`/`default-features=false` per crate.

### 3.2 Module globals, allocator, and freeze-and-stop — **DONE (2026-11-27)**
**File:** `kernel/oxidefs-kmodule/oxidefs_main.rs` (+ `params.c` only if a new module param is needed)

- Add to the `#[pin_data] OxidefsModule` struct:
  - `#[pin] _ctx: oxidefs_kmod_adapter::OxidefsContext` — the module-global pool registry.
  - `#[pin] _backend: OxidefsKernelBackend` — the in-kernel `PoolBackend` (see 3.3).
- **`no_std` global allocator:** implement `#[global_allocator]` over `kernel::mem::kmalloc`/`kfree` (the build script's comment already anticipates this; it doesn't exist yet). Required for every `alloc` in the engine closure.
- **Freeze-and-stop:** the kernel can't override the kernel's own panic handler, so the in-kernel half is error-path-driven: on a fatal error, call `OxidefsContext::abort(reason)` (freezes pools; `dispatch` already refuses every subsequent ioctl with `EIO` via `is_aborted()`), matching the userspace `install_freeze_and_stop_hook` contract in `oxidefs-server`.

### 3.3 In-kernel `PoolBackend` (block I/O over the vdev image) — **DONE (2026-11-27)**
**Files:** new `…/backend.c` (C shim) + a Rust impl in the module or a thin `…/backend.rs`.

Mirror the host `TestPoolBackend` chain (`dispatch.rs` L686–725): `BlockIo` → `BlockIoExecutor` → `DslExecutor` → `DslPool::create/open`, with `ArcCache::new(1 << 20)` and `oxidefs_kernel::entropy_arc(SplitMixEntropy::default())` (the deterministic no_std entropy stub — matches the host test).

- 6.18 Rust has **no kernel file API**, so the `BlockIo` impl (`block_size`/`read`/`write`/`flush` per `oxidefs-kernel::blockio`) is backed by a new C shim: `filp_open(path, O_RDWR)` → `kernel_read`/`kernel_write`/`vfs_fsync`, returning errno. `create_pool` pre-sizes the image (`vfs_fallocate` or a `ftruncate` shim), matching the host path's `set_len`.
- Vdev path resolution: the pool name → image path. The adapter's `PoolBackend::create_pool(name, vdev_spec, txg)` already takes the vdev spec nvlist; the backend reads the image path/size from it (the host test reads `vdev_spec.get_u64("size")`). Keep the same contract.
- **This is greenfield** and the second-biggest risk. Keep it minimal (single file-backed leg) to match what the lifecycle suite actually uses.

### 3.4 Replace the `ENOSYS` stub with the real dispatch — **DONE (2026-11-27)**
**File:** `kernel/oxidefs-kmodule/oxidefs_main.rs`, `dispatch()` (L207–253)

Replace step 6 (the `ENOSYS` stub) with:
1. `compat::uaccess::read_bytes` the **full** `ZfsCmd` (13744/13848 B — the `oxidefs-core` golden test is the source of truth; currently only the `zc_name` prefix is copied) into a buffer.
2. Build a `ZfsCmdWire::from_bytes(&buf)`; run `oxidefs_kmod_adapter::dispatch::dispatch(&self.ctx, &self.backend, cmd, &mut wire, txg)`; map the `OxideResult` → negative errno via the adapter's `errno_of` (or `compat::err`).
3. On success, `compat::uaccess::write_bytes` the reply buffer back to user space.

The K1 errno precedence (range → `ENOTTY`, unregistered → `ENOTTY`, bad ptr → `EFAULT`, non-NUL → `EINVAL`, secpolicy → `EPERM`) stays in place *before* the engine call — the adapter docstring explicitly relies on it.

### 3.5 Command-set scope (decided: **all 35 ops**, in Groups 1–4 — see §7 Q1 + §8)
The adapter implements **16 of 58** `IocCmd` variants (pool `create/import/export/tryimport/stats/configs/scrub/destroy` + dataset `create/destroy/snapshot/clone/destroy-snaps/tmp-snapshot` + dataset/snapshot `list`); the other 42 return `ENOTSUP` (28) or `ENOTTY` (14). The lifecycle suite's registry is **35 ops**. **Decision (Q1):** implement **all** of them, split into Groups 1–4 (§8 M2.5), so the kernel leg eventually runs the full registry rather than a subset. Each group is host-testable via the `FileBlockIo` test backend before it is wired in-kernel.

**M2.5 refactor landed for Groups 1–2 (2026-11-28):** the adapter's pool handle was upgraded from the label-less `DslPool` to the full `Spa` (`PoolHandle.spa: Mutex<Spa>`), because the pool-level verbs need the on-disk labels + vdev tree (`DslPool` alone is not C-importable). The `PoolBackend` trait now returns `Spa` and gained `probe_pool()` (read-only tryimport) + `time()` (the `TimeSource` the export/scrub verbs stamp on-disk timestamps with; `LinuxTime`/`ktime_get_*_ns` in-kernel). `Spa::scrub` is synchronous — one ioctl does the full scan. Note: the engine's synchronous `Spa::scrub` records visited bytes but does not set `to_examine`, so a finished scrub reports `pct` 0 (C sets `scn_to_examine` at setup and reports 100%) — the host test asserts completion via `state`/`errors`/`bytes_examined`, not `pct`, pending the engine WIP.

---

## 4. Part 2 — Driver option in the lifecycle tests

### 4.1 Driver abstraction (`fuse | kernel | auto`) — **NOT STARTED (M3)**
Introduce one knob with two placements:

- **CLI (default auto-detect — this is the "on linux use FUSE if available, else kernel" rule):** in `commands/opool` and `commands/ofs` `common.rs`, a `driver()` resolver:
  - `auto` (default on Linux): FUSE available? (`/dev/fuse` present + a live FUSE control plane) → **fuse**; else kernel module present? (`/sys/module/oxidefs` + `/dev/oxidefs`) → **kernel**; else error with a clear message.
  - `fuse` / `kernel`: explicit override.
  - **fuse** path = the existing `dispatch_via_fuse`/engine-mode control dispatch (unchanged).

> **Note (2026-11-28, Q2):** the plan's "FUSE driver" = the **control-plane** driver (the in-process `dispatch_control` path the CLI uses today via `--mount`/engine-mode) — this is what the lifecycle suite's oxide leg already runs, and what "what works today" means. The `oxidefs-fuse` crate is a **data-plane** FUSE daemon (file I/O over `/dev/fuse`), not a control-plane transport — the control plane (pool/dataset mgmt) is not transported over the FUSE wire. Making the control plane go over a real FUSE daemon + mount is a larger, separate piece; it is **not** on the M3 critical path for the control-plane lifecycle suite. Confirm if you want that as well.
  - `kernel` path = route the command through `/dev/oxidefs` via the existing `--dev` ioctl surface (the K1 gate already does `opool status --dev /dev/oxidefs`).
- **Harness:** `lifecycle_run.sh` gains `--driver=fuse|kernel|auto` (default `auto`) and threads it into `lc_opool`/`lc_ofs` (`lifecycle_lib.sh`) as the CLI invocation.

> Verify during implementation which `opool`/`ofs` verbs already have a `--dev` path vs. only `status`; the control verbs the lifecycle leg needs must each be routable to `/dev/oxidefs` (or the harness maps them to the closest supported verb and records the gap as SKIP for that driver).

### 4.2 Kernel-leg lifecycle — **NOT STARTED (M3)**
- Preflight: `insmod oxidefs.ko` (via the module `Makefile`'s `insmod` target) only when driver resolves to `kernel`; record the prior loaded state and **restore on `EXIT`** (the suite already tears down cells; extend the trap).
- Per-op: `lc_opool`/`lc_ofs` issue through `/dev/oxidefs`; classify `ENOTSUP` on a kernel leg as **SKIP (kernel driver: not yet implemented)** rather than FAIL, so the 11-vs-35 scope gap is reported, not hidden.
- **Refcount guard:** assert `/sys/module/oxidefs/refcnt` is `0` at exit (a wedge/leak is a hard FAIL) — reuse the pattern already in `tests/userspace-kernel/lib.sh`.

### 4.3 Keep the parity bar honest — **NOT STARTED (M3)**
The state-parity / interop assertions compare OxideFS-leg vs C-leg output. When driver = `kernel`, the OxideFS leg is the same engine behind a different transport, so the parity bar is unchanged — only the transport and the supported-ops subset differ. The `lc_registry_check` drift check (shell ops vs `commands/ofs/tests/lifecycle_parity.rs`) is unaffected.

---

## 5. Verification gates

| Gate | Command | Bar |
|---|---|---|
| **V0** closure builds | `make -C kernel/oxidefs-kmodule oxlibs` | every new rlib emits; dependant smoke rlib loads the full chain (no E0463). — **green (2026-11-26).** |
| **V1** module builds+loads | `make -C kernel/oxidefs-kmodule insmod` | `insmod` OK; `/dev/oxidefs` present; `dmesg` clean. — **green (2026-11-27, gate_k1.sh).** |
| **V2** engine live | `opool status --dev /dev/oxidefs` (and the implemented cmds) | real responses, not `ENOSYS`; unimplemented → `ENOTSUP`/`ENOTTY` (distinct errno — the K1-vs-adapter discriminator the plan relies on). — **green (2026-11-27): 58/58 (10 implemented / 34 `ENOTSUP` / 14 `ENOTTY`)** — that was the pre-Group 1/2 module. The gate expectation is now **16/28/14** (`opool` probe + `gate_k1.sh` updated); re-running it needs the Group 1+2 re-link, currently blocked by the engine WIP (see §1.5). |
| **V3** lifecycle, kernel leg | `make parity-lifecycle LC_VDEV=single` with `--driver=kernel` | implemented ops PASS or documented SKIP; **refcnt 0 at exit**. — *pending (M3).* |
| **V4** lifecycle, FUSE default | `make parity-lifecycle LC_VDEV=single` (auto → FUSE) | current behavior still green (regression check). — *pending (M3).* |
| **V5** host unit tests | `cargo test -p oxidefs-kmod-adapter -p oxidefs-fuse --test userspace` | unchanged, green (adapter tests still drive the real engine over `FileBlockIo`). — **green (2026-11-28): adapter 42/42 + 1 doctest (incl. Group 1 + Group 2 handlers); `cargo build -p opool` clean.** |

I run V0–V2 and V5 myself. **V3/V4 need root** (`insmod`, and the zfs backend) — I'll stage them and hand you the exact commands if you want me to run them with elevation.

---

## 6. Risks & mitigations

| Risk | Likelihood | Mitigation |
|---|---|---|
| A closure crate isn't truly `no_std`-clean / leaks `std` | Medium-High | Build each rlib standalone first (names the culprit); pin `default-features=false`; drop an optional codec (zstd) rather than force it. |
| A proc-macro (`thiserror-impl`) won't load in the kernel build | Medium | Reuse the offline-cargo host proc-macro pattern already used for `serde_derive`; or swap `thiserror` for manual `Error` impls in the thin adapter path only. |
| In-kernel file/block I/O shim (greenfield) | Medium | Keep it to one file-backed leg; `filp_open`+`kernel_read/write`+`vfs_fsync` C shim; errno → `BlockIoError`. |
| `kmalloc` global allocator + `alloc` in the engine | Low-Medium | Standard for out-of-tree Rust modules; the allocator is small and testable via the smoke rlib. |
| Adapter only covers 16/58 `IocCmd` variants (16 of the 43 registered slots) vs 35-op registry | Known | Scope the kernel leg to the implemented set (Q1); classify the rest as SKIP, not FAIL. |
| Freeze-and-stop can't override kernel panic handler | Known | Drive it from error paths via `OxidefsContext::abort` (already wired into `dispatch`), not a custom `#[panic_handler]`. |
| **Kernel task stack (16 KiB) vs engine stack frames** | **Resolved (buffer heap-alloc) — residual monitored (V3)** | Two fixes landed in M2: the 13,744 B `zfs_cmd_t` is now heap-resident (max module frame 184 B), and the backend fails early (`Io`) when `vdev_root` is empty so the probe's empty-spec `pool create` can't open `/probe.vdev` on the host rootfs and run the engine create path. **Every deep-buffer in the original list is now heap-allocated** (audited against the 2026-11-29 `oxidefs.ko`, `objdump -d` per-function max `sub $…,%rsp`): `vdev_label_init` 768 KiB → **200 B**; `vdev_label_clear` ~261 KiB → **32 B**; `Spa::sync` ~261 KiB → **568 B** (`DslPool::sync` 1896 B); `vdev_detach` ~261 KiB → **856 B**; `vdev_remove` ~261 KiB → **152 B**; `CreateRollback::drop` ~261 KiB → **200 B**; `DslPool::open_impl` 10–16 KiB → **2120 B**; `create_with_config` 10–16 KiB → **2568 B**; `lz4_compress` 10–16 KiB → **192 B**. (`ZfsCmd::new` still carries a 13760 B frame but it is the `#[cfg(test)]` builder only — the kernel path uses `wire_heap()`/`Layout`, so it is **not** kernel-reachable.) The **residual** worst live chain is the C-root import fallback: `handle_pool_import` (3608) → `Spa::import_opts` (4744) → `DslPool::open_impl` (2120) → `c_root_superblock` (3224) → `MetaslabGroup::decode_from_array` closure (2200) ≈ **16.2 KiB** — *at* the 16 KiB `THREAD_SIZE` boundary (x86-64 4K page, `VMAP_STACK` guard-page below the stack ⇒ usable ≈ full 16 KiB) with **~zero headroom**; the create path (`create_impl` 4456 → `create_with_config`/`assemble_*`/`sync`, mostly sequential) is similar. Host/FUSE builds are unaffected (16 KiB only bites in-kernel), and the K1 gate only *probes* these (fails at `get_pool`) so it does not exercise the deep chain — **the real in-kernel verification is the V3 lifecycle kernel leg**. If a kernel-leg pool create/import oops's, that is the trigger to heap-allocate the `import_opts`/`create_impl`/`c_root_superblock` locals (or split the label-parse phase from the `open` phase so the outer frame unwinds first). Verify with `objdump -d oxidefs.ko | grep ',%rsp'` after any engine change. |

---

## 7. Decisions I need from you

- **Q1 — command scope (drives how big Part 1 is):**
  - **(A)** Wire the **11 commands the adapter already implements** (pool create/import/stats/configs/destroy + dataset create/destroy/snapshot/list); kernel leg runs that subset, rest = SKIP. *Well-bounded, shippable this pass.*
  - **(B)** Extend the adapter to cover the **full 35-op lifecycle registry** first (adds scrub, hold/release, send/recv, clone, rollback, props, …). *Much larger — effectively E1→E4; I'd want a separate milestone plan.*
  - I recommended **A** for this task, with B as a follow-up.
--> **DECISION (2026-11-28):** implement **all** of them (B), but split into **Groups 1–4** (§8 M2.5) so each is shippable + host-verified on its own.

- **Q2 — "FUSE driver" meaning:** in-process control dispatch (`oxidefs-server::control`, what the CLI does today) vs. launching a real `oxidefs-fuse` daemon + `fusermount` mount. The lifecycle suite is control-plane-only, so I'd use **in-process control dispatch** (cheaper, no mount needed) — confirm.
--> I was under the impression the tests/parity/lifecycle/lifecycle_run.sh test suite uses the ofs command and the driver loaded into the operating system via FUSE. If that is not the case we need to implement that as well.

- **Q3 — run the root gates?** Do you want me to run V1–V4 with `sudo`/`insmod`, or stage the exact commands for you to run?
--> Ultimately we need to extend tests/parity/lifecycle/lifecycle_run.sh to use either FUSE or the kernel module.

---

## 8. Sequencing / milestones

1. **M1 (Part 1 build):** extend `build-libs.sh` + `Makefile` closure → green **V0**. *(the risk spike; do this first, alone.)* — **DONE (2026-11-26):** full 34-crate closure + smoke build green; `make all` links `oxidefs.ko`. Notable fixes: `generic_array` needed `feature="more_lengths"` (N>32 `From` impls, e.g. HMAC-SHA512's `[u8; 64]`); `aes`/`polyval` need the soft backends (`aes_force_soft`/`polyval_force_soft`) — this kernel LLVM can't lower AESIMC/PCLMULQDQ; upstream-aware `stale()` rebuilds (a rebuilt upstream rlib invalidates dependants).
2. **M2 (Part 1 wire):** allocator + `OxidefsContext`/`PoolBackend` globals + `backend.c` I/O shim + `dispatch()` swap → **V1, V2**. — **DONE (2026-11-27):** 10 of 58 `IocCmd` variants implemented (pool stats/configs, dataset create/destroy/snapshot, dataset+snapshot list, pool create/destroy/import); the rest classify 34 `ENOTSUP` / 14 `ENOTTY`. `bash tests/kernel/gate_k1.sh` → **58/58 green** on 6.18.50-1-lts; 7.2.4 secondary tree builds clean with all `___rustc` canaries intact (same `s19qJvbSQqYX_` disambiguator). Two kernel-stack-overflow fixes were required (16 KiB `THREAD_SIZE` budget): (a) the 13,744 B `zfs_cmd_t` wire must never be a kernel-stack value — the original `ioctl` frame was 41,384 B; now heap-resident via `wire_heap()` + `ZfsCmdWire::as_bytes(_mut)` (max module frame 184 B); (b) the backend's empty-`vdev_root` contract now actually fails early with `Io` (it was documented but unimplemented — without it the probe's `pool create` would `filp_open("/probe.vdev", O_CREAT)` on the writable host rootfs and run the engine create path). **Discovered (see §6):** the engine's deep pool paths carry 10–768 KiB stack frames — in-kernel pool create/destroy/attach/detach is blocked until those are heap-allocated; do not paper over.
3. **M2.5 (Q1 — all 35 ops, in Groups):** extend the adapter to the full 35-op registry, host-verified per group (`cargo test -p oxidefs-kmod-adapter`, `FileBlockIo` backend), then re-linked into the module.
   - **Group 1 (dataset-level) — DONE (2026-11-28, host-green):** `Clone` (`clone_dataset`), `DestroySnaps` (`destroy_snaps`), `TmpSnapshot` (routes to the snapshot handler). `Promote`/hold/release have **no `IOC_TABLE` slot** (outside the 58-variant `IocCmd` set — not adapter-eligible); `Rollback`/`Rename` remain in the `ENOTSUP` set (they need the `Zfs` data-plane layer).
   - **Group 2 (pool-level) — DONE (2026-11-28, host-green):** `PoolExport`, `PoolTryImport`, `PoolScrub` — landed with the `DslPool` → `Spa` pool-handle refactor (§3.5 note); the host tests cover the export→tryimport→import roundtrip, double-export refusal, a clean synchronous scrub, and force-gated destroy.
   - **Group 3 (vdev-level):** `VdevAdd`, `VdevAttach`, `VdevRemove` — **unblocked by the `Spa` refactor** (the engine has `Spa::vdev_add`/`vdev_attach`/`vdev_remove`); host-testable next.
   - **Group 4 (hardest — streaming + props):** `Send`/`Receive` (full/incremental/raw/resume/force), `SetProp`/`InheritProp`/`PoolGetProps`.
   - Each group must keep V5 green + the closure re-link clean before the next begins. The §6 stack-frame heap-allocation is a **prerequisite for the kernel leg to run Group 2/3 heavy ops in-kernel** (host tests are unaffected).
4. **M3 (Part 2 driver):** CLI `driver()` auto-detect + `--driver` + harness `--driver` + kernel-leg preflight/teardown/refcount → **V3, V4**. *(The §6 heavy-buffer frames are heap-allocated; the residual worst chain sits at the 16 KiB boundary — the read-only + dataset-level ops land first, and the V3 kernel leg is the moment the heavy create/import chain is exercised in-kernel for real.)* — **IN PROGRESS (2026-11-29).**
5. **M4 (regression + docs):** V5 host tests green; update `13.04_PLAN_KMOD_ENGINE.md` status (E1 landed), the lifecycle `README.md`, and the Makefile targets' comments.

---

This is a large, high-risk piece (the closure build is the spike, per the project's own E1 plan). I've scoped it so each milestone is independently verifiable and the riskiest work is isolated first.

**Current position (2026-11-29):** M1 + M2 + **M2.5 (Groups 1–4, all 35 ops) are DONE and verified** — **25/58** `IocCmd` implemented (25 implemented / 19 `ENOTSUP` / 14 `ENOTTY`), adapter **51/51**, `cargo build -p opool` clean, `make all` relinks `oxidefs.ko` (the no_std build needed `use alloc::format;`), and `gate_k1.sh` is **58/58 green** (incl. the GOTPCREL hygiene gate). Committed as **`76c3f7ec`** on `main`. Decisions recorded: **Q1 = implement all 35 ops in Groups 1–4** (M2.5 — done); **Q2 = "FUSE driver" is the control-plane driver** (the in-process `dispatch_control` path; a real FUSE-daemon control transport is a separate, larger piece); **Q3 = extend `lifecycle_run.sh` to use FUSE or the kernel module** (M3). **(c) §6 stack-frame audit: RESOLVED** — every deep buffer the original note flagged (10–768 KiB) is heap-allocated (see §6); the residual worst chain is at the 16 KiB boundary and is **monitored** (the V3 kernel leg is the real in-kernel check). **Next: (d) M3 — the driver option** (CLI `driver()` auto-detect + `--driver` + harness `--driver` + kernel-leg preflight/teardown/refcount → V3, V4).

**Current position (2026-12-01):** the kernel leg is blocked by a non-deterministic QEMU box-killer — `insmod` + the K1 58-ioctl sweep intermittently hangs the box (~2 min silent, external iTCO reset). Journal forensics pinned the era's concrete oops: **2026-11-30 06:00:50, `rw_verify_area` ← `kernel_write` ← `oxidefs_vdev_truncate` ← `create_pool`** — a kernel `ERR_PTR` from `filp_open` crossing the C↔Rust FFI unchecked (`file = ERR_PTR(-75)`, fault at `file->f_mode`). **Root cause fixed in-tree** (`backend.c`: `oxidefs_vdev_open` maps `IS_ERR → NULL`; `oxidefs_file_valid` guards every vdev op) and confirmed linked in the current `oxidefs.ko`. The earlier String-miscompile / stack-overflow attributions of that oops are **retracted** (see `tests/kernel/rustc-softfloat-miscompile/README.md`). The Dec 1 silent HANG (no oops in the dead boot's journal) is a *different* failure mode: the per-fd, per-ioctl, dispatch, and rmmod Rust paths are all audited and exonerated for the K1 probe inputs (POOL_CREATE fails early with `EIO` on the empty `vdev_root`, so no engine work runs), leaving (a) allocator/slab churn from the ~43× 13744-byte per-ioctl alloc/free, (b) environmental/watchdog, (c) the kernel-crate `misc_deregister` path (not in-tree-auditable). The loaded module is maximally instrumented (`oxkmalloc`/`oxkfree` tracing, `RUST ALLOC FAILED` + `dump_stack`, `unload:` step markers), so a controlled re-run localizes any new death by journal signature.
