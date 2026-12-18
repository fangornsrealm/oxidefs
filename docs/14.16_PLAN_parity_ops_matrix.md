# 99 — Operation-Level Parity: Verify Every OxideFS Operation Along the C Code Path

> Strategy change, 2026-10-18. After four separate defects were each
> discovered one C-side oops/hang at a time (freed-dnode zeroing, MOS `fill`,
> space-map V0 header, `smp_object`) — each failure costing a hang + VM
> reboot — we stop using stock C as an **exploration** tool. From now on the
> OpenZFS 2.4.4 source is the **executable spec**: for every operation we
> extract C's exact decisions along its code path, make the Rust code do
> exactly the same, verify on-disk byte parity against a golden C pool, and
> only then let C touch an OxideFS pool — as a crash-safe acceptance gate.

## STATUS (updated 2026-10-30)

- **Phase 0 (harness): ✅ DONE.** `parity_capture.py`, `diff_pool.py`,
  `matrix.sh` + crash-safe protocol, `hangmap.md`, 5 captures under `caps/`,
  diff tooling classifying DELTA/VOLATILE/ALLOCATION/MATCH. Verified decoder
  (`tests/parity/forensics/decode_mos.py`) matches this 2.4.4 build's on-disk
  format (128B 3-DVA blkptr, Klaras compress enum, vendor features).
- **Phase 1 (oracle extraction): in progress.** **O1 decision table ✅**
  (`tests/parity/ops/o1_zpool_create.md`) — C's O1 object-creation sequence
  pinned with `file:line`, and the 22 L1 DELTAs clustered D1–D8 with status.
  **O2 table ✅** (`tests/parity/ops/o2_zpool_import.md`, D1–D10, L3
  15/15); **O3 table ✅** (`tests/parity/ops/o3_status_get.md`, D1–D6, all
  three read cells byte-identical); **O4 table ✅ (Phase 1 + Phase 2 closure,
  2026-10-23)**
  (`tests/parity/ops/o4_zfs_create.md`, D1–D8, oracle + deltas pinned,
  D2/D3/D7 closed in `ea0d5c7c`, D6 accepted-MVP, D4 ALLOCATION class, **D5
  corrected to eager**); **O5 table ✅ (Phase 1 oracle + Phase 2 green bar
  PASS, 2026-10-23)**
  (`tests/parity/ops/o5_open_mount.md`, D1–D8; C open/data-objset path
  pinned, three prior mis-framings corrected, L5 green bar PASS,
  D6 CLOSED in `ea0d5c7c`, D7/D8 accepted-class, D3 refined to
  per-block/per-path (MOS LZ4 on both; data-objset C LZ4 / OX plain) —
  see O5 §status); **O6 table ✅ (Phase 1 oracle + Phase 2 green bar
  PASS, 2026-10-23)**
  (`tests/parity/ops/o6_read.md`, D1–D9: C read path pinned
  `file:line`, OX surface code-verified, D1/D3/D4/D5/D6/D8 parity,
  D2 salted-checksum open gap accepted, D7/D8 ✅ Phase 2 green bar PASS,
  D9 out of scope; **Phase 2 root cause fixed**: A→B data-objset import
  collapsed a *sparse* C dnode array — sparse leaves misregistered objects
  at the hole-filtered enumeration index (128→64, 256→96) instead of the
  true leaf index; `c_data_objset` now keeps the level-0 list dense,
  matching `c_root_superblock`; regression test added); **O7 table ✅ (Phase 1 oracle + Phase 2 green bar PASS, 2026-10-23)**
  (`tests/parity/ops/o7_write.md`, D1–D12: OX writes 3 file shapes → C
  import/stat/ls/cat all byte-identical, legacy 264 B znode bonus C-readable
  (layout-0), OX microZAP dirents C-readable, hole zero-fill OK, C atime COW
  (incl. the `zfs_sa_upgrade` root-dir COW) survived, OX re-reads the
  C-COW'd dnodes; D4 dir `dn_type` + `parent=0` + dirent type bits logged
  as benign format deltas, D11/D12 accepted-class); **O8 table ✅ (Phase 1 oracle + Phase 2 green bar PASS, 2026-10-23)**
  (`tests/parity/ops/o8_sync.md`, D1–D11: C `spa_sync` / `spa_sync_iterate_to_convergence`
  / `dsl_pool_sync(_done)` / `vdev_config_sync` sync+txg path pinned `file:line`, OX
  `Spa::sync` → `DslPool::sync` surface code-verified. D1 txg-advance no-regression /
  D2 max-txg import / D3 uberblock slot / D4 even→ub→odd / D5 convergence / D9
  data-before-identity / D10 `ub_rootbp`-only-on-clean = ✅ PARITY on code; D6 ZIL-clean
  ordering + D7 random-min-vdevs = accepted-class (99.06); D8 feature refcount = O12;
  **D11 post-sync C-reads-OX = ✅ green bar PASS** — the C→OX→C A→B round-trip: ring
  advanced 22→24 (not regressed), C re-import ONLINE / no-data-errors / dmesg clean,
  `cfile` (C) + `oxf` (OX) both byte-identical; benign space-accounting anomaly
  `o8pool USED=16.0E` logged (O12 domain)). **O9 table ✅** (`tests/parity/ops/o9_properties.md`,
  **O9 table ✅ CLOSED** (`tests/parity/ops/o9_properties.md`,
  D1–D5: L5 get-parity ✅ green bar PASS — 81/81 rows byte-identical, single delta the
  VALUE-column width (D1 RENDERING, 99.06); L2 set-on-OX ✅ FIXED 2026-10-26
  (Fix A′ front-unit reservation at A→B import + the props-ZAP persistence fix —
  `ofs set` on a C-imported pool rc=0, fresh-process read-back `off/local` green;
  the earlier 🔴 CRASH A→B do-not-blind-fix note is superseded, o9 §D2);
  D3 hidden/type-visible ✅ / D4 set/inherit ✅ L2 GREEN / D5 JSON ✅). **O10 table ✅ (Phase 1 +
  Phase 2, 2026-10-26)** (`tests/parity/ops/o10_destroy.md` — L4 bar ✅
  99.06-classified residuals; L2 ❌ CRITICAL pre-fix kernel PANIC + L3 ❌
  CRITICAL pre-fix on-disk corruption captured; D1 `-f` + D9 clone
  bookkeeping FIXED with regression tests; depth-3 `rsplit_once`→`split_once`
  fixed; L2/L3 re-verify post-reboot). **O11 table ✅ CLOSED
  (2026-10-29, `99.08_O11_destroy_hard_mimic.md` — Phase 3+4 done:
  refuse-never-corrupt gate + durable-root fix, space-map invariant test,
  M2 live PASS 19/0; 1286 suites green).** O12: write path (feature
  enablement) + decision table
  (`tests/parity/ops/o12_zpool_upgrade.md`) + the read-side L4 pin
  (`import_reads_every_feature_state_on_a_toggled_c_pool`) all CLOSED
  2026-11-15 (see §4 O12); only the L1/L2/L3 live-C byte bars remain open
  (Wedge discipline — a supervised C session is required).** O13:
  snapshot/clone/promote/destroy/rmorigin surface — the DSL surface was
  already implemented + L4-pinned; the missing **promote conflict check**
  (C `dsl_dataset_promote_check`'s EEXIST refusal) + the CLI message are
  closed in `promote_dataset` + `ofs promote`, and the decision table
  (`tests/parity/ops/o13_snapshots_clones.md`) + the L4 pin
  (`promote_refuses_when_the_clone_has_a_conflicting_snapshot`) are CLOSED
  2026-11-15; only the L1/L2/L3 live-C byte bars remain open (Wedge
  discipline).** O14:
  send/receive — full + incremental + `-t` resume send and full / `-F` /
  incremental / `-s` receive were already implemented + L4-pinned; the three
  genuine gaps (a `receive -F` silently destroying a destination's snapshots
  or clone-ness, and a snapshot-named target creating a bogus `@`-named
  dataset record — all refuse-never-corrupt violations) are closed in
  `Pool::receive` + `ofs receive`, the existing-target CLI text is corrected
  to C's two-line message, and the decision table
  (`tests/parity/ops/o14_send_receive.md`) + the three new L4 pins are CLOSED
  2026-11-15; only the L1/L2/L3 live-C byte bars remain open (Wedge
  discipline).** O15:
  scrub/scan — the repair engine + scan state machine + `opool scrub` CLI
  surface (start / `-w` wait / cancel / status / pause / resume + the
  `scan:` render) was already implemented + L4-pinned; the four genuine
  gaps (start-while-paused→C resumes, OX refused; cancel-when-finished→C
  refuses, OX silently succeeded; the busy/paused/cancel CLI texts not
  C-exact; pause-when-idle→C silent success, OX errored) are closed in
  `Spa::start_scan` / `Spa::cancel_scan` + `opool scrub`, and the decision
  table (`tests/parity/ops/o15_scrub_scan.md`) + the new L4 pins
  (`scrub_start_while_paused_resumes_the_scrub`,
  `scrub_cancel_when_not_running_is_refused`,
  `scrub_cancel_when_idle_reports_c_text`,
  `scrub_pause_when_idle_succeeds_silently`,
  `scrub_busy_text_matches_c`) are CLOSED 2026-11-15; accepted-class
  notes (in-memory scan state, the `-s`=status-vs-C-`-s`=stop
  flag-convention, the Klaras `-e`/`-C`/`-S`/`-E` flags); only the
  L1/L2/L3 live-C byte bars remain open (Wedge discipline).** O16:
  zvol — the volume data surface (the `Volume` create/open/read/write,
  the whole-`volsize` reservation) was already implemented + L4-pinned;
  the genuine CLI gaps (the pool-aware default `volblocksize` — C
  `default_volblocksize` over `spa_max_alloc`, the 16 KiB floor, **no
  clamp** — was OX-legacy 128 KiB; the create-time synthetic
  `refreservation` was never set on the CLI path; a `set volsize` did
  not track the synthetic resv nor roll back on ENOSPC; the ENOSPC
  wordings were non-C) are closed in
  `zvol::zvol_default_volblocksize` / `Spa::max_alloc` / `create.rs`
  (both branches, all-or-nothing) + `set.rs` (the
  `zfs_add_synthetic_resv` tracking + ENOSPC rollback) + the
  `NoSpaceLeft`→`out of space` `error_message` arm, and the decision
  table (`tests/parity/ops/o16_zvol.md`) + the 5 new CLI L4 pins
  (`create_volume_sizing_and_refresv`, `set_volsize_gates`,
  `set_volsize_grow_shrink_roundtrip`, `create_volume_enospc`,
  `set_volsize_enospc`) are CLOSED 2026-11-16; accepted-class notes
  (the identity `volsize_from_vdevs` RAID-Z/dRAID scaling, `ncopies ==
  1`, the `-s` noreserve flag, the block-device surface, the
  single-object on-disk model); only the L1/L2/L3 live-C byte bars
  remain open (Wedge discipline).**
  Feature + tunable inventories
  (§5/§6):
  standard feature ZAPs match **including the vendor entries**
  (`com.delphix:*`, `com.klarasystems:*` — `POOL_FEATURES` in
  `dsl/feature.rs`, written at O1 create with fresh-pool refcounts +
  enabled-txg + descriptions, pinned by
  `pool_table_matches_the_c_2_4_4_fresh_pool`); the *write* side (`zpool
  upgrade` / `zpool set feature@x=enabled` on-disk effects) is implemented
  (O12, 2026-11-15 — `DslPool::feature_enable` + the Spa/SpaPool/CLI/
  control-plane layers, §4 O12); the *read* side (import a C pool with each
  feature toggled) is L4-verified
  (`import_reads_every_feature_state_on_a_toggled_c_pool`, 2026-11-15) —
  its live-C bar is the O12 L3 gate.
- **Phase 2 (per-op green bars):** **O1 = structurally complete.**
  Closed (L1 + L4): D1 pool-dir extras, D2 per-vdev zaps, D3 LZ4 metadata,
  D4 3-DVA blkptr, D5 `$ORIGIN` snapshot + clone bookkeeping (zapified root
  ds type 196 + `NEXT_CLONES`/`DSL_CLONES` ZAPs + `dd_origin_obj`; L4 pins
  `parity_o1_d1_*`…`parity_o1_d5_*` in `dsl/pool.rs`). L1 re-diff 20 → 12 →
  11 → **7 DELTAs**; `selection.rootbp.comp` MATCH at 15; all four D5
  type-count rows MATCH; pool-dir **field set byte-identical** to C (15
  entries incl. `log_spacemap_zap`/`vdev_zap_map`/`txg_log_time:*`). D8
  (pool name) is a harness fix — **import syntax** is `-d <dir>` in this
  fork (not a positional image path; `matrix.sh` fixed). **O2 ✅ complete**
  (L3 15/15; D9 FEAT_DISABLED + D10 `mirror-<id>` rendering deltas closed;
  - **D4/D5 accepted leniencies pinned). **O3 ✅ complete** (all three read cells
  byte-identical on `ctest2`; D3 `zfs list AVAIL` closed to the slop-adjusted
  `dsl_get_available`, D4 `zfs list MOUNTPOINT` closed to the `"/"` default →
  `dsl_get_mountpoint`, D6 `zfs list` row order closed to
  `zfs_iter_children_v2` (head → snapshots → children, recursed) + the
  `$ORIGIN` import bug closed (derived from the `$ORIGIN` dir per
  `dsl_pool.c:288`, not the root's snapshot chain — the root row was being
  overwritten where origin dsobj == root dsobj); D5 `zfs get` dataset
  open-gap tracked as a follow-up op (**CLOSED in `ea0d5c7c`**, O4 Phase
  2). **O4 ✅ COMPLETE (Phase 2,
  2026-10-23)** (D2 `ds_creation_time` wall-clock, D3 fsid/guid
  independence, D7 L0 prop-default table [85-entry C-enum-order registry,
  Klara `on`/`on` defaults] closed in `ea0d5c7c`; D6 accepted for the MVP;
  D4 ALLOCATION class (99.06). Green bar 2026-10-23: L2 `o1_ox` + `o1_ds`
  PASS (C imports the OX pool, `zfs create ctest2/dtest` rc=0, dmesg
  clean), L4 workspace green, L5 `zfs get all` 81 rows / **70
  byte-identical** to the C golden (11 ALLOCATION/VOLATILE, 99.06);
  `matrix.sh` restore fixed to the fork's `zpool import -d <scan-dir>`
  syntax, control pool re-imported ONLINE).
  **O5 ✅ COMPLETE (Phase 2 green bar PASS, 2026-10-23)**: L5 — C
  `zpool import` the OX pool (rc=0, 115ms, no dmesg), `zfs list -r -t all`
  (root + dtest), `zfs get all` both (82/81 lines, matching the C golden),
  `zfs mount` both auto-mounted (master-node read OK); property set
  identical to the C golden outside the 99.06 ALLOCATION/VOLATILE classes
  (`creation`, `guid`, `objsetid`/`createtxg`, size counters). D1/D2
  PARITY byte-diffed on fresh cells (data-objset `objset_phys` + meta-
  dnode + object set + MASTER_NODE ZAP all match); D6 (O3 D5 dataset-get
  open-gap) CLOSED in `ea0d5c7c` (O4 Phase 2) — `ofs get all` works on
  root + child; new accepted-class residuals D7 (dataset-record
  `dn_type` 196-vs-16, fork zapify/`extensible_dataset` — both pools MIX
  the two encodings; `decode_mos.py` now recognizes both) and D8 (root
  `ds_referenced_bytes ≈ 2^64`, size accounting — C renders `referenced
  16.0E`, reads/mounts fine). C control pool restored ONLINE.
  **O6 Phase 1 ✅ (oracle extraction, 2026-10-23)** — C read path pinned
  (`zfs_vnops.c:329` → `dmu.c:1201/1268` → `zio.c:1818` → `arc.c:1466/
  1625` → `zap.c:490/879` → `sa.c:1486/1505`), OX surface mapped
  (`zfsfs/fs.rs:669`, `dmu/objset.rs:333`, `arc/mod.rs:740/1052`,
  `compress.rs:328`, `zap/`, `sa/core.rs:455`); D1–D9 clustered (D1
  pipeline order / D3 compression / D4 embedded / D5 mirror failover /
  D6 ZAP / D8 tail-rule = PARITY, D2 salted-checksum = accepted open
  gap, D7 SA + D8 EOF-read = Phase 2, D9 ZIL = O7/O8); the prior "OX
  cannot read C lz4" gap **narrowed** (proven on the fully-LZ4 C golden
  for all metadata in O2 L3) to user-data znode blocks + SA znode attrs.
  **O6 Phase 2 ✅ (green bar PASS, 2026-10-23)** — the narrow gap is now
  closed: all three znodes (lz4file / holefile / mixedfile) read
  byte-identical + D7/D8 surface matches the C golden. **Root cause:** the
  A→B data-objset import (`c_data_objset`) collapsed a *sparse* C dnode
  array — C frees a level-0 leaf without shifting the rest, but the import
  filtered out hole leaves and then registered objects at the
  hole-filtered *enumeration* index (`leaf 4 → 64`, `leaf 8 → 96`), so
  objects **128** and **256** were missing ("no such file or directory")
  while objects in the first two *contiguous* leaves (2, 34) read fine.
  Fix: keep the level-0 list **dense** (holes at their original index),
  matching the already-correct `c_root_superblock` MOS path; regression
  test `c_data_objset_registry_is_dense_over_sparse_leaves` pins it.
  **O7 Phase 1 ✅ (oracle extraction, 2026-10-23)** — C's znode read path
  for a legacy `DMU_OT_ZNODE` bonus pinned (`zfs_znode.c:59` → `sa.c:577/
  780/205` → `zfs_znode_os.c:1056/514` → `zfs_sa.c:306/48`), fork
  `znode_phys_t` offsets match OX `c_znode_bonus` exactly, `zn_gen ≠ 0`
  hard requirement satisfied (`Txg::MINIMUM = 1`), highest-risk new cells
  identified (dirent ZAP `fzap_lookup`, atime→`zfs_sa_upgrade` COW).
  **O7 Phase 2 ✅ (green bar PASS, 2026-10-23)** — OX pool + 3 files (lz4
  16 K plain / hole 128 K + 4 K tail / small 512 B regular-4K) → C import
  rc=0 ONLINE, `ls`/`stat`/`cat` all green, reads byte-identical, C atime
  COW in-place on the legacy znodes (root dir upgraded legacy→SA 168 B),
  OX re-reads the C-COW'd dnodes OK, dmesg clean; new benign deltas logged
  (files `parent=0` vs C's parent-zoid; dir `dn_type` 1 vs 20; dirent type
  bits `DT_UNKNOWN`). **O8 Phase 1 ✅ (oracle extraction, 2026-10-23)** — C's sync/txg
  path pinned (`spa.c:10838` `spa_sync` → `spa.c:10668` iterate-to-convergence →
  `dsl_pool.c:677/862` → `vdev_label.c:2040` config-sync + uberblock ring/slot/import),
  OX `Spa::sync` (`spa/mod.rs:1220`) → `DslPool::sync` (`dsl/pool.rs:6021`) convergence
  loop + `TxgManager` surface code-verified; the central question (regressing `txg-1`
  uberblock over a C-synced pool) resolved in OX's favor by construction (D1).
  **O8 Phase 2 ✅ (green bar PASS, 2026-10-23)** — the A→B C→OX→C cross-sync round-trip
  (C origin pool `o8pool` N=22 → OX import + write `oxf` → C re-import): ring max
  `ub_txg` 22→24 not regressed (D1), C re-import `rc=0` ONLINE / no-data-errors /
  dmesg clean (911→911), C selects OX's `ub_rootbp` (ub_txg 24), `cfile` (C-written) +
  `oxf` (OX-written) both byte-identical; benign space-accounting anomaly
  `o8pool USED=16.0E`/`AVAIL=0B` logged (O12 domain, no data impact).
  **O9 ✅ CLOSED (decision table + green bar, 2026-10-25; D2+D4 fixed
  2026-10-26)** — L5 get-parity surface ✅ green bar PASS (81/81 property rows
  byte-identical between C `zfs get all` and OX `ofs get all`; single delta the
  VALUE-column width, D1 RENDERING do-not-chase 99.06); L2 set-on-OX ✅ **FIXED
  (Fix A′)** — the pre-fix 🔴 CRASH A→B (`ofs set` on a C-imported pool panicked
  at `dmu/dnode.rs:124` in the `metaslab_array` body write during the full pool
  sync) was the **front unit**: C's decoded space map left unit 0 free, and
  OX's lowest-free-unit allocator handed asize 0 out as a live replica —
  offset 0 is OX's "no replica" sentinel, so the replica list was empty (debug
  panic; release would silently re-write the block as a hole — silent
  space-map corruption). Fix: reserve the front unit at A→B import
  (`c_root_superblock`, `dsl/pool/croot.rs`, guarded by `is_allocated(0)`) —
  the A→B half of the invariant `create_with_config` establishes on the B→A
  path; + the props-ZAP persistence fix same day (D4). Green: A→B `set`
  rc=0, fresh-process read-back `off/local`, txg advanced; B→A unchanged;
  1272 suites green at the time (1286 now). D3 hidden/type-visible ✅
  (81 = 85 − 2 hidden − 2 no-`FS`); D4 set/inherit ✅ L2 GREEN; D5 JSON ✅.
  Prior `mos_copies()==0` / "bonus-write-path" / in-place-branch narratives
  **disproved** (see `tests/parity/ops/o9_properties.md` §3 + §D2). **O10 ✅ (Phase 2,
  2026-10-26):** L4 space-reclamation bar PASS; L2 pre-fix kernel PANIC
  (the D9 root cause — pool-origin clone bookkeeping, now fixed +
  regression-tested), L3 pre-fix on-disk corruption (evidence kept);
  D1 `-f` fixed; depth-3 pool-name resolution fixed; 1273/1273 + 146/146
  + 123/123 suites green. **O11 ✅ CLOSED (2026-10-29,
  `99.08_O11_destroy_hard_mimic.md` — gate + durable-root fix, P3.2
  space-map invariant, P3.3 ledger §6, P4.1 M2 live PASS 19/0; 1286
  suites green).** O12: write path (feature enablement) + decision table +
  read-side L4 pin CLOSED 2026-11-15 (`DslPool::feature_enable` +
  Spa/SpaPool/CLI/control layers +
  `tests/parity/ops/o12_zpool_upgrade.md` +
  `import_reads_every_feature_state_on_a_toggled_c_pool`, §4 O12);
  L1/L2/L3 live-C bars open.** O13: the snapshot/clone/promote/destroy/
  rmorigin surface was already implemented + L4-pinned; the missing
  promote conflict check + the CLI message are closed (2026-11-15, §4
  O13), the decision table (`tests/parity/ops/o13_snapshots_clones.md`)
  + the L4 pin
  (`promote_refuses_when_the_clone_has_a_conflicting_snapshot`) are CLOSED
  2026-11-15; L1/L2/L3 live-C bars open.** O14: the send/receive surface
  (full/incremental/`-t` resume send; full/`-F`/incremental/`-s` receive) was
  already implemented + L4-pinned; the three genuine gaps (force-overwrite
  silently destroying a destination's snapshots or clone-ness, and a
  snapshot-named target creating a bogus `@`-named record) are closed in
  `Pool::receive` + `ofs receive`, the existing-target CLI text is corrected,
  the decision table (`tests/parity/ops/o14_send_receive.md`) + the three new
  L4 pins are CLOSED 2026-11-15; L1/L2/L3 live-C bars open.** O15: the
  scrub/scan surface (the repair engine + scan state machine + `opool
  scrub` CLI + the `scan:` render) was already implemented + L4-pinned; the
  four genuine gaps (start-while-paused→resume, cancel-finished→refuse,
  the C-exact busy/paused/cancel texts, pause-when-idle→silent) are closed
  in `Spa::start_scan` / `Spa::cancel_scan` + `opool scrub` (2026-11-15,
  §4 O15); the decision table
  (`tests/parity/ops/o15_scrub_scan.md`) + the new L4 pins
  (`scrub_start_while_paused_resumes_the_scrub`,
  `scrub_cancel_when_not_running_is_refused`,
  `scrub_cancel_when_idle_reports_c_text`,
  `scrub_pause_when_idle_succeeds_silently`,
  `scrub_busy_text_matches_c`) are CLOSED 2026-11-15; accepted-class
  notes (in-memory scan state, the flag-convention `-s`=status vs C
  `-s`=stop, the Klaras `-e`/`-C`/`-S`/`-E` flags); L1/L2/L3 live-C bars
  open.** O16: the volume data surface (the `Volume` create/open/read/write
  + the whole-`volsize` reservation) was already implemented + L4-pinned;
  the genuine CLI gaps (the pool-aware default `volblocksize` — C
  `default_volblocksize` over `spa_max_alloc`, 16 KiB floor, **no clamp** —
  was OX-legacy 128 KiB; the create-time synthetic `refreservation` was never
  set on the CLI path; a `set volsize` did not track the synthetic resv nor
  roll back on ENOSPC; the ENOSPC wordings were non-C) are closed in
  `zvol::zvol_default_volblocksize` / `Spa::max_alloc` / `create.rs` +
  `set.rs` + the `NoSpaceLeft`→`out of space` `error_message` arm
  (2026-11-16, §4 O16); the decision table
  (`tests/parity/ops/o16_zvol.md`) + the 5 new CLI L4 pins
  (`commands/ofs/tests/volumes.rs`) are CLOSED 2026-11-16; accepted-class
  notes (the identity `volsize_from_vdevs` RAID-Z/dRAID scaling,
  `ncopies == 1`, the `-s` noreserve flag, the block-device surface, the
  single-object on-disk model); L1/L2/L3 live-C bars open.**
  - **D6 (meta-dnode level growth / object count) + D7 (SPACE_MAP /
    metaslab_array) = ALLOCATION-DEPENDENT, not structural gaps** (see
    `99.06_D6_D7_allocation_dependent.md`). The 7 residual DELTAs reduce to
    one root: C's `zpool create` runs **4 txgs**, allocates + frees ~386
    objects across **3 metaslabs** (6 SMs); OX runs **1 txg**, **43
    objects**, **1 metaslab** (1 SM). Both agree on infrastructure
    (`metaslab_array.nslots=64`, pool-dir field set) and OX's dnode writer
    does promote levels — the level-1 meta-dnode is a *consequence* of the
    43-object count, not a writer defect. The diff tool itself classifies
    `object_count` as ALLOCATION; §D6 says "do not chase directly"; forcing
    C's exact (non-deterministic) object count + spread is high-risk with no
    structural gain. **Decision: O1 structurally complete; D6/D7 not
    re-chased.**
  - **L2 gate (C imports OX): import ✅ / create ✅ — `o1_ds` CLOSED
    (2026-10-21), O1 COMPLETE.** `zpool import -f -d <cell> ctest2`
    + `zpool status` **PASSES** (cell `o1_imp`, ONLINE, `errors: No known
    data errors`, dmesg clean; the type-196 root ds with the two
    `PER_DATASET` seed entries loads cleanly in C). The follow-on
    `zfs create ctest2/dtest` (cell `o1_ds`) **PASSES** (rc=0, `zfs list`
    shows `ctest2/dtest 24K`, dmesg clean; `results.tsv` 08:49:41Z). It had
    previously oopsed C (`txg_sync` NULL deref in `dbuf_write`, CR2=0x18,
    `dbuf.c:5411`) — root cause was an **OX on-disk defect, NOT a C-fork
    bug** (refc control proved `zfs create` works on a C-created pool):
    OX's sync-time "K4 hole-filling sweep" gave the pool's `$ORIGIN` head +
    origin-snap datasets a valid `ds_bp`, while C's own pools leave them
    **HOLE** (C obj 45/48 vs OX obj 18/19, `ds_bp_all.py`). C's `zfs create`
    copies the origin's `ds_bp` verbatim (`dsl_dataset.c:1226`); the valid
    bp made C open OX's data-objset MDN and hit the `dbuf_write` invariant
    (`parent->db_data_pending == NULL`), while a HOLE bp makes C allocate a
    fresh MDN (`dmu_objset.c:1074` reads only on `!BP_IS_HOLE`) — the
    working path. **Fix (OX only):** `pool.rs` `origin_datasets` (head +
    snap, rebuilt from durable records on open) exempts the two `$ORIGIN`
    datasets from the sweep; `wire_dataset_data_root` self-guards. L4:
    1248 green (+2 pins). Verified: fresh-pool decode ($ORIGIN HOLE, root ds
    `ds_bp` valid → `nl=6 np=3` C-valid core), L1 pre-C diff identical to
    the D5 baseline (7 known D6/D7 DELTAs, no regression). See `99.06` +
    `tests/parity/ops/INCIDENT_c_txg_sync_crash_2.md` +
    **`99.07_O1_ds_crash_handoff.md`** (full root-cause record +
    resolution).

- **Full-lifecycle parity suite: ✅ added (2026-10-30).**
  `tests/parity/lifecycle/` (`make parity-lifecycle`) + the Rust mirror
  `commands/ofs/tests/lifecycle_parity.rs`. For every vdev type
  (single/mirror/raidz1/2/3), two cells run the full op registry (create →
  dataset → mount → reproducible dir tree + files → rename file/dir →
  remove file/dir → chmod/utime → snapshot → clone → snapshot → destroy
  clone → destroy snap → umount → export, then per-type: single
  `attach`→mirror; mirror/raidz `corrupt`→`import`→`scrub`-rebuild→
  `add` same-layout) — one OxideFS-built, one live-OpenZFS-built — then
  assert **state parity** (tree / file size+md5 / snapshots / topology) and
  the **zfs→OxideFS interop read-back** (the green bar). The op registry is
  a single source of truth (`lifecycle_ops.sh`) mechanically cross-checked
  against the Rust `OP_STEPS` (24 ops) — a new op must be added to both.
  - **zfs→OxideFS interop: single-top ✅ GREEN; multi-top (after C
    `zpool add`) 🔴 GAP `oxide-import-multi-top-vdevs` (live evidence
    2026-10-30).** Single-top: C builds a plain-file-vdev pool; `opool
    import` rc=0, `ofs list --snaps` shows the dataset + surviving
    snapshot, `ofs fs read` returns the exact bytes, `opool export`
    rc=0, and C re-imports + reads the same content (the L3x bar).
    Loop-device pools are NOT the interop-compatible shape — use file
    vdevs. Multi-top: after `zpool add`, `opool import` fails `data
    corrupt or checksum mismatch` — the Rust import (`import_opts`)
    rebuilds the vdev tree from ONE leg's label (C's label holds only
    that leg's own top — `spa_config_generate`: `vd = vd->vdev_top`) and
    never merges the tops the way C's userland does
    (`zutil_import.c:get_configs` synthesizes the root over all tops
    before the kernel import), so a multi-top pool's on-disk
    `ub_guid_sum` (all tops) is unreachable — arithmetic verified
    exactly (pool_guid + Σ top guids == ub_guid_sum), the C side imports
    + reads the same images green (mirror-0 + mirror-1 ONLINE, data
    byte-exact), recorded as a GAP row (op pass stays PASS) until the live
    re-run clears it. **Rust-side fix in the working tree (2026-10-31,
    Rust-verified, live re-verify pending):** `import_opts` now does the
    `get_configs` multi-top merge (group the legs by `top_guid`, synthesize
    the root over all tops) and `vdev_config_generate` writes a per-top
    label per leg (C `spa_config_generate`, `vd != rvd`) so C can
    reconstruct an oxide multi-top pool; oxidefs-zfs 1290 / server 147 /
    core 238 / user 35 green, `no_std` clean; the row flips to PASS on the
    bounded `--dangerous-ox2z` re-run (see
    tests/parity/lifecycle/README.md).
  - **OxideFS→OpenZFS interop: 🔴 HAZARD (kernel wedge) + K8a — OFF by
    default.** `zpool import` of an oxide-built pool HUNG the kernel
    (D-state `zpool` procs in `dmu_objset_find`, ~12+ min, unkillable,
    requires reboot); an earlier probe variant imported ONLINE but the
    dataset was invisible (K8a). `--dangerous-ox2z` (`LC_OX2Z=1`) opts in:
    bounded, dmesg-guarded, image-poisoning; rows recorded WEDGE /
    EXPECTED-FAIL (flip to PASS when the gap closes).
    **MULTI-TOP ENXIO root cause — ✅ RESOLVED (2026-10-31, Rust + live
    verified):** `zpool import` of an oxide multi-top pool failed
    `BAD_GUID_SUM`→`ENXIO` (only `mirror-0`, “additional devices … cannot
    be determined”) — the cause was oxide's **MOS config object** (C's
    *trusted* config, `spa_ld_trusted_config`), which `vdev_add` never
    rewrote after `opool add` (still 1 top while labels + `ub_guid_sum`
    say 2). `Spa::vdev_add` now regenerates it over the full vdev table
    (`vdev_mos_config_generate` + `rewrite_mos_config`, mirroring C
    `spa_sync_nvlist`) and `node_config` bounds the per-vdev `vdev_zap_*`
    keys to the create-time layout. Live before→after (2026-10-31): before
    `state: UNAVAIL`/1 top → after `state: ONLINE`/`mirror-0`+`mirror-1`,
    matching the C-built `mtop` reference; `oxidefs-zfs` 1290 green.
    Config-level (import-list) bar GREEN; the full import was a **🔴 PANIC
    (2026-10-31)**: the bounded `zpool import ox2z` full run wedged the
    kernel — `zpool` D-state in `txg_wait_synced`, `txg_sync` kernel thread
    in **`spl_panic` inside `metaslab_sync`** (C invariant fire on oxide's
    multi-top metaslab state), unkillable, reboot-only. **Root-caused +
    FIXED (2026-10-31, Rust-verified; live re-verify pending):** two defects
    combined — **V1** oxide enabled `com.delphix:spacemap_histogram` but
    committed the 24-byte V0 bonus (`dsl/pool/sync.rs`), so C's
    `metaslab_set_fragmentation` (`metaslab.c:3172`) force-condensed the map;
    **V2** (the actual panic) oxide stamped the **same** `metaslab_array`
    object on **every** top, so both tops opened metaslabs over the same array
    at the same `ms_id` and `metaslab_condense`'s `vdev_ms_array[ms_id]`
    write-back (`metaslab.c:3995`) clobbered the other top's pointer →
    `metaslab_sync` VERIFY (`metaslab.c:4518`) → `spl_panic`. **Fix:** (1)
    `node_config` (`vdev/label.rs`) stamps the real metaslab surface only on
    the first top and emits added tops as C's non-allocating shape
    (`metaslab_array:0`/`metaslab_shift:0`/`nonallocating:1`, so C's
    `vdev_metaslab_init` early-returns, `vdev.c:1632`); (2) `sync.rs` commits
    the full 320-byte `space_map_phys_t` bonus (`phys.to_bytes()`, the form
    the enabled feature requires); (3) `spa/import.rs` reads the geometry /
    metaslab hints from the **data top** (the one with a non-zero
    `metaslab_array`) so oxide's own multi-top re-import still recovers the
    dataset. `oxidefs-zfs` 1290 / `opool` / `oxidefs-server` green; ox2z
    full-import live re-verify pending (the panic trigger — C's condense over
    the shared array — is eliminated by making the added tops non-allocating);
    direction stays OFF by default until the live re-run clears it.
    **STATE CHANGE (live, 2026-10-30, `--vdev=all --dangerous-ox2z`):** the
    WEDGE did not reproduce — all 5 oxide-built pools imported rc 0 with the
    dataset visible (no K8a), dmesg clean, no D-state residue; the failure
    moved to the content read-back (empty md5) — confounded: all 5 ox cells
    had already tripped `oxide-clone-destroy-broke-live-read`. **Confound
    RESOLVED (2026-10-30):** the clone-destroy gap is fixed (last-reference
    gate in `free_data_objset_blocks`), the ox cells now export with the live
    state intact (all 5 vdev types), and the ox2z rows are scorable — a clean
    `--dangerous-ox2z` full run is still pending; the direction stays OFF by
    default (the WEDGE/K8a hazard records stand).
  - **C `zpool destroy` on an oxide mirror pool: 🔴 PANIC (`ms_defer`) —
    root cause RESOLVED (2026-11-10); live re-verify pending.** C's bounded
    `zpool destroy lc_mirror_ox` panics in `metaslab.c` `ms_defer` —
    “segment (offset=600 size=a00) overlapping with existing one
    (offset=a00 size=400)”: a **physical double-allocation on top 1** — two
    MOS dnode-array blocks (`[0x600,0x1000)` ∩ `[0xa00,0xe00)`) both
    allocated on the added top. The scene pool
    (`tests/parity/lifecycle/results/work/lc_mirror_ox/`, gitignored) is
    **STALE** (pre-Option-B: its top 1 is an *allocating* top,
    `metaslab_array=257`, no `nonallocating`). The current OX code already
    implements Option B (added top = config-only / non-allocating: `vdev_add`
    sets `noalloc`, no `SpaSpace` group, `node_config` emits
    `metaslab_array:0`/`metaslab_shift:0`/`nonallocating:1`) — verified.
    **New gap found + fixed (2026-11-10):** the OX *re-import*
    (`c_root_superblock`) installed an all-free allocator group for every
    top with no `metaslab_array` — including the non-allocating one — so a
    re-imported pool could allocate on top 1 again (the stale-pool class).
    Fix: `TopSpaceImport.noalloc` (from the label's `nonallocating`),
    `c_root_superblock` installs **no** group / space-map surface for such
    tops (C `vdev_metaslab_init` early-returns, `vdev.c:1632`), primary
    picked by vdev id. Regression test:
    `spa::tests::vdev::vdev_add_top_is_config_only_and_stays_out_of_the_allocator`
    (allocator models top 0 only; no MOS / dataset DVA names top 1; no two
    reservations on top 0 overlap; invariant survives export → re-import —
    the test caught the import gap). `oxidefs-zfs` 1320 / 0.
    **Pending:** one bounded `sudo timeout 60 zpool destroy` on a **fresh**
    oxide mirror pool (reboot-only recovery — needs sign-off).
    **Forensics CLOSED (2026-11-10, corrected decoders, txg=42 ground truth):**
    the **sole confirmed** stale-pool defect is the **top-1
    double-allocation** (`array[1] [0x600,0x1000)` ∩ `array[5] [0xa00,0xe00)`,
    overlap 0x400 — the `ms_defer` panic; `array[5]` is the clobbered /
    unreadable one; every other top-1 span is non-overlapping). The former
    "corruption" suspects are **false positives**: obj 134 (ZAP) + 257
    (top-1 `metaslab_array`) are valid Delphix **embedded blocks** (`bit39`
    of `blk_prop`, `BPE_*` inline payload, re-verified at the correct
    offset), and every ditto triple — incl. all replica DVAs — decodes
    clean (fork `dva` layout: vdev bits **32-55**) and is **byte-identical
    on-device** (21/21 replicas compared; un-ganged). One real stale
    artifact class beyond the overlap: **7 objects (52/60/61/137/138/258/
    260) carry ditto replicas on the added top** (mixed-top triples; top-1
    spans inventoried in `zz_verify.py`; all non-overlapping) — the
    pre-Option-B "added top = allocating" behavior; C reads them fine, but
    it violates the current invariant (no DVA names top 1). Decoder fixes
    this round: the embedded bit must be read from `blk_prop` = blkptr+48
    (= dnode+112, NOT DVA0.word0 @ dnode+64) — `zz_arrmap` / `zz_replica` /
    `zz_rawdn` corrected; `scratch/zz1110/zz_verify.py` is the
    authoritative re-check (prop, ditto byte-identity, full top-1 DVA scan,
    overlap report).
  - **OxideFS gaps (recorded, not failures).** ✅ CLOSED (2026-11-15):
    `chmod`/`utime` verbs — `ofs fs chmod`/`ofs fs utime` over the engine
    `Zfs::setattr` surface (the lifecycle suite's `change_permissions` /
    `change_timestamps` oxide branches flipped from `gap` to real ops +
    asserts; `ofs fs stat` gained atime/mtime/ctime lines). Remaining:
    raidz scrub neither detects nor
    repairs a corrupted leg (mirror repair is green, p07); `opool add` on a
    raidz pool returns rc 0 but leaves the pool unopenable (mirror add is
    green, p08). ✅ RESOLVED (2026-10-30): `oxide-clone-destroy-broke-live-read`
    (the live-dataset read failure after `destroy_clone`) — root-caused to
    the **shared** data objset's dnode records (the C-view slots) + structural
    blocks being freed when a non-last reference was destroyed; fixed with the
    last-reference gate in `free_data_objset_blocks` (dsl/pool/destroy.rs,
    C objset-refcount semantics); the `lc_gap_set` guard in `lifecycle_ops.sh`
    remains as a regression tripwire. Safety: C calls are `timeout`-bounded + dmesg-guarded; a
    wedged/failed cell's image set is poisoned (never re-imported); NEVER
    `opool destroy` on formatted SPA datasets (metaslab-reclaim panic) —
    teardown = `rm -rf $OFS_ROOT`; the `l2gbar` control pool is never
    touched. See `tests/parity/lifecycle/README.md`.

## 1. Oracle (self-contained, in-repo)

`zfs-2.4.4/` — full OpenZFS 2.4.4 source (git-ignored), verified complete:

| Part | Path | Use |
|---|---|---|
| Kernel modules (137 `.c`) | `zfs-2.4.4/module/zfs/` | The authoritative code path for every op: `dsl_pool.c`, `dsl_dataset.c`, `dsl_destroy.c`, `dsl_dir.c`, `dsl_prop.c`, `dmu_objset.c`, `dmu.c`, `dnode.c`, `dnode_sync.c`, `dbuf.c`, `space_map.c`, `metaslab.c`, `vdev.c`, `vdev_file.c`, `vdev_label.c`, `spa.c`, `zfeature.c`, `zap_*.c`, `zil.c`, `zfs_log.c`, `zfs_sa.c`, `zfs_vnops.c`, `zfs_znode.c`, `arc.c` |
| Master on-disk header | `zfs-2.4.4/include/sys/fs/zfs.h` | Every struct/constant layout + `SPACE_MAP_SIZE_V0`, `DN_*`, blkptr fields |
| Kernel headers | `zfs-2.4.4/include/sys/` | `dsl_prop.h`, `sa.h`, `zap.h`, `space_map.h`, `vdev.h`, `dmu_objset.h` … |
| CLI-side logic | `zfs-2.4.4/lib/libzfs/`, `lib/libzpool/`, `lib/libzutil/` | `zpool create` option handling, import, mount, property defaults, feature defaults |
| CLIs | `zfs-2.4.4/cmd/zpool/`, `cmd/zfs/`, `cmd/zdb/` | Exact user-facing behavior (wire parity, P5) |
| Feature table | `zfs-2.4.4/lib/libzfs/zfeature_common.c` + `module/zfs/zfeature.c` | GUIDs, flags, default-enabled set |

Every decision pinned below must cite one of these as `file:line`. No
decision is "known" from memory — the line ref is the contract.

## 2. Parity contract — what "exactly the same" means

- **P1 — On-disk byte parity.** For an identical op sequence (same pool name,
  vdev config, sizes, ashift, props, features), the OX-written pool state is
  identical to the C-written state modulo a fixed volatile mask: pool/top/
  vdev GUIDs, `spa_boottime`, `hostid`, txg numbers and timestamps, block
  checksums, label sequence numbers. Everything else — object registry and
  **object ids in order**, dnode fields (incl. `dn_used`, `dn_bonuslen`,
  `dn_nlevels`, `dn_indblkshift`), blkptr fields (level/type/fill/lsize/
  psize/compression/DVA), space-map headers+entries, feature refcount ZAPs,
  bonuses, labels, superblocks — must match.
- **P2 — C can use OX state.** import, `zpool status/get`, `zfs list`,
  `zfs create/destroy`, mount, read, write, `zpool upgrade`, feature queries
  — all on OX pools, zero kernel anomalies (no oops/BUG/panic, no hang,
  clean dmesg).
- **P3 — OX can use C state.** OX opens C pools and reads/writes/destroys
  correctly: lz4/zstd-compressed blocks, embedded blocks, non-default
  `dnodesize`, every property, every feature state C can produce.
- **P4 — Decision parity.** Every C conditional branch (feature, pool size,
  tunable) has a Rust counterpart plus a unit test named after the decision
  (`parity_<op>_<decision>`); the decision table lives in-repo (below).
- **P5 — CLI wire parity.** `opool`/`ofs` output byte-parity vs `zpool`/
  `zfs` (extends `01_PARITY.md` from `status`/`list` to the full surface of
  ops we implement).

## 3. Verification layers (the harness)

Built once, used by every op — tools in `tests/parity/` (see
`tests/parity/README.md`), working data under `scratch/parity/`:

- **L0 — Decision table** (`tests/parity/ops/<op>.md`): per op,
  C entry → code-path chain → every branch (condition, C's choice,
  `file:line`) → Rust site → status (✅ pinned / ❌ open / n-a). The table
  is the unit of work for all other layers; a row may only flip to ✅ when
  an L4 test pins it.
- **L1 — Golden byte diff.**
  - `parity_capture.py <pool|image> <tag>`: quiesced-pool snapshot — 4
    labels (raw + parsed), superblock fields, MOS graph (objset_phys,
    meta-dnode, every dnode record incl. bonus, object ids in order),
    space-map objects (header form + body entries + histogram),
    `metaslab_array`, feature read/write/desc ZAPs, dataset records
    (bonuses + props), ZIL header+blocks, plus C-side views (`zpool get -p
    all`, `zfs get -p all`). Consolidates the existing scratch decoders
    (`dump_mos_raw.py`, `decode_sm.py`, `scan_cpool.py`, `dump_roots.py`).
  - `diff_pool.py <capA> <capB> --mask <rules>`: normalized structural diff,
    exit 0/1, report to `scratch/parity/diffs/<op>.diff`.
- **L2 — C-uses-OX acceptance gate** (`matrix.sh`): `timeout 30 sudo
  zfs/zpool <op>` on an OX pool + rc + dmesg scan. **Crash-safe protocol
  (mandatory):** fresh disposable image per cell; a pool that hung is
  *poisoned* — never re-imported, new image for the retry; after every cell
  grep dmesg `oops|BUG|NULL pointer|panic|dbuf_write|dnode_sync`; a hang
  (rc=124) or crash ⇒ reboot, record in `tests/parity/hangmap.md`, then
  bisect **Rust-side only** (L0–L1 vs golden C pools) until the op's
  decision table is fully ✅, and only then re-run the C gate.
- **L3 — OX-uses-C interop:** OX opens a C pool (control: `ctest2`,
  **never** the `ctest` pool); `opool status` / `ofs list` byte parity
  (P5); reads/writes verified against C's own on-disk state (P1 in reverse).
- **L4 — Unit pins (CI, no C, no reboot):** one Rust test per C decision,
  named `parity_<op>_<decision>`, asserting C's exact value/formula. This is
  the cheap fast loop; L2 is the expensive confirmation.

**Determinism rules** (so L1 diffs are meaningful): same pool name, vdev
file sizes, ashift, props, feature set on both sides; fresh `OFS_ROOT` for
every OX create; capture only at a quiesced state (post-sync, pre-export);
C and OX pools created with the same option strings.

## 4. Operation matrix

Priority tiers: **Core** (must be green before anything else is declared
done) and **Deferred** (after the core green bar).

### O1 `zpool create` — Core, first

- **C path:** `cmd/zpool` → `libzfs` (`zpool_create` in
  `lib/libzfs/libzfs_pool.c`) → `dsl_pool_create` (`module/zfs/dsl_pool.c`)
  + `spa_create` (`module/zfs/spa.c`) + `vdev_create`/`vdev_file_*`
  (`vdev_file.c`) + `vdev_metaslab_init` (`vdev.c`) + `space_map_alloc`
  (`space_map.c`) + `spa_label_write` (`vdev_label.c`) +
  `spa_feature_table_write` (`spa.c` / `zfeature.c`).
- **On-disk state defined:** labels ×4, superblock, `dp_*`/`ub_*`/`vp_*`
  fields, MOS object map (C's exact allocation order — OX currently claims
  `pool_dir=1 … root_ds=15 … sync_bpobj=27, root_dl_bpobj=28,
  head_dl_bpobj=29`; **verify against `dsl_pool_create` + `zdb -dddd` on a
  C pool**, not from memory), root + `$MOS` dataset records, feature
  read/write/desc ZAPs with **refcounts for the default-enabled set**,
  space-map objects, metaslab_array.
- **Size-dependent (pin each):** metaslab count/shift
  (`vdev_metaslab_init`: `newc = asize >> ms_shift; if (newc == 0) newc = 1`;
  `dp_ms_shift` default and cap rules); dnode-array block size and
  meta-dnode level growth (`dnode_sync.c`); file-vdev ashift default
  (`vdev_file.c`); label count/offsets per vdev class (`vdev_label.c`).
- **Features/tunables:** 2.4.4 default-enabled feature set (pin from
  `zfeature.c` + `libzfs_pool.c`); `zpool create -o` surface
  (version, `feature@*`, `metaslab_shift`, `ashift`, `logbias`); dataset
  property defaults (`dsl_prop.c`).
- **Rust:** `dsl/pool.rs` (`create_with_config`, `sync_space_maps`,
  `assemble_mos_root`), `spa/`, `feature.rs`, labels.
- **Layers:** L0 → L4 → L1 (64M/1G/4G geometries) → L2 (import + status) →
  L5 (`opool create` option handling).
- **Known deltas:** **Closed** — freed-dnode zeroing, MOS `fill` (root/leaf/
  interior), SM V0 header, `smp_object`, feature refcount ZAPs (for_read 25 /
  for_write 22 / descriptions 47 / enabled_txg 42 — all byte-match C).
  **Open (see `tests/parity/ops/o1_zpool_create.md`, clusters D1–D8):**
  D1 vendor pool-dir extras (`history`/`checksum_salt`/`txg_log_time:*`/
  `vdev_zap_map`/`log_spacemap_zap`), D2 per-vdev zaps in `config_nvlist`,
  D3 LZ4-compressed metadata blocks (`comp=15`, `asize<lsize`), D4 3-DVA
  blkptr (`SPA_DVAS_PER_BP=3`), D5 `$ORIGIN` + snapshot + `DSL_CLONES`/
  `NEXT_CLONES`; D6 meta-dnode level + object count (consequential), D7
  metaslab/SM count (partial), D8 pool-name (harness).

### O2 `zpool import` — Core

- **C path:** `spa_load_common` (`spa.c`) → label scan (`vdev_label.c`) →
  `spa_feature_table_read` → `vdev_metaslab_init` from labels →
  `space_map_open` (`space_map.c`) → MOS open via `dmu_objset_open`
  (`dmu_objset.c`) — **the exact path that oopsed**
  (`dnode_increase_indirection`).
- **Rust:** `open_impl`, `c_root_superblock`, `open_from_c_root`,
  `restore_mos_offsets`.
- **Layers:** L2 (C imports OX pools — the gate we keep failing), L3 (OX
  imports `ctest2` and uses it), L4 (txg selection, feature-support checks,
  version gating).
- **Status (2026-10-21):** decision table `tests/parity/ops/o2_zpool_import.md`
  (D1–D10). **L3 cell ✅ green** — `tests/parity/o2_cross_import.sh` 15/15
  (tryimport → refuse "pool is active, use -F" → `import -F` → `status`/`get`
  parity, byte-identical to `zpool status ctest2`). Two rendering deltas
  **closed**: **D9** FEAT_DISABLED block (engine now emits `feature_stats` —
  `DslPool::feature_stats` + `Spa::status`; C `spa_feature_stats_from_disk`
  `spa.c:6719`) and **D10** vdev naming `mirror-<id>` (`vdev_name` +
  `walk_import_rows`; C `zpool_vdev_name` `VDEV_NAME_TYPE_ID`
  `libzfs_pool.c:4531`). Residuals: **D4/D5** accepted leniencies (import
  feature/version gate — C `spa.c:4837`/`:4895`/`:5254` rejects; OX is
  lenient; inert for the 2.4.4 control, pinned). Tests: `oxidefs-zfs --lib`
  1252, `oxidefs-user` 35, `opool --bin opool` 36.

### O3 `zpool status` / `get` / `zfs list` — Core

- **C path:** `dsl_pool_space` (`dsl_pool.c`: used = MOS + datasets,
  available = size − used − reserved, `dsl_dir` breakdowns),
  `dsl_dataset_space`.
- **Rust:** `opool status`, `ofs list`, dir used-space seeding (already
  pinned in tests).
- **Layers:** L5 byte-exact output parity (extend `01_PARITY.md` to
  `status <ox-pool>`, `get -p all` both CLIs), L1 (bonus used-space fields —
  already partially pinned).
- **Status (2026-10-21):** decision table
  `tests/parity/ops/o3_status_get.md` (D1–D6). **All read cells ✅ green**
  on the C-imported pools `ctest2` + `d5probe`, each byte-identical to C
  (`opool status`, `opool get -p all`, and — new — `ofs list` on both pools,
  0-byte diff vs live `zfs list -r -t all`). D1 `zpool status` +
  D2 `zpool get -p all` inherited from O2 (D9/D10 closed there). Three real
  `zfs list` deltas **closed**: **D3 AVAIL** (was raw free / the write-gate
  `space_available()`; now the slop-adjusted `dsl_get_available` =
  `free − slop`, C `dsl_dataset.c:2656`/`dsl_pool.c:917`/`spa_misc.c:1968`;
  OX `DslPool::dataset_available` `dsl/pool.rs:6174` → `Spa::dataset_available`
  `spa/mod.rs:2888` → `dataset_rows` `spa_engine.rs:~1171`), **D4 MOUNTPOINT**
  (prop default `legacy` → `"/"`, C `zfs_prop.c:583` +
  `dsl_get_mountpoint` `dsl_dataset.c:2729` → `/<pool>`; `dsl/prop.rs:277`),
  and **D6 row order** (was dsobj / name order; now `zfs_iter_children_v2`
  `libzfs_iter.c:502` — head → its snapshots (snapname) → its children
  (name, recursed); C's `zfs list` is *not* name-sorted: `'/'` 0x2F < `'@'`
  0x40, so a name sort puts a head's children before its snapshots — wrong
  for a pool-root snapshot, as `d5probe@snap` exposed). OX: shared
  `c_list_order` `engine.rs:~1843` (used by **both** `dataset_rows` paths,
  `engine.rs` + `spa_engine.rs:~1157`); CLI name re-sort removed
  (`commands/ofs/src/list.rs`). **Plus the `$ORIGIN` import bug** (root row
  dropped where origin dsobj == root dsobj — the `$ORIGIN` head insert
  overwrote the root): now derived from the `$ORIGIN` dir in the root's
  `dd_child_dir_zapobj`, C `dsl_pool.c:288` (`open_new_layout`
  `dsl/pool.rs:~7295`). L4 pins
  `list_rows_avail_is_slop_adjusted_and_root_mountpoint_is_pool_path`
  (`spa_engine.rs`) + `list_rows_follow_c_order_head_snaps_children`
  (both `engine.rs` and `spa_engine.rs`). Deferred O3: `list -s` sort,
  `get all` user-prop order, volume TYPE hardening (C keys off the data
  objset `os_type == DMU_OST_ZVOL`, `zcp_get.c:56`; OX uses the
  refreservation proxy). Residual: **D5** `zfs get` dataset open-gap on the
  SPA pool — **CLOSED in `ea0d5c7c`** (O4 Phase 2; `ofs get all` works on
  root + child; tracked as O5 D6), *not* an O3 `zfs list` delta. Tests:
  `oxidefs-zfs --lib` 1252, `oxidefs-server` 139 (+2 order pins),
  `oxidefs-user` 35, `opool --bins` 36.

### O4 `zfs create` (dataset) — Core, **the oops gate**

- **C path:** `zfs_create` → `dsl_dataset_create` (`dsl_dataset.c`:
  dir/ds/zap/zobj allocation order, `dsl_dataset_phys_t` +
  `dsl_dir_phys_t` bonus with used-breakdown, prop init, deadlist object if
  `zpool_checkpoint`) + data objset `dmu_objset_create`
  (`dmu_objset.c`: obj 0, meta-dnode, zobj) + MOS record sync + ZIL
  allocation.
- **Size-dependent:** data-objset meta-dnode sizing (same dnode rules as
  O1); objset root level.
- **Rust:** `create_dataset`, `assemble_data_root`, dataset record sync.
- **Layers:** L0 (dataset bonus = the full **property default table** — the
  single largest pin surface: atime, normalization, recordsize, dnodesize,
  compression, checksum, caches, logbias, xattr, casesensitivity, …), L4,
  L1, L2 (this is the op that oopsed/hung — run last, crash-safe), L3.
- **Status (2026-10-23): ✅ COMPLETE (Phase 1 oracle + Phase 2 closure).**
  decision table `tests/parity/ops/o4_zfs_create.md` (D1–D8). C's
  `zfs create` sequence pinned (`dsl_dataset_create_sync` `dsl_dataset.c:1315`,
  `dsl_dataset_create_sync_dd` `:1177`, `dsl_dir_create_sync`
  `dsl_dir.c:952`), including the Klaras **$ORIGIN clone model** (a fresh fs
  is a clone of the pool origin snap) and the **eager data-objset**
  (**corrected O5 Phase 1**: created **at** `zfs create` in sync context,
  `dmu_objset_create_sync` `dmu_objset.c:1252` → `dmu_objset_create_impl`
  `:1273`→`:1074` + `zfs_create_fs` `zfs_znode_os.c:1827` — **not** lazy on
  first open as the original pin said).
  **Closed (Phase 2, `ea0d5c7c`, 2026-10-23):** D2 `ds_creation_time`
  (pool `TimeSource` wall-clock seconds: `set_now` → `creation_clock`, C
  `dsl_dataset.c:1208`; pins `parity_o4_d2_*` at bonus offset 48); D3
  `ds_fsid_guid`/`ds_guid` independent (56-bit `UNIQUE_MASK` splitmix64
  `fsid_from_guid` + independent guid, C `dsl_dataset.c:1202-1204`; pin
  `parity_o4_d3_*` at offsets 104/112); D7 **L0 prop-default table** —
  `KNOWN_PROPS` rewritten to the 85-entry C `ZPROP_*`-enum-order registry
  (verified flags/defaults/types against the live oracle), `all` expansion
  hidden + type-mask filtered (filesystem dataset = 81 rows), `readonly`
  gate in `validate_set`, derived renames (`referenced` /
  `usedbysnapshots` / `usedbyrefreservation` / `usedbychildren`), Klara
  `compression on` / `checksum on` defaults (not upstream `off`/
  `fletcher4`). **Accepted (pinned):** D6 fs/ss-count + delegation (MVP;
  deferred to O9/O12), D4 deadlist seed-BPOBJ (ALLOCATION class, 99.06).
  **Already ✅:** D1 dir object set, D5 data-objset **eager** timing
  (**corrected** O5 Phase 1 — parity on presence; shape → O5 D2), D8
  mountpoint default + empty props.
  **Green bar (2026-10-23, live C):** L2 `o1_ox` + `o1_ds` PASS (C imports
  the OX pool, `zfs create ctest2/dtest` rc=0, `ctest2/dtest 24K 22.9M 24K`,
  dmesg clean — the `o1_ds` `dbuf_write` fix holds post-D7); L4 workspace
  suite green (all `test result: ok`, 0 failed); L5 `zfs get all` on a
  fresh OX `dtest` = 81 rows, **70/81 byte-identical** to the C golden
  (11 ALLOCATION/VOLATILE only: `creation`, `used`, `available`,
  `referenced`, `createtxg`, `guid`, `usedbydataset`, `objsetid`,
  `written`, `logicalused`, `logicalreferenced` — the 99.06 do-not-chase
  class). `matrix.sh` `restore_ctl_pool` fixed to the fork's `zpool import
  -f -d <scan-dir> <name>` syntax (control pool re-imported ONLINE).
  **O4 COMPLETE — next op: O5 (open/mount) Phase 1 oracle extraction.**

### O5 open / mount — Core

- **Status (2026-10-23): ✅ COMPLETE (Phase 1 oracle + Phase 2 green bar
  PASS).** decision table `tests/parity/ops/o5_open_mount.md` (D1–D8).
  C's open/data-objset path pinned with `file:line`: **eager** create
  (`dmu_objset.c:1252`/`:1074`, `dn_nlevels=6` per `DN_MAX_OBJECT`
  `dnode.h:100`), master node (`zfs_znode_os.c:1827`), ZIL lazy
  (`zil.c:984/3146/4794`, `ZIL_MIN_BLKSZ=4096`), open/replay
  (`zfs_vfsops.c:447/725/1347`). **Three prior-session mis-framings
  corrected** (o5 §3): O4 D5 "lazy" → **eager**; "`mdn nlevels=6`
  anomaly" → **C's own value** (`zpl_fixture.rs:10` = byte-exact C
  capture); "OX root-fs `ds_bp`=HOLE" → **wired** (`spa/mod.rs:634-635`
  + K4 `dsl/pool.rs:6070-6083`). **D clusters:** D1 root-fs data-objset
  presence ✅ parity (Phase 2 re-verified on fresh cells); D2 child-fs
  data-objset shape ✅ parity (Phase 2 byte-diffed: `objset_phys`,
  meta-dnode geometry, object set, MASTER_NODE ZAP all match); D3
  data-objset block compression ⚠️ ALLOCATION (**refined 2026-10-23**:
  MOS LZ4 on **both**; data-objset C LZ4 / OX plain, 99.06; O5 D3/D1
  notes corrected); D4 ZIL
  header at open ✅ parity (HOLE, lazy); D5 mount-time master-node read
  ⚠️ OUT OF OX SCOPE (Phase 2 empirically confirmed C reads/mounts the OX
  master node); D6 O3 D5 dataset-get open-gap ✅ **CLOSED in `ea0d5c7c`**
  (`ofs get all` works on root + child); D7 dataset-record `dn_type` 196
  vs 16 ⚠️ VOLATILE/feature-state (fork zapify/`extensible_dataset` —
  both pools MIX the two encodings; 99.06); D8 root `ds_referenced_bytes
  ≈ 2^64` ⚠️ ALLOCATION (size accounting; C renders `referenced 16.0E`,
  reads/mounts fine; 99.06). **Phase 2 green bar (2026-10-23): ✅ PASS**
  — fresh C + OX cells; data-objset `objset_phys` + master-node ZAP
  byte-diffed via the extended `decode_mos.py` (new `is_dataset_record()`
  recognizes both 16/196 dataset-record encodings + `DMU_OST` table fix);
  L5: C `zpool import` the OX pool (rc=0, 115ms, no dmesg) → `zfs list
  -r -t all` (root + dtest) → `zfs get all` both (82/81 lines, matching
  the C golden) → `zfs mount` both auto-mounted (master node read
  successfully, no oops); property diff vs the C golden is entirely
  99.06 ALLOCATION/VOLATILE (`creation`, `guid`, `objsetid`/
  `createtxg`, size counters); C control pool restored ONLINE; L5 run
  logged in `hangmap.md`. **Do NOT chase D3/D5/D7/D8** (99.06
  accepted/out-of-scope; re-open deliberately later). **O5 COMPLETE —
  next op: O6 (read).**

- **C path:** `zfs_domount` (`zfs_vfsops.c:1347`) → `zfsvfs_create` (`:651`,
  `dmu_objset_own(…, DMU_OST_ZFS, …)`) → `zfsvfs_setup` (`:725`, `z_log =
  zil_open(…)` + `zil_replay(…)` + `zfs_unlinked_drain`) → `zfs_root`
  (`:1056`) → `zfsctl_create` (`.zfs`) → `zfsvfs_init` (`:447`, reads the
  **master node** obj 1: `ROOT`/`DELETE_QUEUE`/`SA_ATTRS`). The dataset is
  *created* (data objset + master node) earlier, at `zfs create`
  (`dmu_objset.c:1252` + `zfs_znode_os.c:1827`).
- **Rust:** data-objset root wiring (`spa/mod.rs:634-635` root-fs,
  `dsl/pool.rs:6070-6083` K4 child-fs, `:2569` writer, `zpl_fixture.rs`),
  `open_dataset_objset`/`c_data_objset` (`dsl/pool.rs:3054,6724`) read path;
  OX does **not** mount (no zfsvfs) — the mount surface is C's.
- **Layers:** L3 (C `import` + `zfs list`/`get`/`mount` the OX pool), L4
  (master-node decode, data-objset `objset_phys`/meta-dnode shape), L1
  (data-objset root block layout; ZIL block layout when OX writes — O7/O8).

### O6 read (data + metadata) — Core

- **C path:** `zfs_read` (`zfs_vnops.c:329`) → `dmu_read`/`dmu_read_impl`
  (`dmu.c:1268/1201`: the `dn_maxblkid==0` tail rule, `DMU_DIRECTIO`,
  chunked `dmu_buf_hold_array_by_dnode`) → `dbuf_read_impl` (`dbuf.c:1591`)
  → ARC → `zio_read_bp_init` (`zio.c:1818`: decompress pushed first ⇒
  completes last — **checksum verified over the compressed bytes first**,
  `arc.c:1625→1466`) → `zio_decompress_data` (`zio_compress.c:155`) →
  ZAP (`zap.c:490/879`) / SA (`sa.c:1486/1505`).
- **Rust:** `zfsfs/fs.rs:669`, `dmu/objset.rs:333` (embedded + hole),
  `dmu/dbuf.rs:147`, `arc/mod.rs:740` (mirror failover) / `:1052`
  (transform order), `io/zio.rs:490`, `compress.rs:328`, `zap/`,
  `sa/core.rs:455`, `commands/ofs` (`fs read`/`fs stat`).
- **Layers:** L3 (read a C pool with **lz4-compressed user data** — OX
  must decode lz4 byte-identical; **narrowed 2026-10-23**: proven on the
  fully-LZ4 C golden for all metadata in O2 L3 15/15; the open surface
  is znode content blocks + SA znode attrs), L4 (checksum verify over
  compressed bytes, lsize/psize, embedded blocks, DEDUP-off path,
  mirror failover — L4 pins exist).
- **Phase 1 ✅ (2026-10-23)** — `tests/parity/ops/o6_read.md`: D1
  pipeline order / D3 compression / D4 embedded / D5 failover / D6 ZAP /
  D8 tail-rule = PARITY; D2 (salted/label/gang/zilog checksums unwired in
  OX; f2/f4/sha256/sha512/zilog2/noparity + the salted trio implemented)
  = accepted MVP open gap; D7 (SA znode attrs) + D8 (EOF read) = Phase 2
  green bar; D9 (ZIL) = O7/O8 scope.
- **Phase 2 ✅ (2026-10-23) — GREEN BAR PASS.** L3 on the C golden
  (`scratch/parity/o6/c/c0.img`, pool `ctest2`, ds 54 root fs): all three
  znodes read **byte-identical** to C's `cat` + D7/D8 surface matches
  `golden/stat_c.txt`:
  | cell | result |
  |------|--------|
  | `fs read ctest2 holefile` (bonus-only hole dnode, 1 MiB) | ✅ byte-identical (1048576 zeros) |
  | `fs read ctest2 lz4file` (non-embedded LZ4, 16 K) | ✅ byte-identical |
  | `fs read ctest2 mixedfile` (embedded LZ4, 8 K) | ✅ byte-identical |
  | `fs read mixedfile --offset 0 --len 512` | ✅ `cmp` vs `head -c 512` golden |
  | `fs read mixedfile --offset 512 --len 1000` (D8 past-data) | ✅ 1000 zero bytes |
  | `fs stat` ×3 | ✅ sizes 16384 / 1048576 / 8192, mode 0644, uid/gid 0 |
  **Root cause (fixed):** the A→B data-objset import (`dsl/pool.rs`
  `c_data_objset`) collapsed the **sparse** C dnode array. C frees a level-0
  leaf without shifting the rest, so the leaf index is the *position in the
  level-1 blkptr array*, but the import filtered out hole leaves and then
  registered objects as `enumeration-index * 32 + slot` — so a leaf at array
  index 4 became base 64 and index 8 became base 96. The O6 golden's data
  objset has live leaves at **[0, 1, 4, 8]** (holes at 2/3/5/6/7), so object
  **128** (holefile, leaf 4) was misregistered as 64 and object **256**
  (mixedfile, leaf 8) as 96 → `os.dnode(128)`/`os.dnode(256)` returned
  `NotFound` ("no such file or directory") while objects in the first two
  *contiguous* leaves (2 = lz4file, 34 = root dir) read fine. Fix: keep the
  level-0 list **dense** (holes retained at their original index in both the
  `dn_nlevels == 1` and the single-chain arms), matching the already-correct
  MOS path (`c_root_superblock`) — the registry loop already skipped holes and
  bounded the walk by `dn_maxblkid`. Regression test
  `c_data_objset_registry_is_dense_over_sparse_leaves` pins a sparse array
  (leaves at indices 0 & 4) and asserts the true object ids `{1, 128}` (the
  buggy code yields `{1, 32}`); verified to FAIL on the old code and PASS on
  the fix. `git status`: the fix + test in `crates/oxidefs-zfs/src/dsl/pool.rs`
  (+ the prior-session `commands/ofs/src/fs.rs` slashless-dataset `fs_mount`
  fix, which the O6 bar depends on).
- **Next:** O7 write (symmetric direction — OX writes, C reads).

### O7 write (data + metadata) — Core

- **C path:** `zfs_write` → `dmu_write` → `dbuf_write` (`dbuf.c`) → ZIL
  (`zfs_log.c`) → `dmu_tx_commit` → `dnode_sync`/`dbuf_sync`
  (`dnode_sync.c`, `dbuf.c`: blkptr construction — checksum, **compression
  per dataset prop**, lsize/psize) → `dmu_objset_write_ready` (fill rule —
  already pinned for roots) → `spa_sync` (labels).
- **Rust:** `os.write`, `sync_block`, `assemble_data_root`, ZIL write,
  `sync_space_maps`.
- **Layers:** L4 (block layout incl. `zfs set compression=lz4` on a C pool
  ⇒ OX must write lz4-compressed blocks for C to read — **P3 requirement**),
  L1 (OX write, C reads), L2 (C write on OX pool).
- **Phase 1 ✅ (2026-10-23)** — `tests/parity/ops/o7_write.md`: D1–D12
  clustered. C's znode read path for a legacy `DMU_OT_ZNODE` bonus pinned
  (`zfs_znode.c:59-91` → `sa.c:577-578/780/205-207` → `zfs_znode_os.c:1056/
  514` → `zfs_sa.c:306/48-71`); fork `znode_phys_t` (264 B) offsets match
  OX `c_znode_bonus` exactly; `zn_gen ≠ 0` hard requirement satisfied
  (`Txg::MINIMUM = 1`); highest-risk new cells identified (OX microZAP
  dirent lookup via C `fzap_lookup`; C atime write → `zfs_sa_upgrade`
  legacy→SA COW). D4 dir `dn_type` (OX 1 vs C 20) + D9 dirent type bits +
  new D4b `parent=0` = benign format deltas; D11 space accounting + D12 ZIL
  = accepted-class / out of bar scope.
- **Phase 2 ✅ (2026-10-23) — GREEN BAR PASS.** OX pool `ctest2`
  (`scratch/parity/o7/{a,b}.img`, `OFS_ROOT=scratch/parity/o7/oxroot`) +
  3 files mirroring the O6 shapes: `lz4file` (16 K, 4 plain 4 K blocks),
  `holefile` (135168: 128 K head hole + 4 K tail at blk 32), `smallfile`
  (512 B, a regular 4 K block where C's own write would BPE). C side
  (dmesg clean, 2 = baseline DRM false positives):
  | cell | result |
  |------|--------|
  | `zpool import -f -d scratch/parity/o7 ctest2` | ✅ rc=0, ONLINE, no data errors |
  | `zfs list` + mount | ✅ REFER 0B, auto-mounted at /ctest2 |
  | `ls` (D5: first C read of an OX dirent microZAP) | ✅ 3 entries, zoids 37/38/39 |
  | `stat` ×3 (D1/D3/D10) | ✅ sizes 16384/135168/512, mode 0644, uid/gid 0, links 1 |
  | `cat lz4file` (D7: C reads OX plain 4 K blocks) | ✅ byte-identical |
  | `cat holefile` (D8: hole zero-fill + tail) | ✅ byte-identical (128 K zeros + 4 K tail) |
  | `cat smallfile` (D6: regular block, no BPE) | ✅ byte-identical |
  | `dd` past-EOF on `holefile` (D8) | ✅ clean EOF at exactly 135168, no over-read |
  | re-read ×3 after the C atime COW | ✅ byte-identical (COW'd dnodes still valid) |
  Forensics (`zdb -dddd`): all 3 file znodes still **264 B legacy**
  (`ZFS znode`) with C's atime written **in place** (files kept legacy);
  the **root-dir znode was upgraded legacy→SA (168 B)** by C — the
  `zfs_sa_upgrade` COW path fired and produced a structurally valid dnode
  (zdb parses, C re-reads, OX re-reads). SA attr registration (22 attrs)
  = the fork `zfs_attr_table` exactly. **No OX-side fixes needed.** Logged
  benign deltas: files `parent=0` (C writes the parent zoid), dir `dn_type`
  1 vs 20, dirent type bits `DT_UNKNOWN`; `zdb` space-map refcount note
  (accounting class, D11).
- **Next:** O8 sync (txg engine).

### O8 sync (txg engine) — Core

- **C path:** `dsl_pool_sync` (`dsl_pool.c`: task queue, `dsl_pool_sync_done`
  → `dmu_objset_sync` per dirty objset → `dnode_sync` → `dbuf_sync` →
  `zap_sync` → `zil_sync` → `dsl_dir_sync` used-deltas → feature_sync
  (`zfeature.c`)) → `spa_sync` (`spa.c`: `space_map_sync` per metaslab until
  stable, `spa_label_write`, `ub_txg`/`ub_rootbp`).
- **Rust:** `DslPool::sync` (early/regular queues, hole wiring, map→pack
  convergence loop, `persist_superblock`).
- **Layers:** L4 (task ordering, dirty tracking, convergence), L1
  (post-sync state == C post-sync state), L2 (any C op is a C-side sync —
  the gate).
- **Status (2026-10-23):** decision table `tests/parity/ops/o8_sync.md`
  (D1–D11). **Phase 1 ✅** — C's sync/txg path pinned `file:line`
  (`spa_sync` / `spa_sync_iterate_to_convergence` / `dsl_pool_sync(_done)` /
  `vdev_config_sync` + uberblock ring/slot/import), OX `Spa::sync` →
  `DslPool::sync` surface code-verified; the regressing-`txg-1`-over-C-synced
  concern resolved in OX's favor by construction (D1). D1/D2/D3/D4/D5/D9/D10
  ✅ PARITY on code; D6/D7 accepted-class (99.06); D8 = O12; **D11 = ✅ green
  bar PASS**. **Phase 2 ✅ (green bar PASS)** — the A→B C→OX→C cross-sync
  round-trip (cell `scratch/parity/o8/`, pool `o8pool`, 64 MiB mirror):

  | cell | result |
  |------|--------|
  | C A-leg: `zpool create o8pool mirror` + `zfs create o8pool/data` + write `cfile` + `export` | ✅ rc=0, ONLINE, C max `ub_txg` N=22 |
  | OX: `opool import o8pool` + `ofs fs create`/`write` `oxf` | ✅ rc=0, ring 22→24 (advanced, **not regressed**, D1) |
  | `timeout 90 zpool import -f -d scratch/parity/o8 o8pool` | ✅ rc=0, ONLINE, no data errors, dmesg 911→911 |
  | `zfs list -r o8pool` | ✅ `o8pool` + `o8pool/data` visible |
  | `cat cfile` (C-written) + `cat oxf` (OX-written) | ✅ both byte-identical |
  | `stat` ×2 | ✅ 16384 / 0644 / uid0 |

  Benign note: root `o8pool USED=16.0E` / `AVAIL=0B` space-accounting anomaly
  (O12 domain, no data impact). **O8 DONE.**
- **Next:** O9 `zfs get` / `set` (properties).

### O9 `zfs get` / `set` (properties) — Core

- **C path:** `zfs_get`/`zfs_set` → `dsl_dataset_set_prop` (`dsl_prop.c`:
  prop table — default, immutable, inherit, delta semantics per prop) →
  bonus rewrite + dir used deltas + MOS record.
- **Rust:** `dsl/prop.rs`, `dsl/abi.rs`, dataset bonus.
- **Layers:** L0 (enumerate the **entire `dsl_prop_t` table** with
  defaults), L4 (per-prop pins), L1 (bonus bytes), L5 (`zfs get -p all`
  byte parity), L2 (set on OX pool; get on C pool).
- **Status (2026-10-25):** decision table `tests/parity/ops/o9_properties.md`
  (D1–D5). **Phase 1 ✅** — C's property get/set path pinned `file:line`
  (`zfs_do_get`/`get_callback` fetch-fail-skip / `zfs_expand_proplist` +
  `zprop_width` width rule / `zfs_do_set`→`zfs_prop_set`→`zcp_set`→
  `dsl_prop_set_sync_impl`), OX `KNOWN_PROPS` (85) + `get_properties_impl` +
  `prop_set`/`prop_inherit` surface code-verified. D3 hidden/type-visible ✅
  PARITY (C 81 rows = OX 85 − 2 `hidden` − 2 no-`FS`); D5 JSON ✅ PARITY;
  D1 VALUE-column width ⚠️ RENDERING do-not-chase (99.06) — C inflates the
  VALUE column by the longest property **name** (`zprop_width`) vs OX's
  value-driven width, 0/81 rows differ semantically. **Phase 2 (green bar):
  L5 get-parity ✅ PASS (81/81 byte-identical); L2 set-on-OX ✅ FIXED
  2026-10-26 (Fix A′ + D4 props-ZAP persistence)** — the pre-fix crash
  (`ofs set atime=off` on a C-imported pool panicked at `dmu/dnode.rs:124`,
  `arc_write_replicas` "at least one replica offset is required", in the
  `metaslab_array`/space-map body write during the full pool sync) was the
  **front unit**: the decoded C space map left unit 0 free, OX's
  lowest-free-unit allocator handed asize 0 out as a live ditto replica, and
  offset 0 is OX's "no replica" sentinel — empty replica list (debug panic;
  release would have silently re-written the block as a hole). Fix A′:
  reserve the front unit at A→B import (`c_root_superblock`,
  `dsl/pool/croot.rs`: `if !group.is_allocated(0) { group.alloc(1 << ashift) }
  ` after the log-spacemap replay) — the A→B half of the invariant
  `create_with_config` establishes on the B→A path. Green bar
  (2026-10-26, `scratch/parity/o9/setpersist/`): A→B `set atime=off` rc=0
  no panic; fresh-process read-back `off/local` (the pre-persistence-fix
  exit-0-but-lost trap closed by the `write_prop_zap` fix); txg 585→586;
  B→A unchanged (rc=0, `atime=off`, `local`); 1272 suites green (1286 now).
  Regression: `a_to_b_write_path_frees_and_destroys_a_dataset` + the
  `spa::tests::vdev_*` mirror-op suite. D2/D4 closed. **O9 GREEN (L5 ✅ / L2 ✅).**

### O10 `zfs destroy` — Core

**STATUS (2026-10-26): ✅ table complete (Phase 1 + Phase 2)** —
`tests/parity/ops/o10_destroy.md`. L4 (space-reclamation byte-parity)
✅ PASS (99.06-classified residuals). L2 (C destroys OX) ❌ CRITICAL
pre-fix kernel PANIC in C's `zap_remove_int(dd_clones)` VERIFY0 (the D9
root cause — OX omitted pool-origin clone bookkeeping; **fixed**:
create/destroy now keep the origin snap's `ds_num_children` + both
clone ZAPs, C `dsl_dataset.c:1256-1285` / `dsl_destroy.c:1050-1101`,
regression-tested; re-verify post-reboot). L3 (OX destroys C) ❌
CRITICAL pre-fix: inconsistent OX name-lookup + on-disk MOS corruption
(`l3c` left as evidence). D1 `-f` (client-side force-unmount only) FIXED.
Collateral: depth-3 pool-name `rsplit_once`→`split_once` fix + test.
Suites: `oxidefs-zfs` 1273/1273, `oxidefs-server` 146/146, `ofs`
123/123; release CLI rebuilt.

- **C path:** `dsl_dataset_destroy` (`dsl_destroy.c`: deadlist
  (`dsl_deadlist.c` bplist), object frees, dir space reclaim, MOS record
  free, checkpoint interaction).
- **Rust:** `destroy_dataset` (G3.2 free path — zeroing already landed),
  `dsl/deadlist.rs`.
- **Layers:** L4 (free ordering + **space reclamation byte-parity**:
  post-destroy space maps == C's post-destroy space maps), L1, L2 (C
  destroys an OX dataset), L3 (OX destroys a C dataset).

### O11 `zpool destroy` — Core

**STATUS (2026-10-29): ✅ 99.08 hard-mimic plan closed** (plan:
`99.08_O11_destroy_hard_mimic.md`; ledger §6):
L3 (OX destroys C) — M2 two-consecutive-destroys live PASS 19/0
(`tests/parity/m2_cross_destroy.sh`, 2026-10-29: C golden `m2` +
`m2/data` + `m2/other`; OX destroys BOTH (the B1 `empty_bpobj` repro),
pool root survives; C re-imports, `zfs create/destroy m2/x` (the
`empty_bpobj` landmine defused), `zpool destroy` rc=0, dmesg clean) +
L3x clone-destroy live PASS 22/0 (`tests/parity/l3x_clone_destroy.sh`,
2026-10-28). P3.1 refuse-never-corrupt gate (`MutateGate` at A→B open;
mutating verbs refuse unmodeled state with C's "not supported" class;
three gate tests green). P3.2 space-map invariant
(`destroy_free_sync_keeps_space_maps_c_replayable`: C delta-log
semantics — SM_FREE replay ok, `smp_alloc` consistent, ALLOC runs
sorted + disjoint, no FREE entries in the body). Root cause fixed +
audited: durable-root staleness after the in-place C-view splice
(`sync_c_view_in_place` — `mos_dirty` on MOS dnode-record change; all
production sites already compliant). Suites: `oxidefs-zfs` 1286/1286;
release CLI rebuilt (`opool`, `ofs`).

- **C path:** `dsl_pool_destroy` (`dsl_pool.c`): datasets destroyed, MOS
  freed, labels/vdev state.
- **Layers:** L2 (C tears down an OX pool — full teardown path), L3.

### O12 `zpool upgrade` / feature toggle — Core

**STATUS (2026-11-15): ✅ CLOSED at L4 (logic)** — the write path (feature
enablement), the decision table
(`tests/parity/ops/o12_zpool_upgrade.md`), and the read-side L4 pin are all
done; D1–D4 are ✅ PARITY on code. Only the L1/L2/L3 live-C byte bars
remain (Wedge discipline). The prior "still missing" gap is closed:
- `PoolFeature` (47 entries, `dsl/feature.rs`) now carries C's
  `ACTIVATE_ON_ENABLE` / `fi_depends` / `NO_UPGRADE` metadata; helpers
  `feature_uname` / `feature_by_name` (C `zfeature_uname` / `zpool_set`
  name resolution).
- `DslPool::feature_enable` (`dsl/pool/upgrade.rs`) mirrors C
  `feature_enable_sync`'s 5-step order exactly (no-op check on the ONE
  target ZAP → dependency recursion in C listed order → NUL-terminated
  description → refcount stamp (`1` for `ACTIVATE_ON_ENABLE`, else `0`) →
  `feature_enabled_txg` bookkeeping when that feature is enabled); no sync
  (the `Spa` layer commits).
- `Spa::enable_feature` / `Spa::upgrade_features` (C `upgrade_enable_all`:
  table order, skip `NO_UPGRADE`, single commit) → `SpaPool::set_feature` /
  `SpaPool::upgrade` (`oxidefs-server/src/spa_engine.rs`).
- CLI engine branches: `opool upgrade` (C `zpool_upgrade` stderr outcomes:
  "already has all supported and requested features enabled." /
  "Enabled the following features on '<p>':" + tab-indented names) and
  `opool set feature@x=…` (C `zpool_set` messages: unknown → "feature
  '<name>' unsupported by kernel"; `disabled` → "can only be set to
  'disabled' at creation time"; bad value → "can only be set to 'enabled'
  or 'disabled'"; `enabled` → silent rc 0).
- Control plane: `IocCmd::PoolUpgrade` handler + `PoolSetProps` `feature@`
  branch in `dispatch_control` (in-memory: pools carry all features
  enabled → success no-ops); `10_pool_upgrade` golden re-recorded to errno
  0 (manifest rows 45–58 completed in the re-record).
- L4 pins: 5 new `dsl/pool/tests/upgrade.rs` tests (no-op when enabled,
  unregistered GUID → `NotSupported`, the C on-disk effects,
  `ACTIVATE_ON_ENABLE` refcount, stripped-dependency enablement).
- Layering (same day): the pool-level feature table + `PoolFeature` +
  `feature_uname` / `feature_by_name` (the Rust twin of C `zfeature_common.c`,
  one table shared by kernel *and* userspace in C) moved from
  `oxidefs-zfs::dsl::feature` to `oxidefs-core::feature` (no_std-clean
  protocol metadata); the engine re-exports them so internal paths are
  unchanged, and `opool` dropped its direct `oxidefs-zfs` dependency — the
  CLI now validates `feature@<name>` names against the shared table only.
- Suites: `oxidefs-core` 239/239 (incl. the table-pin test,
  `pool_table_matches_the_c_2_4_4_fresh_pool`, moved with the table); `oxidefs-zfs` 1375/1375; `oxidefs-server` 151/153 (the 2 `zpl`
  mount failures pre-date this change, verified on a clean tree); `opool`
  all suites green (the `upgrade` happy-path test now pins the C no-upgrade
  outcome instead of the wire descriptor); `oxidefs-fuse` 86+8+1 green
  (userspace matrix row 10 flipped to a success row).
- **Closed 2026-11-15:** the parity decision table
  (`tests/parity/ops/o12_zpool_upgrade.md`) — D1–D4 all ✅ PARITY on code,
  the read-side L4 pin
  (`upgrade.rs::import_reads_every_feature_state_on_a_toggled_c_pool`),
  and the L4 logic bar (write + read + gate + status + render) all green.
- **Still open (live C, Wedge discipline):** L1 (refcount ZAP byte-parity
  on a C pool), L2 (C `zpool upgrade` on an OX pool), L3 (OX import of a
  C pool with each feature toggled) — the L3 read half is now L4-pinned;
  the live bars only verify the bytes against a real C pool.

- **C path:** `zpool_upgrade` → `spa_feature_upgrade` (`spa.c`:
  `spa_feature_table_write` per feature, refcount inc via `feature_sync`
  (`zfeature.c`)) + `zpool set feature@x=enabled`.
- **Rust:** `dsl/feature.rs` — `POOL_FEATURES` (47 entries incl. vendor;
  fresh-pool ZAPs written at create in `dsl/pool/create.rs`: for_read/
  for_write refcounts, enabled-txg, NUL-terminated descriptions). **Closed
  2026-11-15:** the `zpool upgrade` / `zpool set feature@x=enabled` path,
  the decision table (`tests/parity/ops/o12_zpool_upgrade.md`), and the
  read-side L4 pin
  (`upgrade.rs::import_reads_every_feature_state_on_a_toggled_c_pool`) —
  reading every C-enabled state on import is now L4-verified (the L3 gate's
  read half); see the STATUS block above and the table.
- **Layers:** L0 (feature table: all 2.4.4 features, GUIDs, flags,
  default-enabled), L4, L1 (refcount ZAP contents byte-parity — the earlier
  zdb `expected 0 != actual 1` line is this gate), L2 (C upgrade on OX
  pool), L3 (OX import of a C pool with each feature toggled).

### Deferred (after the core green bar)

- **O13 snapshots/clones** — `dsl_dataset_create_snapshot`/`_clone`
  (checkpoint/indirect-vdev surface: `dmu_send.c`, `vdev_indirect.c`).
  L0 → L4 → L1 → L2/L3. **CLOSED 2026-11-15 at L4 (logic):** the DSL
  surface (snapshot / clone / promote / destroy / rmorigin) was already
  implemented + L4-pinned (`dsl/pool/tests/{snaps,clones,destroy}.rs`);
  the one genuine gap — the **promote conflict check** (C
  `dsl_dataset_promote_check`'s EEXIST "conflicting snapshot ... from
  parent ...") — is closed in `promote_dataset` + `ofs promote`, and the
  decision table is `tests/parity/ops/o13_snapshots_clones.md`; only the
  L1/L2/L3 live-C byte bars remain open (Wedge discipline — a supervised
  C session is required).
- **O14 `zfs send`/`receive`** — `dmu_send.c`/`dmu_recv.c`; Rust already has
  `dmu/sendrecv` + `resume.rs` decode. L0 → L4 → L3 (receive onto OX pool,
  C reads back) → L2. **CLOSED 2026-11-15 at L4 (logic):** the send/receive
  surface (full / incremental / `-t` resume send; full / `-F` / incremental /
  `-s` receive) was already implemented + L4-pinned
  (`engine/tests/sendrecv.rs` + `commands/ofs/tests/send_receive.rs`); the
  three genuine gaps — a `receive -F` **silently destroying** a destination's
  snapshots or clone-ness (C refuses: `destination has snapshots (eg. …)` /
  `destination … is a clone`), and a **snapshot-named** receive target creating
  a bogus `@`-named dataset record (C creates the fs *and* the snapshot) — are
  closed in `Pool::receive` + `ofs receive` (refuse-never-corrupt, each
  L4-pinned), and the existing-target CLI text is corrected to C's two-line
  `destination … exists\nmust specify -F to overwrite it`; the decision table
  is `tests/parity/ops/o14_send_receive.md`; only the L1/L2/L3 live-C byte
  bars remain open (Wedge discipline — a supervised C session is required).
- **O15 scrub/scan** — `dsl_scan.c`; Rust `scan.rs`/`scrub.rs`. L0 → L4 →
  L2 (C scrub on OX pool is a deep reader exercise). **CLOSED 2026-11-15 at
  L4 (logic):** the scrub surface (the repair engine — mirror per-leg +
  RAID-Z combrec repair over every objset; the `DslScan` state machine;
  the `opool scrub` CLI — start / `-w` / cancel / status / pause / resume;
  the `scan:` status render) was already implemented + L4-pinned
  (`crates/oxidefs-zfs/src/spa/tests/scan.rs` +
  `crates/oxidefs-zfs/src/dsl/scan.rs` +
  `crates/oxidefs-server/src/spa_engine.rs` +
  `commands/opool/tests/k79_cli.rs`); the four genuine gaps — a start
  against a **paused** scrub was refused (C `dsl_scan` *resumes* it), a
  cancel of a **finished** scan silently succeeded (C `EZFS_NO_SCRUB`
  refusal), the busy/paused/cancel CLI texts were not C-exact, and a
  pause with no scrub errored (C swallows the ENOENT — silent success) —
  are closed in `Spa::start_scan` / `Spa::cancel_scan` + `opool scrub`
  (refuse-never-corrupt, each L4-pinned); the decision table is
  `tests/parity/ops/o15_scrub_scan.md`; only the L1/L2/L3 live-C byte
  bars remain open (Wedge discipline — a supervised C session is
  required).
- **O16 zvol** — `zvol.c`/`zvol_vnops.c`; Rust `zvol.rs`. L0 → L4 → L2/L3.
  **CLOSED 2026-11-16 at L4 (logic):** the volume data surface (the `Volume`
  create/open/read/write, the whole-`volsize` reservation, hole-reads-as-zeros,
  the bounds) was already implemented + L4-pinned
  (`crates/oxidefs-zfs/src/zvol/mod.rs` +
  `crates/oxidefs-zfs/src/dsl/pool/tests/volumes.rs`); the genuine CLI gaps —
  the pool-aware default `volblocksize` (C `default_volblocksize` over
  `spa_max_alloc`, the 16 KiB floor, **no clamp**) was OX-legacy 128 KiB, the
  create-time synthetic `refreservation` was never set on the CLI path, a
  `set volsize` did not track the synthetic resv (C `zfs_add_synthetic_resv`)
  nor roll back on ENOSPC (C `added_resv && errno == ENOSPC`), and the ENOSPC
  wordings were non-C — are closed in `zvol::zvol_default_volblocksize` /
  `Spa::max_alloc` / `create.rs` (both branches, all-or-nothing rollback) +
  `set.rs` (the synthetic-resv tracking + ENOSPC rollback) + the
  `NoSpaceLeft`→`out of space` `error_message` arm (refuse-never-corrupt, each
  L4-pinned); the decision table is `tests/parity/ops/o16_zvol.md` + the 5 new
  CLI L4 pins (`commands/ofs/tests/volumes.rs`); accepted-class notes (the
  identity `volsize_from_vdevs` RAID-Z/dRAID scaling, `ncopies == 1`, the
  `-s` noreserve flag, the block-device surface, the single-object on-disk
  model); only the L1/L2/L3 live-C byte bars remain open (Wedge discipline —
  a supervised C session is required).

## 5. Feature inventory (2.4.4) — complete in Phase 1

Columns: GUID (`zfeature.c` + `zfeature_common.c`) | default-enabled at
create? | OX **read** (import a C pool with it) | OX **write** (create an OX
pool with it + refcount) | C behavior OX must not break (refcount,
space-map histogram, zstd/edonr codecs, draid layout, encryption, block
cloning, spacemap_v2, embedded blocks).

Rows to pin: `lz4_compress`, `encryption`, `embedded_data_block`,
`extensible_dataset`, `spacemap_v2`, `zpool_checkpoint`, `device_rebuild`,
`spacemap_histogram`, `block_cloning`, `zstd_compress`, `edonr_checksum`,
`draid`.

## 6. Tunables inventory — complete in Phase 1

Columns: C default (`dsl_prop.c` / `vdev.c` / `libzutil`) | where it lands
on disk (label / `dp_*` / prop / bonus / blkptr) | OX read requirement |
OX write requirement | pin test.

Rows: `ashift` (file-vdev default + explicit 12/16), `metaslab_shift`
(default + `dp_ms_shift` + size caps), `dnodesize` (default + 512…16K range
— **OX's fixed 512-slot/bonus-offset assumption breaks for C pools with
`dnodesize` > 512**; pin from `dnode.c`), `recordsize`, `compression`
(off/lz4/zstd+level), `checksum` (sha256/sha512/edonr/blake3),
`normalization`, `atime`, `xattr`, `casesensitivity`, `logbias`,
`primarycache`/`secondarycache`, `quota`/`reservation`/`oversub`,
`version` (28/29), `sync`, `mmp` (off), `dedup` (off).

## 7. Geometry / size matrix (L1 geometries)

| Geometry | Exercises |
|---|---|
| 64M mirror (2×32M) | 1 metaslab, 1 dnode-array block, meta-dnode `nlevels` 1 — the repro case |
| 1G single file | multi-metaslab, `dp_ms_shift` behavior |
| 4G mirror | space-map body growth >1 block, metaslab count |
| 16G + 40+ datasets | meta-dnode 2-level promotion (interior blkptrs), dnode-array shrink/grow across create/destroy |
| ashift 12 vs 16 pools | block-size arithmetic, DVA encoding |
| C pool with `dnodesize` 1024/2048 | non-512 slot layout, bonus offset (L3 read) |
| Feature matrix | one C pool per feature toggled → OX import+status+read; OX pool → C `zpool get feature@*` + `zpool upgrade` |

## 8. Phases & exit criteria

- **Phase 0 — harness.** `parity_capture.py`, `diff_pool.py` (mask rules
  documented), `matrix.sh` + crash-safe protocol + `hangmap.md`.
  *Exit:* tool self-test — capture two C pools in the same state (fresh
  create, re-open) → zero diff; OX-pool capture runs clean.
- **Phase 1 — oracle extraction.** Decision tables for O1–O12; feature +
  tunable inventories complete with `file:line`; MOS object map pinned.
  *Exit:* every decision row ✅-pinned or ❌-tracked; zero "?" rows for
  O1–O4.
- **Phase 2 — per-op green bars**, in dependency order:
  O1 create → O2 import → O3 status → O4 dataset → O5 mount → O6 read →
  O7 write → O8 sync → O9 props → O10 destroy → O11 pool-destroy →
  O12 features. *Per-op exit:* L4 pins green in CI; L1 zero diff at
  64M/1G/4G; L2 cell green (fresh image, dmesg clean); L3 cell green.
- **Phase 3 — full matrix.** Every op × geometry × direction green.
  Acceptance suite on a fresh OX pool: `zpool status`, `zfs list`,
  `zfs get -p all`, `zpool get -p all`, C `zdb` with no invariant/mismatch
  lines, `zfs create`/`destroy` ×3, `zpool upgrade` + per-feature, dmesg
  clean, hangmap empty (or every entry explained).
- **Phase 4 — deferred:** O13–O16. **CLOSED at L4 (logic):** O13 + O14 +
  O15 (2026-11-15) + O16 (2026-11-16) — each at L4 with its decision table
  (`tests/parity/ops/o13_snapshots_clones.md` /
  `tests/parity/ops/o14_send_receive.md` /
  `tests/parity/ops/o15_scrub_scan.md` /
  `tests/parity/ops/o16_zvol.md`) + L4 pins; only the L1/L2/L3 live-C byte
  bars remain open (Wedge discipline — a supervised C session is required).

## 9. First actions

1. ✅ Oracle tree complete in-repo (kernel + headers + libzfs/libzpool/
   libzutil + cmd; git-ignored). *(the production 2.4.4 build incl. vendor
   extensions — confirmed as the correct oracle)*
2. ✅ Phase 0: consolidated decoders into `tests/parity/parity_capture.py`;
   `diff_pool.py` with the mask rules; self-tested on C pools (5 captures,
   DELTA/VOLATILE/ALLOCATION/MATCH classification working).
3. ✅ O1 decision table (`tests/parity/ops/o1_zpool_create.md`) — C's object
   map + `ub_*`/`vp_*`/`dp_*` + vendor pool-dir entries + the 22 L1 DELTAs
   clustered D1–D8 with `file:line` and status. **O2 table: ✅**
   (`tests/parity/ops/o2_zpool_import.md`, D1–D10; L3 15/15). **O3–O12
   tables: ❌ open.**
4. 🟳 Close O1's open deltas in Rust with L4 pins — **5/8 clusters done**.
   Closed: D1 (pool-dir extras: `history`/`checksum_salt`/
   `txg_log_time:*`/`vdev_zap_map`/`log_spacemap_zap`), D2 (per-vdev zaps),
   D3 (LZ4 metadata — `rootbp.comp` 2→15, psize/asize 0x200 match C), D4
   (3-DVA blkptr), D5 ($ORIGIN snapshot + clone bookkeeping: zapified root
   ds type 196 + `NEXT_CLONES`/`DSL_CLONES` ZAPs; L1 type rows MATCH).
   Still open: D6/D7 (consequential object-graph shape: `meta_dnode.*`
   levels, SPACE_MAP 1/6, metaslab_array) + D8 (harness). Done so far also:
   feature ZAP refcounts (for_read 25/for_write 22/desc 47/enabled 42
   all match), freed-dnode zeroing, MOS `fill`, SM V0 header, `smp_object`.
5. ❌ First full L2 run — crash-safe, fresh image — **import gate PASS on
   the D5 pool** (`o1_imp`, first passing import: ONLINE, clean status,
   dmesg clean); **`zfs create` gate blocked** — the `txg_sync`/`dbuf_write`
   crash class recurred on the D5 pool (INCIDENT 2, identical signature to
   the 2026-10-18 pre-D5 crash; C module wedged again, reboot required).
   Not a D5 regression; likely the remaining D6/D7 sync-path state.
   *(RESOLVED 2026-10-21 — `o1_ds` PASSES: the O1-ds `$ORIGIN` `ds_bp` HOLE
   exemption, `99.07_O1_ds_crash_handoff.md`; O1 complete.)*

## 10. Risks

- **C probes remain the most expensive/dangerous step** ⇒ strictly last in
  every op's loop; all earlier work is C-free.
- **lz4/zstd decode parity** gates every A→B read (O6) — schedule early in
  Phase 2.
- **`dnodesize` > 512 C pools** break OX's fixed 512-slot/bonus-offset
  assumption (O1/O5 decisions) — pin before L3 on such pools.
- **Property/feature tables are large** — parallelize L0 extraction; keep
  the tables in-repo so they are reviewed, not remembered.
- **Wedge discipline:** never debug a hung C op in place; collect evidence, reboot, then
  Rust-side bisect; record every hang in `hangmap.md` (it is the roadmap
  for the remaining unknowns).

## 11. Artifacts

| Artifact | Location |
|---|---|
| This plan | `99_PLAN_parity_ops_matrix.md` |
| Oracle | `zfs-2.4.4/` (git-ignored) |
| Harness + decision tables + hangmap | `tests/parity/` (working data: `scratch/parity/`) |
| Per-op green bars (append) | `tests/parity/ops/oxdbg_results.md` |
| Authoritative notes (status) | `tests/parity/ops/NOTES_oxidefs_p07x.md` §8.5 |
| Rust pins | `parity_*` tests in the owning modules |
