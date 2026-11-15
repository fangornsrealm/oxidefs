# L0 — O15 `zpool scrub` / scan decision table — Phase 4 (2026-11-15)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O14 are complete at L4 (O14 closed
> 2026-11-15). O15 is the **scrub/scan** op: `zpool scrub` (start /
> `-w` wait / cancel / status / pause / resume), the scrub **repair** engine
> (read/verify/repair over every objset — mirror per-leg + RAID-Z combrec),
> and the scan state machine + `zpool status` `scan:` render.
>
> **The two halves, up front:**
> * **Repair engine + scan state machine** — ✅ **already implemented** +
>   L4-pinned (pre-existing, code-verified this session): `Spa::scrub` /
>   `start_scan` / `cancel_scan` / `scrub_pause` / `scrub_resume` in
>   `spa/scan.rs` drive the `DslScan` machine in `dsl/scan.rs` (all C
>   `scn_*` fields + `DSF_SCRUB_PAUSED`); a real read/verify/repair sweep
>   over the MOS + every dataset's data objset (mirror per-leg + RAID-Z
>   combrec repair, bad-leg checksum-stat fold).
> * **The `opool scrub` CLI contract** — the **four genuine OX gaps** found
>   and **closed this session**: (a) a start against a **paused** scrub was
>   refused (C `dsl_scan` *resumes* it — rc 0, silent); (b) a cancel of a
>   **finished** scan silently succeeded (C *refuses* with `cannot cancel
>   scrubbing <pool>: there is no active scrub`); (c) the busy /
>   pause-paused / cancel CLI texts were not C-exact (OX's
>   `scrub or resilver in progress` / `no scan in progress`, quoted names,
>   `opool: ` prefix — C's `EZFS_SCRUBBING` / `EZFS_SCRUB_PAUSED` /
>   `EZFS_NO_SCRUB` auxiliaries are unquoted); (d) a pause with **no scrub**
>   in progress errored (C *swallows* the kernel ENOENT — rc 0, silent).
>   Each is L4-pinned (engine + CLI) and the corrected texts are
>   L4-pinned (unit + CLI).
>
> **What is still open:** the three **live-C gates** — L1 (scrub on-disk
> **byte-parity**: a repair write's block bytes vs C's, the `pss_*` scan
> stats on a golden C pool), L2 (real C `zpool scrub` on an OX pool — the
> deep reader exercise — + the C error texts with rc), L3 (OX import +
> scrub of a pool whose scan state / repairs came from C). These require a
> live OpenZFS kernel and are deliberately **not** run in a session with
> reboot/wedge risk. The L4 pins close the **logic**; the live bars close
> the **bytes**.

## 0. C's authoritative path (O15)

**Klaras architecture note (verified against the fork this session):**
`zpool scrub` is a **pool** verb (`cmd/zpool`), separate from send/receive.
There is **no** `vdev_scan.c` in this fork (upstream OpenZFS has one; the
fork does not) — the scrub traversal lives entirely in
`module/zfs/dsl_scan.c`.

### 0a. The path

`zpool_do_scrub` (`cmd/zpool/zpool_main.c:8526`, getopt `"aspweCE:S:"`) →
`scrub_callback` (zpool_main.c:8458) → `zpool_scan_range`
(`lib/libzfs/libzfs_pool.c:2817`) → `lzc_scrub`
(`lib/libzfs_core/libzfs_core.c:296`, `ZFS_IOC_POOL_SCRUB` — registered at
`module/zfs/zfs_ioctl.c:7733`) → the kernel `dsl_scan`
(`module/zfs/dsl_scan.c`).

### 0b. C's flag surface

| C flag | meaning |
|--------|---------|
| (none) | start a scrub |
| `-w` | start, then wait (C `wait_callback` / `zpool_wait`) |
| `-s` | **stop** the scrub (`POOL_SCAN_NONE`) |
| `-p` | pause the scrub |
| `-a` | all pools |
| `-e` | error scrub |
| `-C` | continue from the last txg |
| `-E <date>` / `-S <date>` | date-range bound |

**Flag-convention divergence (accepted-class):** OX uses `-s`=**status**,
`-c`=**cancel**, `-r`=**resume** (plus `-o` offline / `-T` resilver stub
verbs on the wire path). C's `-s` is *stop*; OX's cancel is `-c`. The C
auxiliary texts (e.g. `use 'zpool scrub -s' to cancel scrub`) are carried
**byte-exact** in OX (byte parity) — the advice inside the text names C's
flag, which on OX is `-c`. The Klaras `-e`/`-C`/`-S`/`-E` verbs are not
modeled (out of OX's surface).

### 0c. The error matrix (C `zpool_scan_range` + `dsl_scan.c`)

| situation | C result | C text (pool name **unquoted**) |
|-----------|----------|--------------------------------|
| start + a scrub running | EBUSY (`dsl_scan_setup_check`, dsl_scan.c:854) → `EZFS_SCRUBBING` (libzfs_util.c:253) | `cannot scrub <pool>: currently scrubbing; use 'zpool scrub -s' to cancel scrub` (the EBUSY block, libzfs_pool.c:2905) |
| start + a **paused** scrub | `dsl_scan` (dsl_scan.c:1041) — "got scrub start cmd, **RESUME** paused scrub" → `dsl_scrub_set_pause_resume` NORMAL (dsl_scan.c:1427) | **rc 0, silent** — the start command *is* the resume |
| start + a resilver running | `EZFS_RESILVERING` (libzfs_util.c:137) | `cannot scrub <pool>: currently resilvering` |
| pause + no scrub in progress | kernel ENOENT **swallowed** (libzfs_pool.c:2864) | **rc 0, silent** |
| pause + already paused | `dsl_scrub_pause_resume_check` (dsl_scan.c:1368) EBUSY → `EZFS_SCRUB_PAUSED` (libzfs_util.c:246) | `cannot pause scrubbing <pool>: scrub is paused; use 'zpool scrub' to resume scrub` |
| cancel + no scan / a **finished** scan | `dsl_scan_cancel_check` (dsl_scan.c:1334) ENOENT → `EZFS_NO_SCRUB` (libzfs_util.c:262) | `cannot cancel scrubbing <pool>: there is no active scrub` |
| resume + nothing paused | the C resume path is a silent no-op | **rc 0, silent** |

**Key invariants:** (1) the pool name is **unquoted** in all scrub
auxiliaries (`cannot scrub %s`) — unlike `cannot open '%s': no such pool`
(quoted); (2) C never implicitly *destroys* or *completes* on a wrong-state
control verb — a finished scan is ENOENT for cancel, a paused scrub *resumes*
on start, an idle pool *succeeds* on pause; (3) the pause flag
(`DSF_SCRUB_PAUSED`) is **in-memory only** — C never persists it to
`scn_phys` (`dsl_scan_is_paused_scrub`: scrubbing && `DSF_SCRUB_PAUSED`).

### 0d. `zpool scrub -w` — start-then-wait

C's `-w` is the **start command first** (so it too resumes a paused scrub,
and refuses a running one — the EBUSY block above), then
`wait_callback` (`zpool_wait`). It is not a distinct kernel path.

### 0e. The pause/resume time accounting

Pause stamps the pause time (C `spa->spa_scan_pass_scrub_pause`); resume
folds the paused interval into the spent time (C
`spa->spa_scan_pass_scrub_spent_paused`) and clears the flag. Both surface
in the `zpool status` `scan:` block (`pss_pass_scrub_pause != 0` ⇒ the
"paused" annotation).

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| repair engine | `crates/oxidefs-zfs/src/spa/scan.rs` `Spa::scrub` | a real read/verify/repair sweep over every objset (the MOS + each dataset's data objset — the C `dsl_scan` traversal target); mirror per-leg repair + RAID-Z combrec repair; a repaired block's bad legs fold into the owning leaf vdevs' checksum stat |
| start a scan | `spa/scan.rs:172` `Spa::start_scan` | builds the pool's scan tops (mirror / RAID-Z), gathers the (bookmark, block pointer) pairs (`gather_scan_blocks` — the C `dsl_scan_recurse` traversal), creates the `DslScan` machine, stores it; **this session:** a start against a **paused** scrub resumes it (`:176-183`, C `dsl_scan` dsl_scan.c:1041) instead of refusing; any other in-progress scan → `Error::PoolStateError` (C `dsl_scan_setup_check` EBUSY) |
| cancel a scan | `spa/scan.rs:276` `Spa::cancel_scan` | `DSS_CANCELED` + end time; **this session:** `Error::NotFound` for both a missing scan **and** a finished one (C `dsl_scan_cancel_check` ENOENT — `EZFS_NO_SCRUB`) instead of a silent success |
| pause | `spa/scan.rs:304` `Spa::scrub_pause` | raises `DSF_SCRUB_PAUSED` + stamps the pause time; `Error::NotFound` (no scrub) / `Error::TemporarilyUnavailable` (already paused) |
| resume | `spa/scan.rs:318` `Spa::scrub_resume` | clears the flag, folds the paused interval into spent time; silent no-op when nothing is paused (C parity) |
| scan status | `spa/scan.rs:244` `Spa::scan_status` | the `zpool_scrub_stat_t` surface (`zs_state` collapses a terminal scan to 0); `None` when no scan has started |
| pool status stats | `spa/scan.rs:259` `Spa::pool_scan_stat` | the 15-element `pool_scan_stat_t` array with the full `pss_state` (`DSS_FINISHED` / `DSS_CANCELED`) the renderer needs |
| state machine | `crates/oxidefs-zfs/src/dsl/scan.rs` `DslScan` | all C `scn_*` fields; `scrubbing()` (:566, C `dsl_scan_scrubbing`), `is_paused_scrub()` (:574, C `dsl_scan_is_paused_scrub`), `pause()` (:588, C `dsl_scrub_pause_resume_check` + `_sync`), `resume()` (:605, C `dsl_scrub_pause_resume_sync`), `finish()` (:636, C `dsl_scan_finish`); `scn_queue_obj: 0` — no scan-state persistence (accepted MVP, §D5) |
| engine facade | `crates/oxidefs-server/src/spa_engine.rs` | `SpaPool::scrub` (:844), `cancel_scrub` (:858), `pause_scrub` (:873), `resume_scrub` (:883), `scan_status` (:894), `wait_op` (drives the scan to completion) |
| CLI | `commands/opool/src/scrub.rs` | `cmd_scrub` (:12) → `scrub_engine` (:108) for the engine path; **this session:** `start_scrub` (:189) + `scrub_busy_text` (:204) carry C's exact `EZFS_SCRUBBING` / `EZFS_RESILVERING` auxiliaries (unquoted name, `eprintln!` + `exit(1)` — the O13/O14 clean-stderr precedent, not `bail!`'s `opool: ` prefix); pause (:146-163) is silent-Ok on `NotFound` and byte-exact on `TemporarilyUnavailable`; cancel (:133-144) is byte-exact on `NotFound`; `validate_scrub_flags` (:216) |
| status render | `crates/oxidefs-user/src/pool.rs` | `render_scan_block` (:580) — the `zpool status` `scan:` block (repaired / errors / paused, from `pool_scan_stat`); `render_scan_status` (:674) — the `scrub -s` surface (empty when idle) |
| wire path | `commands/opool/src/control.rs:473` | the FUSE `PoolScrub` handler is a documented **fake** (increments a counter) — the wire surface is out of the O15 scope (MVP) |
| **L4 pins (repair)** | `crates/oxidefs-zfs/src/spa/tests/scan.rs` (8) | `scrub_of_clean_mirror_issues_no_repair_io`, `scrub_repairs_a_corrupted_mirror_leg_and_is_clean_on_rescan`, `scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan`, `scrub_of_clean_raidz_pool_issues_no_repair_io`, `scrub_repairs_a_corrupted_raidz_data_leg_and_is_clean_on_rescan`, `scrub_of_raidz_block_with_two_bad_data_legs_is_unrecoverable`, `cancel_scan_mid_sweep_leaves_pool_intact`, `scrub_pause_resume_and_error_cases` |
| **L4 pins (state machine)** | `crates/oxidefs-zfs/src/dsl/scan.rs` (18) | `phys_layout_matches_c`, `pool_scan_stat_array_matches_c_layout`, `state_roundtrip_matches_c`, `visit_counts_examined_and_skipped`, `to_examine_equals_examined_plus_skipped_when_done`, `pct_partial_and_full`, `clean_pool_scan_has_zero_errors_and_processed`, `status_maps_resilver_and_scrub_states`, `record_processed_and_error_fold`, `dtl_size_feeds_to_examine`, `setup_sync_widens_txg_window`, `flags_and_pause`, `scrub_pause_and_resume_c_parity`, `pause_refused_when_not_scrubbing`, `pause_state_is_not_persisted`, `to_phys_from_phys_roundtrip`, `from_phys_degrades_unknown_state`, `terminal_states_are_absorbing`; + the RAID-Z recovery pins in `spa/executor.rs` (`raidz_corrupted_data_sector_recovers_z1` … `raidz_io_errored_leg_with_corrupted_peer_recovers`) |
| **L4 pins (engine)** | `crates/oxidefs-server/src/spa_engine.rs` (4) | `scrub_starts_scan_and_wait_op_completes_it` (:1724), `scrub_pause_resume_c_parity` (:1743), **`scrub_start_while_paused_resumes_the_scrub`** (:1774, new this session), **`scrub_cancel_when_not_running_is_refused`** (:1806, new) |
| **L4 pins (CLI)** | `commands/opool/tests/k79_cli.rs` (7) | `scrub_offline_and_resilver_are_mutually_exclusive`, `scrub_control_flags_are_mutually_exclusive`, `scrub_wait_cannot_be_combined_with_control`, `scrub_bogus_pool_reports_no_such_pool`, `scrub_wait_completes_in_one_invocation`, **`scrub_cancel_when_idle_reports_c_text`** (:174, new), **`scrub_pause_when_idle_succeeds_silently`** (:203, new) |
| **L4 pins (unit)** | `commands/opool/src/scrub.rs` (3) | `scrub_flags_valid_combos`, `scrub_flags_mutual_exclusions`, **`scrub_busy_text_matches_c`** (new — byte-exact, unquoted) |

## 2. DELTA clusters (D1–D6)

D1, D2 and D4 are **✅ PARITY on code** (pre-existing, code-verified +
L4-pinned this session). The genuine gap cluster found this session is
**D3** (the CLI contract) — all four sub-cases **closed** (code + engine
pins + corrected CLI/unit pins). **D5** and **D6** document the
accepted-class MVP notes.

### D1 — scrub start + repair (mirror / RAID-Z)  ✅ PARITY

`Spa::scrub` sweeps every objset (the MOS + each dataset's data objset —
the C `dsl_scan_recurse` traversal): read each block, verify the checksum,
and repair a bad leg — a mirror leg is rewritten from a good peer (per-leg
mirror semantics), a RAID-Z data leg is recovered by the `RaidzExecutor`
combrec path (up to the parity count; beyond it the repair fails honestly).
A repaired block's bad legs fold into the owning leaf vdevs' checksum stat
(the `zpool status` `cksum` column). `cancel_scan_mid_sweep_leaves_pool_intact`
pins the C `DSS_CANCELED` behavior (partial stats queryable, pool
unaffected). **Pinned** by the 8 repair pins in
`spa/tests/scan.rs` + the 5 RAID-Z recovery pins in `spa/executor.rs`.
**Accepted-class note:** the repaired block's **bytes** vs C's repair
output is the **live-C L1** bar, not an L4 concern.

### D2 — the scan state machine  ✅ PARITY

`DslScan` carries all C `scn_*` fields: the state transitions
(`DSS_SCANNING` → `DSS_FINISHED` / `DSS_CANCELED`, terminal states
absorbing), the visit counters (`scn_examined` / `scn_skipped`,
`to_examine = examined + skipped` when done), the error fold
(`scn_errors` / `scn_list_count` / `scn_list_size`), the pause bookkeeping
(`pass_scrub_pause` / `pass_scrub_spent_paused`), and the
`zpool_scrub_stat_t` / `pool_scan_stat_t` surfaces (the 15-element array
layout pinned by `pool_scan_stat_array_matches_c_layout`; `zs_state`
collapsing a terminal scan to 0). Pause is C-parity: refused when not
scrubbing (ENOENT) or already paused (EBUSY), the flag is **in-memory
only** (`pause_state_is_not_persisted` — C `DSL_SCAN_FLAGS_MASK` excludes
it), and resume is a silent no-op when nothing is paused. **Pinned** by
the 18 state-machine pins in `dsl/scan.rs`.

### D3 — the `opool scrub` CLI contract  ✅ PARITY (4 sub-cases closed this session)

C's error matrix (§0c) — the four wrong-state behaviors + the C-exact
auxiliaries — were each divergent in OX before this session; all four are
now C-parity, refuse-never-corrupt, byte-exact (unquoted pool name), and
emitted via `eprintln!` + `exit(1)` (clean stderr, no `opool: ` prefix —
the O13/O14 precedent; a first `bail!` attempt failed the
`scrub_cancel_when_idle_reports_c_text` pin on the prefix):

1. **start + a paused scrub** — OX refused (`PoolStateError`); C `dsl_scan`
   (dsl_scan.c:1041) **resumes** it, rc 0. Closed: `start_scan`
   (`spa/scan.rs:176-183`) detects `func == POOL_SCAN_SCRUB &&
   is_paused_scrub()` and calls `resume()` → `Ok`. A start against a
   **running** scrub is still refused (`PoolStateError`, C
   `dsl_scan_setup_check` EBUSY). **Pinned** by
   `scrub_start_while_paused_resumes_the_scrub` (engine — start→pause→start
   → `Ok`, re-pause `Ok`, and the running-scrub refusal).
2. **cancel + a finished scan** — OX silently succeeded; C
   `dsl_scan_cancel_check` (dsl_scan.c:1334) ENOENT → `EZFS_NO_SCRUB`.
   Closed: `cancel_scan` (`spa/scan.rs:276-288`) returns
   `Error::NotFound` for **both** no-scan and finished-scan. **Pinned** by
   `scrub_cancel_when_not_running_is_refused` (engine — idle and
   post-finish both `NotFound`) and
   `scrub_cancel_when_idle_reports_c_text` (CLI — rc 1, empty stdout,
   `cannot cancel scrubbing tank: there is no active scrub`).
3. **the busy / pause-paused / cancel texts** — OX emitted
   `cannot scrub 'tank': scrub or resilver in progress` /
   `cannot cancel scrub 'tank': no scan in progress` (quoted, `opool: `
   prefix, not C's words). Closed: `scrub.rs` now carries C's exact
   `EZFS_SCRUBBING` (scrub running or the no-stat fallback) and
   `EZFS_RESILVERING` (`zs_state` 4) auxiliaries via `start_scrub` +
   `scrub_busy_text` (:189-211), the `EZFS_SCRUB_PAUSED` text inline on
   the pause path (:153-158), and the `EZFS_NO_SCRUB` text inline on the
   cancel path (:137-139) — all **unquoted** names, byte-exact. **Pinned**
   by `scrub_busy_text_matches_c` (unit — all three C texts byte-exact) +
   the two new CLI pins.
4. **pause + no scrub** — OX errored (rc 1); C swallows the kernel ENOENT
   (libzfs_pool.c:2864) → rc 0, silent. Closed: `scrub_engine`'s pause
   path returns `Ok(())` on `Error::NotFound` (`scrub.rs:149-151`).
   **Pinned** by `scrub_pause_when_idle_succeeds_silently` (CLI — rc 0,
   empty stdout **and** stderr).

The flag surface is OX's own convention (`-s` status / `-c` cancel /
`-p` pause / `-r` resume / `-w` wait; `-o` / `-T` stub verbs) —
mutually-exclusive validation pinned by
`scrub_flags_valid_combos` / `scrub_flags_mutual_exclusions` /
`scrub_offline_and_resilver_are_mutually_exclusive` /
`scrub_control_flags_are_mutually_exclusive` /
`scrub_wait_cannot_be_combined_with_control`. `zpool scrub -w` parity
(start-then-wait, §0d) is pinned by
`scrub_wait_completes_in_one_invocation`.

### D4 — the status render  ✅ PARITY

`opool scrub -s` (the OX status verb) prints the scan status via
`render_scan_status` (`crates/oxidefs-user/src/pool.rs:674`) — nothing
when idle (C's `spa_scan_get_stats` ENOENT → no `scan_stats` key). The
`zpool status` `scan:` block (`render_scan_block`, :580) renders from the
15-element `pool_scan_stat` array: the repaired / processed / errors
lines, the `pss_state` terminal annotation ("scrub repaired … / … errors
on …" for `DSS_FINISHED` / `DSS_CANCELED`), and the paused annotation
(`pss_pass_scrub_pause != 0`). The leaf checksum-stat fold (D1) feeds the
`cksum` column (`status_renders_leaf_checksum_errors_in_the_cksum_column`).

### D5 — in-memory scan state  ⚠️ accepted MVP (+ the live-C byte delta)

OX's scan machine is **in-memory only**: `DslScan::scn_queue_obj` is 0
(no scan-queue ZAP — "K7-D6, not yet written — the MVP keeps the scan in
memory"), and a scan's state is lost on pool close (the CLI `-w` / the
engine pins complete the scan **in one process**; `scrub_wait_completes_in_one_invocation`
documents this). C persists the scan across export/import (the
`scn_phys` on-disk fields + the scan queue). OX carries the `scn_phys`
layout faithfully (`phys_layout_matches_c`,
`to_phys_from_phys_roundtrip`) so the persistence half is
**byte-ready**; the gap is the persistence *wiring*, an accepted MVP
bound. The pause flag being in-memory only is **not** a divergence — C's
`DSF_SCRUB_PAUSED` is likewise never persisted (§0c invariant 3). The
repaired block **bytes** vs C's repair output is the L1 bar (D1).

### D6 — async vs sync  ⚠️ accepted MVP

C's scrub is an asynchronous kernel pass (it survives the issuing
process; `zpool_wait` blocks on the txg). OX's scrub is a synchronous
in-process sweep: `start_scan` builds the work, `wait_op` /
`Spa::scrub` drive it to completion, and the state machine tracks the
pass exactly (state, counters, pause accounting). The **observable
contract** — the control verbs, the error matrix, the stats, the render —
is C-parity (D2/D3/D4); the *asynchrony* (a scrub outliving its CLI
invocation) is an accepted MVP bound, not a logic gap. The wire/FUSE
`PoolScrub` handler (`control.rs:473`) is a documented fake (counter
increment) — the wire surface is out of O15 scope.

## 3. Corrections to prior pins (this session)

- **Start-while-paused was refused where C resumes.** OX
  `Spa::start_scan` rejected *any* in-progress scan with
  `Error::PoolStateError`; C `dsl_scan` (dsl_scan.c:1041) treats a start
  against a paused scrub as the **resume** (rc 0, `dsl_scrub_set_pause_resume`
  NORMAL, dsl_scan.c:1427). Closed: `spa/scan.rs:176-183` now detects
  `func == POOL_SCAN_SCRUB && is_paused_scrub()` and resumes; the
  running-scrub EBUSY refusal is preserved. Pinned by
  `scrub_start_while_paused_resumes_the_scrub` (engine) + the
  `scrub_pause_resume_c_parity` pair.
- **Cancel-when-finished was a silent success where C refuses.** OX
  `cancel_scan` returned `Ok` for a terminal scan; C
  `dsl_scan_cancel_check` (dsl_scan.c:1334) ENOENT → `EZFS_NO_SCRUB`
  (libzfs_util.c:262). Closed: `spa/scan.rs:276-288` returns
  `Error::NotFound` for both no-scan and finished-scan; the CLI renders
  the C text. Pinned by `scrub_cancel_when_not_running_is_refused`
  (engine — both cases) + `scrub_cancel_when_idle_reports_c_text` (CLI —
  rc 1, empty stdout, byte-exact stderr).
- **The CLI texts were not C-exact.** OX emitted `cannot scrub 'tank':
  scrub or resilver in progress` / `cannot cancel scrub 'tank': no scan in
  progress` (quoted pool name, `opool: ` prefix, non-C wording). Closed:
  `scrub.rs` now carries the C `EZFS_SCRUBBING` / `EZFS_RESILVERING` /
  `EZFS_SCRUB_PAUSED` / `EZFS_NO_SCRUB` auxiliaries **byte-exact and
  unquoted** (`scrub_busy_text` + the inline arms), emitted via
  `eprintln!` + `std::process::exit(1)` (the O13/O14 clean-stderr
  precedent — a first `bail!` attempt failed the CLI pin on the
  `opool: ` prefix). Pinned by `scrub_busy_text_matches_c` (unit) + the
  two new CLI pins.
- **Pause-when-idle was an error where C is silent.** OX returned rc 1; C
  swallows the kernel ENOENT (libzfs_pool.c:2864) → rc 0. Closed:
  `scrub.rs:149-151` returns `Ok(())` on `Error::NotFound`. Pinned by
  `scrub_pause_when_idle_succeeds_silently` (CLI — rc 0, fully silent).
- **Pin cleanup (`common.rs`).** The now-stale scrub-verb assertions in
  `engine_err_text_maps_variants` (`cannot cancel scrub 'tank': no scan in
  progress` / `cannot scrub 'tank': scrub or resilver in progress`) were
  removed — the scrub verb carries its own C-exact texts in `scrub.rs`
  (precedence documented on `engine_err_text`); the add/attach + open +
  NoSpaceLeft rows remain.
- The O15 C paths were re-verified against the Klaras fork this session
  (the pool-verb path `zpool_do_scrub` → `zpool_scan_range` → `lzc_scrub`
  → `dsl_scan`; the seven-row error matrix at libzfs_pool.c
  `:2817`/`:2864`/`:2905` + libzfs_util.c `:137`/`:246`/`:253`/`:262` +
  dsl_scan.c `:854`/`:1041`/`:1334`/`:1368`/`:1427`; no `vdev_scan.c` in
  the fork).

## 4. Close order — Phase 4 (scrub/scan) — L4 ✅ PASS / L1–L3 ⏳ pending (live C)

### L4 — the logic bar — ✅ PASS

The O15 logic (the repair engine, the state machine, the CLI contract +
the four closed gaps, the status render) is fully L4-pinned and green
(oxidefs-zfs **1378** / 0, oxidefs-server **159** / 0, oxidefs-core
**239** / 0, `opool` all suites — 39 unit + 11 `k79_cli` + others — and
`ofs` all green, this session):

| surface | L4 pin | status |
|---------|--------|--------|
| repair engine (mirror + RAID-Z, clean / corrupted / unrecoverable, cancel mid-sweep) | `spa/tests/scan.rs` × 8, `spa/executor.rs` × 5 | ✅ |
| scan state machine (layout, transitions, counters, pause bookkeeping, surfaces) | `dsl/scan.rs` × 18 | ✅ |
| engine start + wait-to-completion | engine × 2 (`scrub_starts_scan_and_wait_op_completes_it`, `scrub_pause_resume_c_parity`) | ✅ |
| **start-while-paused → resume** | engine × 1 (`scrub_start_while_paused_resumes_the_scrub`) | ✅ (new) |
| **cancel-when-finished → refuse** | engine × 1 (`scrub_cancel_when_not_running_is_refused`), CLI × 1 (`scrub_cancel_when_idle_reports_c_text`) | ✅ (new) |
| **C-exact busy / paused / cancel texts** | unit × 1 (`scrub_busy_text_matches_c`), CLI × 2 | ✅ (new) |
| **pause-when-idle → silent success** | CLI × 1 (`scrub_pause_when_idle_succeeds_silently`) | ✅ (new) |
| CLI flag validation + `-w` start-then-wait + no-such-pool | CLI × 5 (`k79_cli.rs`) + unit × 2 (`scrub.rs`) | ✅ |
| status render (`scan:` block + `scrub -s` + `cksum` fold) | engine × 1 (`status_renders_leaf_checksum_errors_in_the_cksum_column`) | ✅ |

### L1 / L2 / L3 — the live-C bars — ⏳ pending

These require a live OpenZFS kernel (the Wedge discipline in `99_PLAN`
forbids running them with reboot risk). Each is **logic-ready** (D1–D6 are
✅ parity / accepted-MVP on code), so the live bars only verify the
**bytes** and the C↔OX interop against a real C pool:

- **L1** — scrub on-disk **byte-parity** on a golden C pool: a repair
  write's resulting block bytes (mirror re-write from a good leg, RAID-Z
  combrec rewrite) vs C's `zpool scrub` repair; the `pss_*` scan stats and
  the `scan:` block render diffed against C's `zpool status`.
- **L2** — real C `zpool scrub` on an OX pool (the plan's "deep reader
  exercise" — C's `dsl_scan` traversing OX's objsets) + the four
  wrong-state behaviors against C: rc + the C-exact auxiliary texts
  (`EZFS_SCRUBBING` / `EZFS_SCRUB_PAUSED` / `EZFS_NO_SCRUB`, the
  paused-resume rc 0), dmesg clean.
- **L3** — a pool C scrubbed (C's scan state + C's repaired blocks) → OX
  import + scrub: OX reads the repaired blocks clean (no repair IO), the
  scan state surfaces per C, and the checksum stats agree.

## 5. Status roll-up

- **Repair engine (mirror / RAID-Z)**: ✅ parity on code + L4 pins.
- **Scan state machine + status render**: ✅ parity on code + L4 pins.
- **`opool scrub` CLI contract**: ✅ parity on code + L4 pins — the four
  wrong-state gaps (start-while-paused→resume, cancel-finished→refuse,
  C-exact texts, pause-idle→silent) closed this session, each L4-pinned.
- **Accepted-class notes** (documented, not gaps to "fix"): in-memory scan
  state (`scn_queue_obj: 0`, scan lost on close — the `scn_phys` layout is
  byte-ready for the persistence wiring), async-vs-sync (a scrub does not
  outlive its CLI invocation), the flag-convention divergence (OX
  `-s`=status / `-c`=cancel vs C `-s`=stop — the C texts are carried
  byte-exact, the advice inside them names C's flag), the Klaras
  `-e`/`-C`/`-S`/`-E` verbs not modeled, the wire/FUSE `PoolScrub`
  handler a documented fake.
- **Decision table (L0)**: ✅ this file.
- **L1 / L2 / L3 (live-C byte bars)**: ⏳ pending — logic-ready, awaiting a
  live OpenZFS kernel (Wedge discipline).

**O15 is green at L4 (logic).** The three live-C bars are the remaining
Phase 4 work and are deliberately deferred to a supervised C session.
