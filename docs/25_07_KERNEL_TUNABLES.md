# 25.07 — Kernel Tunables Completion: full sysfs, engine threading, spl, /proc, load-time override

> **Goal:** complete the kernel-module tunable surface so the full OpenZFS
> 2.4.x tunable set is exposed + functional — the full sysfs
> (`/sys/module/oxidefs/parameters/<name>`) for all 334 scalar + 36 custom
> knobs, the **engine threading** (every knob C reads actually drives the
> engine — no silent no-ops), the 17 `spl` tunables, the `--list-tunables`
> CLI + load-time default override (`insmod oxidefs.ko zfs_arc_max=…`), and
> the `/proc/oxidefs/parameters` listing. Phase 1 (ABI + 7 MVP knobs) ✅,
> Phase 2 (C-shim on 2 knobs) partial, Phase 3 (334 + 36 codegen) ✅,
> Phase 4 (17 spl) partial — this doc closes the residual.
>
> **Retires (95_ register):** **P2.19** (params sysfs + engine threading —
> "C-shim proven on 2 knobs; ARC knobs not yet in sysfs"), **P2.21** (17
> `spl` tunables — the `--list-tunables` CLI + load-time override pending),
> **P4.4** (`/proc/oxidefs/parameters` listing), and the `13.05` Phase 3.4
> engine-wiring residual (the per-subsystem `get(id)` calls).
>
> **Prereq:** Phase 1 (P2.18 ✅, the ABI + 7 MVP knobs), Phase 3 (P2.20 ✅,
> the 334 scalar + 36 custom setter codegen), the C-shim pattern (P2.19's
> 2-knob proof ✅).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **Phase 1 ✅** (P2.18) — the tunable ABI + 7 MVP ARC knobs
  (`zfs_arc_max`/`min`/`sys_free`/`meta_limit`/…).
- **Phase 2 partial** (P2.19) — the C-shim pattern is **proven on 2 knobs**
  (the `params.c` in `kernel/oxidefs-kmodule/` exists, ✅); the ARC knobs
  are **not yet in sysfs**.
- **Phase 3 ✅** (P2.20) — the 334 scalar knobs + 36 custom setters are
  codegen'd (the "C-shim pattern must be proven on 7 knobs before codegen
  emits 334" gate is met).
- **Phase 4 partial** (P2.21) — the 17 `spl` tunable specs are codegen'd;
  the `--list-tunables` CLI + the load-time default override are **pending**.
- **The C-shim substrate** — `kernel/oxidefs-kmodule/params.c` (the sysfs
  `parameters/` shim, the 2-knob proof). The `13.05` Phase 3.4 engine
  threading (the per-subsystem `get(TunableId::…)` calls — the "each named
  subsystem has ≥ 1 `get()` call reachable from its public API" gate) is the
  residual.
- **The `18.11` TASKQ_DISPATCH_PLAN** — the `taskq` substrate (the `spl`
  `taskq` tunable's engine home; cross-ref).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| ARC knobs (the 7 MVP + the rest) | `module/zfs/arc.c` — the `zfs_arc_max`/`zfs_arc_min`/`zfs_arc_sys_free`/`zfs_arc_meta_limit`/`zfs_arc_dirty_limit_percent` (:445) module params, `arc_adjust_tunables` (the knob → behavior wiring) |
| the 334 scalar + 36 custom | `module/zfs/*.c` + `module/spl/*.c` — the `module_param` / `ZMODULE_PARAM` declarations (the `13.05` Phase 3a/3b codegen's oracle) |
| the 17 `spl` tunables | `module/spl/` — the `spl` module params (the `taskq` delay, the `spl_kmem`/`spl_kmem_cache` params, the `13.05` Phase 4) |
| `/proc/oxidefs/parameters` | the `spl` proc listing (C `spl` proc + the `13.05` P4.4 row) |
| load-time override | the Linux module-param mechanism (`insmod oxidefs.ko <name>=<val>`) — the `13.05` Phase 4 |

> **Note:** the `module/spl/` listing returned empty for `tunable`/`taskq`
> in this grep — the `spl` tunables + `taskq` are in the `spl` module (the
> `18.11` TASKQ_DISPATCH_PLAN is the `taskq` substrate; the `13.05` Phase 4
> is the 17 `spl` spec). The C oracle for the `spl` set is the `module/spl/`
> `module_param` declarations.

---

## 3. Scope

**In scope:**

1. **Full sysfs** — all 7 MVP ARC knobs + the 334 scalar + 36 custom setter
   set, exposed as `/sys/module/oxidefs/parameters/<name>` files via the
   `params.c` shim (the 2-knob proof extended to the whole set, codegen-driven
   emission, not hand-written).
2. **Engine threading** — every knob C reads gets a real `get()` call in the
   engine (the `13.05` Phase 3.4 mapping: `arc` (23), `vdev`/`metaslab` (49
   + 23), `zio` (10), `dmu`/`dbuf` (11), `zil` (9), `l2arc` (15), `dedup`
   (13), `spa` (11), `vdev_mirror` (5), `vdev_file` (2), `txg` (2),
   `condense`/`livelist` (12), `mmp` (4), `recv`/`send` (11), `brt` (3),
   `zevent` (3)). Each subsystem gets a small `impl TunableSet` (even if it's
   just a no-op) so future side-effects have a home.
3. **The 17 `spl` tunables** — in the kmod (the `taskq` delay, the
   `spl_kmem`/`spl_kmem_cache` params, the `18.11` TASKQ_DISPATCH substrate).
4. **`--list-tunables` CLI + load-time default override** — the
   `insmod oxidefs.ko zfs_arc_max=…` mechanism + the `opool`/`ofs`
   `--list-tunables` verb (the C `zfs list` tunable list).
5. **`/proc/oxidefs/parameters`** — the `spl` proc listing (the C `spl` proc;
   the `13.05` P4.4 row — **in-scope** because C has it + the 25_10 sweep
   enumerates `/proc` entries).
6. **Tests** (see §5).

**Out of scope:**

- The **per-pool / per-dataset tunable overrides** (P4.5 — "dataset-level
  knobs are properties, handled by the `SET_PROP` ioctl" — separate work
  item, the 25_11 property surface is the substrate).
- The **FreeBSD port** (P4.3 — tracked separately).

---

## 4. Steps (in order)

### Step 1 — full sysfs (the `params.c` shim extension)

- **What:** extend the 2-knob `params.c` proof to the whole set (the 7 MVP
  ARC + the 334 scalar + 36 custom). The emission is codegen-driven (the
  `13.05` Phase 3a/3b codegen already emits the 334 + 36 — the `params.c`
  emission is the same codegen, a `sysfs` backend). Each knob is a
  `/sys/module/oxidefs/parameters/<name>` file (the `module_param`
  declaration → the sysfs `attributes_group`).
- **Where:** `kernel/oxidefs-kmodule/params.c` (the shim — the 2-knob proof
  extended), `kernel/oxidefs-kmodule/oxidefs_main.rs` (the module param
  registration), the codegen (the `13.05` Phase 3a/3b codegen — a `sysfs`
  backend).
- **Tests:** a sysfs cell (the `make matrix` live-kernel bar, 25_06 E5 —
  `insmod` → `ls /sys/module/oxidefs/parameters/` → all 334 + 36 + 7 knobs
  present); a read/write cell (a knob is readable + writable via sysfs).

### Step 2 — engine threading (the `get()` calls)

- **What:** every knob C reads gets a real `get()` call in the engine. The
  `13.05` Phase 3.4 mapping (the per-subsystem `get(TunableId::…)` calls).
  The 7 MVP ARC knobs (`zfs_arc_max`/`min`/`sys_free`/`meta_limit`/…) drive
  the ARC (`arc/mod.rs`); the `zfs_raidz_impl` drives the RAID-Z executor
  (`spa/executor.rs`); the `zfs_active_allocator` drives the allocator. The
  36 custom setters: each must have ≥ 1 reachable `get()` site or be
  documented no-op.
- **Where:** `crates/oxidefs-zfs/src/arc/mod.rs` (the ARC knobs),
  `crates/oxidefs-zfs/src/spa/` (the `vdev`/`metaslab`/`spa` knobs),
  `crates/oxidefs-zfs/src/zil/` (the `zil` knobs), the `13.05` §3.4
  mapping table (the per-subsystem `impl TunableSet`).
- **Tests:** a knob-behavior cell (set `zfs_arc_max` → the ARC evicts to the
  new limit; the `arc/mod.rs` behavior changes); the 36-custom-setter audit
  (each has a reachable `get()` or a documented no-op).

### Step 3 — the 17 `spl` tunables

- **What:** the 17 `spl` tunables in the kmod (the `taskq` delay, the
  `spl_kmem`/`spl_kmem_cache` params). The `18.11` TASKQ_DISPATCH substrate
  is the `taskq` engine home. The `13.05` Phase 4 (the 17 `spl` spec).
- **Where:** `kernel/oxidefs-kmodule/` (the `spl` module params),
  `crates/oxidefs-zfs/src/` (the `taskq` dispatch, the `18.11` substrate),
  the codegen (the `13.05` Phase 4).
- **Tests:** a `taskq` cell (the `taskq` delay knob → the dispatch delay
  changes; the `18.11` TASKQ_DISPATCH cell).

### Step 4 — `--list-tunables` CLI + load-time default override

- **What:** the `--list-tunables` CLI verb (the `opool`/`ofs` `--list-tunables`
  → the C `zfs list` tunable list) + the load-time default override
  (`insmod oxidefs.ko zfs_arc_max=…` — the Linux module-param mechanism).
- **Where:** `commands/opool/src/` + `commands/ofs/src/` (the
  `--list-tunables` verb), `kernel/oxidefs-kmodule/oxidefs_main.rs` (the
  module-param override), `crates/oxidefs-ioctl/` (the `--list-tunables`
  wire).
- **Tests:** a `--list-tunables` cell (the CLI output → the C `zfs list`
  tunable list, byte-parity pin); a load-time-override cell (`insmod
  oxidefs.ko zfs_arc_max=…` → the knob is set on load).

### Step 5 — `/proc/oxidefs/parameters`

- **What:** the `spl` proc listing (the C `spl` proc + the `13.05` P4.4
  row). The `/proc/oxidefs/parameters` file → the tunable set (the
  read-only listing).
- **Where:** `kernel/oxidefs-kmodule/` (the proc listing),
  `crates/oxidefs-zfs/src/` (the tunable-set enumeration).
- **Tests:** a `/proc` cell (`cat /proc/oxidefs/parameters` → the tunable
  set, byte-parity pin vs the C `spl` proc).

### Step 6 — no-regression gate

- **What:** the `make matrix` on 6.18 + 7.2 (the `13.04` matrix, the
  `build-run.log` + `build-7.2.4-arch1-2.log` evidence). The `cargo test
  --workspace` + the `--features no_std` + `--features zstd` builds. The
  `userspace-kernel` cell (the 22-plan's userspace-kernel unit tests).
- **Where:** the full test suite + the `kernel/` build matrix.

---

## 5. Green gate

- **L4:** the sysfs cell (all knobs present + read/write), the
  knob-behavior cell (the `zfs_arc_max` → ARC evict), the 36-custom-setter
  audit, the `taskq` cell, the `--list-tunables` byte-parity pin, the
  load-time-override cell, the `/proc` cell — all green.
- **L1:** the `/sys/module/oxidefs/parameters/` + `/proc/oxidefs/parameters`
  byte-parity vs the C `zfs list` tunable list (the live-C oracle).
- **Live-kernel bar (Wedge discipline):** the `make matrix` on 6.18 + 7.2 —
  the sysfs + `/proc` cells, `timeout`-bounded + dmesg-checked + the
  supervised-run protocol (25_06 E5's substrate).
- **Register closure:** `95_` P2.19 / P2.21 / P4.4 → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| a knob wired to the wrong engine call (a silent perf bug) | each wiring step gets a behavior test (Step 2: the `zfs_arc_max` → ARC evict cell); the 36-custom-setter audit (Step 2) pins each to a reachable `get()` or a documented no-op. |
| the codegen'd `params.c` is a build break on one kernel tree (the 334 + 36 emission) | the `13.04` §231 note (the `compat::misc` isolates the vtable; a per-tree `#[cfg]` branch, a 1-file change); the `make matrix` on 6.18 + 7.2 (Step 6) is the regression net. |
| a knob that C reads is a silent no-op in OX (the `13.05` Phase 3.4 gate is not met) | the per-subsystem `get()` audit (Step 2) — each named subsystem has ≥ 1 reachable `get()` site or a documented no-op; the behavior cell pins the MVP ARC knobs. |
| the `spl` tunables touch the `taskq` (a concurrency surface) | the `18.11` TASKQ_DISPATCH substrate is the `taskq` home; the `taskq` cell (Step 3) pins the delay behavior. |
| the `/proc` listing is a perf regression (a `/proc` read allocates) | the `/proc` listing is a read-only enumeration (no allocation in the hot path); the 18.06/18.07 kernel-heap constraints are the substrate (the listing allocates from the pool allocator, not the kernel heap). |

---

## 7. Cross-references

- `13.05_PLAN_KMOD_TUNABLES.md` — the Phase 1–4 roadmap, the Phase 3.4
  engine-threading mapping, the 17 `spl` spec (the source plan).
- `13.04_PLAN_KMOD_ENGINE.md` — the E0 compat + the `make matrix` substrate
  (the live-kernel bar).
- `18.11_TASKQ_DISPATCH_PLAN.md` — the `taskq` substrate (the `spl`
  `taskq` tunable's engine home).
- `95_MISSING_FEATURES_PRIORITY.md` — P2.18 / P2.19 / P2.20 / P2.21 (the
  tunable rows), P4.4 (the `/proc` listing), P4.5 (the per-pool/dataset
  override, out of scope).
- **25_06** (kmod E2–E5) — the `make matrix` live-kernel bar (the sysfs +
  `/proc` cells are E5's substrate).
- **25_10** (hardening) — the `--list-tunables` byte-parity pin (the
  live-C oracle), the `/proc` enumeration (the sweep).
