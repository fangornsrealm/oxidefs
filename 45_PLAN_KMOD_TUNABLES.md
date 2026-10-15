# 45 — Kernel tunables for `oxidefs` (Linux kmodule + parity with C `module/zfs`)

> **Status: ⬜ DRAFT.**
> **Prerequisite: K1 green** (`20_PLAN_K1.md`) — the loadable `/dev/oxidefs`
> skeleton already carries two tunables (`log_level`, `enforce_secpolicy`)
> via the `params.c` C shim, which is the reference pattern this plan
> generalises.
> **Companion: `44_PLAN_KMOD_ENGINE.md`** — Part B (engine port) is the
> main *consumer* of the tunables; this plan builds the *interface*.
>
> **C reference:** `module/zfs/*.c` and `module/os/linux/spl/spl-*.c` in
> this checkout (the OpenZFS module tree). The extraction of the tunable
> surface already exists as `oxidefs/data/module-params.json` (392 entries;
> 370 `zfs`-module + 17 `spl` + 5 `freebsd`).

---

## 1. Goal

Expose OpenZFS-compatible runtime tunables on the `oxidefs` Linux kernel
module such that:

1. **At module load** (`modprobe oxidefs <name>=<value>`) every tunable can
   be initialised from the kernel command line or `/etc/modprobe.d/`.
2. **At runtime** every tunable is viewable and (where OpenZFS allows)
   writable through sysfs — i.e. the equivalent of
   `/sys/module/zfs/parameters/<name>` on C OpenZFS. In `oxidefs` the path
   is `/sys/module/oxidefs/parameters/<name>`; the **parameter names and
   semantics must match** the C tree so that scripts written for `zfs` work
   against `oxidefs` unchanged.
3. **In-engine** every Rust subsystem that honours a C tunable
   (`arc`, `metaslab`, `vdev`, `zio`, `dmu`, `zil`, `zvol`, …) reads the
   live value through a single, OS-agnostic interface, so the same engine
   runs under the FUSE backend (fixed constants or a `TunableProvider`)
   and under the kmodule (live sysfs-backed values).

The C side is the source of truth for **names, defaults, units, and
set-time side-effects**; the Rust side is the source of truth for **which
subsystem consumes the value**.

---

## 2. What exists today (verified)

| Item | Location | State |
|---|---|---|
| Two live tunables on the kmodule | `oxidefs/kernel/oxidefs-kmodule/params.c` | `module_param_named(log_level, oxidefs_log_level, uint, 0644)` and `module_param_named(enforce_secpolicy, oxidefs_enforce_secpolicy, bool, 0644)`; C variables have **external linkage** so the Rust module binds them via `extern "C" { static oxidefs_log_level: u32; … }` (see `oxidefs_main.rs` §"C-shim externs") |
| Kbuild | `oxidefs/kernel/oxidefs-kmodule/Kbuild` | `obj-m += oxidefs.o` + `oxidefs-y := oxidefs_main.o params.o` — already supports multiple C objects; adding `tunables.o` / `params_*.o` is a one-line change |
| Rust engine | `oxidefs/crates/oxidefs-zfs/` | `no_std`-clean, `Send + Sync`; already has a tunables-shaped struct: `ArcTunables { meta_limit, meta_limit_percent, dnode_limit_percent, shrink_shift }` with `DEFAULT` + derived-limit helpers (`meta_limit_for`, `dnode_limit_for`, `shrink_batch`) and `ArcCache::set_target()` (see `src/arc/mod.rs` L220–330). **There is no generic tunables type or provider trait yet.** |
| FUSE front-end | `oxidefs/crates/oxidefs-server/src/engine.rs` | Hard-coded `ARC_TARGET`, `BLOCK_SIZE` constants; no notion of a tunable — Phase 2/3 will thread `TunableProvider` through |
| OS abstraction | `oxidefs/crates/oxidefs-kernel/src/backend.rs` | `KernelServices` facade (allocator, time, logger, features, block I/O) — the natural home for a `tunables()` service |
| C tunable inventory | `oxidefs/data/module-params.json` | 392 entries with `name`, `param_type`, `is_call`, `var`, `default`, `setfunc`/`getfunc`, `perm`, `description`. 36 are `is_call=true` (custom setter/getter). 31 distinct `scope` prefixes (Linux: `scope` is cosmetic — the sysfs name is `name_prefix ## name`) |
| C macro reference | `include/os/linux/kernel/linux/mod_compat.h` | `ZFS_MODULE_PARAM` → `module_param_cb(name, &spl_param_ops_##type, &var, perm)`; `ZFS_MODULE_PARAM_CALL` → `module_param_call(name, set, get, &var, perm)`; `ZFS_MODULE_VIRTUAL_PARAM_CALL` → same with `NULL` variable. Type map: `U64 → param_ops_ullong`, `UINT → param_ops_uint`, `INT → param_ops_int`, `ULONG → param_ops_ulong`, `STRING → param_ops_charp` |
| `ModuleParam` extractor | `oxidefs/tools/oxidefs-analyze/src/main.rs` | Already emits the JSON above; Phase 3 adds a codegen consumer |

---

## 3. The two interfaces, explicitly

The user's note is correct: **the tunable interface is OS-specific while
the tunable *semantics* are not.** The table below splits the contract.

| Layer | Linux kmodule | FUSE / userspace (for parity testing) | FreeBSD (out of scope here, shape only) |
|---|---|---|---|
| **Load-time set** | `modprobe oxidefs zfs_arc_max=4G`, `/etc/modprobe.d/oxidefs.conf` | Environment variable `OXO_T_<name>=<value>` or CLI flag (Phase 4) | `tunables.conf` / `kldload` args (not planned) |
| **Runtime view** | `/sys/module/oxidefs/parameters/<name>` (sysfs, one file per param, read) | In-process `TunableProvider::get(id)`; optional `--list-tunables` CLI | `sysctl vfs.zfs.*` (not planned) |
| **Runtime set** | `echo <value> > /sys/module/oxidefs/parameters/<name>` (sysfs write; `ZMOD_RW = 0644` required) | `TunableProvider::set(id, value)` (pure-Rust, callable from tests) | `sysctl -w` (not planned) |
| **Set-time side-effects** | Kernel: `module_param_call` invokes `setfunc` on every write; C reference side-effects (e.g. `zfs_arc_max` → `arc_max`/`arc_meta_limit` recompute) are re-implemented in Rust and invoked from that setfunc | `TunableProvider::set` runs the same Rust `TunableSet` trait impl directly | n/a |
| **Name + defaults + units** | **Identical across all three** — this is the ABI surface | | |

The Rust engine never sees sysfs. It sees **`TunableProvider`** only.
`TunableProvider` is the one OS-agnostic interface; the OS backends
(Linux: C shim + `module_param*`; userspace: `std` env/CLI + in-memory
table) implement it.

---

## 4. Data model (OS-agnostic)

New module: `oxidefs/crates/oxidefs-core/src/tunables.rs`
(`oxidefs-core` is the natural home: it's already the shared crate between
`oxidefs-zfs` and `oxidefs-fuse`, and it's `no_std`-able.)

```rust
// oxidefs-core::tunables (sketch)
pub enum TunableId {
    LogLevel, EnforceSecpolicy,
    ArcMax, ArcMin, ArcMetaLimit, ArcDnodeLimit,
    ArcShrinkShift, ArcNoGrowShift, ArcSysFree, ArcMetaBalance,
    MetaslabDefaultMinActiveTxg, MetaslabFragmentationThreshold,
    VdevInitialState, VdevMirrorLogBias,
    ZioTaskqSubmitBatch, ZioTaskqMaxQueued,
    DmuPrefetchMax, DmuSkipCache,
    ZilBatchingMs, ZilDisable,
    VolBlockSize,
    // … one variant per tunable, in Phase 1 the MVP subset,
    //   in Phase 3 the full 370-entry set (codegen-generated).
}

pub enum TunableType { U8, U32, U64, I32, I64, Bool, Str }

pub struct TunableSpec {
    pub id: TunableId,
    pub name: &'static str,          // sysfs leaf (e.g. "zfs_arc_max")
    pub cvar: &'static str,          // C backing variable (e.g. "oxidefs_zfs_arc_max")
    pub ty: TunableType,
    pub default: TunableValue,
    pub perm: Perm,                  // RO or RW (mirrors ZMOD_RO/ZMOD_RW)
    pub desc: &'static str,          // MODULE_PARM_DESC text
    pub scope: Option<&'static str>, // cosmetic grouping (Linux: no-op)
    pub set: Option<&'static dyn TunableSet>,   // custom side-effects
}

pub trait TunableSet {
    /// Called *after* the backing value has been updated, with the new value.
    /// May validate (return Err) and/or perform side-effects (recompute
    /// derived limits, swap an allocator, resize a taskq).
    /// Must be re-entrant-safe; may not block; may not take locks that the
    /// hot path holds.
    fn set(&self, new: TunableValue, old: TunableValue) -> Result<(), ServiceError>;
}

pub trait TunableProvider {
    fn get(&self, id: TunableId) -> TunableValue;
    fn set(&self, id: TunableId, v: TunableValue) -> Result<(), ServiceError>;
    fn spec(&self, id: TunableId) -> &'static TunableSpec;
    fn all(&self) -> &'static [TunableSpec];
}
```

Rules:

1. **`TunableId` is a stable enum** (no hashing by name at runtime). Codegen
   emits both the enum and the `TunableSpec` table.
2. **`TunableProvider` is object-safe, `Send + Sync`** — it must be
   callable from any kernel thread or FUSE worker.
3. **`TunableSet::set` is the ONLY place side-effects may live.** This
   mirrors the C `param_set_*` convention: the kernel writes the value,
   then invokes the setter; the setter does validation + derived-state
   update. The engine's hot path only ever calls `get`.
4. **`perm` is honoured by the OS backend** (Linux: `0644` vs `0444`); the
   in-process provider may still allow `set` on `RO` for testability but
   must return `Err(NotSupported)` on production backends.

The `KernelServices` facade in
`oxidefs/crates/oxidefs-kernel/src/backend.rs` gains:

```rust
fn tunables(&self) -> Result<&dyn TunableProvider, ServiceError> {
    Err(ServiceError::NotSupported)
}
```

Default `NotSupported` keeps existing backends compiling. The Linux
backend (Phase 2) and the FUSE `std` backend (Phase 4) override it.

---

## 5. Type mapping (C ↔ Rust ↔ sysfs)

| C (`param_type` in JSON) | C variable type | `param_ops_*` | Rust (extern "C" static) | Notes |
|---|---|---|---|---|
| `UINT` | `uint_t` (u32) | `param_ops_uint` | `u32` | most common (171 + 18) |
| `INT` | `int` | `param_ops_int` | `i32` | 100 + 9 |
| `U64` | `uint64_t` | `param_ops_ullong` | `u64` | 48 — **must use `ullong`, not `uint`** |
| `ULONG` | `unsigned long` | `param_ops_ulong` | `u64` (64-bit host) | 4 + 4 — 8 bytes on x86-64 |
| `STRING` | `char *` | `param_ops_charp` | fixed-size C array + `&CStr` accessor | 1 — `zfs_active_allocator` |
| `custom` | (set/get pair) | `module_param_call` | `u32`/`u64` + Rust `TunableSet` | 36 — Phase 3b |

All scalars read by Rust through `extern "C" { static … }` — **single
instruction loads, no lock** — which matches the C pattern (C readers
`if (zfs_arc_max != arc_max) …` under the appropriate lock; Rust does the
same comparison under the engine's own locks). Writers on Linux go through
the kernel's `module_param` machinery, which serialises concurrent writes.

---

## 6. Phased work

### Phase 1 — ABI, registry, trait  (no kernel, ~1–2 days)

**Goal:** the OS-agnostic surface exists, is `no_std`-clean, and is used
by the engine for the four ARC knobs it already models.

| # | Item | Deliverable | Exit criteria |
|---|---|---|---|
| 1.1 | New module `oxidefs-core/src/tunables.rs` | `TunableId`, `TunableType`, `TunableSpec`, `TunableValue`, `TunableSet`, `TunableProvider` per §4 | `cargo build -p oxidefs-core --no-default-features` clean; `cargo test -p oxidefs-core` green |
| 1.2 | MVP `TunableId` variants | The 2 existing (`log_level`, `enforce_secpolicy`) + the 4 ARC knobs already in `ArcTunables` (`zfs_arc_meta_limit`, `zfs_arc_meta_limit_percent`, `zfs_arc_dnode_limit_percent`, `zfs_arc_shrink_shift`) + `zfs_arc_max` + `zfs_arc_min` + `zfs_arc_sys_free` | Spec table compiles; defaults match `data/module-params.json` byte-for-byte |
| 1.3 | `TunableProvider` on `KernelServices` | `oxidefs-kernel/src/backend.rs` gains `fn tunables()` defaulting to `NotSupported` | Existing `std` test backends still compile without changes |
| 1.4 | `ArcTunableSet` impl | New `oxidefs-zfs/src/arc/tunable_set.rs`: `impl TunableSet for ArcTunableSet` that, on any of the 4 ARC knobs being written, re-derives `meta_limit_for(target)` / `dnode_limit_for(target)` / `shrink_batch(target)` and calls `ArcCache::update_from_tunables` (add this method in 1.5) | Unit tests: writing each knob independently produces the correct derived limits; writing an invalid value (e.g. `meta_limit_percent > 100`) returns `Err` and leaves state unchanged |
| 1.5 | `ArcCache::update_from_tunables` | Add the method promised by `ArcTunables` docs (`src/arc/mod.rs` L254) | Existing `arc` tests still green; new test `tunable_change_resizes_limits` |
| 1.6 | FUSE `std` `TunableProvider` (test-only) | `oxidefs-server/src/tunables.rs`: in-memory provider seeded from `ArcTunables::DEFAULT`, `set()` runs the registered `TunableSet` | `cargo test -p oxidefs-server` green |

**Depends on:** nothing. Pure Rust. **Blocks:** 2, 3.

---

### Phase 2 — Linux kmodule: C shim + sysfs + atomic read  (~3–5 days)

**Goal:** the 7 Phase-1 tunables are real sysfs files under
`/sys/module/oxidefs/parameters/`, load-time-settable, and the kmodule's
Rust engine reads them live.

| # | Item | Deliverable | Exit criteria |
|---|---|---|---|
| 2.1 | `params_arc.c` (new file) | Declares `unsigned int oxidefs_zfs_arc_meta_limit = 65536;` etc. (external linkage), one `module_param_named(zfs_arc_meta_limit, oxidefs_zfs_arc_meta_limit, uint, 0644);` per knob, one `MODULE_PARM_DESC` each. **No `static`** (the existing `params.c` pattern — required for the Rust `extern "C"` binding). | Compiles into `params_arc.o` under the existing Kbuild |
| 2.2 | Kbuild update | `oxidefs-y := oxidefs_main.o params.o params_arc.o` (one line) | `make -C kernel` produces `oxidefs.ko` |
| 2.3 | Rust externs + provider | `oxidefs_main.rs`: extend the `extern "C"` block with the 7 new variables; implement `TunableProvider` for the Linux backend by reading the externs in `get()` and writing through a small `write_param` helper that does `*p = v;` under the same ordering guarantee as `module_param` (Phase-2 writer is the kernel's; our writer is only used for `modprobe`-time seeding and tests) | `cargo build` clean; `nm oxidefs.ko | grep oxidefs_zfs_arc` shows all 7 as `D` (data, external) |
| 2.4 | `modprobe` parity | `sudo modprobe -r oxidefs; sudo modprobe oxidefs zfs_arc_max=1G` | `cat /sys/module/oxidefs/parameters/zfs_arc_max` → `1073741824` |
| 2.5 | Engine read | `ArcCache` constructor takes `&dyn TunableProvider` (new parameter to `Spa`/`DslPool`/`Zfs` — thread through per the Phase-2 engine port in `44_PLAN_KMOD_ENGINE.md`) and reads the 7 knobs at init; `update_from_tunables` is invoked from a `taskq`-style tick (Phase 2 can call it from `ioctl` entry as a cheap check) | A pool created after `echo 256M > …/zfs_arc_max` observes the new target |
| 2.6 | Gate script | `tests/kernel/gate_tunables.sh`: `insmod`, `cat` each param, `echo` a new value, `cat` again, `modprobe zfs_arc_max=…` roundtrip, `rmmod` | `make gate-tunables` green |
| 2.7 | Docs | `oxidefs/README.md` §"Tunables" table (name, default, units, RW/RO, meaning) — generated from the spec table | Table renders |

**Depends on:** Phase 1. **Blocks:** 3.

**Risks & mitigations**

| Risk | Mitigation |
|---|---|
| Rust `extern "C"` static resolves to wrong symbol (name mangling) | Keep the `oxidefs_` prefix convention from `params.c`; add a `nm` assertion in the gate script |
| Writer/reader tear on 64-bit values | Linux: all writers go through `module_param` (kernel serialises). In-process (tests): `TunableProvider::set` runs on a single thread in Phase 2; Phase 3a adds atomics if a concurrent writer appears |
| `module_param_named` name mismatch → "unknown parameter" silently dropped at `modprobe` time | Gate script asserts `dmesg | grep oxidefs` has no "unknown parameter" after `modprobe zfs_arc_max=…` |

---

### Phase 3a — Codegen-driven expansion to the full `zfs`-module set  (~1–2 weeks)

**Goal:** every one of the 370 `module:zfs` tunables in
`data/module-params.json` exists as a sysfs file with the right default,
type, and permission; 36 of them are `custom` and handled in Phase 3b.

| # | Item | Deliverable | Exit criteria |
|---|---|---|---|
| 3.1 | `oxidefs-gen-tunables` (new tool) | Reads `data/module-params.json` (filter `module == "zfs"`, drop `is_call` for this phase); emits (a) `params_zfs.c` with all declarations + `module_param_named` + `MODULE_PARM_DESC`, (b) `tunables_generated.rs` with the `TunableId` enum extensions, `TunableSpec` table, and the `extern "C"` statics. Regenerates idempotently. | `cargo run -p oxidefs-gen-tunables -- --out kernel/oxidefs-kmodule/params_zfs.c --out crates/oxidefs-core/src/tunables_generated.rs` is byte-stable across two runs |
| 3.2 | Commit generated artefacts | `params_zfs.c`, `tunables_generated.rs`, and an updated `Kbuild` (`oxidefs-y := oxidefs_main.o params.o params_arc.o params_zfs.o`) | `make -C kernel` green; `nm oxidefs.ko | grep -c ' D oxidefs_'` ≥ 334 (370 − 36 custom) |
| 3.3 | Gate: sysfs surface parity | `tests/kernel/gate_tunables_full.sh`: for every entry in `module-params.json` (`module:zfs`, `!is_call`), assert `/sys/module/oxidefs/parameters/<name>` exists, has the right `perm` bits, and `cat` returns the documented default | All 334 rows pass |
| 3.4 | Engine wiring (per-subsystem) | For each subsystem that *reads* a tunable in C, add the corresponding `get(id)` call in Rust. Initial mapping (from C `module/zfs`): `arc` (23), `vdev`/`metaslab` (49 + 23), `zio` (10), `dmu`/`dbuf` (11), `zil` (9), `vdev_metaslab`, `l2arc` (15), `dedup` (13), `spa` (11), `vdev_mirror` (5), `vdev_file` (2), `txg` (2), `condense`/`livelist` (12), `mmp` (4), `recv`/`send` (11), `brt` (3), `zevent` (3). Each subsystem gets a small `impl TunableSet` (even if it's just a no-op) so future side-effects have a home. | Each named subsystem has ≥ 1 `get(TunableId::…)` call reachable from its public API; `cargo test --workspace` green |
| 3.5 | `no_std` audit | `cargo build --no-default-features -p oxidefs-core -p oxidefs-zfs` with the generated code | Clean |

**Depends on:** Phase 2 (the C-shim pattern must be proven on 7 knobs
before codegen emits 334 of them). **Blocks:** 3b.

---

### Phase 3b — Custom setters/getters (`is_call: true`, 36 params)  (~1 week)

**Goal:** the 36 `ZFS_MODULE_PARAM_CALL` / `ZFS_MODULE_VIRTUAL_PARAM_CALL`
tunables (e.g. `zfs_arc_max`, `zfs_arc_min`, `zfs_arc_sys_free`,
`zfs_active_allocator`, `zfs_blake3_impl`, `zfs_raidz_impl`,
`spa_slop_shift`, `zfs_mmp_interval`, `zfs_vdev_raidz_impl`, …) behave
like C, including **set-time side-effects**.

Pattern per parameter (C reference: `ZFS_MODULE_PARAM_CALL` in
`include/os/linux/kernel/linux/mod_compat.h`):

1. **C shim** (`params_custom.c`, also codegen-emitted): declare the
   backing variable; use `module_param_call(name, rust_param_set_##name,
   rust_param_get_##name, &oxidefs_##name, perm);`.
2. **Rust setter** (`oxidefs-core/src/tunables_custom.rs` or per-subsystem):
   `impl TunableSet for ArcMaxSet { fn set(&self, new, old) { … } }`
   implementing the C side-effect. Examples to port (from C):
   - `zfs_arc_max` (`arc.c:431`, `param_set_arc_max` in
     `module/os/linux/zfs/arc_os.c`): recompute `arc_meta_limit`,
     `arc_anon_max`, `arc_dnode_limit`, `arc_target`; trigger shrink if
     `arc_size > new`.
   - `zfs_active_allocator` (`arc.c` + `param_set_active_allocator`):
     swap the ARC allocator at runtime; must be re-entrant-safe.
   - `zfs_raidz_impl` / `zfs_blake3_impl` / `icp_*_impl`: select
     algorithm variant; validate against what's compiled in.
   - `spa_slop_shift` (`param_set_slop_shift`): clamp to
     `[MIN_SLOP_SHIFT, MAX_SLOP_SHIFT]`; recompute `spa_slop_size` for
     open pools.
   - `zfs_mmp_interval` (`mmp.c`): validate range, re-arm the interval
     timer.
3. **Rust getter** (where C's getter is non-trivial, e.g.
   `param_get_hrtimeout_slack`): a `fn get(&self) -> TunableValue` on the
   `TunableSet` trait (default: read the backing value).
4. **Registration**: the codegen (3.1) emits a `SETTERS: &[TunableId; 36]`
   table mapping id → `&dyn TunableSet`; the Linux provider's `set()`
   path: write backing value → if `set.is_some()` call `set()`.

| # | Item | Exit criteria |
|---|---|---|
| 3b.1 | Port the 5 highest-traffic setters (`zfs_arc_max`, `zfs_arc_min`, `zfs_arc_sys_free`, `zfs_active_allocator`, `zfs_raidz_impl`) | Each has a Rust `TunableSet` impl + unit test that asserts the C-visible side-effect (e.g. after `set(ArcMax, 1<<30)`, `ArcCache::target() == 1<<30`) |
| 3b.2 | Port the remaining 31 | Same, but grouped by subsystem (arc 8, vdev 6, spa 3, mmp 3, icp 4, misc 7) |
| 3b.3 | Gate: setter side-effect parity | For each of the 5 in 3b.1: a script that (a) reads the derived value before, (b) writes the tunable, (c) reads the derived value after, and asserts the C-predicted transition (the expected values are captured once from the C module and committed to `tests/golden/tunable_side_effects.json`) | All 5 pass |

**Depends on:** Phase 3a. **Blocks:** 4.

---

### Phase 4 — `spl`-module params + load-time defaults + docs  (~2–3 days)

| # | Item | Exit criteria |
|---|---|---|
| 4.1 | 17 `spl`-module tunables (e.g. `spl_sched_min`, `spl_taskq_kick`, `spl_kmem_alloc_spare`, …) | Same codegen pipeline, `module == "spl"` filter; gate script asserts sysfs surface |
| 4.2 | Load-time default override | `oxidefs` `InPlaceModule::init` (or a C `module_init` hook) reads `kernel_command_line()` / `modinfo` to seed any `TunableProvider` value that was passed as a modprobe arg — this is the **Linux-specific** half of the "set at modprobe" requirement. (The `module_param` machinery already applies the value to the C variable before `init` runs for scalar params; for `custom` params the setter runs at that time, so this is mostly verification + a few late-bind side-effects.) | `modprobe oxidefs zfs_arc_max=1G zfs_raidz_impl=avx2` leaves both at the new values after `init` |
| 4.3 | `--list-tunables` CLI (FUSE side) | `oxidefs-fuse` prints the full spec table (name, default, perm, desc) for operator docs; output is diffable against `modinfo oxidefs` |
| 4.4 | `man`-page / README | `oxidefs/README.md` §"Tunables" generated from the spec table; `modinfo oxidefs` output documented | |

**Depends on:** Phase 3b.

---

### (Out of scope, tracked separately)

- **FreeBSD / `module-params.json` `module:freebsd` (5 entries)** — no
  plan; the `TunableProvider` trait is OS-agnostic so a FreeBSD backend
  can be added later without touching the engine.
- **`/proc`-style listing** — `modinfo oxidefs` already gives the
  equivalent for an operator; a dedicated `/proc/oxidefs/parameters` is
  not planned (sysfs is the canonical location, matching C).
- **Per-pool or per-dataset overrides** — C ZFS has no such thing for
  module params (dataset-level knobs are properties, handled by the
  `SET_PROP` ioctl, which is a separate work item in
  `44_PLAN_KMOD_ENGINE.md`).

---

## 7. File / symbol inventory (what gets created or modified)

| Path | Action | Phase |
|---|---|---|
| `oxidefs/crates/oxidefs-core/src/tunables.rs` | **new** — `TunableId`, `TunableSpec`, `TunableValue`, `TunableSet`, `TunableProvider` | 1 |
| `oxidefs/crates/oxidefs-core/src/lib.rs` | modify — `pub mod tunables;` | 1 |
| `oxidefs/crates/oxidefs-core/src/tunables_generated.rs` | **new** (codegen output) | 3a |
| `oxidefs/crates/oxidefs-kernel/src/backend.rs` | modify — `fn tunables()` on `KernelServices` | 1 |
| `oxidefs/crates/oxidefs-zfs/src/arc/mod.rs` | modify — `ArcCache::update_from_tunables`, take `&dyn TunableProvider` in ctor | 1, 2 |
| `oxidefs/crates/oxidefs-zfs/src/arc/tunable_set.rs` | **new** — `impl TunableSet for ArcTunableSet` | 1 |
| `oxidefs/crates/oxidefs-server/src/tunables.rs` | **new** — `std` in-memory provider | 1 |
| `oxidefs/tools/oxidefs-gen-tunables/` | **new** — codegen tool (reads `data/module-params.json`) | 3a |
| `oxidefs/kernel/oxidefs-kmodule/params_arc.c` | **new** (7 knobs) | 2 |
| `oxidefs/kernel/oxidefs-kmodule/params_zfs.c` | **new** (codegen, ~334 knobs) | 3a |
| `oxidefs/kernel/oxidefs-kmodule/params_custom.c` | **new** (codegen, 36 knobs + setter trampoline) | 3b |
| `oxidefs/kernel/oxidefs-kmodule/params_spl.c` | **new** (codegen, 17 knobs) | 4 |
| `oxidefs/kernel/oxidefs-kmodule/oxidefs_main.rs` | modify — extend `extern "C"` block, implement `TunableProvider` for the Linux backend | 2 |
| `oxidefs/kernel/oxidefs-kmodule/Kbuild` | modify — add new `.o` files to `oxidefs-y` | 2, 3a, 3b, 4 |
| `oxidefs/tests/kernel/gate_tunables.sh` | **new** | 2 |
| `oxidefs/tests/kernel/gate_tunables_full.sh` | **new** | 3a |
| `oxidefs/tests/golden/tunable_side_effects.json` | **new** (captured from C) | 3b |
| `oxidefs/Makefile` | modify — `gate-tunables`, `gate-tunables-full` targets | 2, 3a |
| `oxidefs/README.md` | modify — §"Tunables" | 2, 4 |

---

## 8. Dependency graph

```
Phase 1  (ABI + registry + trait + ArcTunableSet)
   │
   ├─→ Phase 2  (Linux C shim + sysfs + 7 knobs + gate)
   │        │
   │        └─→ Phase 3a  (codegen → 334 scalar knobs + per-subsystem wiring)
   │                 │
   │                 └─→ Phase 3b  (36 custom setters/getters)
   │                          │
   │                          └─→ Phase 4  (spl params, load-time, docs)
   │
   └─→ (44_PLAN_KMOD_ENGINE.md Part B) — the engine port is the main
       consumer of `TunableProvider`; it may start in parallel with
       Phase 2 using the Phase-1 `std` provider, and switch to the
       Linux provider once Phase 2 lands.
```

Nothing in Phases 1–4 blocks the FUSE path: the FUSE backend keeps
using the `std` provider (Phase 1 item 1.6) throughout, so the
`oxidefs-fuse` test suite stays green at every step.

---

## 9. Testing strategy

| Level | What | Where |
|---|---|---|
| Unit | `TunableSpec` table matches `module-params.json` (name, type, default, perm, desc) — generated test in `oxidefs-core` | `cargo test -p oxidefs-core` |
| Unit | Each `TunableSet::set` impl: valid transition, invalid transition (Err, state unchanged), idempotent re-set | `cargo test -p oxidefs-zfs` |
| Unit | Codegen determinism: two runs produce byte-identical output | `cargo test -p oxidefs-gen-tunables` |
| Integration (userspace) | `std` provider: `set()` on each of the 7 Phase-1 knobs → derived limits update correctly | `cargo test -p oxidefs-server` |
| Integration (kernel) | `gate_tunables.sh`: insmod / cat / echo / modprobe-arg / rmmod roundtrip on the 7 knobs | `make gate-tunables` (root) |
| Integration (kernel, full) | `gate_tunables_full.sh`: all 334 scalar knobs exist with right perm + default | `make gate-tunables-full` (root) |
| Parity | `tunable_side_effects.json`: 5 high-traffic custom setters produce the C-predicted derived-state transition | `make parity-tunables` (root) |
| Regression | Full workspace build + test stays green after every phase | `make build test` |

---

## 10. Open questions / decisions to confirm

1. **`zfs_arc_max` default.** C default is `0` (= "use
   `arc_sys_memlimit()`"), which is machine-dependent. `oxidefs` can
   either (a) keep `0` and have the `TunableSet` resolve it at init to
   `physmem / 2` (matches C), or (b) pick a fixed default. **Recommend
   (a)** — it's what C does and keeps `modinfo` output identical.
2. **`zfs_active_allocator` values.** C accepts `"kernel"`, `"malloc"`,
   and (if built) `"jemalloc"`. `oxidefs` only has the `kernel`
   allocator in Phase 2; the setter should accept only `"kernel"` and
   return `EINVAL` for others until the others exist. Confirm.
3. **Permission of RO params.** C uses `ZMOD_RO = 0444` for a handful of
   params (e.g. `zfs_arc_dirty_limit_percent` in some trees). Mirror
   exactly what `module-params.json` says (the `perm` field is
   `ZMOD_RW` for all 370 `zfs`-module entries in the current JSON —
   verify no drift before Phase 3a).
4. **`scope` prefix on sysfs.** On Linux, `ZFS_MODULE_PARAM` ignores the
   `scope` argument (see the macro: it's only used in the `_Static_assert`
   and as the FreeBSD sysctl path). `oxidefs` should do the same — the
   sysfs leaf is `name_prefix ## name`. Confirm we don't want to
   experiment with `zfs_arc/`-style subdirectories (would break C
   parity; **recommend no**).
5. **Concurrent `TunableSet::set` from sysfs.** The kernel serialises
   writes to a single sysfs file, but two *different* tunables with
   interdependent side-effects (e.g. `zfs_arc_max` and
   `zfs_arc_meta_limit`) could race. C handles this with the ARC lock;
   `oxidefs` should take the same engine lock in the setter. Confirm the
   lock is available to the setter (it is, once the engine port in
   `44_PLAN_KMOD_ENGINE.md` lands).

---

## 11. Definition of done (whole plan)

- [ ] `cargo build --workspace` clean, `cargo test --workspace` green.
- [ ] `modinfo oxidefs` lists ≥ 370 parameters with the C-matching
      names, defaults, and descriptions.
- [ ] `ls /sys/module/oxidefs/parameters/ | wc -l` ≥ 370 (after Phase 4
      including the 17 `spl` params).
- [ ] `modprobe oxidefs <name>=<value>` works for every RW param;
      `echo <value> > /sys/module/oxidefs/parameters/<name>` works for
      every RW param.
- [ ] The 5 high-traffic custom setters produce C-predicted
      derived-state transitions (golden-file parity).
- [ ] The `oxidefs-server` engine observes tunable changes through
      `TunableProvider` without any sysfs dependency.
- [ ] `gate_tunables.sh`, `gate_tunables_full.sh`, and
      `parity-tunables` are part of `make test` / CI.
- [ ] `README.md` §"Tunables" is current and generated from the spec
      table.