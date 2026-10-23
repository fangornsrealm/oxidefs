# L0 — O7 write (OX writes → C reads) decision table — Phase 1 + Phase 2 (2026-10-23, green bar PASS)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O6 are complete (O6 green bar PASS,
> 2026-10-23). This table pins C's authoritative *read* path for a ZPL
> dataset whose znodes and data OX wrote (`file:line`), maps OX's C-layout
> write surface, clusters the DELTAs as D1–D12, and defines the Phase 2
> green bar (OX writes 3 file shapes → C imports + `cat`s them).
> The 99.06 accepted-class rules (ALLOCATION/VOLATILE — do-not-chase) apply
> to the clusters marked ⚠️.
>
> **Scope note:** O7 is the *write* direction — OX creates + writes user
> data, C reads it (`stat`/`cat`/`ls`). The read direction (C writes → OX
> reads) is O6 (done). The one O7-specific C-side mutation is the
> relatime atime update C performs on `cat` (§0a.5, `zfs_sa_upgrade`) —
> the highest-risk C-side path, which requires OX's znode dnode to be
> structurally valid.

## 0. C's authoritative path (O7)

### 0a. C's znode read path (the critical new surface)

1. **`zfs_grab_sa_handle`** (`module/zfs/zfs_znode.c:59-91`): accepts
   `doi_bonus_type == DMU_OT_SA` **or** `DMU_OT_ZNODE` with
   `doi_bonus_size >= sizeof(znode_phys_t)` → **OX's legacy 264 B bonus is
   C-readable** (both gates are open).
2. **SA engine legacy handling** (`module/zfs/sa.c`):
   - `:577-578`: `hdrsize = (SA_BONUSTYPE_FROM_DB(db) == DMU_OT_ZNODE) ? 0
     : sizeof(sa_hdr_phys_t)` — a `DMU_OT_ZNODE` bonus is read **raw, with
     no SA header**.
   - `:780`: `VERIFY((DMU_OT_ZNODE && lot_num == 0) ||
     (DMU_OT_SA && lot_num > 1))` — layout 0 is the legacy one.
   - `sa_legacy_zpl_layout[] = {0..15}` (`sa.c:205-207`) — "only used for
     objects of type DMU_OT_ZNODE"; maps the 16 legacy attributes onto
     the raw bonus at their `znode_phys_t` offsets.
3. **Fork `znode_phys_t`** (`include/sys/zfs_sa.h:105-130`): atime[2](0),
   mtime[2](16), ctime[2](32), crtime[2](48), gen(64), mode(72), size(80),
   parent(88), links(96), xattr(104), rdev(112), flags(120), uid(128),
   gid(136), **zap(144), pad[3](152-175), acl(176-263)** = **264 B**.
   **Matches OX's `c_znode_bonus` offsets exactly** — OX's `zp_zap` (8 B)
   + `zp_pad` (24 B) fall in the 32 B pad region at 144–175, all zero in
   OX's write.
4. **Fork `zfs_attr_table`** (`module/zfs/zfs_sa.c:48-71`): 22 attributes —
   0=ATIME(16 B) … 13=GID(8), **14=ZPL_PAD(32 B)**,
   **15=ZPL_ZNODE_ACL(88 B, UINT8_ARRAY)**, 16–21 dynamic
   (DACL_COUNT/SYMLINK/SCANSTAMP/DACL_ACES/DXATTR/PROJID). Confirms OX's
   `C_ZPL_DYNAMIC_ATTRS` count and read indices (0–3 ts, 5 mode, 6 size,
   8 links, 12 uid, 13 gid).
5. **`zfs_zget`** (`module/os/linux/zfs/zfs_znode_os.c:1056`):
   bonus-type/size gate (EINVAL otherwise), then **`zfs_znode_alloc`**
   (`:514`): bulk-reads MODE/GEN/SIZE/LINKS/FLAGS/PARENT/UID/GID/4×ts via
   SA; **`if (sa_bulk_lookup != 0 || tmp_gen == 0 …) → iput + NULL →
   ENOENT`** — **`zn_gen` must be non-zero**. OX sets `zn_gen = txg`;
   `Txg::MINIMUM = 1` (`oxidefs-core/src/types.rs:261`) ✓. Also
   `zp->z_blksz = doi.doi_data_block_size` (the dnode's `dn_datablksz`).
6. **`zfs_sa_upgrade`** (`module/zfs/zfs_sa.c:306`): the legacy→SA
   conversion C performs when it **writes** an attribute on a legacy znode
   (relatime atime on `cat`): bulk-reads all legacy attrs,
   `dmu_set_bonustype(db, DMU_OT_SA, tx)` +
   `sa_replace_all_by_template_locked` → **COW of OX's znode dnode**.
   Gated by `zp->z_acl_cached == NULL` and `Z_ISLNK`;
   `zfs_sa_upgrade_txholds` (`:445`) only holds the SA tx when
   `z_use_sa && !z_is_sa`. This is the bar's highest-risk C-side
   mutation path.

### 0b. C's write path (the shapes OX must mirror)

- **`zfs_create`** (`module/os/linux/zfs/zfs_vnops_os.c:625`) →
  **`zfs_mknode`** (`module/os/linux/zfs/zfs_znode_os.c:668`):
  `gen = dmu_tx_get_txg(tx)`; `obj_type = z_use_sa ? DMU_OT_SA :
  DMU_OT_ZNODE`; file = `dmu_object_alloc_dnsize(os,
  DMU_OT_PLAIN_FILE_CONTENTS, 0, obj_type, bonuslen, dnodesize, tx)`;
  dir = `zap_create_norm_dnsize(…, DMU_OT_DIRECTORY_CONTENTS, …)`;
  size=0/links=1 (file), size=2/links=2 (dir).
- **`zfs_link_create`** (`module/os/linux/zfs/zfs_dir.c:806`):
  `value = zfs_dirent(zp, zp->z_mode)`; `zap_add(os, doid, name, 8, 1,
  &value, tx)` — **dirent value = 8 bytes**; updates the new znode's
  PARENT/FLAGS + the parent dir's SIZE/LINKS/MTIME/CTIME.
- **`zfs_dirent`** (`module/os/linux/zfs/zfs_dir.c:789-798`):
  `de = zp->z_id; if (z_version >= ZPL_VERSION_DIRENT_TYPE)
  de |= IFTODT(mode) << 60;` — C writes the type bits in the top 4
  (version 5 ≥ 2, always).
- **`zfs_readdir`** (`module/os/linux/zfs/zfs_vnops_os.c:1580`; type
  extract `:1685-1686`): `objnum = ZFS_DIRENT_OBJ(value)` (masks the type
  bits); `type = ZFS_DIRENT_TYPE(value)` → **OX's plain zoid emits
  `dir_emit(…, 0)` = `DT_UNKNOWN`** — functionally OK (`ls`/`cat` fall
  back to `stat`); cosmetic delta only.
- **`zfs_write`** (`module/zfs/zfs_vnops.c:625`): readonly/immutable
  gates, SA bulk MTIME/CTIME/SIZE/FLAGS (`:647-655`), size `sa_update` +
  `dmu_tx_commit` (≈`:1003`).
- **`dmu_write`/`dmu_write_impl`** (`dmu.c:1333/1291`): full block →
  `dmu_buf_will_fill_flags`, partial → `dmu_buf_will_dirty_flags`.
- **`zio_write_compress`** (`zio.c:1922`): `abd_cmp_zero → psize=0 →
  HOLE` — a fully-zero block is stored as a hole (verified in O6
  `holefile` round-trip).

### 0c. Fork `DMU_OT` enum (authoritative — `include/sys/dmu.h:173-277`, fully counted)

NONE=0, OBJECT_DIRECTORY=**1**, OBJECT_ARRAY=2, … ZNODE=**17**,
OLDACL=18, **PLAIN_FILE_CONTENTS=19, DIRECTORY_CONTENTS=20**,
MASTER_NODE=21, UNLINKED_SET=22, …, **SA=44, SA_MASTER_NODE=45,
SA_ATTR_REGISTRATION=46, SA_ATTR_LAYOUTS=47**.

OX's `ot` module (`crates/oxidefs-zfs/src/dmu/dnode.rs:178+`)
**matches the fork exactly** (OBJECT_DIRECTORY=1,
PLAIN_FILE_CONTENTS=19, DIRECTORY_CONTENTS=20, …).

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| CLI | `commands/ofs/src/main.rs:461-566` + `commands/ofs/src/fs.rs:117-200` | `ofs fs create <ds> <path>`; `ofs fs write <ds> <path> [--data \| -f/--file] [--offset N]` (exactly one of --data/--file); `ofs fs read <ds> <path> [--offset] [--len]` (stdout = raw); `ofs fs stat/ls/mkdir/rm/rmdir/mv`; pool create = `opool create <pool> --size 64M --mirror a.img b.img` |
| dataset create | `crates/oxidefs-zfs/src/zfsfs/fs.rs` `Zfs::create` (:750-775) | `check_dir`, `dir_contains` (AlreadyExists), free-space check, `alloc_zoid` (C layout: `os.next_zoid()` — one above highest in-use), `write_znode_record`, `dir_add`, `commit_op` (no-op in C layout) |
| file write | `fs.rs` `Zfs::write` (:945-1017) | read record; IsADirectory guard; `new_size = max(zn_size, offset+len)`; quota gates **Zfsfs-layout only**; `write_data`; `rec.zn_size/mtime/atime = now`; `write_znode_record`; ZIL commit **only for Layout::Zfsfs** — C layout skips (data is already write-through durable) |
| znode record | `fs.rs` `write_c_znode_record` (:2086-2118) | `dn_type` = PLAIN_FILE_CONTENTS (file) / **OBJECT_DIRECTORY (dir — D4 delta)**; bonus = 264 B legacy via `c_znode_bonus`; bonus type `ot::ZNODE`; create-on-first-write via `os.create_object(zoid, c.blocksize, dn_type, ot::ZNODE, &bonus)`, `set_bonus` thereafter |
| bonus bytes | `fs.rs` `c_znode_bonus` (:2127-2140) | offsets match the fork `znode_phys_t` exactly (verified §0a.3); `SA_LEGACY_ZPL_BONUSLEN = 264` (`sa/abi.rs:480`, test asserts the sum of legacy attrs = 264 at `:686-687`) |
| dir link | `fs.rs` `dir_add` (:2207-2227) | if the dir has no ZAP block yet → `init_dir_zap` (:2172-2184) → `micro_zap_block0` (:2190-2201: byte-correct micro header via a throwaway `Zap::create` + `ZFS_ZAP_SALT`) + `zap.add(name, zoid)` (8-byte value, plain zoid, top type bits 0) |
| data write | `fs.rs` `write_data` (:2288-2343) | `blocksize = c.blocksize`; per-block read (NotFound → zero vec) + copy + `os.write`; hole-slot space charge via `sink.diduse_space(blocksize)` |
| mount | `fs.rs` `mount_c` (:463-507) | `blocksize = ZFS_DATASET_BLOCKSIZE = 4096` (`zfsfs/abi.rs:50`) — **OX writes 4096 B data blocks**; root zoid from the master-node ZAP `ROOT` entry |
| block sync | `dmu/dnode.rs` `Dnode::sync_block` (:1502-1595) | the BPE branch fires **only when `prev.is_embedded()`** (re-embed: LZ4 → `bpe_set_sizes`, comp=LZ4, embedded bit 39, byteorder bit 63, etype 0, `BP_SET_TYPE` = dn_type, `BP_SET_LEVEL`, logical birth `txg.max(1)`, payload words) — **a fresh hole slot is never embedded by OX** (always `alloc_block_replicas` + `write_regular`). So the O7 small-file cell = C reads an OX *regular* 4 K block (C's own write would BPE it); BPE *read* was proven O6 (`mixedfile`); OX re-embed is unit-tested (`sync_block_rewrites_an_embedded_block_in_place`, `dnode.rs:2605`) |
| objset write | `dmu/objset.rs` `Objset::write` (:278-320) | on-demand dnode alloc, `dn.alloc_block(0, blkid)`, `sync_block`, `dnode_sync` (dirty chain), `sync_dnode_record` — crash-consistent order |
| checksum | `chksum/` + `arc/` | fletcher4 over compressed bytes — the O6 D1 surface (identical code path) |
| regression | `fs.rs` `c_layout_write_translation` (:3393-3519) | full create/write/mkdir/link/unlink/rmdir round-trip on a C-layout mount, byte-exact, in-memory |

**Empirically established (prior ops):** O2 (C imports the OX pool,
`zfs list` green), O5 L5 (C imports + mounts the OX pool; C reads OX's
MOS + metadata microZAPs), O6 (OX reads C's user data, incl. the
`holefile` bonus-only dnode + the dnode-tail-embedded LZ4). So C reading
OX's **metadata** is proven in both directions; the unexercised surface
is C reading OX's **znode records + dirent ZAPs + user data blocks** —
the O7 green bar.

## 2. DELTA clusters (D1–D12)

### D1 — znode bonus form (264 B legacy `DMU_OT_ZNODE` vs SA)  ✅ code / 🔍 Phase 2
C reads a legacy bonus through the layout-0 raw path (§0a.2-0a.4): the
`zfs_grab_sa_handle` gate is open for `DMU_OT_ZNODE ≥ 264 B`, the SA
engine reads it with `hdrsize=0`, and the fork `znode_phys_t` byte
offsets match OX's `c_znode_bonus` exactly. OX writes the legacy form
(the pre-SA znode layout) on purpose — this is the path C's *own*
legacy→SA machinery supports. The bar exercises it via C `stat`/`cat` on
every OX-written file (plus the `zfs_sa_upgrade` COW on the atime write).

### D2 — SA legacy attribute-table offsets  ✅ PARITY
`zfs_attr_table` (§0a.4): 0=ATIME(16) … 13=GID(8), 14=ZPL_PAD(32),
15=ZPL_ZNODE_ACL(88), 16–21 dynamic. OX's `c_znode_bonus` writes atime
0, mtime 16, ctime 32, crtime 48, gen 64, mode 72, size 80, links 96,
uid 128, gid 136, and zeroes 144–263 (zap+pad+acl region) — every
C-read index (0–3, 5, 6, 8, 12, 13) lands on the right bytes; the
dynamic-attr count matches. `sa/abi.rs` asserts the total = 264
(`:686-687`).

### D3 — `zn_gen` non-zero (hard C requirement)  ✅ PARITY
`zfs_znode_alloc` returns ENOENT for `tmp_gen == 0` (§0a.5). OX sets
`zn_gen = txg` and `Txg::MINIMUM = 1` (`oxidefs-core/src/types.rs:261`) —
satisfied on every write. 🔍 asserted in the bar via C `stat` on each
file.

### D4 — dnode `dn_type` + `parent`  ✅ file / 🔍 dir / 🔍 parent
Files: OX `PLAIN_FILE_CONTENTS` (19) = C `zfs_mknode`'s
`DMU_OT_PLAIN_FILE_CONTENTS` (19) — **match** (C's own `zdb` prints
`ZFS plain file` on all three). Directories: OX writes
`ot::OBJECT_DIRECTORY` (1, DMU_OT_ZAP) while C `zfs_mknode` writes
`DMU_OT_DIRECTORY_CONTENTS` (20). C's znode *read* path does not check
`dn_type` (`zfs_zget` checks bonus type/size only), so likely benign —
but it shows up in `zdb` output and could matter on COW/free paths.
**D4b (found in Phase 2):** OX writes `parent = 0` on files; C
`zfs_link_create` writes the parent dir's zoid (34). Nothing in the C
read path consults it — benign format delta. Format deltas to log (do
not fix in this bar; bar is files-only).

### D5 — dirent ZAP for `cat` lookup  🔍 Phase 2 (highest-risk new cell)
C's `cat` = zoid lookup in the parent dir's ZAP → `zfs_zget` → znode
alloc → data read. OX's dir ZAPs are **microZAP** block-0s built by
`micro_zap_block0` (a throwaway `Zap::create` with `ZFS_ZAP_SALT` — the
same salt C derives from the pool label), entries added with
`zap.add(name, zoid)` (8-byte value). microZAP *read* was proven O6 on
C's own pools and O5 L5 on OX's MOS/dataset ZAPs — but **a ZPL dirent
ZAP written by OX on a C-layout dataset is a new cell**: C's
`fzap_lookup` on OX's block-0 bytes. If this fails, `cat`/`ls` fail
before any data or znode read happens.

### D6 — BPE / embedded blocks  ✅ (out of bar scope by construction)
OX never embeds a fresh slot (`sync_block` re-embeds only existing
embedded bps, `dnode.rs:1502+`) — OX's small file lands as a **regular
4 K block**, which C reads with no BPE involvement. C's own write would
BPE it, but the bar's direction is OX-writes/C-reads. BPE *read* was
proven O6 (`mixedfile`, dnode-tail-embedded LZ4); OX re-embed is
unit-tested (`dnode.rs:2605`).

### D7 — checksum over compressed  ✅ PARITY
The OX write pipeline computes fletcher4 over the (uncompressed, since
the bar pool's data blocks are plain) physical bytes — the same code the
O6 D1 read pipeline verified byte-for-byte. The bar pool is created with
defaults (compression=on → lz4 in C; OX C-layout data blocks write
plain, an O5 D3-class ALLOCATION delta — C reads plain blocks fine, as
O5 L5 proved on OX's plain data-objset blocks).

### D8 — hole / tail (sparse file)  🔍 Phase 2
C reads past `dn_maxblkid` → zeros (`dmu.c:1215-1222`, pinned O6 D8).
OX writes a tail block only (head hole) via `write_data`'s
per-block read (NotFound → zero vec). The bar's sparse cell exercises
C reading an OX-written hole slot — C's `dmu_read` zero-fill against
OX's dnode with an early missing slot.

### D9 — dirent type bits  🔍 COSMETIC
C stores `IFTODT(mode) << 60` in the 8-byte dirent value; OX stores the
plain zoid (top bits 0). `zfs_readdir` extracts `ZFS_DIRENT_TYPE` →
OX's entries emit `DT_UNKNOWN` — `ls`/`stat` fall back to a `stat`
syscall; no functional impact. Format delta; do-not-fix in this bar.

### D10 — size / mtime / ctime / atime semantics  🔍 Phase 2
OX sets `zn_size = max(old, offset+len)` and `mtime/ctime/atime = now`
on every write (`Zfs::write` :945-1017); C `stat` must see the exact
size (bar asserts it **before** content, per the false-zero-check rule).
Timestamps are VOLATILE-class (do-not-chase exact values; the bar
asserts they are non-zero/sane, not byte-equal to C's own writes).

### D11 — space accounting  ⚠️ ALLOCATION (do-not-chase, 99.06)
OX's C-layout write charges `diduse_space(blocksize)` per hole slot and
skips the ZIL; C's `zfs list used` on an OX-written dataset will differ
from a C-written one (metaslab accounting is ALLOCATION-class). Out of
bar scope by the 99.06 rule.

### D12 — ZIL  ⚠️ OUT OF BAR SCOPE
C's `zfs_write` may log to the ZIL; OX's C-layout write path commits
directly (write-through durable — `Zfs::write` gates the ZIL commit to
Layout::Zfsfs). ZIL block layout on OX pools is O7/O8 matrix scope
(`99_PLAN_parity_ops_matrix.md` O5/O7 L1 line) but not needed for this
bar: C reads the committed dataset state, and ZIL replay on an imported
pool does not affect the `stat`/`cat` surface.

## 3. Corrections to prior pins (this session)

1. **`ZFS_DATASET_BLOCKSIZE = 4096` (not 512)** — OX's C-layout data
   blocks are 4 K. The O6 C golden files were 16 K / 128 K / 8 K / 512 B
   (C's per-file grown sizes); the O7 bar's OX-written cells are 4 K
   blocks. The O7 "small file" cell is therefore **not** a BPE cell —
   OX's fresh slots never embed (see D6; the matrix O7 L4 line
   "`zfs set compression=lz4` ⇒ OX must write lz4" stays an O8/O9
   concern for the *C-side* property, not this bar).
2. **File locations for the znode read path** — `zfs_zget` /
   `zfs_znode_alloc` live in **`module/os/linux/zfs/zfs_znode_os.c`**
   (OS layer, :1056 / :514), not the portable `module/zfs/zfs_znode.c`
   (which is only 410 lines — `zfs_grab_sa_handle` is there at :59-91).
   `zfs_create` / `zfs_mknode` are in
   `module/os/linux/zfs/zfs_vnops_os.c:625` /
   `zfs_znode_os.c:668`; `zfs_readdir` / `zfs_dirent` in
   `zfs_vnops_os.c:1580` / `module/zfs/zfs_dir.c:789-806`.
3. **`zfs-zfs-2.4.4/` is the nested VANILLA oracle (O1), not the
   fork** — all §0 pins in this doc are from the fork tree at
   `/home/alexander/zfs`.

### Phase 2 findings (2026-10-23, from the green bar)

1. **`parent` field: OX writes 0, C writes the parent zoid.** C's
   `zfs_link_create` sets the new znode's PARENT to the parent dir's zoid
   (34 here); OX's `c_znode_bonus` leaves the 8 B at offset 88 zeroed.
   `zdb -dddd` shows `parent 0` on all three files vs `parent 34` on the
   root dir (C's self-parent convention). Nothing in the C read path
   (`stat`/`cat`/`ls`) consults it — **benign format delta**, logged
   (D4b), not fixed in this bar.
2. **The atime COW split two ways.** C's relatime atime write on `cat`
   landed **in place** in the three files' 264 B legacy bonuses (zdb:
   still `264 bonus  ZFS znode`, atime = the C-side read time, mtime/
   ctime/crtime still OX's `FIXED_NOW`), while the **root-dir znode was
   upgraded legacy→SA** (`168 bonus  System attributes` = 16 B SA header +
   152 B attrs; layout 2 = `[5 6 4 12 13 7 11 0 1 2 3 8 16 19]`)
   — `zfs_sa_upgrade` fired on the dir and produced a structurally valid
   COW'd dnode (zdb parses it, C re-reads it, OX re-reads it). The
   highest-risk C-side path was therefore **exercised and survived** —
   stronger than the bar required.
3. **`FIXED_NOW` is the OX timestamp** (`oxidefs-server/src/engine.rs:80`,
   `1_700_000_000` = 2023-11-14 23:13:20 +0100) — deterministic by design
   for byte-reproducible cells (engine doc, `engine.rs:21`); the bar
   asserts non-zero/sane, never byte-equality (VOLATILE class). The root
   dir's mtime (2026-09-27) comes from the C-golden-derived pool-create
   fixture (`zpl_fixture.rs`), not `FIXED_NOW` — also VOLATILE class.
4. **`zdb` reports `space map refcount mismatch: expected 11 != actual 6`**
   in the MOS of the O7 pool (zdb exit 0; `zpool status` clean) —
   space-accounting class (D11, do-not-chase per 99.06); logged for the
   O8/O11 accounting pass.

## 4. Close order — DONE (Phase 2, 2026-10-23)

1. **Fresh OX pool + OX-written user data.** ✅ Cell
   `scratch/parity/o7/` (`a.img` + `b.img` 64 M mirror,
   `OFS_ROOT=scratch/parity/o7/oxroot`, pool `ctest2`): `opool create
   ctest2 --size 67108864 --mirror scratch/parity/o7/a.img
   scratch/parity/o7/b.img`; `ofs fs create ctest2 {lz4,hole,small}file`
   (zoids 37/38/39 under root zoid 34); `ofs fs write` ×3 — the three
   shapes mirroring O6: (a) `lz4file` = 16 K, LZ4-compressible, 4 plain
   4 K blocks; (b) `holefile` = 135168 B — 128 K head hole + 4 K tail at
   blk 32 (`--offset 131072`); (c) `smallfile` = 512 B in a regular 4 K
   block (C's own write would BPE it; OX never embeds fresh slots). OX
   side verified first: `ofs fs read` ×3 byte-identical (hole vs a
   128 K-zeros+tail reference), `ofs fs stat` sizes 16384/135168/512,
   mode 0644, uid/gid 0.
2. **L3 green bar (the O7 gate).** ✅ PASS (CWD = repo root, dmesg guard
   clean — 2 = the known boot-time DRM false positives):

   | cell | result |
   |------|--------|
   | `zpool import -f -d scratch/parity/o7 ctest2` | ✅ rc=0, ONLINE, no data errors |
   | `zfs list ctest2` + mount | ✅ REFER 0B, auto-mounted at `/ctest2` |
   | `ls /ctest2` (D5: first C read of an OX dirent microZAP) | ✅ 3 entries, zoids 37/38/39, sizes exact |
   | `stat` ×3 (D1 legacy bonus / D3 `zn_gen` / D10 size) | ✅ sizes 16384/135168/512, mode 0644, uid/gid 0, links 1, inodes 37/38/39 |
   | `cat lz4file` → `cmp` (D7: C reads OX's plain 4 K blocks) | ✅ 16384 bytes byte-identical |
   | `cat holefile` → `cmp` (D8: hole zero-fill + tail) | ✅ 135168 bytes byte-identical (128 K zeros + 4 K tail) |
   | `cat smallfile` → `cmp` (D6: regular 4 K block, no BPE) | ✅ 512 bytes byte-identical |
   | `dd if=holefile bs=16K count=16 iflag=fullblock` (D8 past-EOF) | ✅ clean EOF at exactly 135168, no over-read, content byte-identical |
   | re-`cat` ×3 after the C atime COW (COW'd-dnode validity) | ✅ byte-identical |
   | `ls` after the COW | ✅ 3 entries |
   | `zdb -ddd/-dddd ctest2` | ✅ full parse + dump; files `264 bonus ZFS znode` (C atime in place), root dir `168 bonus System attributes` (C-upgraded), SA registration = the 22-attr fork table, layouts `2 = [5 6 4 12 13 7 11 0 1 2 3 8 16 19]` |
   | OX re-read after C's COW (`ofs fs stat` + `read lz4file`) | ✅ size + content byte-identical (bidirectional consistency) |

   This exercises D5 (the highest-risk new cell — C `fzap_lookup` on OX's
   microZAP block-0), D1 (the legacy 264 B bonus read, incl. C's atime
   write into it), D3 (`zn_gen`), D6 (regular-block read where C would
   BPE), D7 (plain 4 K blocks), D8 (hole zero-fill + past-EOF), D9
   (`ls` works with `DT_UNKNOWN` entries) — and, as a bonus, the
   `zfs_sa_upgrade` COW on the root dir (the highest-risk C-side
   mutation) fired and survived.
3. **Likely failure candidates — none hit.** C `stat`/`cat` on the OX
   legacy znodes worked on the first attempt; the dirent ZAP shape was
   C-readable as-is; hole zero-fill and the size field were exact. **No
   OX-side code changes were required for O7.**
4. **Symmetric direction is O6** (done) — O6+O7 close the pair (C↔OX
   user-data I/O).
5. ✅ Logged the runs in `tests/parity/hangmap.md`; matrix O7 STATUS
   updated (Phase 1 + Phase 2); C control pool restored
   (`zpool import -f -d scratch/parity/c ctest2`, ONLINE); dmesg guard
   clean; scratch/ is git-ignored. New benign deltas logged: files
   `parent=0` (§3.1), the space-map refcount note (§3.4).

## 5. Status roll-up (Phase 2, 2026-10-23)

| cluster | status |
|---------|--------|
| D1 znode bonus form (legacy 264 B) | ✅ PARITY — C read all three OX znodes (layout-0 raw bonus); C's atime COW landed in place in the files' legacy bonuses; the root dir was upgraded legacy→SA and re-read fine by C **and** OX |
| D2 SA legacy attr table | ✅ PARITY — C's own `zdb` SA registration (22 attrs, incl. `ZPL_PAD [32:0:14]`, `ZPL_ZNODE_ACL [88:3:15]`) matches the fork `zfs_attr_table` and OX's `c_znode_bonus` offsets |
| D3 `zn_gen` non-zero | ✅ PARITY — `gen 1` visible in C's `zdb` dump; no ENOENT |
| D4 `dn_type` | ✅ file (C's own zdb shows `ZFS plain file` = 19) / 🔍 dir (OX 1 vs C 20 — format delta, benign on the read path) + new D4b `parent=0` (benign, logged) |
| D5 dirent ZAP | ✅ PARITY — C `ls`/`cat` on OX's microZAP block-0, first attempt |
| D6 BPE / embedded | ✅ — the small file (512 B in a regular 4 K block) read byte-identical; no BPE involvement needed |
| D7 checksum over compressed | ✅ PARITY — all reads verified (f4) |
| D8 hole / tail | ✅ PARITY — 128 K head hole zero-filled by C + 4 K tail exact; past-EOF clean at exactly 135168 |
| D9 dirent type bits | ✅ COSMETIC-CONFIRMED — C zdb prints `(type: not specified)` (= `DT_UNKNOWN`); `ls`/`stat` fall back to stat, all green |
| D10 size / times | ✅ PARITY — sizes exact (asserted before content); OX `FIXED_NOW` timestamps non-zero/sane (VOLATILE class, not byte-compared) |
| D11 space accounting | ⚠️ ALLOCATION — do-not-chase (99.06); the `zdb` space-map refcount note logged (§3.4) |
| D12 ZIL | ⚠️ OUT OF BAR SCOPE — C layout commits directly; C read the committed state fine |

**O7: ✅ COMPLETE (Phase 1 + Phase 2, 2026-10-23).** Phase 1:
oracle extraction (§0–§3) — C's legacy-znode read chain pinned and
verified to accept OX's 264 B bonus byte-for-byte. Phase 2 green bar:
**all cells PASS on the first attempt — no OX-side fixes required**; the
highest-risk new cells (D5 dirent ZAP, the atime `zfs_sa_upgrade` COW)
were exercised and green, and the COW'd dnodes stayed readable in **both
directions**. Logged benign deltas: `parent=0` (D4b), dir `dn_type` 1
vs 20 (D4), dirent type bits (D9), space-map refcount note (D11).
**Next: O8** (sync / txg engine).
