# 95 — Missing Features, Priority-Ordered (with blockers)

> **Consolidated register of every feature NOT yet implemented**, extracted from
> the 28 PLAN documents, plus **important ZFS capabilities that do not appear in
> any plan** and are added here at their appropriate priority position.
>
> Derived 2026-10-07 from: `00_PLAN_Workspace`, `01_PARITY`, `02/03` (binary
> compat / test harness), `10–63` (K0–K9 + layer plans L1–L9), `43` (missing
> algorithms), `44` (kmod engine), `45` (kmod tunables), `63` (vdev types),
> `70/80/90` (unit tests / opool CLI / missing tests), `FINDINGS_LAYER_09_zvol`.
>
> **DONE work is intentionally excluded** — Phases 0–3, K0, K1, ZIO (L1),
> SPA MVP (single/mirror/labels/txg), ARC MVP, DMU MVP, ZVOL core, VDEV-1/6,
> and the K5/K6/K7 items already green are **not** listed. This is the
> not-yet-done register only. See [What is already done](#what-is-already-done-boundary--not-to-do).
>
> **2026-10-08 re-review:** the register was re-verified against the actual
> code. Rows implemented after the 2026-10-07 derivation are now marked
> `✅ done` in their Status cell (evidence: git log 2026-10-07…08 + code
> inspection). Stale `missing`/`pending` statuses where partial code now
> exists were corrected to `partial`.

---

## How to read this

**Priority scale** (derived from the plans' own dependency DAG, *not* calendar
order — higher = must land before the lower tiers can be correct):

| Tier | Meaning |
|------|---------|
| **P0** | **Blocking foundations** — the critical-path root; nothing above runs without it. |
| **P1** | **Core operations** — the main MVP feature surface (datasets, snapshots, send/recv, scrub, vdev data path). |
| **P2** | **Interop, kernel module, CLI/property completeness, security** — cross-backend parity, Phase-4 kernel module, full CLI/property surface, and the security features (encryption). |
| **P3** | **Extended / advanced ZFS features** — in-plan but "deferred", post-MVP. |
| **P4** | **Out-of-scope / niche / cross-platform** — explicitly excluded or tracked separately. |

**Status markers:** `pending` (planned, not started) · `partial` (some done,
some left) · `deferred` (in-plan but punted) · `✅ done` (implemented —
verified against code on 2026-10-08) · **`🆕 absent`** (does **not** appear
in any of the 28 PLAN docs — added by this register).

**"Unblocks"** lists what the item gates downstream. Every row cites its source
doc; `🆕` rows cite the *nearest* in-plan item they slot against.

---

## The critical path (dependency DAG)

```mermaid
flowchart TD
    D4["DMU D4 — ABI golden offsets (dnode 512B / blkptr 128B / objset_phys 4096B)"]
    SM["On-disk metaslab space map (space_map_t + space_reftree)"]
    D123["DMU D1/D2/D3 — real objset header + metaslab alloc + txg-driven commit"]
    K8a["K8a — persist a ZFS-format MOS + set ub_rootbp (hard prereq for ALL cross-backend interop)"]
    ZAP["ZAP (L5)"]
    SA["sa — attribute engine"]
    ZIL["ZIL (L6) — intent log commit/replay"]
    DSL["DSL (L7) — pool/dataset/dir/prop/sync/deadlist"]
    ARC["ARC wiring — write-back + dmu_tx dirty integration"]
    K4["K4 — datasets: create/destroy/mount+I/O, get/set, rename, allow, quotas"]
    K5["K5 — snapshot/clone/promote, birth-gated free, shared-block accounting"]
    K6["K6 — send/recv (wire-struct → dmu_send/recv)"]
    RAIDZ["RAID-Z vdev (VDEV-2)"]
    K7["K7 — scrub/resilver + vdev add/attach/replace"]
    K8["K8 — interop I01/I02 + K8b hardening"]
    K9["K9 — import hardening (G3 write / G4 id-hole reuse)"]
    KMOD["KMOD engine E0–E5 (Phase-4 kernel module)"]
    REST["KMOD tunables (45) + opool CLI (80) + vdev types (63) + ZPL/ZVOL surface + encryption"]

    D4 --> D123
    SM --> D123
    D123 --> K8a
    D123 --> ZAP
    ZAP --> SA
    ZAP --> DSL
    D123 --> ZIL
    ZIL --> DSL
    ARC --> DSL
    SA --> DSL
    DSL --> K4
    K4 --> K5
    K5 --> K6
    K5 --> RAIDZ
    K6 --> K7
    RAIDZ --> K7
    K7 --> K8
    K8 --> K9
    K8 --> KMOD
    KMOD --> REST
```

---

## Blockers first — the recruit map

> **Read this to decide what to recruit for.** Two lists: the **sequential
> spine** (the critical path — one owner, in order) and the **recruitable tail**
> (independent — a recruit can start any of them today, without waiting on the
> spine). Derived 2026-10-13 from the register below + the K-series commit
> status (K9 G3.1 `f4ce061` / G3.2 `74d2343` already landed).
>
> **Bottom line: recruiting would help.** Not every job is behind a blocker —
> the critical path is a *short* sequential spine, and most of the long tail is
> independent. Keep the spine on the main line; recruit the tail. (If the tail
> were fully gated, recruiting would not help — it is not.)

### The sequential spine (blockers — one owner, in this order)

| Rank | Item (register #) | What it is | Gates (unblocks) | Why it's a blocker |
|---|---|---|---|---|
| 1 | **A→B data-plane** (P2.7 → K9 G3.3) | Mount/drive the dataset's ZPL **over the pool vdev** (C layout), not a standalone vdev. **G3.1** (dnode-array write-back) + **G3.2** (free/destroy in C form) + **G3.3** (data-plane wiring: I1–I3 C znode read/write + `zpl_mount_in_pool` / `ofs fs` routing) are all ✅ done; **B→A C-read interop is green** (`52a34b3`/`c1ad163`/`260fe5f`); the k4 A→B write gate's **supervised live run is green (2026-11-16)** — `K4_A2B_ONLY=1 k4_matrix.sh` 18 passed / 0 failed / 0 invalid on a throwaway `k4a2b` pool | P1.47 (K7 A→B interop), the k4 A→B write gate, the A→B half of P2.1 (I01/I02) | **RESOLVED (2026-11-16)** — the A→B data plane is landed (the in-pool mount drives the `Zfs` engine over the ARC/`Objset` via `zpl_mount_in_pool`), B→A C-read interop is green end-to-end, and the supervised live run of the k4 A→B gate (`k4_matrix.sh`) passed 18/18 — the spine item is fully closed |
| 2 | **K5 shared-block / COW** (P1.18 / P1.19 / P1.22) | birth-gated free + clone COW + clone destroy, wired through the DSL (the DMU primitives are built + tested; the DSL is still on the MVP copy model) | P2.1 (I01/I02 full interop), the X05 cross-backend row (a documented SKIP), correct snapshot/clone space | the copy model diverges from C's reference-counted blocks; cross-backend snapshot/clone parity needs the COW model |
| 3 | **K8a-class ZPL layout** | ZPL dnode/bonus layout (C: `MASTER_NODE` SA dnode; oxide: plain) | P2.1 (I01/I02), X05 | a cross-backend mount of one backend's dataset by the other fails on the znode layout |
| 4 | **KMOD engine E0–E5** (P2.11–P2.16) | the Phase-4 kernel-module engine over real `Spa` | E1 needs E0, E2 needs E1, … (strictly sequential) | the kmod is the production surface; each half depends on the previous |
| 5 | **Salted checksums on the data path** (P1.15) | wire the pool's 32-byte salt (MOS pool-dir ZAP `DMU_POOL_CHECKSUM_SALT`) into the ZIO so `skein`/`edonr`/`blake3` compute + verify (the pure-Rust primitives are done; the salt is not plumbed into `zio.rs`) | salted-checksum dataset parity, dedup (P3.6), cross-backend `checksum=`/`dedup` interop | with no salt on the data path the salted digests are wrong, so C datasets with those checksums do not verify |

### The recruitable tail (parallelizable — NOT behind the spine)

Independent items a recruit can start **today** without waiting on the spine:

| Item (register #) | Scope | Notes |
|---|---|---|
| **P2.4** — README quickstart | build / load / run MVP ops on both backends | pure docs, zero coupling |
| **P2.5** — CI for the parity harness | `make parity [BACKEND=…]` + a CI workflow | infra, zero coupling |
| **P2.6** — Fuzzing | nvlist codec + `zfs_cmd_t` size invariance | test infra, zero coupling |
| **P2.3** — `zpool status` error states | OFFLINE/FAULTED/degraded field-for-field | CLI rendering, independent |
| **P1.35** — `zbookmark_serialize/deserialize` + resume-token checksum | ✅ done — X04 resume cross-backend green 2026-10-15 (`ofs send -t` + `receive -s` + resume receive) | send/recv, independent |
| **P1.51** — free-after-promote semantics (the K5 I3 claim vs. the birth-gated free) | a promote-aware free gate (the sidecar gate advanced to the promote txg) + the record-vs-sidecar head/clone reconciliation | K5 data-plane fix, independent of the spine (not needed for #3–#5); the I3 green bar stays green |
| **P2.29** — DRAID + `dspare` | static map + 1 spare; VDEV-2 is ✅ done | vdev type, independent |
| **P2.34 / P2.35** — ZPL ACL / xattr | `zfs_acl` / xattr ZAP; `sa` is ✅ done | ZPL surface, independent |
| **P3.1–P3.5** — SLOG / L2ARC / special vdevs / checkpoint / errlog-history | the in-plan deferred long tail | each independent |
| **Encryption** (🆕) | `zfs key` command + `encryption`/`keyformat`/`keylocation` wiring (AES/HKDF primitives done) | CLI/property surface is independent; the per-block apply/verify needs spine #5's salt |

> **Ordering caveat:** the tail is *not* blocked by the spine, but two items are
> *behind spine #5* (the salt): **dedup (P3.6)** and the **encrypted-replication**
> half of encryption. Everything else in the tail is fully independent.
>
> **How to recruit:** assign each recruit one tail row (they're disjoint in
> write-scope: docs / CI / fuzzing / CLI / ZAP / vdev / ZPL / the P3 tail), and
> keep the main line on spine #1 (A→B data-plane) → #2 (K5 COW) → #3 (ZPL layout)
> → #4 (KMOD) → #5 (salt). A new hand unblocking any of the spine rows does not
> help, because each is gated on the one before it.

---

## P0 — Blocking foundations

The root of the DAG. The plans themselves name these as "first", "biggest single
blocker", and "PREREQUISITE, not the tail".

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P0.1 | **ABI golden-offset test** — pin `dnode_phys_t` (512 B), `blkptr_t` (128 B), `dmu_objset_phys_t` (4096 B) in a shared `abi_probe.c`; `DnodePhys` field positions were "assumed, not verified" (now pinned by the golden oracle) | dmu | ✅ done | "the single highest-value test to add **first**"; "unblocks everything else by making the on-disk format testable" | **Unblocks** every on-disk parity gate (§6.2/§6.3) | 34 §8.2 D4, §6.2; 35 U15 |
| P0.2 | **Real `dmu_objset_phys_t` (4096 B) durable header** — the 4096 B `ObjsetPhys` (ABI-pinned) is the durable MOS header, assembled + persisted on every sync (`DslPool::sync` → `assemble_mos_root`, `ub_rootbp` refresh); the custom `OXDMU412` `DmuSuperblock` envelope remains the B→A test-pool model (tracked, no plan yet) | dmu | ✅ done (at the DSL/MOS level) | S3 critical path | needs D2, D3; **unblocks** ZAP/DSL persistence | 34 §8.2 D1 |
| P0.3 | **Allocate through Layer-2 `metaslab`** — was own `DmuSpace` bump allocator with blkptrs carrying constant `vdev: 0` ("would mis-route on a mirror") | dmu/spa | ✅ done | S3; "is not the parity path" | needs D1; **unblocks** mirror data path | 34 §8.2 D2 |
| P0.4 | **Real txg-driven commit** (`dmu_tx_commit → dsl_pool_sync → … → spa_sync`) — MVP used to bypass the txg engine + label commit | dmu/spa | ✅ done | S3; "the DMU now writes OpenZFS-readable pools" | needs C2, D1, D2; **unblocks** K4/K5/K6 | 34 §8.2 D3 |
| P0.5 | **On-disk metaslab space map** — `space_map_t` + `space_reftree`; was in-memory only (`Metaslab::sync` a no-op — the DMU layer now persists space maps on commit) | spa/metaslab | ✅ done | SPA §13.1 **#2**; "the **biggest single blocker** to writing data and reading it back across a restart" | needs DMU/ZAP (L4/L5); **unblocks** pool restart/import | 32 §13.1 #2, §13.3 |
| P0.6 | **K8a — persist a ZFS-format MOS + set `ub_rootbp`** (Steps 1–5: MOS meta dnode obj 0, pool-state/config/metaslab ZAPs, MOS on every txg commit, import read path, close K2 gate-3 panic) | pool/on-disk | ✅ done | "a **PREREQUISITE, not the tail**"; "must be merged **BEFORE K3 cross-backend import & before I01/I02**"; builds on K0+K2 only | **Unblocks** I01/I02, P06 reverse import, all cross-backend send/recv (X), K6-12 | 41 §2; 02 item 6; 30 gate-3 |
| P0.7 | **ZAP (L5)** — create/leaf/micro dictionary, fat-leaf overflow, cursors, name normalization — normalization completed 2026-10-10 (see P1.12) | zap | ✅ done | "Prerequisite for `sa` overflow and Layer 7 (dataset names, pool config)" | needs D1, D3; **unblocks** sa, DSL, pool config | 34 §8.3 E2; 39 step 5; 35 |
| P0.8 | **`sa` (attribute engine)** — `sa_setup` / `sa_handle_get` / `sa_lookup` / `sa_update` / `sa_remove` / `sa_byteswap`; the `oxidefs-zfs::sa` module (`sa/abi.rs`, `sa/core.rs`, `sa/mod.rs`) now builds the per-region bonus+spill layouts, registers attrs, persists the master ZAP (registry + layouts), reads/writes attrs, and byteswaps — with a test suite (17 tests) covering the ZNODE legacy round-trip, the dedicated-SA bonus + byteswap, and the spill path | dmu/sa | ✅ done (2026-10-10) | "Without `sa`, K4 D02/D03 (dataset get/set) and K4 D04 (znode metadata) **cannot work**" | needs ZAP (L5); **unblocks** K4 get/set/znode, ZPL ACL/xattr | 34 §8.3 E1; `oxidefs/crates/oxidefs-zfs/src/sa/` |
| P0.9 | **ZIL (L6)** — intent-log commit/replay, `Replay` vector table — "needed for `fsync`/`O_SYNC` correctness (K4)" — commit/replay + Replay vector table built, driven from dataset sync | zil | ✅ done | 39 build step 6; E3 | needs C2, D3; **unblocks** K4 D04 sync, ZPL durability | 34 §8.3 E3; 39 §1/§2 |
| P0.10 | **DSL (L7)** — pool/dataset/dir/prop/sync/deadlist/bookmark/userhold — "K4 D01–D03, K5, K6 all dispatch through DSL" — pool/dataset/dir/prop/sync/deadlist/bookmark/userhold built | dsl | ✅ done | 39 build step 8; E4 | needs sa, ZAP, ZIL, D1, D3; **unblocks** K4/K5/K6 | 34 §8.3 E4; 39 §2 |
| P0.11 | **ARC wiring** — write-back + `dmu_tx` dirty-buffer/commit-ordering; ARC as the read/write target of DMU `dbuf` (ARC is now the DMU dbuf read/write target) | arc/dmu | ✅ done | "blocked on Layers 4/5/7"; "critical path is Layer 4 → Layer 5 → Layer 7" | needs DMU, ZAP, DSL | 33 §0.3, §0.4 |
| P0.12 | **Multi-dnode `dmu_tx`** (`dmu_tx_hold_write/append/free/zap/bonus/space`, `dmu_tx_assign/try_assign/wait` over an open txg) — now a real multi-dnode `Tx` + per-dnode `DnodeHold` (pointer-identity keyed, one `Dnode` per object): holds over *many* dnodes of one objset (`THT_NEWOBJECT`/`WRITE`/`FREE`/`BONUS`/`SPACE`), commit across dnodes in one crash-consistent sync (per dnode data → interior → record, then superblock last), abort releasing all holds; `THT_ZAP/CLONE/APPEND/SPILL` + slot-queue deferred (MVP semantics documented in the module docs) | dmu | ✅ done | C2: "Required for any real dataset write (many objects per tx) and for ZIL/DSL sync-task commit" | needs C1 (done); **unblocks** D3, K4/K5/K6 | 34 §8.1 C2 |
| P0.13 | **`dn_birth` / `dn_free_txg` persisted & consulted** — per-block birth persisted in the blkptr (`blk_birth_word[1]`) + consulted for free-gating (`block_kill` / `free_object`); dnode-level `dn_free_txg` / `dn_allocated_txg` stay in-memory (C-faithful: `dnode_phys_t` has no such fields), and `dnode_sync` now enforces the C `freeing_dnode` + first-alloc gates (zeroed record, no block (re)serialization, `dn_used` → record) | dmu | ✅ done | D6: "Without it, **S01/S02/X01 cannot pass**" | needs D1, D3; **unblocks** K5 snap/clone + K6 send | 34 §8.2 D6 |

---

## P1 — Core operations

The main MVP feature surface. Order follows the K4 → K5 → K6 → K7 gate chain.

### K4 — Datasets (create/destroy/mount/I-O, properties, delegation, quotas)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P1.1 | **Dataset create/destroy/list + mount/unmount + I/O** (D01–D04) | dataset | ✅ done | K4 D01–D04; "K4 base" | needs P0 (DSL/ZAP/sa); **unblocks** K5, K6 | 50 §2; 39 |
| P1.2 | **Dataset rename** (incl. snapshot tag, `-r`, cross-dataset → EXDEV) | dataset | ✅ done (2026-10-13: head + snapshot tag (incl. the abbreviated target forms) + recursive `-r`; the C `-p`/`-u` flags remain unexposed) | K4 D05 | K4 base | 50 §5.13; evidence: `dsl/rename.rs` (`dsl_rename_snapshot` + 8 tests), `commands/ofs/src/rename.rs` (C gate order + byte-parity wordings, 5 e2e tests), `tests/parity/d05_rename.sh` (D05 PASS both backends vs. live 2.4.4) |
| P1.3 | **Property set/get/inherit** (`zfs_check_settable` port; inheritance ds→parent→pool→default; `-r`; `-S` set-to-received) | dataset | ✅ done (2026-10-13: the set/get surface + the ds→parent→pool→default inheritance chain for `ofs get` (the `inherited from <origin>` render) + the full C `zfs inherit` CLI with `-r` (recursive) and `-S` (set-to-received) — the C `zfs_do_inherit` gate order (readonly → non-inheritable / no-received → received `volsize`/`version` → invalid property) byte-pinned against live OpenZFS 2.4.4, incl. the non-recursive type-invalid error (rc1) vs. the recursive silent-skip (rc0) and the snapshot-head skip) | K4 D06; `-S` received-*value* resolution is the **K6** surface (the `-S` gate / revert wordings are done here; the actual received props are P1.37, ✅ done) | K4 base; `-S` received values need K6 (P1.37, done) | 50 §5.14–5.16; evidence: `commands/ofs/src/inherit.rs` (C `zfs_do_inherit` gate order + byte-parity wordings, `-r` recursive type-invalid/snapshot-head skip), `commands/ofs/tests/inherit.rs` (9 integration tests), `get_set/get.rs` (chain via `prop_chain` + `PropertyRow.origin`), `get_full.rs` (origin pins), `tests/parity/d06_properties.sh` (+ `assert_first_line` in `lib.sh`) |
| P1.4 | **Hold / release / `zfs holds` listing** (incl. recursive `-r`) | snapshot | ✅ done | K4 D07 / K5 D12–D14 (gate S04/S05) | needs K5 D6 (`@tag`) | 50 §5.17; 60 §8 |
| P1.5 | **Allow / unallow** (delegation records, `dsl/deleg.rs`; runtime ACL enforcement is *not* in MVP) | dataset | ✅ done | K4 D08 | K4 base | 50 §5.18 |
| P1.6 | **`zfs upgrade`** (feature-flag list; "largely a no-op in the MVP") | pool | ✅ done | K4 D09 | K3 pool core | 50 §5.19 |
| P1.7 | **Quota introspection** — userspace/groupspace/projectspace (`userquota` ZAP obj 101/102…; per-uid/gid/projid counters) + per-inode `security.zfs.projectid` xattr | dataset/quota | **partial** — **projid (SA layer + zfsfs set/get slice 1 + `ofs project -s/-g` CLI slice 2) and userspace/groupspace introspection (slice 3) + objused/objquota object counters (slice 4) done; quota enforcement done (P1.8 slice; EDQUOT on write / truncate growth / chown (chown = byte or object quota, C `zfs_id_overquota`))**. `SA_ZPL_PROJID` registered as a dynamic SA attr + set/get proven on a `DMU_OT_SA` object (C `z_is_sa`/`zfs_sa_upgrade` model; test `sa_object_carries_projid_alongside_legacy_zpl`). zfsfs surface: `Zfs::set_projid`/`get_projid` read/write the zfsfs-native `ZnodeRecord.zn_projid` field (record 120 → 128 B; `0` = unset) — proven by `set_get_projid_roundtrip` / `set_projid_rejects_directory` / `set_get_projid_missing_zoid` / `set_projid_survives_crash_reopen`. The D10 `ofs project` CLI landed in slice 2: `ofs project -s <dataset>/<file> <id>` / `-g` routes the engine `Zfs` to `Zfs::set_projid`/`get_projid` (silent on set, prints the bare value on get; `0` = unset) — proven by `zpl_project_id_survives_remount` + `split_dataset_file_splits_at_last_slash`. Fixed along the way: SA `build_layouts` `rm_spill` now gated on a prior spill (the dnode spill slot overlaps the last 128 B of the bonus). Slice 3: `Zfs::set_user_quota`/`set_group_quota`/`get_user_quota`/`get_group_quota`/`user_used`/`group_used` + a new `ZfsHeader.quota_obj` (240 → 248 B) + 16-byte `QuotaRecord` (`user_limit`/`group_limit`) — proven by `set_get_user_quota_roundtrip` / `set_get_group_quota_roundtrip` / `user_and_group_used_sum_owned_file_sizes` / `quota_survives_crash_reopen` + the `ofs` `userspace`/`groupspace` CLI (C's 6-column `type name used quota objused objquota` output). Slice 4: `Zfs::set_user_objquota`/`set_group_objquota`/`get_user_objquota`/`get_group_objquota`/`user_objused`/`group_objused` + a 32-byte `QuotaRecord` (`user_limit`/`group_limit`/`user_objquota`/`group_objquota`) — proven by `objquota_set_get_roundtrip_preserves_sibling_fields` / `user_and_group_objused_count_live_znodes`. Enforcement (P1.8, done): `Zfs::write` / `Zfs::truncate` (growth) / `Zfs::setattr` (chown/chgrp to an over-quota owner) reject with `Error::QuotaExceeded` (EDQUOT, C `zfs_id_overblockquota` semantics — proven by `write_rejected_once_user_quota_reached` / `write_rejected_once_group_quota_reached` / `write_allowed_when_quota_absent_or_cleared` / `truncate_growth_rejected_when_owner_over_quota` / `setattr_chown_rejected_when_new_owner_over_quota` / `setattr_chown_rejected_when_new_owner_over_objquota` / `write_and_create_not_gated_by_objquota_c_parity`). Slice 5: `ofs set`/`ofs get` quota-property routing — the 12 `userquota@`/`groupquota@`/`...objquota@`/`...used@` prefixes classify in `get_set/quota.rs` (C `zfs_userquota_prop_t` order), `set` runs C's gate order (open → invalid owner → readonly → project ENOTSUP → bad value, all rc 255), `get` resolves the rows from the ZPL (source `local`; the fetch-failure row `-`/`-` for an undecodable owner / the project family), and `0` renders `none` on a settable family but `0B`/`0` on the counters (C `zfs_prop_get_userquota`) — proven by `set_get_quota_roundtrip` / `set_quota_gate_wording` / `get_quota_wording`. The project family is out of scope (C's ENOTSUP/readonly wordings on `set`, the `-`/`-` row on `get` — the documented MVP behavior). The dataset `quota=` ENOSPC is **done (P1.8: `Zfs::set_dataset_quota` + `Zfs::write`/`truncate` gate on the dataset's used space → ENOSPC)**; the `d10_userquota.sh` parity-harness port is **done (2026-10-11)** (D10 PASS on both backends; D01–D11 series restored in `tests/parity/run.sh`) | K4 D10; "most complex of the K4 additions"; "if SA is not yet complete, D10 is marked **INVAL**" | SA-layer projid + zfsfs set/get + `ofs project` CLI ✅ (slices 1+2); userspace/groupspace set/get + used-per-owner ✅ (slice 3, `ofs userspace`/`groupspace`); objused/objquota object counters ✅ (slice 4: set/get objquota + used-object count per owner); quota enforcement ✅ (P1.8 slice: EDQUOT on write / truncate growth / chown); `ofs set`/`ofs get` quota-property routing ✅ (slice 5: `userquota@N`/`groupquota@N`/`userobjquota@N`/`groupobjquota@N` + `*used@N` counters, C `zfs_valid_proplist` / `zfs_prop_get_userquota` semantics); remaining the project family (no MVP counterpart) (the dataset `quota=` ENOSPC half is done — see P1.8) | 50 §5.21/5.22; 2026-10-11 |
| P1.8 | **Quota *enforcement*** (set `quota=` + `ENOSPC` fires at hold, not commit) | dmu/quota | ✅ done — **user/group quota enforcement DONE** (EDQUOT on `Zfs::write` / `truncate` growth / `setattr` chown; the chown check covers byte **or** object quota, C `zfs_id_overquota`; `create`/`mkdir` ungated + write loop byte-only = C parity); **the dataset `quota=` ENOSPC half done** (`Zfs::set_dataset_quota` → `ObjsetRecord.quota`; `Zfs::write`/`truncate` gate a size-growing write on the dataset's used space → `Error::NoSpaceLeft` (ENOSPC); the plain `quota` DSL prop is the get/set surface, mirrored onto the ZPL — proven by `write_rejected_when_dataset_quota_would_be_overshot` / `dataset_quota_clear_readmits_writes` / `truncate_growth_refused_when_dataset_quota_would_be_overshot` + the `ofs` CLI `set_get_dataset_quota_roundtrip`); **P2.46/P2.47's `set` gates done (2026-10-11)**: the `reservation=` pool-space hold (`space_available()` subtracts it; the set gate is `value > space_available()` → C ENOSPC `size is greater than available space`; C-style `none`/nicenum render; `0` accepted — C's `quota=0` gate does not cover `reservation`) + the two `quota` set gates (C's value-decode gate: a parsed `0` is refused — `use 'none' to disable quota/refquota`, only `none` clears; C `dsl_dataset_set_refquota_check`: a non-zero quota below the used space is refused — `size is less than current used or reserved space`; `none` bypasses the used-space check) + the `refquota`/`refreservation` siblings (P2.47: the same gates/render, own records; `refquota` record + gates only) — proven by the `ofs` CLI's `set_reservation_roundtrip` / `set_quota_below_used_gate` / `set_refquota_roundtrip` / `set_refquota_below_used_gate` / `set_refreservation_roundtrip` + the D06/D10 parity pins; **P2.48's reporting surface done (2026-10-11)** — the `available=` display (`zfs list AVAIL` / `zfs get available`) now reflects the holds via C `dsl_get_available` (slop floor + dir walk + `refreservation` headroom + `refquota` cap; the holds roll up into the parent's `used`), while the write gate `space_available()` stays the **separate** untouched surface (C `reservations_used` vs `dsl_get_available`) | C3: "ENOSPC must fire at hold, not commit" | needs P0.3 (metaslab budget) — user/group: none (done); the dataset `quota=` half is done at the ZPL level (no P0.3 needed for the feature); **C3's deeper pool-budget reservation-at-hold is ✅ done (2026-10-11)** — `dmu_tx_hold_write`/`count_write` accounting on the `Tx` + `Tx::try_assign`/`assign` reserve against the pool budget before commit (C `dsl_dir_tempreserve_space` pool-root branch), ENOSPC fires at assign time, the reservation is in flight (`DmuSuperblock::tempreserved`, C `Σ dd_tempreserved`) until `Tx::commit`/`Tx::abort` releases it — see 34 §8.1 C3 | 34 §8.1 C3; 30 §1.3 (K2 out of scope); 50 §5.21; 2026-10-11 |
| P1.9 | **ZIL crash-consistency port** (`zil.c` minimal) — else "crash semantics differ" is documented | zil/dataset | ✅ done | K4 §2 risk; "or crash-semantics difference documented in README" | small; K4 | 50 §2; 41 §5 |
| P1.10 | **`dnode_try_claim` real semantics** (MVP "always succeeds for overwrites" → now a real gate; quota accounting deferred) | dmu | partial (MVP) | C4: "K5 snap/clone and K6 send/recv rely on `try_claim`" | needs C2 | 34 §8.1 C4 |
| P1.11 | **`dmu_free_long_range` / `dmu_free_long_object`** (MVP `free_range` only holes level-0 blocks) — `dmu_free_long_range`/`_object` ports now exist | dmu | partial | C7: "K4 D04 (unlink) and K5 (snapshot-then-unlink) both need it" | needs C2, C3 | 34 §8.1 C7 |
| P1.12 | **Unicode NFC name normalization** (`u8_textprep`; `normflags != 0` → `NotSupported`) — ported 2026-10-10: `zap::norm` (NFD/NFC/NFKD/NFKC + CI-upper compare, `zap_normalize`) + `norm_data` tables from the C header + `normflags` wiring in `Zap::create`/`create_claim`/open; C-oracle parity gate `u8_textprep_oracle` (132-line corpus vs. the real `u8_textprep.c`) plus 11 new ZAP-layer tests (`normalized_table_matches_both_forms`, `normalized_table_survives_the_micro_fat_upgrade`, `byte_exact_table_distinguishes_normalized_forms`, …) | zap | ✅ done | S6 deferred; K8 parity (non-ASCII names) | was: K4 gates ASCII-only today | 35 §0.2 U1 |
| P1.13 | **`sa` overflow** — implemented in the `sa` engine (P0.8). The C overflow is a DMU **spill block** (`sa_resize_spill` → `dbuf_spill_set_blksz`), now ported with exact sizing parity: `size == 0 → SPA_MINBLOCKSIZE` (512), `> SPA_OLD_MAXBLOCKSIZE` (128 KiB) → C `EFBIG` (→ `InvalidArgument`), else `P2ROUNDUP(size, 512)` — verified against the real C 2.4.4 `sa.c` + `sys/fs/zfs.h` (2026-10-10). The “ZAP as `sa` spill” / `SA_LAYOUT_ZFS` / `ZFS_SA_ZPL_*` wording does not exist in C 2.4.4 (zero matches in `module/`+`include/`); the EFBIG rejection fires before any write so a too-large update leaves the object intact. New test `sa_spill_block_sized_to_content` (512 B floor + 1024 → 2048 B growth + EFBIG) | zap/sa | ✅ done | K4 D02/D03/D04 (dataset get/set, znode metadata) | was: R6 in critical path | 35 U13 |
| P1.14 | **Wire FUSE / CLI to the engine** (CLIs now drive the real engine; FUSE daemon still uses the mock registry) | integration | partial | E5; gate §2 | needs P0.10 (DSL) | 34 §0, §8.3 E5 |
| P1.15 | **Checksum I/O-path wiring** — salted checksums (skein512/edonr/blake3) "recognized-and-rejected"; pool salt never reaches the block pointer | zio/arc | partial | R4: "the keyed digests need the pool salt, which is outside the ZIO/ARC data path (DSL L7)" | needs DSL salt plumbing | 31 §9 R4; 33 §0.3 #4 |
| P1.16 | **`zstd` in the `no_std` build** (was std-only `zstd-pure-rs`; now the no_std `oxidefs-zstd` crate, wired into the transform path) | zio | ✅ done | R5 | `no_std` codec port | 31 STATUS/R5 |
| P1.17 | **ZIL async commit** (`zil_commit_writer` thread + waiters) — a **P2 perf** item, **not a K0–K6 gate** (this row's own gate column: “P2.7; K7+ perf”; 36 §0.3 #7 sits under “P2 — perf / K7+”). C’s `zil_commit_writer` (2.4.4 `zil.c:3410`) is built on kernel `cv_init`/`cv_wait`/`cv_broadcast` + a real async ZIO + concurrent commit waiters; the `oxidefs-zfs` core is `no_std` and keeps the commit path **synchronous / single-threaded by design** (36 §0.4 #7 “no threads in the core”; §0.4 #9 MVP “synchronous commit”; `lib.rs` L23), and the executor is sync (`z.execute`). The commit path is already correct (durable-write-before-callback — `commit_single_itx_durable`), so the only delta is concurrency, which needs a `std`-thread + condition-variable + async-ZIO substrate the core deliberately does not have | zil | **P2** (not a P1 gate; blocked by the core’s sync/no-threads MVP design) | P2.7; K7+ perf | — (no K0–K6 gate; a concurrency/perf concern only) | 36 §0.3 #7, §0.4 #7/#9; 2.4.4 `zil.c` |
| P1.50 | **User properties** — colon-delimited user props (C `ZPROP_USERPROP`; `zfs_prop_user`: every char is `zprop_valid_char` = `a-z0-9-_.:` **and** at least one `:`) across `ofs set` / `ofs get` / `ofs inherit` — stored as `DslPropValue::String` with source `local` (no serialization change: `DslProps` serializes all map entries) | dataset/prop | ✅ done (2026-10-13: a valid user prop round-trips — silent set, source `local`; unset is the `-`/`-` row — one set on the pool root reads `inherited from <pool>` for a child (C walks the `spa` level), on a filesystem, a volume, **and** a head's snapshot (the OLD-layout snapshot now chains to its head via `dd_parent_obj`, C `dd_parent_obj` = the head's dnode); `inherit` clears it per-dataset and is **not type-gated** (fs and vol), the `set` gates (`string` value + `len >= 256` → `property name '<prop>' is too long`; no-colon / invalid char → `invalid property '<prop>'`, both rc 255), `get` invalid name → rc 2 `bad property list`, `inherit` invalid name → rc 2 `invalid property` + usage, and `get all` **includes** the chain-visible user props appended after the registry rows (C-probed) — all byte-pinned against live OpenZFS 2.4.4; one documented divergence: C lists multiple user props in per-level ZAP insertion order, the engine in name order) | K4 D06 — the last open item of the full D06 gate | K4 base (P1.3's set/get/inherit surface) | 50 §5.14–5.16; evidence: `dsl/prop.rs` (`user_prop_valid` / `user_prop_too_long` / `USERPROP_MAXLEN` = C `ZAP_MAXNAMELEN` 256; `user_prop_resolve` the chain walk; `DslProps::user_prop_names`), `dsl/pool.rs` (`snapshot_old` sets `dd_parent_obj` = the head's dsobj), `get_set/set.rs` (the user-prop branch + too-long gate), `get_set/get.rs` (`parse_prop_list` accepts user props), `commands/ofs/src/inherit.rs` (type-gate bypass for valid user props), `engine.rs` (`prop_chain` user-prop chain resolution + `get_properties` `all` expansion), `commands/ofs/tests/user_props.rs` (10 e2e tests), `tests/parity/d06_properties.sh` (`shared_userprop_pins`) |

### K5 — Snapshots / clones / promote

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P1.18 | **Birth-gated block free** (`dnode_block_kill`, shared-aware `dnode_free_object`) — "free_all/free_range free unconditionally" | dmu/dnode | partial (DMU `Dnode::block_kill` birth-gated + `free_object` shared-aware built + tested (`block_kill_is_birth_gated` / `free_object_keeps_shared_blocks_and_reclaims_unique`); DSL destroy still on the MVP copy model — the shared-aware wiring is a documented deviation, tracked to K8a) | K5 D1; sequencing step 1 | **unblocks** snapshot-destroy reclaim + clone-destroy | 60 §3 D1 |
| P1.19 | **Clone mechanics** (`dnode_sync_clone` / `block_remapped` / `block_claim` + `DNODE_CLONE*` + COW) — "none of these exist in `dmu/dnode.rs`" | dmu/dnode | partial (DMU COW primitives built + tested (`Dnode::block_remapped` regular + embedded-LZ4, `block_claim`; `block_remapped_cows_*` / `block_claim_transfers_ownership`); DSL clone still on the MVP copy model — the COW wiring is a documented deviation, tracked to K8a) | K5 D2; "D (DMU) before E (DSL), E before F (engine/CLI)" | **unblocks** clone/promote/COW | 60 §3 D2 |
| P1.20 | **Shared-block space accounting** (`block_born/kill/remapped`) + `usedsnap`/`usedrefreserv`/`usedchild` props | dsl/prop | ✅ done (D3.3/D3.4: `DslPool::diduse_block`/`unduse_block`/`remap_block` + the ZPL `SpaceSink` charge points; clone writes charge the clone's own dir per C `dsl_dataset_apply_deltas` / `dsl_dir_diduse_transfer_space_impl`; `usedrefreserv` stays `0` — the MVP does not model the C refreservation charge/consume (`dsl_dataset_snapshot_sync_impl` etc.)) | K5 D3 | **unblocks** S02 `list -o` parity + correct ENOSPC for clones | 60 §3 D3; 60 §2.4 status (done) |
| P1.21 | **Snapshot/clone/promote DSL ops** (`dsl_dataset_snapshot/_clone/_promote`, `destroy_snaps`, `snap_lookup/remove`) | dsl | ✅ done | K5 D4 | needs D6 + D1/D2; **unblocks** all of S01–S03 | 60 §3 D4 |
| P1.22 | **Clone destroy path** + `dsl_deadlist_clone` (`remove_clones_key`, `clone_destroy_assert`, `async_clone_destroy`) | dsl/destroy | partial (clone destroy + ref-release done; no async_clone_destroy) | K5 D5 | **unblocks** clone/origin destroy interplay | 60 §3 D5 |
| P1.23 | **Snapshot name resolution (`@tag`)** in `DslPool` (was "datasets-only") | dsl/pool | ✅ done | K5 D6 | **unblocks** hold/release/clone/destroy by name | 60 §3 D6 |
| P1.24 | **Engine + control-plane routing** — replace fake `SafeDataset` stubs; add `Pool::snapshot/destroy_snapshot/clone/promote` verbs | engine/control | ✅ done (D7.2: `Pool` verbs existed; control-plane snapshot/clone/snapshot-list now route to `engine::Pool` via injected `FuseContext` engine root, data-model fallback preserved) | K5 D7 | needs D1–D4; **unblocks** CLI verbs reaching the engine | 60 §3 D7 |
| P1.25 | **`ofs promote`** + destroy `@tag`/`@*` + multi-snapshot failure reporting (was: "`promote` missing; destroy dataset-only") | cli | ✅ done | K5 D8; gate S02/S03 | needs D7 | 60 §3 D8 |
| P1.26 | **ZPL clone root** (clone must be mountable; `Zilog::zero_zil`) | zpl | ✅ done | K5 D11 | needs D4; **unblocks** S02 "modify clone; origin unchanged" | 60 §3 D11 |
| P1.27 | **Recursive snapshot (`zfs snapshot -r`)** | snapshot | ✅ done | K5 D15; gate S06 | needs D12 `descendants_of` helper | 60 §8 |
| P1.28 | **Defer destroy (`zfs destroy -d`)** | snapshot/destroy | partial (flag-accept + route done, S07 PASS both backends 2026-10-11; true deferred reclamation out of MVP, gated on D5) | K5 D16; gate S07; "true deferred reclamation out of MVP" | flag-accept OK; true parity gated on D5 | 60 §8 |
| P1.51 | **Free-after-promote semantics (the I3 claim vs. the birth-gated free)** — the I3 promote claim advances the shared blocks' birth to the promote txg (**above** the gate the destroy path's `free_object_gated` uses to *leak* them, frozen at clone creation = the origin snapshot's `ds_creation_txg`), erasing the sharing signal: post-promote, a destroy of **either** side frees a block the other still references (old head = the `Ok(None)` real-vdev path — its identity objects are not in the `taken` set; promoted head = the descriptor path `free_sidecar_objects`) → data loss in the surviving dataset. A **free-after-promote** gap, not a promote gap (the I3 green bar — claim + reads-unchanged + no movement — stays green). The fix is a promote-aware free gate (the sidecar's gate advanced to the promote txg at promote time + the old head's clone-ness sidecar carrying the promote txg as its gate) and the related **record-vs-sidecar head/clone reconciliation** (post-promote the promoted head is descriptor-owned — `kind=Clone`, `origin` pointing at the old head, directionally inverted vs. the DSL record — while the old head owns the holder vdev; `cleanup_destroyed` already anticipates both shapes) | engine/dsl | 🆕 absent (identified 2026-11-18 in the I3 review; the I3 green bar deliberately excludes free-after-promote) | K5 follow-up (an I4 candidate); **not** on the spine (independent of #3–#5) | **Unblocks** safe destroy of a promote/origin pair; a precondition for cross-backend promote-destroy parity (the X-series) | 14.17 §4 I3 known-gap note; `engine/datasets.rs` `cleanup_destroyed` L163–L226 / `free_sidecar_objects` L232 / `Pool::promote` L1163; `dmu/dnode/clone.rs` `block_kill` L198–L219 / `free_object` L233–L254 / `claim_shared_blocks`; `dmu/objset.rs` `free_object_gated` L708 / `claim_object` |

### K6 — Send / receive

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P1.29 | **Wire-struct rebuild** — all 12 `drr*` record mirrors + `zfs_cmd_t` verified field-for-field against OpenZFS 2.4.4 `sys/zfs_ioctl.h` via the real-header golden probe (`tests/abi/abi_probe.c` `#include <sys/zfs_ioctl.h>`, strict probe↔golden↔mirror compare); the 2026-09-25 audit claims ("344 B", "9 of 13 drifted") do not hold against the actual tree — the fields it called missing/absent don't exist in / do exist in the C 2.4.4 header, and `drr_begin` = 304 B in both (`2026-10-10` re-verification). Legacy `ZpoolSendmsg`/`ZfsSendmsg` documented as OxideFS-internal (absent from C 2.4.4; K6-1 "fix-or-document" item) | wire/ABI | ✅ done (verified 2026-10-10) | K6-1; "**Nothing else starts before this is green**" | **unblocks** all of X01–X04 (green cross-backend since 2026-10-07, P1.40) | 61 §3 K6-1, §4; evidence: `tests/abi` 23/23, cabi.rs layout tests |
| P1.30 | **`RawFdIo` POSIX fd streaming** (EINTR retry, EPIPE/EOF) — "trait + in-memory backend only; no concrete raw-fd impl" | fdio | ✅ done | K6-2 | **unblocks** send/recv I/O end-to-end | 61 §3 K6-2 |
| P1.31 | **`dmu_send.c` port** (begin/progress/end/object/data/embedded/freeobjects/checksum/resume) | dmu/send | ✅ done | K6-3; "absent" | needs K6-1 + K5 seams; **unblocks** X01/X02/X03 | 61 §3 K6-3 |
| P1.32 | **DMU read-only traversal** (level/blkid iteration, embedded/LZ4 extraction, bonus/spill read) | dmu/dnode | ✅ done | K6-4; "no read-only traversal API" | **unblocks** K6-3 | 61 §3 K6-4 |
| P1.33 | **`dmu_recv.c` port** (parse/begin/progress/end/rollback + record dispatch) | dmu/recv | ✅ done | K6-5; "absent" | needs K6-1/2 + K6-6 + K5; **unblocks** all receive | 61 §3 K6-5 |
| P1.34 | **Receive write path** (`dmu_write` w/ txg, `dmu_write_byref`, freeobjects, spill + embedded) | dmu | partial | K6-6; "`dmu_write_byref` absent" | **unblocks** X03 raw receive | 61 §3 K6-6 |
| P1.35 | **`zbookmark_serialize/deserialize`** + resume-token checksum | core/zbookmark | ✅ done | K6-7; resume token encode/decode + `receive_resume_token` property + `send -t` / `receive -s` engine+CLI; X04 resume cross-backend green (2026-10-15) | **unblocks** X04 resume (cross-backend) | 61 §3 K6-7; `oxidefs_zfs::resume`, `x04_force_resume.sh` |
| P1.36 | **Bookmarks (`dsl_bookmark.c`)** — "no-op callback slots" | dsl | deferred | K6-8; "scope-verified against C resume path first" | **unblocks** X04 (only the resume-path pieces) | 61 §3 K6-8 |
| P1.37 | **Received-property family** (`dsl_prop_get_received` / `dsl_prop_hasrecvd`) + `deactivate_feature` | dsl/prop | ✅ done | K6-9 | **unblocks** X03 replicate | 61 §3 K6-9 |
| P1.38 | **Engine verbs** (`Pool::send`/`receive`) + real `IocCmd::SendNew` path — "print-only stubs"; `SendProgress`/`SendSpace → NotSupported` | engine/control | ✅ done | K6-10 | needs K6-2…K6-5 | 61 §3 K6-10 |
| P1.39 | **CLI streaming** (`ofs send`→stdout, `ofs receive`←stdin, `-t` token) + **fix `cmd_receive` `cmd_num: ZFS_IOC_SEND` bug** (must be `ZFS_IOC_RECEIVE`) | cli | ✅ done | K6-11; "the constant not even imported" | needs K6-10; **unblocks** all X gates | 61 §3 K6-11 |
| P1.40 | **Harness X01–X04 cross-backend rows (both directions)** — was "oxide→zfs receives rc 0 but mount fails" (ZPL dnode/bonus layout divergence); oxide-leg rows now green in `tests/parity/results/summary.tsv` (2026-10-07) | tests/interop | ✅ done | K6-12; "Unblocked when the ZPL on-disk layout converges" | K8a-class (ZPL layout) | 61 §3 K6-12 |
| P1.41 | **ZAP cursor serialize** (`zap_cursor_serialize` / `from_serialized`) | zap | ✅ done | K6-14; "verify first; likely K8 parity" | possibly X03 (replicate `snapnames` walk) | 61 §3 K6-14; 35 U3 |

### K7 — Scrub / resilver / vdev mutation

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P1.42 | **`vdev add`** (config + identity; own allocatable address space + metaslab array growth deferred) | vdev/pool | ✅ done | K7-4 | K7 base | 62 §2.4 |
| P1.43 | **`vdev attach`** (single→mirror; MVP plain 2-leg) | vdev/pool | ✅ done | K7-5; "after K7-5's attach base is green" | K7-4 | 62 §2.5; 63 VDEV-4 |
| P1.44 | **`vdev replace`** (full `replacing` vdev node; MVP avoids it) | vdev/pool | deferred | K7-6; "VDEV-4 does not ship until V-D7 is green" | needs K7 DTL range set + scan + attach | 62 §2.6; 63 VDEV-4 |
| P1.45 | **Scrub pause/resume (`-p`/`-r`)** — implemented end-to-end (2026-10-10): `DslScan::{pause, resume, scrubbing, is_paused_scrub}` + in-memory `pass_scrub_pause`/`_spent_paused` (never in `scn_phys` — C `DSF_SCRUB_PAUSED`, `dsl_scan.h:78`; **no `DSS_SUSPENDED` state exists** in C 2.4.4, so the "SUSPENDED for pause" audit claim was wrong); `Spa::{scrub_pause, scrub_resume}`; `SpaPool::{pause_scrub, resume_scrub}`; `opool scrub -p/-r` now routed to the engine. Pause guards `ENOENT` (not scrubbing) / `EBUSY` (already paused) then stamps the pause time; resume is a silent no-op that folds the interval into the spent time; both surface via `pss_pass_scrub_pause`/`_spent_paused` (the CLI detects a pause via `pss_pass_scrub_pause != 0`). Verified vs C `dsl_scan.c:1366-1440` + `dsl_scan.h` (2026-10-10) | scrub/cli | ✅ done | K7-9; "MVP tracks only the SCRUB scan verb" → now tracks pause/resume too | was: `bail "not supported by the engine"`; 3 `scan.rs` tests + 1 `spa/mod.rs` + 1 `spa_engine.rs` (all green) | 62 §2.9 |
| P1.46 | **Full-pool (dataset) scrub corruption→repair** (P07 oxide leg) ✅ done (2026-10-16) — root cause was **traversal scope**, not the repair machinery: `gather_scan_blocks` enumerated only the MOS objset, so a corrupted file-data block was never visited; now it iterates MOS + every dataset data objset via the new read-only `DslPool::open_objset_for_scan` (cloned sb; B→A lazy records built from `ds_bp` when absent — scrub-safe, `&self`). The P07 oxide gate is green: ONE confirmed file-data block corrupted on leg A → `opool scrub -w` rc 0 → the block byte-identical to leg B's good copy in the durable backing file, md5 intact, second scrub clean. Harness note: the engine places 4 KiB blocks at **512B-aligned (not 4K-aligned)** offsets and interleaves free space, so the gate locates the block by its bytes (first 4 KiB of the random ref, hex-located with one O(n) pass) and verifies that single block — a region byte-compare and a 4K-grid scan both fail. `run.sh`: `run_x oxide P07` → `run_d` (no longer self-SKIPs) | scrub/repair | ✅ done | K7-10 (P07); cited K7-D4/D5 (retired — the repair was never the missing piece) | acceptance test `scrub_repairs_a_corrupted_dataset_block_and_is_clean_on_rescan` + the P07 harness (both backends) | 62 §2.3/§2.10 |
| P1.47 | **A→B interop half** (scrub repair-writes, `vdev add`/`attach` on a C-origin pool) — "SKIPPED (K9-G3)" | interop/scrub | pending | K7-11; §4 gate 4 | **K9 G3** (dnode slot free-list + meta-dnode maintenance) | 62 §2.11, §3 K7-D3 |
| P1.48 | **`replacing` / per-txg scan slicing / mid-resilver fan-out / fresh-leg write wiring** | scan/resilver | partial (per-txg scan slicing done; replacing/fan-out/fresh-leg absent) | K7-6 scope; "full engine-verb work (K7-7+)" | — | 62 §2.5–§2.7 |

### RAID-Z (most common production topology after mirror)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P1.49 | **RAID-Z (`raidz`/`raidz2`/`raidz3`)** — parity 1–3; `raidz_math.rs` + `raidz.rs` rewrite + `Spa::create` spec + `status -v` | vdev-types | ✅ done (V-D4 gang reconstruction + V-D6 per-top metaslabs remain deferred) | SPA §13.1 **#3** "most common production topology after mirror"; VDEV-2 (was EINVAL placeholder) | V-D3 golden vectors (C oracle); V-D4 gang parity reconstruction deferred; V-D6 per-top metaslabs | 32 §13.1 #3; 63 VDEV-2 |

---

## P2 — Interop, kernel module, CLI/property completeness, security

### K8 — Cross-backend interop + hardening

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.1 | **I01 / I02 — full interop A↔B** (create/mirror/datasets/snap/clone/md5 → export → import → I/O → scrub → destroy round-trip) | interop | **BLOCKED** | K8 §1 dep graph "K0–K7 + **K8a**"; "without it, I01/I02 panic the kernel at MOS load" | **K8a (P0.6) + K4–K7** | 41 §1/§3/§5; 03 |
| P2.2 | **errno/message parity sweep** — enforce `ENOSYS`/`ENOTSUP` + identical text at the ioctl boundary for everything out of scope | interop/cli | partial (NotSupported boundary done; parity sweep pending) | K8b #1 | **K0–K7 all green** | 41 §3 |
| P2.3 | **`zpool status` error states** (OFFLINE/FAULTED/degraded) field-for-field | pool/status/cli | partial (states render; not field-for-field) | K8b #2 | K0–K7 | 41 §3 |
| P2.4 | **README quickstart** (build, load, run MVP ops on both backends) | docs | pending | K8b #3; = K8 §4 gate item 6 | K0–K7 | 41 §3/§4 |
| P2.5 | **CI for the parity harness** (`make parity [BACKEND=…] [--interop]`) | ci | partial (`make parity` targets done; no CI workflow) | K8b #4 | K0–K7 | 41 §3 |
| P2.6 | **Fuzzing** (nvlist codec + `zfs_cmd_t` size invariance) | wire/tests | pending | K8b #5 | K0–K7 | 41 §3 |

### K9 — Import hardening

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.7 | **A→B write path** — the **create** (MOS) half, the **data-write** half, and the **free/destroy** half are all ✅ done: create (`a_to_b_write_path_creates_and_syncs_a_dataset`), G3.1 dnode-array write-back (`f4ce061`; `a_to_b_write_path_writes_a_data_block_to_a_dataset`), G3.2 object-free + dataset-destroy in C form (`74d2343`; `a_to_b_write_path_frees_and_destroys_a_dataset`). The **data-plane wiring (G3.3)** is now ✅ done — the in-pool mount drives the dataset's ZPL **over the pool vdev** (C layout) via `zpl_mount_in_pool` / `ofs fs` routing (`419666c`); **B→A C-read interop is green** (`52a34b3`/`c1ad163`/`260fe5f`). The **supervised live run of the k4 A→B write gate** (`tests/parity/k4_matrix.sh`) is ✅ **done (2026-11-16)** — `K4_A2B_ONLY=1` on a throwaway `k4a2b` pool: 18 passed / 0 failed / 0 invalid | import/write | ✅ done (create + data-write + free/destroy + **G3.3 data-plane wiring** + the **k4 A→B live gate green 2026-11-16**) | K9 G3 (P1 feature); "extend with G3's write gate before calling it done" | **unblocks** K7 A→B interop (P1.47) + the A→B half of P2.1 | 42 §3.7 G3 (plan 2026-10-11); `f4ce061`/`74d2343` |
| P2.8 | **id-allocation hole reuse** (`dmu_object_alloc`; import used to seed `max_objid + 1`) | import/id | ✅ done | K9 G4; "NOT MET (G4)" = gate 4 | — | 42 §3.10 G4 |
| P2.9 | **Log space-map state + weighted metaslab allocation** | space-map | deferred | K9 G5 (P2, "add a conformance note + a decode-acceptance test, do not implement") | — | 42 §3.11 G5 |
| P2.10 | **Dataset bonus `ds_referenced_bytes`/`ds_compressed_bytes`/`ds_uncompressed_bytes`** (was 0 by design) | dataset bonus | ✅ done | §3.9 "Known open" | — | 42 §3.9 |

### Phase-4 kernel module (44)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.11 | **E0 — `compat` layer + full-closure linkage + kernel backends** (`BlockIo`/`sync`/`time`/`log`/`mem`/`fdio`) + `#[global_allocator]` kmalloc + routing — "⚠️ **biggest risk**" | kmod-engine | partial (compat layer + rlib linkage done — `oxidefs.ko` builds; engine handlers unwired) | E0; "the last missing half" | prereq K1 (green); fallbacks (vendor-flatten / C FFI) | 44 §1, §2 |
| P2.12 | **E1 — in-kernel `OxidefsContext` + `zfs_cmd_t` (13744 B) wire + pool ops over real `Spa`** (every K1 handler currently → `ENOSYS`) | kmod-engine | pending | E1 | needs E0 | 44 §2 |
| P2.13 | **E2 — ZPL data plane + ZIL commit/replay wired to kernel `BlockIo`** (`flush` = durable) | kmod-engine | pending | E2 (after E1) | needs E1 | 44 §2 |
| P2.14 | **E3 — ZVOL block I/O** (`create_volume` + `volume_read/write`) | kmod-engine | pending | E3 (after E2) | needs E2 | 44 §2 |
| P2.15 | **E4 — `send`/`receive` to a user fd + `pool_scrub`** | kmod-engine | pending ("stretch") | E4 | needs `fdio` (E0.2) | 44 §2 |
| P2.16 | **E5 — full errno table parity + lock-order/concurrency stress + `make matrix` on 6.18/6.19/7.x** | kmod-engine/hardening | pending | E5 (Phase 5, final gate) | all of E0–E3 | 44 §2 |
| P2.17 | **12 ioc codes parked as `ENOSYS`/`ENOTTY`/`ENOTSUP`** — `ObjsetZplProps`, `ObjToStats`, `SendProgress`, `SendSpace`, `PoolScan`, `PoolFreeze`, `PoolUpgrade`, `PoolGetHistory`, `VdevDetach`, `VdevSetPath`, `VdevSetFru`, `SpaceSnaps` | kmod/control | partial (stubs) | §2.4 "until a phase lands them" | various phases | 44 §2.4 |

### Kernel tunables (45)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.18 | **Tunable ABI + 7 MVP ARC knobs** (`zfs_arc_max/min/sys_free/meta_limit/…`) | tunables/arc | ✅ done | Phase 1; "Depends on: nothing. Blocks: 2, 3" | — | 45 Phase 1 |
| P2.19 | **`params_arc.c` + sysfs + engine threading** (`/sys/module/oxidefs/parameters/…`) | tunables/kmod | partial (C-shim proven on 2 knobs; ARC knobs not yet in sysfs) | Phase 2; "Depends on: Phase 1. Blocks: 3" | Phase 1; engine port in 44 | 45 Phase 2 |
| P2.20 | **Codegen 334 scalar knobs + 36 custom setters** (incl. top-5 `zfs_arc_*`, `zfs_active_allocator`, `zfs_raidz_impl`) | tunables | ✅ done | Phase 3a/3b; "the C-shim pattern must be proven on 7 knobs before codegen emits 334" | Phase 2 | 45 Phase 3 |
| P2.21 | **17 `spl`-module tunables + load-time default override + `--list-tunables` CLI** | tunables/spl | partial (17 spl specs codegen'd; `--list-tunables` CLI + load-time override pending) | Phase 4 | 3b | 45 Phase 4 |

### opool CLI completion (80) — foundation Phase A first

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.22 | **Phase A — 14 missing `IocCmd` variants** (`PoolCheckpoint`, `PoolDiscardCheckpoint`, `PoolInitialize`, `PoolTrim`, `PoolPrefetch`, `PoolReguid`, `PoolReopen`, `PoolSync`, `PoolWait`, `PoolCondense`, `PoolDdtPrune`, `VdevSplit`, `Clear`, `ErrorLog`) | cli/ioctl | ✅ done | "Must come **before Phases B–G**" | **unblocks** B–G | 80 |
| P2.23 | **Phase B — `version` / `get` / `set` / `online` / `offline` / `clear` / `reopen` / `reguid` / `sync`** | cli | ✅ done | Phase B | Phase A (for new IocCmds) | 80 |
| P2.24 | **Phase C — `add` / `remove` / `attach` / `detach` / `replace` / `labelclear` / `split`** (mirror-only; `-R` import out of scope) | cli | ✅ done (all 7: `add`/`remove`/`attach`/`detach`/`replace`/`labelclear`/`split` — engine `Spa` verbs + CLI `cmd_*`; `detach` collapses a 2-leg mirror to one disk; `remove` drops an added top, renumbers later tops, frees the leaves' labels; `replace` swaps a mirror leg in place; `split` carves leg[1] of a 2-leg mirror into a new pool (fresh name/guid, `ub_rootbp` re-stamped from the post-detach MOS root) — all survive export→re-import; unit + bridge + CLI integration verified) | Phase C | Phase A | 80 |
| P2.25 | **Phase D — scrub flags / `resilver` / `trim` / `initialize` / `condense` / `prefetch` / `ddtprune`** | cli | ✅ done (CLI verbs + wire descriptor; engine `PoolTrim`/`PoolInitialize`/`PoolCondense`/`PoolPrefetch`/`PoolDdtPrune` still `NotSupported`) | Phase D | Phase A | 80 |
| P2.26 | **Phase E — `iostat` / `status` flags / `list` flags / `events` / `wait`** | cli | partial — `wait` ✅ (CLI verb + wire descriptor; engine `PoolWait` still `NotSupported`); `iostat` / `events` / `status`+`list` flags still missing | Phase E | Phase A; `events -f` blocked by absent kernel event-stream fd | 80 |
| P2.27 | **Phase F — `checkpoint` (incl. `-d` discard / `-w` wait) / `upgrade` / `history`** | cli | ✅ done (CLI verbs + wire descriptor; engine `PoolCheckpoint`/`PoolDiscardCheckpoint`/`PoolUpgrade`/`PoolGetHistory` still `NotSupported`) | Phase F | Phase A | 80 |
| P2.28 | **Phase G — `create`/`import`/`export` flag completion** (`-R altroot`, `-x`, `-l load-keys`, `-m`, `-F`, `-o prop=val`) | cli | ✅ done (CLI flags + wire payload: create `-R`/`-m`, import `-R`/`-x`/`-l`/`-o`, export `-R`/`-x`/`-l`; engine flag *behavior* — altroot/exclude/load-keys/mntopts — still unimplemented) | Phase G ("Low complexity") | Phase A | 80 |

### Vdev types beyond single/mirror (63)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.29 | **DRAID + `dspare`** (static map + 1 spare; group-expansion → "future VDEV-3b") | vdev-types | pending | VDEV-3; "draid rows *are* raidz rows — reuse `raidz.rs` row I/O" | needs VDEV-2 (P1.49) | 63 VDEV-3 |
| P2.30 | **`zpool replace`** (`replacing` vdev; `Spa::vdev_replace` rule set, DTL seed, guid-sum) | vdev/pool | pending | VDEV-4; "after K7-5's attach base is green" | V-D7 DTL, V-D11 scan, V-D10 attach, V-D9 states | 63 VDEV-4 |
| P2.31 | **Hot spares** (`spare` vdev, `attach_spare` rules, `spares:` config) | vdev/pool | pending | VDEV-5; "on the VDEV-4 machinery" | needs VDEV-4 | 63 VDEV-5 |
| P2.32 | **Status/config surface** — 11-state names (only 7 today), `spares:`/`log:`/`cache:` sections, raidz/draid labels, DTL display | vdev/cli | partial (7 states + spares/l2cache sections render; 11-state set + DTL display pending) | VDEV-7; "once 2/3/4/5 are rendering something real" | V-D9 states; VDEV-2/3/4/5 | 63 VDEV-7 |
| P2.33 | **Harness P10–P13** (raidz / draid / replace+spares / refusals) + interop legs | tests | partial (P07–P09 legs + pre-P10 interop legs exist; P10–P13 pending) | VDEV-8; phase gate | K5/K6 green (data legs); P10 repair leg needs K7 scrub | 63 VDEV-8 |

### ZPL extended surface (38 §7)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.34 | **ZPL ACL (fuacl/sacl)** — `TX_ACL` itx exist but ACL record + `zfs_acl` ZAP + `sa`/bonus write path not built | zpl | missing | K8; "ACL ops → `ENOSYS`/`ENOTSUP` parity" | needs P0.8 (sa) + `zfs_acl` ZAP | 38 §7.1 |
| P2.35 | **ZPL xattr** — itx exist, xattr ZAP not built | zpl | missing | K8 | needs sa/bonus + xattr ZAP | 38 §7.1 |
| P2.36 | **ZPL hard links** — `dn_nlinks` + parent-dir ZAP duplicate entry | zpl | ✅ done | K8 | needs `dn_nlinks` + ZAP dup-entry + free-on-last-ref | 38 §7.1 |
| P2.37 | **ZPL large files** (`> 96 × dblksz`) — DMU B-tree cap (was `MAX_NLEVELS = 2`) now lifted to 10 with multi-level sync tested | zpl/dmu | ✅ done | "after the DMU cap is lifted" | needs DMU `MAX_NLEVELS` 2→3 + `DmuSpace` + `dnode_sync` order | 38 §7.1 |
| P2.38 | **ZPL reflink / file clone** | zpl | missing | K5 → K6 | needs K5 snapshot/clone + `Zilog::suspend/resume` | 38 §7.1 |
| P2.39 | **ZPL fuid full translation** (obj-4 uid/gid table → local uid) | zpl | partial (1:1 today) | K8 | needs obj-4 table populated + `ZFS_SET_UID/GID` mapping | 38 §7.1 |
| P2.40 | **Directory overflow** (huge dirs beyond one fat leaf) | zpl/zap | ✅ done | "after the ZPL engine is wired" | needs ZPL engine + ZAP fat-leaf overflow | 38 §7.1 |

### ZVOL block-device surface (38 §4.5 / FINDINGS)

| # | Feature | Area | Status | Stated priority / gate | Blockers / unblocks | Source |
|---|---------|------|--------|------------------------|---------------------|---------|
| P2.41 | **Block-device I/O** (`losetup` / kmodule block read/write) — userspace `Volume::read/write` only | zvol | partial (userspace `Volume::read/write` done; kmodule/losetup block path pending) | K8 surface work; "engine surface is the POSIX file tree, not a block device" | needs `oxidefs-kmodule` block R/W **or** the `ofs` dd-backed path | 38 §4.5; FINDINGS D5 |
| P2.42 | **ZIL integration for zvol** (itx vectors) — "No ZIL integration" (zvol is not mounted) | zvol/zil | missing | — | zvol not mounted → no itx vectors | FINDINGS §3 |

### 🔶 ZFS dataset encryption — the key feature missing from every plan (🆕)

> **This is the feature the plans explicitly exclude and the one most worth
> adding.** It is *not* a small flag: the AES block-cipher primitives
> (`aes-{128,192,256}-{gcm,ccm}`, HKDF-SHA512/HMAC-SHA512 key derivation,
> key wrap/unwrap) **are already implemented** (43 T2/T3; 31 R1; 90 §3.7), but
> the **dataset-level encryption feature** — the `encryption` / `keyformat` /
> `keylocation` properties, the `zfs key` command, key inheritance, and the
> per-block apply/verify path — is **absent** and is returned as `ENOSYS`/
> `ENOTSUP` (30 §1.3, 41 §3, 44 §2.10). Only the live `keyformat=keyfile`
> parity row is "gated" (90 §3.7) because the keyfile read path is not yet
> supported.

**Priority:** P2 — it layers on top of the P0/P1 data path (ZIO cipher
primitives done; needs DSL property + DMU dnode-crypt + ARC decrypt + key
management). In a real deployment this is a **security-critical** feature, so
it belongs in the first post-MVP wave, not the long tail.

**What "encryption key options at `zfs create`" means (OpenZFS surface to add):**

| Item | OpenZFS surface | Status in OxideFS |
|------|-----------------|-------------------|
| Enable on create | `zfs create -o encryption=on` | 🆕 absent (returned `ENOTSUP`) |
| Cipher choice | `-o encryption=aes-128-ccm \| aes-256-ccm \| aes-128-gcm \| aes-256-gcm \| aes-192-*` | 🆕 absent as a property (ciphers exist as ZIO primitives, unexposed) |
| **Key format** | `-o keyformat=raw \| hex \| passphrase \| keyfile` | 🆕 absent (only the `keyfile` *test* exists, and it's gated — read path "not yet supported") |
| **Key location** | `-o keylocation=prompt \| file:///path \| env://VAR` | 🆕 absent |
| Key derivation | PBKDF2/HKDF + salt + iteration count (the AES/HKDF code is done; the property wiring is not) | partial (primitives only) |
| **Do not inherit the key** | `zfs create -x key` (child gets an independent key) | 🆕 absent |
| **Key management** | `zfs key add` / `set` / `remove` / `unlock` / `lock` | 🆕 absent (no `zfs key` command at all) |
| Inspect | `zfs get encryption` / `keyformat` / `keylocation` / `key` | 🆕 absent |
| Pool create | `zpool create -O encryption=on -O keyformat=…` | 🆕 absent |
| Load on import/export | `zpool import -l` / `export -l` / `split -l` | 🆕 absent (the `-l` flag is missing from the Phase-G import/export gap, P2.28) |
| Encrypted clone/snapshot/recv | inherited key on clone/snap; `zfs send --raw` + `zfs receive` of encrypted | 🆕 absent (relies on K6 raw send/recv, P1) |
| Per-block apply/verify | `dnode_setbonus_type` crypt + `dbuf_read_verify_dnode_crypt` (DMU), `arc_hdr_decrypt`/`fill_hdr_crypt` (ARC) | deferred (34 §2, 33 §2) |

**Blockers / unblocks:** needs P0 (DSL property, DMU dnode-crypt, ARC decrypt)
+ P1.29–P1.39 (K6 raw send/recv for encrypted replication) + the `zfs key`
command (CLI). **Unblocks** the security parity gate and production adoption.
**Source:** 🆕 added; nearest in-plan anchors 30 §1.3, 41 §3, 44 §2.10, 43 T2/T3,
90 §3.7.

### Other ZFS features absent from the plans, at their priority position (🆕)

| # | Feature (🆕 not in any plan) | Why it matters | Where it lands | Blockers |
|---|------------------------------|----------------|---------------|----------|
| P2.43 | **`zpool findimport`** ✅ done (2026-10-08) — discover importable pools on devices/paths (`opool findimport`, an alias of `tryimport` list-mode) | common admin workflow; `opool import` exists but discovery is missing | P2 (opool CLI) | Phase-A wiring (80) |
| P2.44 | **`zfs iostat`** — per-dataset I/O throughput/latency (only `opool iostat` is planned) | monitoring surface | P2 (CLI, after K7 stats machinery) | K7 scrub/stats + P2.26 |
| P2.45 | **`zpool labels`** ✅ done (2026-10-08) — dump vdev label contents for debugging (`opool labels`; `oxidefs-zfs::vdev::label::vdev_read_all_labels`) | diagnostics | P2 (CLI) | vdev label code (done) |
| P2.46 | **Quota *set* via `zfs set quota=…/reservation=…` + `ENOSPC`** ✅ done (2026-10-11) — `reservation=` pool-space hold (`space_available()` subtracts it; the set gate is C's `size is greater than available space`; C-style `none`/nicenum render; `0` accepted) + the `quota` set gates (`quota=0`/`0K` refused — `use 'none' to disable quota/refquota`; a non-zero quota below the used space refused — `size is less than current used or reserved space`; `none` bypasses and clears) — proven by the `ofs` CLI (quota_props.rs `set_reservation_roundtrip` / `set_quota_below_used_gate`) + the D06/D10 parity pins (K4 D06/D10 do set/get + introspection; enforcement is C3) | data-plane correctness | P1.8 (enforcement) + P1.7 (introspection) | SA layer + DMU hold-time reservation |
| P2.47 | **`refquota=` / `refreservation=`** ✅ done (2026-10-11) — C's siblings of `quota` / `reservation` (`dsl_dataset_set_refquota` / `dsl_dataset_set_refreservation`): the same set-gate wordings (refquota: `quota=0`-style `use 'none'…` + below-used `size is less than current used or reserved space`; refreservation: `size is greater than available space`), C-style `none`/nicenum render, stored in their **own** records (a `refquota` set leaves `quota` untouched and vice versa; both feed `reservations_used()` → `space_available()`). `refquota` carries the DSL record + set-gates only (C's `ds_quota` enforcement field has no MVP counterpart — the ZPL budget is the `quota` surface; documented divergence) — proven by the `ofs` CLI (quota_props.rs `set_refquota_roundtrip` / `set_refquota_below_used_gate` / `set_refreservation_roundtrip`) + the D06 parity pins (both backends byte-identical) | data-plane correctness | P2.46 (quota/reservation surface) | none (record + set-gates; enforcement is C3 — done, see P1.8 / 34 §8.1 C3) |
| P2.48 | **`available=` reporting** ✅ done (2026-10-11) — `zfs list AVAIL` / `zfs get available` (C `dsl_get_available` / `dsl_dir_space_available`) now reflect the P2.46/P2.47 holds: the pool slop floor (`spa_get_slop_space` — HALF THE POOL on small pools) + the per-dataset dir walk (the `quota`/`dd_quota` cap, pool-adjusted-size-capped at the root, `dd_reserved` headroom) + the `refreservation` headroom over the referenced space + the `refquota` cap; a `reservation`/`refreservation` set rolls up into the parent's `used` (C `dsl_dir_diduse_space_impl` — `DD_USED_CHILD_RSRV` / `DD_USED_REFRSRV`, the C `ZFS_DEBUG` breakdown-sum invariant kept), and the child's own `available` is unchanged (the headroom exactly offsets the rollup). The write gate `space_available()` is a **separate** surface (C `reservations_used` vs `dsl_get_available`) and stays untouched; `zfsfs::statfs` stays raw (no dataset context at that layer — documented divergence) — proven by the pool.rs unit tests (`slop_floors_at_half_the_pool_on_small_pools` / `available_root_is_pool_base_minus_root_used` / `child_available_bounded_by_parent_walk` / `reservation_rollup_raises_parent_used_and_caps_available` / `refreservation_rollup_and_headroom` / `refquota_caps_available` / `quota_caps_the_dir_walk` / `reservation_rollup_survives_a_reopen`) + the `ofs` CLI `set_reservation_rolls_up_into_parent_used` + the D06 shared `available` pins (relational raw values, both backends) + the `get_full` table pins | data-plane correctness | P1.8 (gate unchanged; the reporting surface added) + P2.46/P2.47 (the holds) | none (reporting surface; C3's pool-budget reservation-at-hold is ✅ done — see P1.8 / 34 §8.1 C3) |

---

## P3 — Extended / advanced ZFS features (in-plan, deferred)

These **are** in the plans but marked "deferred"/"out of the MVP" — the long tail.

| # | Feature | Area | Status | Stated priority / gate | Blockers | Source |
|---|---------|------|--------|------------------------|----------|---------|
| P3.1 | **SLOG / ZIL-on-SLOG** (`log` vdev + metaslab `log` class; `zil_lwb_flush_*`) | spa/zil | deferred | SPA §13.1 **#6**; "feature parity is future work, not a gate item" | needs ZIL (L6) | 32 §13.1 #6; 63 §1.7; 36 §2 |
| P3.2 | **L2ARC** (`l2cache` vdev; ARC L2) | spa/arc | deferred | SPA §13.1 **#7**; "no ARC L2" (vdev type parity-refusal done) | needs ARC (L3) | 32 §13.1 #7; 63 §5 |
| P3.3 | **special vdevs + `special` class** (`spa_add_special*`, `-o special`, `special_small_blocks`) | spa | deferred | SPA §13.1 **#8**; `DMU_OT_SPECIAL` deferred in DMU | needs metaslab classes | 32 §13.1 #8/§13.9 |
| P3.4 | **checkpoint** (2nd uberblock + DSL rollback; `zpool checkpoint` / `zfs rollback`) | spa/dsl | deferred | SPA §13.1 **#9**; K7-9/80 Phase F | needs DSL (L7) | 32 §13.1 #9; 80 Phase F |
| P3.5 | **errlog / history / feature negotiation** (`spa_errlog*`, `zfs_feature_*`, `zpool history`) | spa/dsl | deferred | SPA §13.1 **#10**; "`zpool history` is stretch" | needs ZAP (L5) + import hardening | 32 §13.1 #10; 80 Phase F |
| P3.6 | **dedup (DDT) persistence** (ZAP-backed durable store; quota; histogram; dedup-log) | zio/ddt | deferred | R8 "Deferred (out of this reference impl)"; "out of scope (MVP)" | needs ZAP (L5) | 31 §9 R8; 33 §3; 44 §2.10 |
| P3.7 | **DDT scrub phase** (`scn_ddt_class_max` / `scn_ddt_bookmark`) | scrub/ddt | missing/unused | K7-2 "Left for K7-3"; "carried through losslessly, unused" | needs DDT (P3.6) | 62 §2.2 |
| P3.8 | **ARC write-back + `dmu_tx` dirty integration** | arc/dmu | partial (dmu_tx dirty-block commit done; no ARC dirty-list write-back) | "MVP is write-through"; "lands with `dmu_tx`" | needs DMU `dmu_tx` (C2) | 33 §0.3 #3 |
| P3.9 | **ARC 2Q** (MRU/MFU/LRU + two ghost lists, `arc_adjust_tunables`) | arc | deferred (perf) | "Optional perf (no parity impact)"; "after the MVP gates are green" | — | 33 §0.3 #5, §4.5 |
| P3.10 | **ARC-level encryption** (`arc_hdr_decrypt` / `fill_hdr_crypt`) | arc | deferred | "out of MVP scope" | needs ZIO crypt + salt plumbing | 33 §2; ties to P2 encryption |
| P3.11 | **`dmu_zfetch` / advanced prefetch streams** | dmu | deferred | "without it, K4 D04 read-path is slower but still correct" | needs C1 (done) | 34 C6, §2 |
| P3.12 | **DMU clone-specific tx holds** beyond `hold_write`/`free` | dmu | ✅ done | "K5 adds the rest" | needs K5 | 34 §2 |
| P3.13 | **`dmu_redact` + special vdev** | dmu | deferred | §2 deferred column | — | 34 §2 |
| P3.14 | **`dsl_scan_*` scrub engine** (was a no-op stub; now state machine + 192 B `DslScanPhys`) | dsl | ✅ done | K7 | needs K7 | 37 §2/§4.1 |
| P3.15 | **`dsl_deleg` (delegation) runtime** | dsl | ✅ done | K8 parity | — | 37 §2 |
| P3.16 | **`dsl_pool_wrlog` (write-log) + `dsl_dir_*fs_ss_limit*` (fs/snap count limits)** | dsl | partial/missing | K8 parity | — | 37 §2/§3 |
| P3.17 | **ZIL crash recovery** (`zil_crash` / `zl_restart_txg`) + **legacy (ZILOG) write path** | zil | partial (crash recovery + `zl_restart_txg` done; legacy ZILOG write path pending) | P2 (async-commit concern); "only if cross-backend interop requires rewriting legacy chains" | P2.17 async commit | 36 §0.3 |
| P3.18 | **`zap_value_search` (find-by-value) + `ZAP_FLAG_HASH64` (48-bit) + `ZAP_FLAG_PRE_HASHED_KEY` + `zap_prefetch`** | zap | missing/partial | S6 deferred; K8 parity | K8 | 35 §0.2 U2/U4/U5/U8 |
| P3.19 | **ZIL `ZIL_CLAIM_LR_SEQ` refinement + `zvol_log_clone_range`** | zil | partial (no-op) | P2.10; K5 ZVOL | needs K5 ZVOL | 36 §0.3 |
| P3.20 | **ZIL `zil_bp_tree` (AVL) + `zil_kstats_*` counters** | zil | partial (Vec/stub) | P2.11/P2.12; perf-only | — | 36 §0.3 |

**🆕 Out-of-scope-by-design in the plans** (K2 §1.3 — returned `ENOSYS`/`ENOTSUP`,
same error text as OpenZFS) — listed here for completeness, to be picked up only
on explicit request:

| # | Feature (🆕) | Note | Source |
|---|--------------|------|--------|
| P3.21 | **Redaction** (`zfs send --redact`, `DRR_REDACT` records) | receive-side `DRR_REDACT`→free done (C parity); `send --redact` pending (needs `dmu_redact`) | 30 §1.3; 61 §2.6.1 |
| P3.22 | **`zpool boot` / bootfs** (bootable pool) | excluded; "delegated to host OS" | 30 §1.3 |
| P3.23 | **NFS/SMB export** (`zfs share`/`unshare`) | `share`/`unshare` prop + CLI now implemented (2026-10-07, d11 parity test); actual export delegated to host `exportfs`/`smbd` | 30 §1.3; 50 §5.20 |
| P3.24 | **`zfs refcount`** (block reference counting: `-l`/`-u`/`-c`) | not mentioned anywhere in the plans | 🆕 |
| P3.25 | **`DRR_OBJECT_RANGE`** receive record | implemented — range-gated with C EINVAL parity, enforced per record | 61 §2.6.1 |

---

## P4 — Out-of-scope / niche / cross-platform

Explicitly excluded, "tracked separately", or future-only.

| # | Feature | Status | Note / blocker | Source |
|---|---------|--------|----------------|---------|
| P4.1 | **Indirect vdev (DMR / zbs)** | future phase | "last because it depends on everything above"; "a standalone future phase — do not let it bleed into this one" | 32 §13.1 #12; 63 |
| P4.2 | **Channel programs** | out of scope | — | 30 §1.3; 44 §2.10 |
| P4.3 | **FreeBSD port** (5 `module:freebsd` tunables) | not planned | "no plan… tracked separately" | 45 |
| P4.4 | **`/proc/oxidefs/parameters` listing** | not planned | — | 45 |
| P4.5 | **Per-pool / per-dataset tunable overrides** | out of scope | "dataset-level knobs are properties, handled by the `SET_PROP` ioctl" (separate work item) | 45 |
| P4.6 | **vdev read/write throttling** (`vdev_queue*`) + `vdev_uses_zvols`/`vdev_zvol*` | not in plan | "the MVP mirror dispatches children directly" | 32 §4.3 |
| P4.7 | **`vdev_asize_to_psize_txg` / size-window variants** | not in plan | "re-silvering only… sufficient for disk + mirror" | 32 §4.3 |
| P4.8 | **`events -f` follow** | out of scope | blocked by absent kernel event-stream fd | 80 |
| P4.9 | **`iostat -c <script>` / `status -c <script>`** | out of scope | script execution | 80 |
| P4.10 | **`labelclear` relative-path resolution** | out of scope | `zfs_resolve_shortname` not ported | 80 |
| P4.11 | **`split -R` (import the split pool)** | out of scope | — | 80 |
| P4.12 | **`upgrade -V` (other versions)** | out of scope | single on-disk version target | 80 |
| P4.13 | **vdev-level `get`/`set` CLI** | out of scope | — | 80 |
| P4.14 | **`empty` compression codec** | intentionally rejected | parity: NULL/NULL, rejected both directions (T5 ✅) | 43 T5 |
| P4.15 | **In-kernel POSIX VFS** (`zpl_inode.c`/`zfs_vnops.c`/`zpl_file.c`, mounted superblock) | out of scope (MVP) | "a separate, much larger effort (or stays on the FUSE path via `ofs mount`)" | 44 §2.10 |
| P4.16 | **`vdev_trim` / `vdev_initialize` (maintenance ports)** | not in plan | "If a later K-phase needs one, add it then — do not speculatively port" | 32 §4.3 |
| P4.17 | **`zfs receive -s` (size limit)** | not in plan | "K8 parity" | 61 §2.8.2 |
| P4.18 | **`ZFS_IOC_SEND_PROGRESS` / `SEND_SPACE`** | not in plan | "stay `NotSupported` unless X04 requires progress" | 61 §2.7.2 |

---

## What is already done (boundary — NOT to-do)

Listed so the register's scope is unambiguous. **None of these is a missing
feature** — they are the substrate the P0–P4 items build on:

- **Phases 0–3** (workspace): static-analysis tooling, core data model,
  `oxidefs-ioctl` / `-safe` / `-fuse`, `opool` + `ofs` CLIs, 220 workspace tests.
- **K0** wire structs; **K1** ✅ GREEN (char device, `zfs_ioc_vec` dispatch,
  `CAP_SYS_ADMIN` secpolicy, `insmod`/`rmmod`); **K2** pool create/status/
  destroy (the K8a gap is closed — ZFS-format MOS + `ub_rootbp` are now
  persisted; see P0.6 ✅); **K3** import/export.
- **ZIO (L1)**: fletcher2/4, sha256/512, zilog, zilog2, noparity, edonr, skein,
  blake3 (chksum-level); `aes-{128,192,256}-{gcm,ccm}` ciphers; HKDF/HMAC key
  derivation + wrap/unwrap; lz4 (default) + zstd (no_std via `oxidefs-zstd`)
  + zle/lzjb/gzip codecs; DDT in-memory core.
- **SPA (L2)**: single + mirror vdev, labels, txg, `file` vdev (§13.1 #1 ✅),
  space-map persistence + metaslab allocation (P0.3/P0.5 ✅), RAID-Z (P1.49 ✅).
- **ARC (L3)**: MVP write-through LRU (25 tests) — now the DMU dbuf read/write
  target (P0.11 ✅), not merely standalone.
- **DMU (L4)**: dbuf/dnode/bptree/tx/objset MVP (C1/C5 done, N-level B-tree)
  + real 4096 B `ObjsetPhys` header (P0.2 ✅ at the DSL/MOS level);
  ZAP + ZIL + DSL now built (P0.7 partial, P0.9 ✅, P0.10 ✅); `sa`
  attribute engine now built (P0.8 ✅ — bonus+spill layouts, attr register,
  read/write, byteswap; 17 tests).
- **ZVOL (L9)**: core create/open/read/write — *no block-device I/O surface*.
- **VDEV-1** (missing/hole tightening) ✅ and **VDEV-6** (log/cache/top/indirect
  type-string parity refusal) ✅.
- **K5 D17** (tag validation) ✅, **K5 D18** (hold-already EEXIST) ✅.
- **K5 gate** (S01–S08) ✅ green both backends (2026-10-11, `tests/parity/run.sh`: zfs D01–D11/S01–S08/X01–X05/P07–P09 all PASS; oxide the same minus the documented K8a SKIP X05 — P07 passed on oxide as of 2026-10-16, see P1.46); the D1/D2/D5/D16 partials are documented MVP deviations (copy model), tracked to K8a.
- **K6-12** same-backend harness rows ✅; **K6-13** send + incremental-receive
  halves ✅ (X02 live on both backends).
- **K7-1** (DTL range set) ✅, **K7-3** (scrub repair, MOS + dataset data
  objsets since 2026-10-16) ✅.
- **K9** B→A import ✅ (cc89b3c), G1/G2 ✅.
- **Post-2026-10-07 completions** (verified against code on 2026-10-08, now
  marked `✅ done` inline above): P0.1, P0.3–P0.6, P0.9–P0.11 · P1.1,
  P1.4–P1.6, P1.9, P1.16 · P1.21, P1.23, P1.25–P1.27 · P1.30–P1.33,
  P1.37–P1.43, P1.49 · P2.8, P2.10, P2.18, P2.20 · P2.22–P2.24, P2.25,
  P2.27–P2.28, P2.36–P2.37, P2.40, P2.43, P2.45 · P3.12, P3.14–P3.15, P3.23,
  P3.25.

---

## Source map

| Doc | Covers | Used for |
|-----|--------|----------|
| `00_PLAN_Workspace.md` | phases 0–5, MVP scope | phase status, MVP boundary |
| `02` / `03` | binary compat / test harness | I01/I02, P05–P09, S01–S03, X01–X04, item 6 |
| `10/20/30/40` | K0/K1/K2/K3 | wire, ENOSYS baseline, out-of-scope list (§1.3) |
| `31–39` | layers L1–L9 | per-layer gaps, §13.1 ranked SPA, ZAP/ZIL/DSL status |
| `41_PLAN_K8` | interop | K8a (P0.6), I01/I02, K8b #1–5 |
| `42_PLAN_K9` | import hardening | G3/G4/G5 |
| `43` | missing algorithms | ciphers, checksums, codecs, `empty` rejection |
| `44` | kmod engine | E0–E5, 12 ENOSYS ioc codes, out-of-scope |
| `45` | kmod tunables | Phase 1–4, spl, FreeBSD |
| `50/60/61` | K4/K5/K6 | datasets, snap/clone/promote, send/recv (D*, K6-*) |
| `62/63` | K7 / vdev types | scrub, add/attach/replace, VDEV-2..8, DRAID/spare |
| `70/80/90` | tests / opool CLI / missing tests | Phase A–G opool, keyfile gate, compression/checksum coverage |
| `FINDINGS_LAYER_09_zvol` | ZVOL | block-device surface, ZIL integration |
