# K7 — Scrub / resilver + vdev add / attach

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§7-K7).
> **Prerequisites (both currently open — verified 2026-09-25):**
> - **K5 green** (snapshots/clones — `60_PLAN_K5.md`; not yet implemented).
> - **K6 green** (send/recv — `61_PLAN_K6.md` §0: all stubs today).
>
> The K7 **engine** work (scan, repair, add, rebuild, status) does not depend
> on K5/K6 to *start*; the **gate** does (P07–P09 assume a working pool
> lifecycle + dataset ops). See §3, deps K7-D1/K7-D2.
>
> **Interop caveat:** the cross-backend half of the gate splits in two:
> - **OpenZFS reads an OxideFS pool** (import, `status`, scrub) — **K8a is
>   DONE** (MOS persistence, commit `cc89b3c`, `41_PLAN_K8.md` §2), so this
>   direction is testable **now**.
> - **OxideFS writes on a C-origin pool / mutates it** (scrub repair writes,
>   `add`, `attach` on a pool created by C) — **K9 G3 is DONE** (`42_PLAN_K9.md`
>   §3.7: dnode slot free-list / meta-dnode maintenance landed); the A→B
>   half runs live in the parity harness since 2026-11-17 (P07A + the P08/P09
>   `a2b_*` legs; self-SKIP only when the C tooling is absent).

**Phase goal / scope**
- Pool maintenance and growth: `scrub` (start / status / cancel / wait) with
  **mirror repair**, **resilver** on `vdev attach` (single → mirror), and
  `vdev add` (single or mirror as a new top-level vdev). This exercises the
  scan engine (`dsl_scan`), the DTL/resilver machinery, and vdev topology
  changes.
- **CLI parity** for `zpool scrub` / `zpool add` / `zpool attach`, including
  the `zpool status` scan block and the scan/rebuild-derived vdev labels
  (`resilvering` / `repairing` / `awaiting resilver` are display overlays from
  scan stats; `replacing` is a vdev type - none are `vdev_state_t` values).
- **On-disk parity** — vdev topology and scan state interchangeable across
  backends (B→A; the A→B write half runs live in the harness since
  2026-11-17 — see the interop caveat above).

> **Status note (2026-09-25):** the previous draft of this plan referenced
> `dsl_scan_start` / `dsl_scrub_setup` and the `oxidefs-kmodule::ioc` crate.
> **Both are wrong for this tree:** this OpenZFS 2.4.4 tree (working name
> "Klaras")'s `dsl_scan.c` uses
> `dsl_scan_init` / `dsl_scan_setup_check` / `dsl_scan_setup_sync` (verified
> below), and no `oxidefs-kmodule` crate exists — the real crates are
> `oxidefs-ioctl` (constants), `oxidefs-server` (control plane / engine), and
> `oxidefs-zfs` (the engine). All anchors in this revision were re-verified
> against the tree on the stated date.

---

## 0. Baseline — what already exists (verified against the tree, 2026-09-25)

| Piece | State | Where |
|-------|-------|-------|
| ioctl constants — `ZFS_IOC_VDEV_ADD` 0x5a0b, `ZFS_IOC_VDEV_ATTACH` 0x5a0e, `ZFS_IOC_WAIT` 0x5a53, `ZFS_IOC_POOL_SCRUB` 0x5a57, `ZFS_IOC_POOL_SCAN` 0x5a07 + `IocCmd::{PoolScrub, PoolScan, VdevAdd, VdevAttach, ...}` and `from_u32`/`to_u32` | present, byte-exact with the C header (layout test `all_constants_match_header`) | `oxidefs/crates/oxidefs-ioctl/src/lib.rs` (L68-77, L214-225, L367-377) |
| `ZpoolScrubStat` (zs_state 0=idle…4=resilver, byte counters, errors, pct) + `zeroed()` + size/alignment layout test | **present but zero-only**: nothing in the tree ever populates it | `oxidefs/crates/oxidefs-core/src/cabi.rs` (L687+, L732, L1372) |
| Scan state constants — `POOL_SCAN_SCRUB/RESILVER/ERRORSCRUB`, `DSS_NONE/SCANNING/FINISHED/CANCELED/ERRORSCRUBBING`, `PSS_FUNC..PSS_ISSUED` indices | present (mirrors C `sys/zfs_ioctl.h`) | `oxidefs/crates/oxidefs-user/src/pool.rs` (L146-258) |
| `vdev_state_to_name` | present with 8 states, mirrors C `zpool_state_to_name` exactly. C `vdev_state_t` is exactly these 8 values (RESILVERING/REPAIRING are `zpool_main.c` scan-stats display overlays; REPLACING is the `VDEV_TYPE_REPLACING` vdev type - none are states) | `oxidefs/crates/oxidefs-user/src/pool.rs` (L273-287) |
| `render_pool_status` | present (config tree + capacity); **no scrub block** (C `zpool status` prints a "scan" section with state/Start/End/Operation/Progress/Total/Errors) | `oxidefs/crates/oxidefs-user/src/pool.rs` (L465+) |
| `Dtl` (Device Teardown List — the "which ranges need resilvering" set) | **DONE (K7-1, `55ab3d9`)**: now a sorted, coalesced half-open interval set (`add_range(start,end)`, `need_resilver(start,end)` overlap test, `clear_range`, `full_range`, `size_bytes`, ...), 6 unit tests | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L390-520); seam `vdev/mirror.rs` (L158-166) |
| `Vdev` flat pre-order table (root idx 0; `children`/`parent`/`top` = `NonZeroU64` internal ids); `VdevKind::{Disk,File,Mirror,Missing,Replacing,Top,…}`; `VdevState` (8 states, no resilvering/replacing) | present; `Replacing` kind exists, unused by any code path | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` |
| `mirror_io_start` — correctable-error + DTL path (a failed leg on a healthy mirror records DTL + returns the good copy) | present (the repair-visibility seam K7-3 hangs off) | `oxidefs/crates/oxidefs-zfs/src/vdev/mirror.rs` |
| `vdev_config_generate` / `vdev_config_sync` / `vdev_mos_config_generate` / `vdev_label_init` / `vdev_label_clear` / `vdev_uberblock_load` + `Uberblock` (even/odd label protocol, `ub_rootbp`, slot ring) | present (K2/K8a) — the config-sync machinery `add`/`attach` must reuse | `oxidefs/crates/oxidefs-zfs/src/vdev/label.rs` |
| ZIO layer — `zio_read`/`zio_write`/`zio_read_phys`/`zio_write_phys`/`zio_claim`/`zio_subblock`; `ZioFlags::{IO_REPAIR, SELF_HEAL, RESILVER, SCRUB}`; fletcher-4 + checksum verify (test `read_of_corrupted_block_is_bad_checksum`) | present (K1/K9) — the physical read/write + repair-flag plumbing the scan and repair paths need is **already there** | `oxidefs/crates/oxidefs-zfs/src/io/api.rs`, `src/chksum/` |
| DMU read API for the scan walk — dnode `block(level,blkid)` / `top_level()` / `level_maxblkid()` / `get_next_blkid()` / `max_offset()` / `sync_block()` / `load_blocks()` / `try_claim()`; `Objset::{next_object,read,write,bonus}` | present (K9) — `dsl_scan_recurse`'s iteration target exists | `oxidefs/crates/oxidefs-zfs/src/dmu/{dnode,objset}.rs` |
| DSL sync-task machinery — `DslPool::{sync_task, early_sync_task, sync}` (`SyncJob` check + sync closures) | present (K4) — the C `dsl_pool_sync_task` hook the scan's per-txg setup/sync needs | `oxidefs/crates/oxidefs-zfs/src/dsl/synctask.rs` |
| DSL pool ops — `create_dataset`/`destroy_dataset`, `rewrite_mos_config`, `metaslab_array_obj()`, space accounting | present (K4/K9) | `oxidefs/crates/oxidefs-zfs/src/dsl/pool.rs` |
| Metaslab — `MetaslabGroup::{new, add_metaslab, alloc, free, claim, sync, encode_maps, from_geometry}`, `Metaslab::{alloc, claim, unclaim}` + spacemap codec | present (K9) — the growth path `vdev add` needs (`add_metaslab`) exists; the `rewrite_mos_config`-wired array growth must be verified (K7-D11) | `oxidefs/crates/oxidefs-zfs/src/metaslab/` |
| `Spa` — `create`/`import_opts`/`export`/`destroy`/`status`; **`Spa::sync` (L854+) is the scan hook point**: `run_sync_callbacks` (L871) → `vdev_config_sync` (L906-915) — data first, identity last (C `spa_sync` order) | present (K2); **no scan state, no scrub/add/attach verbs** | `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` |
| Engine verbs — `SpaPool::{create,open,tryimport,import,status,sync,export,destroy}` | present; **no** `scrub` / `cancel` / `add` / `attach` / `wait` verbs — **superseded (2026-10-01):** the K7-7 verbs landed (§2.7) | `oxidefs/crates/oxidefs-server/src/spa_engine.rs` |
| Control plane — `pool_scrub` (fakes "scrub started", bumps `scrub_count`, sets `last_scrub=0`); `vdev_add` (pushes a fake vdev row); `vdev_attach` (pushes a fake child row) | **fakes** over the old `oxidefs_core::Pool`, not the K2 SPA engine — must be re-routed to real verbs — **superseded (2026-11-16):** dual-path re-route done (§2.7); the fake fallback is kept, pinned by the `oxidefs-fuse` golden fixtures | `oxidefs/crates/oxidefs-server/src/control.rs` (L459, L565, L587) |
| CLI — `opool scrub` subcommand: `Command::Scrub {name, offline, resilver}` dispatch (L351), `cmd_scrub` (L1287) **print-only** ("would start scrub…"); has `-o`/`-T`; **no `-w`/`-s`/`-c`** (C has wait/status/cancel/pause/resume); **no `add` / `attach` subcommands at all** | print-only stubs; `engine_mode()` = `OFS_ROOT` set; status rendered via `render_pool_status` (no scrub line) | `oxidefs/commands/opool/src/main.rs` |
| Harness P07/P08/P09 | **defined** (`03_PLAN_integration_test_harness.md` §2), **not implemented** (only D01–D04, gate2/gate3, k4_matrix + `lib.sh`/`run.sh` exist) | `oxidefs/tests/parity/` |

**Consequence:** the *plumbing* (ioctl constants, stat structs, ZIO repair
flags, mirror DTL seam, config-sync, DMU traversal, metaslab growth) largely
exists; the *machinery* does not — there is no scan engine, no repair path,
no add/attach, no status population, no CLI verbs, and the control-plane
handlers are fakes. K7 = DTL/states (K7-1) → scan engine + sync hook
(K7-2/K7-6) → repair (K7-3) → add (K7-4) → attach/rebuild (K7-5) → engine
verbs + status/wait (K7-7/K7-8) → CLI (K7-9) → harness (K7-10) → interop
(K7-11).

---

## 1. Semantics — what K7 must get right

**Scrub = a per-txg scan state machine** (C `dsl_scan.c`, 5394 L in this
tree). The scan is not one I/O burst: it is a `dsl_scan_t` (state + cursor in
`dsl_scan_phys_t`: `scn_state`, `scn_txg_start`, `scn_txg_state`,
`scn_bucket`/`scn_obj`/`scn_nextobj`/`scn_nextblkid`,
`scn_next_level`/`scn_blkid`, `scn_dnode`, flags) that advances **one txg
slice per `spa_sync`**, driven by two per-txg callbacks:
`dsl_scan_setup_check` (:854, runs early, before data sync — C
`dsl_pool_sync_task`'s check phase) and `dsl_scan_setup_sync` (:868, runs
late — the sync phase). States: `INITIALIZE → STARTING → STARTED →
RESTARTING → FINISHED` (the `DSS_*` values are mirrored in
`oxidefs-user/src/pool.rs` L156-168). **Pause/resume is *not* a scan state** —
C 2.4.4 `dsl_scan.h` has no `DSS_SUSPENDED`; it is the in-memory-only
`DSF_SCRUB_PAUSED` flag (`dsl_scan.h:78`), guarded by
`dsl_scan_scrubbing()` / `dsl_scan_is_paused_scrub()` and surfaced through
`pss_pass_scrub_pause` / `pss_pass_scrub_spent_paused`.
A scrub started at txg *T* covers every block in every dataset whose birth
txg ≥ `scn_txg_start`; iteration order is object → level (top-down) → blkid
(C `dsl_scan_recurse` :2211 → `dsl_scan_visitdnode` :2335 →
`dsl_scan_visitbp` :2364). Stats accumulate into the `zpool_scrub_stat_t`
surface (`zs_bytes_to_scan` / `_scanned` / `_skipped` / `_errors`, pct) —
the `ZpoolScrubStat` mirror already exists (`oxidefs-core/src/cabi.rs` L687);
nothing fills it yet.

**Repair** (C `dsl_scan_scrub_cb` :4833, `dsl_scan_scrub_done` :4895, I/O in
`scan_io_queue_*` :3222-3542): for each visited block the scan issues a raw
physical read per leaf vdev leg; if one leg fails checksum (the
`read_of_corrupted_block_is_bad_checksum` case) the good leg's bytes are
written back to the bad leg via **physical** I/O with
`ZioFlags::IO_REPAIR | SELF_HEAL` (both flags already exist in
`oxidefs-zfs/src/io/api.rs`) — the repair bypasses the DMU/ARC write path
deliberately (C `scan_io_queue_write`). A repaired block counts as *error +
repaired*; an unrecoverable one as *error only*. The `mirror_io_start`
DTL path (`vdev/mirror.rs`) already records "this leg is stale" — K7-3
turns that record into a real repair.

**Resilver** (C `vdev_rebuild.c:1028 vdev_rebuild`, ranges in
`vdev_rebuild_phys_t`): `vdev attach target new-child` marks `target`
(replaceable single-disk vdev), adds `new-child` to its **mirror** parent as
a `replacing` child, and starts a scan in `RESILVER` mode that copies
`target → replacing` for exactly the DTL ranges (a fresh child starts with
the **whole device** as DTL — safe over-copy, C default). On scan
completion the mirror swaps children (`vdev_mirror_state_change`,
`vdev_mirror.c:939`), DTL is cleared, config is synced. Writes that land on
the mirror while the child is missing are recorded to the DTL (the
`Dtl::add_range` stub — K7-1 upgrades it to a range set, C
`dsl_scan_need_resilver` :3769 is the membership reference).

**Add** (C `zfs_ioc_vdev_add` `zfs_ioctl.c:2045` → `spa_vdev_add`
`spa.c:7941`): open new vdev(s) (label init — `vdev_label_init` exists),
attach them under the root as a new **top-level** vdev (C
`vdev_add_parent`/`vdev_add_child`), grow the metaslab array
(`MetaslabGroup::add_metaslab` exists), recompute the config **`guid_sum`**
(the config nvlist is imported into C by its `guid_sum`, so a hand-edited
tree that doesn't recompute is rejected at import — this is the classic
`vdev add` parity trap), and `vdev_config_sync` the new tree
(even → uberblock → odd, the existing K2 protocol). The MOS config
(`rewrite_mos_config`, `dsl/pool.rs`) must list the new metaslab array. One
transaction: data/identity land before the label identity (existing
create/export discipline in `spa/mod.rs`).

**Wait** (C `zfs_ioc_wait` `zfs_ioctl.c:4691`, `ZFS_IOC_WAIT` 0x5a53 —
constant already present): block until the pool's in-flight op (scan)
reaches `DSS_FINISHED`/`DSS_CANCELED`. `opool scrub -w` is the C
`zpool scrub -w` parity (C `zpool_do_scrub` `zpool_main.c:8526`).

**Crash consistency.** A successful `add`/`attach` is one config-sync
transaction (labels last) — a crash mid-`add` leaves the old topology
importable. Scan state: C persists it (MOS scan ZAP + per-vdev rebuild
ZAP) so a crash mid-scrub **restarts** the scan (`dsl_scan_restart_resilver`
:1443, eligibility via `dsl_scan_assess_vdev` :5296 + DTL). **MVP decision:
scan state is in-memory on `Spa`** (status surface + per-txg advancement),
and a reopen with an in-flight scan resets it to idle — a documented
deviation; persisted-scan restart is the K8b refinement (K7-D6).
**Refinement (2026-11-17):** the `replacing` RESILVER is the exception —
a re-import mid-resilver no longer wedges the pool in `replacing`:
`Spa::resume_resilver` re-drives the lost scan from the re-imported
`replacing` node (C `dsl_scan_restart_resilver`), triggered by the
bridge's `pending_resilver` registry flag (§2.5/§2.6, 2026-11-17).
The gate (P07–P09) does not test crash-mid-scrub.

**Error-text parity.** `scrub start` on a scanning pool, `attach` on an
already-mirrored vdev, `add` with a bad device, `wait` with no op in flight
all carry C's exact stderr text + rc (S01/S03 precedent: the harness diffs
stderr — texts live in `lib/libzfs/libzfs_pool_scrub.c` and
`cmd/zpool/zpool_main.c`, grab at port time).

---

## 2. Implementation (work items)

Order matters: **1 (DTL/states) → 2/6 (scan engine + hook) → 3 (repair) →
4 (add) → 5 (attach) → 7/8 (engine verbs + status) → 9 (CLI) → 10 (harness)
→ 11 (interop)**. Each item lists the C reference, the state today, where it
lands in *this repo*, and the unit test that must exist when it's done.

### 2.1 DTL range set + vdev state machine (K7-1)

- **Status (2026-10-01):** Part 1 (DTL range set) is DONE and committed
  (`55ab3d9`). `Dtl` is now a sorted, coalesced half-open interval set
  (`add_range(start,end)` merges overlapping/adjacent, `need_resilver(start,end)`
  is the overlap test, `clear_range` excises/splits, `full_range(size)`,
  `size_bytes()`, `is_empty()`, `range_count()`, `ranges()`); `mirror_io_start`
  records the real `[offset, offset+size)` asize interval on the
  correctable-error path. 6 unit tests in `vdev/mod.rs` cover single/merge,
  order-independence, overlap semantics, full-range, clear splits, and size
  summing. **Parts 2-3 (the "state machine" additions) were a misreading of C
  and are DROPPED from K7-1** (verified against `/ssd/src/rust/zfs` =
  `/home/alexander/zfs`, OpenZFS 2.4.99/master, which agrees with the vendored
  2.4.4): `vdev_state_t` is exactly 8 values (UNKNOWN..HEALTHY) in both, and
  `vdev_aux_t` has no RESILVERING/REPAIRING either. C never represents these
  three as vdev states:
  - **RESILVERING / REPAIRING / "awaiting resilver"** are DISPLAY overlays in
    `zpool status` derived from **scan stats** (`dsl_scan_stat_t`), not stored
    states. C `zpool_main.c:3131` prints "(resilvering)" when
    `pss_state==DSS_SCANNING && vs_state==VDEV_STATE_HEALTHY &&
    vs_scan_processed!=0 && pss_func==POOL_SCAN_RESILVER`, "(repairing)" for a
    scrub/error scan with work pending on that vdev, and "(awaiting resilver)"
    when `vs_resilver_deferred` is set. The pool-level
    `ZPOOL_STATUS_RESILVERING` is the same scan-derived fact
    (`pss_func==POOL_SCAN_RESILVER && pss_state==DSS_SCANNING`).
  - **REPLACING** is a **vdev type** (`VDEV_TYPE_REPLACING`="replacing", a
    config-tree node type), already modeled as `VdevKind::Replacing`. Rebuild
    progress is the `vdev_rebuild` subsystem (`vdev_rebuild_stat_t` /
    `vdev_rebuild_state_t` {NONE,ACTIVE,CANCELED,COMPLETE}; pool-level
    `ZPOOL_STATUS_REBUILDING` from `vrs_state==VDEV_REBUILD_ACTIVE`).
  - **REPAIRING as a stored state does not exist** in C (no
    `VDEV_AUX_REPAIRING`, no `ZPOOL_STATUS_REPAIRING`); "repairing" is only
    the scan-derived display label above.
  So there is nothing to add to `VdevState` (it already matches the 8-state C
  enum, and the "match C exactly" ABI invariant holds with no conflict).
  RESILVERING/REPAIRING display re-scopes to **K7-2 (scan engine) + K7-8
  (`render_pool_status`)** - the raw fields already exist in
  `oxidefs-user/src/pool.rs` (`VS_SCAN_PROCESSED`, `VS_RESILVER_DEFERRED`,
  `PSS_FUNC`/`PSS_STATE`, `POOL_SCAN_RESILVER`, `DSS_SCANNING`); REPLACING (a
  vdev kind, already done) + rebuild stats belong to **K7-5**.
- **C reference:** `include/sys/vdev_rebuild.h` (`vdev_rebuild_phys_t` -
  the DTL range layout), `dsl_scan.c:3769 dsl_scan_need_resilver` (range
  membership semantics), `vdev_mirror.c:605 vdev_mirror_io_start` (the DTL
  write-path record). The state surface is the 8-value `vdev_state_t`
  (`include/sys/fs/zfs.h`) - unchanged; RESILVERING/REPAIRING are
  `zpool_main.c` scan-stats overlays and REPLACING is the
  `VDEV_TYPE_REPLACING` vdev type (see status note).
- **State today:** `Dtl` is a `u64` counter (`vdev/mod.rs` L393-408 —
  `need_resilver` returns "anything unreplicated"). `VdevState` (8 states)
  and `VdevAux` (21) already match C; `vdev_state_to_name` (`pool.rs` L273)
  mirrors C `zpool_state_to_name`; `VdevKind::Replacing` already exists.
- **Where:** `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` — replace the
  counter with a sorted, coalesced **range set** (`add_range(start, end)`,
  `need_resilver(start, end) -> bool`, `clear_range`, `full_range()` for a
  fresh child, `size_bytes()`, `is_empty()`, `range_count()`, `ranges()`);
  keep the public method names so the existing `mirror_io_start` call sites
  keep compiling. `vdev/mirror.rs` — record the real `[offset, offset+size)`
  interval on the correctable-error path. **No change to `VdevState` or
  `vdev_state_to_name`** (see status note: C does not add those states); the
  RESILVERING/REPAIRING overlay is a K7-8 `render_pool_status` concern and
  REPLACING is the existing `VdevKind`.
- **Acceptance test:** `vdev/mod.rs` unit tests (done) — interval add/merge
  (adjacent + overlapping + contained), order-independence, exact containment
  queries (`dsl_scan_need_resilver` parity on a fixed case list),
  `full_range` ⇒ every byte needs-resilver, `clear_range` split/excise, and
  size summing. (The original spec's "mirror state-transition table ...
  RESILVERING, REPLACING" test is dropped: those are not `vdev_state_t`
  values in C - see status note.)

### 2.2 The scan engine — `dsl_scan` port (K7-2)

- **Status (2026-10-01):** The **core is DONE** and committed: new
  `oxidefs/crates/oxidefs-zfs/src/dsl/scan.rs` (+ `dsl/mod.rs` declaration
  and re-exports), 14 unit tests, `cargo test --workspace` green
  (oxidefs-zfs 935/935) and the `no_std` check clean. What it provides:
  - `DslScanState` - C `dsl_scan_state_t` (5 values, `as_u64` /
    `from_u64` round-trip verified).
  - `DdtBookmark` (32 B), `ZbookmarkPhys` (32 B) and `DslScanPhys` -
    byte-for-byte mirrors of C `dsl_scan_phys_t` (24 u64 = 192 B,
    `SCAN_PHYS_NUMINTS` = 24; layout test asserts size/align).
  - `DslScan` - the in-memory state + stats machine: `new(func, txg_start)`
    (state = Scanning, TXG window `[txg_start, txg_start]`),
    `setup_sync(txg)` (widens `scn_max_txg`/`scn_cur_max_txg`, C
    `dsl_scan_setup_sync`; no-op once terminal),
    `advance_cur_min_txg(txg)`, `set_start_time`/`set_end_time` (the
    machine is clock-free - `no_std`), `visit(bm, size, hole)` (hole ->
    `scn_skipped`, else `scn_examined`, cursor advances; C
    `dsl_scan_visitbp`), `set_to_examine(bytes)`, `record_processed(bytes)`
    / `record_error()` (the K7-3 repair folds), `finish()` / `cancel()`
    (terminal states are absorbing), `pct()` (= `min(100,
    (examined+skipped)*100/to_examine)`, 0 when nothing to examine),
    flag get/set/clear with only `DSL_SCAN_FLAGS_MASK` persisted (C keeps
    `DSF_SCRUB_PAUSED` in-memory), `status() -> ZpoolScrubStat`
    (`zs_state`: RESILVER scanning -> 4, SCRUB/ERRORSCRUB scanning -> 3,
    other scanning -> 1, terminal/none -> 0 idle; byte counters, txgs,
    times, pct), and `to_phys()`/`from_phys()` (the K7-D6 persistence seam;
    unknown `scn_state` degrades to `DSS_NONE`).
  - **Left for K7-3:** the per-txg traversal (`dsl_scan_recurse` /
    `dsl_scan_visitdnode` over the dnode/objset iteration target) and the
    per-leg physical read/repair I/O (`scan_io_queue_read/_write`), whose
    results fold into `record_processed`/`record_error`; the DDT scrub
    phase (the `scn_ddt_class_max`/`scn_ddt_bookmark` fields are carried
    through losslessly, unused by the MVP paths).

- **Status (2026-11-17, cont'd):** the scan engine now carries the
  **RESILVER mode** used by the attach/replace verbs — `Spa` holds a
  `scan: Option<ActiveScan>` (`DslScan` + `ResilverCtx`);
  `start_resilver_scan` creates a `POOL_SCAN_RESILVER` scan (refusing with
  `PoolStateError` EBUSY when one is not done); and `Spa::sync` drives a
  per-txg RESILVER slice via `drive_active_scan` (`resilver_copy_slice`,
  `RESILVER_QUANTUM` = 4 MiB) before completing. On settle, `finish_resilver`
  performs the C-parity surgery (Attach arm → flip the `replacing` node to
  `Mirror`; Replace arm → drop old + `replacing`, promote the fresh leg,
  top-replace guid handoff via `replacing.parent == 1`) and re-drives
  `commit_mos_config` + a nested `sync` + `catch_up_unreached_legs`.
  **Re-import resume (2026-11-17):** `Spa::resume_resilver(is_attach,
  time)` re-drives a scan that was lost when the pool was dropped
  mid-resilver (C `dsl_scan_restart_resilver`) — it locates the re-imported
  `replacing` node, requires exactly two open leaf children, re-seeds the
  fresh-leg DTL, reconstructs the Attach / Replace completion arm
  (top-replace guid handoff), and restarts from offset 0 (a safe over-copy).
  Idempotent: a no-op `Ok(())` when no `replacing` node is present (already
  settled) or a scan is already in flight.

- **C reference:** `module/zfs/dsl_scan.c` — `dsl_scan_init` :478,
  `dsl_scan_sync_state` :807, `dsl_scan_setup_check` :854,
  `dsl_scan_setup_sync` :868, `dsl_scan` (common start) :992,
  `dsl_scan_done` :1089, `dsl_scan_recurse` :2211,
  `dsl_scan_visitdnode` :2335, `dsl_scan_visitbp` :2364,
  `dsl_scan_sync` :4354; state/cursor layout in
  `include/sys/dsl_scan.h` (`dsl_scan_phys_t`).
- **State today:** the K7-2 **core** (above) is in
  `oxidefs-zfs/src/dsl/scan.rs`; nothing else scan-shaped exists yet -
  no traversal, no per-leg I/O (K7-3), no engine verb (K7-7), no status
  population (K7-8). The iteration target is ready: dnode `top_level()`/`block(level,blkid)`/`level_maxblkid()`/
  `get_next_blkid()`/`max_offset()` (`dmu/dnode.rs`), `objset::next_object`
  (`dmu/objset.rs`); the per-txg hook is ready: `DslPool::{sync_task,
  early_sync_task}` (`dsl/synctask.rs`); the stats sink is ready:
  `ZpoolScrubStat` (`oxidefs-core/src/cabi.rs` L687).
- **Where:** new `oxidefs/crates/oxidefs-zfs/src/dsl/scan.rs` (+ `mod.rs`
  declaration): a `DslScan` struct mirroring `dsl_scan_phys_t` (state,
  `txg_start`, `txg_state`, cursor: bucket/obj/nextobj/level/blkid, dnode
  handle, flags) + `ScanStats` accumulating into a `ZpoolScrubStat`.
  Methods: `init(dp, txg)`, `setup_check(tx)` (early sync closure: advance
  the cursor through one txg's objects/blocks, issue per-leg physical reads),
  `setup_sync(tx)` (late sync closure: fold results, count repaired/errors,
  advance `scn_txg_state`), `done(complete, tx)` (→ `FINISHED`, stats final),
  `status() -> ZpoolScrubStat`. The per-txg slice advances via the existing
  `SyncJob` check/sync closures; **no new sync machinery**.
- **Acceptance test:** engine-level test — a 2-dataset pool with known
  block layout: `init` at txg T, run N `sync()`s until `FINISHED`; assert
  every non-hole block was visited exactly once (`to_examined == examined +
  skipped`, examined count equals the planted block count), cursor advanced
  monotonically, and the `ZpoolScrubStat` surface matches (state, pct,
  counters). A "scan over a clean mirror" test asserts **zero** repair I/O.

### 2.3 Scrub repair — read-from-good-leg + rewrite (K7-3)

- **Status (2026-10-01):** DONE and committed (`a76149a`): new
  `oxidefs/crates/oxidefs-zfs/src/dsl/scrub.rs` (`ScrubBlockOutcome` +
  per-leg read + verify + repair, 9 unit tests), `LegExecutor` in
  `spa/executor.rs` (a single-leaf `ZioExecutor`, exported from `spa/mod.rs`),
  `Spa::scrub(unix_time) -> ZpoolScrubStat` in `spa/mod.rs` (opens the MOS
  read-only via the existing `DslPool::{sb,arc,exec}` accessors, enumerates
  the (bookmark, block pointer) pairs, drives `scrub_blocks`, finishes the
  K7-2 scan), and the previously-missing C-ABI field
  `ZpoolScrubStat.zs_bytes_processed` (`oxidefs-core/src/cabi.rs`, mapped
  from `DslScan::processed` in `scan.rs` - the `zpool status` "repaired"
  field; the layout test updated accordingly). Fold (the K7 contract, plan
  §2.3): clean -> examined; repaired -> examined + error +
  `processed += psize` (once per block, not per leg); unrecoverable (no good
  leg, or the repair write fails) -> examined + error only; hole/embedded ->
  skipped, no I/O. Three P07 acceptance tests in `spa/mod.rs` (plan §2.3
  "Acceptance test"): `scrub_of_clean_mirror_issues_no_repair_io`
  (fresh mirror: `zs_errors == 0`, `zs_bytes_processed == 0`,
  `zs_bytes_examined > 0`),
  `scrub_repairs_a_corrupted_mirror_leg_and_is_clean_on_rescan` (corrupt leg
  1's bytes at a MOS block's device offset -> `zs_errors == 1`,
  `zs_bytes_processed == psize`, the bad leg byte-identical to the good leg,
  the block reads back through the ARC with checksum verified, second scrub
  `zs_errors == 0` / `zs_bytes_processed == 0`), and
  `scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan` (corrupt
  leg 1's bytes at a real level-0 DATASET block's device offset -> same
  asserts) — added 2026-10-16 with the traversal fix below, the scrub's
  block enumeration now covering MOS **and** the dataset data objsets.
  `cargo test --workspace` green (oxidefs-zfs 1209/1209 lib), `no_std`
  check clean.
- **Status (2026-10-16):** traversal fix — `Spa::gather_scan_blocks` now
  iterates `once(MOS_OBJSET_ID).chain(datasets().keys())`, opening each
  objset via the new read-only `DslPool::open_objset_for_scan(&self, id,
  txg)` (`dsl/pool.rs`): it builds a record on a CLONED superblock from the
  dataset's `ds_bp` when one is absent (B→A lazy records are never inserted
  into `sb.objsets` — `DslPool::open_dataset_objset` does that lazily), so
  the pool state is untouched and the open is `&self`/scrub-safe (a scrub
  must not mark datasets dirty). Previously only the MOS objset was
  enumerated, so a corrupted file-data block was never visited — the
  corruption→repair leg of the P07 oxide gate was self-SKIP'd as a
  "documented engine gap" (K7-D4/K7-D5, §2.10) when in fact the repair
  machinery worked; only the traversal scope was missing. With this, the
  P07 gate is green on **both** backends (see §2.10, 2026-10-16 entry).

- **C reference:** `dsl_scan.c:4833 dsl_scan_scrub_cb`, `:4895
  dsl_scan_scrub_done`, `:3222-3542 scan_io_queue_read/_write`; the mirror
  compare in `vdev_mirror.c:605 vdev_mirror_io_start`.
- **State today:** `ZioFlags::{IO_REPAIR, SELF_HEAL}` +
  `zio_read_phys`/`zio_write_phys` exist (`io/api.rs`); checksum
  verification exists (test `read_of_corrupted_block_is_bad_checksum`);
  `mirror_io_start` already has the correctable-error + DTL record path.
- **Where:** inside the K7-2 scan loop's per-block step: (1) physical read
  of the block on each mirror leg; (2) on checksum mismatch, compare the
  good leg's bytes against the block's expected checksum; (3) write the good
  bytes to the bad leg with `zio_write_phys` +
  `IO_REPAIR | SELF_HEAL`; (4) count: `errors += 1` and the repaired
  counter (C `processed`/`repaired` semantics — the `zpool status` "Errors"
  + "repaired" fields). Unrecoverable (both legs bad) → error only, scan
  continues (C: a scan survives per-block failure; the *pool* may fault).
- **Acceptance test:** the P07 corruption unit test — mirror pool, write a
  file, corrupt one leg's bytes in the backing `MemDevice` (or file) with a
  known pattern, start scrub, `sync()` to `FINISHED`; assert: the bad leg's
  bytes now match the good leg, the data reads back with correct md5,
  `errors == 1` with repair counted, second scrub is clean (zero errors).

### 2.4 `vdev add` — single + mirror as new top-level vdev (K7-4)

- **Status (2026-10-01):** DONE (config/identity MVP) and committed
  (`97f194d`): `Spa::vdev_add(leaves, time) -> OxideResult<()>` in
  `spa/mod.rs` — adds a single disk/file leaf (its own top) or a mirror of
  several (a `Mirror` top + its legs) as a **new child of the root**. It
  builds the new vdev(s) in the flat table, **recomputes `guid_sum`
  bottom-up over the whole tree** (the parity trap), opens the new vdevs
  (children before parents), regenerates the config nvlist
  (`vdev_config_generate`), label-inits the new leaves (`vdev_label_init`),
  then commits the config + the uberblock (with the new `ub_guid_sum`) to
  **every** leaf via `self.sync(time)` (C `vdev_config_sync` order — identity
  last, so a crash never references a vdev its labels don't carry). The C
  `vdev_add` EBUSY checks are preserved: an in-call duplicate leg, a leg
  already in the pool, or a leg that already carries a pool label is refused
  (`Error::AlreadyExists`). Two acceptance tests in `spa::tests`:
  `vdev_add_single_and_mirror_updates_config_identity` (single-disk pool +
  data; add one disk then a mirror; assert the flat table + the three tops in
  `status()` + the on-disk config, `guid_sum` pinned to the recomputed
  root/tops/legs formula, existing data / `data_region_size` / dataset intact,
  and export → re-import still shows the three tops with data intact) and
  `vdev_add_refuses_in_use_and_duplicate` (a leg already in the pool and a
  leg passed twice → `AlreadyExists`). `cargo test -p oxidefs-zfs` green
  (948/948, was 946; +2); the three integration targets pass.
  **Scope decision:** this single-address-space architecture (the DVA's
  `vdev` field is always 0, space is one contiguous `[0, data_region_size)`,
  the allocator is one global `MetaslabGroup`) **cannot** yet give an added
  top its **own** allocatable space — that needs the DVA vdev-id routing +
  per-top metaslabs C uses, which is **out of scope / high-risk** against the
  existing test base. K7-4 therefore commits the new top to the pool's
  **config + identity only** (it appears in the config, `status`, the
  uberblock `ub_guid_sum`, and survives export → re-import); its leaves start
  unpopulated (a K7-5 scrub would replicate them), and the "Where" step-3
  metaslab growth + K7-D11 array-growth verification is **deferred** to the
  multi-address-space work. This matches the acceptance test's intent (config
  carries the tops, `guid_sum` recomputed, `status` shows them, data intact,
  re-import works); the interop half stays in K7-11.

- **C reference:** `zfs_ioctl.c:2045 zfs_ioc_vdev_add` → `spa.c:7941
  spa_vdev_add` (`vdev_add_parent`, `vdev_add_child`, metaslab grow, config
  sync); CLI text `cmd/zpool/zpool_vdev.c` (`zpool_do_add`).
- **State today:** everything the add path needs exists individually —
  `vdev_label_init`, `vdev_config_sync`, `Uberblock` (all
  `vdev/label.rs`); `MetaslabGroup::new`/`add_metaslab` (K9);
  `rewrite_mos_config` + `metaslab_array_obj()` (`dsl/pool.rs`);
  `VdevKind::Top` (the table already models a top vdev — `Spa::create`
  builds exactly this tree). What's missing: the *operation* on an existing
  open pool.
- **Where:** `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` —
  `Spa::vdev_add(devices: &[DeviceSpec]) -> OxideResult<()>`:
  1. open/label-init each new leaf (`vdev_label_init`);
  2. build the new top vdev in the `Vdev` table (children of root idx 0,
     `top` pointers, `VdevKind::Top` or `Mirror` for a mirror spec);
  3. create its metaslab group (`MetaslabGroup::new`/`from_geometry`) and
     extend the array (K7-D11 verification of the `rewrite_mos_config`
     path);
  4. recompute the config nvlist via `vdev_config_generate` — **`guid_sum`
     must be recomputed from the new tree** (the parity trap);
  5. `vdev_config_sync` (even → uberblock → odd).
  Single transaction; failure before the config sync leaves the pool
  unchanged (no partial labels: `vdev_label_clear` the new leaves on error).
- **Acceptance test:** engine-level test — single-vdev pool + data:
  `vdev_add([disk])` then `vdev_add([disk, disk])` (mirror); assert: config
  has 2 top vdevs, `guid_sum` equals the recomputed sum (pin the formula in
  a unit test on a synthetic tree), `status` shape shows both tops, existing
  data md5 intact, pool re-imports from labels after `destroy`/re-`import`.
  Interop half (C imports + `zpool status -v` the added tree) runs in K7-11
  (B→A gated by K9-G3 write path).

### 2.5 `vdev attach` / rebuild — single → mirror + resilver (K7-5)

- **Status (2026-10-01):** DONE (single→mirror + resilver MVP) and
  committed (`a0522af`): `Spa::vdev_attach(path, kind, dev, psize, time)
  -> OxideResult<()>` in `spa/mod.rs` — attaches a fresh Disk or File leg
  to an existing single-leaf top, transforming it into a 2-leg mirror, then
  synchronously resilvers the fresh leg from the source leg (a physical byte
  copy, one block at a time, via the MOS object/bptree walk); the fresh leg's
  DTL is set to `full_range(data_region_size)` before the copy and cleared to
  empty after; the config nvlist + `guid_sum` are recomputed bottom-up and
  committed to all legs via `self.sync(time)`. New
  `resilver_block` + `pub fn resilver_blocks(source, dest, base, txg, blocks,
  dtl) -> Result<usize, ZioError>` in `dsl/scrub.rs` (per-block:
  `leg_read_verify` the source, write physical bytes to dest with
  `ZioPriority::Rebuild` + `IO_REPAIR|SELF_HEAL|RESILVER`; skips
  holes/embedded and already-cleared DTL ranges). C-parity refusals:
  non-leaf target → `Error::NotSupported` (C `!vdev_op_leaf → ENOTSUP`);
  in-use or duplicate device → `Error::AlreadyExists`; fresh leg smaller
  than source → `Error::NoSpaceLeft`. Three acceptance tests in
  `spa::tests`: `vdev_attach_single_to_mirror_resilvers_the_new_leg` (4-vdev
  table, mirror with 2 Healthy legs, DTL empty, byte-identical MOS blocks on
  both legs, `used_space`/`data_region_size` unchanged, dataset intact,
  export → re-import shows the mirror),
  `vdev_attach_refuses_a_non_leaf_target` (mirror top → `NotSupported`),
  and `vdev_attach_refuses_in_use_and_duplicate` (→ `AlreadyExists`);
  one unit test in `dsl::scrub`:
  `resilver_copies_the_good_leg_byte_exact_to_the_fresh_leg`.
  `cargo test -p oxidefs-zfs` green (952/952, was 948; +4).
  **Scope decision:** the MVP is **synchronous** — the entire resilver runs
  in one call before returning; per-txg slicing, crash-consistent DTL
  resumption, and mid-resilver write fan-out are deferred to K7-6 (scan hook
  into `Spa::sync`). The fresh leg is a cold replica kept current by future
  scrubs, not yet wired into the write path. Attaching to an existing mirror
  (multi-leg) is refused per C (`!vdev_op_leaf`). No `VdevKind::Replacing`
  node is used — the plain 2-leg mirror is simpler, re-importable, and
  tracked by the child's DTL + state.

- **Status (2026-11-17, cont'd):** the synchronous MVP is superseded by the
  async path — the attach/replace verbs **emit a real `replacing` node**
  (C `replacing` mirror-alias shape) and complete via a **per-txg RESILVER
  scan** rather than a synchronous full copy, so the `replacing` node stays
  visible and re-importable for the entire in-progress window (the earlier
  "plain 2-leg mirror, no in-progress window" caveat no longer applies now
  the K7-2 scan engine exists). Pinned by
  `vdev_attach_resilver_slices_per_txg` (per-txg slicing) and
  `vdev_attach_write_during_resilver_reaches_the_fresh_leg` (mid-resilver
  fan-out + fresh-leg write wiring), plus the re-import pins in
  `oxidefs-server` `spa_engine::tests`: `attach_reimports_while_in_progress`
  (acceptance pin), `replace_reimports_while_in_progress` (top-replace guid
  handoff + registry prune), and
  `replace_mirror_leg_reimports_while_in_progress` (mirror-leg replace
  resume). **Re-import resume (2026-11-17):** the RESILVER ran entirely
  in-memory, so a drop + re-import before settle lost the scan and wedged
  the pool in `replacing`; `Spa::resume_resilver` (`spa/vdev.rs`) re-drives
  a lost scan from the re-imported `replacing` node, and `oxidefs-server`
  `spa_engine` persists a `pending_resilver` flag in the registry
  (`spa_pools.json`) so `SpaPool::open` resumes it — the old leg stays
  registered until the settling `sync` prunes it.

- **C reference:** `zfs_ioctl.c:2137 zfs_ioc_vdev_attach` →
  `vdev_rebuild.c:1028 vdev_rebuild`; `include/sys/vdev_rebuild.h`
  (`vdev_rebuild` API: `vdev_rebuild_stop_wait` / `_restart` /
  `_clear_sync` / `_get_stats`); resilver range selection in
  `dsl_scan.c:3769 dsl_scan_need_resilver`; completion in
  `vdev_mirror.c:939 vdev_mirror_state_change`.
- **State today:** `VdevKind::Replacing` exists (unused); the DTL is a
  counter (K7-1 fixes); the RESILVER scan mode is the K7-2 engine with a
  `RESILVER` flag + a range source (C `dsl_scan` RESILVER mode copies
  source→dest for DTL ranges only).
- **Where:** new `oxidefs/crates/oxidefs-zfs/src/vdev/rebuild.rs`:
  `attach(pool, target_leaf, new_device, txg)`:
  1. label-init the new device;
  2. insert it into the target's mirror parent as a `replacing` child (or
     create the mirror — a single-disk "pool vdev" becomes
     `mirror(replacing(source), child)` per C);
  3. DTL = `full_range()` (fresh child) or union with existing (C default);
  4. start the K7-2 scan in RESILVER mode, range source = the target's DTL:
     for each range, physical read from source, physical write to the child
     (`IO_REPAIR | RESILVER`);
  5. on `FINISHED`: mirror state change → child `ONLINE`, source unmarked,
     DTL cleared, config sync.
  `Spa::vdev_attach(...)` in `spa/mod.rs` drives it; `Spa::sync` runs the
  per-txg slices (K7-6).
- **Acceptance test:** engine-level test — single-disk pool + data:
  `vdev_attach(target, newdev)`; assert: config shows mirror with new child
  in RESILVERING, after N `sync()`s child is ONLINE + DTL empty, data md5
  intact; attach onto an already-mirrored vdev fails with the C parity
  error; a write landing on the mirror *during* resilver is recorded to the
  DTL and covered by the final pass (plant it, assert the child's bytes
  match afterwards).

### 2.6 Scan hook into `Spa::sync` + crash consistency (K7-6)

- **Status (2026-10-01):** DONE (scan hook + start/cancel/status verbs) and
  committed: `Spa` gains a private `scan: Option<ActiveScan>` field
  (the `DslScan` state machine + the block list + I/O context), and
  `sync()` drives an active scan via `scrub_blocks` after the DSL data
  callbacks and before the config sync (C `spa_sync` order: scan check →
  data sync → scan sync → labels last; a no-op when no scan is in
  progress). Three new verbs: `start_scan(func, unix_time)` (enumerates
  the MOS blocks, computes `to_examine`, creates the `DslScan`, stores it
  on `Spa`; refuses with `PoolStateError` if a scan is already active —
  C `EBUSY`), `scan_status() -> Option<ZpoolScrubStat>` (`None` when no
  scan; the in-progress or terminal stats when one exists), and
  `cancel_scan(unix_time)` (moves to `DSS_CANCELED`, pool unaffected). MVP
  reopen semantics: import finds no persisted scan state → scan idle;
  the in-flight scan is dropped, not resumed (K7-D6, documented). Three
  acceptance tests in `spa::tests`:
  `sync_with_active_scan_advances_and_finishes` (start scrub → assert
  `zs_state == 3` / `zs_pct == 0` → `sync()` → assert `zs_state == 0` /
  `zs_pct == 100` / `zs_bytes_to_scan == zs_bytes_examined`, dataset
  intact), `sync_without_scan_is_noop` (no scan started → `sync()`
  behaves as before, `scan_status()` is `None`, pool functional), and
  `cancel_scan_mid_sweep_leaves_pool_intact` (start scrub → `cancel_scan`
  → assert `zs_state == 0` / `zs_pct == 0`, pool still open and dataset
  intact). `cargo test -p oxidefs-zfs` green (955/955, was 952; +3).
  **Scope decision:** the MVP scan is driven by `sync()` but completes in
  a single slice (the MVP target is the MOS only — one objset, all blocks
  processed in one pass); per-txg incremental slicing across multiple
  `sync()` calls (C `dsl_scan_setup_check` / `dsl_scan_setup_sync` per-txg
  hooks) and crash-consistent DTL resumption are deferred to the full
  engine-verb work (K7-7+). The one-shot `Spa::scrub` (K7-3) is
  unchanged and remains available as the synchronous path.

- **Status (2026-11-17, cont'd):** the re-import safety hook lands here —
  `Spa::sync` (`spa/sync.rs`) now runs a **per-sync convergence pass**:
  after the DSL data commit succeeds, if the pool has a `replacing` node
  then `catch_up_unreached_legs(None)` converges every current leg to the
  fan-out source's data region at the sync boundary (C mirror invariant:
  all legs are full replicas at a sync point). This compensates for the
  frozen `fanout_legs` list (frozen at create/import) so that a non-fan-out
  leg added mid-window (the mirror-leg `replacing` child) is caught up
  rather than left stale across a drop + re-import. `catch_up_unreached_legs`
  (`spa/vdev.rs`) now enumerates legs by descending into `replacing`
  children (a `replacing` node's leaf children are current legs), so the
  mid-window mirror-leg shape finds its source leg under the `replacing`
  node.

- **C reference:** the C ordering in `spa_sync` — the scan's
  `setup_check`/`setup_sync` run as per-txg tasks *inside* the pool sync,
  before `vdev_config_sync`; restart on open in
  `dsl_scan.c:1443 dsl_scan_restart_resilver` (eligibility
  `dsl_scan_assess_vdev` :5296).
- **State today:** `Spa::sync` (`spa/mod.rs` L854+) already runs the
  `run_sync_callbacks` (L871) → `vdev_config_sync` (L906-915) sequence — the
  hook point is there; there is no scan state on `Spa`.
- **Where:** `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — `Spa` gains
  `scan: Option<DslScan>`; `sync()` routes: if scan active → run its
  `setup_check` slice before the DSL data callbacks, `setup_sync` after,
  then `vdev_config_sync` as today (C order preserved: scan bookkeeping
  commits with the txg, labels last); `scrub(mode, flags)` /
  `cancel_scrub()` / `scan_status()` verbs on `Spa` delegate to
  `DslScan`. Reopen semantics: import finds no persisted scan state (MVP) →
  scan idle; the in-flight scan is *dropped*, not resumed (documented,
  K7-D6).
- **Acceptance test:** unit tests — `sync()` with an active scan advances
  exactly one txg slice and then `FINISHED`; `sync()` with no scan is
  behavior-identical to today's (existing `sync_*` tests stay green — the
  hook must be a no-op when idle); `cancel` mid-scan → `DSS_CANCELED` with
  partial stats, pool still importable and data intact.

### 2.7 Engine verbs + control-plane re-route (K7-7)

- **Status (2026-10-01):** DONE (SpaPool engine verbs) and committed:
  six new methods on `SpaPool` in `spa_engine.rs` wrapping the K7-2…K7-6
  `Spa` verbs — `scrub()` (→ `Spa::start_scan(POOL_SCAN_SCRUB)`,
  `cancel_scrub()` (→ `Spa::cancel_scan`), `scan_status()
  -> Option<ZpoolScrubStat>` (→ `Spa::scan_status`), `add(devices)
  -> OxideResult<()>` (→ `Spa::vdev_add`), `attach(target, new_path)
  -> OxideResult<()>` (→ `Spa::vdev_attach`), and `wait_op()
  -> OxideResult<ZpoolScrubStat>` (poll `scan_status()` across `sync()`
  until terminal — C `zfs_ioc_wait` semantics). Three acceptance tests in
  `spa_engine::tests`:
  `scrub_starts_scan_and_wait_op_completes_it` (start scrub → assert
  `zs_state == 3` → `wait_op` → assert `zs_state == 0` / `zs_pct == 100`),
  `add_grows_the_vdev_tree` (single-leaf pool → `add` a second device →
  status shows ≥ 2 top vdevs), and `attach_single_to_mirror` (single-leaf
  pool → `attach` a new leg → status shows a mirror with 2 legs).
  `cargo test -p oxidefs-fuse` green (182/182, was 179; +3);
  `cargo test -p oxidefs-zfs` green (955/955, unchanged).

- **Status (2026-11-16):** the deferred control-plane re-route is **DONE**.
  `control.rs` (`IocCmd::PoolScrub` / `VdevAdd` / `VdevAttach`) now
  drives the `SpaPool` verbs when `ctx.engine_root()` is set —
  `pool_scrub` maps the C flag surface (`status` / `cancel` / `pause` /
  `resume` / `wait`) onto
  `SpaPool::{open,scrub,cancel_scrub,pause_scrub,resume_scrub,wait_op,
  scan_status}` (pause swallows `Error::NotFound`, C's ENOENT
  tolerance); `vdev_add` (`paths` array or `path` string + optional
  `nparity`) → `SpaPool::add`; `vdev_attach` (`path` + optional `target`)
  → `SpaPool::attach`.
  **Scope decision (D7.2 dual path):** the no-engine fake fallback is
  **kept** rather than removed — the binary golden fixtures in
  `crates/oxidefs-fuse/tests/userspace.rs` exercise the fake data-model
  path, so it stays pinned as the non-engine branch (this supersedes the
  "prefer removal" note below, which is recorded as a deviation, not an
  open item).
  **Registry bookkeeping:** after a successful add/attach the handlers
  call `spa_engine::spa_register_device` (the same pattern
  `commands/opool/src/vdev.rs` uses) — without it the `spa_pools.json`
  entry was missing the new leg and a *subsequent* `SpaPool::open`
  re-import failed (add → `Error::Corrupt`, attach → `Error::Io`; the
  in-memory `Spa` re-import tests never caught it because they pass all
  devices explicitly).
  **Acceptance tests** (all green, `cargo test -p oxidefs-server`
  162/162, `oxidefs-fuse --test userspace` 8/8, 2026-11-16):
  `control_plane_scrub_drives_the_engine` (start → in-progress →
  `wait_op` → terminal; per-verb dispatch assertions),
  `control_plane_vdev_add_drives_the_engine` (second add of the same
  device → `Error::AlreadyExists`),
  `control_plane_vdev_attach_drives_the_engine` (second attach after the
  top is a mirror → `Error::NotSupported`, C
  `spa_vdev_attach`'s `!vdev_op_leaf(vd)` gate); each asserts the fake
  data-model path was **not** taken. The pre-existing fake-path tests
  (`dispatch_pool_scrub_increments`, `dispatch_vdev_add`,
  `dispatch_vdev_attach_grows_children`) are kept as the fallback
  branch's contract.
  **K7-D6 unchanged:** scan state is in-memory per open `SpaPool`
  instance (per-instance `ActiveScan` in `spa/mod.rs`); scan-state
  persistence is still deferred to K8b.

- **Status (2026-11-17):** the add/attach **registry re-import gap is
closed at the bridge level** (the hole the 2026-11-16 caller-side
`spa_register_device` calls only partially covered). `SpaPool` now holds
its engine root (`pub root: PathBuf`, set in all three construction
sites: `create_impl` / `open` / `import`) and the mutation verbs keep
the registry in sync themselves — `SpaPool::add` records each new
device via `spa_register_device(&self.root, &self.name, …)` after a
successful `Spa::vdev_add` / `vdev_add_raidz`, and `SpaPool::attach`
records the new leg after `Spa::vdev_attach`. The now-redundant
caller-side registration was **removed** from
`commands/opool/src/vdev.rs` (`cmd_add` / `cmd_attach`) and the
`control.rs` engine branches (`vdev_add` / `vdev_attach`) — previously a
forgotten (or failed) caller loop left the `spa_pools.json` entry missing
the new device and a *subsequent* `SpaPool::open` re-import failed (add →
`Error::Corrupt`, attach → `Error::Io`). **Acceptance tests:**
`spa_engine::tests::add_grows_the_vdev_tree` and
`attach_single_to_mirror` now assert the RED→GREEN pin — a *subsequent*
`SpaPool::open(&root, "spapool")` re-imports successfully and the new
top (add) / new leg (attach) is present in `status()`;
`split_makes_two_pools` no longer manually calls `spa_register_device`
after `attach`. Green 2026-11-17: `oxidefs-server` 163/163, `opool`
18 lib + `k79_cli` 11/11 (incl. `add_grows_topology_and_persists_for_status`
/ `attach_single_to_mirror_persists_for_status`), `oxidefs-user` 37/37,
`oxidefs-fuse --test userspace` 8/8 (golden fixtures unchanged — the D7.2
fake fallback is intact), `oxidefs-zfs` 1387/1387. **Scope:** the
`replace` / `detach` / `remove` / `split` registry bookkeeping stays
caller-side (out of scope this session; `spa_split_registry`
unchanged) — **superseded (2026-11-17, cont'd below):** all four verbs
moved to the bridge the same day.

- **Status (2026-11-17, cont'd):** the **remaining four mutation verbs'
  registry bookkeeping also moved to the bridge** — `SpaPool::replace`
  records the new leg (`spa_register_device`) and unregisters the old
  one (`spa_unregister_device`) after a successful `Spa::vdev_replace`;
  `SpaPool::detach` unregisters the detached leg; `SpaPool::remove`
  unregisters each freed leaf (the `Vec<String>` the verb returns) while
  still returning it; `SpaPool::split` moves the carved leg into the
  fresh pool's entry via `spa_split_registry` (keeping its
  `AlreadyExists` / `PoolNotFound` gates). The now-redundant caller-side
  loops were **removed** from `commands/opool/src/vdev.rs`
  (`cmd_replace` / `cmd_detach` / `cmd_remove` / `cmd_split`); the
  `spa_pool_exists` pre-check in `cmd_split` is **kept** — it is C's
  EEXIST gate *before* any mutation (by the time
  `spa_split_registry` re-checks, `vdev_split` has already re-labelled
  the leg, so a name clash would leave a half-split pool). **Acceptance
  tests:** `spa_engine::tests::{replace_swaps_the_single_disk,
  split_makes_two_pools}` (re-import assertions — `SpaPool::open` over
  exactly the surviving device set) plus the new
  `spa_engine::tests::{detach_drops_the_leg_from_the_registry,
  remove_drops_the_added_top_from_the_registry}`. Green 2026-11-17:
  `oxidefs-server` 165/165 (163 baseline + 2 new), `opool` all 12
  integration suites green incl. `phase_c_cli` 10/10 (the CLI-level
  persistence pins for all four verbs: `replace_single_disk_swaps_the_top`,
  `detach_collapses_mirror_to_single`, `remove_drops_the_added_top`,
  `split_creates_two_pools`, `split_existing_newpool_is_error`),
  `oxidefs-user` 39/39, `oxidefs-fuse --test userspace` 8/8 (golden
  fixtures unchanged — the fake fallback is intact), `oxidefs-zfs`
  1387/1387.

- **C reference:** `zfs_ioctl.c:1815 zfs_ioc_pool_scrub`, `:1778
  zfs_ioc_pool_scan` (legacy), `:2045 zfs_ioc_vdev_add`, `:2137
  zfs_ioc_vdev_attach`, `:4691 zfs_ioc_wait`.
- **State today (2026-11-16):** `SpaPool` (`spa_engine.rs`) exposes the
  K7-7 verbs (`scrub` / `cancel_scrub` / `scan_status` / `wait_op` /
  `add` / `attach`, 2026-10-01) alongside
  `create/open/tryimport/import/status/sync/export/destroy`. The control
  plane's `pool_scrub`/`vdev_add`/`vdev_attach` (`control.rs`) are
  **dual-path**: the `ctx.engine_root()` branch drives the real
  `SpaPool` verbs (2026-11-16); the no-engine fallback keeps the old
  `oxidefs_core::Pool` fakes (bump `scrub_count`, push fake vdev rows)
  — pinned by the `oxidefs-fuse` golden fixtures (see Status 2026-11-16).
- **Where:** `oxidefs/crates/oxidefs-server/src/spa_engine.rs` —
  `SpaPool::{scrub(flags), cancel_scrub(), scan_status() -> ZpoolScrubStat,
  add(specs), attach(target, path), wait_op()}` wrapping the K7-2…K7-5
  `Spa` verbs (flags = C's `zc_flags`: offline / resilver; `wait_op` =
  poll `scan_status()` across `sync()` until terminal — C
  `zfs_ioc_wait` semantics). `oxidefs/crates/oxidefs-server/src/control.rs` —
  re-route `IocCmd::PoolScrub` / `VdevAdd` / `VdevAttach` to the `SpaPool`
  verbs when the pool is a SPA-engine pool; the fake path is removed (or
  gated off behind the non-engine mode — decide at port time; prefer
  removal: two behaviors for one verb is how the current drift started).
  **Decision (2026-11-16):** kept dual-path (D7.2) — the fake fallback
  stays because the `oxidefs-fuse/tests/userspace.rs` binary golden
  fixtures exercise it; the engine branch wins when `OFS_ROOT` /
  `engine_root` is set.
- **Acceptance test:** `oxidefs-fuse` unit tests — `PoolScrub` dispatch →
  `scan_status().zs_state == DSS_SCANNING`; `VdevAdd` → `status` shows one
  more top vdev; `VdevAttach` → mirror with a RESILVERING child;
  `wait_op` returns only after `FINISHED`; the three existing fake-path
  tests (`control.rs` L1403+, L1628+) are rewritten to assert the real
  effects (and `lib.rs` L613's `dispatch_pool_scrub_increments` too).
  **Realized (2026-11-16, green):** `oxidefs-server` unit tests
  `control_plane_scrub_drives_the_engine` / `control_plane_vdev_add_
  drives_the_engine` / `control_plane_vdev_attach_drives_the_engine`
  (`control.rs`, K7-7 section) — engine verbs driven through
  `dispatch_control`, terminal scrub state via `wait_op`, duplicate add
  → `AlreadyExists`, second attach → `NotSupported`, and each asserts
  the fake data-model path was not taken. The fake-path tests are kept
  as-is (fallback branch contract, D7.2 dual path).

### 2.8 Status population + wait + render (K7-8)

- **Status (2026-10-01):** DONE and code-complete: the `zpool status` scan
  surface is populated and rendered. **Plumbing** — `DslScan::pool_scan_stat()`
  (`dsl/scan.rs`) and `Spa::pool_scan_stat()` (`spa/mod.rs`) expose the C
  `pool_scan_stat_t` first-15 array in field order (pass/issued fields filled
  from `examined` — the MVP is single-pass); `SpaPool::status()`
  (`spa_engine.rs`) emits it as `scan_stats` in the config nvlist (`None` →
  no key, matching C `spa_scan_get_stats` → `ENOENT`). **Render** — `pool.rs`
  gains `render_scan_block()` between the status-reason block and `config:`,
  plus pure-`no_std` time helpers `secs_to_dhms()` and `fmt_ctime()` (Hinnant
  `civil_from_days`). Terminal states (`DSS_FINISHED` / `DSS_CANCELED`) render
  byte-exact to C; the in-progress block mirrors C's structure but omits the
  per-pass rate/estimate lines (no pass clock in the `no_std` MVP). **Leaf
  overlay** — `push_vdev_row` now threads the root's `scan_stats` through the
  recursion and, for a healthy leaf while the root is `DSS_SCANNING`, appends
  `(resilvering)` (resilver) / `(repairing)` (scrub) / `(awaiting resilver)`
  per C `zpool_main.c:3124-3139` (driven by the leaf's `vs_scan_processed` /
  `vs_resilver_deferred`). **Key design findings:** the renderer reads the
  `pool_scan_stat_t` nvlist array — **not** the `ZpoolScrubStat` ioctl surface
  — because `DslScan::status()` collapses `Finished`/`Canceled` →
  `zs_state=0`, but the array preserves `DSS_FINISHED`/`DSS_CANCELED`; and
  **"RESILVERING" is a scan-derived leaf display overlay, not a
  `vdev_state_t` value** (the 8-state `vdev_state_to_name` mapping is
  unchanged). **Scope note:** the MVP engine synthesizes `healthy_stats()` with
  `vs_scan_processed`/`vs_resilver_deferred` = 0, so the overlay is inert
  against engine-synthesized status; it is exercised by renderer-level tests
  and would fire on a real/C-read scanning pool. **Tests:** `oxidefs-user`
  28/28 (was 18 before K7-8; +6 core `k78_secs_to_dhms_matches_c`,
  `k78_fmt_ctime_matches_c`, `k78_no_scan_stats_prints_no_scan_block`,
  `k78_render_scan_block_scanning_halfway`,
  `k78_render_scan_block_finished_with_one_error`,
  `k78_render_scan_block_resilver_finished`; +4 overlay
  `k78_leaf_overlay_resilvering` / `_repairing` / `_awaiting_resilver` /
  `_absent_when_scan_finished`); `oxidefs-zfs` 956/956 (was 955; +1
  `pool_scan_stat_array_matches_c_layout`); `oxidefs-fuse` 182/182 (unchanged).
  `cargo check -p oxidefs-zfs --features no_std` clean; clippy clean on all
  edited regions (the 5 pre-existing `dmu/` `panicking_overflow_checks` lints
  are a newer-toolchain artifact, not K7-8).

- **C reference:** `zpool status` scrub block text (`cmd/zpool/zpool_main.c`
  `zpool_do_scrub` :8526 / the status printer; `lib/libzfs/libzfs_vdev.c`
  `pool_status_update` for the `psc_*` fields); `zfs_ioctl.c:4691
  zfs_ioc_wait` (0x5a53 — constant already in `oxidefs-ioctl`).
- **State today:** `ZpoolScrubStat` struct + `zeroed()` exist
  (`cabi.rs` L687/L732) but nothing fills them; `POOL_SCAN_*`/`DSS_*`/
  `PSS_*` constants exist (`pool.rs` L146-258); `render_pool_status`
  (`pool.rs` L465) has no scrub section; `vdev_state_to_name` (L273) lacks
  the three repair states (K7-1); no `ZFS_IOC_WAIT` handler in the control
  plane.
- **Where:** `oxidefs-user/src/pool.rs` — `render_pool_status` gains the
  C scrub block (`state: SCANNING` / `Start: …` / `End: …` /
  `Operation: Scrub` / `Elapsed: …` / `Scan: …` / `Progress: xx%` /
  `Total: …` / `Errors: x`) when the status nvlist carries the `scan`
  fields — **byte parity with C `zpool status`** (the harness diffs the
  block); `vdev_state_to_name` per K7-1. `oxidefs-server/src/spa_engine.rs` —
  `scan_status()` → engine → `ZpoolScrubStat` → status nvlist (the
  `psc_*`/`zs_*` surface); the `ZFS_IOC_WAIT` dispatch maps to
  `SpaPool::wait_op`.
- **Acceptance test:** unit tests — a rendered status for (a) idle, (b)
  scanning at ~50%, (c) finished-with-1-error matches the C text fixtures
  (fixtures captured from C `zpool status` at harness-build time, pinned in
  `tests/parity/fixtures/`); `vdev_state_to_name(RESILVERING, _) ==
  "RESILVERING"` etc.

### 2.9 CLI — real `scrub`, new `add` / `attach` (K7-9)

- **Status (2026-10-01):** DONE and code-complete: the `opool` CLI
  (`commands/opool/src/main.rs`) now drives the real engine verbs. **`scrub`**
  — `Command::Scrub` exposes the K7-9 flag set `-w` wait, `-s` status, `-c`
  cancel, `-p` pause, `-r` resume (plus `-o` offline / `-T` resilver, accepted
  but MVP-routed to the plain scrub); `cmd_scrub` → `validate_scrub_flags()`
  → `scrub_engine()` in `engine_mode()`. `scrub_engine` maps: pause/resume →
  `SpaPool::{pause_scrub, resume_scrub}` (P1.45 done, 2026-10-10 — C
  `DSF_SCRUB_PAUSED` in-memory flag parity, no `SUSPENDED` state); status →
  `spa_pool_status` + `print!(render_scan_status(...))` (the C `scan:`
  block; nothing when idle); cancel → `SpaPool::cancel_scrub()`; wait →
  `scrub()` if none started + `wait_op()`; default → `scrub()`. **`add` /
  `attach`** — new `Command::Add {name, vdevs}` and `Command::Attach {name,
  target, new_device}` route via `cmd_add()`/`cmd_attach()` to
  `SpaPool::{add, attach}`, then `spa_engine::spa_register_device()` records
  the new device / leg in the registry so a *subsequent* `opool status`
  re-opens it (cross-invocation persistence for the K7-10 P08/P09 topology
  checks). **Support** — `pool.rs` gains `render_scan_status()` (the
  standalone `scan:` block for `scrub -s`); `validate_scrub_flags()` (7-arg:
  `-o`+`-T` exclusive; `-s`/`-c`/`-p`/`-r` mutually exclusive; `-w` exclusive
  with a control verb); `parse_add_vdevs()` (strips a leading `mirror`/`raidz`/
  `log`/`cache` grouping keyword — the MVP adds each device as a top-level
  vdev); `engine_err_text()` (maps `oxidefs_core::Error` → C `zpool` stderr).
  The no-`OFS_ROOT` stub / print path for `scrub` is retained for tests.
  **Real-C note:** the real `zpool_do_scrub` (`zpool_main.c:8532`, getopt
  `"aspweCE:S:"`) maps `-s`→stop, has `-p`/`-w`, and no `-c`/`-r`/`-o`/`-T`;
  this MVP follows the plan's extended flag set (`-s`=status, `-c`=cancel,
  `-r`=resume) rather than C's — the K7-10 harness (P07) drives start / `-w`
  / `-c` / status, all of which land on real engine verbs. **Tests:** `opool`
  22/22 (was 13; +9 — `scrub_flags_valid_combos`, `scrub_flags_mutual_exclusions`,
  `add_vdevs_passthrough_single`, `add_vdevs_strips_leading_mirror`,
  `add_vdevs_strips_leading_raidz`, `add_vdevs_type_only_is_empty`,
  `add_vdevs_only_first_index_stripped`, `engine_err_text_maps_variants`,
  `engine_err_text_fallback_uses_display`); a new `tests/k79_cli.rs` CLI
  integration suite 9/9 (`scrub` flag validation, engine-mode bogus-pool
  parity, `scrub -w` completion, `add`/`attach` topology persistence via
  `spa_register_device`); `parity_list` 4/4, `parity_status`
  3/3 unchanged; `oxidefs-fuse` 182/182, `oxidefs-user` 30/30 (+2: `k79_
  render_scan_status_empty_when_idle`, `k79_render_scan_status_is_just_the_
  scan_block`). **`render_scan_block` fix:** the K7-9 `scrub -s` surface
  exposed a latent byte-parity bug — the terminal (`DSS_FINISHED` /
  `DSS_CANCELED`) branches emitted a spurious blank line (a trailing `\n`
  after `ctime()`'s own `\n`), diverging from C `print_scan_scrub_resilver_
  status` (which ends the finished/canceled block on `ctime()`'s single `\n`).
  The trailing newline now belongs only in the in-progress branch (whose last
  line has no `\n`), so `  scan: …` is immediately followed by `config:` —
  byte-exact to C. `cargo test -p opool` green; `cargo fmt --check` clean;
  clippy clean on `opool`/`oxidefs-user` (the `oxidefs-zstd` / `oxidefs-core`
  lints are pre-existing newer-toolchain artifacts, not K7-9).

- **C reference:** `cmd/zpool/zpool_main.c` — `zpool_do_scrub` :8526 (flags
  `-o` offline, `-T` resilver, `-w` wait, `-s` status, `-c` cancel, `-p`
  pause, `-r` resume); `cmd/zpool/zpool_vdev.c` — `zpool_do_add`,
  `zpool_do_attach` (arg parsing + error texts: "invalid vdev", "invalid
  target", already-mirrored, etc.).
- **State today:** `Command::Scrub {name, offline, resilver}` dispatch at
  `main.rs` L351, `cmd_scrub` L1287 — **print-only** ("would start scrub"),
  has `-o`/`-T`, **no `-w`/`-s`/`-c`**; **no `add`/`attach` subcommands**.
  `engine_mode()` (`OFS_ROOT` set) already decides engine vs stub routing.
- **Where:** `oxidefs/commands/opool/src/main.rs` — extend
  `Command::Scrub` with `wait: bool, status: bool, cancel: bool,
  `pause: bool, resume: bool` (pause/resume map to C's
  `DSF_SCRUB_PAUSED` in-memory flag — **done** via
  `SpaPool::{pause_scrub, resume_scrub}`; at minimum accept the flags with C parity text);
  `cmd_scrub` routes in engine mode to `SpaPool::{scrub, scan_status,
  cancel_scrub, wait_op}` (in stub mode keep the print path for tests
  without `OFS_ROOT`). New `Command::Add {name, vdev_specs}` and
  `Command::Attach {name, target, new_path}` with C arg-shape
  (`opool add tank mirror /dev/a /dev/b`, `opool add tank /dev/c`,
  `opool attach tank /dev/old /dev/new`) and C parity error texts;
  `cmd_add`/`cmd_attach` route to `SpaPool::{add, attach}`.
- **Acceptance test:** CLI-level tests (in-engine or with the engine
  `Pool` mock) — `opool scrub tank -w` returns only after the scan is
  finished; `-s` prints the C scrub block; `-c` cancels; `add`/`attach`
  print the C success text and `status -v` shows the new topology; each
  error case diffed against C stderr.

### 2.10 Harness drivers P07–P09 (K7-10)

- **Status (2026-11-26, cont'd):** `opool add` is now in the **full-lifecycle
suite** — the new op **`add_mixed_size_vdevs`** (single cell
  only, after `scrub_after_attach`): the attached mirror gets **two bare
  single tops of DIFFERENT sizes** (2T "SSD" + 8T "HDD" mixed fleet). C
  parity asserted: bare-single-on-mirror is refused without `-f`
  ("mismatched replication level", the P08 contract), accepted with `-f`;
  oxide accepts both; topology (mirror + 2 device-path tops ONLINE) + data
  intact on both backends. The op registry is now **35 ops** (Rust
  `OP_STEPS` + `op_registry_shape` + README + both `lc_ops_for` sequences
  updated together — the drift check hard-fails otherwise). Companion
  changes, all verified by probe first:
  - **Leg-size matrix** (`lc_mkleg`, sparse `truncate`): single 64G base/
    attach + 2T/8T add; mirror 2T+8T base and add (C `create`/`add` need
    `-f` — "mirror contains devices of different sizes"; mirror size = min
    leg, both backends); raidzN 8T×N. **8 TiB is this host's ext4
    per-file ceiling** (16T/30T → "File too large") — the plan's 30 TB
    legs are a documented, machine-forced deviation.
  - **Single base/attach = 64G, not TB-scale (finding):** oxide's MVP
    RESILVER copies the **entire data region** (4 MiB quantum "safe
    over-copy"), measured ~155 MB/s in the debug build (2 GB attach =
    12.85 s `opool wait` ⇒ 64G ≈ 7 min); C's RESILVER is
    **allocation-based** (2 GB attach copied only 192–254K blocks). The
    asymmetry is real (oxide over-copies empty space) but safe; full-region
    parity is the K8b refinement. 64G is the largest full-region copy that
    fits in the host's scratch space; all other cells are TB-scale.
  - **`lc_locate_scrub_block` rewritten**: the old 4–128 MiB windowed scan
    misses the data block on TB legs (first data block at ~16.004 GiB —
    the 16 GiB metaslab region, bottom-up allocation; C and oxide alike).
    It now walks **data extents only** (SEEK_DATA/SEEK_HOLE over the
    sparse leg; 32 MiB/extent, 2 GiB/leg caps; needle ladder
    4096/2048/1024/512 unchanged) — found the block in the first 4
    extents on both C and oxide 8T legs.
  - **Fingerprint persistence fix**: the fingerprint was persisted only
    for rc 0, but zfs multi-top cells end at rc 20 (the
    `z2ox-multi-top-c-reimport-wedge` GAP) — their state-parity row was
    **always SKIP** (confirmed 2026-11-25: `parity-mirror state-parity
    SKIP`, `fp_lc_mirror_zfs.txt` missing). Now persisted for rc ∈
    {0, 11, 12, 20}; C-poisoned cells still keep their images for
    forensics (C teardown skipped — a C re-import of those images PANICS).
  - `lc_wait_scan_zfs` deadline 120 s → 300 s (C attach is allocation-
    based, so this is headroom; TB-scale create/import must not race a
    slow first sync).
  - Rust mirror (`lifecycle_parity.rs`): `lifecycle_single` drives the
    new op (two different-size `opool add`s + topology + data-intact
    asserts); `new_cell("single")` returns the add legs; the mirror cell's
    base+add legs are mixed-size (128 MiB + 256 MiB) mirroring the shell
    matrix; Rust legs stay MiB-scale (the shell suite carries the TB
    scale). `lifecycle_features.sh` / `lifecycle_stepwise.sh` stay at
    128 MiB (block-based; documented in the suite README).

- **64 GiB single cell: deterministic checksum corruption — root-caused +
  fixed (2026-11-26).** `lc_single_ox` (the only cell with a >32 GiB leg)
  failed deterministically at `create d5/inner/x` with "data corrupt or
  checksum mismatch" (Fletcher4); the 128 MiB cell passed. The capture
  (bisect dir under `results/`) confirmed a **cross-process
double-allocation**: `mkdir d5` and `mkdir d5/inner` both claimed
  metaslab-64+ ranges and the second op's ZAP write physically clobbered
  the first op's live dnode. The canary was `P07AB_CRS decode ...
  fetched=` growing per import and then **saturating at exactly 64**.
  - **Root cause (definitive):** `Objset::read` returns **one block per
    call**, and the C-import seam read the `metaslab_array` body (one LE
    u64 per metaslab, in 512 B blocks) with a **block-0-only read** in
    `c_root_superblock` — and `fetch_space_maps` had the same shape for
    multi-block space-map bodies (latent). Past **64 metaslabs** (vdev
    > 32 GiB, `ms_shift = 29`) the body spans 2+ blocks and entries 64+
    were silently dropped → metaslabs 64+ re-imported as all-free → the
    next sync re-handed out their allocated bytes. The real boundary is
    **array entry 64** (the second array block), NOT "asize ≥ 2³⁵"
    (ms64 happens to start at asize 32 GiB in this geometry — coincidence);
    the metaslab stride here is **512 MiB**, not 32 MiB; the pool's
    `count = 127` metaslabs is correct floor geometry and
    `decode_from_array`'s length check is load-bearing (the on-disk array
    was complete — the *read* was truncated). Double-allocation was the
    *symptom*; the allocator and the persist side (`sync_space_maps`)
    were innocent.
  - **Fix:** both croot.rs sites now loop `mos.read(obj, blkid)` until the
    known body length is reached (the metaslab-array read computes
    `count = (vdev_size >> ms_shift)` first; `fetch_space_maps` reads until
    `smp_length`), matching the existing log-spacemap import pattern.
  - **Verification:** the 64 GiB bisect capture is ALL-OK and `fetched=`
    continues past the old ceiling (66/69/72); K7 single cell PASS;
    `cargo test --workspace` green (4090 passed). **Regression test:**
    `commands/ofs/tests/high_metaslab_import.rs` (`high_metaslab_maps_
survive_reimport`) — a 64 GiB sparse leg whose 32 `mkdir` ops cross the
    64-map boundary plus the failing `d5/inner` tail; verified to FAIL on
    the unfixed code (dies at `mkdir m20`, a clobbered dnode — the same
    boundary window) and PASS with the fix (~26 s). Canary: if any future
    change makes `fetched=` stop growing past 64 on a >32 GiB pool, this
    bug class is back.

- **Status (2026-10-02):** DONE and verified live on both backends
  (2026-10-02: `bash tests/parity/run.sh --backend=zfs` → **all 19 rows
  PASS** incl. P07/P08/P09; `--backend=oxide` → **all PASS** except
  P07 = SKIP (the documented engine gap below) and X03 = SKIP (pre-existing
  K6-13), **identical across two consecutive runs**). The three drivers +
  the `lib.sh` helpers (`corrupt_leg`, `pool_file_md5`, `scan_line`,
  `repaired_size`, `leg_cksum`, `wait_scan_zfs`) + `run.sh` registration
  (`run_d`/`run_x` after the X0x block) are in `tests/parity/`. Each driver
  owns a scratch pool (P07 `p07z`/`p07o`, P08 `p08tank`, P09 `p09tank`) —
  the harness `$POOL` (single vdev / Phase-2 `--size`) fits neither the
  mirror nor the single-attach shape, and the oxide scrub/add/attach verbs
  run only on SPA-engine pools.
  - **Oxide flakiness root-caused + fixed (2026-10-02).** The earlier
    "oxide flaky / `ofs fs read` hang" was **not** a read-path loop (the
    original hypothesis was wrong — `Zio::execute` and the whole
    DMU/ARC/bptree/dnode read path are bounded and innocent). The hang was
    in the **ZIL replay on dataset open**: `Zfs::write` logs one `TX_WRITE`
    per ≤ 2 KiB chunk (a 16 MiB write ⇒ 8 192 records spread across
    thousands of log blocks) and committed them durable **but never
    `sync`/`clean`ed**, so the chain was never freed and **every subsequent
    open** (`Zfs::mount` → `zil.reset` → `Zilog::replay`) re-walked and
    re-applied the whole chain — O(file size) per open: `stat` **and**
    `read` on a 16 MiB file hung (rc 124 timeout, 99.6% CPU user-space
    spin), while a 1-block file passed (the "small OK / large hang" shape;
    a `stat` firing thousands of `Write` ops was the tell-tale).
    **Fix:** (a) `Zfs::write` now crash-cleans after the commit — the data
    blocks and the znode record are already durable above the commit and
    `replay_write` is idempotent (rewrites the same bytes, size only ever
    grows via `max`), so the committed records are pure recovery
    redundancy; freeing the LWBs (the `Zfs::sync` `sync`+`clean` path)
    leaves the pool ZIL-clean and the next open replays nothing
    (`crates/oxidefs-zfs/src/zfsfs/fs.rs`); (b) defense-in-depth: the
    `Zilog::replay` chain walk now detects a **cyclic** chain (a revisited
    block offset) and fails the open with `Error::Corrupt` instead of
    walking forever (`crates/oxidefs-zfs/src/zil/replay.rs`).
    `sync_reclaims_lwb_then_remount_is_a_noop` updated to the new contract:
    a `write` no longer leaves a dirty log, so the dirty producer is a
    `truncate` on the *next* txg (a synced txg's itx can't re-enter the
    commit list — `oldest_unsynced_txg` = `last_synced_txg + 1` — the C txg
    lifecycle). Live evidence: 16 MiB write → `fs stat` 0.03 s / `fs read`
    0.15 s (previously an infinite hang), md5-identical read-back, and
    offset/partial writes across re-opens byte-exact; full `cargo test`
    green (956 `oxidefs-zfs` lib tests).
  - **P09 zfs `SUDO` scope fix (2026-10-02):** `p09_attach.sh` ran `zpool
    attach` (and the loop-detach cleanup) with `${SUDO[@]}` — undefined in
    the driver (run.sh passes `SUDO_CMD`; the driver defines `S`) — so
    under a non-root harness the attach ran unprivileged and failed
    "cannot open '/dev/loop2': Permission denied" (invisible when the
    harness itself runs as root — how the 2026-10-01 "all PASS" was
    obtained). Now `"${S[@]}"`, matching the sibling drivers.
  - **X04 oxide `ofs receive` "no such pool" flake — root-caused + fixed
    (2026-10-02).** The intermittent "no such pool" surfaced by an
    `ofs`/`opool` open of an existing pool was a **torn pool-registry
    read**. `Engine`'s `save_registry` persisted `pools.json` with a
    non-atomic `fs::write` (truncate-then-write), and `load_registry`
    **silently fell back to an empty registry** on a parse failure — so a
    concurrent reader landing in the truncate→write window saw an empty
    `pools.json` → `Pool::open` → `Error::PoolNotFound` → "no such pool"
    (`PoolNotFound` is only ever produced by the registry read in
    `crates/oxidefs-server/src/engine.rs`; the DSL never returns it). The
    vector is real: the harness `OFS_ROOT` is a **fixed shared path**
    (`tests/parity/results/work/ofs-root`), so concurrent `run.sh`
    invocations (or a stray agent process) share the same `pools.json`.
    **Fix:** make the registry replace **atomic** — write a sibling temp
    file, then `fs::rename` over it (atomic on POSIX: a reader sees either
    the old or the new complete file, never a truncated one) — in both
    `crates/oxidefs-server/src/engine.rs` (`pools.json`) and
    `crates/oxidefs-server/src/spa_engine.rs` (`spa_pools.json`).
    **Live evidence (concurrency stress:** one stable pool `p1` always in a
    correct registry, a background writer hammering `p2` create/destroy
    (each a `pools.json` write), a foreground reader repeatedly opening
    `p1`):** old non-atomic code → **6 then 5 spurious "no such pool"**
    over 1 500 reader iterations; atomic code → **0** over 1 500
    (and 0 over 500). `--backend=oxide` green across **two** runs (X04
    PASS, X03/P07 documented SKIPs) and `--backend=zfs` **19/19 PASS**;
    full `cargo test --workspace` green (2 241 passed, 0 failed), incl. the
    new `registry_save_is_atomic_to_concurrent_reads` regression test (it
    fails 3/3 on the old non-atomic write with a "torn registry?" assert,
    and passes with the atomic replace).
  - **ZIL 2 KiB `TX_WRITE` chunking — perf-evaluated, no change (2026-10-02).**
    The write log-chunking (one in-band `TX_WRITE` per ≤ 2 KiB ⇒ 8 192
    records for a 16 MiB write) was flagged as a possible `WR_INDIRECT`
    optimization (reference the already-durable data blocks instead of
    carrying the data in-band). Post-fix the record count no longer
    affects open cost (the log is crash-cleaned before the next open), so
    only the write itself was measured, 1/8/16/32 MiB: **release**
    `ofs fs write` 0.012 / 0.224 / 0.856 / 4.346 s (debug 0.076 / 2.29 /
    9.96 / 49.2 s — a debug-build artifact), `fs stat` after each write
    ≤ 0.018 s (release) at every size. The harness's largest write is
    16 MiB (P08) — 0.86 s release / ~10 s debug — both green across the
    two-run validation. A `WR_INDIRECT` record would risk the currently
    green write/replay path (`build_write_itx` / `replay_write` / the
    LWB commit path) for a gain that at harness scale is debug-only, so
    it is **not** implemented; revisit if a workload drives multi-GB
    writes through the CLI.
  - **P07** — zfs: the full corruption→repair gate on a 2-leg mirror
    (`primarycache=none` keeps the 4 MiB file out of the ARC so the scrub
    deterministically reads the corrupted disk bytes; `zpool scrub -w`
    reports `scan: scrub repaired 4.0M … with 0 errors`, the corrupt leg's
    CKSUM counter rises from 0 to >0, the file md5 is intact — a mirror with one
    good leg repairs the bad leg and reports **0 unrecoverable errors**, so
    the signal is the nonzero `repaired <size>`, not "N errors"; a second
    scrub is `repaired 0B`). oxide: the full corruption→repair gate too
    (since 2026-10-16 — see the entry below): corrupt ONE confirmed
    file-data block on leg A, `opool scrub -w` (rc 0) repairs it from leg B,
    the block is byte-identical to leg B's good copy in the durable backing
    file, pool online with both legs, file md5 intact, second scrub clean.
    The oxide gate verifies the repair from the **backing file**, not from
    `opool status`: the scan state is in-memory (K7-D6 — `scn_queue_obj`
    stays 0, `DslScanPhys` is defined but never persisted), so a separate
    `opool status`/`scrub -s` process never sees the `scan:` block.
  - **P07 oxide corruption→repair gate closed (2026-10-16).** The
    self-`skip()` above was the wrong diagnosis: the repair machinery
    (per-leg read + verify + rewrite, `dsl/scrub.rs`) worked — the gap was
    **traversal scope**. `Spa::gather_scan_blocks` enumerated only the MOS
    objset (objset 1); the dataset data objsets where file data lives were
    never visited, so a corrupted file-data block could never be repaired
    (and corrupting a *metadata* block made the scrub fail with `Error::Corrupt`
    — the "oxide scan fails with 'data corrupt'" the old skip cited — because
    the corrupted block was never in the scan's block set to begin with).
    Fix: `DslPool::open_objset_for_scan` (read-only open on a cloned sb;
    builds a B→A lazy record from `ds_bp` when absent) + `gather_scan_blocks`
    iterating MOS + every dataset (see §2.3, 2026-10-16). Acceptance test
    `scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan` green.
    (The old skip's "fails with 'data corrupt'" symptom had two causes:
    corrupting a block the traversal itself must read — an objset root /
    dnode block — fails the enumeration with `Error::Corrupt`; corrupting
    a file-data block left it silently unrepaired, because the old
    MOS-only traversal never visited it.)
    Harness rework (the old driver corrupted a 2 MiB region and byte-compared
    the whole region — that failed for two layout reasons now known):
    (a) the data region is **interleaved with free space** — scrub only
    rewrites allocated blocks, so unallocated bytes in the region stay
    corrupted and the legs still differ; (b) the engine places 4 KiB blocks
    at **512B-aligned (not 4K-aligned)** offsets interleaved with free
    space, and the FIRST block of the 4 MiB file lands ~4.74 MiB — just
    past the 4 MiB label region plus the dataset's tail metadata (~750 KiB
    ahead), with the exact offset shifting per pool (per-pool salt /
    metadata block count), so a 4K-grid scan finds no block and a fixed
    window is fragile (the original driver assumed the data sat ~3 MiB
    past the label — in a [6,10] MiB window — and the 2026-11-11 red proved
    that wrong: the block was BELOW the 6 MiB lower bound). The gate now
    locates ONE file-data block by its bytes — the first 4 KiB of the
    random ref file, hex-encoded and `grep -boF`'d over the WHOLE leg in
    one O(n) pass (a metadata block can never match random ref data) —
    corrupts that exact block, and asserts the
    block is byte-identical to leg B's good copy after `opool scrub -w`
    (durable in the backing file; `pool_file_md5` intact; second `scrub -w`
    rc 0). `run.sh`: `run_x oxide P07` → `run_d oxide P07` (no longer a
    self-SKIP row); the K7-D4/K7-D5 "no DTL repair" citation is retired for
    the P07 path — the repair was never the missing piece.
  - **P08** — zfs: `zpool add <pool> mirror <lo> <lo>` (C enforces a
    matching top-level replication level — a bare single on a mirror pool
    is refused "mismatched replication level" unless forced, which the
    driver also exercises: `zpool add -f <pool> <lo>`); `status -v` shows
    mirror-0 + mirror-1 + the added single leg; md5 intact. oxide:
    `opool add <pool> mirror <dev> <dev>` (FRESH devices — a device already
    in the pool is rejected) → two top-level `mirror` vdevs, all legs
    ONLINE, md5 intact — the K7-D11 metaslab-growth path is **verified
    green** on the MVP path (see the §3 row update below).
  - **P09** — zfs: single-disk pool → `zpool attach <pool> <existing> <new>`
    → single becomes a mirror; the background resilver is waited on by
    polling `zpool status -v` until the scan quiesces (`wait_scan_zfs` —
    this build's `zpool wait` has no `-s`), the finished scan line
    ("resilvered …") is asserted, md5 intact. oxide: `opool attach <pool>
    <existing> <new>` (FRESH new device) returns with the `replacing` window
    open; `opool wait` (engine-mode settle, `SpaPool::wait_op`) drives the
    RESILVER to completion → mirror with both legs ONLINE, md5 intact.
  - **Interop A→B half:** **IMPLEMENTED (2026-11-17)** — P07A
    (`p07ab_scrub.sh`, registered in `run.sh` after P07) plus the
    `a2b_add` / `a2b_attach` legs in P08/P09 (both branches): C creates the
    pool → OxideFS imports + mutates (scrub-repair / `add` / `attach`) → C
    re-imports and sees the topology + intact data (C-side md5 is the hard
    gate; the OxideFS-side `ofs fs read` readback stays WARN-only, p07ab
    precedent). Self-SKIP (exit 99 / `SKIP` line) only when the C tooling
    is unavailable. The B→A half is K7-11's §2.11 gate, not exercised here.
  - **Oxide hygiene:** the oxide legs use DEDICATED scratch roots
    (`$WORK/p07o-root`, `$WORK/p08o-root`) and wipe them on exit instead of
    calling `opool destroy` — `destroy -f` on a formatted SPA dataset
    panics (metaslab reclaim) and corrupts the root registry. The zfs legs
    best-effort `rm -rf $ALTROOT/<pool>` before create — a stale
    mountpoint dir from an aborted run makes create fail with "mountpoint
    … exists and is not empty".
- **C reference:** n/a — defined in `03_PLAN_integration_test_harness.md`
  §2: **P07** pool scrub (start; status shows scanning; `-w` waits; corrupt
  leg → repair; count); **P08** vdev add (add mirror to existing pool;
  `status -v` topology; interop X); **P09** vdev attach (single→mirror
  attach; resilver completes; data md5 intact; interop X).
- **State today:** `tests/parity/` has D01–D04, gate2/gate3, k4_matrix,
  `lib.sh`, `run.sh` — **no P07/P08/P09 drivers**.
- **Where:** `oxidefs/tests/parity/` — `p07_scrub.sh`, `p08_add.sh`,
  `p09_attach.sh` following the D0x driver pattern (both backends as
  parametrized legs: `zpool` vs `opool`), `lib.sh` helpers
  (`corrupt_leg`, `pool_md5`, `scrub_status_block`, `wait_scan`),
  `Makefile`/`run.sh` registration (gate3 discipline: `timeout` on every C
  command, loopback setup/teardown).
- **Acceptance test:** the gate itself (§4) — P07/P08/P09 green, both
  backends, including the corruption-repair leg and the interop legs
  (K7-11).

### 2.11 Interop verification (K7-11, gated)

- **B→A (OxideFS pool → OpenZFS):** `zpool import`, `zpool status -v`
  topology after `add`/`attach`, `zpool scrub` on an OxideFS pool, scrub
  block text — **K8a is done** (commit `cc89b3c`), so this half is testable
  *now* (import + read + status; scrub *writes* on a B-created pool are
  fine — the pool is B-origin).
- **A→B (C pool → OxideFS):** OxideFS imports a C-created pool, then
  `scrub` (repair **writes** go through the A→B write path), `add`
  (metaslab growth + MOS config rewrite on foreign geometry), `attach`
  (resilver write path). **Status (2026-11-17):** K9 G3 landed — the A→B
  half **runs, not skipped**: P07A (`p07ab_scrub.sh`) + P08/P09
  `a2b_add` / `a2b_attach` legs green on both backends (C-side re-import +
  md5 is the acceptance gate; OxideFS-side readback WARN-only),
  self-SKIP only when `zpool` is unavailable on the host.
- **Where:** the K7-10 drivers carry the interop legs (the harness already
  has the both-backend pattern); no new engine code is *expected* here —
  interop findings land as fixes in K7-1…K7-8.
- **Acceptance test:** P08/P09's "interop X" sub-assertions green in the
  allowed directions; the A→B half is green in `run.sh` output (K9 G3
  landed; P07A + P08/P09 `a2b_*` legs, 2026-11-17) — `SKIPPED` only when
  the C tooling is absent from the host (gate wording below).

---

## 3. Unmet dependencies — and where they have to be implemented

Every K7 work item traces to one of these gaps. "Where" is the file/module
in *this repo* that must change (the C function is the reference to port
from).

| # | Unmet dependency (C reference) | State today | Where to implement | Blocks |
|---|--------------------------------|-------------|--------------------|--------|
| K7-D1 | **K5 green** — snapshots/clones/promote (`60_PLAN_K5.md` D1–D11) | **not implemented** | per `60_PLAN_K5.md` sequencing | the gate (P07–P09 assume a working dataset lifecycle); scan/add/attach engine work itself does **not** block on it |
| K7-D2 | **K6 green** — send/recv (`61_PLAN_K6.md`, all stubs per its §0) | **not implemented** | per `61_PLAN_K6.md` sequencing | the gate (K6 is K7's stated prerequisite); engine work does not block on it |
| K7-D3 | **K9 G3 — full A→B write path** (dnode array-block write-back + dnode-slot free-list + meta-dnode `dn_maxblkid`, `42_PLAN_K9.md` §3.7) | **✅ done** — *create* (MOS) half + the *data* half (G3.1 data-write to a *user* dataset, G3.2 object free / dataset destroy in C form, G3.3 data-plane wiring over the pool vdev) are all landed (G3.1 `f4ce061`, G3.2 `74d2343`, G3.3 I1–I3 + `zpl_mount_in_pool`); **B→A C-read interop is green** (`52a34b3`/`c1ad163`/`260fe5f`); **P07–P09 A→B legs live 2026-11-17** (P07A `p07ab_scrub.sh` + P08/P09 `a2b_add`/`a2b_attach`, C-side re-import + md5 green on both backends) | `oxidefs/crates/oxidefs-zfs/src/{dsl/pool.rs, dmu/objset.rs, dmu/dnode.rs}` per `42_PLAN_K9.md` §3.7 | **unblocked 2026-11-17** — the A→B interop half of P07–P09 now runs (P07A + P08/P09 `a2b_*` legs); was: OxideFS scrub repair-writes / `add` / `attach` on a C-origin pool |
| K7-D4 | **DTL range set** — C `vdev_rebuild_phys_t` + `dsl_scan_need_resilver` (dsl_scan.c:3769) | counter stub (`oxidefs-zfs/src/vdev/mod.rs` L393-408) | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (K7-1) | K7-2/3/5 (resilver range selection, "which bytes to copy") |
| K7-D5 | **vdev state machine** — `RESILVERING`/`REPLACING`/`REPAIRING` + transition table (C `vdev.h`, `vdev_mirror.c:939`) | 8 states; names missing in the renderer | `oxidefs-zfs/src/vdev/{mod,mirror}.rs` + `oxidefs-user/src/pool.rs` `vdev_state_to_name` (K7-1) | status parity (P08/P09 `status -v`), repair visibility |
| K7-D6 | **Scan-state persistence in MOS** (C `dsl_scan` ZAP object + per-vdev rebuild ZAP; `include/sys/dsl_scan.h` `dsl_scan_phys_t` on disk) | absent — **except** the `replacing` RESILVER, which re-drives on re-import via `Spa::resume_resilver` + the bridge `pending_resilver` registry flag (MVP, 2026-11-17, §2.5/§2.6) | `oxidefs-zfs/src/dsl/scan.rs` + `dsl/pool.rs` — **K8b refinement, out of MVP scope** | crash-restart of an in-flight **scrub** (MVP: in-memory state, reopen resets; documented deviation — not in the gate); the RESILVER case no longer wedges (see State) |
| K7-D7 | **`ZpoolScrubStat` population** (C `zfs_ioc_pool_stats` scan fields → `psc_*`/`zs_*`) | struct + `zeroed()` exist (`oxidefs-core/src/cabi.rs` L687), nothing fills it | `oxidefs-zfs/src/spa/mod.rs` → `oxidefs-server/src/spa_engine.rs` (K7-8) | P07 status/`-w`, the status scrub block |
| K7-D8 | **`ZFS_IOC_WAIT` plumbing** (C `zfs_ioctl.c:4691 zfs_ioc_wait`) | constant present (`oxidefs-ioctl` L214); **engine-mode `opool wait` landed (2026-11-17)** — `commands/opool/src/wait.rs` `wait_engine()` → `SpaPool::wait_op()` (loops `sync()` until `zs_state==0`; idle pool = silent success, C `zpool wait` semantics); the FUSE `PoolWait` control stub stays `Err(NotSupported)` | `oxidefs/commands/opool/src/wait.rs` + `oxidefs-server/src/spa_engine.rs` (K7-7/K7-8) | `opool scrub -w`, the `attach`/`replace` RESILVER settle (P09 oxide leg + A→B legs) |
| K7-D9 | **Status-render scrub line** (C `zpool status` scan block, `zpool_main.c:8526`) | `render_pool_status` has none (`oxidefs-user/src/pool.rs` L465) | `oxidefs/crates/oxidefs-user/src/pool.rs` (K7-8) | P07 status assertion, CLI parity |
| K7-D10 | **CLI `add`/`attach` verbs** + `scrub -w/-s/-c` (C `zpool_vdev.c`, `zpool_do_scrub`) | `opool scrub` print-only (`commands/opool/src/main.rs` L1287); no add/attach | `oxidefs/commands/opool/src/main.rs` (K7-9) | P08, P09 |
| K7-D11 | **Metaslab array growth on add** (C `spa_vdev_add` metaslab grow, spa.c:7941) | `MetaslabGroup::new`/`add_metaslab` exist (K9); the `rewrite_mos_config`-wired array extension for a *new* vdev is **unverified** | `oxidefs-zfs/src/metaslab/` + `dsl/pool.rs` (K7-4, verify-first) | K7-4 (`vdev add`) |

> Note 1: the old draft's `oxidefs-kmodule::ioc::{pool_scrub, wait}` targets
> a crate that **does not exist** in this tree. The real split:
> `oxidefs-ioctl` (constants — all present), `oxidefs-server` (control plane
> + `SpaPool` engine verbs — where the new verbs land), `oxidefs-zfs`
> (the engine — where scan/repair/add/attach land).
>
> Note 2: K7-D1/D2 are *gate* dependencies, not *implementation*
> dependencies — K7's engine work can (and should) start now against the
> K4-green pool, with the P07–P09 gate deferred until K5/K6 are green.
> K7-D3 gates only the A→B interop half; B→A is open (K8a, commit
> `cc89b3c`).

---

## 4. Checking (green gate)

**Gate — K7 is done when ALL of the following hold:**

1. **P07 / P08 / P09** (test IDs in `03_PLAN_integration_test_harness.md`
   §2) green **both backends + corruption-repair test + interop**:
   - **P07** pool scrub: start; `status` shows scanning (C scrub block);
     `-w` waits; corrupt one mirror leg → scrub repairs it; error/repair
     count correct; a second scrub is clean.
   - **P08** vdev add: add single and mirror to an existing pool;
     `status -v` topology; data intact; interop X.
   - **P09** vdev attach: single→mirror attach; resilver completes (child
     ONLINE, DTL cleared); data md5 intact; interop X.
2. **Corruption-repair test** (P07's leg, explicit): corrupt one mirror leg
   with `dd`, scrub → data correct, `status` shows scan complete with the
   repair count, good leg byte-identical throughout.
3. **Acceptance detail (from the operation plans):**
   - scrub: `opool scrub -w` waits (parity with `zpool scrub -w`);
     `opool scrub -s` / `-c` parity; interop: OpenZFS scrub on an OxideFS
     pool and vice versa (vice-versa write half gated on K9 G3, §3 K7-D3).
   - add: `opool add tank mirror /dev/loopA /dev/loopB` on a pool created
     by the *other* backend; `status -v` shows identical topology
     (`guid_sum` recomputed — the C import accepts the tree).
   - attach: single-disk pool → `opool attach tank /dev/loop1 /dev/loop2` →
     status shows mirror with resilver complete; data intact (md5); interop.
4. **Interop directions:** B→A (OpenZFS imports/reads/scrubs an OxideFS
   pool) is in scope **now** (K8a done, commit `cc89b3c`); A→B (OxideFS
   mutates a C-origin pool) **runs** — K9 G3 landed, P07A + P08/P09
   `a2b_*` legs green on both backends (2026-11-17) — `SKIPPED` only when
   the C tooling is absent from the host, and then with the skip marker
   visible in `run.sh`.

**Success criteria this phase satisfies:**
- **CLI parity** for `scrub`, `add`, `attach` (incl. the `status` scrub
  block and repair vdev states).
- **On-disk parity** — vdev topology (post-add/attach) and scan state
  interchangeable across backends (B→A fully; A→B write half per K7-D3).

---

## 5. Risks & mitigations

| Risk | Mitigation |
|------|------------|
| **Scan/write ordering** — the scan advances per-txg inside `spa_sync`; a wrong hook point (after config sync, or skipping the DSL data commit) desyncs scan txg accounting and breaks the `FINISHED` invariant | hook via the existing `DslPool::{sync_task, early_sync_task}` closures inside `Spa::sync`'s current `run_sync_callbacks` position (L871) — C `spa_sync` order: scan check early, data sync, scan sync late, labels last (K7-6); acceptance: N-`sync()` completion test + existing sync tests stay green (no-op when idle) |
| **`guid_sum` on add** — the config nvlist's `guid_sum` is checked at C import; a hand-built tree that doesn't recompute it is rejected — the classic `vdev add` interop killer | `vdev_config_generate` is the single source for the tree + sum (never hand-assemble); K7-4 acceptance pins the recomputation on a synthetic tree; B→A import test in K7-11 catches any drift |
| **DTL correctness** — an under-recording DTL silently skips resilver bytes (silent divergence); an over-recording one wastes I/O (harmless) | K7-1 range-set unit tests against C `dsl_scan_need_resilver` cases; fresh child defaults to `full_range()` (safe over-copy, C default); the P09 mid-resilver write leg (K7-5 acceptance) pins the write-path record |
| **In-memory scan state lost on crash** | **Refinement (2026-11-17):** the `replacing` RESILVER no longer resets to idle on reopen — `Spa::resume_resilver` re-drives the lost scan from the re-imported node (bridge `pending_resilver` flag; §2.5/§2.6, `attach_reimports_while_in_progress`); the remaining deviation is **scrub**-state restart: documented MVP deviation (K7-D6), reopen resets to idle, crash-mid-scrub not in the gate, persisted-scan restart is the K8b refinement — do not let this scope-creep into K7 |
| **A→B write gap (K9 G3)** — repair writes / metaslab growth / MOS rewrite on foreign geometry may hit the missing slot/meta-dnode maintenance | **Mitigated (2026-11-17):** K9 G3 landed; the A→B half runs live (P07A + P08/P09 `a2b_*` legs, C-side re-import + md5 is the hard gate). The one bridge gap found while wiring the legs — the RESILVER `pending_resilver` flag consumed by an intermediate `SpaPool::open`, wedging the pool in `replacing` — is fixed (`open` no longer consumes the flag; it persists until the settling `sync` or `on_resilver_settled()` self-heal) and pinned by `attach_intermediate_open_keeps_the_resume`. The residual A→B OxideFS-side readback mismatch stays WARN-level (C-side verify is the gate) |
| **Status text byte parity** — C's scrub block (state/Start/End/Operation/Elapsed/Scan/Progress/Total/Errors) is diffed by the harness | capture C fixtures at harness build time and pin them (`tests/parity/fixtures/`); K7-8 unit tests diff against the fixtures; `vdev_state_to_name` additions are table-driven (K7-1) |
| **Repair I/O bypassing DMU/ARC** — `zio_write_phys` with `IO_REPAIR\|SELF_HEAL` writes the bad leg directly; a mistake here corrupts the good leg or the label region | the repair path is confined to the scan's per-block step (K7-3) and only ever targets the *failing* leg's DVA (checksum-verified against the good leg first); acceptance: the corrupted-leg test asserts good-leg bytes unchanged; the existing `read_of_corrupted_block_is_bad_checksum` test keeps guarding the detection side |
| **`replacing` vdev config encoding** — C uses a `replacing` child node in the config tree during rebuild; a drift shows up only at C import | **Superseded (2026-11-17):** attach/replace now emit a real `replacing` node (built through `vdev_config_generate`, re-importable) and complete via a per-txg RESILVER scan + re-import resume — the earlier "plain 2-leg mirror, no `replacing` node" MVP no longer applies (§2.5/§2.6, 63 §2.4); pins `vdev_attach_resilver_slices_per_txg`, `attach_reimports_while_in_progress`; B→A import leg of P09 remains the oracle |
| **K5/K6 not green** — the gate assumes a working dataset lifecycle + send/recv | sequencing (§6) runs K7 engine work first (independent), defers only the gate; K7-D1/D2 tracked in §3, not silently assumed |

---

## 6. Suggested sequencing

1. **K7-1** — DTL range set + vdev state machine (`vdev/{mod,mirror}.rs`,
   `oxidefs-user/src/pool.rs`). Acceptance: the K7-1 unit tests.
   Everything downstream (scan, repair, attach) consumes this.
2. **K7-2 + K7-6** — `dsl_scan` port + the `Spa::sync` hook
   (`dsl/scan.rs`, `spa/mod.rs`). Acceptance: the clean-pool full-scan test
   finishes in N `sync()`s with correct stats; idle sync unchanged.
3. **K7-3** — repair path. Acceptance: the corrupted-leg unit test (the P07
   leg at unit level).
4. **K7-4** — `vdev add` (config/identity MVP — the new top lands in the
   config + identity, `guid_sum` recomputed; the K7-D11 metaslab-array
   growth / own-address-space path is **deferred** to the
   multi-address-space work, so it is *not* a K7-4 prerequisite).
   Acceptance: the add + `guid_sum` tests.
5. **K7-5** — attach/rebuild + RESILVER scan mode. Acceptance: the
   single→mirror test + the mid-resilver write leg.
6. **K7-7 + K7-8** — `SpaPool` verbs, control-plane re-route (retire the
   fakes), status population, `ZFS_IOC_WAIT`, the scrub-block render.
   Acceptance: the K7-7/K7-8 unit tests incl. the C text fixtures.
7. **K7-9** — CLI verbs (`opool scrub -w/-s/-c`, `opool add`,
   `opool attach`) + error-text parity.
8. **K7-10** — harness drivers P07–P09 + `lib.sh` helpers + `run.sh`/
   `Makefile` registration.
9. **K7-11** — interop legs: B→A (K8a green); A→B **done 2026-11-17**
   (K9 G3 green; P07A + P08/P09 `a2b_*` legs).
10. **Gate** — with K5 + K6 green (K7-D1/D2), run P07/P08/P09 both
    backends; close the gate.

K5/K6 (K7-D1/D2) proceed in parallel per their own plans; they are gate
prerequisites, not implementation blockers.

---

## 7. Reference anchors (verified)

C reference (Klaras/OpenZFS tree at `/ssd/src/rust/zfs`, line numbers
re-verified 2026-09-25):
- `module/zfs/dsl_scan.c` (5394 L) — `dsl_scan_init` :478;
  `dsl_scan_sync_state` :807; `dsl_scan_setup_check` :854;
  `dsl_scan_setup_sync` :868; `dsl_scan` (common start) :992;
  `dsl_scan_done` :1089; `dsl_scan_restart_resilver` :1443;
  `dsl_scan_recurse` :2211; `dsl_scan_visitdnode` :2335;
  `dsl_scan_visitbp` :2364; `scan_io_queue_*` :3222-3542;
  `dsl_scan_need_resilver` :3769; `dsl_scan_sync` :4354;
  `dsl_scan_scrub_cb` :4833; `dsl_scan_scrub_done` :4895;
  `dsl_scan_assess_vdev` :5296
- `include/sys/dsl_scan.h` — `dsl_scan_phys_t` (state + cursor layout),
  public API (`dsl_scan_init`/`setup_check`/`setup_sync`/`fini`/`sync`/
  `cancel`/`restart_resilver`)
- `module/zfs/zfs_ioctl.c` — `zfs_ioc_pool_scan` :1778;
  `zfs_ioc_pool_scrub` :1815; `zfs_ioc_vdev_add` :2045;
  `zfs_ioc_vdev_attach` :2137; `zfs_ioc_wait` :4691
- `module/zfs/spa.c` — `spa_vdev_add` :7941 (the `vdev add` path — this
  fork has **no** `dsl_pool_vdev_add`; `module/zfs/dsl_pool.c` is 1496 L)
- `module/zfs/vdev_rebuild.c` — `vdev_rebuild` :1028 (1209 L file);
  `include/sys/vdev_rebuild.h` — `vdev_rebuild` API (:94) +
  `vdev_rebuild_phys_t` (on-disk DTL state)
- `module/zfs/vdev_mirror.c` — `vdev_mirror_child_missing` :508;
  `vdev_mirror_io_start` :605; `vdev_mirror_state_change` :939
- `cmd/zpool/zpool_main.c` — `zpool_do_scrub` :8526 (flag set + text);
  `cmd/zpool/zpool_vdev.c` — `zpool_do_add` / `zpool_do_attach` (arg
  parsing + error text)
- `lib/libzfs/libzfs_pool_scrub.c` — CLI-side scrub error text (grab at
  port time)

In-tree (verified 2026-09-25):
- `oxidefs/crates/oxidefs-ioctl/src/lib.rs` — `ZFS_IOC_VDEV_ADD` 0x5a0b
  (L68-71); `ZFS_IOC_VDEV_ATTACH` 0x5a0e (L74-77); `ZFS_IOC_WAIT` 0x5a53
  (L214-219); `ZFS_IOC_POOL_SCRUB` 0x5a57 (L222-225); `IocCmd::from_u32`
  mappings (L367-377)
- `oxidefs/crates/oxidefs-core/src/cabi.rs` — `ZpoolScrubStat` (L687+),
  `zeroed()` (L732), layout test (L1372)
- `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` — `Dtl` counter stub
  (L393-408); `Vdev` table / `VdevKind` / `VdevState`
- `oxidefs/crates/oxidefs-zfs/src/vdev/{mirror,label}.rs` —
  `mirror_io_start` DTL seam; `vdev_config_generate`/`_sync`,
  `vdev_label_init`/`clear`, `Uberblock`
- `oxidefs/crates/oxidefs-zfs/src/io/api.rs` — `zio_*_phys`,
  `ZioFlags::{IO_REPAIR,SELF_HEAL,RESILVER,SCRUB}`
- `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — `Spa::sync` (L854+;
  `run_sync_callbacks` L871; `vdev_config_sync` L906-915) — the scan hook
  point; `Spa::status` (L1105+)
- `oxidefs/crates/oxidefs-zfs/src/dmu/{dnode,objset}.rs` — the scan
  iteration target; `dsl/synctask.rs` — the per-txg hook;
  `dsl/pool.rs` — `rewrite_mos_config`; `metaslab/` —
  `MetaslabGroup::add_metaslab` (K9)
- `oxidefs/crates/oxidefs-server/src/spa_engine.rs` — `SpaPool` verbs (the
  home of the new verbs); `oxidefs/crates/oxidefs-server/src/control.rs` —
  the `pool_scrub`/`vdev_add`/`vdev_attach` fakes (L459/565/587) to retire
- `oxidefs/crates/oxidefs-user/src/pool.rs` — `POOL_SCAN_*`/`DSS_*`/`PSS_*`
  (L146-258); `vdev_state_to_name` (L273); `render_pool_status` (L465)
- `oxidefs/commands/opool/src/main.rs` — `Command::Scrub` dispatch (L351),
  `cmd_scrub` print-only (L1287); no add/attach
- `oxidefs/tests/parity/` — D01–D04, gate2/gate3, k4_matrix, `lib.sh`,
  `run.sh`; P07–P09 drivers absent

## 8. See also

`03_PLAN_integration_test_harness.md` (P07–P09 definitions),
`60_PLAN_K5.md` (snapshots/clones — gate prerequisite, K7-D1),
`61_PLAN_K6.md` (send/recv — gate prerequisite, K7-D2),
`02_PLAN_binary_compatibility.md` (status/config parity method),
`41_PLAN_K8.md` §2 (K8a — **done**, commit `cc89b3c`; unblocks the B→A
interop half), `42_PLAN_K9.md` §3.7 (K9 G3 — gates the A→B interop half,
K7-D3), `41_PLAN_K8.md` §3 (K8b — hardening; the likely home for the
persisted-scan-state refinement, K7-D6), `62_PLAN_K7.md` is this file
(scrub/resilver + vdev add/attach — prerequisite: K5/K6 green for the
gate).
