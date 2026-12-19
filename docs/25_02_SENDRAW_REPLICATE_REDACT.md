# 25.02 — Send/Receive Completion: raw, replicate, redact, bookmarks, `-s`

> **Goal:** close the send/receive surface so an OxideFS dataset can be
> sent/received with the full OpenZFS 2.4.x flag set — `--raw`,
> `--replicate`, `--redact`, the `zfs bookmark` family, and `receive -s`
> (size limit) — with C-exact stream framing and semantics. The full +
> incremental + resume (X04) base is already green cross-backend; this doc
> lands the flagged paths.
>
> **Retires (95_ register):** **P1.34** (`dmu_write_byref` — resolved as an
> *honest refusal*: C 2.4.4 removed the dispatch, keeping a dprintf-only
> debug branch — OxideFS's EINVAL refusal is the parity), **P1.36**
> (bookmarks: `ds_bookmarks` MOS ZAP + CLI verb), **P3.21** (redaction:
> `send --redact` + `DRR_REDACT` + `dmu_redact`; the receive-side
> `DRR_REDACT`→free is already done), **P4.17** (`zfs receive -s` size limit).
>
> **Prereq:** K6 base (✅, P1.29–P1.39 mostly ✅, resume X04 green
> 2026-10-15). **25_01** is a soft prereq (the replicate-destroy leg is safer
> after free-after-promote).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **Stream codec + full/incremental send + full/incremental/-F/-s receive +
  resume** — ✅ green same-backend; **X04 resume cross-backend green**
  (2026-10-15, `b2ad915`). The wire-struct mirrors (12 `drr*`) are
  field-for-field verified against `sys/zfs_ioctl.h` (P1.29 ✅, 2026-10-10).
- **`--raw` / `--replicate` send** — ✗ **not implemented.**
  `tests/parity/x03_raw_replicate.sh` **self-SKIPs**: "engine raw/replicate
  send not implemented (K6-13/K5)". The send driver
  (`dmu/sendrecv/send.rs:5-14`) documents this: "compatible with C `zfs send`
  for the **full, non-incremental, non-raw** … redact and raw (`-R`) paths,
  and **incremental receive**, are later".
- **`DRR_WRITE_BYREF`** — the stream codec has the write
  (`stream.rs:335`) and the read hits `default:` → EINVAL (`stream.rs:448-450`,
  `recv.rs:994`). **C 2.4.4 confirms the parity** (`zfs-2.4.4/module/zfs/dmu_recv.c:3079`
  `case DRR_WRITE_BYREF:` is inside the **`zfs_log_drr` debug-dump function**
  at :3038 — it `dprintf`s the record and does **not** dispatch a write; the
  real receive path has no `dmu_write_byref` caller). OxideFS's refusal is the
  honest C parity — **document it, do not implement a writer.**
- **Bookmarks** — records exist in the dataset header + block 0
  (`dsl/dataset.rs:114-118` the `bookmarks: BTreeMap<String, ZfsBookmarkPhys>`,
  :397-442 the `set_bookmark_phys` / `dsl_bookmark_create_sync_impl_snap`),
  `ZfsBookmarkPhys` is 96-byte C-parity-verified (`dsl/abi.rs:257-342`).
  **Missing:** the `ds_bookmarks` MOS ZAP, **no CLI verb** in `commands/ofs`,
  and only the ioctl constant (`oxidefs-ioctl/src/lib.rs:182`) with no
  handler.
- **Redaction** — receive-side `DRR_REDACT`→free is done (C parity,
  `95_` P3.21); **`send --redact` is pending** (needs `dmu_redact`).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| raw send (`-R`/`--raw`) | `module/zfs/dmu_send.c` — `DMU_SEND_FLAG_RAW` / `EMBEDDED` / `REPLICATE`; `dmu_send_begin` + the `dmu_send_object`/`dmu_send_data` raw path (block-level, no `DRR_WRITE`-as-data) |
| replicate send (`--replicate`) | `module/zfs/dmu_send.c` — the `DMU_SEND_FLAG_REPLICATE` path: `DRR_SNAPSHOT` records (the `@tag` stream) + the `snapnames` ZAP walk (`zap_cursor_serialize`, P1.41 ✅) |
| `DRR_WRITE_BYREF` | `module/zfs/dmu_recv.c:3079` (the `zfs_log_drr` **dprintf-only** debug branch — **not** a dispatch; the real `dmu_recv` record switch has no byref writer in 2.4.4) |
| redaction | `module/zfs/dmu_redact.c` (the redaction object + `dmu_redact`), `module/zfs/dsl_dataset.c` `dsl_dataset_redact` (the `@redact` snap + the `DRR_REDACT` record on send), `module/zfs/dmu_recv.c` `DRR_REDACT` (the receive→free, already done) |
| bookmarks | `module/zfs/dsl_bookmark.c` — `dsl_bookmark_create/destroy/lookup`, the `ds_bookmarks` ZAP (`dsl_bookmark.c` + `dsl_pool.c`'s `ds_bookmarks` object), `zfs_bookmark_phys_t` (96 B) |
| `receive -s` | `module/zfs/dmu_recv.c` — the `DMU_RECV_FLAG_FROMSNAP` + the size-limit gate (C `zfs_receive -s` = "resume from a size-limited send"; the `zbookmark` resume token, P1.35 ✅) |

---

## 3. Scope

**In scope:**

1. **raw send (`--raw`/`-R`)** — the `DMU_SEND_FLAG_RAW` path in
   `dmu/sendrecv/send.rs`: block-level records (no data-as-`DRR_WRITE`), the
   `drr_flags`/`drr_compressiontype`/`drr_checksumtype` carried per block,
   the `--embedded` gate (the `BP_EMBEDDED_TYPE_DATA` path already exists,
   `send.rs:134-135`).
2. **raw + replicate receive** — the `DRR_*` records a raw/replicate stream
   carries (the `DRR_SNAPSHOT` record for `--replicate`, the received-props
   path — P1.37 ✅ `dsl_prop_get_received`/`hasrecvd` already done).
3. **`zfs bookmark` CLI + engine verb + `dsl_bookmark.c` full port** — the
   `ds_bookmarks` MOS ZAP, the `zfs bookmark` / `zfs list -t bookmark` /
   `zfs destroy <bookmark>` surface, the ioctl handler (the `ZFS_IOC_`
   bookmark code, the constant at `oxidefs-ioctl/src/lib.rs:182` already
   exists).
4. **redaction** — `dmu_redact` + the `@redact` snap + `send --redact @snap`
   (the `DRR_REDACT` record on send; the receive side is already done).
5. **`receive -s` size limit** — the resume-from-truncated-send semantics
   (the `ResumeToken` P1.35 ✅ is the substrate; add the size-limit gate).
6. **Document the `DRR_WRITE_BYREF` refusal** as C parity (C 2.4.4's only
   byref branch is the `zfs_log_drr` dprintf, `dmu_recv.c:3079`; there is no
   byref writer to port).

**Out of scope:**

- The full/incremental/resume base (✅ done — do not re-plan).
- The `zfs send --redact` **interactive** `@redact` prompt (C's `zfs_redact`
  libzfs UI; OxideFS is CLI-only — the `ofs send --redact @snap` flag surface
  is the parity).
- `ZFS_IOC_SEND_PROGRESS` / `SEND_SPACE` (P4.18 — 25_06's 12-code decision
  table; cross-ref).

---

## 4. Steps (in order)

### Step 1 — raw send (`--raw`/`-R`)

- **What:** implement `DMU_SEND_FLAG_RAW` in the send driver. A raw stream
  carries per-block `DRR_WRITE`/`DRR_WRITE_EMBEDDED` records with the
  `drr_compressiontype`/`drr_checksumtype`/`drr_flags` set (the block-level
  framing, not the `DRR_WRITE`-as-logical-data path). The `--embedded` gate:
  an embedded block is emitted only when the feature flags allow it (the
  existing gate, `send.rs:63-64`, is the model — extend it to the raw path).
- **Where:** `crates/oxidefs-zfs/src/dmu/sendrecv/send.rs` (the
  `send_full`/`SendBegin` + the record emission), `dmu/sendrecv/stream.rs`
  (the `StreamWriter` — the raw flag bits on the `drr_write` header).
- **Tests:** a raw-send round-trip (send `--raw` → receive → `md5` the data
  identical); a raw-send of a compressed dataset (the `drr_compressiontype`
  carried; C can read it — the live-C bar).

### Step 2 — raw + replicate receive

- **What:** the receive side of a raw/replicate stream. `DRR_SNAPSHOT` records
  (the `@tag` stream for `--replicate`) → the `dsl_dataset_snapshot`
  path (P1.21 ✅ `dsl_dataset_snapshot` already done). The received-props
  application (`dsl_prop_get_received`/`hasrecvd`, P1.37 ✅) for the
  `--replicate` `drr_set_props` records.
- **Where:** `crates/oxidefs-zfs/src/dmu/sendrecv/recv.rs` (the record
  dispatch — add the `DRR_SNAPSHOT` arm), `dmu/sendrecv/stream.rs` (the
  `StreamReader` — parse the `DRR_SNAPSHOT` record).
- **Tests:** a `--replicate` send of a dataset with snapshots → receive on a
  fresh dataset → the snapshots exist + `md5` identical (the X03 replicate
  row).

### Step 3 — `zfs bookmark` CLI + engine verb + `dsl_bookmark.c`

- **What:** the bookmark surface. `dsl_bookmark.c` full port:
  `dsl_bookmark_create`/`destroy`/`lookup`, the `ds_bookmarks` MOS ZAP (the
  dataset header's `bookmarks` map, `dsl/dataset.rs:114-118`, gets a ZAP
  backing so it survives + is C-readable), the `zfs bookmark <ds>@snap`
  / `zfs list -t bookmark` / `zfs destroy <ds>@snap.bkmk` CLI, and the ioctl
  handler (the constant at `oxidefs-ioctl/src/lib.rs:182`).
- **Where:** `crates/oxidefs-zfs/src/dsl/dataset.rs` (the ZAP backing — the
  `bookmarks` map is already there; add the ZAP object + the `ds_bookmarks`
  object id), `commands/ofs/src/` (a `bookmark` verb, mirroring the existing
  `snapshot`/`clone` verbs), `oxidefs-server/src/engine.rs` (the `Pool::bookmark`
  verb), `oxidefs-kmod-adapter/src/dispatch.rs` (the bookmark ioctl, if the
  code is registered).
- **Tests:** a bookmark lifecycle pin (`zfs bookmark` → `zfs list -t bookmark`
  → `zfs send -t <bkmk>` → `zfs destroy <bkmk>` → the snapshot is still
  there); a C→OX bookmark read (C creates a bookmark → OX imports → `ofs list
  -t bookmark` shows it — the live-C bar).

### Step 4 — redaction (`send --redact`)

- **What:** `dmu_redact` + the `@redact` snap + the `DRR_REDACT` record on
  send. The receive side (`DRR_REDACT`→free) is already done. C's
  `dsl_dataset_redact` creates the `@redact` snapshot (the redaction point)
  and `send --redact @snap` emits a `DRR_REDACT` record so the receiver frees
  the post-redact blocks.
- **Where:** `crates/oxidefs-zfs/src/dmu/sendrecv/send.rs` (the `DRR_REDACT`
  emission — the record type already exists in the stream codec,
  `stream.rs:58` lists `DRR_REDACT`), `dmu/redact.rs` (new — the
  `dmu_redact` block-freeing), `dsl/dataset.rs` (the `@redact` snap via the
  existing `dsl_dataset_snapshot`), `commands/ofs/src/send.rs` (the `--redact
  @snap` flag).
- **Tests:** a redact pin (send `--redact @snap` → the post-`@snap` writes are
  excluded from the stream; C-side receive works; the `md5` of the
  pre-`@snap` data is identical, the post-`@snap` data is absent).

### Step 5 — `receive -s` size limit

- **What:** the resume-from-truncated-send size-limit gate. The `ResumeToken`
  (P1.35 ✅) is the substrate; add the `-s` flag to the CLI + the engine's
  `receive` so a truncated send can be resumed (the `x04_force_resume.sh`
  model, P1.35 ✅).
- **Where:** `commands/ofs/src/receive.rs` (the `-s` flag),
  `oxidefs-server/src/engine/datasets.rs` (`Pool::receive` — the resume path),
  `dmu/sendrecv/recv.rs` (the size-limit gate on `dmu_recv`).
- **Tests:** a `-s` resume pin (send, truncate the stream, `receive -s <token>`
  resumes; the data is complete + `md5` identical).

### Step 6 — document the `DRR_WRITE_BYREF` refusal

- **What:** a note in `dmu/sendrecv/recv.rs` + `95_` P1.34 that C 2.4.4's
  only `DRR_WRITE_BYREF` branch is the `zfs_log_drr` **dprintf** debug dump
  (`dmu_recv.c:3079`), **not** a dispatch — there is no byref writer to port.
  OxideFS's `default:` → EINVAL (`stream.rs:448-450`) is the honest parity.
  No code change; a doc + a test pin (a byref record on receive → EINVAL, C
  text).
- **Tests:** `recv_refuses_drr_write_byref_with_c_parity` (a hand-built
  `DRR_WRITE_BYREF` record → the receive refuses with the C `EINVAL` text,
  not a crash).

---

## 5. Green gate

- **L4:** the raw/replicate/redact/bookmark/`-s` tests in Steps 1–5 all green.
- **L1:** a `--raw` + `--replicate` + `--redact` stream, sent by OxideFS and
  received by stock C 2.4.4 (and vice versa), `md5`-identical — the O-matrix
  O14 domain (`tests/parity/ops/o14_send_receive.md`, add the raw/replicate/
  redact rows).
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (the safe primary bar, pure userspace, `timeout`-bounded) — the X03
  `x03_raw_replicate.sh` **self-SKIP must flip to live-green**. The **zfs→oxide**
  direction is the HAZARD leg — run it `--dangerous-ox2z`-gated, dmesg-checked.
- **Register closure:** `95_` P1.34 / P1.36 / P3.21 / P4.17 → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| raw/replicate framing drifts from C (a byte-level stream delta) | the wire mirrors are already field-for-field verified (P1.29 ✅); the new records (`DRR_SNAPSHOT`, the raw flag bits) are added to the existing codec + golden-pinned against C's stream (the `tests/abi` oracle, P1.29). |
| a byref writer is *implied* but doesn't exist in C 2.4.4 | verified — `dmu_recv.c:3079` is the `zfs_log_drr` dprintf; Step 6 documents it + pins the refusal (no writer to port). |
| the bookmark ZAP changes the dataset header layout (a cross-backend byte delta) | the `bookmarks` map is already in the header (`dsl/dataset.rs:114-118`); the ZAP is a *new MOS object*, not a header field change — the O-matrix O2/O4 dataset-record bars are the regression net. |
| redaction's `@redact` snap is a full snapshot (costs space) | C parity (C's `dsl_dataset_redact` creates a real `@redact` snap); the test pins it, the cost is C's cost. |
| the `-s` resume token state diverges from C | the `ResumeToken` (P1.35 ✅) is already C-parity-verified + X04-green; the `-s` gate reuses it (Step 5). |

---

## 7. Cross-references

- `16_PLAN_K6.md` — K6-13 (raw/replicate gap), §2.6 (raw + replicate), the
  `x03_raw_replicate.sh` self-SKIP.
- `16.01_W5_spapool_sendrecv.md` — the C-shape surface driver (25_09 reuses
  this doc's send/receive substrate for the interop legs).
- `95_MISSING_FEATURES_PRIORITY.md` — P1.34, P1.35, P1.36, P1.37, P3.21,
  P4.17 (the rows retired here).
- `14.16_PLAN_parity_ops_matrix.md` — O14 (the live-C bar domain), Wedge
  discipline.
- **25_09** (I01/I02) — consumes this doc's send/receive substrate for the
  cross-X legs.
- **25_14** (ENCRYPTION) — `--raw` send is a **prerequisite** for encrypted
  replication (the 95_ 🆕 encryption table: "Encrypted clone/snapshot/recv …
  relies on K6 raw send/recv").
