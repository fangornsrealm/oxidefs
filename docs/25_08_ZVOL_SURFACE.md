# 25.08 — ZVOL Surface: block-device I/O, zvol ZIL, `zvol_log_clone_range`

> **Goal:** complete the ZVOL (volume) surface so a ZFS volume is a
> functional block device with C-exact durability — the block-device I/O
> (the losetup / fd-backed path), the **ZIL integration for zvol** (the itx
> vectors so a zvol write is fsync-durable like a file write), and the
> `zvol_log_clone_range` (the zvol write-claim itx for a ZVOL-backed write).
> The ZVOL core (create/open/read/write, the whole-`volsize` reservation) is
> ✅; the block-device surface + the ZIL are the gap.
>
> **Retires (95_ register):** **P2.41** (block-device I/O — the userspace
> `Volume::read/write` is ✅, the kmodule/losetup block path is the gap),
> **P2.42** (ZIL integration for zvol — the itx vectors; "No ZIL
> integration" per `21_FINDINGS_LAYER_09_zvol.md` §3), **P3.19's
> `zvol_log_clone_range` half** (C `zil.c` `zil_claim_clone_range` — the
> zvol write-claim itx; the ZIL replay side is 25_03's territory).
>
> **Prereq:** ZVOL core (✅, L9 — create/open/read/write, the `volsize`
> reservation), ZIL (P0.9 ✅ — commit/replay/claim), the O16 CLI gaps
> (✅, 2026-11-16, `14.16` O16).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **ZVOL core ✅** — the `Volume` create/open/read/write, the whole-
  `volsize` reservation, the O16 CLI gaps (the pool-aware default
  `volblocksize`, the create-time synthetic `refreservation`, the `set
  volsize` tracking + ENOSPC rollback) all closed 2026-11-16 (`14.16` O16).
  The `Volume::read/write` is surface-agnostic over `BlockIo` (the
  userspace path, P2.41).
- **No block device** — the `21_FINDINGS_LAYER_09_zvol.md`: "the engine
  surface is the POSIX file tree, not a block device"; the `12.08` §7
  "ZVOL — read/write" row: "no block-device I/O surface". The kmodule/
  losetup block path is the gap (P2.41).
- **No ZIL** — `21_FINDINGS §3`: "No ZIL integration" (zvol is not mounted →
  no itx vectors). The `zvol` write path has no `TX_WRITE` itx + no
  `zil_claim_write` — a zvol write is **not** fsync-durable like a file
  write (P2.42).
- **The `zvol_log_clone_range`** — the C `zil.c` `zil_claim_clone_range`
  (the zvol write-claim itx for a ZVOL-backed write) is the P3.19 half
  (the `ZIL_CLAIM_LR_SEQ` refinement is 25_03's; the zvol-claim is here).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| ZVOL core (✅) | `module/zfs/zvol.c` — `zvol_create`/`zvol_read`/`zvol_write`/`zvol_set_volsize` (the `Volume` surface, already ported) |
| ZVOL ZIL itx | `module/zfs/zfs_zvol.c` — `zvol_itx_write` (the `TX_WRITE` vector on the volume object), `zvol_claim_txg` (the `zil_claim_write` for the volume's birth txg) — **note: `zfs_zvol.c` is not in this Klaras fork's `module/zfs/` listing** (confirmed by listing); the zvol ZIL surface is `zfs_znode.c` + `zil.c` (the `TX_WRITE` itx + the `zil_claim_write` for the volume object) |
| block-device surface | `module/zfs/zvol.c` — the `zvol_read`/`zvol_write` (the 512e-aligned block read/write), the `zvol` char/block device (the `losetup` target) |
| `zvol_log_clone_range` | `module/zfs/zil.c` — `zil_claim_clone_range` (the zvol write-claim itx), `zil_claim_write` (the `TX_WRITE` claim) |
| ZIL commit/replay (the durability) | `module/zfs/zil.c` — `zil_commit`/`zil_restart` (the durability contract the zvol `fsync` enforces) |

> **Note on the Klaras fork:** `zfs_zvol.c` is **not present** in
> `zfs-2.4.4/module/zfs/` (confirmed by listing — the `ls` returned only
> `zfs_vnops.c` + `zvol.c` for the zfs/zvol grep). The zvol ZIL surface is
> `zvol.c` (the `zvol_create`/`zvol_read`/`zvol_write`) + `zfs_znode.c`
> (the `TX_WRITE` itx) + `zil.c` (the `zil_claim_write`/`zil_claim_
> clone_range`). The port target is the `TX_WRITE` itx on the volume object
> + the `zil_claim_write` for the volume's birth txg.

---

## 3. Scope

**In scope:**

1. **The zvol ZIL itx** — the `TX_WRITE` vector on the volume object (the
   `zvol_itx_write` model) + the `zil_claim_write` for the volume's birth
   txg (the `zvol_claim_txg` model). So a zvol write is fsync-durable like
   a file write. The `TX_WRITE` itx type is already in `zil/abi.rs` (the
   `TX_WRITE` = the write itx, the file-write surface); the zvol claim is
   the gap.
2. **Block-device surface (the losetup path)** — the fd-backed block device
   for `losetup` (the 512e-aligned `pread`/`pwrite` over the volume object).
   **Mechanism decision:** an fd server (`ofs zvol-serve <pool>/<vol>`) that
   serves 512e-aligned `pread`/`pwrite` over the volume object, looper-
   friendly. The **kmod block device** is 25_06 E3's job (cross-ref, do not
   duplicate).
3. **The `zvol_log_clone_range`** — the zvol write-claim itx for a
   ZVOL-backed write (the `zil_claim_clone_range` model). The ZIL replay
   side is 25_03's territory (cross-ref).
4. **The ZVOL ZIL crash-recovery test** — kill -9 mid-write → replay
   recovers the last fsync'd write (C's zvol replay = the `TX_WRITE` replay
   vector).
5. **Tests** (see §5).

**Out of scope:**

- The **kmod block device** (25_06 E3's job — the in-kernel `zvol` char/
  block device; cross-ref, do not duplicate).
- The **ZIL replay side** (25_03's territory — the `TX_WRITE` replay
   vector; cross-ref).
- The **zvol + dedup/encryption** interaction (25_05's DDT + 25_14's
  encryption; cross-ref).
- The **identity `volsize_from_vdevs` RAID-Z/dRAID scaling** (the O16
  accepted-class residual — keep as accepted, do not plan, `14.16` O16).

---

## 4. Steps (in order)

### Step 1 — the zvol ZIL itx (the `TX_WRITE` vector + the `zil_claim_write`)

- **What:** the `TX_WRITE` vector on the volume object (the `zvol_itx_write`
  model). The `zil_claim_write` for the volume's birth txg (the
  `zvol_claim_txg` model). So a zvol write is fsync-durable like a file
  write. The `TX_WRITE` itx type is already in `zil/abi.rs`; the zvol claim
  is the gap.
- **Where:** `crates/oxidefs-zfs/src/zvol/` (the `zvol_itx_write` — the
  `TX_WRITE` itx builder), `crates/oxidefs-zfs/src/zil/` (the
  `zil_claim_write` for the volume object — the `Zilog::commit` + the
  `Replay` trait), `crates/oxidefs-zfs/src/zfsfs/` (the `TX_WRITE` replay
   vector — 25_03's territory, cross-ref).
- **Tests:** a zvol `fsync` durability test (a `zvol write` + `fsync` +
  kill -9 → re-import → the last fsync'd write is durable); a zvol ZIL
  replay test (a `TX_WRITE` itx on the volume object → the replay recovers
  the write).

### Step 2 — block-device surface (the losetup path)

- **What:** the fd-backed block device for `losetup` (the 512e-aligned
  `pread`/`pwrite` over the volume object). The mechanism: an fd server
  (`ofs zvol-serve <pool>/<vol>`) that serves 512e-aligned `pread`/
  `pwrite` over the volume object, looper-friendly. The `BlockIo` surface
  already abstracts this (the `Volume::read/write` is surface-agnostic over
  `BlockIo`).
- **Where:** `commands/ofs/src/` (the `zvol-serve` verb — the fd server),
  `crates/oxidefs-zfs/src/zvol/` (the `Volume::read/write` — the
  surface-agnostic `BlockIo` surface, already ✅), `crates/oxidefs-ioctl/`
  (the `zvol-serve` wire).
- **Alignment:** 512e-aligned (the `losetup` requirement; the
  `volblocksize` is the alignment, the O16 ✅).
- **Tests:** a `losetup` cell (`ofs zvol-serve <pool>/<vol>` → `losetup`
  attaches → `mkfs` + `mount` + `dd` + `md5` — the block device is
  functional); a 512e-alignment test (an unaligned write is refused with
  the C text, or rounded to 512e).

### Step 3 — the `zvol_log_clone_range`

- **What:** the zvol write-claim itx for a ZVOL-backed write (the
  `zil_claim_clone_range` model). The ZIL replay side is 25_03's territory
  (cross-ref).
- **Where:** `crates/oxidefs-zfs/src/zil/` (the `zil_claim_clone_range` —
  the zvol claim), `crates/oxidefs-zfs/src/zvol/` (the zvol write-claim).
- **Tests:** a zvol-claim pin (a ZVOL-backed write → the claim is the
  volume's birth txg, not 0; the replay recovers the write).

### Step 4 — the ZVOL ZIL crash-recovery test

- **What:** the crash-recovery test. kill -9 mid-write → the ZIL replay
  recovers the last fsync'd write (C's zvol replay = the `TX_WRITE` replay
  vector).
- **Where:** `tests/` (the crash-recovery test — the `kill -9` + re-import
  + `md5` the fsync'd data).
- **Tests:** a crash-recovery cell (the kill -9 + re-import + the last
  fsync'd write is durable; the non-fsync'd writes are lost, C parity).

### Step 5 — no-regression gate

- **What:** the ZVOL core tests (the `Volume::read/write`, the `volsize`
  reservation — the O16 ✅), the ZIL tests (P0.9 ✅), and the `cargo test
  --workspace` + the `--features no_std` + `--features zstd` builds all stay
  green. The zvol ZIL is *additive* (a new itx + the fd server) — the
  existing ZVOL core is unchanged.
- **Where:** the full test suite.

---

## 5. Green gate

- **L4:** the zvol `fsync` durability test, the zvol ZIL replay test, the
  `losetup` cell, the 512e-alignment test, the zvol-claim pin, the
  crash-recovery cell — all green.
- **L1:** a zvol (created by OxideFS) is attachable by `losetup` +
  functional (the `mkfs`/`mount`/`dd`/`md5` round-trip) — the O-matrix O16
  domain (the zvol row, add the block-device + ZIL sub-rows).
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (C `losetup` + `mkfs`/`mount`/`dd`/`md5` the OX zvol) — the safe primary
  bar, `timeout`-bounded. The **zfs→oxide** direction (OX `losetup` a C
  zvol) — the HAZARD leg, `--dangerous-ox2z` gated.
- **Regression net:** the ZVOL core tests + the ZIL tests stay green (Step
  5).
- **Register closure:** `95_` P2.41 / P2.42 / P3.19 (the
  `zvol_log_clone_range` half) → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the zvol ZIL changes the crash-recovery path (the replay must read the `TX_WRITE` itx from the volume object) | the `TX_WRITE` itx type is already in `zil/abi.rs` (the file-write surface); the zvol claim is *additive* (Step 1); the crash-recovery test (Step 4) pins the replay-from-volume-object; the existing ZIL tests (P0.9 ✅) are the regression net. |
| the `losetup` alignment (512e) is a `losetup` requirement | the `volblocksize` is the alignment (the O16 ✅); the 512e-alignment test (Step 2) pins it. |
| the fd server (`ofs zvol-serve`) is a new CLI verb (a surface expansion) | the `Volume::read/write` is surface-agnostic over `BlockIo` (already ✅); the fd server is a thin wrapper (Step 2); the `losetup` cell pins it. |
| the `zvol_log_clone_range` is a new claim path (a claim regression) | the `zil_claim_write` is the substrate (the file-write claim, P0.9 ✅); the zvol-claim is *additive* (Step 3); the zvol-claim pin (Step 3) + the existing ZIL claim tests are the regression net. |
| the zvol + dedup/encryption interaction (the `DMU_OT_SPECIAL` + the encrypted zvol) | the DDT is 25_05's, the encryption is 25_14's; the zvol surface is *orthogonal* (the block device + the ZIL); cross-referenced, not duplicated. |

---

## 7. Cross-references

- `21_FINDINGS_LAYER_09_zvol.md` — the ZVOL findings (the block-device
  surface + the ZIL gap, §3).
- `12.08_PLAN_LAYER_08_09_zpl_zvol.md` — §7 (the deferred ZVOL row, the
  "ZVOL — read/write" deferred item).
- `14.16_PLAN_parity_ops_matrix.md` — O16 (the zvol green bar, the
  accepted-class residuals), Wedge discipline.
- `95_MISSING_FEATURES_PRIORITY.md` — P2.41 / P2.42 / P3.19 (the rows
  retired here).
- **25_03** (ZPL surface) — the ZIL replay side (the `TX_WRITE` replay
  vector; this doc's zvol claim is the write side).
- **25_05** (DDT/dedup) — the zvol + dedup interaction (cross-referenced).
- **25_06** (kmod E3) — the kmod block device (this doc's `losetup` path is
  the userspace half; 25_06 E3 is the in-kernel half).
- **25_14** (ENCRYPTION) — the zvol + encryption interaction (cross-
  referenced).
