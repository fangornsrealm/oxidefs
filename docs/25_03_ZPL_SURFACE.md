# 25.03 — ZPL Extended Surface: ACL, xattr, fuid, reflink, legacy-ZILOG decision

> **Goal:** complete the ZPL (ZFS POSIX layer) surface so an OxideFS
> filesystem carries the full OpenZFS 2.4.x attribute set — POSIX ACLs
> (`fuacl`/`sacl`), extended attributes (xattr), full fuid translation
> (the obj-4 uid/gid table), the `ZFS_IOC_CLONE` (reflink) surface — with
> C-exact on-disk formats (SA bonus + ACL/xattr ZAPs) and the ZIL replay
> vectors (`TX_ACL*` / `TX_MKXATTR` / `TX_SETSAXATTR`).
>
> **Retires (95_ register):** **P2.34** (ZPL ACL — the `zfs_acl` ZAP +
> sa/bonus write path + `TX_ACL` itx replay; C `znode_acl_*` / `sa`),
> **P2.35** (ZPL xattr — the xattr ZAP + `TX_MKXATTR`/`TX_SETSAXATTR`
> replay; C `zfs_xattr_*`), **P2.39** (fuid full translation — the obj-4
> uid/gid table + `ZFS_SET_UID/GID` mapping; C `zfs_fuid.c`), **P2.38**
> (reflink / file clone — the `ZFS_IOC_CLONE` surface; scope decision below).
> Plus the **P3.17 legacy (ZILOG) write-path** decision (document-and-refuse).
>
> **Prereq:** `sa` (P0.8 ✅, incl. the sa-overflow/spill path P1.13 ✅),
> ZAP (P0.7 ✅), ZIL itx + replay (P0.9 ✅).
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

- **ACL / xattr itx types exist but replay is a hard error** — the itx
  constants are in `zil/abi.rs` (`TX_ACL_V0` = 12, `TX_ACL` = 13,
  `TX_CREATE_ACL` = 14, `TX_CREATE_ACL_ATTR` = 16, `TX_MKXATTR` = 3); the
  `12.08` plan §7.1 lists ACL/xattr as "Deferred (optional for now)" and the
  deferred-op `ENOSUP` text is at the ioctl boundary. There is **no** `zfs_acl`
  ZAP, **no** xattr ZAP, and **no** sa/bonus ACL attr in the tree (grep for
  `zfs_acl` / `setxattr` / `MKXATTR` in `zfsfs` returns nothing — the itx
  *types* are defined, the *record + write path* is not built).
- **fuid is 1:1 today** — `zfsfs/{fs/replay.rs, fs/records.rs, mod.rs,
  abi.rs}` carry fuid names, but there is **no obj-4 uid/gid table** and no
  `ZFS_SET_UID/GID` mapping (the 1:1 passthrough is the MVP model,
  `95_` P2.39 "partial (1:1 today)").
- **`sa` is fully done** (P0.8 ✅, P1.13 ✅ the spill path) — the
  bonus+spill layout machinery, attr register, read/write, byteswap, 17
  tests. The ACL attr is a new SA attr on that substrate (C `ZFS_SA_ACL` —
  *not* in `sys/zfs_sa.h` in this tree; the ACL lives in the znode bonus +
  a ZAP, `zfs_znode.c`, not a generic SA attr — see §2).
- **The legacy 264 B znode bonus is C-readable** (O7 green bar, `14.16`) —
  the SA/legacy bonus layout is pinned; a new ACL bonus extension must not
  regress it.

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| ACL (fuacl/sacl) | `module/zfs/zfs_znode.c` — `znode_acl_set`/`znode_acl_get`/`znode_acl_check`/`znode_acl_inherit`/`znode_acl_zap_*` (the ACL is the znode bonus **`zn_acl_obj`** + an ACL ZAP object, not a generic SA attr; `ZFS_ACL_*` in `sys/zfs_acl.h`) |
| ACL ZIL itx | `module/zfs/zfs_znode.c` — `znode_sa_create` + the `TX_ACL`/`TX_CREATE_ACL`/`TX_CREATE_ACL_ATTR` itx builders (the `zfs_log_...` vectors), replayed by `znode_sa_upgrade` |
| xattr | `module/zfs/zfs_znode.c` — `zfs_xattr_set`/`zfs_xattr_remove` (the xattr ZAP + the `zfsx_` prefix, `ZFS_XATTR_*` limits: 255 name / 65536 value, `sys/zfs_xattr.h`), the `TX_MKXATTR`/`TX_SETSAXATTR` itx |
| fuid | `module/zfs/zfs_fuid.c` — `zfs_fuid_create`/`destroy`/`list`, the obj-4 (the `ZFS_FUID` objset) uid/gid table, `ZFS_SET_UID`/`ZFS_SET_GID` mapping, `zfs_fuid_unique` (the `ZFS_FUID_UNIQUE` mapping for uid > `ZFSFUID_UNIQUE` threshold) |
| reflink / file clone | `module/zfs/zfs_vnops.c` — `zfs_file_clone` (the `ZFS_IOC_CLONE` ioctl, `include/sys/fs/zfs.h:1550`), the `zfs_file_clone` → `znode_clone`/`dmu_write_byref`-free copy-on-write clone (the `ZFS_IOC_CLONE` is the *file*-clone surface, distinct from dataset clone) |
| legacy ZILOG write path | `module/zfs/zil.c` — the legacy (non-`zfs`-`zfs`) write path (`zil_claim_write` legacy, the `ZIL_CLAIM_LR_SEQ` legacy chain) — **only** used for pools predating the modern ZIL; C 2.4.4's modern path is what OxideFS ports (P0.9 ✅) |

> **Scope note:** the ACL is **not** a generic `sa` attr in C 2.4.4 — it is
> the znode bonus's `zn_acl_obj` (the ACL object id) + a ZAP. The SA
> substrate (P0.8 ✅) is the *write path* (the bonus + spill), not the ACL
> data model. This doc builds the `zn_acl_obj` + ACL ZAP on the existing
> bonus/SA machinery.

---

## 3. Scope

**In scope:**

1. **ACL** — the znode `zn_acl_obj` (the ACL object id in the bonus), the ACL
   ZAP object (the `ZFS_ACL_*` entries: `user::`, `group::`, `other::`,
   `user:N:`, `group:N:`, `mask::`), `znode_acl_set`/`get`/`check`/`inherit`,
   the `TX_ACL`/`TX_CREATE_ACL`/`TX_CREATE_ACL_ATTR` itx builders + replay
   vectors, the `sa`/bonus write path for the `zn_acl_obj` field.
2. **xattr** — the xattr ZAP (the `zfsx_` prefix, the `ZFS_XATTR_*` limits),
   `zfs_xattr_set`/`remove`, the `TX_MKXATTR`/`TX_SETSAXATTR` itx + replay,
   the FUSE `getxattr`/`setxattr` surface (the `19_FUSE_full_driver` already
   owns the real `Zfs` engine — wire it).
3. **fuid** — the obj-4 (the `ZFS_FUID` objset) uid/gid table,
   `zfs_fuid_create`/`destroy`/`list`, the `ZFS_SET_UID`/`ZFS_SET_GID`
   translation on mount, the `ZFS_FUID_UNIQUE` mapping (uid > `1<<31`).
4. **reflink / file clone** — **scope decision:** implement the
   `ZFS_IOC_CLONE` surface (the `zfs_file_clone` → copy-on-write file clone,
   the `ZFS_IOC_CLONE` ioctl `zfs.h:1550`). Justification: it is a
   first-class OpenZFS surface (the `zfs_file_clone` C function is the
   oracle), it reuses the existing COW-on-write substrate (25_01's
   `remap_block` / `Objset::remap_block` ✅), and a parity-refusal
   (`ENOSYS`/`ENOTSUP`) would be a *divergence* from a feature C ships.
   If the COW-clone turn out to be too large for this doc's budget, the
   fallback is a C-exact refusal — but the in-scope path is the port.
5. **legacy ZILOG write path** — **scope decision:** **document-and-refuse**
   with the C-exact error text. The modern ZIL path is done (P0.9 ✅); the
   legacy write path is only used for pools predating 2.0, and C 2.4.4's
   `zil.c` legacy chain is a deprecated path. A parity-refusal
   (`ENOSYS`/`ENOTSUP` with C's text) is the honest boundary — **do not**
   port the legacy chain. (Cross-ref 25_13 for the divergence row.)

**Out of scope:**

- The dataset-clone surface (P1.19 ✅, 25_01's territory) — the `ZFS_IOC_CLONE`
  *file* clone is distinct and in scope here.
- The ACL/xattr **inheritance policy engine** (C's `znode_acl_inherit` is
  the port target; the *policy* is C's, not a new design).
- The fuid **table persistence across a pool export** (the obj-4 is a
  per-pool objset; the export/import is C's model — OxideFS inherits it).

---

## 4. Steps (in order)

### Step 1 — ACL (the `zn_acl_obj` + ACL ZAP + itx)

- **What:** the znode bonus gains the `zn_acl_obj` field (the ACL object id).
  The ACL object is a ZAP (the `ZFS_ACL_*` entries). `znode_acl_set`/`get`/
  `check`/`inherit` (C `zfs_znode.c`). The `TX_ACL`/`TX_CREATE_ACL`/
  `TX_CREATE_ACL_ATTR` itx builders + replay vectors (the itx types are
  already in `zil/abi.rs`:13/14/16 — the builders + replay are the gap).
- **Where:** `crates/oxidefs-zfs/src/zfsfs/abi.rs` (the znode bonus — add
  `zn_acl_obj`; the legacy 264 B layout is pinned — the new field is an
  *extension*, not a re-layout, so the O7 green bar stays green),
  `crates/oxidefs-zfs/src/zfsfs/fs/acl.rs` (new — the `znode_acl_*` port),
  `crates/oxidefs-zfs/src/zap/` (the ACL ZAP object),
  `crates/oxidefs-zfs/src/zil/` (the `TX_ACL*` itx builders + replay
  vectors, the `Replay` trait impl),
  `crates/oxidefs-fuse/src/full/` (the `setxattr`/`getxattr` FUSE ops →
  the ACL surface).
- **SA/bonus write path:** the `zn_acl_obj` field is written through the
  existing `sa` bonus+spill machinery (P0.8 ✅) — no new SA attr, just the
  bonus field.
- **Tests:** a `setfacl`/`getfacl` round-trip (byte-parity vs C, the live-C
  oracle); an ACL-inherit-on-`mkdir` test (the `znode_acl_inherit` path);
  a C→OX ACL-carrying dataset read (C sets an ACL → OX imports → `getfacl`
  shows it — the L4 pin; the cross leg is 25_09's job).

### Step 2 — xattr (the xattr ZAP + itx)

- **What:** the xattr ZAP (the `zfsx_` prefix, the `ZFS_XATTR_*` limits:
  255 name / 65536 value). `zfs_xattr_set`/`remove` (C `zfs_znode.c`).
  The `TX_MKXATTR`/`TX_SETSAXATTR` itx + replay (the `TX_MKXATTR` = 3 type
  is already in `zil/abi.rs`). The FUSE `getxattr`/`setxattr` surface.
- **Where:** `crates/oxidefs-zfs/src/zfsfs/fs/xattr.rs` (new — the
  `zfs_xattr_*` port), `crates/oxidefs-zfs/src/zap/` (the xattr ZAP object),
  `crates/oxidefs-zfs/src/zil/` (the `TX_MKXATTR`/`TX_SETSAXATTR` itx +
  replay), `crates/oxidefs-fuse/src/full/` (the `getxattr`/`setxattr` FUSE
  ops).
- **Tests:** an xattr round-trip (set/get/remove, the 255/256 name boundary
  + the 65536 value limit); a C→OX xattr-carrying dataset read (L4 pin;
  the cross leg is 25_09's job).

### Step 3 — fuid (the obj-4 table + `ZFS_SET_UID/GID`)

- **What:** the obj-4 (the `ZFS_FUID` objset) uid/gid table.
  `zfs_fuid_create`/`destroy`/`list` (C `zfs_fuid.c`). The
  `ZFS_SET_UID`/`ZFS_SET_GID` mapping on mount (the 1:1 passthrough is
  replaced by the table lookup). The `ZFS_FUID_UNIQUE` mapping (uid >
  `1<<31` → the unique mapping, C `zfs_fuid_unique`).
- **Where:** `crates/oxidefs-zfs/src/dsl/` (the obj-4 objset, the
  `ZFS_FUID` object), `crates/oxidefs-zfs/src/zfsfs/fs/fuid.rs` (new —
  the `zfs_fuid_*` port), `crates/oxidefs-zfs/src/zfsfs/mod.rs` (the
  `ZFS_SET_UID`/`ZFS_SET_GID` translation on mount), `crates/oxidefs-fuse/`
  (the FUSE `getattr`/`setattr` → the fuid mapping).
- **Tests:** a uid-overflow test (uid > `1<<31` → the `ZFS_FUID_UNIQUE`
  mapping, the table entry created); a C→OX fuid-table read (C creates a
  high-uid file → OX imports → the uid is translated correctly — the L4
  pin).

### Step 4 — reflink / file clone (`ZFS_IOC_CLONE`)

- **What:** the `zfs_file_clone` surface (C `zfs_vnops.c`, the
  `ZFS_IOC_CLONE` ioctl `zfs.h:1550`). A file-clone = a copy-on-write
  clone of a file (the `ZFS_IOC_CLONE` is the *file*-clone surface, distinct
  from dataset clone). Reuses the existing COW-on-write substrate
  (`Objset::remap_block` ✅, 25_01's territory).
- **Where:** `crates/oxidefs-zfs/src/zfsfs/fs/` (the `zfs_file_clone` port,
  the `ZFS_IOC_CLONE` handler), `crates/oxidefs-fuse/` (the FUSE
  `ioctl`/`clone` surface), `commands/ofs/` (the `ofs clone-file` verb, if
  the CLI surface is in scope).
- **Fallback (if too large):** a C-exact refusal (`ENOSYS`/`ENOTSUP` with C's
  text) — but the in-scope path is the port (the COW substrate exists).
- **Tests:** a `ZFS_IOC_CLONE` round-trip (clone a file → modify the clone →
  the original is unchanged; the COW isolation, the 25_01 `cow.rs` model);
  a C→OX file-clone read (C clones a file → OX imports → both files read
  correctly — the L4 pin).

### Step 5 — legacy ZILOG write path: document-and-refuse

- **What:** a note in `zil/` + `95_` P3.17 that the legacy (non-modern)
  ZILOG write path (C `zil.c` legacy chain, `ZIL_CLAIM_LR_SEQ` legacy) is
  **only** used for pools predating 2.0, and C 2.4.4's modern path is what
  OxideFS ports (P0.9 ✅). A parity-refusal (`ENOSYS`/`ENOTSUP` with C's
  text) is the honest boundary. **Do not** port the legacy chain.
- **Where:** `crates/oxidefs-zfs/src/zil/` (a doc note), `95_` P3.17 (the
  row → `documented refusal`), `25_13` (the divergence row).
- **Tests:** a test pin that a legacy-ZILOG pool (a C-predating-2.0 pool,
  if one is available in the harness) is refused with the C-exact text — or,
  if no such pool is in the harness, a doc-only note (the modern ZIL path is
  the tested surface).

---

## 5. Green gate

- **L4:** the ACL/xattr/fuid/reflink tests in Steps 1–4 all green (the
  `setfacl`/`getfacl` round-trip, the xattr round-trip + boundary, the
  uid-overflow test, the `ZFS_IOC_CLONE` COW isolation).
- **L1:** an ACL + xattr + fuid-carrying dataset, created by OxideFS, is
  importable + readable by stock C 2.4.4 (the `getfacl`/`getxattr`/`stat`
  byte-parity) — the O-matrix O6/O7 domain (the read-path bars), add the
  ACL/xattr/fuid rows.
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs** direction
  (C imports + `getfacl`/`getxattr`/`stat` the OX dataset) — the safe
  primary bar, `timeout`-bounded. The **zfs→oxide** direction (OX imports +
  reads a C ACL/xattr/fuid dataset) — the HAZARD leg, `--dangerous-ox2z`
  gated, dmesg-checked.
- **Regression net:** the O6/O7 green bars (the read/write + legacy-bonus
  bars, `14.16`) must stay green — the `zn_acl_obj` bonus extension is an
  *addition*, not a re-layout, so the legacy 264 B bonus stays C-readable.
- **Register closure:** `95_` P2.34 / P2.35 / P2.38 / P2.39 → `✅ done`
  (or `documented refusal` for P2.38's fallback + P3.17).

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the `zn_acl_obj` bonus extension breaks the pinned legacy 264 B bonus (O7 green bar) | the new field is an *extension* (the bonus grows, the legacy fields keep their offsets); the O6/O7 bars are the regression net — run them before + after Step 1. |
| the ACL ZAP object id collides with a live object (the objset id space) | the obj-4 (the `ZFS_FUID` objset) + the ACL ZAP are *new objsets/objects* allocated from the pool (not a fixed id); the G4 id-hole-reuse (P2.8 ✅) is the substrate — the new objects get fresh ids. |
| the fuid table lookup is a performance regression on every `getattr` | the table is in the MOS (the `ZFS_FUID` objset) — a per-mount cache (the `sa_cache` model, `12.04` E6) can hold the uid/gid map; the 1:1 passthrough is the fast path (uid < `1<<31` → no table lookup). |
| the `ZFS_IOC_CLONE` COW-clone is too large for this doc's budget | the fallback is a C-exact refusal (Step 4); the COW substrate (`Objset::remap_block` ✅) exists, so the port is bounded — but if it overruns, the refusal is the honest boundary (25_13 divergence row). |
| the legacy-ZILOG refusal is a *divergence* (C can read a legacy pool, OX can't) | the modern ZIL path is the tested surface (P0.9 ✅); the legacy path is deprecated in C 2.4.4; the refusal is documented + C-exact (Step 5); 25_13 records it as an accepted divergence. |

---

## 7. Cross-references

- `12.08_PLAN_LAYER_08_09_zpl_zvol.md` — §7 (the deferred ZPL surface, the
  ACL/xattr rows).
- `12.04_PLAN_LAYER_04_dmu.md` — E6 (the `sa_cache` model, the fuid cache).
- `12.06_PLAN_LAYER_06_zil.md` — the ZIL itx + replay substrate (P0.9 ✅).
- `95_MISSING_FEATURES_PRIORITY.md` — P2.34 / P2.35 / P2.38 / P2.39 (the rows
  retired here), P3.17 (the legacy-ZILOG decision).
- `14.16_PLAN_parity_ops_matrix.md` — O6/O7 (the read-path bars, the
  legacy-bonus green bar), Wedge discipline.
- **25_01** (K5 COW) — the `Objset::remap_block` substrate the
  `ZFS_IOC_CLONE` port reuses.
- **25_09** (I01/I02) — the cross-backend ACL/xattr/fuid legs (this doc's
  L4 pins are the prerequisites; 25_09 runs the live-C bars).
- **25_14** (ENCRYPTION) — the SA/bonus + ACL substrate is a prerequisite
  for the encrypted-dataset `zfs key` surface (the 95_ 🆕 encryption table).
