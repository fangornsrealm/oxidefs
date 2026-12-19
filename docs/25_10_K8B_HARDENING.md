# 25.10 — K8b Hardening: errno/message parity sweep, `status` field-parity, README, CI, fuzzing

> **Goal:** close the K8b hardening & docs gate — the exhaustive
> errno/message parity sweep (every out-of-scope surface returns the
> C-exact errno + text at the ioctl boundary), the `zpool status` error-
> state field-for-field parity, the README quickstart, the CI for the
> parity harness, and the fuzzing harness (nvlist codec + `zfs_cmd_t` size
> invariance). The NotSupported *boundary* is ✅ (95_ P2.2); the *sweep*
> (the exhaustive part) + the status field-parity + the docs + the CI +
> the fuzz are the gap.
>
> **Retires (95_ register):** **P2.2** (errno/message parity sweep —
> "NotSupported boundary done; parity sweep pending"), **P2.3**
> (`zpool status` error states — OFFLINE/FAULTED/degraded, field-for-
> field), **P2.4** (README quickstart), **P2.5** (CI for the parity
> harness — the `make parity` target exists; the CI workflow is missing),
> **P2.6** (fuzzing — nvlist codec + `zfs_cmd_t` size invariance).
>
> **Prereq:** K0–K9 (all ✅ green). The 25_ series is the substrate (the
> sweep enumerates every surface 25_01–25_08 + 25_11/25_12 land).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **The NotSupported boundary is ✅** (95_ P2.2: "partial (NotSupported
  boundary done; parity sweep pending)"). The `13.04` adapter: the
  not-yet-supported set → `-ENOTSUP` (a *different* errno so the K1 gate's
  44×`ENOSYS` assertion still holds, `13.04` :46-48). The boundary is
  there; the *exhaustive sweep* (every surface × every device-state → the
  C-exact errno + text) is the gap.
- **The `zpool status` error states** — 95_ P2.3: "partial (states render;
  not field-for-field)". The 11-state names: the 95_ P2.32 note says the
  **7-state set + RESILVERING/REPAIRING overlays is the correct C parity**
  (C has no such `vdev_state_t` values; `pool.rs:430-448`, the
  `k78_leaf_overlay_*` tests) — the *state names* are C-parity; the
  **field-for-field** (the OFFLINE/FAULTED/degraded *fields*, the
  fault-timestamps, the `not present` vs `UNAVAIL` text) is the gap.
- **The README quickstart** — 95_ P2.4: "pending" (the build/load/run MVP
  ops on both backends; the K8b #3 / the `02` item 6 gate).
- **The CI** — 95_ P2.5: "partial (`make parity` targets done; no CI
  workflow)". The `make parity [BACKEND=…] [--interop]` target exists
  (`tests/parity/run.sh` + the Makefile); the CI workflow (the matrix of
  {oxide,zfs}×{D,S,X,P} + the supervised-C cells) is missing.
- **The fuzzing** — 95_ P2.6: "pending" (the nvlist codec + the
  `zfs_cmd_t` size invariance). The `24_AVL_BUG_NOTE.md` is the precedent
  (a fuzz-discovered AVL bug — the motivation).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| the errno/message parity sweep | `module/zfs/zfs_ioctl.c` (the `zfs_ioc_*` dispatch + the errno paths: the `EFAULT` on a bad ptr :1375/:1443, the `ENOTTY` on a non-ZFS fd, the `ENOSYS`/`ENOTSUP` on a not-yet-supported code), `lib/libzfs/` (the libzfs errno → text mapping, the `zpool`/`zfs` CLI's stderr text) |
| the `zpool status` field-parity | `lib/libzfs/libzfs_status.c` (the `zpool_status` rendering: the OFFLINE/FAULTED/degraded states, the leaf fields, the `not present` vs `UNAVAIL` text, the fault-timestamps), `module/zfs/vdev.c` (the `vdev_state_t` enum + the `vdev_aux` aux text) |
| the `zfs_cmd_t` size invariance | `include/sys/fs/zfs.h` (the `zfs_cmd_t` struct — the 13744 B, the `tests/abi` golden probe's oracle) |
| the nvlist codec | `module/nvpair/nvpair.c` (the `nvlist_*` API, the nvlist wire format) + the K1 char-device path (the ioctl nvlist bytes) |

> **The sweep oracle:** the C `zfs_ioctl.c` dispatch + the `lib/libzfs/`
> CLI stderr text are the oracle for the errno + message parity. The
> `tests/abi` golden probe (the P1.29 ✅ wire-struct verification) is the
> `zfs_cmd_t` size-invariance oracle.

---

## 3. Scope

**In scope:**

1. **The errno/message parity sweep** — a table-driven test enumerating
   every `IocCmd` + every refused property/flag × every device-state
   (absent device, non-oxidefs device, oxidefs not-yet-implemented) → the
   C behavior (the C-exact errno + text). The 25_06 E5 in-kernel errno
   table is the cross-check (the userspace version is here).
2. **The `zpool status` field-parity** — the OFFLINE/FAULTED/degraded
   states field-for-field (the `zpool_status` rendering, the leaf fields,
   the `not present` vs `UNAVAIL` text, the fault-timestamps). The 7-state
   + RESILVERING/REPAIRING overlays is the C parity (the 95_ P2.32 note) —
   do NOT chase non-existent C states.
3. **The README quickstart** — the build/load/run MVP ops on both backends
   (the `02` item 6 gate).
4. **The CI for the parity harness** — the `make parity [BACKEND=…]
   [--interop]` target exists; the CI workflow is the gap (the matrix of
   {oxide,zfs}×{D,S,X,P} + the supervised-C cells as a manual/nightly job).
5. **The fuzzing** — the nvlist codec + the `zfs_cmd_t` size invariance
   (the libFuzzer/cargo-fuzz target over the nvlist parse + the ioctl wire
   decode; the oracle = no-crash + errno in {EINVAL, EFAULT, ENOTTY,
   ENOSYS, EPERM}).
6. **Tests** (see §5).

**Out of scope:**

- The **engine** (the surfaces 25_01–25_08 + 25_11/25_12 land — the sweep
  enumerates them, but the engine is their job).
- The **in-kernel errno table** (25_06 E5's job — the cross-check; the
  userspace version is here).

---

## 4. Steps (in order)

### Step 1 — the errno/message parity sweep

- **What:** a table-driven test enumerating every `IocCmd` + every refused
  property/flag × every device-state (absent device, non-oxidefs device,
  oxidefs not-yet-implemented) → the C behavior (the C-exact errno + text).
  The C `zfs_ioctl.c` dispatch + the `lib/libzfs/` CLI stderr text are the
  oracle.
- **Where:** `tests/parity/` (the errno-sweep driver — the table-driven
  test), `crates/oxidefs-ioctl/` (the `IocCmd` enum — the 43+ codes),
  `commands/opool/src/` + `commands/ofs/src/` (the CLI stderr text — the
  C-exact text), `crates/oxidefs-kmod-adapter/src/dispatch.rs` (the in-
  kernel errno — the 25_06 E5 cross-check).
- **The table:** for each `IocCmd` × device-state → the C errno + the C
  text (e.g. `zpool status` on a nonexistent pool → `cannot open 'x': no
  such pool` rc 1; the `ZFS_IOC_*` on a non-oxidefs device → `ENOTTY`; the
  not-yet-implemented `ZFS_IOC_*` on an oxidefs device → `ENOTSUP` with C's
  text).
- **Tests:** the errno-sweep cell (the table-driven test — every `IocCmd`
  × device-state → the C errno + text, byte-pinned).

### Step 2 — the `zpool status` field-parity

- **What:** the OFFLINE/FAULTED/degraded states field-for-field (the
  `zpool_status` rendering, the leaf fields, the `not present` vs `UNAVAIL`
  text, the fault-timestamps). The 7-state + RESILVERING/REPAIRING overlays
  is the C parity (the 95_ P2.32 note) — do NOT chase non-existent C
  states.
- **Where:** `crates/oxidefs-user/src/pool.rs` (the `zpool status`
  rendering — the `:430-448` state set + the `:796-849` sections), the
  `lib/libzfs/libzfs_status.c` oracle.
- **The fixture:** a C-created degraded/failed/offline pool → C `zpool
  status` vs OX `opool status`, byte-diff (the field-for-field parity).
- **Tests:** the status-field-parity cell (the C-created degraded/
  failed/offline pool → the `opool status` rendering is byte-parity with
  the C `zpool status`).

### Step 3 — the README quickstart

- **What:** the build/load/run MVP ops on both backends (the `02` item 6
  gate). The README: the prerequisites, the build (`cargo` + the kernel),
  the load (the kmod), the create (a pool), the MVP op set on both backends
  (the `ofs`/`opool` CLI), the known-divergences pointer to 25_13.
- **Where:** `README.md` (the quickstart section), the `25_13`
  out-of-scope + divergences register (the known-divergences pointer).
- **Tests:** a README-quickstart cell (the build + load + run MVP ops on
  both backends — the `make` + `cargo` + `insmod` + `opool`/`ofs` CLI,
  the quickstart is reproducible).

### Step 4 — the CI for the parity harness

- **What:** the CI workflow (the `make parity [BACKEND=…] [--interop]`
  target exists; the workflow is the gap). The matrix of {oxide,zfs}×
  {D,S,X,P} + the supervised-C cells as a manual/nightly job (the Wedge
  discipline — the live-C cells are manual dispatch, not a regular CI job).
- **Where:** the CI config (the GitHub Actions or equivalent), `tests/
  parity/run.sh` (the `make parity` target — the substrate), the `02`
  item 6 gate.
- **The workflow:** the build (the workspace + `--features no_std` +
  `--features zstd`) + the 22 userspace-kernel unit tests (the `22_PLAN`)
  + the parity harness D/S rows (both backends) as a regular job + the
  X/P/I rows + the live-C cells as a manual dispatch job (the Wedge-
  protocol runbook in the workflow file).
- **Tests:** the CI cell (the CI workflow runs the build + the unit tests +
  the D/S rows (both backends) + the X/P/I rows (manual) — the CI is
  reproducible).

### Step 5 — the fuzzing

- **What:** the fuzzing harness (the nvlist codec + the `zfs_cmd_t` size
  invariance). The libFuzzer/cargo-fuzz target over the nvlist parse + the
  ioctl wire decode; the oracle = no-crash + errno in {EINVAL, EFAULT,
  ENOTTY, ENOSYS, EPERM}. The `24_AVL_BUG_NOTE.md` is the precedent (a
  fuzz-discovered AVL bug — the motivation).
- **Where:** the fuzz harness (the libFuzzer/cargo-fuzz target), `crates/
  oxidefs-ioctl/` (the nvlist parse + the ioctl wire decode — the fuzz
  target), the `tests/abi` golden probe (the `zfs_cmd_t` size-invariance
  oracle).
- **The corpus:** the nvlist wire format (the K1 char-device path — the
  ioctl nvlist bytes) + the `zfs_cmd_t` 13744 B (the `tests/abi` golden
  probe) + the AVL fuzz corpus (the `24_AVL_BUG_NOTE`).
- **Tests:** the fuzz cell (the libFuzzer/cargo-fuzz target runs for 1h —
  no-crash + the errno in the allowed set; the `zfs_cmd_t` size-invariance
  golden pin).

### Step 6 — no-regression gate

- **What:** the D/S/X/P/I harness rows + the O-matrix L-bars + the
  `no_std`/`zstd` feature builds all stay green. The sweep + the status
  field-parity + the README + the CI + the fuzz are *additive* (a new
  test, a new rendering, a new doc, a new workflow, a new fuzz target) —
  the existing gates are unchanged.
- **Where:** the full test suite + the CI.

---

## 5. Green gate

- **L4:** the errno-sweep cell, the status-field-parity cell, the
  README-quickstart cell, the CI cell, the fuzz cell — all green.
- **L1:** the `zpool status` field-parity (the C-created degraded/
  failed/offline pool → the `opool status` rendering is byte-parity with
  the C `zpool status`) — the O-matrix domain (the `status` row, add the
  field-parity sub-rows).
- **Live-C bar (Wedge discipline):** the live-C cells (the supervised-C
  session, `timeout`-bounded, dmesg-checked) — the manual/nightly CI job
  (the Wedge-protocol runbook in the workflow file).
- **Fuzz gate:** the 1h fuzz run (no-crash + the errno in the allowed set)
  — the nightly CI job.
- **Register closure:** `95_` P2.2 / P2.3 / P2.4 / P2.5 / P2.6 → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the errno-sweep table is large (every `IocCmd` × device-state) | the table is mechanical (the `IocCmd` enum × 3 device-states); the C oracle (`zfs_ioctl.c` + `lib/libzfs/`) is the reference; the `25_06` E5 in-kernel errno table is the cross-check (Step 1). |
| the status field-parity chases non-existent C states (the 95_ P2.32 note) | the 7-state + RESILVERING/REPAIRING overlays is the C parity (the 95_ P2.32 note: "C has no such `vdev_state_t` values"); do NOT chase the 11-state names (Step 2). |
| the README quickstart promises unimplemented features | every claim cross-referenced to a `95_` row (the known-divergences pointer to `25_13`); the README-quickstart cell (the build + load + run MVP ops) is reproducible (Step 3). |
| the CI live-C cells are a cost (a supervised-C session is expensive) | the live-C cells are a manual/nightly job (the Wedge-protocol runbook in the workflow file), not a regular CI job (Step 4); the D/S rows (both backends) are the regular job. |
| the fuzz target is a new surface (a false-positive crash) | the oracle is no-crash + the errno in the allowed set (the `24_AVL_BUG_NOTE` is the precedent — a real bug); the 1h run gate (Step 5) pins it; the `zfs_cmd_t` size-invariance golden pin (the `tests/abi` oracle) is the reference. |
| the sweep + the 25_06 E5 in-kernel errno table diverge | the 25_06 E5 in-kernel errno table is the cross-check (the userspace version is here, the in-kernel version is 25_06's); the C oracle (`zfs_ioctl.c`) is the shared reference (Step 1). |

---

## 7. Cross-references

- `13.01_PLAN_K8.md` — §3 K8b hardening #1–5 (the source plan).
- `02_PLAN_binary_compatibility.md` — the item 6 gate (the README quickstart), the binary-compat methodology (the `zfs_cmd_t` size invariance).
- `24_AVL_BUG_NOTE.md` — the fuzz-discovered AVL bug (the motivation).
- `95_MISSING_FEATURES_PRIORITY.md` — P2.2 / P2.3 / P2.4 / P2.5 / P2.6 (the
  rows retired here), P2.32 (the status field-parity note).
- `14.16_PLAN_parity_ops_matrix.md` — the Wedge discipline, the live-C bars.
- **25_06** (kmod E2–E5) — the in-kernel errno table (the cross-check).
- **25_11** (CLI/engine) — the `iostat`/`events`/`status`/`list` flags (the
  sweep enumerates them).
- **25_13** (out-of-scope) — the accepted-divergences (the known-divergences
  pointer).
