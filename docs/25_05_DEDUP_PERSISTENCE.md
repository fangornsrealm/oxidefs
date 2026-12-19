# 25.05 — DDT / Dedup Persistence + DDT Scrub Phase

> **Goal:** make dedup (`dedup=on`) a durable, functional feature — the DDT
> (Dedup Table) on-disk format (the `ddt_zap` + `bpobj`-backed table), the
> `dedup` dataset property gating (block dedup on write), the `zpool ddt`
> stat/history + dedup quota + histogram, the DDT scrub phase
> (`scn_ddt_class_max` / `scn_ddt_bookmark`), and the `dmu_redact` +
> `DMU_OT_SPECIAL` interaction (the P3.13 `dmu_redact` half). The in-memory
> DDT core is already done; this doc lands the *persistence + the
> ZIO-path dedup transform*.
>
> **Retires (95_ register):** **P3.6** (DDT persistence — the in-memory core
> is ✅, "persistence, dedup-log, quota, histogram deferred"), **P3.7**
> (DDT scrub phase — `scn_ddt_class_max` / `scn_ddt_bookmark`, "carried
> through losslessly, unused"), and the **P3.13 `dmu_redact` half** (the
> `DMU_OT_SPECIAL` half is 25_04's).
>
> **Prereq:** ZAP (P0.7 ✅), bpobj (the `bpobj.c` substrate — verify present),
> the salt plumbing (P1.15 ✅, the dedup transform interacts with the
> salted-checksum path), 25_04 (the `DMU_OT_SPECIAL` special-class routing,
> for the DDT-on-special-top case).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **The DDT in-memory core is ✅** — `ddt::Ddt` (`lookup`/`insert`/`remove`/
  `walk`/`stats` + `DdtKey`/`DdtEntry`/`DdtStats`) over a `no_std`
  `BTreeMap` (`12.01` §0.2: "persistence, dedup-log, quota, histogram
  deferred"). The `dedup` property is in the prop registry
  (`dsl/prop.rs:671`), but the *dedup transform* (block-dedup on write) is
  not wired — a `dedup=on` dataset does not actually dedup blocks.
- **The C DDT substrate** (`zfs-2.4.4/module/zfs/`): `ddt.c` (the DDT core),
  **`ddt_zap.c`** (the ZAP-backed DDT table — the on-disk format),
  **`ddt_stats.c`** (the `zpool ddt` stat surface), **`ddt_log.c`** (the
  dedup log), `bpobj.c` (the block-pointer-object table — the DDT entry
  backing). The DDT is a ZAP (`ddt_zap.c`) + a BPobj (`ddt.c` + `bpobj.c`)
  design — *not* a single ZAP.
- **The DDT scrub phase** — `scn_ddt_class_max` / `scn_ddt_bookmark` are
  carried through the `DslScanPhys` (the 192 B scan state, P3.14 ✅) but
  **unused** (the scan engine does not run the DDT phase, `17_PLAN_K7.md`
  §2.2 "Left for K7-3").
- **The dedup quota** — `ddt_dedupquota_check` (C `ddt.c`) is the model; the
  `dedupquota` dataset property surface is the gap.
- **`dmu_redact`** — the P3.13 half. C `dmu_redact.c` is **not** in this
  Klaras fork's `module/zfs/` listing (confirmed by listing) — the redaction
  surface is `dsl_dataset_redact` (C `dsl_dataset.c`) + the `DRR_REDACT`
  record (25_02 Step 4's send side). The `DMU_OT_SPECIAL` object-type routing
  is 25_04's. So 25_05's `dmu_redact` scope is the **block-freeing** on
  redaction (the `dmu_redact` semantics), not a separate C file.

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| DDT core | `module/zfs/ddt.c` — `ddt_create`/`ddt_destroy`/`ddt_lookup`/`ddt_insert`/`ddt_remove`/`ddt_sync`/`ddt_walk`, the `ddt_key_t`/`ddt_entry_t` |
| DDT on-disk format | `module/zfs/ddt_zap.c` — the ZAP-backed DDT table (`ddt_zap_init`/`ddt_zap_create`/`ddt_zap_lookup`/`ddt_zap_insert`/`ddt_zap_remove`/`ddt_zap_sync`), the `ddt_table_t` |
| DDT entries | `module/zfs/bpobj.c` — the BPobj (block-pointer object) backing a DDT entry's block list |
| DDT stats | `module/zfs/ddt_stats.c` — the `zpool ddt` stat surface (`ddt_stats_t`, the histogram + the `zpool_dtd_*` ioctls) |
| dedup quota | `module/zfs/ddt.c` — `ddt_dedupquota_check`, `module/zfs/dsl_dir.c` — `dsl_dir_dedupquota` (the `dedupquota` dataset property) |
| DDT scrub phase | `module/zfs/dsl_scan.c` — the DDT phase in the scan loop (`scn_ddt_class_max` / `scn_ddt_bookmark` / `scn_ddt_object`), the `dsl_scan_visit_bp_dedup` |
| dedup transform (write path) | `module/zfs/zio.c` / `module/zfs/dmu_buf.c` — the `zfs_dedup` transform (the `DDT` lookup before write, the `ddt_insert` after), `module/zfs/zfs_znode.c` — the `zfs_dedup` on `write` |
| redaction (the block-freeing) | `module/zfs/dsl_dataset.c` — `dsl_dataset_redact` (the `@redact` snap), the `DRR_REDACT` record (25_02 Step 4); the block-freeing is the `dmu_redact` semantics (the post-redact block free) |

> **Note on the Klaras fork:** `dmu_redact.c` is **not present** in
> `zfs-2.4.4/module/zfs/` (confirmed by listing). The redaction surface is
> `dsl_dataset_redact` (C `dsl_dataset.c`) + the `DRR_REDACT` record. The
> `dmu_redact` scope in this doc is the *block-freeing semantics* (the
> post-redact free), not a separate C file port.

---

## 3. Scope

**In scope:**

1. **DDT on-disk format** — the `ddt_zap` (the ZAP-backed DDT table) + the
   `bpobj` (the DDT entry's block list). The `ddt_key_t`/`ddt_entry_t`
   on-disk layout (the `ddt_t` in `include/sys/ddt.h`).
2. **The `dedup` transform** — block dedup on write: the `zfs_dedup` gate
   (the `dedup=on` dataset property, the `ddt_lookup` before write, the
   `ddt_insert` after). The `dedup` property (already in `dsl/prop.rs:671`)
   now actually *gates*.
3. **`zpool ddt` stat/history + histogram** — the `ddt_stats.c` surface (the
   `zpool ddt stat` / `zpool ddt history` / `zpool ddt` CLI), the
   `ddt_stats_t` + the histogram.
4. **Dedup quota** — `ddt_dedupquota_check` (C `ddt.c`) + the `dedupquota`
   dataset property surface (`zfs set dedupquota`).
5. **DDT scrub phase** — wire the `scn_ddt_class_max` / `scn_ddt_bookmark` /
   `scn_ddt_object` fields into the scan state machine (the P3.14 ✅ scan
   engine gets the DDT phase).
6. **`dmu_redact` (the block-freeing half)** — the post-redact block free
   (the `dsl_dataset_redact` semantics, the `DRR_REDACT` receive→free is
   already done per 25_02 Step 4 / P3.21).
7. **Tests** (see §5).

**Out of scope:**

- The DDT **dedup-log** (`ddt_log.c`) — a *performance* feature (the dedup
  log is a write-behind optimization); document it as a deferred perf item
  (the dedup is correct without it). The `ddt_log` is the 25_12 (ARC/DMU
  perf) territory if it's ever wanted.
- The **special-top DDT** (the DDT table on the `special` class, the
  `spa_add_special` `special_ddt` case) — 25_04's special-class routing is
  the substrate; the DDT-on-special is a C detail (document it, the
  normal-class DDT is the MVP parity).
- The DDT **`zpool ddt` `-v` / `--verbose`** column set — the basic stat
  surface is the parity; the verbose columns are a C detail (document it).

---

## 4. Steps (in order)

### Step 1 — DDT on-disk format (the `ddt_zap` + `bpobj`)

- **What:** the DDT table is a ZAP (`ddt_zap.c`) keyed by `ddt_key_t`
  (the checksum + size + the `ddt_key_t` in `include/sys/ddt.h`), each entry
  a `ddt_entry_t` (the reference count + the block list). The block list is
  a BPobj (`bpobj.c`). Port the `ddt_zap` (the ZAP table) + the `bpobj`
  (the entry backing). The `ddt_key_t`/`ddt_entry_t` on-disk layout is ABI
  (the `ddt_t` in `ddt.h` — pin it with a golden-offset test, the P0.1
  model).
- **Where:** `crates/oxidefs-zfs/src/ddt/` (the `Ddt` core → the
  `DdtZap` on-disk format), `crates/oxidefs-zfs/src/bpobj.rs` (the BPobj
  substrate — verify present; if not, port it from `bpobj.c`),
  `crates/oxidefs-zfs/src/dmu/` (the DDT object in the MOS, the `ddt` object
  id).
- **ABI pin:** a golden-offset test for the `ddt_key_t` / `ddt_entry_t` /
  the ZAP entry layout (the P0.1 `abi_probe.c` model, the D4 golden-offset
  test).
- **Tests:** a DDT-create + insert + lookup + remove round-trip (the ZAP
  table persists across a reopen); a DDT-entry BPobj round-trip (the block
  list persists); a crash-restart test (the DDT survives a kill -9 +
  re-import).

### Step 2 — the `dedup` transform (block dedup on write)

- **What:** the `zfs_dedup` gate. On a `dedup=on` dataset write: the
  `ddt_lookup` (is this block already in the DDT? → reference the existing
  block, `ddt_insert` the refcount) before the write, the `ddt_insert` (the
  refcount + the block) after. The `dedup` property (already in
  `dsl/prop.rs:671`) now actually *gates* the transform.
- **Where:** `crates/oxidefs-zfs/src/zfsfs/fs/data.rs` (the write path —
  the `Zfs::write` / the block write, the dedup gate),
  `crates/oxidefs-zfs/src/ddt/` (the `ddt_lookup`/`ddt_insert`),
  `crates/oxidefs-zfs/src/dsl/prop.rs` (the `dedup` property gate — the
  :671 entry).
- **Interaction with salted checksums (P1.15 ✅):** the DDT key is the
  *checksum* — the salted-checksum path (the `cksum_salt`, `arc/mod.rs:313`)
  is the substrate; the dedup key uses the *computed* checksum (the salt
  threaded, P1.15 ✅). Pin it.
- **Tests:** a dedup=on pool shares blocks (byte-identical writes → one
  backing block — verify via the file-backed vdev, the block count drops);
  a dedup=off pool does not (the control); the `dedup` property gate (a
  `dedup=on` dataset dedups, a `dedup=off` does not).

### Step 3 — `zpool ddt` stat/history + histogram

- **What:** the `ddt_stats.c` surface. The `zpool ddt stat` / `zpool ddt
  history` / `zpool ddt` CLI (the `opool ddt` verb). The `ddt_stats_t` (the
  histogram + the `zpool_dtd_*` ioctls). The `zpool ddt` column set (the
  `ddt_stats_t` in `include/sys/ddt.h`).
- **Where:** `crates/oxidefs-zfs/src/ddt/` (the `ddt_stats` — the existing
  `DdtStats` core, `12.01` §0.2), `commands/opool/src/` (the `ddt` verb),
  `oxidefs-server/src/` (the `SpaPool::ddt_stats` engine verb),
  `oxidefs-kmod-adapter/src/dispatch.rs` (the `ZFS_IOC_POOL_DDT_*` ioctls, if
  registered).
- **Tests:** a `zpool ddt` stat parity (live-C oracle — C's `zpool ddt`
  output vs OX's `opool ddt`, byte-diff the column set); a histogram pin (the
  DDT histogram is populated).

### Step 4 — dedup quota

- **What:** `ddt_dedupquota_check` (C `ddt.c`) + the `dedupquota` dataset
  property surface (`zfs set dedupquota`). The `dsl_dir_dedupquota` (C
  `dsl_dir.c`) — the per-dataset dedup budget. The EDQUOT on a
  dedup-quota-exceeded write.
- **Where:** `crates/oxidefs-zfs/src/ddt/` (the `dedupquota_check`),
  `crates/oxidefs-zfs/src/dsl/` (the `dedupquota` property + the
  `dsl_dir_dedupquota`), `crates/oxidefs-zfs/src/zfsfs/fs/data.rs` (the
  write-path gate — the EDQUOT).
- **Tests:** a dedup-quota EDQUOT test (a `dedupquota`-set dataset, a
  dedup=on write that exceeds the quota → EDQUOT; the quota-clear
  re-mits); a `zfs set dedupquota` round-trip.

### Step 5 — DDT scrub phase

- **What:** wire the `scn_ddt_class_max` / `scn_ddt_bookmark` /
  `scn_ddt_object` fields (already carried through the `DslScanPhys`,
  P3.14 ✅) into the scan state machine (the `dsl_scan` port, P3.14 ✅). The
  DDT phase in the scan loop (the `dsl_scan_visit_bp_dedup` model). The
  `zpool scrub` on a `dedup=on` pool reports the DDT phase.
- **Where:** `crates/oxidefs-zfs/src/dsl/scan.rs` (the scan loop — the DDT
  phase), `crates/oxidefs-zfs/src/spa/scan.rs` (the `scn_ddt_*` fields —
  already present, P3.14 ✅).
- **Tests:** a DDT scrub phase pin (the scan reports the DDT phase on a
  `dedup=on` pool — the `scn_ddt_class_max` is set; the scan completes);
  the existing scrub tests (P1.46 ✅) stay green.

### Step 6 — `dmu_redact` (the block-freeing half)

- **What:** the post-redact block free (the `dsl_dataset_redact` semantics,
  the `DRR_REDACT` receive→free is already done per 25_02 Step 4 / P3.21).
  The `dmu_redact` = the block-freeing on redaction (the post-redact blocks
  are freed, the pre-redact blocks are kept).
- **Where:** `crates/oxidefs-zfs/src/dsl/dataset.rs` (the `@redact` snap,
  the `dsl_dataset_redact`), `crates/oxidefs-zfs/src/dmu/` (the block
  freeing — the `free_object` path, the `dmu/objset.rs` `free_object`
  ✅), `crates/oxidefs-zfs/src/dmu/sendrecv/` (the `DRR_REDACT` — 25_02
  Step 4).
- **Tests:** a redact block-free pin (a `@redact` snap → the post-redact
  blocks are freed, the pre-redact blocks are kept; the `zpool ddt` stat
  reflects the free).

### Step 7 — no-regression gate

- **What:** the 1482-test `oxidefs-zfs` lib net, the scrub tests (P1.46 ✅),
  the salted-checksum tests (P1.15 ✅), and the existing `dedup` property
  tests all stay green. The DDT is *additive* (a new object type in the MOS
  + the write-path gate) — the existing paths are unchanged.
- **Where:** the full `cargo test --workspace` + the `tests/parity/` harness.

---

## 5. Green gate

- **L4:** the DDT-create round-trip, the dedup=on block-sharing test, the
  `zpool ddt` stat parity, the dedup-quota EDQUOT test, the DDT scrub phase
  pin, the redact block-free pin — all green.
- **L1:** a `dedup=on` pool, created by OxideFS, is importable by stock C
  2.4.4 (the `zpool ddt` shows the DDT table, the dedup'd data is
  `md5`-identical) — the O-matrix domain (add the DDT row).
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (C imports + `zpool ddt` + reads the OX `dedup=on` pool) — the safe primary
  bar, `timeout`-bounded. The **zfs→oxide** direction (OX imports a C
  `dedup=on` pool) — the HAZARD leg, `--dangerous-ox2z` gated. **Import
  tolerance:** a C-persisted DDT pool is decoded (the header + the ZAP table
  are read); a `dedup=on` *dataset* on an imported pool is
  **accept-and-dedup** (the DDT table is reused) or **refuse-with-C-text**
  if the full decode is too large — the decision is made in Step 1 (recommend
  **decode the header + the ZAP table**, the `dedup=on` dataset is the
  MVP-parity target).
- **Regression net:** the 1482-test lib net + the scrub + salted-checksum
  tests stay green (Step 7).
- **Register closure:** `95_` P3.6 / P3.7 / P3.13 (the `dmu_redact` half) →
  `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the DDT on-disk format drifts from C (a byte-level ZAP/BPobj delta) | the `ddt_key_t`/`ddt_entry_t` layout is ABI-pinned (Step 1's golden-offset test, the P0.1 model); the `ddt_zap` + `bpobj` are C-verified (`ddt_zap.c` + `bpobj.c`). |
| the dedup transform breaks the salted-checksum path (the DDT key is the checksum) | the dedup key uses the *computed* checksum (the salt threaded, P1.15 ✅ — the substrate); the interaction is pinned in Step 2. |
| a `dedup=on` write that should dedup doesn't (the `dedup` property gate is not wired) | the `dedup` property is already in `dsl/prop.rs:671` — Step 2 wires it to the transform; the dedup=on/off control test pins it. |
| the DDT scrub phase is a new scan branch (a scan regression) | the `scn_ddt_*` fields are already carried (P3.14 ✅); the DDT phase is *additive* to the scan loop (Step 5); the existing scrub tests (P1.46 ✅) are the regression net. |
| the dedup quota is a new budget check (a false EDQUOT) | the `dedupquota_check` is a *separate* surface (the `dedupquota` property, not the `quota` surface); the EDQUOT test (Step 4) pins the gate + the quota-clear re-mit. |
| the `dmu_redact` block-free frees a block a survivor references (the free-after-promote class of bug) | the redact free uses the birth-gated `free_object` (25_01's substrate, ✅); the redact block-free pin (Step 6) + the 25_01 free-after-promote tests are the regression net. |

---

## 7. Cross-references

- `12.01_PLAN_LAYER_01_zio.md` — §0.2 (the DDT core ✅, the
  persistence/quota/histogram deferred), R8 (the DDT roadmap).
- `12.05_PLAN_LAYER_05_zap.md` — the ZAP substrate (P0.7 ✅, the DDT ZAP is
  on it).
- `17_PLAN_K7.md` — §2.2 (the DDT scrub phase, "Left for K7-3"), the scan
  engine (P3.14 ✅).
- `95_MISSING_FEATURES_PRIORITY.md` — P3.6 / P3.7 / P3.13 (the rows retired
  here), P1.15 (the salted-checksum substrate).
- `14.16_PLAN_parity_ops_matrix.md` — Wedge discipline, the live-C bars,
  the import-tolerance decision.
- **25_01** (K5 COW) — the birth-gated `free_object` substrate the
  `dmu_redact` block-free reuses.
- **25_02** (send/recv) — the `DRR_REDACT` record (25_02 Step 4) + the
  redact send (this doc's Step 6 is the block-freeing half).
- **25_04** (pool plane) — the `DMU_OT_SPECIAL` special-class routing (the
  DDT-on-special-top case, cross-referenced).
- **25_12** (ARC/DMU perf) — the `ddt_log` (the dedup-log perf feature, the
  deferred item here).
