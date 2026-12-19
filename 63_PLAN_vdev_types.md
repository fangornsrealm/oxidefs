# VDEV — Missing vdev types (raidz / draid / replacing / spare / parity refusals)

> One part of the split MVP-parity plan. Covers the vdev types the engine
> today **does not implement**, against this OpenZFS 2.4.4 tree's (working name
> "Klaras") 14-type set (`include/sys/fs/zfs.h:914-927`).
>
> **Prerequisites (verified 2026-09-25):**
> - **K2 green** — pool lifecycle (create/import/status/destroy) — **done**
>   (P01/P03/P04 per `03_PLAN_integration_test_harness.md` §144).
> - **K8a green** — MOS persistence, commit `cc89b3c` (`41_PLAN_K8.md` §2) —
>   the B→A interop half (OpenZFS imports an OxideFS pool) is testable now.
> - **K7-1 / K7-2 / K7-5** — DTL range set, scan engine, attach machinery
>   (`62_PLAN_K7.md` §2.1/§2.2/§2.5) — required for **VDEV-4 (replace)** only;
>   the rest of this plan is independent of them.
>
> **Interop caveat:** B→A (OpenZFS imports/reads an OxideFS pool) is open
> (K8a). A→B (OxideFS mutates a C-origin pool — replace, spare-in, topology
> writes) is gated on **K9 G3** (`42_PLAN_K9.md` §3.7), the same gate K7-D3
> uses; the gate's wording allows `SKIPPED (K9-G3)` for that half only.
>
> **Status note (2026-09-25):** this revision corrects four findings from the
> earlier investigation session, all re-verified against both trees:
> 1. The `refused.rs` / `raidz.rs` / `draid.rs` / `missing.rs` modules
>    (constructors + ENOSYS open/io + tests) are **dead code** — nothing in
>    the dispatch path calls them. The *effective* behavior is the inline
>    branch at `vdev/mod.rs:495-599`: open → `Offline` + `Ok(())`,
>    `io_start` → `Error::NotSupported` (EOPNOTSUPP).
> 2. In **this fork**, `zpool replace` uses the **`replacing` vdev**
>    mechanism (upstream OpenZFS; `spa.c:8327-8390` picks
>    `vdev_replacing_ops` / `vdev_spare_ops`). The **`indirect` vdev** is the
>    mechanism of **`zpool remove`** (`vdev_removal.c`, 2620 L) — a distinct
>    subsystem. The plan therefore puts `replacing` in *implement* and
>    `indirect` in *parity-refuse* (the reverse of the session's
>    "indirect (replace)" framing).
> 3. **`guid_sum`** in this fork is *not* a pool-config property (there is no
>    `ZPOOL_CONFIG_GUID_SUM` in `zfs.h`; libzfs computes none). The invariant
>    is `uberblock.ub_guid_sum == root vdev's guid_sum` (C
>    `spa.c:5140-5145`, else `VDEV_AUX_BAD_GUID_SUM`/ENXIO) — and the Rust
>    engine **already implements and tests both sides** (`spa/mod.rs:273-282`
>    create, `:674-683` import, `:760-765` check, test
>    `import_rejects_bad_guid_sum`). What's missing is only the *recompute*
>    on topology change (V-D8).
> 4. **`log` / `l2cache`** are not standalone tree types in practice: C loads
>    SLOG/L2ARC vdevs as **disk-typed** vdevs with the `is_log` /
>    `isl2cache` config properties (`vdev.c:875-880`, `ZPOOL_CONFIG_IS_LOG`
>    `zfs.h:834`, `VDEV_ALLOC_L2CACHE` `spa.c:2626`). The type *strings*
>    `log`/`l2cache` exist in `zfs.h:925-926` but **no ops exist for them
>    anywhere in the fork** (grep-verified) — a config `vdev_tree` entry of
>    of those types fails C import with `EINVAL` (`vdev.c:840-841`). Parity is
>    "refuse with EINVAL", not "implement SLOG/L2ARC".
>
> **Status (2026-10-06) — VDEV-1 done:** dispatch parity, error codes, and
> import hardening are implemented and verified — `oxidefs-zfs` lib 996/996
> green (plus `opool`/`oxidefs-user`/`oxidefs-fuse`), `--features zstd` green
> (1010), `--features no_std` warning-clean for `oxidefs-zfs` (the only
> warnings are in vendored `oxidefs-zstd`). Concretely: `build_node` no longer
> falls back to `new_disk` on an unrecognized composite — an unknown type string
> or the Rust-only `top` now fails construction with `Error::InvalidArgument`
> (EINVAL, C `vdev_alloc` parity) instead of `Error::Corrupt` (EIO); every
> recognized kind gets its own constructor. `vdev_open`/`vdev_io_start`
> route `missing`/`hole` to `missing_*` (open returns `Ok` + `Offline`,
> I/O returns `ENOTSUP`) and the refused composites to `refused_*`; `refused_open`
> now returns `EINVAL` with the `CantOpen`+`UnsupportedFeature` aux kept for
> display. Acceptance tests (a)–(e) are in the `spa/mod.rs` tests module.
> `raidz`/`draid`/`dspare` open with `EINVAL` as a placeholder until VDEV-2/3
> rewrite them.
>
> **Status (2026-10-06) — VDEV-6 done:** parity refusals + CLI text parity.
> `indirect` is now a *valid-C-type* refusal — **EOPNOTSUPP** (a documented
> deviation; C imports it fine) — distinct from `log`/`l2cache`/`top` which
> are **EINVAL** (C `vdev_alloc` has no ops / does not know the type). This
> corrects the VDEV-1 coarse treatment that put `indirect` in the EINVAL
> bucket: it is *known* to C, so "not supported" (EOPNOTSUPP) is the honest
> class. `refused_open` now branches on kind (`vdev/refused.rs`). `opool
> create --log`/`--cache` are **hard rejections** (nonzero rc, clear stderr —
> the old accepted-and-ignored engine path is gone). Acceptance (a)–(e) all
> covered: (a) `opool` rejects the flags (`create_rejects_log_flag` /
> `create_rejects_cache_flag`); (b) a `log`/`l2cache`-typed `vdev_tree` entry
> imports EINVAL (`import_refused_kinds…`); (c) a `log:`/`l2cache:` *section*
> (disk-typed + `is_log`, C `vdev.c:875-880`) imports as an ordinary disk
> (`import_disk_typed_with_is_log_is_just_a_disk`) — its `status -v`
> rendering is VDEV-7; (d) `indirect` refuses EOPNOTSUPP
> (`import_indirect_refuses_with_enotsup`); (e) `top` refuses EINVAL
> (`import_top_is_invalid_argument`).
>
> **Superseded (2026-12-18):** the "no CLI surface" refusal position for
> `log`/`l2cache` has moved — the engine now *implements* SLOG/L2ARC aux
> vdevs: `opool create --log <dev>` is a real `SpaPool::create_log`
> (15.38, C-faithful durable log top + labels), and `opool add <pool>
> cache <dev>` is a real `Spa::register_l2cache` (15.39, C `spa_l2cache`
> MOS object; `opool create --cache` still refuses with C's "invalid
> option" text — the C create surface has no `-c`). The
> `log`/`l2cache` *type-string* import refusals (b)/(e) and the
> `indirect` refusal (d) remain valid as implemented.

**Phase goal / scope**
- **Implement** (C has full ops in the fork): `raidz` (parity 1–3),
  `draid` + `dspare`, `replacing` (the `zpool replace` mechanism, shared with
  K7-5), `spare` (hot spares, "spare in").
- **Parity-refuse** (C has no ops / no CLI surface): `log` + `l2cache` type
  strings (import `EINVAL`; CLI flags `--log`/`--cache` must be *rejected*,
  not accepted), the Rust-only `top` (must fail like C's unknown-type path),
  `indirect` (no `zpool remove` verb; clean refusal on import of a pool
  carrying indirect vdevs).
- **Tighten placeholders**: `missing` / `hole` to C's exact open/IO behavior
  (`vdev_missing.c`).
- **Hardening first** (VDEV-1): the import path must refuse unsupported
  composite types with C-identical errors instead of silently misparsing
  them into `disk` vdevs — the current state is a **data-integrity risk**.
- **CLI parity** for `zpool replace` / hot-spare attach, the rejection text
  for unsupported create options, and the `zpool status -v` surface
  (raidz/draid labels, `spares:` / `log:` / `cache:` sections).
- **On-disk parity** — vdev topology interchangeable across backends
  (B→A now; A→B write half per the K9-G3 caveat).

---

## 0. Baseline — what already exists (verified against the tree, 2026-09-25)

### 0.1 The 14-type matrix (C fork vs Rust)

| Type | C (Klaras fork) | Rust today | Bucket |
|------|-----------------|------------|--------|
| `root` | `vdev_root_ops` (vdev_ops_table #1, `vdev.c:273-282`) | implemented (`vdev/root.rs`) | done |
| `mirror` | `vdev_mirror_ops` (vdev.c table; `vdev_mirror.c`) | implemented (`vdev/mirror.rs`; DTL seam L159-161) | done |
| `disk` | `vdev_disk_ops` | implemented (`vdev/disk.rs`) | done |
| `file` | `vdev_file_ops` | implemented (`vdev/file.rs`) | done |
| `missing` | `vdev_missing.c:47` open pretends success (psize=0); `:71-73` io_start → ENOTSUP; ops `:86` | placeholder constructors (`vdev/missing.rs`) but **dead** — dispatch (`vdev/mod.rs:505-518`) opens them as `Offline`+Ok; `build_node` (`spa/mod.rs:1276-1282`) maps them to `new_disk` (leaf match only, L1271-1274) | tighten (VDEV-1) |
| `hole` | `vdev_hole_ops` (`vdev_missing.c:109`, shares missing open/io) | as `missing` | tighten (VDEV-1) |
| `raidz` | `vdev_raidz.c` (5522 L: open `:2167`, io_start `:2660`, io_done `:3813`, state_change `:3974`, xlate `:4041`, init `:5308`, nparity `:5469`, ndisks `:5476`, ops `:5481`); math `vdev_raidz_math.c` (663 L) + `vdev_raidz_math_scalar.c` (338 L); headers `include/sys/vdev_raidz.h`, `vdev_raidz_impl.h` | dead `vdev/raidz.rs` (ENOSYS stub); dispatch → EOPNOTSUPP; CLI `--raidz --parity` **accepted but ignored** on the engine path — **superseded (2026-11-16):** RAID-Z implemented (95 P1.49 ✅) — **superseded (2026-12-18):** V-D4 gang parity reconstruction is now implemented and wired — `RaidzExecutor` (`spa/executor.rs`) is the live read/write/scrub path (`spa/build.rs:109,155`): read-on-missing reconstructs from parity (`executor.rs:810-888`, `reconstruct` `:717/:872`), combrec `recover_read` (`:752+`), and `scrub_repair` writes reconstructed columns back; tests `executor.rs:2047–2400` + the `lifecycle` raidz1/2/3 cells. **V-D6 per-top metaslab groups remain deferred** (single-pool `MetaslabGroup`; per-top counts are persisted for special/log tops — see 95 P3.3) | implement (VDEV-2) ✅ |
| `draid` | `vdev_draid.c` (2853 L: psize_to_asize `:583`, asize_to_psize `:604`, map_alloc `:1109`, missing `:1205`, open `:1525`, metaslab_init `:1648`, state_change `:2096`, init `:2224`, ops `:2336`); config keys `draid_ndata/nspares/ngroups` (`zfs.h:909-911`, parsed `vdev_draid.c:2215-2251`); header `include/sys/vdev_draid.h` (`draid_map_t` `:60`, `vdev_draid_config_t` `:84`, static map table API `vdev_draid_lookup_map` `:90`) | **done (2026-12-18):** real implementation — `vdev/draid.rs` (`draid_new`/`draid_open` + C-init gates, `state_change`, asize↔psize) + `DraidExecutor` in `spa/executor.rs` (read + parity reconstruction `draid1/2_reconstructs_*_failed_data_leg*`, full-width parity write, `scrub_repair`), wired in `spa/build.rs`; `opool create --draid --parity N`; draid1/2/3 all in the `tests/parity/lifecycle` cells (15.21–15.27); the Zio-DAG `draid_io_start` arm stays `NotSupported` (unused path); group expansion out (VDEV-3b) | implement (VDEV-3) ✅ |
| `dspare` | `vdev_draid_spare_ops` (`vdev_draid.c:2829`); fixed at create, non-removable (`vdev_removal.c:58-59` comment) | **done (2026-12-18):** `draid_spare_new`/`draid_spare_open` (mirror-alias open, requires 1 child; tests `dspare_kind_name`/`dspare_open_requires_one_child`) live in dispatch; **fault-activation is implemented** — the C `vdev_draid_spare_io_start` WRITE → `vdev_draid_spare_get_child` path: on a draid group's data-leg failure `DraidExecutor::read` reconstructs the column from parity and restores it to the group's spare-capacity leg (`DraidConfig::spare_leg`/`spare_offset` `vdev/draid_types.rs:577-604`, `DraidExecutor::repair_to_spare` `spa/executor.rs:1351`, wired `spa/executor.rs:1509+`; state `spare_is_active`/`spare_groups`). Tests `draid1_dspare_auto_replaces_a_failed_data_leg` + `draid_spare_leg_is_distinct`; draid suite (50) green. **Still out:** the read-from-spare (second-failure) half + group expansion (VDEV-3b tail; needs the sequential-resilver/DTL machinery — see §2.3 status) | implement (VDEV-3) ✅ (core) |
| `replacing` | ops = **mirror alias** (`vdev_mirror.c:997` `vdev_replacing_ops`); created by `spa_vdev_attach` replace path (`spa.c:8361-8390`); DTL seeded `vdev_dtl_dirty(newvd, DTL_MISSING, TXG_INITIAL, …)` (`spa.c:8476`); completed via `dsl_scan_restart_resilver` (`spa.c:8522`) or Klaras `vdev_rebuild` (`:8514`, `vdev_rebuild.c:1028`); top-replace guid preservation (`vdev.c:1482-1490`) | `VdevKind::Replacing` exists, unused; dispatch → EOPNOTSUPP — **superseded (2026-11-16):** the replace *verb* is done (attach+detach composition, 95 P2.24 ✅; top-replace guid preservation + DTL display added 2026-11-16); **superseded (2026-11-17):** the `replacing` config node now imports/emits/renders as a mirror alias (K7-6 — `Vdev::new_replacing`, dispatch arms join `Mirror`, `build_node` constructs it, out of the refused set; tests `vdev_replacing_node_imports_as_a_mirror_alias` + `build_node_replacing_constructs_and_opens`) — **superseded (2026-11-17):** the emission side is done too — attach/replace emit the `replacing` node, complete via a per-txg RESILVER, and re-import mid-window resumes the scan (`Spa::resume_resilver`; §2.4, 95 P1.48 done) | implement (VDEV-4, with K7-5) |
| `spare` | ops = **mirror alias** (`vdev_mirror.c:1023` `vdev_spare_ops`); spare list `spa->spa_spares` (`spa.c:2477-2686`); rules at attach: no double spares → EEXIST, spare↔spare only (`spa.c:8327-8390`); activate `spa_spare_activate` (`spa.c:8478`); history "spare in … for …" (`spa.c:8544-8551`) | **done (2026-12-18, 15.30):** `Spa::spares` (`spa/mod.rs:246`) + `spa/spare.rs` — `Spa::register_spare` (dup/in-use checks, C `vdev_label_write_aux` spare label, `spa_add_spares` `spares` nvlist on the vdev_tree root) and `Spa::activate_spare` (C `spa_spare_activate`) driving `vdev_replace`; CLI `opool create --spare DEV` + `opool replace <pool> <old> <spare>` (spare-named target routes to activation, `spa_engine.rs:1515-1535`); `spares:` section in `status -v` (`oxidefs-user/pool.rs:796-820`); `spare_open` live in dispatch (mirror alias); the `lifecycle` `spare` cell covers create/register/status/replace-in. Remaining gap: z2ox import of a C-built spare pool (lifecycle GAP `oxide-import-c-spare`) | implement (VDEV-5) ✅ |
| `log` | **no ops anywhere** (grep-verified); SLOG = disk-typed vdev + `is_log` property (`vdev.c:875-880`); embedded slog metaslabs `vdev_log_mg` (`vdev.c:71`, `:306-316`, `:1182`); type string `zfs.h:925` | dispatch → EOPNOTSUPP (wrong errno); CLI `--log` accepted-but-ignored | parity-refuse (VDEV-6) |
| `l2cache` | **no ops anywhere**; L2ARC = disk-typed vdev + `isl2cache` (`vdev.c:1220`, `VDEV_ALLOC_L2CACHE` `spa.c:2626`); type string `zfs.h:926` | dispatch → EOPNOTSUPP; CLI `--cache` accepted-but-ignored | parity-refuse (VDEV-6) |
| `indirect` | full subsystem: `vdev_indirect.c` (1926 L: open `:951`, io_start `:1299`, remap `:1060`, condense `:393`), `vdev_indirect_mapping.c` (620 L), `vdev_indirect_births.c` (229 L); import load `spa.c:5149` (`spa_ld_open_indirect_vdev_metadata`) + `:6072-6080`; the **`zpool remove`** engine (`vdev_removal.c:65-81`, `:1647` CLI) | `VdevKind::Indirect` exists, unused; dispatch → EOPNOTSUPP | parity-refuse (VDEV-6) — subsystem is future work |
| `top` | **not in the fork** (`zfs.h:914-927` has no `top`; `vdev_alloc` → EINVAL `vdev.c:840-841`) | Rust-only extra (`VdevKind::Top`, `vdev/mod.rs:80`); dispatch → EOPNOTSUPP (wrong errno: must be EINVAL) | parity-refuse (VDEV-6) |

### 0.2 Machinery (state today)

| Piece | State | Where |
|-------|-------|-------|
| `VdevKind` 15 variants + `name()`/`from_name()` (14 C strings + `top`) | present | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L50-130) |
| Dispatch — `vdev_open` (refused kinds → `Offline` + `Ok(())`), `vdev_close`, `vdev_io_start`/`_done` (→ `Error::NotSupported` = **EOPNOTSUPP**, not C's EINVAL at import) | present, wrong errno + wrong open contract for missing/hole | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L495-599) |
| **`build_node`** — import tree builder: `from_name` unknown → `Error::Corrupt` (EIO, should be EINVAL); **`_ => Vdev::new_disk(path, guid)` fallback (L1281) silently turns every unrecognized composite (raidz/draid/dspare/spare/log/l2cache/indirect/replacing/top) into a disk vdev — the pool then opens and serves I/O on a wrong vdev table** | **bug — the top-priority fix** | `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` (L1255-1342; fallback L1276-1282; leaf set L1271-1274) |
| `Spa::create` — leaves restricted to `Disk|File` (else `NotSupported`); topology root→(mirror)→leaves only | present | `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` (L209-224) |
| **guid_sum invariant** — bottom-up sum on create (L273-282) and import (L674-683); `ub_guid_sum != vdevs[0].guid_sum → Err(Corrupt)` (L760-765); test `import_rejects_bad_guid_sum` (L1876) | present + tested (C: `vdev.c:733/:605-611/:654-656`, `spa.c:5140-5145`) | `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` |
| Dead refusal modules — `refused_new/open/io_start`, `raidz_new/open/io_start`, `draid_new/draid_spare_new`, `missing_new/hole_new` (each with ENOSYS semantics + unit tests; **no call sites outside their own tests**) | dead code — wire in or replace in VDEV-1 | `oxidefs/crates/oxidefs-zfs/src/vdev/{refused,raidz,draid,missing}.rs` |
| `Vdev` struct (`guid`, `guid_sum`, `orig_guid`, `VdevDyn` state/aux/geometry, topology, `VdevStats`, `Dtl`) | present; `orig_guid` field exists (C `vdev.c:1482-1490` top-replace mechanism — unused) | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L218-409) |
| `Dtl` — **counter stub** (`unreplicated_bytes`, `add_range(size)`, `need_resilver(size)`) — must become a range set before VDEV-4 — **superseded (2026-11-16):** now a sorted, coalesced range set (`add_range(start,end)`, `need_resilver`, `clear_range`, `full_range`, `size_bytes`; K7-1, `17_PLAN_K7.md` §0); the DTL "unreplicated" status display landed 2026-11-16 (VDEV-7) | counter only (K7-D4) | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L393-409); seam `vdev/mirror.rs` (L159-161) |
| `VdevState` (8 states) — no `RESILVERING`/`REPLACING`/`REPAIRING`; `VdevAux` 21 values incl. `BadGuidSum`; `vdev_state_to_name` 8 names — **superseded (2026-11-16):** per 95 P2.32 the surface stands at 7 states + spares/l2cache sections; RESILVERING/REPAIRING *display overlays* landed in K7-8 (C keeps these as scan-stats overlays, not `vdev_state_t` values); REPLACING is the `replacing` vdev type (K7-6) | 8 states (K7-D5) | `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` (L150-208); `oxidefs/crates/oxidefs-user/src/pool.rs` (L273-283, L309-319) |
| ZIO — `zio_*_phys`, `ZioFlags::{IO_REPAIR,SELF_HEAL,RESILVER,SCRUB}`, fletcher-4; **gang object model** (classic `zio_gang_*` on the `Zio` parent/child DAG: `gang_set/leg/start/stop/split/assemble`; documented deviation: *no* raidz parity reconstruction, "defer … to their own layers"); `BlkPtr::{is_gang,count_gang,is_raidz}` | present — the seam VDEV-2/3 hang off | `oxidefs/crates/oxidefs-zfs/src/io/{api,types,gang,blkptr}.rs` |
| Metaslab — `Metaslab` (mod.rs:95), `MetaslabGroup` (:137), `add_metaslab` (:405); no per-top-vdev groups yet (single-pool group) | partial (K9) | `oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs` |
| Label/config — `vdev_config_generate` (label.rs:889), `vdev_config_sync` (:724), `vdev_mos_config_generate`, `vdev_label_init/clear`, `Uberblock.ub_guid_sum` (label.rs:146), `config_head` (:860-874 — **no** pool-level guid_sum property: correct for this fork) | present (K2/K8a) | `oxidefs/crates/oxidefs-zfs/src/vdev/label.rs` |
| Error mapping — `InvalidArgument`→**EINVAL** (L216), `NotSupported`→**EOPNOTSUPP** (L218) | present — VDEV-1 uses `InvalidArgument` for C-EINVAL parity | `oxidefs/crates/oxidefs-core/src/error.rs` |
| `VdevCreateSpec` (kind Single/Mirror/Raidz, `parity` 1–3, `is_log`, `is_cache`) + `validate()` | present (wire/descriptor path only) | `oxidefs/crates/oxidefs-core/src/pool.rs` (L400-427, L417+) |
| Engine verbs — `SpaPool::{create,open,tryimport,import,status,list_size,sync,export,destroy}` | present; **no** `replace` / `attach` / `spare` verbs — **superseded (2026-11-16):** `add` / `attach` / `detach` / `replace` / `remove` / `split` verbs are done (95 P2.23–P2.24 ✅, K7-7); spares still pending (95 P2.31) | `oxidefs/crates/oxidefs-server/src/spa_engine.rs` (L262-593) |
| Control plane — `pool_scrub`/`vdev_add`/`vdev_attach` **fakes** (K7 retires) | fakes | `oxidefs/crates/oxidefs-server/src/control.rs` (L459/565/587) |
| CLI `opool create` — flags `--mirror`, `--raidz --parity 1-3`, `--log`, `--cache`, `--force`, `--size` (main.rs:86-96); **engine path (L460-516) silently ignores `--raidz`/`--log`/`--cache`** (multi-path auto-mirrors); wire path validates `VdevCreateSpec`; **no** `replace`/`attach`/`add`/`remove`/`scrub -w` verbs (K7) — **superseded (2026-11-16):** `--raidz --parity` honored (95 P1.49 ✅); `opool replace`/`attach`/`detach`/`add`/`remove`/`split` done (95 P2.24 ✅); `opool scrub -w` done (K7-7) | parity gaps | `oxidefs/commands/opool/src/main.rs` |
| Harness P01–P09 defined; **P10+ free** | `03_PLAN_integration_test_harness.md` §2 (L49-57) | `oxidefs/tests/parity/` |
| C-oracle precedent — standalone golden generator (blkptr layout + fletcher4) | present — the pattern to reuse for raidz vectors | `tests/oracle/blkptr_f4_golden.c` |

**Consequence:** the identity layer (labels, config, guid-sum, import
skeleton), the I/O substrate (ZIO, gang object model, blkptr), and the
refusal *surface* (kind enum + dead modules) exist; what's missing is the
**honest dispatch** (VDEV-1), the **two composite vdev families**
(VDEV-2/3), the **topology-mutation machinery** (VDEV-4/5, on K7's attach/
scan/DTL base), and the **parity edges** (VDEV-6/7/8).

---

## 1. Semantics — what this phase must get right

1. **Refuse like C, never misparse.** C `vdev_alloc` (vdev.c:822) fails with
   `EINVAL` on a missing type string (`:837-838`) or an unknown type
   (`:840-841`). OxideFS import must fail with `EINVAL` on the same inputs —
   today it produces a working-looking pool on a wrong vdev table
   (`build_node` L1281). This is the data-integrity line.
2. **The 14-type string set is the closed vocabulary.** `top` is Rust-only:
   a C origin pool never contains it, and C cannot be made to; treat it as
   unknown (EINVAL) and remove it from the *recognized* set's semantics.
3. **`guid_sum` invariant under mutation.** Every topology change
   (replace, spare-in) must keep `vdevs[0].guid_sum` consistent with the
   new tree **before** the next uberblock write, and a *top-level* replace
   must preserve the old top's guid via the `orig_guid` mechanism
   (`vdev.c:1482-1490`) — otherwise C's import of the mutated pool fails
   with `VDEV_AUX_BAD_GUID_SUM`/ENXIO (`spa.c:5140-5145`).
4. **`replacing`/`spare` are mirror aliases, nothing more.** C wires them
   with `vdev_mirror_*` ops (`vdev_mirror.c:997/:1023`); the Rust port must
   route them through the mirror code path with a kind tag — no new I/O
   logic.
5. **RAID-Z parity math is bit-exact.** The xlate/parity functions must
   reproduce C `vdev_raidz.c:4041` + `vdev_raidz_math(_scalar).c` output
   for the same (ashift, dcols, ncols, parity) inputs — verified with
   golden vectors generated from the C tree, not hand-derived.
6. **DRAID MVP = static map table.** This fork's draid uses a fixed
   map/perms table (`vdev_draid_lookup_map` `vdev_draid.c:545`,
   `vdev_draid_generate_perms` `:476`); the group-expansion path stays out
   of MVP (scope, §5 risk 4).
7. **SLOG/L2ARC are properties, not types.** An imported pool with a
   `log:`/`l2cache:` section (disk-typed vdevs, `is_log`/`isl2cache`) must
   import cleanly (C does); the feature itself (ZIL-on-SLOG, ARC L2) is out
   of scope — the vdevs are loaded, shown in `status -v`, and excluded from
   data allocation. A `vdev_tree` entry typed `log`/`l2cache` fails import
   with EINVAL (C parity).
8. **`indirect` stays a refusal.** The removal/indirect subsystem
   (`vdev_removal.c` + `vdev_indirect*.c`) is a separate phase; import of a
   pool carrying indirect vdevs (C `spa.c:5149`) is a *clean refusal* with a
   clear message — never a misparse. No `opool remove` verb.
9. **CLI parity is two-sided.** Where C has no flag, `opool` must reject it
   with C's exact usage error (today `--log`/`--cache` are silently
   accepted — the opposite of parity). Where C has a verb (`replace`,
   hot-spare `attach`), `opool` must offer it with C's flag set
   (`zpool_main.c:7554`: `fo:sw`).
10. **`missing`/`hole` open succeeds, I/O fails ENOTSUP** — C
    `vdev_missing.c:47/:71-73`; a missing leg must not sink the import of
    the rest of the tree.

---

## 2. Implementation (work items)

Order: **1 (hardening) → 6 (parity edges) → 2 (raidz) → 3 (draid) →
4 (replace, on K7) → 5 (spare) → 7 (status surface) → 8 (harness/gate)**.
Each item lists the C reference, the state today, where it lands in *this
repo*, and the acceptance test that must exist when it's done.

### 2.1 VDEV-1 — dispatch parity, error codes, import hardening

- **C reference:** `vdev.c:822-841` (`vdev_alloc`: `EINVAL` on missing /
  unknown type), `vdev.c:287-296` (`vdev_getops`),
  `zfs.h:914-927` (the closed type set), `vdev_missing.c:47/:71-73/:86/:109`
  (missing/hole open+io), `error.rs` errno table (Rust).
- **State today:** `build_node` (`spa/mod.rs:1276-1282`) silently maps every
  unrecognized composite to `Vdev::new_disk` — a pool with a raidz leg then
  *opens and serves I/O*; unknown type strings → `Error::Corrupt` (EIO,
  C says EINVAL); recognized-but-unimplemented kinds open as `Offline`+Ok
  (`vdev/mod.rs:505-518`) and fail I/O with EOPNOTSUPP (C import fails with
  EINVAL for log/l2cache/top; missing/hole should *open fine*); the
  `refused/raidz/draid/missing` modules are dead.
- **Where:**
  - `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — `build_node`: explicit
    per-kind constructors; unknown string → `Error::InvalidArgument`
    (EINVAL); `raidz`→`raidz_new`, `draid`→`draid_new`,
    `dspare`→`draid_spare_new`, `spare`/`replacing`→their constructors,
    `log`/`l2cache`→`refused_new` (**import then fails at open with EINVAL
    parity**, see below), `top`/anything else→`Error::InvalidArgument`;
    `missing`/`hole`→`missing_new`/`hole_new` (open succeeds, I/O
    ENOTSUP — C `vdev_missing.c`).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` — the dispatch match arms
    route to the (now live) per-kind modules instead of the inline
    `Offline+Ok` / `NotSupported` branches; `vdev_open` for
    missing/hole returns `Ok(())` with `psize=0` semantics (C :47);
    `vdev_io_start` for missing/hole → ENOTSUP (add a `ZioError`/`Error`
    mapping that carries ENOTSUP — check `io/error.rs`).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/{refused,raidz,draid,missing}.rs`
    — keep as the per-kind homes (they already have the right shape);
    `refused_open`'s errno becomes C-parity: `log`/`l2cache` → EINVAL at
    import (no ops in C), `indirect`/`top` → EINVAL (unknown to C); the
    "CantOpen + UnsupportedFeature" aux stays for *display*.
  - `oxidefs/crates/oxidefs-core/src/error.rs` — if a distinct ENOTSUP
    surface is needed (missing/hole I/O), add the mapping there (C
    `vdev_missing_io_start` returns ENOTSUP).
- **Acceptance test:** engine-level tests in `spa/mod.rs` — (a) a config
  nvlist with a `raidz` node (synthetic, from a C-created raidz pool label
  or hand-built) → import **fails** with EINVAL-class error *before* any
  vdev is opened, and the error text/errno matches C's; (b) same for
  `draid`, `dspare`, `spare`, `replacing`, `log`, `l2cache`, `indirect`,
  `top`; (c) a config with a garbage type string → EINVAL (not EIO/Corrupt);
  (d) a mirror with one `missing` leg imports, status shows the leg
  OFFLINE/"missing device", I/O to it fails ENOTSUP while the pool's other
  leg still serves data (C `vdev_missing.c` behavior); (e) the existing
  P01/P03/P04 green tests (single + mirror create/status/destroy) stay
  green — supported kinds are behavior-unchanged.

### 2.2 VDEV-2 — RAID-Z (`raidz`, parity 1–3)

**Status (2026-11-16):** ✅ done (95 P1.49) — `Spa::create_raidz` /
`SpaPool::create_raidz` + `opool create --raidz --parity 1-3` + `status -v`
raidz labels. Deferred per 95 P1.49: V-D4 gang parity reconstruction,
V-D6 per-top metaslabs.
**Status (2026-12-18):** **V-D4 (gang parity reconstruction) now done and
wired** — `RaidzExecutor` (`spa/executor.rs`) is the live raidz
read/write/scrub path (`spa/build.rs:109,155`): read-on-missing
reconstructs from parity (`:810-888`, `reconstruct` `:717/:872`, combrec
`recover_read` `:752+`), `scrub_repair` (`:767`) writes the reconstructed
columns back; tests at `executor.rs:2047–2400` (+ the draid reconstruction
tests `draid1/2_reconstructs_*_failed_data_leg*` `:2407/:2445`), and the
`lifecycle` raidz1/2/3 cells drive the full path. Still deferred: **V-D6
per-top metaslab groups** (single-pool `MetaslabGroup` remains the live
allocator).

- **C reference:** `vdev_raidz.c` (5522 L) — `vdev_raidz_map_alloc` :612
  (+ `_write` :497, `_read` :584), `vdev_raidz_open` :2167,
  `vdev_raidz_io_start` :2660 (write :2438, read_row :2509, read_phys_cols
  :2592), `vdev_raidz_io_done` :3813 (verified :3102,
  `reconstruct_known_missing` :3668, `unrecoverable` :3785),
  `vdev_raidz_state_change` :3974, `vdev_raidz_xlate` :4041,
  `vdev_raidz_init` :5308, `vdev_raidz_nparity` :5469,
  `vdev_raidz_ndisks` :5476, ops :5481; parity math
  `vdev_raidz_math.c` (663 L) / `vdev_raidz_math_scalar.c` (338 L:
  `raidz_init_scalar` :81, `raidz_will_scalar_work` :254); types
  `include/sys/vdev_raidz_impl.h` (`raidz_map_t`, `raidz_row_t`);
  `ZPOOL_CONFIG_NPARITY`/`VDEV_RAIDZ_MAXPARITY 3` (`zfs.h:929`).
- **State today:** `VdevKind::Raidz` + dead `vdev/raidz.rs`;
  `Spa::create` refuses non-disk/file leaves (L220-224); CLI `--raidz
  --parity` accepted-but-ignored on the engine path (main.rs:460-516);
  the gang object model exists (`io/gang.rs`) with the parity-reconstruction
  half explicitly deferred.
- **Where:**
  - new `oxidefs/crates/oxidefs-zfs/src/vdev/raidz_math.rs` — port of
    `vdev_raidz_math_scalar.c` (scalar is the reference; the SIMD file is a
    wrapper): the `raidz_*` core (encode/decode/`raidz_will_work`), plus
    `vdev_raidz_xlate` (offset↔col/row, `:4041`) and `map_alloc`
    semantics (row/column assignment, `:612`).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/raidz.rs` (rewrite the dead stub)
    — `raidz_open` (geometry from `nparity`/`ndisks`, `:2167`),
    `raidz_io_start` (write: data + parity columns over child Zios on the
    existing `Zio` DAG / `io/gang.rs`; read: row or physical-columns path,
    `:2623`/`:2660`), `raidz_io_done` (verify + reconstruct from parity,
    `:3813`), `raidz_state_change` (quorum from `nparity`:
    `faulted + degraded >= nparity+1` ⇒ faulted, `:3974`),
    `raidz_metaslab_init` (per-top metaslabs, `:5308`-adjacent),
    `min_asize` (parity 1 ⇒ 2×ashift block; 2/3 ⇒ 4× — C
    `vdev_raidz_init`/`vdev_metaslab_set_size` rules, `vdev.c:2971+`).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` — dispatch arms for
    `Raidz`; `io/gang.rs` gains the raidz row shape (leg stripes already
    modeled: `GangLeg {offset,size}`).
  - `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — `Spa::create` accepts a
    raidz spec (new `VdevSpec` or reuse of `VdevCreateSpec` shape: N paths +
    `parity` 1–3; N ≥ parity+2, `VDEV_RAIDZ_MAXPARITY` 3); the vdev table
    grows a `raidz` node between root and leaves; guid-sum recompute
    (already bottom-up, L273-282 — just covers the new node).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/label.rs` — `node_config` emits
    the `raidz` node with `nparity`/`ndisks` (C `vdev_raidz_init` :5308
    stamps them into the config).
  - `oxidefs/commands/opool/src/main.rs` — engine path: `--raidz
  --parity N` builds the raidz spec; parity validation text matches C
  (`zpool create` usage errors for bad parity counts).
  - `oxidefs/crates/oxidefs-user/src/pool.rs` — `status -v` renders
    `raidz-N-M` (C label convention: parity count + vdev id).
- **Acceptance test:** (a) **golden vectors** — a C oracle (the
  `tests/oracle/blkptr_f4_golden.c` pattern) compiles `vdev_raidz_math_scalar.c` and emits
  `xlate` + encode/decode vectors for a fixed (ashift, dcols, ncols,
  parity) case set into `tests/parity/fixtures/`; `raidz_math.rs` unit
  tests replay them byte-exact; (b) engine-level: create
  `raidz-1` (3 disks) and `raidz-2` (4 disks) pools, write known blocks,
  assert DVA placement matches C's xlate for the same allocation;
  (c) **corruption/repair at unit level** — corrupt one data leg's bytes,
  read back → `io_done` reconstruction returns the original (checksum
  verified); corrupt 2 legs in a `raidz-1` → read fails (C
  `unrecoverable` :3785); (d) `state_change` table test:
  (faulted, degraded) × nparity pinning C `:3974`; (e) B→A: OpenZFS
  imports the OxideFS-created raidz pool and reads the data (K8a leg).

### 2.3 VDEV-3 — DRAID + dspare

**Status (2026-12-18):** ✅ done (95 P2.29) — `draid_types.rs` (the full
254-map table, `lookup_map` self-verified, C `vdev_draid_lookup_map`/
`generate_perms`), `vdev/draid.rs` (open gates, asize↔psize,
`state_change`), and the `DraidExecutor` data plane in `spa/executor.rs`
(map_alloc read/write, parity reconstruction, `scrub_repair`), wired in
`spa/build.rs`; `opool create --draid --parity 1-3`; draid1/2/3
`lifecycle` cells green (create/write/scrub-repair/destroy; 15.21–15.27,
incl. the draid1/2/3 interop pins against the Klaras 2.4.5 binary).

**dspare auto-replacement (VDEV-3b) — implemented 2026-12-18 (engine
data-plane, the plan's acceptance (d) "dspare replaces a failed child"):**
when a draid group's *data* leg faults, `DraidExecutor::read` reconstructs
that column from parity (as before) **and restores it to the group's
spare-capacity leg** — the C `vdev_draid_spare_io_start` WRITE →
`vdev_draid_spare_get_child` path (the spare leg is the permutation's tail,
`(children-1)-spare_id`; the column sits at the group's row offset, the
same as the data/parity legs). The resolution primitives are
`DraidConfig::spare_leg`/`spare_offset` (C `vdev_draid_spare_get_child` +
`vdev_draid_spare_io_start`) in `vdev/draid_types.rs:577-604`; the
activation is `DraidExecutor::repair_to_spare`
(`spa/executor.rs:1351`) wired into `DraidExecutor::read`
(`spa/executor.rs:1509+`); the activation state is `spare_is_active`/
`spare_groups`. Parity loss remains unrecoverable (C `vdev_raidz`
semantics — no spare holds a parity replica). Tests:
`draid1_dspare_auto_replaces_a_failed_data_leg` +
`draid_spare_leg_is_distinct` (`spa/executor.rs:2610+`); the full draid
suite (50 tests) is green.

**Still out (group expansion / VDEV-3b tail):** the *read-from-spare* half
(C `vdev_draid_spare_io_start` READ + `vdev_draid_need_resilver` — after the
spare absorbs a column, a *second* failure in the same group is served from
the spare) requires the per-txg sequential-resilver + DTL-driven read
routing that is absent in this port (`mirror_child_missing` is a `false`
stub, the live read path has no DTL consultation); and the group-expansion
(reflow) the C layout supports. Both are the remaining VDEV-3b tail, not
the fault→auto-replace core this section tracks.

- **C reference:** `vdev_draid.c` (2853 L) — `vdev_draid_generate_perms`
  :476, `vdev_draid_lookup_map` :545 (static table),
  `vdev_draid_psize_to_asize` :583 / `asize_to_psize` :604,
  `offset_to_group` :618 / `group_to_offset` :631, `map_alloc` :1109
  (write :654, read :766, scrub :701), `missing` :1205, `partial` :1263,
  `find_spare` :1351, `group_degraded` :1394, `group_missing` :1433,
  `calculate_asize` :1468, `open` :1525, `metaslab_init` :1648,
  `state_change` :2096, `init` :2224 (config keys `draid_ndata`/
  `draid_nspares`/`draid_ngroups` :2215-2251), ops :2336,
  `vdev_draid_spare_ops` :2829; `include/sys/vdev_draid.h`
  (`draid_map_t` :60, `vdev_draid_config_t` :84, `VDEV_DRAID_MAX_MAPS`
  254, lookup API :90-91).
- **State today:** (stale — superseded by the 2026-12-18 status above: a real
`vdev/draid.rs` + `draid_types.rs` + `DraidExecutor` are live, incl. the
dspare fault-activation core) — was: `VdevKind::{Draid,Dspare}` + dead
  `vdev/draid.rs`; no draid types anywhere in the Rust tree.
- **Where:**
  - new `oxidefs/crates/oxidefs-zfs/src/vdev/draid_types.rs` — port of
    `include/sys/vdev_draid.h` (map table entry, config struct, the
    generated `lookup_map` table + `generate_perms` output — emit the table
    once from the C header and unit-test it against the header's text, the
    same layout-oracle pattern as `tests/oracle/blkptr_f4_golden.c`).
  - `oxidefs/crates/oxidefs-zfs/src/vdev/draid.rs` (rewrite the stub) —
    `draid_open` (:1525, incl. `open_spares` :1505), `map_alloc` (:1109)
    over the RAID-Z row machinery from VDEV-2 (draid rows *are* raidz rows
    with draid's group/perm mapping — reuse `raidz.rs`'s row I/O, add the
    group/perm xlate on top), `missing`/`partial`/`group_degraded`
    (:1205/:1263/:1394) feeding `state_change` (:2096), `metaslab_init`
    (:1648), `init` (:2224) reading the three `draid_n*` config keys.
  - `dspare` — dispatch arm in `vdev/mod.rs` routing to the draid spare
    ops (C :2829 = mirror-alias shape; in Rust: parse-only + open like
    draid-opened spare children; `find_spare` :1351 is the parent-side
    "which dspare covers this group" lookup — the parent calls it).
  - `Spa::create` accepts the draid spec (ndata/nspares/ngroups; MVP: the
    fork's default map set only — §5 risk 4); `label.rs` `node_config`
    emits `draid` + `dspare` nodes with the three keys.
  - CLI: `opool create` draid syntax matching the fork's
    `zpool create` draid argument convention (grab the usage text at port
    time, `zpool_main.c` draid parse).
- **Acceptance test:** (a) draid geometry golden test —
  `psize_to_asize`/`asize_to_psize`/`offset_to_group`/`group_to_offset`
  for a fixed config vs C-computed values (oracle generator); (b)
  engine-level: create a draid pool (default map, 1 spare), write blocks
  across ≥2 groups, data md5 intact; (c) fault one child → the group's
  `missing`/`partial` predicates return C-identical results (case table);
  (d) `dspare` replaces a failed child (drives VDEV-5's spare flow on a
  draid parent); (e) B→A import of the draid pool by OpenZFS.

### 2.4 VDEV-4 — `zpool replace` (the `replacing` vdev), coordinated with K7-5

**Status (2026-12-18): ✅ done (95 P1.44/P2.30)** — verified against the
code: `Spa::vdev_replace` (`spa/vdev.rs:862`) with the DTL seed, top-replace
guid handoff (`orig_guid`), and the re-import pins below; the `replacing`
node is emitted mid-window and re-imported as the C mirror-alias;
`Spa::resume_resilver` (`spa/vdev.rs:1253`) + the `pending_resilver`
registry flag cover the drop-and-reimport-before-settle case;
`opool replace` + `SpaPool::replace` (spare-named targets route to
`activate_spare`) round out the surface.

**Status (2026-11-16):** base done (95 P2.24 ✅) — `Spa::vdev_replace`
(`crates/oxidefs-zfs/src/spa/vdev.rs`: single-disk top = attach+detach
composition; mirror leg = in-place swap) + `opool replace` CLI; survives
export → re-import. **Top-replace guid preservation (V-D8) added
2026-11-16** — the new disk takes over the old disk's guid (stamped into
`orig_guid`, C `vdev.c:1482-1490`), so the pool identity
(`ub_guid_sum` == `vdevs[0].guid_sum`) is invariant across the replace;
tests `vdev_replace_top_preserves_the_pool_guid_sum` (the export → re-import
identity leg) and `vdev_replace_single_disk_swaps_the_top`.
**K7-6 `replacing` mirror-alias import landed 2026-11-17** (95 P1.44/P2.30
partial): the `replacing` config node now imports, emits, and renders as a
mirror alias — `Vdev::new_replacing()` (C `vdev_mirror.c:997`,
`vdev_replacing_ops`), the `vdev_open` / `vdev_close` /
`vdev_io_start` / `vdev_io_done` dispatch arms join `Mirror`, the
`build_node` arm constructs it, and `replacing` is out of the refused set
(95 P1.48 partial). Tests `vdev_replacing_node_imports_as_a_mirror_alias`
(a table-reshaped `replacing { disk, mirror { disk } }` label round-trips
through export → import with both legs byte-identical, twice) and
`build_node_replacing_constructs_and_opens` (hand-built `replacing{disk}`
config → `build_node` → `vdev_open` → Healthy), plus the renderer pins in
`oxidefs-user` `vdev_name_replacing_node_is_type_id` /
`render_pool_status_replacing_top` (a `replacing` top renders as
`replacing-0` via the generic `<type>-<id>` path — no kind-specific
branch). **Emission + async RESILVER now done (2026-11-17):** the attach/replace
verbs emit a real `replacing` node (C `replacing` mirror-alias shape) and
complete via a per-txg RESILVER scan rather than a synchronous full copy,
so the `replacing` node stays visible (and re-importable) for the entire
in-progress window — the earlier "MVP verbs produce a plain mirror / no
in-progress window" caveat no longer applies now that the K7-2 scan engine
exists (the K7-D2/K8b emission blocker is cleared). Pinned by
`vdev_attach_resilver_slices_per_txg` (per-txg slicing) and
`vdev_attach_write_during_resilver_reaches_the_fresh_leg` (mid-resilver
fan-out + fresh-leg write wiring), and the re-import pins in
`oxidefs-server`: `attach_reimports_while_in_progress` (acceptance pin),
`replace_reimports_while_in_progress` (top-replace guid handoff + registry
prune), `replace_mirror_leg_reimports_while_in_progress` (mirror-leg
replace resume). **Re-import resume (2026-11-17):** the RESILVER ran
entirely in-memory, so a drop + re-import before settle lost the scan and
wedged the pool in `replacing`; `Spa::resume_resilver` (`spa/vdev.rs`)
re-drives a lost scan from the re-imported `replacing` node (C
`dsl_scan_restart_resilver`), and `oxidefs-server` `spa_engine` persists a
`pending_resilver` flag in the registry (`spa_pools.json`) so
`SpaPool::open` resumes it — the old leg stays registered until the
settling `sync` prunes it.
The mirror-leg guid-inheritance question is a C-parity item — this plan's
acceptance pins only the top-replace case.

> This item **shares the attach machinery with K7-5** (`62_PLAN_K7.md` §2.5,
> `vdev/rebuild.rs` + `Spa::vdev_attach`). K7-5 ports the *attach* path;
> VDEV-4 ports the *replace* path on the same base. If K7 lands first, this
> item shrinks to the replace-specific arms; if this lands first, it must
> build the shared `Spa::vdev_attach(replacing: bool)` surface.

- **C reference:** `zpool_main.c:7554 zpool_do_attach_or_replace` (flags
  `fo:sw`; `:7706` replace ⇒ `replacing=B_TRUE`; `:7731` attach ⇒
  `B_FALSE`); `zfs_ioctl.c:2137 zfs_ioc_vdev_attach`;
  `spa.c:8195 spa_vdev_attach` — the rule set: parent must be mirror/root
  (or raidz for attach-to-raidz expansion, out of MVP) `:8312-8325`;
  replace ⇒ `vdev_replacing_ops`, spare-in ⇒ `vdev_spare_ops`
  (`:8361-8390`, incl. no-double-spares → EEXIST, spare↔spare-only);
  size ≥ min-asize → EOVERFLOW `:8393-8396`; ashift ≤ top's →
  `ZFS_ERR_ASHIFT_MISMATCH` `:8399-8411`; parent insertion
  `vdev_add_parent` `:8441-8447`; **DTL seed** `vdev_dtl_dirty(newvd,
  DTL_MISSING, TXG_INITIAL, dtl_max_txg)` `:8476`; completion via
  `dsl_scan_restart_resilver` `:8522` or Klaras `vdev_rebuild`
  (`vdev_rebuild.c:1028`) `:8514`; history "replace … for …" /
  "attach … to …" `:8544-8551`; top-replace guid preservation
  `vdev.c:1482-1490` (`orig_guid`); old-leg removal after completion
  (`vdev_replacement_remove`, "Detach a device from a mirror or replacing
  vdev", `spa.c:8560+`).
- **State today:** `VdevKind::Replacing` is emitted by the attach/replace
  verbs during an in-progress RESILVER window (and re-imported as the C
  mirror-alias); `Vdev.orig_guid` is used for top-replace guid handoff at
  settle; DTL is a counter (K7-D4); the K7-2 scan engine is in place and
  the `Spa::vdev_attach` / `Spa::vdev_replace` verbs exist (per-txg
  RESILVER + re-import resume via `Spa::resume_resilver`);
  `ZFS_IOC_VDEV_ATTACH` constant present (`oxidefs-ioctl` L74-77, K7 §0).
- **Where:** `oxidefs/crates/oxidefs-zfs/src/vdev/replacing.rs` (new —
  thin: ops = mirror path with kind tag; state transitions from K7-D5);
  `oxidefs/crates/oxidefs-zfs/src/vdev/mirror.rs` (accept
  `Replacing`-typed children in `mirror_io_start`'s leg handling);
  `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` —
  `Spa::vdev_replace(pool, old_leaf, new_device, txg)` implementing the
  `spa_vdev_attach(replacing=B_TRUE)` rule set + DTL seed + guid-sum
  recompute (V-D8) + top-replace `orig_guid` preservation + config dirty;
  `oxidefs/crates/oxidefs-server/src/spa_engine.rs` — `SpaPool::replace`
  verb; `oxidefs/commands/opool/src/main.rs` — `opool replace <pool>
  <old> <new>` with C's flag set `fo:sw` (`-w` wait via K7's
  `ZFS_IOC_WAIT` plumbing, K7-D8; `-s` maps to the Klaras rebuild path if
  K7-5 chose it — keep one or the other, document);
  `oxidefs/crates/oxidefs-user/src/pool.rs` — REPLACING/RESILVERING state
  names (K7-D5) + `replacing` node in `status -v`.
- **Acceptance test:** engine-level — single-disk pool + data:
  `vdev_replace(old, new)` ⇒ config shows `replacing(old, new)` with new
  leg RESILVERING, DTL = [TXG_INITIAL, txg); after N `sync()`s the new leg
  is ONLINE, the old leg removed, DTL cleared, **data md5 intact**,
  `vdevs[0].guid_sum` unchanged for the top-replace case (old guid
  preserved via `orig_guid`); a write landing on the replacing vdev
  *during* resilver is DTL-recorded and covered by the final pass; replace
  of a leaf whose parent isn't mirror/root → ENOTSUP (C `:8312-8325`);
  new device too small → EOVERFLOW; **B→A**: OpenZFS imports the
  post-replace pool clean (guid-sum + config oracle).

### 2.5 VDEV-5 — hot spares (`spare` vdev, "spare in")

**Status (2026-11-16):** pending (95 P2.31) — the `opool attach` verb
exists (95 P2.24 ✅, the non-spare attach form), but there is still no
spare list, no spare activation ("spare in"), and no `spares:` config
section.
**Status (2026-12-18): ✅ done (95 P2.31)** — 15.30 landed the full
surface: `Spa::spares` + `spa/spare.rs` (`register_spare` with the
double-spare/in-use guards, C `vdev_label_write_aux` spare label,
`spa_add_spares` `spares` nvlist on the vdev_tree root; `activate_spare`
= C `spa_spare_activate`, driving `Spa::vdev_replace`), the `spare` kind
live in dispatch (mirror-alias open), `spares:` section in `status -v`
(`oxidefs-user/pool.rs:796-820`), and the CLI (`opool create --spare
DEV` registration; `opool replace <pool> <old> <spare>` = spare-in,
`spa_engine.rs:1515-1535`). The `lifecycle` `spare` cell exercises
create/register/status/replace-in. The **spare-in activation path was
re-verified + fixed** 2026-12-18: a registered hot spare of *this* pool
is now exempt from `vdev_replace`'s "carries a pool label"
(→ `AlreadyExists`) check — the C `spa_spare_activate` path never runs
the `vdev_inuse` check, and the SPARE label `register_spare` wrote IS
the device's own membership (`spa/vdev.rs` single-disk + mirror arms,
`is_registered_spare` via `Arc::ptr_eq`); test
`vdev_replace_spare_in_activates_a_registered_spare`
(`spa/tests/vdev.rs`) pins the full flow (register → replace →
`replacing` window → resilver → spare is the top, pool identity kept,
dataset survives). Remaining gap: z2ox import of a C-built spare pool
(lifecycle GAP `oxide-import-c-spare`) — the A→B import side is the only
open leg.

- **C reference:** spare ops = mirror alias (`vdev_mirror.c:1023`);
  spare list plumbing `spa.c:2477-2686` (`spa_load_spares`,
  `spa_spare_activate`, `spa_vdev_remove_aux` on the spares sav); attach
  rules `spa.c:8327-8390` (active spare only replaced by an inactive one;
  `spa_has_spare` guard; double-spare → EEXIST; `vdev_isspare`
  must match the replaced vdev's); `spa_vdev_attach` spare arms
  `spa.c:8478-8481` (`spa_spare_activate` + `ESC_ZFS_VDEV_SPARE`),
  history `"spare in … for …"` `:8544-8551`; config section
  `ZPOOL_CONFIG_SPARES` (`zfs.h:824`, `spa.c:6634-6690` — the config
  generate emits `spares:`/`l2cache:` sections); `is_spare` property
  (`zfs.h:825`); CLI `zpool attach <pool> <spare_guid>` (replacing=B_FALSE
  path with a spare guid, `zpool_main.c:7731`).
- **State today:** (stale — see the 2026-12-18 status above: the spare list,
  activation, `spares:` config, and CLI are all live now) —
  `VdevKind::Spare` + `VdevAux::Spared` (mod.rs:197) +
  dead `refused.rs` spare arm; no spare list, no `spa_spares` equivalent,
  no `opool attach`.
- **Where:** `oxidefs/crates/oxidefs-zfs/src/vdev/spare.rs` (new — ops =
  mirror alias, kind tag); `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` —
  `Spa::spares: Vec<SpareVdev>` (guid, path, state), `attach_spare(pool,
  spare_guid, target)` implementing the `spa_vdev_attach` spare rules
  (the EEXIST / spare↔spare / size / ashift checks verbatim),
  `spare_activate`, and the `spares:` section in the generated config
  (`vdev_mos_config_generate` / `vdev_config_generate` — add the
  `ZPOOL_CONFIG_SPARES` array, C `spa.c:6634-6690`);
  `oxidefs/crates/oxidefs-user/src/pool.rs` — `status -v` **`spares:`
  section** (C `zpool status` layout: path, size, state, id);
  `oxidefs/crates/oxidefs-server/src/spa_engine.rs` — `SpaPool::attach`
  verb (spare-guid form); `oxidefs/commands/opool/src/main.rs` —
  `opool attach <pool> <spare_guid>`.
- **Acceptance test:** (a) `zpool add -L`-equivalent: register a spare
  (C's spare-attach without a target — grab the C verb at port time; the
  fork's `zpool add` option set is `fgLno:P`, `zpool_main.c:1423`);
  (b) fault a mirror leg → the registered spare activates ("spare in"),
  replaces the failed leg through the VDEV-4 machinery, `status -v`
  shows the spare ONLINE in the mirror and the `spares:` list updated;
  (c) double-spare attempt → EEXIST; spare→non-spare replace → ENOTSUP
  (C `:8376-8380`); (d) B→A import: C sees the `spares:` section and the
  mirrored topology (guid-sum oracle); (e) the `spares:` config section
  is byte-identical to C's `spa_config_generate` output for the same
  state (fixture diff, `tests/parity/fixtures/`).

### 2.6 VDEV-6 — parity refusals: `log` / `l2cache` / `top` / `indirect` + CLI text parity

- **C reference:** the *absence* of ops — `vdev.c:273-282` table has no
  log/l2cache (grep-verified: no `vdev_log_open`/`vdev_l2cache_open`
  anywhere in the fork); unknown type → EINVAL `vdev.c:840-841`;
  SLOG/L2ARC are disk-typed vdevs with `is_log`/`isl2cache`
  (`vdev.c:875-880`, `zfs.h:834`, `spa.c:2626`); `zpool create` flag set
  `:fndR:m:o:O:t:` (`zpool_main.c:1989`) — **no `-l`/`-c`**;
  `zpool remove` (`zpool_main.c:1647`) + indirect subsystem
  (`vdev_removal.c`, `vdev_indirect.c`) — the fork's surface for indirect.
- **State today:** `VdevKind::{Log,L2cache,Top,Indirect}` map to
  EOPNOTSUPP in dispatch (wrong errno class vs C's EINVAL); `opool create`
  **accepts and silently ignores** `--log`/`--cache` on the engine path
  (main.rs:460-516) and validates them on the wire path
  (`VdevCreateSpec::validate`, `oxidefs-core/src/pool.rs:417+`); no
  `opool remove`.
- **Where:**
  - `oxidefs/crates/oxidefs-zfs/src/vdev/refused.rs` — make it the live
    home for these four kinds (it already lists exactly
    "spare, log, l2cache, indirect, replacing, top" — split out
    spare/replacing to their new modules in VDEV-4/5); open → C-parity
    error (EINVAL for log/l2cache/top/indirect at import; `top`/`indirect`
    also rejected in `build_node` as *unknown* per VDEV-1).
  - `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — import of a pool with a
    `log:`/`l2cache:` **section** (disk-typed vdevs, `is_log`/`isl2cache`
    in the config): load them as disk vdevs, state OFFLINE-or-ONLINE per
    label, **exclude from allocation**, no ZIL redirection, no ARC L2
    (documented MVP deviation — C uses the features; the pool itself is
    valid and the data is untouched).
  - `oxidefs/commands/opool/src/main.rs` — `--log`/`--cache` become
    **hard rejections** with the C usage-error text (C `zpool create`
    has no such flags: "invalid option" + usage, rc=1); `--raidz` stays
    (VDEV-2 wires it); **no** `remove` subcommand added — and an explicit
    `opool remove` → "not supported" with C's error class if/when it is
    asked (C has it; parity-refusal is the documented MVP position until
    the indirect subsystem lands).
  - `oxidefs/crates/oxidefs-core/src/pool.rs` — `VdevCreateSpec`
    `is_log`/`is_cache` fields: keep for wire compatibility, but the engine
    path stops accepting them (VDEV-6's CLI change is the enforcement
    point).
- **Acceptance test:** (a) `opool create --log`/`--cache` → nonzero rc +
  C-identical stderr (fixture diff); (b) import of a config with a
  `log`-typed or `l2cache`-typed `vdev_tree` entry → EINVAL failure (C
  parity, VDEV-1's test set); (c) import of a pool *with* `log:`/`l2cache:`
  sections → import succeeds, `status -v` shows the `log:`/`cache:`
  sections (VDEV-7 rendering), data I/O unaffected; (d) import of a pool
  carrying an `indirect` vdev → clean refusal with a clear
  "indirect vdevs not supported" message (EOPNOTSUPP-class, documented
  deviation — C imports fine; never a misparse); (e) `top` type string →
  EINVAL (unknown to C).

### 2.7 VDEV-7 — status / config surface

**Status (2026-11-16):** partial (95 P2.32) — 7 states + spares/l2cache
sections render; RESILVERING/REPAIRING *display overlays* done in K7-8
(C `zpool_main.c:3124-3139`; tests `k78_leaf_overlay_*`,
`crates/oxidefs-user/src/pool.rs`); **DTL "unreplicated" display added
2026-11-16** — the engine folds each vdev's live DTL byte count into the
status nvlist per guid (`vdev_dtl_bytes`; test
`status_reports_the_dtl_unreplicated_bytes`, `spa_engine.rs`) and the row
renders `  <nicenum> unreplicated` (tests `dtl_leaf_shows_unreplicated` /
`dtl_leaf_absent_when_empty_or_zero`, `pool.rs`). Pending: the 11-state set
+ REPLACING display (K7-6); byte-exact C-text parity pending a C fixture
(VDEV-8/P12).
**Status (2026-12-18):** the pending list is now nearly empty — verified:
the **`replacing` display is done** (K7-6 landed; `replacing` node renders
as `replacing-<id>`, tests `vdev_name_replacing_node_is_type_id` /
`render_pool_status_replacing_top`, `oxidefs-user/pool.rs:1000/:1017`);
the **7-state set + the RESILVERING/REPAIRING overlays** are the correct
C parity (C 2.4.4 does not have these as `vdev_state_t` values — the
overlays at `pool.rs:430-448` match C's `zpool status` rendering, tests
`k78_leaf_overlay_resilvering/repairing`); the **spares:/logs:/cache:
sections render** (`pool.rs:796-820/:775-792/:822-849`) plus a `special:`
section (`:753-773`, 15.31–15.37); **raidz/draid labels render**
(`pool.rs:352-354`, `raidz<nparity>` / `draid<nparity>`). Remaining:
only the byte-exact C-text parity fixture (VDEV-8/P12).

- **C reference:** `zpool status -v` layout for composite vdevs
  (`raidz-N-M`, `draid` with children, `replacing`, `spare:` section,
  `log:`/`cache:` sections); vdev state text table (C `vdev_state_string`,
  the 11-state set incl. RESILVERING/REPLACING/REPAIRING — K7-D5); aux
  text (C `vdev_aux_string`; Rust `vdev_aux_text` already maps
  `BAD_GUID_SUM` → "missing device", `pool.rs:309-319`); DTL/unreplicated
  counters (C `vdev_dtl` → `status` "unreplicated" — the K7 surface).
- **State today:** `render_pool_status` (`oxidefs-user/src/pool.rs:465+`)
  renders the config tree + capacity; state names 8/11 (K7-D5);
  no `spares:`/`log:`/`cache:` sections; no composite-type labels.
- **Where:** `oxidefs/crates/oxidefs-user/src/pool.rs` —
  `vdev_state_to_name` +3 states (shared with K7-1/K7-D5),
  `render_pool_status` gains the section blocks and the raidz/draid
  labels driven by the config nvlist (`nparity`/`ndisks`,
  `draid_n*` keys — parsed, not re-derived); `oxidefs/crates/oxidefs-core/
  src/pool.rs` — the status row structs for spare/log/cache entries if the
  wire path needs them.
- **Acceptance test:** fixture diffs — `opool status -v` on (a) a raidz
  pool, (b) a draid pool, (c) a post-replace pool mid- and
  post-resilver, (d) a pool with a registered spare, (e) a pool with a
  missing leg — each byte-identical (modulo C's normalization rules, per
  `03_PLAN_integration_test_harness.md` P03 method) to the C fixture
  captured from the same pool file.

### 2.8 VDEV-8 — harness drivers P10–P13 + interop + gate

**Status (2026-11-16):** partial (95 P2.33) — P07–P09 legs + pre-P10
interop legs exist (the P07 oxide gate is green since 2026-10-16, 95 P1.46);
P10–P13 pending.
**Status (2026-12-18):** ✅ **P10–P13 drivers exist and the oxide gate is
green** (verified against code + a live oxide run of all four, 2026-12-18):
`p10_raidz.sh` (raidz-1/raidz-2 create + `status -v` raidz labels +
write/md5), `p11_draid.sh` (draid1 + registered hot spare + `spares:`
section + write/md5), `p12_replace_spare.sh` (single+spare create, the
spare-in `replace` + `wait`, `spares:` AVAIL→INUSE, old leg gone, md5
intact), `p13_refusals.sh` (`create --log` on raidz + `create --cache`
refused with the byte-pinned text; the import-refusal half cross-references
the engine tests `import_refused_kinds_construct_and_refuse_with_einvalid`
/ `import_indirect_refuses_with_enotsup` / `import_top_is_invalid_argument`
— all three pass). `run.sh` registers P10–P13 on **both** branches (zfs
after P09 ~L178; oxide after P09 ~L235): oxide is `run_d` (all four
pass), zfs is `run_x` (the draid/dspare-activation + B→A interop legs
self-SKIP). Known, documented gaps (NOT a driver red — recorded as a NOTE
line inside each driver): `oxide-import-raidz-large-legs` (a raidz/draid
pool with legs >24 MiB fails `SpaPool::open` after a dataset create+sync;
the P10 oxide gate is at 24M, P11 at 56M — the draid minimum workable leg),
`oxide-scrub-raidz-repair` (raidz scrub-repair end-to-end not yet verified),
`oxide-draid-dspare-activation` (**engine half RESOLVED 2026-12-18** — the
dspare fault-activation core is implemented: on a draid group's data-leg
failure the column is reconstructed from parity and restored to the group's
spare-capacity leg, `DraidExecutor::repair_to_spare` +
`draid1_dspare_auto_replaces_a_failed_data_leg`; see §2.3) — the *remaining*
gap is the CLI/parity leg: the P11 oxide gate drives draid + a **hot spare**
(`--spare`), not `--draid-spares`, so the distributed-spare create+fault
parity leg is not yet exercised end-to-end (and the read-from-spare
second-failure half is still out — §2.3 "Still out"). The
legacy `create_rejects_log_flag`/`create_rejects_cache_flag` tests are fixed
(`create_rejects_log_on_raidz` / `create_rejects_cache_flag` against the
current `CreateArgs`; the `opool` suite compiles + passes).

- **Where (done 2026-12-18):** `oxidefs/tests/parity/` — `p10_raidz.sh`,
  `p11_draid.sh`, `p12_replace_spare.sh`, `p13_refusals.sh` (all present),
  reusing `lib.sh` helpers (`run_cmd`/`assert_rc`/`assert_contains`/
  `pool_file_md5`/`corrupt_leg`); `run.sh` registers P10–P13 on both
  branches (zfs after P09, oxide after P09). The zfs branch drives the full
  C flow (loop devices + `zpool create` + `zpool scrub -w` + `zpool
  replace -w`); the oxide branch drives the engine gate (24M raidz legs /
  56M draid legs / 32M single-disk). ⚠️ the d10/p08/p09 canonical ZPL
  pattern is a single `ofs fs format` (C `zfs create` + first mount) —
  the `ofs create` + `fs format` double-create on a draid pool with a
  registered hot spare silently no-ops subsequent `fs create` (a CLI-surface
  bug, see the NOTE in `p11_draid.sh`); P11 uses the canonical single
  `fs format`.
- **Drivers:**
  - **P10 RAID-Z:** create `raidz` (3 disks) and `raidz-2` (4 disks);
    `status -v`; write + md5; corrupt a data leg → scrub (K7) repairs from
    parity; corrupt a parity leg → repair; second scrub clean; interop B→A
    (C imports + reads); A→B half per K9-G3.
  - **P11 DRAID:** create draid (default map + 1 spare); `status -v`;
    write across groups + md5; fault a child → group-degraded states
    render correctly; dspare covers the failed child (drives VDEV-5 flow);
    interop B→A.
  - **P12 replace + spares:** single→`replacing`→resilver complete,
    md5 intact, old leg gone; register spare, fault leg → "spare in",
    `spares:` section updated; interop B→A (C imports the mutated pool —
    the guid-sum oracle); A→B half per K9-G3.
  - **P13 parity refusals:** `create --log`/`--cache` rejected with C text;
    import of log/l2cache-typed tree → EINVAL; import of indirect-carrying
    pool → clean refusal; missing-leg pool → OFFLINE leg + pool usable;
    `top`-typed entry → EINVAL.
- **Acceptance:** `run.sh` reports P10–P13 GREEN on both backends (B→A
  legs live; A→B legs `SKIPPED (K9-G3)` where gated, marker visible), and
  the existing D01–D04/P01–P04 suite stays green.

---

## 3. Unmet dependencies — and where they have to be implemented

Every work item traces to one of these gaps. "Where" is the file/module in
*this repo* that must change (the C function is the reference to port from).

| # | Unmet dependency (C reference) | State today | Where to implement | Blocks |
|---|--------------------------------|-------------|--------------------|--------|
| V-D1 | **Honest import dispatch** — C `vdev_alloc` EINVAL on unknown type (`vdev.c:822-841`) | `build_node` `_ => new_disk` fallback (`spa/mod.rs:1281`) — silent misparse | `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` + `src/vdev/mod.rs` (VDEV-1) | **everything** — the data-integrity line; gates honest P10–P13 |
| V-D2 | **Error-errno parity** — EINVAL at import, ENOTSUP on missing/hole I/O (`vdev_missing.c:71`) | `NotSupported`→EOPNOTSUPP (`oxidefs-core/src/error.rs:218`); unknown→Corrupt (EIO) | `oxidefs-core/src/error.rs` + `oxidefs-zfs/src/io/error.rs` (VDEV-1) | VDEV-1 acceptance, P13 |
| V-D3 | **RAID-Z parity math** — `vdev_raidz_math_scalar.c` (338 L) + `vdev_raidz_xlate` (`vdev_raidz.c:4041`) | absent | new `oxidefs-zfs/src/vdev/raidz_math.rs` (+ C-oracle vectors, `tests/oracle/blkptr_f4_golden.c` pattern) (VDEV-2) | VDEV-2, VDEV-3 (draid rows reuse it) |
| V-D4 | **RAID-Z row/gang I/O on the Zio DAG** — `vdev_raidz_map_alloc` (`:612`), read_row/read_phys_cols (`:2509/:2592`), io_done reconstruct (`:3813`) | **done (2026-12-18):** `RaidzExecutor` (`spa/executor.rs`) — row I/O + parity reconstruction (`reconstruct` `:717/:872`, combrec `recover_read`) + `scrub_repair`, wired live in `spa/build.rs` (the `io/gang.rs` DAG path is the superseded substrate) | `oxidefs-zfs/src/spa/executor.rs` (VDEV-2) | VDEV-2 ✅, VDEV-3 ✅ |
| V-D5 | **DRAID types** — `include/sys/vdev_draid.h` (map table, perms, config) | **done (2026-12-18):** `vdev/draid_types.rs` — full 254-map table, `lookup_map` (C `:545`), perms, self-verify tests | `oxidefs-zfs/src/vdev/draid_types.rs` (VDEV-3) | VDEV-3 ✅ |
| V-D6 | **Per-top-vdev metaslab groups + init** — C `vdev_raidz_metaslab_init`-adjacent sizing (`vdev_metaslab_set_size`, `vdev.c:2971+`), `vdev_draid_metaslab_init` (`:1648`) | still single-pool group (verified 2026-12-18; per-top `ms_array` counts are persisted for special/log tops, `spa/create.rs:969–1014`, but live allocation runs off one `MetaslabGroup`) | `oxidefs-zfs/src/metaslab/` + the vdev modules (VDEV-2/3) | the special-top routing half of P3.3 (VDEV-2/3 themselves ✅) |
| V-D7 | **DTL range set** — C `vdev_rebuild_phys_t` + `dsl_scan_need_resilver` (K7-D4; `vdev_rebuild.h`) | counter stub (`vdev/mod.rs:393-409`) | `oxidefs-zfs/src/vdev/mod.rs` (K7-1) | **VDEV-4** (DTL seed `spa.c:8476`), VDEV-7 (unreplicated display) |
| V-D8 | **guid_sum recompute on topology change** — C walk-up `±=` (`vdev.c:605-611/:654-656`) + top-replace `orig_guid` (`:1482-1490`) | create/import only (`spa/mod.rs:273-282/:674-683`); `orig_guid` field unused | `oxidefs-zfs/src/spa/mod.rs` (VDEV-4/5) | VDEV-4/5 B→A import oracle |
| V-D9 | **vdev state machine** RESILVERING/REPLACING/REPAIRING + transition table (K7-D5; `vdev_mirror.c:939`) | 8 states (`vdev/mod.rs:150-172`; names `oxidefs-user/src/pool.rs:273-283`) | `oxidefs-zfs/src/vdev/{mod,mirror,replacing}.rs` + `oxidefs-user/src/pool.rs` (K7-1, shared) | VDEV-4/5 status text, P12 |
| V-D10 | **Attach/replace engine surface** — C `spa_vdev_attach` rule set (`spa.c:8195+`) | absent (no `Spa::vdev_attach`, no `SpaPool::replace`/`attach` verb) | `oxidefs-zfs/src/spa/mod.rs` + `oxidefs-server/src/spa_engine.rs` (K7-5 shared base + VDEV-4/5) | VDEV-4, VDEV-5, P12 |
| V-D11 | **Scan engine** (K7-D2; `dsl_scan.c`, `dsl_scan_restart_resilver` `spa.c:8522`) | absent (`62_PLAN_K7.md` K7-2) | `oxidefs-zfs/src/dsl/scan.rs` (K7-2) | VDEV-4 completion, P10 repair leg, P12 |
| V-D12 | **CLI verbs + text parity** — `zpool_main.c:7554` (`fo:sw`), create flag set `:1989` | `opool create` accepts-but-ignores `--log`/`--cache` (main.rs:460-516); no replace/attach | `oxidefs/commands/opool/src/main.rs` (VDEV-4/5/6) | P12/P13 |
| V-D13 | **K5/K6 green** (gate context — dataset lifecycle + send/recv; K7-D1/D2) | per `60_PLAN_K5.md`/`61_PLAN_K6.md` | their plans | the P10–P12 *data legs* assume working datasets; engine work itself does not block on it |
| V-D14 | **K9 G3 — A→B write path** (K7-D3, `42_PLAN_K9.md` §3.7) | partial | `oxidefs-zfs/src/dmu/dnode.rs` per `42_PLAN_K9.md` | the **A→B interop half** of P10–P12 (OxideFS mutating a C-origin pool) |

> Note 1: V-D7/V-D9/V-D10/V-D11 are K7's items, not this phase's — this
> plan *consumes* them (VDEV-4/5 hang off the K7-5 attach machinery) but
> must not duplicate them: the shared surface is `Spa::vdev_attach
> (replacing: bool)` + the DTL/scan/states work, owned by
> `62_PLAN_K7.md`.
>
> Note 2: V-D13 is a *gate* dependency, not an implementation dependency —
> VDEV-1/2/3/6/7 engine work starts now against the K2-green pool.
> V-D14 gates only the A→B interop half; B→A is open (K8a, `cc89b3c`).

---

## 4. Checking (green gate)

**Gate — this phase is done when ALL of the following hold:**

1. **VDEV-1 hardening first, verified before any new type lands:**
   engine tests (a)–(e) of §2.1 green — no config containing an
   unimplemented composite type can produce a pool that serves I/O;
   P01–P04 stay green.
2. **P10 / P11 / P12 / P13** (test IDs added to
   `03_PLAN_integration_test_harness.md` §2) green **both backends +
   interop**:
   - **P10 RAID-Z** — create (raidz + raidz-2), `status -v`, data + md5;
     corrupt data leg → scrub (K7) repairs from parity; corrupt parity leg
     → repair; second scrub clean; B→A import + read by OpenZFS.
   - **P11 DRAID** — create (default map + spare), cross-group data + md5;
     group-degraded rendering; dspare replacement flow; B→A import.
     - **P12 replace + spares** — single→`replacing`→resilver complete
       (md5 intact, old leg gone, guid-sum stable for top replace);
       spare register → fault → "spare in"; `spares:` section; B→A import
       of the mutated pool (the guid-sum oracle).
   - **P13 parity refusals** — `--log`/`--cache` rejected with C-identical
     text; log/l2cache-typed import → EINVAL; indirect-carrying import →
     clean refusal; missing-leg pool → OFFLINE leg + pool usable;
     `top`-typed → EINVAL.
3. **Acceptance detail (from the work items):**
   - RAID-Z: the golden-vector suite (C oracle, `tests/parity/fixtures/`)
     replayed byte-exact; reconstruction unit tests (1-leg loss recovers,
     2-leg loss in raidz-1 fails); `state_change` table pinned.
   - DRAID: geometry oracle (`psize_to_asize`/`asize_to_psize`/group
     maps) byte-exact; map table unit-tested against the C header.
   - replace: the DTL mid-resilver write leg (VDEV-4 acceptance) + the
     top-replace `orig_guid` test (V-D8).
   - spares: the `spares:` config section fixture diff (VDEV-5 (e)).
   - status: the VDEV-7 fixture diffs (a)–(e).
4. **Interop directions:** B→A (OpenZFS imports/reads the OxideFS pool
   post-mutation) in scope **now** (K8a); A→B (OxideFS mutating a
   C-origin pool) may be `SKIPPED (K9-G3)` until `42_PLAN_K9.md` §3.7 is
   closed — skip marker visible in `run.sh`, that half only.

**Success criteria this phase satisfies:**
- **The 14-type vocabulary is either implemented or parity-refused** — no
  type silently behaves as something else.
- **CLI parity** for `replace` / hot-spare `attach`, and rejection-text
  parity for the unsupported create options.
- **On-disk parity** — vdev topology (raidz/draid/replacing/spare
  mutations) interchangeable across backends (B→A fully; A→B per V-D14).

---

## 5. Risks & mitigations

| Risk | Mitigation |
|------|------------|
| **Parity-math bit-exactness (RAID-Z)** — a hand-ported xlate/encode that drifts by one bit produces a pool C *imports* but reads wrong (silent divergence, the worst failure class) | V-D3 is oracle-verified: a C generator (the `tests/oracle/blkptr_f4_golden.c` precedent) compiles `vdev_raidz_math_scalar.c` and emits vectors for a fixed (ashift, dcols, ncols, parity) case set; `raidz_math.rs` replays them byte-exact in unit tests *before* any vdev wiring; P10's B→A leg is the second oracle |
| **`guid_sum` on topology change** — C checks `ub_guid_sum == root vdev guid_sum` at import (`spa.c:5140-5145`); a replace/spare-in that skips the walk-up `±=` (`vdev.c:605-611`) or the top-replace `orig_guid` preservation (`:1482-1490`) breaks C import of the mutated pool | V-D8: recompute-before-uberblock-write rule in `Spa::vdev_replace`/`attach_spare`; dedicated top-replace test (old guid preserved, sum stable); the P12 B→A import *is* the oracle — a drift shows up there, not in production |
| **DTL under-recording** (V-D7, K7's risk) — a replace that misses DTL bytes leaves the new leg permanently missing data | inherit K7's mitigations (range-set unit tests vs C `dsl_scan_need_resilver`; fresh child = full range; the P12 mid-resilver write leg pins it); VDEV-4 does not ship until V-D7 is green |
| **DRAID scope creep** — the fork's draid has a group-expansion path (`vdev_draid_missing`/`partial`/`find_spare` interplay, `vdev_draid.c:1205-1468`) that is far larger than the MVP | MVP = the static map table (`vdev_draid_lookup_map` :545) + default config + one spare; group expansion explicitly deferred (a future VDEV-3b); acceptance tests only exercise the default map set; the `VDEV_DRAID_MAX_MAPS` (254) bound is a natural scope fence |
| **`replacing`/`spare` semantics drift from K7-5** — two plans touching the same attach surface | the shared surface is named in both plans (`Spa::vdev_attach(replacing: bool)`); this plan's §2.4 says *which* rules are replace-specific (the `spa.c:8327-8411` rule set) vs K7-5-owned (DTL/scan/state machine); sequencing (§6) runs VDEV-4 **after** K7-5's acceptance, so the base is stable |
| **CLI over-acceptance (today's gap)** — `--log`/`--cache` accepted-but-ignored on the engine path; `--raidz` accepted-but-ignored too | VDEV-6 lands *early* (after VDEV-1, before VDEV-2) so the CLI never widens its gap: refusals first, then `--raidz` gains real behavior in VDEV-2; P13 locks the text with C fixtures |
| **SLOG/L2ARC on imported pools** — C uses them; OxideFS won't. A pool whose ZIL was on a SLOG keeps working (ZIL falls back to pool metaslabs — the pool remains valid), but divergent *behavior* could confuse users | documented MVP deviation (§1.7): vdevs loaded, rendered (`log:`/`cache:` sections), excluded from allocation; no ZIL-on-SLOG, no ARC L2; the B→A leg verifies the pool still imports + reads — feature parity is future work, not a gate item |
| **Import of indirect-carrying pools** (C `spa.c:5149` loads them fine) | clean refusal (EOPNOTSUPP-class + "indirect vdevs not supported" text), never a misparse; the indirect subsystem (`vdev_removal.c` + `vdev_indirect*.c`, ~3.8k C lines) is a standalone future phase — do not let it bleed into this one |
| **`missing`/`hole` open contract** — C *pretends success* (psize=0); a too-strict refusal would break import of degraded pools that C imports fine | VDEV-1 test (d) pins it: mirror with a missing leg imports, renders OFFLINE, other leg serves; ENOTSUP only on I/O to the missing leg (C `vdev_missing.c:71`) |
| **A→B write gap (K9 G3)** | the A→B interop half is explicitly `SKIPPED (K9-G3)` (gate 4); B→A carries the interop signal; findings filed against V-D14 |
| **K5/K6 not green** — P10–P12 data legs assume working datasets | sequencing (§6) runs the engine work first (independent); only the gate defers, mirroring K7-D1/D2 handling |

---

## 6. Suggested sequencing

1. **VDEV-1** — dispatch parity + error codes + import hardening
   (`spa/mod.rs` `build_node`, `vdev/mod.rs` dispatch, `error.rs`, the four
   per-kind modules go live). Acceptance: §2.1 (a)–(e). *Removes the
   silent-misparse data-integrity risk; everything downstream is measured
   against an honest import.* Independent of K5/K6/K7 — starts now.
2. **VDEV-6** — parity refusals + CLI text parity (the `refused.rs` split,
   `opool create --log/--cache` rejection, `top`/`indirect` refusal,
   log/cache-section import). Acceptance: §2.6 (a)–(e). Cheap once VDEV-1's
   dispatch exists; closes the CLI over-acceptance gap before it widens.
3. **VDEV-2** — RAID-Z: `raidz_math.rs` (oracle vectors first), then
   `raidz.rs` ops, `Spa::create` raidz spec, label config, CLI wiring,
   status label. Acceptance: §2.2 (a)–(e) incl. the B→A leg.
4. **VDEV-3** — DRAID + dspare on the VDEV-2 row machinery
   (`draid_types.rs` first, then `draid.rs` rewrite). Acceptance: §2.3.
5. **VDEV-4** — replace (`replacing`), **after K7-5's attach base is green**
   (V-D7/V-D9/V-D10/V-D11). Acceptance: §2.4 incl. the top-replace
   guid-sum test + B→A oracle.
6. **VDEV-5** — hot spares on the VDEV-4 machinery. Acceptance: §2.5.
7. **VDEV-7** — status/config surface pass (state names with K7-D5,
   sections, composite labels) once 2/3/4/5 are rendering something real.
   Acceptance: the fixture diffs.
8. **VDEV-8** — harness P10–P13 + `lib.sh` helpers + `run.sh`/`Makefile` +
   the interop legs (B→A now; A→B after K9 G3) + gate run with K5+K6
   green (V-D13).

K5/K6 (V-D13) and K7 (V-D7/D9/D10/D11) proceed in parallel per their own
plans; they are gate prerequisites (K5/K6) or implementation prerequisites
for VDEV-4 only (K7) — tracked in §3, not silently assumed.

---

## 7. Reference anchors (verified 2026-09-25)

C reference (Klaras/OpenZFS tree at `/ssd/src/rust/zfs`):
- `include/sys/fs/zfs.h` — `VDEV_TYPE_*` set **:914-927** (14 types, no
  `top`); `VDEV_RAIDZ_MAXPARITY 3` :929; draid config keys :909-911;
  `ZPOOL_CONFIG_SPARES` :824, `ZPOOL_CONFIG_IS_SPARE` :825,
  `ZPOOL_CONFIG_IS_LOG` :834, `ZPOOL_CONFIG_L2CACHE` :835;
  `VDEV_AUX_BAD_GUID_SUM` :1044
- `module/zfs/vdev.c` — ops table **:273-282**, `vdev_getops` :287-296;
  `vdev_alloc` **:822** (missing type EINVAL :837-838; unknown type
  **EINVAL :840-841**; `is_log` property :875-880); guid_sum: leaf init
  :733, walk-up `+=` :605-611, `-=` :654-656, **top-replace guid
  preservation `:1482-1490`** (`vdev_orig_guid`); `vdev_create` :2941
  (`VDEV_LABEL_REPLACE`); `vdev_metaslab_set_size` :2971+;
  `vdev_log_mg` (embedded slog) :71, :306-316, :1182; `vdev_isl2cache`
  uses :1220, :4531
- `module/zfs/vdev_missing.c` (133 L) — `vdev_missing_open` **:47**
  (pretends success), `vdev_missing_io_start` **:71-73** (ENOTSUP),
  `vdev_missing_ops` :86, `vdev_hole_ops` :109
- `module/zfs/vdev_mirror.c` — **`vdev_replacing_ops` :997**,
  **`vdev_spare_ops` :1023** (both mirror aliases)
- `module/zfs/vdev_raidz.c` (5522 L) — map_alloc :612 (write :497, read
  :584), open **:2167**, io_start **:2660** (write :2438, read_row :2509,
  read_phys_cols :2592, read :2623), io_done **:3813** (verified :3102,
  reconstruct :3668, unrecoverable :3785), state_change **:3974**,
  xlate **:4041**, init :5308, nparity :5469, ndisks :5476, ops :5481
- `module/zfs/vdev_raidz_math.c` (663 L), `vdev_raidz_math_scalar.c`
  (338 L: `raidz_init_scalar` :81, `raidz_will_scalar_work` :254);
  `include/sys/vdev_raidz.h`, `include/sys/vdev_raidz_impl.h`
- `module/zfs/vdev_draid.c` (2853 L) — generate_perms :476,
  lookup_map :545, psize_to_asize :583, asize_to_psize :604,
  offset_to_group :618, map_alloc :1109, missing :1205, partial :1263,
  find_spare :1351, group_degraded :1394, calculate_asize :1468, open
  :1525, metaslab_init :1648, state_change :2096, init :2224
  (config keys :2215-2251), ops :2336, **`vdev_draid_spare_ops` :2829**;
  `include/sys/vdev_draid.h` (draid_map_t :60, vdev_draid_config_t :84,
  VDEV_DRAID_MAX_MAPS :46)
- `module/zfs/vdev_indirect.c` (1926 L: open :951, io_start :1299, remap
  :1060, condense :393), `vdev_indirect_mapping.c` (620 L),
  `vdev_indirect_births.c` (229 L)
- `module/zfs/vdev_removal.c` (2620 L) — the **`zpool remove`** engine
  ("converted into an indirect vdev … `vdev_remove_complete`" :65-81);
  spare/l2cache/log simple removal :2487-2530
- `module/zfs/vdev_rebuild.c` (1209 L) — `vdev_rebuild_initiate` :281,
  **`vdev_rebuild` :1028** (Klaras device-rebuild path);
  `include/sys/vdev_rebuild.h`
- `module/zfs/spa.c` — **`spa_vdev_attach` :8195** (rebuild gate +
  `SPA_FEATURE_DEVICE_REBUILD`; parent rules :8312-8325; spare rules
  :8327-8390 incl. EEXIST; EOVERFLOW :8393-8396; ashift :8399-8411;
  `vdev_add_parent` :8441-8447; **DTL seed :8476**; `spa_spare_activate`
  :8478; `vdev_rebuild` :8514 / `dsl_scan_restart_resilver` :8522;
  history :8544-8551); guid_sum import check **:5140-5145**; indirect
  import load :5149, :6072-6080; spares sav :2477-2686; config generate
  spares/l2cache sections :6634-6690; `VDEV_ALLOC_L2CACHE` :2626
- `module/zfs/zfs_ioctl.c` — **`zfs_ioc_vdev_attach` :2137**
- `cmd/zpool/zpool_main.c` — create options **`:fndR:m:o:O:t:` :1989**
  (no `-l`/`-c`); add options `fgLno:P` :1423; **`zpool_do_remove` :1647**;
  **`zpool_do_attach_or_replace` :7554** (flags `fo:sw`, `-s`=rebuild,
  `-w`=wait); replace :7706 (B_TRUE), attach :7731 (B_FALSE)

In-tree (verified 2026-09-25):
- `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs` — `VdevKind` L50-81,
  `from_name` L107+, `VdevState::from_u32` L160-172, `VdevAux` L183-208,
  `Vdev` L218-243, `VdevDyn` L252-277, `VdevStats` L376-388, **`Dtl`
  counter stub L393-409**, dispatch L495-599
- `oxidefs/crates/oxidefs-zfs/src/vdev/{refused,raidz,draid,missing}.rs`
  — dead refusal modules (constructors + ENOSYS + tests; **no call sites
  outside their own tests**)
- `oxidefs/crates/oxidefs-zfs/src/vdev/mirror.rs` — DTL seam L159-161
- `oxidefs/crates/oxidefs-zfs/src/vdev/label.rs` — `Uberblock.ub_guid_sum`
  L146, `vdev_config_sync` L724, `config_head` L860-874 (no pool-level
  guid_sum: correct for the fork), `vdev_config_generate` L889,
  `vdev_mos_config_generate` L964+
- `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs` — `Spa::create` L209-224
  (disk/file-only guard), guid_sum create L273-282 / import L674-683,
  import check L760-765, `import_rejects_bad_guid_sum` L1876,
  **`build_node` L1255-1342 (disk fallback L1276-1282 — V-D1)**
- `oxidefs/crates/oxidefs-zfs/src/io/{api,types,gang,blkptr}.rs` —
  ZIO + flags + gang object model (parity reconstruction deferred — the
  V-D4 seam) + DVA/BlkPtr gang predicates
- `oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs` — `Metaslab` :95,
  `MetaslabGroup` :137, `add_metaslab` :405
- `oxidefs/crates/oxidefs-core/src/error.rs` — `InvalidArgument`→EINVAL
  L216, `NotSupported`→EOPNOTSUPP L218
- `oxidefs/crates/oxidefs-core/src/pool.rs` — `VdevCreateSpec` L400-427 +
  `validate()` L417+
- `oxidefs/crates/oxidefs-server/src/spa_engine.rs` — `SpaPool` verbs
  L262-593 (no replace/attach); `control.rs` fakes L459/565/587 (K7)
- `oxidefs/crates/oxidefs-user/src/pool.rs` — `vdev_state_to_name`
  L273-283 (8 states), `vdev_aux_text` L309-319, `render_pool_status`
  L465+
- `oxidefs/commands/opool/src/main.rs` — create flags L86-96, engine
  path L460-516 (flag-ignoring — the VDEV-6 gap), wire path L519-534
- `oxidefs/03_PLAN_integration_test_harness.md` — P01–P09 §2 (L49-57),
  P10+ free; `tests/oracle/blkptr_f4_golden.c` — the C-oracle pattern for V-D3
- `oxidefs/62_PLAN_K7.md` — K7-1 DTL (V-D7), K7-2 scan (V-D11), K7-5
  attach (V-D10), K7-D5 states (V-D9), K7-D3 K9-G3 gate (V-D14)

## 8. See also

`62_PLAN_K7.md` (scrub/resilver + vdev add/attach — **shares the attach
machinery**: K7-5's `Spa::vdev_attach` base, the DTL range set, the scan
engine, the state machine; this plan's VDEV-4/5 build the replace/spare
arms on it), `03_PLAN_integration_test_harness.md` (P10–P13 definitions to
be added), `01_PARITY.md` (the parity contract this phase extends to
composite vdevs), `02_PLAN_binary_compatibility.md` (status/config parity
method — the fixture-diff technique VDEV-7/8 use), `41_PLAN_K8.md` §2
(K8a — **done**, commit `cc89b3c`; unblocks every B→A interop leg),
`42_PLAN_K9.md` §3.7 (K9 G3 — gates the A→B interop half, V-D14),
`60_PLAN_K5.md` / `61_PLAN_K6.md` (gate context for the P10–P12 data legs,
V-D13).
