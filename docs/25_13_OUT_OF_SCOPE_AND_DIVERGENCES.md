# 25.13 — Out-of-Scope + Accepted-Divergences Register (the parity contract)

> **Goal:** the **parity contract** — what OxideFS will and will not do, and
> the evidence (C source + `95_` row + the `14.16` green bar) for each
> boundary. This doc closes the `95_MISSING_FEATURES_PRIORITY.md` register:
> every `P0`–`P4` row has a home — a `25_` doc that retires it, an "accepted
> divergence" (this doc), an "out of scope" (this doc), a "already done
> (`95_` ✅)", or a "tracked future (no `25_` doc — state why)". It also
> records the two scope-contradiction resolutions (the in-kernel VFS, the
> `vdev_trim`/`vdev_initialize` override) and the **encryption** feature
> home (promoted to `25_14`).
>
> **Basis:** the `95_` register (re-verified 2026-12-18), the `14.16` O-
> matrix (the accepted-class residuals), the `25_01`–`25_12` plans (the
> retired rows), the `zfs-2.4.4/` Klaras fork (the C oracle).
>
> **Date:** 2026-12-19.
>
> **How to read:** a **retired** row → the `25_` doc that lands it. An
> **accepted divergence** → a C-exact boundary that is *not* a defect (C
> reads it fine / the C text is the parity). An **out-of-scope** row → a
> deliberate non-goal (the C refusal is the parity target, or a future-
> phase doc). The **register-closure table** (§4) is the acceptance test
> for the whole series.

---

## 1. The out-of-scope rows (P4)

Each is a **parity contract** row — a deliberate non-goal. The C refusal
(with C-exact text) is the parity target where the feature is not ported;
where a `25_` doc *overrides* the original "out of scope" note (because the
goal is now full parity), the override is recorded here with its
justification.

| `95_` row | Feature | Disposition | Rationale + evidence |
|-----------|---------|-------------|----------------------|
| **P4.1** | indirect vdev (DMR / zbs) | **out of scope** (no `25_` doc) | "last because it depends on everything above"; "a standalone future phase — do not let it bleed into this one" (`12.02` §13.1 #12, `20_PLAN`). The C refusal (the `indirect` vdev → `EOPNOTSUPP`, the `20_PLAN` VDEV-6 note) is the parity target. A future-phase doc (not in the `25_` series). |
| **P4.2** | channel programs | **out of scope** | `30 §1.3` (the K2 out-of-scope list); `44 §2.10`. Parity-refuse with C-exact text + the ioctl → `ENOTSUP`. |
| **P4.3** | FreeBSD port | **out of scope** (tracked separately) | the unverified `72a61f8c` first implementation (`kernel/oxidefs-kmodule-freebsd/`, 2026-12-18, "no build/test record yet"). The parity target = the Linux kmod. Not in the `25_` series. |
| **P4.4** | `/proc/oxidefs/parameters` | **in-scope** (25_07) | `13.05` P4.4 row. **Rescoped into 25_07 Step 5** (the `spl` proc listing — C has it + the `25_10` sweep enumerates `/proc` entries). |
| **P4.5** | per-pool / per-dataset tunable overrides | **out of scope** (the property surface is the boundary) | `45`: "dataset-level knobs are properties, handled by the `SET_PROP` ioctl" (separate work item). The `25_11` property surface is the substrate; the per-pool/dataset *override* is not ported (the C property surface is the parity). |
| **P4.6** | vdev throttling (`vdev_queue*`) + `vdev_zvol*` | **out of scope** | `32 §4.3`: "the MVP mirror dispatches children directly". The C `vdev_queue.c` is a perf surface; the mirror-dispatch model is the accepted parity. |
| **P4.7** | `vdev_asize_to_psize_txg` / size-window variants | **out of scope** | `32 §4.3`: "re-silvering only… sufficient for disk + mirror". The C size-window variants are a resilver-perf surface; the accepted parity. |
| **P4.8** | `events -f` follow | **out of scope** (parity-refusal) | `80` (the `23_PLAN` Phase E): "blocked by absent kernel event-stream fd". The non-follow rows are **in-scope** (25_11 Step 6); the `-f` follow is a **C-exact parity-refusal** (the 95_ P4.8 note). |
| **P4.9** | `iostat -c <script>` / `status -c <script>` | **out of scope** (parity-refusal) | `80`: "script execution". The `iostat` column set is **in-scope** (25_11 Step 5); the `-c <script>` half is a **C-exact parity-refusal**. |
| **P4.10** | `labelclear` relative-path resolution | **out of scope** (parity-refusal) | `80`: "`zfs_resolve_shortname` not ported". The `labelclear` absolute-path surface is ✅ (the `23_PLAN` Phase C); the relative-path half is a **C-exact parity-refusal**. |
| **P4.11** | `split -R` (import the split pool) | **out of scope** (parity-refusal) | `80`. The `split` surface is ✅ (the `23_PLAN` Phase C); the `-R` (import) half is a **C-exact parity-refusal**. |
| **P4.12** | `upgrade -V` (other versions) | **out of scope** (parity-refusal) | `80`: "single on-disk version target". The `upgrade` surface is **in-scope** (25_11 Step 3); the `-V` (other versions) half is a **C-exact parity-refusal**. |
| **P4.13** | vdev-level `get`/`set` CLI | **out of scope** (parity-refusal) | `80`. The dataset-level `get`/`set` is ✅ (the `13.06` ofs_get_set); the vdev-level half is a **C-exact parity-refusal**. |
| **P4.14** | `empty` compression codec | **out of scope** (deliberate rejection) | `43 T5`: "parity: NULL/NULL, rejected both directions (T5 ✅)". The C rejection (the `NULL`/`NULL` codec) is the parity target — **already done** (the T5 ✅). |
| **P4.15** | in-kernel POSIX VFS | **out of scope** (the scope decision, resolved) | `44 §2.10`: "a separate, much larger effort (or stays on the FUSE path via `ofs mount`)". **Resolved in 25_06 §1 (the scope decision):** the kmod data plane (E2/E3) = the **ioctl/control surface** (the `ZFS_IOC_*` verbs drive the real `Zfs`/`Volume` over the kernel `BlockIo`); the **in-kernel POSIX VFS** (the `zpl_inode.c`/`zfs_vnops.c`/`zpl_file.c` mounted superblock) is **out of scope** (the POSIX mount stays on the FUSE path via `ofs mount`). This resolves the `25_06 E2` vs `P4.15` contradiction: **E2 in scope (ioctl surface), in-kernel VFS out of scope (this row).** |
| **P4.16** | `vdev_trim` / `vdev_initialize` (maintenance ports) | **in-scope** (the deliberate override, resolved) | `32 §4.3`: "If a later K-phase needs one, add it then — do not speculatively port". **Rescoped into 25_11 Step 4** (the `vdev_trim.c`/`vdev_initialize.c` ports). **Justification:** the goal is now **full parity**, not MVP — the original "do not speculatively port" note is an MVP-era decision; the full-parity goal supersedes it. The override is recorded here + in 25_11. |
| **P4.17** | `zfs receive -s` (size limit) | **in-scope** (25_02) | `61 §2.8.2`: "K8 parity". **Rescoped into 25_02 Step 5** (the `receive -s` size-limit gate — the `ResumeToken` P1.35 ✅ substrate). |
| **P4.18** | `ZFS_IOC_SEND_PROGRESS` / `SEND_SPACE` | **out of scope** (parity-refusal) | `61 §2.7.2`: "stay `NotSupported` unless X04 requires progress". X04 is ✅ (2026-10-15) — the progress is a *perf* surface. The `25_06` 12-code decision table: `SendProgress`/`SendSpace` → **refuse** (`ENOTSUP`, C text). |
| **P3.22** | `zpool boot` / bootfs (bootable pool) | **out of scope** (delegated to host OS) | `95_` P3.22: "excluded; delegated to host OS" (`30 §1.3`). The bootable-pool surface is a host-OS concern (the `zpool boot` CLI + the GRUB/EFI integration); C's `zpool boot` is a *host-OS* surface, not a ZFS data-plane surface. The parity target = the host-OS boot loader. Not in the `25_` series. |
| **P3.23** | NFS/SMB export (`zfs share`/`unshare`) | **out of scope** (delegated to host `exportfs`/`smbd`) | `95_` P3.23: "`share`/`unshare` prop + CLI now implemented (2026-10-07, d11 parity test); actual export delegated to host `exportfs`/`smbd`" (`30 §1.3`; `50 §5.20`). The `share`/`unshare` property surface is ✅ (the d11 parity test); the *actual export* is a host-OS concern (the `exportfs`/`smbd` integration). The parity target = the host-OS NFS/SMB server. Not in the `25_` series. |

---

## 2. The accepted-divergences register

Each is a **C-exact boundary** that is *not* a defect — C reads it fine, or
the C text is the parity. The `14.16` O-matrix is the source (the
"accepted-class" residuals); the `95_` register is the cross-check.

| Divergence | Source | Why it's accepted |
|-----------|--------|-------------------|
| **D4 ALLOCATION class** (the block-allocation offset differs from C's choice) | `14.16` O6/O7 (the D4 ALLOCATION class), `95_` P1.49 | C's allocation *offset* may differ from OX's (the `95_` P2.9 note: "the allocation *offset* may differ from C's choice — allowed by the hard requirement (no double-allocation)"). No data impact; C reads it fine. |
| **D8 root `ds_referenced_bytes ≈ 2^64`** (the size-accounting anomaly) | `14.16` O5 (the D8 note), `14.16` O8 (the `o8pool USED=16.0E` anomaly) | C renders `referenced 16.0E`, reads/mounts fine (the `14.16` O5/O8 note). The O12 domain (the feature-refcount accounting); no data impact. |
| **D7 dataset-record `dn_type` 196-vs-16 mix** (the zapify/`extensible_dataset`) | `14.16` O4/O5 (the D7 accepted-class) | both pools MIX the two encodings; `decode_mos.py` recognizes both (the `14.16` O4/O5 note). C reads it fine. |
| **the ZPL legacy-bonus `parent=0` vs C's parent-zoid** | `14.16` O7 (the D4 dir `dn_type` + `parent=0` benign format delta) | a benign format delta (the `14.16` O7 note); C reads it fine (the O7 green bar). |
| **the dir `dn_type` 1-vs-20 encoding** (the dir object type) | `14.16` O7 (the D4 note) | a benign format delta; C reads it fine (the O7 green bar). |
| **the dirent type bits (`DT_UNKNOWN`)** | `14.16` O7 (the D4 note) | a benign format delta; C reads it fine (the O7 green bar). |
| **the salted-checksum zero-salt tolerance** (absent/wrong-length salt → zero, not an error) | `14.15` (the salt-cksum handoff, the "zero-salt default" note), `95_` P1.15 | C's `spa_cksum_salt` is 32 zero bytes until `spa_load` reads it; OX mirrors that (absent/wrong-length salt → zero, not an error) — C parity (the `14.15` note). |
| **the `zfs send` raw-model residual** (the unallocated block detection) | `95_` P1.49 / the `dmu/sendrecv/send.rs` note ("the documented raw-model residual") | the raw-model detection is a documented residual (the `send.rs` note); C reads the stream fine. |
| **the 7-state + RESILVERING/REPAIRING overlays** (the `zpool status` state set) | `95_` P2.32 ("the 7-state set + RESILVERING/REPAIRING *overlays* are the correct C parity") | C has no such `vdev_state_t` values (the `95_` P2.32 note: "C has no such `vdev_state_t` values; `pool.rs:430-448`, the `k78_leaf_overlay_*` tests"). Do NOT chase the 11-state names — the 7-state + overlays is the C parity. |
| **the `zfs iostat` column set** (the OX column set is a documented subset) | `95_` P2.26 / P2.44 | the OX column set is a documented subset (the `95_` P2.26/P2.44 note); the `25_11` `iostat` surface (the `man/man8/zpool-iostat.8` column set) is the oracle; until then, the subset is accepted. |
| **the `userquota` project family** (ENOTSUP/readonly C-parity) | `95_` P1.7 ("the project family is out of scope (C's ENOTSUP/readonly wordings)") | this is **C parity**, not a divergence (the C `ENOTSUP`/`readonly` wordings are the parity target). The `25_11` property surface is the substrate. |
| **the `dedup` transform interaction with salted checksums** | `95_` P3.6 / the `25_05` note | the DDT key is the *computed* checksum (the salt threaded, P1.15 ✅); the interaction is pinned in `25_05` Step 2. |
| **the `zfs send --raw` + encrypted interaction** | `95_` 🆕 encryption table ("Encrypted clone/snapshot/recv … relies on K6 raw send/recv") | the `25_02` raw send/recv is the substrate; the `25_14` encryption is the feature. Cross-referenced. |
| **the `ZFS_IOC_CLONE`/reflink decision** | `95_` P2.38 / the `25_03` scope decision | the `25_03` Step 4 decision (the `zfs_file_clone` port, or a C-exact refusal). The COW substrate (`Objset::remap_block` ✅) is the substrate. |
| **the legacy ZILOG write path** | `95_` P3.17 / the `25_03` Step 5 decision | the `25_03` Step 5 decision: **document-and-refuse** (C-exact text). The modern ZIL path is the tested surface (P0.9 ✅); the legacy chain is deprecated in C 2.4.4. |
| **the identity `volsize_from_vdevs` RAID-Z/dRAID scaling** | `14.16` O16 (the accepted-class residual) | the `14.16` O16 note (the "identity `volsize_from_vdevs` RAID-Z/dRAID scaling" accepted-class). Keep as accepted; do not plan. |
| **the `ncopies == 1` + the `-s` noreserve flag** (the O16 accepted-class) | `14.16` O16 (the accepted-class residual) | the `14.16` O16 note (the "ncopies == 1, the -s noreserve flag" accepted-class). Keep as accepted. |
| **the single-object on-disk model** (the ZVOL on-disk model) | `14.16` O16 (the accepted-class residual) | the `14.16` O16 note (the "single-object on-disk model" accepted-class). The ZVOL core (the `Volume` create/open/read/write) is ✅; the on-disk model is the accepted parity. |
| **the in-memory scan state** (the `scrub -s` flag-convention) | `14.16` O15 (the accepted-class note) | the `14.16` O15 note (the "in-memory scan state, the `-s`=status-vs-C-`-s`=stop flag-convention, the Klaras `-e`/`-C`/`-S`/`-E` flags" accepted-class). Keep as accepted. |
| **the ZPL userprop list order** (per-level ZAP insertion order vs name order) | `95_` P1.50 ("one documented divergence: C lists multiple user props in per-level ZAP insertion order, the engine in name order") | a documented divergence (the `95_` P1.50 note); C reads the props fine (the order differs). |
| **the `zfsfs::statfs` raw** (no dataset context at that layer) | `95_` P2.48 ("`zfsfs::statfs` stays raw (no dataset context at that layer — documented divergence)") | a documented divergence (the `95_` P2.48 note); the `available=` display (the P2.48 surface) is the parity; `statfs` is raw. |

---

## 3. The two scope-contradiction resolutions

Both are **deliberate rescopes** (an original "out of scope" note is
overridden because the goal is now full parity), or **boundary
clarifications** (an in/out ambiguity is resolved). Each is recorded here +
in the relevant `25_` doc.

### 3.1 The in-kernel POSIX VFS (P4.15 vs 25_06 E2)

- **The contradiction:** `95_` P4.15 ("in-kernel POSIX VFS … out of scope
  (MVP)") vs `25_06` E2 ("ZPL data plane + ZIL commit/replay over kernel
  `BlockIo`"). Are they the same?
- **The resolution (25_06 §1, the scope decision):** **No.** The kmod data
  plane (E2/E3) = the **ioctl/control surface** (the `ZFS_IOC_*` dataset
  verbs drive the real `Zfs`/`Volume` engine over the kernel `BlockIo`
  backend). The **in-kernel POSIX VFS** (the `zpl_inode.c`/`zfs_vnops.c`/
  `zpl_file.c` mounted superblock) is **out of scope** (the POSIX mount
  stays on the FUSE path via `ofs mount`). **E2 in scope (ioctl surface),
  in-kernel VFS out of scope (this row).** The `13.04` §373-383 note
  (the "FUSE `data.rs` is a *stub*" → the `Zfs` engine) is the model — the
  kmod drives the `Zfs` engine (not the VFS).

### 3.2 The `vdev_trim`/`vdev_initialize` override (P4.16)

- **The contradiction:** `95_` P4.16 ("do not speculatively port") vs the
  full-parity goal.
- **The resolution (25_11 Step 4, the deliberate override):** the goal is
  now **full parity**, not MVP. The original "do not speculatively port"
  note is an MVP-era decision; the full-parity goal supersedes it. The
  `vdev_trim.c`/`vdev_initialize.c` ports are **in-scope** (25_11 Step 4).
  The override is recorded here + in 25_11.

### 3.3 The encryption feature home (95_ 🆕)

- **The question:** the 95_ 🆕 encryption table (the `encryption`/
  `keyformat`/`keylocation` properties, the `zfs key` command, key
  inheritance, per-block apply/verify, the `zpool create -O encryption`,
  the import/export `-l`, the encrypted clone/snap/recv) — where does it
  go?
- **The resolution:** it is **not** a divergence (it is a first-class
  security feature), and it is **not** in `25_01`–`25_12` (no `25_` doc
  above claims it). **Promoted to `25_14_ENCRYPTION.md`** (the next
  writing). Its primitives (the AES-128/192/256-GCM/CCM + HKDF/HMAC key
  derive + wrap, `95_` 🆕 "the AES block-cipher primitives are already
  implemented") are ✅, and the salt plumbing (P1.15 ✅, the keyed-digest
  substrate) is ✅ — so it layers cleanly on the `25_02` (raw send) +
  `25_03` (SA) substrate. The `25_14` doc is written (it is part of
  this doc's closure table — it is a *new* row, tracked).

---

## 4. The register-closure table (the acceptance test)

Every `95_` `P0`–`P4` row → its home. A reviewer can verify every
missing-feature row has a home. **✅ done** rows (the `95_` "already done"
boundary) are **not** listed — they are the substrate. The **retired**
rows are the `25_` docs; the **accepted divergences** are this doc; the
**out of scope** rows are this doc; the **tracked future** rows are the
"no `25_` doc" note.

| `95_` row | Feature (short) | Home |
|-----------|-----------------|------|
| P1.22 | clone-destroy async half | **25_01** |
| P1.28 | true deferred destroy reclamation | **25_01** |
| P1.51 | free-after-promote | **25_01** |
| P1.10 | `dnode_try_claim` real semantics | **25_01** (Step 5) |
| P1.34 | `dmu_write_byref` (C parity refusal) | **25_02** |
| P1.36 | bookmarks (CLI + `ds_bookmarks` ZAP) | **25_02** |
| P3.21 | redaction (`send --redact`) | **25_02** |
| P4.17 | `zfs receive -s` | **25_02** |
| P2.34 | ZPL ACL | **25_03** |
| P2.35 | ZPL xattr | **25_03** |
| P2.38 | reflink / file clone (`ZFS_IOC_CLONE`) | **25_03** |
| P2.39 | fuid full translation | **25_03** |
| P3.17 | legacy ZILOG write path (document-and-refuse) | **25_03** |
| P3.1 | ZIL-on-SLOG storage | **25_04** |
| P3.2 | ARC→L2ARC caching path | **25_04** |
| P3.3 | special-top live allocation routing | **25_04** |
| P3.13 | `dmu_redact` + special vdev (the special half) | **25_04** (the `dmu_redact` half → 25_05) |
| P1.49 (V-D6 note) | per-top metaslabs | **25_04** |
| P3.6 | DDT persistence | **25_05** |
| P3.7 | DDT scrub phase | **25_05** |
| P3.13 | `dmu_redact` (the block-freeing half) | **25_05** |
| P2.13 | kmod E2 (ZPL data plane) | **25_06** |
| P2.14 | kmod E3 (ZVOL block I/O) | **25_06** |
| P2.15 | kmod E4 (send/recv to a user fd) | **25_06** |
| P2.16 | kmod E5 (errno + concurrency + `make matrix`) | **25_06** |
| P2.17 | the 12 parked ioc codes | **25_06** |
| P2.12 (residual) | the 22 non-live handlers | **25_06** |
| P1.14 | FUSE/CLI legacy shim (`--mount` control verbs) | **25_06** (Step 5) |
| P2.19 | tunables sysfs + engine threading | **25_07** |
| P2.21 | 17 `spl` tunables + `--list-tunables` + load-time override | **25_07** |
| P4.4 | `/proc/oxidefs/parameters` | **25_07** |
| P2.41 | ZVOL block-device I/O | **25_08** |
| P2.42 | ZIL integration for zvol | **25_08** |
| P3.19 | `zvol_log_clone_range` | **25_08** |
| P2.1 | I01/I02 (stale **BLOCKED**) | **25_09** |
| (the cross-X legs) | x01–x05 cross SKIP | **25_09** |
| (15.02 I4 legs) | the I01/I02 live legs | **25_09** |
| (16.01 W5) | the C-shape send/receive (✅ — the live legs) | **25_09** |
| P2.2 | errno/message parity sweep | **25_10** |
| P2.3 | `zpool status` error states field-for-field | **25_10** |
| P2.4 | README quickstart | **25_10** |
| P2.5 | CI for the parity harness | **25_10** |
| P2.6 | fuzzing (nvlist + `zfs_cmd_t`) | **25_10** |
| P2.25 (residual) | the engine `trim`/`initialize`/`condense`/`prefetch`/`ddtprune` | **25_11** (the `ddtprune` half → 25_05) |
| P2.26 | `iostat` + `events` + `status`/`list` flags | **25_11** |
| P2.27 (residual) | the engine `checkpoint`/`upgrade`/`history` | **25_11** |
| P3.4 | checkpoint | **25_11** |
| P3.5 | errlog / history / feature negotiation | **25_11** |
| P3.16 | `dsl_pool_wrlog` + `dsl_dir_*fs_ss_limit*` | **25_11** |
| P3.18 | ZAP U2/U4/U5/U8 | **25_11** |
| P3.24 | `zfs refcount` | **25_11** |
| P3.10 | ARC-level encryption (`arc_hdr_decrypt`/`fill_hdr_crypt`) | **25_14** (Step 4) |
| P3.8 | ARC dirty write-back | **25_12** |
| P3.9 | ARC 2Q | **25_12** |
| P3.11 | `dmu_zfetch` / advanced prefetch streams | **25_12** |
| P1.17 | ZIL async commit | **25_12** |
| P3.20 | ZIL `zil_bp_tree` (AVL) + `zil_kstats_*` | **25_12** |
| (the `sa_cache`) | the `12.04` E6 attribute-lookup fast path | **25_12** |
| **🆕 encryption** | the dataset-encryption feature | **25_14** |
| P4.1 | indirect vdev (DMR / zbs) | **out of scope** (this doc §1) |
| P4.2 | channel programs | **out of scope** (this doc §1) |
| P4.3 | FreeBSD port | **out of scope** (this doc §1) |
| P4.5 | per-pool / per-dataset tunable overrides | **out of scope** (this doc §1) |
| P4.6 | vdev throttling (`vdev_queue*`) | **out of scope** (this doc §1) |
| P4.7 | `vdev_asize_to_psize_txg` / size-window variants | **out of scope** (this doc §1) |
| P4.8 | `events -f` follow | **out of scope** (this doc §1; the non-follow rows → 25_11) |
| P4.9 | `iostat -c <script>` / `status -c <script>` | **out of scope** (this doc §1; the column set → 25_11) |
| P4.10 | `labelclear` relative-path resolution | **out of scope** (this doc §1) |
| P4.11 | `split -R` | **out of scope** (this doc §1) |
| P4.12 | `upgrade -V` | **out of scope** (this doc §1; the `upgrade` surface → 25_11) |
| P4.13 | vdev-level `get`/`set` CLI | **out of scope** (this doc §1) |
| P4.14 | `empty` compression codec | **out of scope** (this doc §1; ✅ done — the T5 rejection) |
| P4.15 | in-kernel POSIX VFS | **out of scope** (this doc §1; the `25_06` E2 ioctl surface is in scope) |
| P4.16 | `vdev_trim` / `vdev_initialize` | **in-scope** (this doc §1; the override → 25_11) |
| P4.18 | `ZFS_IOC_SEND_PROGRESS` / `SEND_SPACE` | **out of scope** (this doc §1; the `25_06` 12-code table → refuse) |
| P3.22 | `zpool boot` / bootfs | **out of scope** (this doc §1; delegated to host OS) |
| P3.23 | NFS/SMB export (`zfs share`/`unshare`) | **out of scope** (this doc §1; delegated to host `exportfs`/`smbd`; the prop surface is ✅) |
| (the accepted-class residuals) | the `14.16` O-matrix accepted-class | **accepted divergences** (this doc §2) |

> **Closure check:** every `P0`–`P4` row that is **not** `✅ done` in the
> `95_` register has a home. The `✅ done` rows (the `95_` "already done"
> boundary — the P0 substrate, the K0–K9 green gates, the D/S/X/P/I rows)
> are the substrate and are **not** listed. The **🆕 encryption** row is
> promoted to `25_14` (written). This table is the
> **acceptance test for the whole series** — a reviewer verifies every
> missing-feature row has a home.

---

## 5. Cross-references

- `95_MISSING_FEATURES_PRIORITY.md` — the register (the source of every row
  in this doc).
- `14.16_PLAN_parity_ops_matrix.md` — the O-matrix (the accepted-class
  residuals, §2), the Wedge discipline.
- `25_00_ROADMAP_FULL_PARITY.md` — the master roadmap (the series index,
  the dependency DAG).
- `25_01`–`25_12` — the plans (the retired rows, §4).
- `25_14_ENCRYPTION.md` — the encryption feature (the §3.3
  resolution).
