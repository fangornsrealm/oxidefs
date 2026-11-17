# `opool` Missing Subcommands — Implementation Plan

> **Scope:** Bring `opool` to full parity with the C `zpool` utility
> (`/ssd/src/rust/zfs/cmd/zpool/zpool_main.c`, OpenZFS 2.4.4).
>
> **Reference:** C source at `/ssd/src/rust/zfs/cmd/zpool/zpool_main.c`
> (14 309 lines, 35 subcommands in the usage table).
>
> **Current state:** `opool` implements 9 subcommands
> (`create`, `destroy`, `unregister`, `import`, `export`, `tryimport`,
> `status`, `scrub`, `list`), 5 of which are flag-incomplete.
> The `IocCmd` enum has 44 variants; all 86 `ZFS_IOC_*` numeric constants
> are already defined in `oxidefs-ioctl`.

---

## 1. Gap Analysis

### 1.1 Subcommands missing from `opool` (26)

| #  | Subcommand   | C handler            | ioctl(s) used                                   | IocCmd variant            | Dispatch handler | Notes |
|----|-------------|----------------------|-------------------------------------------------|---------------------------|------------------|-------|
| 1  | `version`   | `zpool_do_version`   | none (reads `zfs_version_nvlist`)               | *(none — CLI-only)*       | *(none)*         | Print `zpool version` equivalent |
| 2  | `add`       | `zpool_do_add`       | `ZFS_IOC_VDEV_ADD` (0x5a0b)                     | `VdevAdd` ✓               | `vdev_add` ✓     | CLI handler + flags only |
| 3  | `remove`    | `zpool_do_remove`    | `ZFS_IOC_VDEV_REMOVE` (0x5a0c)                  | `VdevRemove` ✓            | `vdev_remove` ✓  | CLI handler + flags only |
| 4  | `labelclear`| `zpool_do_labelclear`| `ZFS_IOC_VDEV_SETPATH` (0x5a10) + open/write    | `VdevSetPath` ✓           | `VdevSetPath` → `NotSupported` | Needs real impl |
| 5  | `checkpoint`| `zpool_do_checkpoint`| `ZFS_IOC_POOL_CHECKPOINT` / `_DISCARD_CHECKPOINT`| *(missing)*              | *(missing)*      | 2 ioctl codes |
| 6  | `prefetch`  | `zpool_do_prefetch`  | `ZFS_IOC_POOL_PREFETCH` (0x5a58)                | *(missing)*               | *(missing)*      | |
| 7  | `iostat`    | `zpool_do_iostat`    | `ZFS_IOC_POOL_STATS` in loop                    | `PoolStats` ✓             | `pool_stats` ✓   | CLI handler + interval loop |
| 8  | `online`    | `zpool_do_online`    | `ZFS_IOC_VDEV_SET_STATE` (0x5a0d)               | `VdevSetState` ✓          | `vdev_set_state` ✓ | CLI handler + flags |
| 9  | `offline`   | `zpool_do_offline`   | `ZFS_IOC_VDEV_SET_STATE` (0x5a0d)               | `VdevSetState` ✓          | `vdev_set_state` ✓ | CLI handler + flags |
| 10 | `clear`     | `zpool_do_clear`     | `ZFS_IOC_CLEAR` (0x5a21)                        | *(missing)*               | *(missing)*      | |
| 11 | `reopen`    | `zpool_do_reopen`    | `ZFS_IOC_POOL_REOPEN` (0x5a3d)                  | *(missing)*               | *(missing)*      | |
| 12 | `attach`    | `zpool_do_attach`    | `ZFS_IOC_VDEV_ATTACH` (0x5a0e)                  | `VdevAttach` ✓            | `vdev_attach` ✓  | CLI handler + flags |
| 13 | `detach`    | `zpool_do_detach`    | `ZFS_IOC_VDEV_DETACH` (0x5a0f)                  | `VdevDetach` ✓            | `VdevDetach` → `NotSupported` | Needs real impl |
| 14 | `replace`   | `zpool_do_replace`   | `ZFS_IOC_VDEV_ATTACH` (0x5a0e, `is_replace=1`)  | `VdevAttach` ✓            | `vdev_attach` ✓  | CLI handler (calls attach with flag) |
| 15 | `split`     | `zpool_do_split`     | `ZFS_IOC_VDEV_SPLIT` (0x5a34)                   | *(missing)*               | *(missing)*      | |
| 16 | `initialize`| `zpool_do_initialize`| `ZFS_IOC_POOL_INITIALIZE` (0x5a4f)              | *(missing)*               | *(missing)*      | |
| 17 | `resilver`  | `zpool_do_resilver`  | `ZFS_IOC_POOL_SCRUB` (type=RESILVER)            | `PoolScrub` ✓             | `pool_scrub` ✓   | CLI handler (scrub variant) |
| 18 | `trim`      | `zpool_do_trim`      | `ZFS_IOC_POOL_TRIM` (0x5a50)                    | *(missing)*               | *(missing)*      | |
| 19 | `condense`  | `zpool_do_condense`  | `ZFS_IOC_POOL_CONDENSE` (0x5a5a)                | *(missing)*               | *(missing)*      | |
| 20 | `upgrade`   | `zpool_do_upgrade`   | `ZFS_IOC_POOL_UPGRADE` (0x5a09)                 | `PoolUpgrade` ✓           | `PoolUpgrade` → `NotSupported` | Needs real impl |
| 21 | `reguid`    | `zpool_do_reguid`    | `ZFS_IOC_POOL_REGUID` (0x5a3c)                  | *(missing)*               | *(missing)*      | |
| 22 | `history`   | `zpool_do_history`   | `ZFS_IOC_POOL_GET_HISTORY` (0x5a0a)             | `PoolGetHistory` ✓        | `PoolGetHistory` → `NotSupported` | Needs real impl |
| 23 | `events`    | `zpool_do_events`    | `ZFS_IOC_ERROR_LOG` (0x5a20) + read loop        | *(missing)*               | *(missing)*      | Event-stream |
| 24 | `get`       | `zpool_do_get`       | `ZFS_IOC_POOL_GET_PROPS` (0x5a27)               | `PoolGetProps` ✓          | `pool_get_props` ✓ | CLI handler + render |
| 25 | `set`       | `zpool_do_set`       | `ZFS_IOC_POOL_SET_PROPS` (0x5a26)               | `PoolSetProps` ✓          | `pool_set_props` ✓ | CLI handler + validation |
| 26 | `sync`      | `zpool_do_sync`      | `ZFS_IOC_POOL_SYNC` (0x5a47)                    | *(missing)*               | *(missing)*      | |
| 27 | `wait`      | `zpool_do_wait`      | `ZFS_IOC_WAIT` (0x5a53) + poll loop             | *(missing)*               | *(missing)*      | Blocking wait |
| 28 | `ddtprune`  | `zpool_do_ddt_prune` | `ZFS_IOC_DDT_PRUNE` (0x5a59)                    | *(missing)*               | *(missing)*      | |

### 1.2 Existing subcommands with missing flags

| Subcommand | Flags present in C | Flags in `opool` | Missing flags |
|-----------|--------------------|------------------|---------------|
| `create`  | `-o`, `-R`, `-f` (force), `-F` (force-allow-in-use), `-m` (mountopt) | `--prop`, `--force`, `--mirror`, `--raidz`, `--parity`, `--log`, `--cache`, `--size` | `-R` (altroot), `-m` (mountopt), `-F` (force-allow-in-use) |
| `import`  | `-d`, `-f`/`-F`, `-R`, `-x` (exclude), `-l` (load-keys), `-o` (props) | `-d`, `-f`/`-F`, `--readonly`, `--hostid` | `-R` (altroot), `-x` (exclude), `-l` (load-keys), `-o` (props) |
| `export`  | `-a`, `-d`, `-f`, `-R`, `-x` (exclude), `-l` (load-keys) | `-a`, `-d`, `-f` | `-R` (altroot), `-x` (exclude), `-l` (load-keys) |
| `status`  | `-c`, `-d`, `-D`, `-e`, `-g`, `-i`, `-j`, `-L`, `-p`, `-P`, `-s`, `-t`, `-T`, `-v`, `-x`, `--json-int`, `--json-flat-vdevs`, `--json-pool-key-guid`, `--power` | `-v` (no-op) | all of the above except `-v` |
| `scrub`   | `-a`, `-e`, `-t`, `-E`, `-s`, `-S`, `-p`, `-w`, `-C` | `-o` (offline), `-T` (resilver) | `-a`, `-e`, `-t`, `-E`, `-s`, `-S`, `-p`, `-w`, `-C` |
| `list`    | `-g`, `-H`, `-j`, `-L`, `-o`, `-P`, `-p`, `-T`, `-v`, `--json-int`, `--json-pool-key-guid` | *(none)* | all of the above |

### 1.3 `IocCmd` variants to add (14)

All `ZFS_IOC_*` constants already exist. These 14 enum variants are missing:

| Variant                 | ioctl constant                  | Value  |
|-------------------------|---------------------------------|--------|
| `PoolCheckpoint`        | `ZFS_IOC_POOL_CHECKPOINT`       | 0x5a4d |
| `PoolDiscardCheckpoint` | `ZFS_IOC_POOL_DISCARD_CHECKPOINT` | 0x5a4e |
| `PoolInitialize`        | `ZFS_IOC_POOL_INITIALIZE`       | 0x5a4f |
| `PoolTrim`              | `ZFS_IOC_POOL_TRIM`             | 0x5a50 |
| `PoolPrefetch`          | `ZFS_IOC_POOL_PREFETCH`         | 0x5a58 |
| `PoolReguid`            | `ZFS_IOC_POOL_REGUID`           | 0x5a3c |
| `PoolReopen`            | `ZFS_IOC_POOL_REOPEN`           | 0x5a3d |
| `PoolSync`              | `ZFS_IOC_POOL_SYNC`             | 0x5a47 |
| `PoolWait`              | `ZFS_IOC_WAIT`                  | 0x5a53 |
| `PoolCondense`          | `ZFS_IOC_POOL_CONDENSE`         | 0x5a5a |
| `PoolDdtPrune`          | `ZFS_IOC_DDT_PRUNE`             | 0x5a59 |
| `VdevSplit`             | `ZFS_IOC_VDEV_SPLIT`            | 0x5a34 |
| `Clear`                 | `ZFS_IOC_CLEAR`                 | 0x5a21 |
| `ErrorLog`              | `ZFS_IOC_ERROR_LOG`             | 0x5a20 |

---

## 2. Implementation Phases

### Phase A — Foundation: `IocCmd` variants + dispatch wiring

**Goal:** Add the 14 missing `IocCmd` variants, wire them into
`from_u32` / `to_u32` / `ALL` / `is_pool_cmd`, and add stub dispatch
handlers in `oxidefs-server::control::dispatch_control`.

**Files to modify:**
- `crates/oxidefs-ioctl/src/lib.rs` — add 14 variants, update `ALL`
  (44→58), `from_u32`, `to_u32`, `is_pool_cmd`, tests.
- `crates/oxidefs-server/src/control.rs` — add 14 match arms (initially
  `Err(Error::NotSupported)`), plus real implementations for the simple
  passthrough ones.
- `crates/oxidefs-server/src/control.rs` tests — extend
  `unsupported_commands` test.

**Steps:**

1. Add the 14 variants to the `IocCmd` enum (group by category:
   Pool-mgmt, Vdev-mgmt, Misc).
2. Extend `ALL` array: 44 → 58.
3. Add `from_u32` arms for each new constant.
4. Add `to_u32` arms.
5. Add to `is_pool_cmd` where applicable (12 of 14 are pool commands;
   `VdevSplit` is vdev, `Clear` is pool-level).
6. Update `all_mvp_commands_are_either_pool_or_dataset` test to account
   for the new 58-variant set.
7. Update `all_variants_unique_and_43_unique_codes` → 57 unique codes
   (some share codes, e.g. `VdevGetProp`/`VdevGetProps`).
8. In `dispatch_control`, add 14 new match arms returning
   `Err(Error::NotSupported)` initially.
9. Build + test: `cargo build --workspace && cargo test -p oxidefs-ioctl -p oxidefs-server`.

**Completion criteria:**
- `cargo test -p oxidefs-ioctl` all green (roundtrip for each new variant).
- `cargo test -p oxidefs-server` all green (new arms present).
- `IocCmd::ALL.len() == 58`.

**Status (2026-10-07): ✅ GREEN.** All 14 variants landed
(`PoolCheckpoint`/`PoolDiscardCheckpoint`/`PoolInitialize`/`PoolTrim`/
`PoolPrefetch`/`PoolReguid`/`PoolReopen`/`PoolSync`/`PoolWait`/
`PoolCondense`/`PoolDdtPrune` in the pool group, `VdevSplit` in the vdev
group, `Clear`/`ErrorLog` in a new misc group); `IocCmd::ALL` is 58 (57
unique codes); `is_pool_cmd` covers the 12 pool-level ones (11 `Pool*` +
`Clear`); all 14 `dispatch_control` arms return `Err(Error::NotSupported)`
(real implementations land in Phases B–E). Validated: 14 new ioctl
roundtrip tests green, `l1_dispatch_matrix_all_58` + G3 record
(58 `.req`/`.resp` pairs, `EXPECTED_ROWS=58`) green, `cargo build
--workspace` 0 warnings, `cargo test --workspace` all suites green.

---

### Phase B — Simple CLI subcommands (no new ioctl needed)

**Goal:** Add CLI subcommand handlers for subcommands whose
`IocCmd` variant and dispatch already exist. These are "thin" commands:
parse args → build `CommandDescriptor` → dispatch → render.

**Subcommands (9):**

| # | Subcommand | IocCmd | New flags to add | Render |
|---|-----------|--------|------------------|--------|
| B1 | `version` | *(none)* | `--json` / `-j` | Text or JSON version block |
| B2 | `get` | `PoolGetProps` | `-o cols`, `-p` (literal), `-H` (scripted), `-j` (json) | Table: NAME, PROPERTY, VALUE, SOURCE |
| B3 | `set` | `PoolSetProps` | `prop=value` positional, optional vdev | Silent on success |
| B4 | `online` | `VdevSetState` | `-e` (expand), `--power` | Silent / warning |
| B5 | `offline` | `VdevSetState` | `-f` (force), `-t` (temporary), `--power` | Silent |
| B6 | `clear` | `Clear` (new) | `--power` | Silent |
| B7 | `reopen` | `PoolReopen` (new) | `-n` (no scrub restart) | Silent |
| B8 | `reguid` | `PoolReguid` (new) | `-g guid` | Silent |
| B9 | `sync` | `PoolSync` (new) | `-f` (force) | Silent |

**Per-subcommand steps (repeated pattern):**

1. **CLI arg struct** in `commands/opool/src/main.rs`:
   - Add a new `Command` enum variant with the correct flags
     (matching C `getopt` spec).
   - Add a `cmd_<name>(...)` function.

2. **Dispatch:** Reuse existing `dispatch_via_fuse` or the
   descriptor-emit path (same as existing `cmd_destroy`, `cmd_scrub`).

3. **Render:**
   - For `get`: build a `GetRow` struct, render a column-aligned table
     (similar to `render_list` in `cmd_list`).
   - For `set`: validate `prop=value` syntax, silent on success.
   - For `online`/`offline`/`clear`/`reopen`/`reguid`/`sync`:
     silent on success, error to stderr on failure.
   - For `version`: print `opool-<semver> (OxideFS)` +
     `ZFS module <module_version>` (read from engine or hardcode
     2.4.4). Support `-j` JSON output.

4. **Tests:**
   - Unit tests for arg validation (e.g. `set` requires `prop=value`).
   - Parity tests (skip if no live `zpool`): diff stdout/stderr/rc
     against `zpool <subcommand>`.

**Files to modify:**
- `commands/opool/src/main.rs` — 9 new `Command` variants, 9 new
  `cmd_*` functions, `run()` match arms.
- `crates/oxidefs-server/src/control.rs` — real implementations for
  `Clear`, `PoolReopen`, `PoolReguid`, `PoolSync` (replace
  `NotSupported`).
- `commands/opool/tests/parity_*.rs` — new parity test files.

**Completion criteria:**
- All 9 subcommands parse, validate, and emit correct descriptors.
- `opool get -o name,property,value,source tank` → table matching
  `zpool get -o name,property,value,source tank`.
- `opool version` → prints version info.
- Parity tests pass (or skip gracefully).

**Status (2026-11-16): ✅ done (95 P2.23).** All 9 subcommands
(`version`/`get`/`set`/`online`/`offline`/`clear`/`reopen`/`reguid`/
`sync`) landed per the 95 register (Phase B ✅).

---

### Phase C — Vdev operations CLI (add/remove/attach/detach/replace/labelclear/split)

**Goal:** Add the 7 vdev-manipulation subcommands. Most already have
`IocCmd` variants and dispatch handlers; a few need new dispatch impls.

**Subcommands (7):**

| # | Subcommand | IocCmd | Dispatch status | New CLI flags |
|---|-----------|--------|-----------------|---------------|
| C1 | `add` | `VdevAdd` | `vdev_add` ✓ | `-f`, `-g`, `-L`, `-n` (dry-run), `-o prop=val`, `-P`, `--allow-in-use`, `--allow-replication-mismatch`, `--allow-ashift-mismatch` |
| C2 | `remove` | `VdevRemove` | `vdev_remove` ✓ | `-n` (no-op), `-p` (parsable), `-s` (stop), `-w` (wait) |
| C3 | `attach` | `VdevAttach` | `vdev_attach` ✓ | `-f`, `-s` (sequential), `-w` (wait), `-o prop=val` |
| C4 | `detach` | `VdevDetach` | `NotSupported` → implement | `-f` (force) |
| C5 | `replace` | `VdevAttach` (is_replace=1) | `vdev_attach` ✓ | same as attach (C calls `zpool_do_attach_or_replace(..., B_TRUE)`) |
| C6 | `labelclear` | `VdevSetPath` | `NotSupported` → implement | `-f` (force) |
| C7 | `split` | `VdevSplit` (new) | `NotSupported` → implement | `-g`, `-L`, `-n` (dry-run), `-o prop=val`, `-P`, `-R altroot`, `-l` (load-keys) |

**Key implementation details (from C source):**

- **`add`** (`zpool_do_add`, L1415): Takes `<pool> <vdev_spec>...`.
  Vdev spec is one of: `mirror <disk> <disk>...`,
  `raidz[-N] <disk>...`, `log <disk>`, `cache <disk>`,
  or a bare disk path. Validates `--allow-*` flags are mutually
  exclusive with `-f`. Builds an nvlist of vdev specs and calls
  `zpool_vdev_add()`.

- **`attach`** (`zpool_do_attach`, L7786): `<pool> <vdev> <new_device>`.
  If `<vdev>` is not in a mirror, transforms it into a 2-way mirror.
  For raidz, initiates expansion. Flags: `-f` (force), `-s`
  (sequential), `-w` (wait), `-o` (prop=val).

- **`replace`** (`zpool_do_replace`, L7763): Delegates to
  `zpool_do_attach_or_replace(argc, argv, B_TRUE)`. Same interface
  as attach; the `is_replace` flag changes the kernel call.

- **`detach`** (`zpool_do_detach`, L7802): `<pool> <device>`.
  Detaches a device from a mirror. Refuses if it's the last device
  or DTLs indicate it's the only valid copy.

- **`labelclear`** (`zpool_do_labelclear`, L1801): Opens the vdev
  device file directly (`open(vdev, O_RDWR)`), zeroes the ZFS labels
  (4 × 256 KiB at offsets 0, 1/4, 1/2, 3/4 of device size).
  If the path is relative, tries `zfs_resolve_shortname` +
  `zfs_append_partition`.

- **`split`** (`zpool_do_split`, L7871): `<pool> <newpool> [<device>...]`.
  Restructures a mirror-based pool into two pools. Restrictions:
  top-level must be mirrors only, all devices healthy, no
  in-progress resilver. `-n` dry-run shows the layout.

**Steps:**

1. Add CLI variants + `cmd_*` functions for all 7.
2. For `detach`: implement `vdev_detach` in `control.rs` (call the
   engine's detach, which requires DTL check).
3. For `labelclear`: implement `vdev_set_path` (or a new
   `vdev_label_clear`) in `control.rs`. The engine path directly
   opens the vdev file and zeroes the 4 label sectors.
4. For `split`: implement `vdev_split` in `control.rs`. Requires
   mirror-only validation + re-label.
5. Add parity tests for each (skip if no live `zpool`).

**Completion criteria:**
- `opool add tank mirror /dev/sda /dev/sdb` → dispatches
  `VdevAdd` with correct payload.
- `opool attach tank tank-0 /dev/sdc` → dispatches `VdevAttach`.
- `opool detach tank tank-0-1` → dispatches `VdevDetach`.
- `opool replace tank tank-0 /dev/sdd` → dispatches `VdevAttach`
  with `is_replace: true`.
- `opool labelclear /dev/sde` → zeroes labels (engine mode).
- `opool split tank tank-split` → dispatches `VdevSplit`.
- All 7 have unit tests + parity tests.

**Status (2026-11-16): ✅ done (95 P2.24).** All 7 landed:
`add`/`remove`/`attach`/`detach`/`replace`/`labelclear`/`split` — engine
`Spa` verbs + CLI `cmd_*`; `detach` collapses a 2-leg mirror to one disk;
`remove` drops an added top, renumbers later tops, frees the leaves'
labels; `replace` swaps a mirror leg in place; `split` carves leg[1] of a
2-leg mirror into a new pool (fresh name/guid, `ub_rootbp` re-stamped from
the post-detach MOS root) — all survive export→re-import; unit + bridge +
CLI integration verified (95 P2.24). Note the scope split with 95 P1.44:
P2.24's `replace` is this Phase-C CLI/base-verb surface (✅); the full
`replacing` vdev node is tracked separately (K7-6, 95 P1.48 partial — see
63 §2.4).

**Status (2026-11-17):** the C1/C3 (add/attach) **registry bookkeeping now
lives in the bridge** — `SpaPool::add` / `SpaPool::attach`
(`crates/oxidefs-server/src/spa_engine.rs`, `SpaPool` carries its engine
root `pub root: PathBuf`) record the new device(s) via
`spa_register_device` themselves after a successful `Spa` verb, so
`cmd_add` / `cmd_attach` (and the `control.rs` engine branches) no longer
duplicate the loop; a *subsequent* `SpaPool::open` re-imports the full
device set without caller help (previously a missing caller registration
broke the re-import: add → `Error::Corrupt`, attach → `Error::Io`).
Pinned by `spa_engine::tests::{add_grows_the_vdev_tree,
attach_single_to_mirror}` (re-import assertions) and `k79_cli`
(`add_grows_topology_and_persists_for_status`,
`attach_single_to_mirror_persists_for_status`); see
`17_PLAN_K7.md` §2.7 (2026-11-17).

**Status (2026-11-17, cont'd):** the C2/C4/C5/C7 (remove/detach/replace/split)
**registry bookkeeping also moved to the bridge** — `SpaPool::remove` /
`SpaPool::detach` / `SpaPool::replace` / `SpaPool::split`
(`crates/oxidefs-server/src/spa_engine.rs`) call
`spa_unregister_device` / `spa_register_device` / `spa_split_registry`
themselves after the successful `Spa` verb, so
`cmd_remove` / `cmd_detach` / `cmd_replace` / `cmd_split`
(`commands/opool/src/vdev.rs`) no longer duplicate the loop; a
*subsequent* `SpaPool::open` re-imports the pool over exactly the
surviving device set. `cmd_split` keeps its pre-mutation
`spa_pool_exists` gate (C `zpool_do_split`'s EEXIST check — by the time
`spa_split_registry` re-checks, `vdev_split` has already re-labelled the
leg). Pinned by `spa_engine::tests::{replace_swaps_the_single_disk,
split_makes_two_pools, detach_drops_the_leg_from_the_registry,
remove_drops_the_added_top_from_the_registry}` (re-import assertions)
and `phase_c_cli` 10/10 (CLI-level persistence pins for all four verbs,
incl. `split_existing_newpool_is_error`); see `17_PLAN_K7.md` §2.7
(2026-11-17, cont'd).

**Status (2026-11-17, cont'd 2):** CLI `attach` / `replace`
(`commands/opool/src/vdev.rs` → `control.rs`) now **return with the
`replacing` window open** — the RESILVER runs async (a per-txg scan driven
by `sync()`), so the caller drives `sync()` / `wait_op()` to settle.
Re-import mid-resilver is now safe: `Spa::resume_resilver` re-drives a lost
scan from the re-imported `replacing` node and the bridge persists a
`pending_resilver` flag in the registry so `SpaPool::open` resumes it (the
old leg stays registered until the settling `sync` prunes it). Pinned by
`spa_engine::tests::{attach_reimports_while_in_progress,
replace_reimports_while_in_progress,
replace_mirror_leg_reimports_while_in_progress}`.

**Status (2026-11-17, cont'd 3):** the `pending_resilver` flag is now
**persistent until settle** — an intermediate `SpaPool::open` (e.g. an
`opool status` between `attach` and `wait`) no longer consumes it: while a
`replacing` node exists, the open re-drives the scan and keeps the flag,
and the settle bookkeeping (`on_resilver_settled()`: prune the freed leg +
clear the flag) runs once on the settling `sync` — or immediately if the
re-imported tree already settled on disk. This closes the wedge where an
intermediate open dropped the flag and `opool wait` then saw an idle pool
(silent success, pool stuck in `replacing`). Pinned by
`spa_engine::tests::attach_intermediate_open_keeps_the_resume` (the old
model wedged on the second open). Also landed: engine-mode `opool wait`
(`commands/opool/src/wait.rs` `wait_engine()` → `SpaPool::wait_op()`,
idle pool = silent success per C `zpool wait`) — the engine's only real
settle verb, driven by the P09 oxide leg and the P07A/P08/P09 A→B
interop legs (K9 G3 resolved; green on both backends 2026-11-17, see
`17_PLAN_K7.md` §2.10/§2.11).

---

### Phase D — Pool scan operations (scrub-complete, resilver, trim, initialize, condense, prefetch, ddtprune)

**Goal:** Complete the `scrub` flag set and add 6 scan-type
subcommands. All use `ZFS_IOC_POOL_SCRUB` or a dedicated pool-scan
ioctl.

**Subcommands (7):**

| # | Subcommand | IocCmd | C handler | Flags |
|---|-----------|--------|-----------|-------|
| D1 | `scrub` (complete) | `PoolScrub` | `zpool_do_scrub` (L8556) | `-a`, `-e`, `-t`, `-E date`, `-s` (stop), `-S date`, `-p` (pause), `-w` (wait), `-C` (from-last-txg) |
| D2 | `resilver` | `PoolScrub` (type=RESILVER) | `zpool_do_resilver` (L8720) | *(none — pool name only)* |
| D3 | `trim` | `PoolTrim` (new) | `zpool_do_trim` (L8764) | `-a`, `-c` (cancel), `-d` (secure), `-r rate`, `-s` (suspend), `-w` (wait) |
| D4 | `initialize` | `PoolInitialize` (new) | `zpool_do_initialize` (L786) | `-a`, `-c` (cancel), `-s` (suspend), `-u` (uninit), `-w` (wait) |
| D5 | `condense` | `PoolCondense` (new) | `zpool_do_condense` (L8965) | *(pool name only)* |
| D6 | `prefetch` | `PoolPrefetch` (new) | `zpool_do_prefetch` (L4246) | `-t type` |
| D7 | `ddtprune` | `PoolDdtPrune` (new) | `zpool_do_ddt_prune` | *(pool name only)* |

**Key details from C source:**

- **`scrub`** (L8556): The C handler has extensive mutual-exclusion
  validation between flags (e.g. `-e` and `-p` are mutually exclusive,
  `-s` and `-p` are mutually exclusive, `-C` cannot combine with `-e`,
  `-t`, `-p`, `-s`, or date flags). The `cb.cb_type` is one of
  `POOL_SCAN_SCRUB`, `POOL_SCAN_ERRORSCRUB`, `POOL_SCAN_NONE`.
  `cb.cb_scrub_cmd` is one of `POOL_SCRUB_NORMAL`, `POOL_SCRUB_PAUSE`,
  `POOL_SCRUB_FROM_LAST_TXG`. `cb.cb_scrub_flags` can include
  `POOL_SCRUB_THOROUGH`.

- **`resilver`** (L8720): Simply sets `cb.cb_type =
  POOL_SCAN_RESILVER` and calls `scrub_callback` via
  `for_each_pool`. No flags.

- **`trim`** (L8764): `pool_trim_func_t cmd_type` is one of
  `POOL_TRIM_START`, `POOL_TRIM_CANCEL`, `POOL_TRIM_SUSPEND`.
  `-d` sets secure flag, `-r` sets rate (bytes/sec, with suffix
  parsing). `-a` trims all pools.

- **`initialize`** (L786): `pool_initialize_func_t cmd_type` is one
  of `POOL_INITIALIZE_START`, `POOL_INITIALIZE_CANCEL`,
  `POOL_INITIALIZE_SUSPEND`, `POOL_INITIALIZE_UNINIT`. `-a`
  initializes all pools. Can target individual leaf vdevs.

**Steps:**

1. **Extend `scrub`** in `opool`:
   - Replace the current `-o`/`-T` flags with the full C flag set:
     `-a`, `-e`, `-t`, `-E`, `-s`, `-S`, `-p`, `-w`, `-C`.
   - Add mutual-exclusion validation (mirror C's logic exactly).
   - Update the payload to include `scan_type`, `scrub_cmd`,
     `scrub_flags`, `date_start`, `date_end`.

2. **Add `resilver`**: thin wrapper that calls the same `PoolScrub`
   dispatch with `scan_type: "resilver"`.

3. **Add `trim`, `initialize`, `condense`, `prefetch`, `ddtprune`**:
   - CLI variant + `cmd_*` function for each.
   - Real dispatch handler in `control.rs` (parse payload → call
     engine).
   - For engine mode: these map to engine-internal operations
     (e.g. `trim` → discard unused blocks, `initialize` → zero
     unused blocks).

4. **Tests:**
   - Unit tests for flag mutual-exclusion (scrub).
   - Unit tests for trim/initialize flag parsing.
   - Parity tests (skip if no live `zpool`).

**Completion criteria:**
- `opool scrub -a` → dispatches `PoolScrub` with `scan_all: true`.
- `opool scrub -p tank` → dispatches `PoolScrub` with `cmd: "pause"`.
- `opool scrub -e tank` → dispatches `PoolScrub` with `type: "errorscrub"`.
- `opool resilver tank` → dispatches `PoolScrub` with `type: "resilver"`.
- `opool trim -s tank` → dispatches `PoolTrim` with `func: "suspend"`.
- `opool initialize -a` → dispatches `PoolInitialize` with `all: true`.
- All 7 have unit tests + parity tests.

**Status (2026-11-16): ✅ done (95 P2.25).** CLI verbs + wire descriptor
landed (scrub flags / `resilver` / `trim` / `initialize` / `condense` /
`prefetch` / `ddtprune`); the engine `PoolTrim`/`PoolInitialize`/
`PoolCondense`/`PoolPrefetch`/`PoolDdtPrune` dispatches still return
`NotSupported` (the engine behavior is a separate, tracked item — 95
P2.25).

---

### Phase E — Monitoring & introspection (iostat, status-complete, list-complete, events, wait)

**Goal:** Add the 5 monitoring/introspection subcommands. These
require rendering loops or event-stream reads.

**Subcommands (5):**

| # | Subcommand | IocCmd | C handler | Complexity |
|---|-----------|--------|-----------|------------|
| E1 | `iostat` | `PoolStats` (loop) | `zpool_do_iostat` (L6394) | High (interval loop, multiple column sets) |
| E2 | `status` (complete) | `PoolStats` | `zpool_do_status` (L11532) | Medium (many flags, conditional sections) |
| E3 | `list` (complete) | `PoolConfigs` / `PoolGetProps` | `zpool_do_list` (L7447) | Medium (column selection, JSON) |
| E4 | `events` | `ErrorLog` (new) | `zpool_do_events` (L12855) | Medium (event stream, `-f` follow) |
| E5 | `wait` | `PoolWait` (new) | `zpool_do_wait` (L13839) | Medium (blocking poll loop) |

**Key details:**

- **`iostat`** (L6394): Prints a table of pool I/O statistics.
  Default columns: `capacity`, `operations` (read+write),
  `bandwidth` (read+write). With `-v`: adds per-vdev breakdown.
  With `-l`: latency histogram. With `-q`: queue depth. With
  `-w`: latency histogram. With `-r`: request-size histogram.
  Accepts an interval (`-c count` for iteration count, or
  positional `interval` seconds). Loops: read stats → compute
  delta → print → sleep → repeat.

- **`status`** (L11532): Already partially implemented. Missing
  flags: `-c cmd` (run script), `-d` (DIO verify), `-D` (dedup
  stats, repeatable), `-e` (unhealthy only), `-g` (guid names),
  `-i` (vdev init state), `-L` (follow links), `-p` (literal
  sizes), `-P` (full path), `-s` (slow I/Os), `-t` (vdev trim),
  `-T timestamp`, `-j` (JSON), `-x` (exclude), `--json-int`,
  `--json-flat-vdevs`, `--json-pool-key-guid`, `--power`.
  The `-v` flag is already parsed (no-op when no errors).

- **`list`** (L7447): Already partially implemented. Missing
  flags: `-g` (guid), `-H` (scripted, no header), `-j` (JSON),
  `-L` (follow links), `-o cols` (column selection),
  `-P` (full path), `-p` (literal), `-T timestamp`, `-v` (verbose,
  wider names), `--json-int`, `--json-pool-key-guid`.
  Default columns: `name,size,allocated,free,checkpoint,expandsize,
  fragmentation,capacity,dedupratio,health,altroot`.

- **`events`** (L12855): Reads the event log (via
  `ZFS_IOC_ERROR_LOG` or the event-stream API). Flags: `-v`
  (verbose, print nvlist), `-H` (scripted/tab-separated),
  `-f` (follow, like `tail -f`), `-c` (clear event log).
  Optional pool-name filter.

- **`wait`** (L13839): Blocks until the specified pool activity
  completes. Flags: `-H` (scripted), `-n` (headers once),
  `-p` (exact match), `-T timestamp`, `-t activities` (comma-
  separated list: `discard,free,initialize,replace,remove,resilver,
  scrub,trim,raidz_expand,condense`). Loops: poll
  `ZFS_IOC_POOL_STATS` until the relevant scan/operation field
  indicates completion. **Status (2026-11-17):** engine-mode
  `opool wait` landed (`commands/opool/src/wait.rs` `wait_engine()`):
  `SpaPool::open` + `wait_op()` (loops `sync()` until `zs_state==0`),
  mapping an idle pool (`scan_status() == None`) to silent success to
  mirror C `zpool wait`; it settles `attach`/`replace` RESILVERs and
  backs `opool scrub -w`. The FUSE `PoolWait` control-plane stub stays
  `Err(NotSupported)` — `opool wait` in engine mode is the settle path.
  Used by the P09 oxide leg + the P08/P09 A→B legs.

**Steps:**

1. **`iostat`:**
   - Add CLI variant with interval, `-c`, `-v`, `-l`, `-q`, `-w`,
     `-r`, `-p`, `-H`, `-g`, `-L`, `-P`, `-n` flags.
   - Implement `cmd_iostat` that:
     a. Reads pool stats (via `PoolStatus::get` or engine).
     b. Computes deltas between iterations.
     c. Renders the table (header + per-pool row + per-vdev rows
        for `-v`).
     d. Loops if interval > 0 or `-c count` > 1.
   - Render helper: `render_iostat(&[IostatRow]) -> String` in
     `oxidefs-user::pool`.

2. **`status` (complete):**
   - Add missing flags to the existing `Status` variant.
   - Extend `render_pool_status` in `oxidefs-user::pool` to
     conditionally render: DIO verify (`-d`), dedup stats (`-D`),
     vdev init state (`-i`), slow I/Os (`-s`), vdev trim (`-t`),
     unhealthy-only filter (`-e`), GUID names (`-g`), literal
     sizes (`-p`), full paths (`-P`).
   - Add `-j` JSON output (the descriptor path already supports
     `--json`; add the C-style `-j` as an alias).

3. **`list` (complete):**
   - Add missing flags to the existing `List` variant.
   - Extend `render_list` to support `-o cols` (parse column list,
     reorder), `-H` (no header), `-p` (literal bytes), `-g` (guid),
     `-v` (wider name column).
   - Add `-j` JSON output.

4. **`events`:**
   - Add `ErrorLog` to `IocCmd` (already in Phase A).
   - Implement `cmd_events` that reads the event log (via
     `ZFS_IOC_ERROR_LOG` ioctl or engine API), renders each event
     (timestamp + class + optional nvlist dump for `-v`).
   - `-f` follow mode: loop with `poll()` on the event fd.
   - `-c` clear: call `ZFS_IOC_CLEAR` to reset the log.

5. **`wait`:**
   - Add `PoolWait` to `IocCmd` (already in Phase A).
   - Implement `cmd_wait` that:
     a. Parses the `-t` activity list.
     b. Loops: read pool stats → check if any of the requested
        activities are still in-progress → sleep 1s → repeat.
     c. On completion, print a summary and exit 0.
     d. `-H` scripted mode: print a single line on completion.

6. **Tests:**
   - `iostat`: unit test for delta computation + render.
   - `status`: parity test for each new flag (skip if no live
     `zpool`).
   - `list`: parity test for `-o cols`, `-j`, `-H`.
   - `events`: unit test for event render (mock event nvlist).
   - `wait`: unit test for activity-completion detection (mock
     stats).

**Completion criteria:**
- `opool iostat 1 2` → prints 2 iterations of I/O stats, 1s apart.
- `opool iostat -v tank` → per-vdev breakdown.
- `opool status -g tank` → GUID-based vdev names.
- `opool status -j tank` → JSON output.
- `opool list -o name,size,health tank` → 3-column table.
- `opool list -j tank` → JSON.
- `opool events -c` → clears event log.
- `opool wait -t scrub tank` → blocks until scrub completes.
- All 5 have unit tests + parity tests.

**Status (2026-11-16): partial (95 P2.26).** `wait` ✅ (CLI verb + wire
descriptor; the engine `PoolWait` dispatch still returns `NotSupported`);
`iostat` / `events` / `status`+`list` flags still missing (`events -f`
blocked by the absent kernel event-stream fd — 95 P2.26).

---

### Phase F — Checkpoint + upgrade + history (pool-state operations)

**Goal:** Add the 3 pool-state subcommands that require engine
support.

**Subcommands (3):**

| # | Subcommand | IocCmd | C handler | Notes |
|---|-----------|--------|-----------|-------|
| F1 | `checkpoint` | `PoolCheckpoint` / `PoolDiscardCheckpoint` | `zpool_do_checkpoint` (L4164) | `-d` (discard), `-w` (wait) |
| F2 | `upgrade` | `PoolUpgrade` | `zpool_do_upgrade` (L12117) | `-a` (all), `-v` (show versions), `-V ver` |
| F3 | `history` | `PoolGetHistory` | `zpool_do_history` (L12462) | `-l` (long), `-i` (internal) |

**Key details:**

- **`checkpoint`** (L4164): Creates a checkpoint (saves pool
  metadata state) or discards one (`-d`). `-w` waits for
  discard to complete. Rejects dataset names (contains `/`).
  Two separate ioctls: `ZFS_IOC_POOL_CHECKPOINT` (create) and
  `ZFS_IOC_POOL_DISCARD_CHECKPOINT` (discard).

- **`upgrade`** (L12117): Upgrades the pool to a new on-disk
  version. `-v` shows available versions. `-V ver` specifies
  the target version. `-a` upgrades all pools. Validates
  `SPA_VERSION_IS_SUPPORTED()`.

- **`history`** (L12462): Prints the pool's command history
  (from the MOS `history` objset). `-l` long format (full
  command text), `-i` include internal commands. Uses
  `for_each_pool` + `get_history_one` callback which reads
  the history via `ZFS_IOC_POOL_GET_HISTORY`.

**Steps:**

1. Add CLI variants + `cmd_*` functions.
2. Implement dispatch handlers:
   - `pool_checkpoint`: parse `discard` + `wait` from payload,
     call `ZFS_IOC_POOL_CHECKPOINT` or `ZFS_IOC_POOL_DISCARD_CHECKPOINT`.
   - `pool_upgrade`: parse `version`, `all`, `show_versions`.
     For `show_versions`, return the list of supported SPA
     versions. For actual upgrade, call `ZFS_IOC_POOL_UPGRADE`.
   - `pool_get_history`: call `ZFS_IOC_POOL_GET_HISTORY`,
     return the history entries (array of command strings +
     timestamps).
3. Render:
   - `checkpoint`: silent on success.
   - `upgrade -v`: table of version numbers + descriptions.
   - `upgrade -V N pool`: silent on success.
   - `history`: one line per command (short) or multi-line
     (long). Format: `YYYY-MM-DD HH:MM:SS  <command>`.
4. Tests: unit + parity.

**Completion criteria:**
- `opool checkpoint tank` → dispatches `PoolCheckpoint`.
- `opool checkpoint -d tank` → dispatches `PoolDiscardCheckpoint`.
- `opool upgrade -v` → prints version table.
- `opool upgrade -V 5000 tank` → dispatches `PoolUpgrade`.
- `opool history tank` → prints command history.
- `opool history -l tank` → long format.
- All 3 have unit tests + parity tests.

**Status (2026-11-16): ✅ done (95 P2.27).** CLI verbs + wire descriptor
landed (`checkpoint` incl. `-d` discard / `-w` wait, `upgrade`, `history`);
the engine `PoolCheckpoint`/`PoolDiscardCheckpoint`/`PoolUpgrade`/
`PoolGetHistory` dispatches still return `NotSupported` (the engine
behavior is a separate, tracked item — 95 P2.27).

---

### Phase G — Existing command flag completion

**Goal:** Add the missing flags to the 5 existing subcommands
that are flag-incomplete.

| Subcommand | Missing flags | Complexity |
|-----------|---------------|------------|
| `create`  | `-R altroot`, `-m mntopt`, `-F` (force-allow-in-use) | Low |
| `import`  | `-R altroot`, `-x` (exclude), `-l` (load-keys), `-o prop=val` | Low |
| `export`  | `-R altroot`, `-x` (exclude), `-l` (load-keys) | Low |
| `status`  | (covered in Phase E2) | Medium |
| `scrub`   | (covered in Phase D1) | Medium |
| `list`    | (covered in Phase E3) | Medium |

**Steps:**

1. **`create`:**
   - Add `-R altroot`, `-m mntopt`, `-F` flags to the `Create`
     variant.
   - Extend the payload to include `altroot`, `mntopts`,
     `force_allow_inuse`.
   - Update `pool_create` dispatch handler to pass these through.

2. **`import`:**
   - Add `-R altroot`, `-x` (exclude), `-l` (load-keys),
     `-o prop=val` flags.
   - Extend the payload.
   - Update `pool_import` dispatch handler.

3. **`export`:**
   - Add `-R altroot`, `-x` (exclude), `-l` (load-keys) flags.
   - Extend the payload.
   - Update `pool_export` dispatch handler.

4. **Tests:** Unit tests for new flag parsing + mutual-exclusion
   validation.

**Completion criteria:**
- `opool create -R /alt tank /dev/sda` → payload includes
  `altroot: "/alt"`.
- `opool import -x pool2 tank` → payload includes
  `exclude: ["pool2"]`.
- `opool export -l tank` → payload includes `load_keys: true`.
- All 3 have updated unit tests.

**Status (2026-11-16): ✅ done (95 P2.28).** CLI flags + wire payload
landed (create `-R`/`-m`, import `-R`/`-x`/`-l`/`-o`, export
`-R`/`-x`/`-l`); the engine flag *behavior* — altroot/exclude/load-keys/
mntopts — is still unimplemented (tracked — 95 P2.28).

---

## 3. Test Strategy

### 3.1 Unit tests (per crate)

| Crate | Test additions |
|-------|---------------|
| `oxidefs-ioctl` | Roundtrip for 14 new `IocCmd` variants; `ALL.len() == 58`; `is_pool_cmd` for new variants |
| `oxidefs-server` | Dispatch handler for each new subcommand (success + error paths); payload normalization |
| `oxidefs-user` | Render helpers for `get`, `iostat`, `status`-extended, `list`-extended, `events`, `wait`, `history` |
| `opool` | Arg validation for each new subcommand; flag mutual-exclusion (scrub, trim, initialize); `--json` output |

### 3.2 Parity tests (integration)

For each new/extended subcommand, add a parity test in
`commands/opool/tests/parity_<name>.rs` that:
1. Checks `zpool` is on PATH and the pool exists (skip if not).
2. Runs `opool <subcommand> <args>` and `zpool <subcommand> <args>`.
3. Compares stdout, stderr, and exit code.

Pattern (from existing `parity_status.rs`):

```rust
fn zpool_present() -> bool { ... }
fn pool_available(pool: &str) -> bool { ... }

#[test]
fn get_tank_matches_zpool() {
    if !pool_available("tank") { eprintln!("skipped"); return; }
    let exe = env!("CARGO_BIN_EXE_opool");
    let got = run(exe, &["get", "tank"]);
    let want = run("zpool", &["get", "tank"]);
    assert_eq!(got.stdout, want.stdout);
    assert_eq!(got.stderr, want.stderr);
}
```

### 3.3 Verification matrix

```bash
# Build (0 warnings)
cargo build --workspace

# All tests
cargo test --workspace

# Per-crate
cargo test -p oxidefs-ioctl
cargo test -p oxidefs-fuse
cargo test -p oxidefs-server
cargo test -p oxidefs-user
cargo test -p opool

# Parity (requires live zpool + tank pool)
cargo test -p opool -- --nocapture

# Manual smoke
opool version
opool get tank
opool list -o name,size,health tank
opool iostat 1 2
opool status -v tank
opool scrub -a   # if no pool, expect error
opool history tank
```

---

## 4. File Map (after completion)

```
oxidefs/
├── crates/
│   ├── oxidefs-ioctl/src/
│   │   └── lib.rs              # 58 IocCmd variants, 86+ ZFS_IOC_* constants
│   ├── oxidefs-server/src/
│   │   └── control.rs          # dispatch_control: 58 arms (all real or NotSupported)
│   └── oxidefs-user/src/
│       └── pool.rs             # render_pool_status, render_iostat, render_get,
│                               # render_list (ext), render_history, render_events
├── commands/opool/
│   ├── src/main.rs             # 35 Command variants + 35 cmd_* functions
│   └── tests/
│       ├── parity_status.rs    # existing + extended
│       ├── parity_list.rs      # existing + extended
│       ├── parity_get.rs       # NEW
│       ├── parity_iostat.rs    # NEW
│       ├── parity_scrub.rs     # NEW
│       ├── parity_version.rs   # NEW
│       ├── parity_vdev.rs      # NEW (add/remove/attach/detach/replace)
│       ├── parity_history.rs   # NEW
│       ├── parity_checkpoint.rs# NEW
│       ├── parity_events.rs    # NEW
│       └── parity_wait.rs      # NEW
```

---

## 5. Implementation Order & Dependencies

```
Phase A (IocCmd variants + dispatch stubs)
  └─→ Phase B (simple CLI: version, get, set, online, offline, clear, reopen, reguid, sync)
  └─→ Phase C (vdev ops: add, remove, attach, detach, replace, labelclear, split)
  └─→ Phase D (scan ops: scrub-complete, resilver, trim, initialize, condense, prefetch, ddtprune)
  └─→ Phase E (monitoring: iostat, status-complete, list-complete, events, wait)
  └─→ Phase F (pool-state: checkpoint, upgrade, history)
  └─→ Phase G (flag completion: create, import, export)

Phases B–G are independent of each other (all depend only on Phase A).
They can be implemented in parallel by multiple developers.
```

---

## 6. Out of Scope

The following C `zpool` features are **not** planned for `opool`
parity (documented as intentional deviations):

- **`zpool events -f`** (follow mode): requires a kernel event-stream
  fd that does not exist in the OxideFS engine. The `-c` (clear)
  and one-shot read modes are in scope; `-f` is not.
- **`zpool iostat -c <script>`**: running external scripts from
  `iostat` is a security hazard and is not reproduced.
- **`zpool status -c <script>`**: same rationale.
- **`zpool labelclear`** on a *relative* path with
  `zfs_resolve_shortname`: the C code tries to resolve a short
  disk name to a full `/dev/...` path. OxideFS requires absolute
  paths (or engine-internal vdev names); the relative-path
  resolution is not implemented.
- **`zpool split`** with `-R` (import the split pool): requires
  the full import pipeline to work on a mid-split pool. The
  split-off pool is left in exported state (matching C without
  `-R`); the `-R` import path is not implemented.
- **`zpool upgrade -V <ver>`** for versions other than the
  current: OxideFS targets a single on-disk version; multi-version
  upgrade is not implemented.
- **`zpool get` / `zpool set`** for vdev-level properties
  (`zpool get <prop> <pool> <vdev>`): vdev property get/set is
  handled via `VdevGetProp` / `VdevSetProps` ioctls (existing
  `IocCmd` variants), but the CLI surface for vdev-level
  properties is not added.

---

## 7. Risk & Mitigation

| Risk | Mitigation |
|------|------------|
| Engine (K2 SPA / Phase-2 file) does not support many of these operations | The CLI + descriptor path works for all commands (wire-parity mode). Engine-mode support is added incrementally per command; unsupported engine ops return a clear "not supported in engine mode" error. |
| Parity tests require a live `zpool` + pool | All parity tests self-skip when `zpool` is absent or the pool is missing (existing pattern in `parity_status.rs`). |
| `IocCmd::ALL` size change (44→58) breaks the K1 dispatch probe | The K1 probe (`probe_dispatch`) iterates `IocCmd::ALL` and expects `ENOSYS`. New variants will also return `ENOSYS` from a non-OxideFS device, so the probe remains valid. Update the "44" constant in the probe comment. |
| `#[non_exhaustive]` on `IocCmd` means downstream `match` statements need `_` arms | Already the case; no breaking change. |

---

## 8. Summary

| Metric | Before | After |
|--------|--------|-------|
| `opool` subcommands | 9 | 35 |
| `IocCmd` variants | 44 | 58 |
| Dispatch handlers (real) | ~25 | ~45 |
| Dispatch handlers (NotSupported) | ~19 | ~13 |
| CLI flags (total) | ~30 | ~120 |
| Parity test files | 2 | 10+ |
| Unit tests (opool) | 10 | 80+ |